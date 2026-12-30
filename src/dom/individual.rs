//! CSS Transforms 2 §Individual transform properties. A missing transform
//! differs from an identity transform (stacking contexts and containing
//! blocks). Expand it only when combining with a non-empty endpoint.
//! Keep percentages unresolved until the transform reference box is known.

use super::{Dom, NodeId, PseudoEl, css_transform_number, cssom::css_number, properties};
use crate::layout2::transform::components;
use crate::layout2::value::{Len, Node as Length, Vp};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Individual {
    None,
    Translate { xy: [Offset; 2], z: f32 },
    Scale([f32; 3]),
    Rotate { axis: [f32; 3], degrees: f32 },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Offset {
    px: f32,
    percent: f32,
    // 0% remains distinguishable from a trailing, omissible 0px.
    has_percentage: bool,
}

fn num(value: f32) -> String {
    if value == 0. {
        return "0".into();
    }
    // Use the shortest round-trip representation directly for the
    // common case. Round longer fractional components as in CSSOM.
    let text = value.to_string();
    if !value.is_finite() || text.split_once('.').is_some_and(|(_, f)| f.len() > 6) {
        css_number(f64::from(value))
    } else {
        text
    }
}

impl Offset {
    fn parse(dom: &Dom, id: NodeId, pseudo: Option<PseudoEl>, text: &str, vp: Vp) -> Option<Self> {
        let literal = |value: &str| value.parse::<f32>().ok().filter(|v| v.is_finite());
        if let Some(percent) = text.strip_suffix('%').and_then(literal) {
            return Some(Self {
                px: 0.,
                percent,
                has_percentage: true,
            });
        }
        if let Some(px) = text.strip_suffix("px").and_then(literal) {
            return Some(Self {
                px,
                ..Self::default()
            });
        }
        if text == "0" {
            return Some(Self::default());
        }
        let units = match pseudo {
            Some(which) => crate::layout2::pseudo_units(dom, id, which),
            None => crate::layout2::Units::of(dom, id),
        };
        match Len::parse(text, units, vp)? {
            Len::Val(Length::Lin { k, b }) => Some(Self {
                px: b,
                percent: k * 100.,
                has_percentage: k != 0. || text.contains('%'),
            }),
            _ => None,
        }
    }

    fn css(self) -> String {
        if !self.has_percentage {
            format!("{}px", num(self.px))
        } else if self.px == 0. {
            format!("{}%", num(self.percent))
        } else {
            let sign = if self.px < 0. { '-' } else { '+' };
            format!(
                "calc({}% {sign} {}px)",
                num(self.percent),
                num(self.px.abs())
            )
        }
    }
}

fn numeric(text: &str) -> Option<f32> {
    css_transform_number(text, false, false)
}

/// The angle may precede or follow the axis. Distinguish the first
/// number of an axis from an angle, including when both are zero.
fn rotation_parts<'a>(parts: &[&'a str]) -> Option<([f32; 3], &'a str)> {
    let first = *parts.first()?;
    let (angle, vector) = if parts.len() == 1
        || (numeric(first).is_none() && css_transform_number(first, true, false).is_some())
    {
        (first, &parts[1..])
    } else {
        (*parts.last()?, &parts[..parts.len() - 1])
    };
    let axis = match vector {
        [] => [0., 0., 1.],
        [key] if key.eq_ignore_ascii_case("x") => [1., 0., 0.],
        [key] if key.eq_ignore_ascii_case("y") => [0., 1., 0.],
        [key] if key.eq_ignore_ascii_case("z") => [0., 0., 1.],
        [x, y, z] => [numeric(x)?, numeric(y)?, numeric(z)?],
        _ => return None,
    };
    Some((axis, angle))
}

pub(crate) fn rotation(text: &str) -> Option<([f32; 3], f32)> {
    let (axis, angle) = rotation_parts(&components(text)?)?;
    Some((axis, css_transform_number(angle, true, false)?))
}

fn rotation_css(axis: [f32; 3], mut angle: String) -> String {
    let [x, y, z] = axis;
    let (label, negative) = match (x, y, z) {
        (x, 0., 0.) if x != 0. => ("x ", x < 0.),
        (0., y, 0.) if y != 0. => ("y ", y < 0.),
        (0., 0., z) if z != 0. => ("", z < 0.),
        _ => return format!("{} {} {} {angle}", num(x), num(y), num(z)),
    };
    if negative {
        angle = if let Some(positive) = angle.strip_prefix('-') {
            positive.to_string()
        } else if angle.contains('(') {
            format!("calc(-1 * {angle})")
        } else if css_transform_number(&angle, true, false) == Some(0.) {
            angle
        } else {
            format!("-{}", angle.trim_start_matches('+'))
        };
    }
    format!("{label}{angle}")
}

