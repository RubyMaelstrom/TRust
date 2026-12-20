//! SVG Animations #AnimateMotionElement, SMIL Animation §4.3. The
//! supplemental transform is composed after the transform property.
//! Cache arc lengths per curve and retain the original segment boundaries
//! for discrete, linear and spline timing. Seek by binary search.

use super::{Dom, Keys, Kind, Mode, NodeId, PathData, Sample, Value, split};
use vello_cpu::kurbo::{
    Affine, CubicBez, Line, ParamCurve, ParamCurveArclen, ParamCurveDeriv, PathEl, PathSeg, Point,
    QuadBez,
};

struct Piece {
    curve: PathSeg,
    start: f64,
    end: f64,
    accuracy: f64,
}

#[derive(Default)]
struct Route {
    first: Option<Point>,
    at: Point,
    origin: Point,
    pieces: Vec<Piece>,
    // Distances at the ends of source commands, not the renderer's
    // subdivisions. A moveto does not add an interpolation segment.
    distances: Vec<f64>,
    last_index: Option<usize>,
    length: f64,
}

impl Route {
    fn push(&mut self, index: usize, el: PathEl) {
        let segment = match el {
            PathEl::MoveTo(p) => {
                self.first.get_or_insert(p);
                self.at = p;
                self.origin = p;
                return;
            }
            PathEl::LineTo(p) => PathSeg::Line(Line::new(self.at, p)),
            PathEl::QuadTo(a, p) => PathSeg::Quad(QuadBez::new(self.at, a, p)),
            PathEl::CurveTo(a, b, p) => PathSeg::Cubic(CubicBez::new(self.at, a, b, p)),
            PathEl::ClosePath => PathSeg::Line(Line::new(self.at, self.origin)),
        };
        let start = self.length;
        let accuracy = (segment.start().distance(segment.end()) * 1e-9).max(1e-6);
        let length = segment.arclen(accuracy);
        self.at = segment.end();
        self.length += length;
        if length > 0. {
            self.pieces.push(Piece {
                curve: segment,
                start,
                end: self.length,
                accuracy,
            });
        }
        if self.last_index == Some(index) {
            if let Some(last) = self.distances.last_mut() {
                *last = self.length;
            }
        } else {
            self.last_index = Some(index);
            self.distances.push(self.length);
        }
    }

    fn path(&mut self, text: &str) -> Option<()> {
        let data = PathData::from_attribute(text)?;
        data.normalized(|index, el| self.push(index, el));
        self.first.map(|_| ())
    }

    fn geometry(&mut self, dom: &Dom, mpath: NodeId) -> Option<()> {
        let target = super::super::graph::target(dom, mpath)?;
        match dom.tag_name(target)? {
            "path" => {
                let d = dom.svg_path_override(target);
                self.path(
                    d.as_deref()
                        .or_else(|| dom.get_attribute_ns(target, None, "d"))?,
                )?;
            }
            "line" | "circle" | "ellipse" | "polygon" | "polyline" | "rect" => {
                let outer = dom
                    .svg_outermost(target)
                    .and_then(|root| dom.svg_definite_viewport(root))
                    .unwrap_or((300., 150.));
                let path = dom.svg_geometry_path(target, outer);
                for (i, element) in path.elements().iter().enumerate() {
                    self.push(i, *element);
                }
            }
            _ => return None,
        }
        self.first.map(|_| ())
    }

    fn position(&self, d: f64) -> Option<(Point, f64)> {
        if self.pieces.is_empty() {
            return Some((self.first?, 0.));
        }
        let index = self
            .pieces
            .partition_point(|p| p.end < d)
            .min(self.pieces.len() - 1);
        let piece = &self.pieces[index];
        let t = if d <= piece.start {
            0.
        } else if d >= piece.end {
            1.
        } else {
            piece.curve.inv_arclen(d - piece.start, piece.accuracy)
        };
        let at = piece.curve.eval(t);
        let mut tangent = match piece.curve {
            PathSeg::Line(s) => s.p1 - s.p0,
            PathSeg::Quad(s) => s.deriv().eval(t).to_vec2(),
            PathSeg::Cubic(s) => s.deriv().eval(t).to_vec2(),
        };
        if tangent.hypot2() == 0. {
            tangent = piece.curve.eval((t + 1e-6).min(1.)) - piece.curve.eval((t - 1e-6).max(0.));
        }
        Some((at, tangent.atan2()))
    }
}

pub(in crate::dom::svg_animation) struct Motion {
    route: Route,
    pub(super) keys: Keys,
    offsets: Vec<f64>,
    rotation: Option<f64>,
    reverse: bool,
    accumulate: bool,
    pub(super) sum: bool,
}

fn pair(dom: &Dom, target: NodeId, raw: &str) -> Option<Point> {
    let text = raw.trim_ascii();
    let (x, y) = if let Some((x, y)) = text.split_once(',') {
        (x.trim_ascii(), y.trim_ascii())
    } else {
        text.split_once(|c: char| c.is_ascii_whitespace())?
    };
    let value = |name, s| match Kind::Length.parse(dom, target, name, s)? {
        Value::Scalar(n) => Some(n),
        _ => None,
    };
    Some(Point::new(value("x", x)?, value("y", y.trim_ascii())?))
}

