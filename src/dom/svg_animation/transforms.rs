//! SVG Animations #AnimateTransformElement and #complexDistances.
//! Each transformation has a vector of parameters. Interpolation and
//! accumulation use that vector. Addition appends a transformation to
//! the underlying list (post-multiplication), even across different types.

use super::{Dom, NodeId, values::numbers};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Transform {
    Translate,
    Scale,
    Rotate,
    SkewX,
    SkewY,
}
impl Transform {
    pub(super) fn parse(kind: Option<&str>, target: &str, attribute: &str) -> Option<Self> {
        let name = match target {
            "pattern" => "patternTransform",
            "linearGradient" | "radialGradient" => "gradientTransform",
            _ => "transform",
        };
        if attribute != name {
            return None;
        }
        Some(match kind.map(str::trim_ascii) {
            None | Some("translate") => Self::Translate,
            Some("scale") => Self::Scale,
            Some("rotate") => Self::Rotate,
            Some("skewX") => Self::SkewX,
            Some("skewY") => Self::SkewY,
            _ => return None,
        })
    }
    fn name(self) -> &'static str {
        match self {
            Self::Translate => "translate",
            Self::Scale => "scale",
            Self::Rotate => "rotate",
            Self::SkewX => "skewX",
            Self::SkewY => "skewY",
        }
    }
    pub(super) fn vector(self, raw: &str) -> Option<Vec<f64>> {
        let mut v = numbers(raw)?;
        match (self, v.len()) {
            (Self::Translate, 1) => v.push(0.),
            (Self::Scale, 1) => v.push(v[0]),
            (Self::Rotate, 1) => v.extend([0., 0.]),
            (Self::Translate | Self::Scale, 2)
            | (Self::Rotate, 3)
            | (Self::SkewX | Self::SkewY, 1) => {}
            _ => return None,
        }
        Some(v)
    }
    pub(super) fn identity(self) -> Vec<f64> {
        match self {
            Self::Translate => vec![0., 0.],
            Self::Scale => vec![1., 1.],
            Self::Rotate => vec![0., 0., 0.],
            _ => vec![0.],
        }
    }
    pub(super) fn distance(self, v: &[f64], w: &[f64]) -> f64 {
        match self {
            Self::Translate | Self::Scale => (v[0] - w[0]).hypot(v[1] - w[1]),
            _ => (v[0] - w[0]).abs(),
        }
    }
    pub(super) fn format(self, components: &str) -> String {
        format!("{}({components})", self.name())
    }

    pub(super) fn underlying(self, source: &str) -> Vec<f64> {
        source
            .trim()
            .strip_prefix(self.name())
            .and_then(|s| s.trim_start().strip_prefix('('))
            .and_then(|s| s.strip_suffix(')'))
            .and_then(|s| self.vector(s.trim_ascii()))
            .unwrap_or_else(|| self.identity())
    }
}

pub(super) fn base(dom: &Dom, target: NodeId, name: &str) -> Option<String> {
    let raw = if let Some(author) = dom.cascaded(target, "transform") {
        dom.resolve_vars(target, &author)
            .replace("px", "")
            .replace("deg", "")
    } else {
        dom.get_attribute_ns(target, None, name)?.to_owned()
    };
    matrix(&raw)?;
    Some(raw)
}

pub(super) fn matrix(raw: &str) -> Option<String> {
    let t = raw.parse::<svgtypes::Transform>().ok()?;
    let v = [t.a, t.b, t.c, t.d, t.e, t.f];
    if !v.iter().all(|n| n.is_finite()) {
        return None;
    }
    Some(format!(
        "matrix({}, {}, {}, {}, {}, {})",
        t.a, t.b, t.c, t.d, t.e, t.f
    ))
}