fn scale_css([x, y, z]: [String; 3]) -> String {
    if z != "1" {
        format!("{x} {y} {z}")
    } else if x != y {
        format!("{x} {y}")
    } else {
        x
    }
}

fn translate_css([x, y, z]: [String; 3]) -> String {
    if z != "0px" {
        format!("{x} {y} {z}")
    } else if y != "0px" {
        format!("{x} {y}")
    } else {
        x
    }
}

/// CSSOM serialization retains specified angle and length units and
/// calculation wrappers. At computed-value time the units are canonical.
pub(super) fn specified(name: &str, text: &str) -> Option<String> {
    if text.eq_ignore_ascii_case("none") {
        return Some("none".into());
    }
    if text.contains("var(") || text.contains("env(") || super::wide_keyword(text).is_some() {
        return None;
    }
    let parts = components(text)?;
    match name {
        "rotate" => {
            let (axis, angle) = rotation_parts(&parts)?;
            css_transform_number(angle, true, false)?;
            Some(rotation_css(axis, angle.to_string()))
        }
        "scale" if (1..=3).contains(&parts.len()) => {
            let component = |s: &str| {
                if s.contains('(') {
                    let kind = if s.contains('%') {
                        properties::Kind::Percentage
                    } else {
                        properties::Kind::Number
                    };
                    if let Some(value) = properties::specified_math(s, &kind) {
                        return Some(value);
                    }
                    return Some(s.to_string());
                }
                css_transform_number(s, false, true).map(num)
            };
            let x = component(parts[0])?;
            let y = parts
                .get(1)
                .map_or_else(|| Some(x.clone()), |s| component(s))?;
            let z = parts
                .get(2)
                .map_or_else(|| Some("1".into()), |s| component(s))?;
            Some(scale_css([x, y, z]))
        }
        "translate" if (1..=3).contains(&parts.len()) => {
            let mut coords = [String::new(), "0px".into(), "0px".into()];
            for (i, c) in parts.into_iter().enumerate() {
                coords[i] = if c.parse::<f64>() == Ok(0.) {
                    "0px".into()
                } else if c.contains('(') {
                    properties::specified_math(c, &properties::Kind::LengthPercentage)
                        .unwrap_or_else(|| c.to_string())
                } else {
                    c.to_string()
                };
            }
            Some(translate_css(coords))
        }
        _ => None,
    }
}

impl Individual {
    pub(super) fn parse(
        dom: &Dom,
        id: NodeId,
        pseudo: Option<PseudoEl>,
        name: &str,
        text: &str,
        vp: Vp,
    ) -> Option<Self> {
        if text.eq_ignore_ascii_case("none") {
            return Some(Self::None);
        }
        if name == "rotate" {
            let (axis, degrees) = rotation(text)?;
            return Some(Self::Rotate { axis, degrees });
        }
        let parts = components(text)?;
        if !(1..=3).contains(&parts.len()) {
            return None;
        }
        match name {
            "scale" => {
                let scale = |s: &str| css_transform_number(s, false, true);
                let x = scale(parts[0])?;
                let y = parts.get(1).map_or(Some(x), |s| scale(s))?;
                let z = parts.get(2).map_or(Some(1.), |s| scale(s))?;
                Some(Self::Scale([x, y, z]))
            }
            "translate" => {
                let mut xyz = [Offset::default(); 3];
                for (axis, part) in parts.into_iter().enumerate() {
                    xyz[axis] = Offset::parse(dom, id, pseudo, part, vp)?;
                }
                (!xyz[2].has_percentage).then_some(Self::Translate {
                    xy: [xyz[0], xyz[1]],
                    z: xyz[2].px,
                })
            }
            _ => None,
        }
    }

    pub(super) fn css(self) -> String {
        match self {
            Self::None => "none".into(),
            Self::Scale(v) => scale_css(v.map(num)),
            Self::Translate { xy, z } => {
                translate_css([xy[0].css(), xy[1].css(), format!("{}px", num(z))])
            }
            Self::Rotate { axis, degrees } => rotation_css(axis, format!("{}deg", num(degrees))),
        }
    }