impl Motion {
    pub(super) fn new(dom: &Dom, node: NodeId, target: NodeId, simple: f64) -> Option<Self> {
        if !matches!(
            dom.tag_name(target)?,
            "svg"
                | "g"
                | "defs"
                | "use"
                | "image"
                | "switch"
                | "path"
                | "rect"
                | "circle"
                | "ellipse"
                | "line"
                | "polyline"
                | "polygon"
                | "text"
                | "clipPath"
                | "mask"
                | "a"
                | "foreignObject"
        ) {
            return None;
        }
        let attr = |name| dom.get_attribute_ns(node, None, name).map(str::trim_ascii);
        let mut route = Route::default();
        let mut sum = attr("additive") == Some("sum");
        let mut accumulate = attr("accumulate") == Some("sum");
        // An mpath overrides path, which overrides values and from/to/by.
        if let Some(mpath) = dom
            .child_iter(node)
            .find(|&n| dom.is_svg_element(n) && dom.tag_name(n) == Some("mpath"))
        {
            route.geometry(dom, mpath)?;
        } else if let Some(text) = attr("path") {
            route.path(text)?;
        } else if let Some(values) = attr("values") {
            for (index, raw) in split(values)?.into_iter().enumerate() {
                let p = pair(dom, target, raw)?;
                route.push(
                    index,
                    if index == 0 {
                        PathEl::MoveTo(p)
                    } else {
                        PathEl::LineTo(p)
                    },
                );
            }
        } else {
            let from = match attr("from") {
                Some(raw) => pair(dom, target, raw)?,
                None => Point::ZERO,
            };
            let end = if let Some(to) = attr("to") {
                if attr("from").is_none() {
                    sum = false;
                    accumulate = false;
                }
                pair(dom, target, to)?
            } else {
                if attr("from").is_none() {
                    sum = true;
                }
                from + pair(dom, target, attr("by")?)?.to_vec2()
            };
            route.push(0, PathEl::MoveTo(from));
            route.push(1, PathEl::LineTo(end));
        }
        if !route.length.is_finite() || route.first.is_none() {
            return None;
        }
        let mode = match attr("calcMode") {
            Some("linear") => Mode::Linear,
            Some("spline") => Mode::Spline,
            Some("discrete") => Mode::Discrete,
            None | Some("paced") => Mode::Paced,
            _ => return None,
        };
        let offsets = if let Some(points) = attr("keyPoints") {
            let points = split(points)?;
            if points.len() != split(attr("keyTimes")?)?.len() {
                return None;
            }
            points
                .into_iter()
                .map(|v| {
                    let n = v.parse::<svgtypes::Number>().ok()?.0;
                    (0.0..=1.).contains(&n).then_some(n * route.length)
                })
                .collect::<Option<Vec<_>>>()?
        } else if mode == Mode::Paced && route.length > 0. {
            vec![0., route.length]
        } else {
            let mut points = Vec::with_capacity(route.distances.len() + 1);
            points.push(0.);
            points.append(&mut route.distances);
            points
        };
        let paced: Vec<_> = offsets.windows(2).map(|p| (p[1] - p[0]).abs()).collect();
        let keys = Keys::new(
            dom,
            node,
            mode,
            offsets.len(),
            !simple.is_finite(),
            Some(&paced),
        )?;
        let rotate = attr("rotate").unwrap_or("0");
        let reverse = rotate == "auto-reverse";
        let rotation = if matches!(rotate, "auto" | "auto-reverse") {
            None
        } else {
            Some(
                rotate
                    .parse::<svgtypes::Number>()
                    .map_or(0., |n| n.0.to_radians()),
            )
        };
        Some(Self {
            route,
            keys,
            offsets,
            rotation,
            reverse,
            accumulate,
            sum,
        })
    }

    pub(super) fn matrix(&self, sample: Sample) -> Option<Affine> {
        let (i, t) = self.keys.segment(sample.progress);
        let distance = if t == 0. {
            self.offsets[i]
        } else {
            self.offsets[i] * (1. - t) + self.offsets[i + 1] * t
        };
        let (at, tangent) = self.route.position(distance)?;
        let angle = self.rotation.unwrap_or(tangent)
            + if self.reverse {
                std::f64::consts::PI
            } else {
                0.
            };
        let mut xy = at.to_vec2();
        if self.accumulate && sample.iteration > 0. {
            xy += self.route.position(self.route.length)?.0.to_vec2() * sample.iteration;
        }
        let matrix = Affine::translate(xy) * Affine::rotate(angle);
        matrix
            .as_coeffs()
            .iter()
            .all(|v| v.is_finite())
            .then_some(matrix)
    }

    pub(super) fn retained_bytes(&self) -> usize {
        use std::mem::size_of;
        self.route.pieces.capacity() * size_of::<Piece>()
            + (self.route.distances.capacity()
                + self.offsets.capacity()
                + self.keys.times.capacity())
                * size_of::<f64>()
            + self.keys.splines.capacity() * size_of::<[f64; 4]>()
    }
}
