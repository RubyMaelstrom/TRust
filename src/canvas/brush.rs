//! Canvas sources sampled at device pixel centers. Image filtering uses
//! premultiplied samples. HTML #canvasgradient requires *straight* stop
//! interpolation in the context's own color space.
use super::bitmap::{Bitmap, Format, Pixel, premultiply};
use super::composite::lerp;
use super::{Affine, Gradient, Point, State};

pub(super) enum Brush<'a> {
    Solid(Pixel),
    Gradient(&'a Gradient, Affine),
    Image {
        source: &'a Bitmap,
        inverse: Affine,
        repeat: Option<[bool; 2]>,
        smooth: bool,
    },
}

impl<'a> Brush<'a> {
    pub fn from_state(state: &'a State, stroke: bool) -> Self {
        let index = usize::from(stroke);
        if let Some(g) = &state.gradients[index] {
            return Self::Gradient(g, state.transform.inverse());
        }
        if let Some(p) = &state.patterns[index] {
            return p
                .device(state.transform)
                .map_or(Self::Solid([0.; 4]), |transform| Self::Image {
                    source: &p.image,
                    inverse: transform.inverse(),
                    repeat: Some([p.repeat_x, p.repeat_y]),
                    smooth: state.smoothing,
                });
        }
        Self::Solid(premultiply(if stroke {
            state.stroke_color
        } else {
            state.fill
        }))
    }

    #[inline]
    pub fn sample(&self, p: Point, destination: Format) -> Pixel {
        match *self {
            Self::Solid(color) => color,
            Self::Gradient(gradient, inverse) => gradient.sample(inverse * p),
            Self::Image {
                source,
                inverse,
                repeat,
                smooth,
            } => {
                let q = inverse * p;
                let (w, h) = (source.width() as i64, source.height() as i64);
                if !q.x.is_finite() || !q.y.is_finite() {
                    return [0.; 4];
                }
                if let Some([rx, ry]) = repeat
                    && ((!rx && !(0.0..w as f64).contains(&q.x))
                        || (!ry && !(0.0..h as f64).contains(&q.y)))
                {
                    return [0.; 4];
                }
                let coord = |n: i64, span: i64| {
                    if repeat.is_some() {
                        n.rem_euclid(span)
                    } else {
                        n.clamp(0, span - 1)
                    }
                };
                let get = |x, y| source.at((coord(y, h) * w + coord(x, w)) as usize);
                let mut color = if !smooth {
                    get(q.x.floor() as i64, q.y.floor() as i64)
                } else {
                    let x = q.x - 0.5;
                    let y = q.y - 0.5;
                    let (u, v) = (x.floor() as i64, y.floor() as i64);
                    let fx = (x - x.floor()) as f32;
                    let fy = (y - y.floor()) as f32;
                    let line = |v| {
                        let a = get(u, v);
                        if fx == 0. {
                            a
                        } else {
                            lerp(a, get(u.saturating_add(1), v), fx)
                        }
                    };
                    let a = line(v);
                    if fy == 0. {
                        a
                    } else {
                        lerp(a, line(v.saturating_add(1)), fy)
                    }
                };
                color = destination.premul_from(source.format.space, color);
                color
            }
        }
    }
}

impl Gradient {
    fn parameter(&self, p: Point) -> Option<f64> {
        let c = self.coordinates;
        let (x, y) = (p.x - c[0], p.y - c[1]);
        match self.kind {
            0 => {
                let (dx, dy) = (c[2] - c[0], c[3] - c[1]);
                let len = dx * dx + dy * dy;
                if len > 0. {
                    Some((x * dx + y * dy) / len)
                } else {
                    None
                }
            }
            1 => {
                // |p - center(t)|² = radius(t)². HTML paints circles
                // in descending t, ignoring negative radii.
                let (dx, dy, r, dr) = (c[3] - c[0], c[4] - c[1], c[2], c[5] - c[2]);
                let a = dx * dx + dy * dy - dr * dr;
                let b = x * dx + y * dy + r * dr;
                let d = x * x + y * y - r * r;
                let valid = |t: f64| t.is_finite() && r + t * dr >= 0.;
                if dx == 0. && dy == 0. && dr == 0. || r == 0. && dr == 0. {
                    return None;
                }
                if a == 0. {
                    let t = d / (2. * b);
                    return valid(t).then_some(t);
                }
                let disc = b * b - a * d;
                if disc < 0. {
                    return None;
                }
                // Evaluate the other root via the product to avoid
                // cancellation for nearly tangent circles.
                let q = b + disc.sqrt().copysign(b);
                let t = q / a;
                let u = if q == 0. { t } else { d / q };
                [t, u]
                    .into_iter()
                    .filter(|v| valid(*v))
                    .max_by(f64::total_cmp)
            }
            _ => Some(
                ((p.y - c[2]).atan2(p.x - c[1]) - c[0]).rem_euclid(std::f64::consts::TAU)
                    / std::f64::consts::TAU,
            ),
        }
    }
    fn sample(&self, p: Point) -> Pixel {
        let Some(t) = self.parameter(p).map(|v| v as f32) else {
            return [0.; 4];
        };
        if self.stops.is_empty() || !t.is_finite() {
            return [0.; 4];
        }
        let stop = |i: usize| {
            let [_, r, g, b, a] = self.stops[i];
            [r, g, b, a]
        };
        let next = self.stops.partition_point(|s| s[0] <= t);
        let color = if next == 0 {
            stop(0)
        } else if next == self.stops.len() {
            stop(next - 1)
        } else {
            let start = self.stops[next - 1][0];
            let end = self.stops[next][0];
            lerp(stop(next - 1), stop(next), (t - start) / (end - start))
        };
        premultiply(color)
    }
}