    fn identity(self) -> Self {
        match self {
            Self::Scale(_) => Self::Scale([1.; 3]),
            Self::Translate { .. } => Self::Translate {
                xy: [Offset::default(); 2],
                z: 0.,
            },
            Self::Rotate { axis, .. } => Self::Rotate { axis, degrees: 0. },
            Self::None => Self::None,
        }
    }

    // An interpolation carries a progress (including extrapolation).
    // Composition has no progress and combines complete endpoint values.
    pub(super) fn combine(
        self,
        other: Self,
        progress: Option<f32>,
        accumulate: bool,
    ) -> Option<Self> {
        let (a, b) = match (self, other) {
            (Self::None, Self::None) => return Some(Self::None),
            (Self::None, b) => (b.identity(), b),
            (a, Self::None) => (a, a.identity()),
            pair => pair,
        };
        let linear = |x: f32, y: f32| progress.map_or(x + y, |t| x + (y - x) * t);
        Some(match (a, b) {
            (Self::Scale(x), Self::Scale(y)) => Self::Scale(std::array::from_fn(|i| {
                if progress.is_some() {
                    linear(x[i], y[i])
                } else if accumulate {
                    x[i] + y[i] - 1.
                } else {
                    x[i] * y[i]
                }
            })),
            (Self::Translate { xy: x, z: a }, Self::Translate { xy: y, z: b }) => Self::Translate {
                xy: std::array::from_fn(|i| Offset {
                    px: linear(x[i].px, y[i].px),
                    percent: linear(x[i].percent, y[i].percent),
                    has_percentage: x[i].has_percentage || y[i].has_percentage,
                }),
                z: linear(a, b),
            },
            (
                Self::Rotate {
                    axis: a,
                    degrees: x,
                },
                Self::Rotate {
                    axis: b,
                    degrees: y,
                },
            ) => combine_rotations(a, x, b, y, progress),
            _ => return None,
        })
    }
}

fn unit(axis: [f32; 3]) -> Option<[f64; 3]> {
    let [x, y, z] = axis.map(f64::from);
    let length = x.hypot(y).hypot(z);
    if length == 0. {
        return None;
    }
    Some([x / length, y / length, z / length])
}

