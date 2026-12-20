//! SVG 1.1 #InterfaceSVGAnimatedLength/#InterfaceSVGAnimatedAngle
//! and SVG 2 SVGLength and SVGAngle unit conversions. Interpolate in
//! user units (degrees for angles). Keep the units of each endpoint
//! separately so script can read valueInSpecifiedUnits without feeding
//! rounded display strings back into the geometry or paint pipeline.

use super::{Dom, Kind, MAX_COMPONENTS, NodeId, Value, split};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Unit {
    suffix: &'static str,
    per_unit: f64,
}

const NUMBER: Unit = Unit {
    suffix: "",
    per_unit: 1.,
};
pub(super) type Units = Option<Arc<[Unit]>>;

pub(super) fn compile(
    dom: &Dom,
    node: NodeId,
    target: NodeId,
    name: &str,
    kind: Kind,
) -> Vec<Units> {
    if !matches!(kind, Kind::Length | Kind::Angle | Kind::LengthList) || name == "stroke-dasharray"
    {
        return Vec::new();
    }
    let attr = |key| dom.get_attribute_ns(node, None, key).map(str::trim_ascii);
    let unit = |value: &str| -> Unit {
        let Some(suffix) = [
            "grad", "deg", "rad", "turn", "%", "px", "em", "ex", "cm", "mm", "in", "pt", "pc",
        ]
        .into_iter()
        .find(|unit| value.ends_with(unit)) else {
            return NUMBER;
        };
        if value
            .strip_suffix(suffix)
            .is_none_or(|v| v.parse::<svgtypes::Number>().is_err())
        {
            return NUMBER;
        }
        let scalar = if kind == Kind::Angle {
            Kind::Angle
        } else {
            Kind::Length
        };
        if let Some(Value::Scalar(per_unit)) =
            scalar.parse(dom, target, name, &format!("1{suffix}"))
            && per_unit.is_finite()
            && per_unit > 0.
        {
            Unit { suffix, per_unit }
        } else {
            NUMBER
        }
    };
    let endpoint = |value: &str| -> Units {
        if kind != Kind::LengthList {
            let u = unit(value);
            return (u != NUMBER).then(|| Arc::from([u]));
        }
        let units: Vec<_> = value
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|x| !x.is_empty())
            .take(MAX_COMPONENTS)
            .map(unit)
            .collect();
        units.iter().any(|u| *u != NUMBER).then(|| units.into())
    };
    let units = if dom.tag_name(node) == Some("set") {
        vec![attr("to").and_then(endpoint)]
    } else if let Some(values) = attr("values") {
        split(values)
            .unwrap_or_default()
            .into_iter()
            .map(endpoint)
            .collect()
    } else {
        let from = attr("from").or_else(|| dom.get_attribute_ns(target, None, name));
        vec![
            from.and_then(endpoint),
            attr("to").or_else(|| attr("by")).and_then(endpoint),
        ]
    };
    if units.iter().all(Option::is_none) {
        Vec::new()
    } else {
        units
    }
}

/// Wrap each read-only reflected value in the appropriate unit system.
/// Non-interpolable unit tags use the nearer endpoint, with the earlier
/// unit retained at an exact tie. The numerical interpolation is continuous.
pub(super) fn reflect(value: &str, units: &Units) -> String {
    use std::fmt::Write;
    let Some(units) = units else {
        return value.to_owned();
    };
    let mut result = String::with_capacity(value.len() + 2 * units.len());
    for (i, part) in value.split_ascii_whitespace().enumerate() {
        if i != 0 {
            result.push(' ');
        }
        if let Some(unit) = units.get(i).filter(|u| **u != NUMBER)
            && let Ok(n) = part.parse::<f64>()
            && (n / unit.per_unit).is_finite()
        {
            let _ = write!(result, "{}{}", n / unit.per_unit, unit.suffix);
        } else {
            result.push_str(part);
        }
    }
    result
}
