//! CSS Transforms 1 #interpolation-of-transforms and Transforms 2
//! #interpolation-of-transform-functions / #matrix-interpolation (CSSWG
//! snapshot 81c27f686901). Preserve the function list and percentage basis;
//! `none` and the shorter list pad with the identity functions matching the
//! longer list. Pairs sharing a primitive interpolate numerically (rotations
//! keep their authored turns); from the first pair that does not, the rest of
//! each list composes into a 4x4 matrix and interpolates by decomposition.
//!
//! A remainder holding a percentage translation cannot be composed until
//! layout knows the reference box (CSS Transforms 1 #transform-box): its
//! interpolation is deferred. The computed value keeps both remainders and
//! the progress (`-trust-interpolate-matrix()`, an internal function author
//! style sheets cannot declare), and `layout2::transform` composes,
//! decomposes and interpolates them against the box, as Gecko's
//! `interpolatematrix()` does.
use std::sync::Arc;

use super::{Len, Length, Linear, Vp};
use crate::render::matrix3d::{self, Matrix3d};

#[derive(Clone, Debug, PartialEq)]
pub(in crate::dom) struct Transform(Vec<Function>);

/// Transforms 1/2 #interpolation-of-transform-functions. Keep matching
/// names and arities for author-visible computed values. Geometry and
/// compositor math can share canonical primitives regardless of spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Form {
    Canonical,
    Translate,
    TranslateX,
    TranslateY,
    TranslateZ,
    Scale,
    ScaleX,
    ScaleY,
    ScaleZ,
    RotateX,
    RotateY,
    RotateZ,
    Skew,
    SkewX,
    SkewY,
}
impl Form {
    fn parse(name: &str, arity: usize) -> Self {
        if arity != 1 {
            return Self::Canonical;
        }
        match name {
            "translate" => Self::Translate,
            "translatex" => Self::TranslateX,
            "translatey" => Self::TranslateY,
            "translatez" => Self::TranslateZ,
            "scale" => Self::Scale,
            "scalex" => Self::ScaleX,
            "scaley" => Self::ScaleY,
            "scalez" => Self::ScaleZ,
            "rotatex" => Self::RotateX,
            "rotatey" => Self::RotateY,
            "rotatez" => Self::RotateZ,
            "skew" => Self::Skew,
            "skewx" => Self::SkewX,
            "skewy" => Self::SkewY,
            _ => Self::Canonical,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Function {
    primitive: Primitive,
    form: Form,
}
impl Function {
    fn identity(&self) -> Self {
        Self {
            primitive: self.primitive.identity(),
            form: self.form,
        }
    }
    fn computed_css(&self) -> String {
        match (self.form, &self.primitive) {
            (Form::Translate, Primitive::Translate(x, _)) => format!("translate({})", x.css(0)),
            (Form::TranslateX, Primitive::Translate(x, _)) => format!("translateX({})", x.css(0)),
            (Form::TranslateY, Primitive::Translate(_, y)) => format!("translateY({})", y.css(0)),
            (Form::TranslateZ, Primitive::Translate3d(_, _, z)) => format!("translateZ({z}px)"),
            (Form::Scale, Primitive::Scale(x, _)) => format!("scale({x})"),
            (Form::ScaleX, Primitive::Scale(x, _)) => format!("scaleX({x})"),
            (Form::ScaleY, Primitive::Scale(_, y)) => format!("scaleY({y})"),
            (Form::ScaleZ, Primitive::Scale3d(_, _, z)) => format!("scaleZ({z})"),
            (Form::RotateX, Primitive::Rotate3d(_, a)) => format!("rotateX({a}deg)"),
            (Form::RotateY, Primitive::Rotate3d(_, a)) => format!("rotateY({a}deg)"),
            (Form::RotateZ, Primitive::Rotate(a)) => format!("rotateZ({a}deg)"),
            (Form::Skew, Primitive::Skew(x, _)) => format!("skew({x}deg)"),
            (Form::SkewX, Primitive::Skew(x, _)) => format!("skewX({x}deg)"),
            (Form::SkewY, Primitive::Skew(_, y)) => format!("skewY({y}deg)"),
            _ => self.primitive.css(),
        }
    }
}

fn bounded(items: &[Function], budget: &mut usize, depth: u8) -> bool {
    if items.len() > *budget || depth >= 32 {
        return false;
    }
    *budget -= items.len();
    items.iter().all(|f| match &f.primitive {
        Primitive::Deferred(d) => {
            bounded(&d.from, budget, depth + 1) && bounded(&d.to, budget, depth + 1)
        }
        _ => true,
    })
}

/// A matrix interpolation deferred until the reference box is known.
#[derive(Clone, Debug, PartialEq)]
struct Deferred {
    from: Vec<Function>,
    to: Vec<Function>,
    /// None accumulates the matrices; Some interpolates them.
    progress: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
enum Primitive {
    Translate(Linear, Linear),
    /// `translate3d()`; the z component is an absolute length in px.
    Translate3d(Linear, Linear, f32),
    Scale(f32, f32),
    Scale3d(f32, f32, f32),
    /// Degrees.
    Rotate(f32),
    /// `rotate3d()` about an axis, degrees.
    Rotate3d([f32; 3], f32),
    Skew(f32, f32),
    /// `perspective()`: its depth in px, infinite for `none`.
    Perspective(f32),
    /// `matrix()`/`matrix3d()`, and interpolated matrix remainders.
    Matrix(Matrix3d),
    /// An interpolated matrix remainder whose composition needs the
    /// reference box.
    Deferred(Arc<Deferred>),
}

/// Transforms 2 #transform-primitives.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Translate,
    Scale,
    Rotate,
    Skew,
    Matrix,
}

impl Primitive {
    fn family(&self) -> Family {
        match self {
            Self::Translate(..) | Self::Translate3d(..) => Family::Translate,
            Self::Scale(..) | Self::Scale3d(..) => Family::Scale,
            Self::Rotate(_) | Self::Rotate3d(..) => Family::Rotate,
            Self::Skew(..) => Family::Skew,
            // `matrix()`, `matrix3d()` and `perspective()` interpolate as
            // matrices.
            Self::Perspective(_) | Self::Matrix(_) | Self::Deferred(_) => Family::Matrix,
        }
    }

    fn identity(&self) -> Self {
        let zero = Linear { px: 0., pct: 0. };
        match self {
            Self::Translate(..) => Self::Translate(zero, zero),
            Self::Translate3d(..) => Self::Translate3d(zero, zero, 0.),
            Self::Scale(..) => Self::Scale(1., 1.),
            Self::Scale3d(..) => Self::Scale3d(1., 1., 1.),
            Self::Rotate(_) => Self::Rotate(0.),
            Self::Rotate3d(axis, _) => Self::Rotate3d(*axis, 0.),
            Self::Skew(..) => Self::Skew(0., 0.),
            Self::Perspective(_) => Self::Perspective(f32::INFINITY),
            Self::Matrix(_) | Self::Deferred(_) => Self::Matrix(matrix3d::IDENTITY),
        }
    }

    /// The 4x4 matrix, when no percentage needs a reference box.
    fn matrix(&self) -> Option<Matrix3d> {
        let absolute = |l: Linear| (l.pct == 0.).then_some(l.px);
        Some(match self {
            Self::Translate(x, y) => matrix3d::translate(absolute(*x)?, absolute(*y)?, 0.),
            Self::Translate3d(x, y, z) => matrix3d::translate(absolute(*x)?, absolute(*y)?, *z),
            Self::Scale(x, y) => matrix3d::scale(*x, *y, 1.),
            Self::Scale3d(x, y, z) => matrix3d::scale(*x, *y, *z),
            Self::Rotate(a) => matrix3d::rotate(0., 0., 1., a.to_radians()),
            Self::Rotate3d([x, y, z], a) => matrix3d::rotate(*x, *y, *z, a.to_radians()),
            Self::Skew(x, y) => {
                let mut m = matrix3d::IDENTITY;
                m[4] = x.to_radians().tan();
                m[1] = y.to_radians().tan();
                m
            }
            Self::Perspective(depth) => matrix3d::perspective(*depth),
            Self::Matrix(m) => *m,
            Self::Deferred(_) => return None,
        })
    }

    /// Interpolate a pair sharing a primitive (Transforms 2
    /// #interpolation-of-transform-functions); `None` for other pairs and
    /// for matrices that cannot be composed or decomposed.
    fn mix(&self, end: &Self, t: f32) -> Option<Self> {
        if self.family() != end.family() {
            return None;
        }
        let mix = |a: f32, b: f32| a + (b - a) * t;
        Some(match (self, end) {
            (Self::Translate(x, y), Self::Translate(u, v)) => {
                Self::Translate(x.mix(*u, t), y.mix(*v, t))
            }
            (Self::Scale(x, y), Self::Scale(u, v)) => Self::Scale(mix(*x, *u), mix(*y, *v)),
            (Self::Rotate(x), Self::Rotate(y)) => Self::Rotate(mix(*x, *y)),
            (Self::Skew(x, y), Self::Skew(u, v)) => Self::Skew(mix(*x, *u), mix(*y, *v)),
            // A 2D and a 3D function share the 3D primitive.
            _ if self.family() == Family::Translate => {
                let (x0, y0, z0) = self.translation3d();
                let (x1, y1, z1) = end.translation3d();
                Self::Translate3d(x0.mix(x1, t), y0.mix(y1, t), mix(z0, z1))
            }
            _ if self.family() == Family::Scale => {
                let [x0, y0, z0] = self.scale3d();
                let [x1, y1, z1] = end.scale3d();
                Self::Scale3d(mix(x0, x1), mix(y0, y1), mix(z0, z1))
            }
            _ if self.family() == Family::Rotate => {
                let (axis0, a0) = self.rotation3d();
                let (axis1, a1) = end.rotation3d();
                let normalize = |[x, y, z]: [f32; 3]| {
                    let length = (x * x + y * y + z * z).sqrt();
                    if length == 0. {
                        [0., 0., 1.]
                    } else {
                        [x / length, y / length, z / length]
                    }
                };
                let (n0, n1) = (normalize(axis0), normalize(axis1));
                let same = n0.iter().zip(n1).all(|(a, b)| (a - b).abs() < 1e-6);
                if !same && a0 != 0. && a1 != 0. {
                    return Some(Self::Matrix(matrix3d::interpolate(
                        &self.matrix()?,
                        &end.matrix()?,
                        t,
                    )?));
                }
                let axis = if a0 != 0. {
                    n0
                } else if a1 != 0. {
                    n1
                } else {
                    [0., 0., 1.]
                };
                Self::Rotate3d(axis, mix(a0, a1))
            }
            _ => Self::Matrix(interpolate_matrices(&self.matrix()?, &end.matrix()?, t)?),
        })
    }

    fn translation3d(&self) -> (Linear, Linear, f32) {
        match *self {
            Self::Translate(x, y) => (x, y, 0.),
            Self::Translate3d(x, y, z) => (x, y, z),
            _ => unreachable!("translate primitive"),
        }
    }

    fn accumulate(&self, end: &Self) -> Option<Self> {
        if self.family() != end.family() {
            return None;
        }
        let add = |a: Linear, b: Linear| Linear {
            px: a.px + b.px,
            pct: a.pct + b.pct,
        };
        Some(match (self, end) {
            (Self::Translate(x, y), Self::Translate(u, v)) => {
                Self::Translate(add(*x, *u), add(*y, *v))
            }
            (Self::Scale(x, y), Self::Scale(u, v)) => Self::Scale(x + u - 1., y + v - 1.),
            (Self::Rotate(x), Self::Rotate(y)) => Self::Rotate(x + y),
            (Self::Skew(x, y), Self::Skew(u, v)) => Self::Skew(x + u, y + v),
            _ if self.family() == Family::Translate => {
                let (x, y, z) = self.translation3d();
                let (u, v, w) = end.translation3d();
                Self::Translate3d(add(x, u), add(y, v), z + w)
            }
            _ if self.family() == Family::Scale => {
                let [x, y, z] = self.scale3d();
                let [u, v, w] = end.scale3d();
                Self::Scale3d(x + u - 1., y + v - 1., z + w - 1.)
            }
            _ if self.family() == Family::Rotate => match self.mix(end, 0.5)? {
                Self::Rotate3d(axis, angle) => Self::Rotate3d(axis, angle * 2.),
                _ => return None,
            },
            _ => Self::Matrix(matrix3d::accumulate(&self.matrix()?, &end.matrix()?)),
        })
    }

    fn scale3d(&self) -> [f32; 3] {
        match *self {
            Self::Scale(x, y) => [x, y, 1.],
            Self::Scale3d(x, y, z) => [x, y, z],
            _ => unreachable!("scale primitive"),
        }
    }

    fn rotation3d(&self) -> ([f32; 3], f32) {
        match *self {
            Self::Rotate(a) => ([0., 0., 1.], a),
            Self::Rotate3d(axis, a) => (axis, a),
            _ => unreachable!("rotate primitive"),
        }
    }

    fn css(&self) -> String {
        let number = |v: f32| {
            let text = format!("{v:.6}");
            let text = text.trim_end_matches('0').trim_end_matches('.');
            if text == "-0" {
                "0".to_string()
            } else {
                text.to_string()
            }
        };
        match *self {
            Self::Translate(x, y) => format!("translate({}, {})", x.css(0), y.css(0)),
            Self::Translate3d(x, y, z) => {
                format!("translate3d({}, {}, {}px)", x.css(0), y.css(0), number(z))
            }
            Self::Scale(x, y) => format!("scale({x}, {y})"),
            Self::Scale3d(x, y, z) => format!("scale3d({x}, {y}, {z})"),
            Self::Rotate(a) => format!("rotate({a}deg)"),
            Self::Rotate3d([x, y, z], a) => format!("rotate3d({x}, {y}, {z}, {a}deg)"),
            Self::Skew(x, y) => format!("skew({x}deg, {y}deg)"),
            Self::Perspective(depth) if depth.is_infinite() => "perspective(none)".into(),
            Self::Perspective(depth) => format!("perspective({}px)", number(depth)),
            Self::Matrix(m) if matrix3d::is_2d(&m) => format!(
                "matrix({}, {}, {}, {}, {}, {})",
                number(m[0]),
                number(m[1]),
                number(m[4]),
                number(m[5]),
                number(m[12]),
                number(m[13])
            ),
            Self::Matrix(m) => format!(
                "matrix3d({})",
                m.iter().map(|v| number(*v)).collect::<Vec<_>>().join(", ")
            ),
            // `layout2::transform` resolves the remainders against the
            // reference box; an empty remainder is `none`.
            Self::Deferred(ref deferred) => {
                let list = |list: &[Function]| {
                    if list.is_empty() {
                        "none".to_owned()
                    } else {
                        list.iter()
                            .map(|f| f.primitive.css())
                            .collect::<Vec<_>>()
                            .join(" ")
                    }
                };
                match deferred.progress {
                    Some(progress) => format!(
                        "{}({}, {}, {})",
                        crate::layout2::DEFERRED_TRANSFORM_INTERPOLATION,
                        number(progress),
                        list(&deferred.from),
                        list(&deferred.to)
                    ),
                    None => format!(
                        "{}({}, {})",
                        crate::layout2::DEFERRED_TRANSFORM_ACCUMULATION,
                        list(&deferred.from),
                        list(&deferred.to)
                    ),
                }
            }
        }
    }
}

/// Transforms 2 #matrix-interpolation; two 2D matrices decompose in two
/// dimensions (Transforms 1 #decomposing-a-2d-matrix).
fn interpolate_matrices(a: &Matrix3d, b: &Matrix3d, t: f32) -> Option<Matrix3d> {
    if matrix3d::is_2d(a) && matrix3d::is_2d(b) {
        let flat = |m: &Matrix3d| crate::render::Affine2d([m[0], m[1], m[4], m[5], m[12], m[13]]);
        return Some(matrix3d::from_affine(crate::render::interpolate_matrices(
            flat(a),
            flat(b),
            t,
        )));
    }
    matrix3d::interpolate(a, b, t)
}

impl Transform {
    /// CSS Transforms 2 #3d-transform-rendering: affine 3D transforms on a
    /// flat box can be composed in 3D and projected once into its parent.
    /// Projective matrices need a renderer that represents a homography.
    pub(in crate::dom) fn affine(&self) -> bool {
        fn affine(primitives: &[Function]) -> bool {
            primitives.iter().all(|f| match &f.primitive {
                Primitive::Perspective(depth) => depth.is_infinite(),
                Primitive::Matrix(m) => m[3] == 0. && m[7] == 0. && m[11] == 0. && m[15] == 1.,
                Primitive::Deferred(value) => affine(&value.from) && affine(&value.to),
                _ => true,
            })
        }
        affine(&self.0)
    }

    /// Parse a computed `transform` with the target's font-relative
    /// `units`.
    pub(in crate::dom) fn parse(value: &str, units: crate::layout2::Units, vp: Vp) -> Option<Self> {
        if value.eq_ignore_ascii_case("none") {
            return Some(Self(Vec::new()));
        }
        let mut result = Vec::new();
        let mut rest = value.trim();
        let length = |v: &str| match Len::parse(v, units, vp)? {
            Len::Val(Length::Lin { k, b }) => Some(Linear {
                px: b,
                pct: k.unwrap_or(0.),
            }),
            _ => None,
        };
        // A z offset or depth: a length that cannot be a percentage.
        let absolute = |v: &str| {
            length(v)
                .filter(|l| l.pct == 0. && !v.contains('%'))
                .map(|l| l.px)
        };
        let number = |v: &str| v.trim().parse::<f32>().ok().filter(|v| v.is_finite());
        let angle = |v: &str| {
            let v = v.trim();
            for (unit, factor) in [
                ("deg", 1.),
                ("grad", 0.9),
                ("rad", 180. / std::f32::consts::PI),
                ("turn", 360.),
            ] {
                if let Some(v) = v.strip_suffix(unit) {
                    return number(v).map(|v| v * factor);
                }
            }
            number(v).filter(|v| *v == 0.)
        };
        while !rest.is_empty() {
            // Bound retained transition state even for hostile declarations.
            if result.len() >= 128 {
                return None;
            }
            let open = rest.find('(')?;
            let name = rest[..open].trim().to_ascii_lowercase();
            let mut depth = 0;
            let close = rest[open..].char_indices().find_map(|(i, c)| {
                if c == '(' {
                    depth += 1;
                }
                if c == ')' {
                    depth -= 1;
                    if depth == 0 {
                        return Some(open + i);
                    }
                }
                None
            })?;
            let args = crate::layout2::value::split_args(&rest[open + 1..close]);
            let first = *args.first()?;
            let second = args.get(1).copied();
            let zero = Linear { px: 0., pct: 0. };
            let primitive = match name.as_str() {
                crate::layout2::DEFERRED_TRANSFORM_INTERPOLATION if args.len() == 3 => {
                    Primitive::Deferred(Arc::new(Deferred {
                        from: Self::parse(args[1], units, vp)?.0,
                        to: Self::parse(args[2], units, vp)?.0,
                        progress: Some(number(first)?),
                    }))
                }
                crate::layout2::DEFERRED_TRANSFORM_ACCUMULATION if args.len() == 2 => {
                    Primitive::Deferred(Arc::new(Deferred {
                        from: Self::parse(first, units, vp)?.0,
                        to: Self::parse(args[1], units, vp)?.0,
                        progress: None,
                    }))
                }
                "translate" if args.len() <= 2 => {
                    Primitive::Translate(length(first)?, length(second.unwrap_or("0"))?)
                }
                "translatex" if args.len() == 1 => Primitive::Translate(length(first)?, zero),
                "translatey" if args.len() == 1 => Primitive::Translate(zero, length(first)?),
                "translatez" if args.len() == 1 => {
                    Primitive::Translate3d(zero, zero, absolute(first)?)
                }
                "translate3d" if args.len() == 3 => {
                    Primitive::Translate3d(length(first)?, length(second?)?, absolute(args[2])?)
                }
                "scale" if args.len() <= 2 => {
                    Primitive::Scale(number(first)?, number(second.unwrap_or(first))?)
                }
                "scalex" if args.len() == 1 => Primitive::Scale(number(first)?, 1.),
                "scaley" if args.len() == 1 => Primitive::Scale(1., number(first)?),
                "scalez" if args.len() == 1 => Primitive::Scale3d(1., 1., number(first)?),
                "scale3d" if args.len() == 3 => {
                    Primitive::Scale3d(number(first)?, number(second?)?, number(args[2])?)
                }
                "rotate" | "rotatez" if args.len() == 1 => Primitive::Rotate(angle(first)?),
                "rotatex" if args.len() == 1 => Primitive::Rotate3d([1., 0., 0.], angle(first)?),
                "rotatey" if args.len() == 1 => Primitive::Rotate3d([0., 1., 0.], angle(first)?),
                "rotate3d" if args.len() == 4 => Primitive::Rotate3d(
                    [number(first)?, number(second?)?, number(args[2])?],
                    angle(args[3])?,
                ),
                "skew" if args.len() <= 2 => {
                    Primitive::Skew(angle(first)?, angle(second.unwrap_or("0"))?)
                }
                "skewx" if args.len() == 1 => Primitive::Skew(angle(first)?, 0.),
                "skewy" if args.len() == 1 => Primitive::Skew(0., angle(first)?),
                "perspective" if args.len() == 1 => {
                    Primitive::Perspective(if first.trim().eq_ignore_ascii_case("none") {
                        f32::INFINITY
                    } else {
                        absolute(first).filter(|depth| *depth >= 0.)?
                    })
                }
                "matrix" if args.len() == 6 => {
                    let v = args.iter().map(|a| number(a)).collect::<Option<Vec<_>>>()?;
                    let mut m = matrix3d::IDENTITY;
                    [m[0], m[1], m[4], m[5], m[12], m[13]] = [v[0], v[1], v[2], v[3], v[4], v[5]];
                    Primitive::Matrix(m)
                }
                "matrix3d" if args.len() == 16 => {
                    let v = args.iter().map(|a| number(a)).collect::<Option<Vec<_>>>()?;
                    Primitive::Matrix(std::array::from_fn(|i| v[i]))
                }
                _ => return None,
            };
            result.push(Function {
                primitive,
                form: Form::parse(&name, args.len()),
            });
            rest = rest[close + 1..].trim_start();
        }
        Some(Self(result))
    }

    /// CSS Transforms 1 #interpolation-of-transforms at `t`. `None` when
    /// a remainder needs matrix interpolation but cannot be composed (a
    /// percentage translation, whose reference box only layout knows) or
    /// decomposed (a singular matrix).
    pub(in crate::dom) fn interpolate(&self, end: &Self, t: f32) -> Option<Self> {
        self.combine(end, Some(t))
    }

    /// Pair functions directly. A missing term has the other term's
    /// identity, including its function name. No padded input lists are
    /// allocated on the per-frame path.
    fn combine(&self, end: &Self, progress: Option<f32>) -> Option<Self> {
        let length = self.0.len().max(end.0.len());
        let mut result = Vec::with_capacity(length);
        for i in 0..length {
            let identity;
            let (a, b) = match (self.0.get(i), end.0.get(i)) {
                (Some(a), Some(b)) => (a, b),
                (Some(a), None) => {
                    identity = a.identity();
                    (a, &identity)
                }
                (None, Some(b)) => {
                    identity = b.identity();
                    (&identity, b)
                }
                _ => unreachable!("bounded by longer input"),
            };
            let pair = match progress {
                Some(t) => a.primitive.mix(&b.primitive, t),
                None => a.primitive.accumulate(&b.primitive),
            };
            if let Some(primitive) = pair {
                result.push(Function {
                    primitive,
                    form: if a.form == b.form {
                        a.form
                    } else {
                        Form::Canonical
                    },
                });
                continue;
            }
            // From the first mismatched pair the remainder becomes a
            // matrix. Missing identity suffixes have no effect on it.
            let from = self.0.get(i..).unwrap_or_default();
            let to = end.0.get(i..).unwrap_or_default();
            let compose = |list: &[Function]| {
                list.iter().try_fold(matrix3d::IDENTITY, |m, f| {
                    Some(matrix3d::multiply(&m, &f.primitive.matrix()?))
                })
            };
            let primitive = match (compose(from), compose(to)) {
                (Some(a), Some(b)) => Primitive::Matrix(match progress {
                    Some(t) => interpolate_matrices(&a, &b, t)?,
                    None => matrix3d::accumulate(&a, &b),
                }),
                _ => {
                    // A percentage needs the layout reference box. Keep
                    // the padded suffixes so the deferred expression is
                    // still a valid pair of transform lists. Bound both
                    // expansion and nesting for repeated accumulation.
                    let mut budget = 4096usize;
                    if !bounded(from, &mut budget, 0) || !bounded(to, &mut budget, 0) {
                        return None;
                    }
                    let pad = |items: &[Function], other: &[Function]| {
                        items
                            .iter()
                            .cloned()
                            .chain(other.iter().skip(items.len()).map(Function::identity))
                            .collect()
                    };
                    Primitive::Deferred(Arc::new(Deferred {
                        from: pad(from, to),
                        to: pad(to, from),
                        progress,
                    }))
                }
            };
            result.push(Function {
                primitive,
                form: Form::Canonical,
            });
            break;
        }
        Some(Self(result))
    }

    /// CSS Transitions 1 #transitionable. A deferred remainder is
    /// transitionable; a singular matrix there animates discretely when
    /// layout resolves it.
    pub(in crate::dom) fn compatible(&self, other: &Self) -> bool {
        self.interpolate(other, 0.5).is_some()
    }

    pub(in crate::dom) fn add(&self, other: &Self) -> Self {
        Self(self.0.iter().chain(&other.0).cloned().collect())
    }

    /// A registered <transform-function> must still contain one
    /// function after addition. Express list concatenation as one
    /// equivalent transform when possible, otherwise as a matrix.
    pub(in crate::dom) fn add_function(&self, other: &Self) -> Self {
        let ([a], [b]) = (self.0.as_slice(), other.0.as_slice()) else {
            return other.clone();
        };
        let form = if a.form == b.form {
            a.form
        } else {
            Form::Canonical
        };
        let primitive = match (&a.primitive, &b.primitive) {
            (Primitive::Scale(x, y), Primitive::Scale(u, v)) => Primitive::Scale(x * u, y * v),
            (Primitive::Rotate(..), Primitive::Rotate(..)) => return self.accumulate(other),
            (x, y) if x.family() == Family::Translate && y.family() == Family::Translate => {
                return self.accumulate(other);
            }
            (x, y) if x.family() == Family::Scale && y.family() == Family::Scale => {
                let [x, y, z] = x.scale3d();
                let [u, v, w] = b.primitive.scale3d();
                Primitive::Scale3d(x * u, y * v, z * w)
            }
            (a, b) => {
                let (Some(a), Some(b)) = (a.matrix(), b.matrix()) else {
                    return other.clone();
                };
                Primitive::Matrix(matrix3d::multiply(&a, &b))
            }
        };
        Self(vec![Function { primitive, form }])
    }

    pub(in crate::dom) fn accumulate(&self, other: &Self) -> Self {
        self.combine(other, None).unwrap_or_else(|| other.clone())
    }

    pub(in crate::dom) fn mix(&self, end: &Self, t: f32) -> Self {
        self.interpolate(end, t)
            .unwrap_or_else(|| if t < 0.5 { self.clone() } else { end.clone() })
    }

    pub(in crate::dom) fn css(&self) -> String {
        if self.0.is_empty() {
            return "none".into();
        }
        self.0
            .iter()
            .map(|f| f.primitive.css())
            .collect::<Vec<_>>()
            .join(" ")
    }
    pub(in crate::dom) fn computed_css(&self) -> String {
        if self.0.is_empty() {
            return "none".into();
        }
        self.0
            .iter()
            .map(Function::computed_css)
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub(in crate::dom) fn retained_bytes(&self) -> usize {
        fn list(primitives: &[Function]) -> usize {
            primitives
                .iter()
                .map(|primitive| {
                    std::mem::size_of::<Function>()
                        + match &primitive.primitive {
                            Primitive::Deferred(deferred) => {
                                std::mem::size_of::<Deferred>()
                                    + list(&deferred.from)
                                    + list(&deferred.to)
                            }
                            _ => 0,
                        }
                })
                .sum()
        }
        list(&self.0) + (self.0.capacity() - self.0.len()) * std::mem::size_of::<Function>()
    }
}