// CSS Transforms 2 §Interpolation of primitives and §13.1.2. Retain
// full turns about a shared axis. Interpolate different axes on the
// unit quaternion sphere and compose rotations in application order.
fn combine_rotations(
    a: [f32; 3],
    x: f32,
    b: [f32; 3],
    y: f32,
    progress: Option<f32>,
) -> Individual {
    let (a, x) = unit(a).map_or(([0., 0., 1.], 0.), |axis| (axis, x));
    let (b, y) = unit(b).map_or(([0., 0., 1.], 0.), |axis| (axis, y));
    let same_axis = a.iter().zip(b).all(|(x, y)| (*x - y).abs() < 1e-12);
    let opposite = a.iter().zip(b).all(|(x, y)| (*x + y).abs() < 1e-12);
    if x == 0. || y == 0. || same_axis || opposite {
        let axis = if x == 0. { b } else { a };
        let y = if x != 0. && opposite { -y } else { y };
        let degrees = progress.map_or(x + y, |t| x + (y - x) * t);
        return Individual::Rotate {
            axis: axis.map(|v| v as f32),
            degrees,
        };
    }
    let quaternion = |[x, y, z]: [f64; 3], degrees: f32| {
        let (s, c) = (f64::from(degrees).to_radians() * 0.5).sin_cos();
        // CSS Transforms 2 #decomposing-a-3d-matrix chooses the
        // nonnegative square root for w. For a pure rotation we can
        // choose this representative without constructing the matrix.
        // Keep full turns in the common-axis numeric path above.
        if progress.is_some() && c < 0. {
            [-s * x, -s * y, -s * z, -c]
        } else {
            [s * x, s * y, s * z, c]
        }
    };
    let a = quaternion(a, x);
    let b = quaternion(b, y);
    let [x, y, z, w] = if let Some(t) = progress {
        let dot = a
            .iter()
            .zip(b)
            .map(|(x, y)| x * y)
            .sum::<f64>()
            .clamp(-1., 1.);
        if dot.abs() == 1. {
            a
        } else {
            let theta = dot.acos() * f64::from(t);
            let v = theta.sin() / (1. - dot * dot).sqrt();
            let u = theta.cos() - dot * v;
            std::array::from_fn(|i| u * a[i] + v * b[i])
        }
    } else {
        let [x, y, z, w] = a;
        let [u, v, s, t] = b;
        [
            w * u + x * t + y * s - z * v,
            w * v - x * s + y * t + z * u,
            w * s + x * v - y * u + z * t,
            w * t - x * u - y * v - z * s,
        ]
    };
    let magnitude = x.hypot(y).hypot(z);
    if magnitude <= 1e-12 {
        return Individual::Rotate {
            axis: [0., 0., 1.],
            degrees: 0.,
        };
    }
    let axis = [x, y, z].map(|v| {
        if v.abs() < 1e-12 {
            0.
        } else {
            (v / magnitude) as f32
        }
    });
    Individual::Rotate {
        axis,
        degrees: (2. * magnitude.atan2(w).to_degrees()) as f32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(name: &str, value: &str) -> Individual {
        let dom = Dom::parse_document("<main id=m style='font-size:20px'></main>");
        let node = dom.get_by_id("m").unwrap();
        Individual::parse(&dom, node, None, name, value, Vp { w: 800., h: 600. }).unwrap()
    }

    #[test]
    fn individual_transforms_use_identity_defaults_and_keep_the_percentage_basis() {
        let mix = |name: &str, a: &str, b: &str, t| {
            parse(name, a)
                .combine(parse(name, b), Some(t), false)
                .unwrap()
                .css()
        };
        assert_eq!(
            mix("translate", "0%", "80px 12px", 0.5),
            "calc(0% + 40px) 6px"
        );
        assert_eq!(
            mix("translate", "2em 25% 40px", "60% -100px", 0.5),
            "calc(30% + 20px) calc(12.5% - 50px) 20px"
        );
        assert_eq!(mix("scale", "none", "300%", 0.5), "2");
        assert_eq!(mix("scale", "2 4 8", "3", 1.5), "3.5 2.5 -2.5");
        assert_eq!(mix("rotate", "none", "y 2turn", 0.25), "y 180deg");
        assert_eq!(mix("rotate", "none", "none", 0.5), "none");
        assert_eq!(mix("rotate", "100deg", "x 0deg", 0.5), "50deg");
    }

    #[test]
    fn individual_transforms_interpolate_complete_turns_on_a_different_axis() {
        let rotation = |value| parse("rotate", value);
        let start = rotation("1 2 3 90deg")
            .combine(rotation("2 4 6 270deg"), None, false)
            .unwrap();
        for (axis, expected) in [
            ("y 100deg", "y 25deg"),
            ("none", "0.267261 0.534522 0.801784 270deg"),
        ] {
            assert_eq!(
                start
                    .combine(rotation(axis), Some(0.25), false)
                    .unwrap()
                    .css(),
                expected
            );
        }
        let a = rotation("x 270deg").combine(rotation("y 100deg"), Some(0.5), false);
        let b = rotation("x -90deg").combine(rotation("y 100deg"), Some(0.5), false);
        assert_eq!(a, b);
    }

    #[test]
    fn individual_transforms_compose_scale_distinctly_and_follow_rotation_order() {
        let a = parse("scale", "2 4 1");
        let b = parse("scale", "-3 2 4");
        assert_eq!(a.combine(b, None, false).unwrap().css(), "-6 8 4");
        assert_eq!(a.combine(b, None, true).unwrap().css(), "-2 5 4");
        let x = parse("rotate", "x 90deg");
        let y = parse("rotate", "y 90deg");
        assert_eq!(
            x.combine(y, None, false).unwrap().css(),
            "0.57735 0.57735 0.57735 120deg"
        );
        assert_eq!(
            y.combine(x, None, false).unwrap().css(),
            "0.57735 0.57735 -0.57735 120deg"
        );
        let Some(Individual::Rotate { axis, degrees }) = x.combine(y, Some(0.5), false) else {
            panic!()
        };
        assert_eq!(
            axis,
            [
                std::f32::consts::FRAC_1_SQRT_2,
                std::f32::consts::FRAC_1_SQRT_2,
                0.
            ]
        );
        assert!((degrees - 70.52878).abs() < 0.0001);
    }
}
