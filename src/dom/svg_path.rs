//! SVG 2 #TheDProperty, #PathDataAnimation and #PathDataErrorHandling.
//! SVG WG 20 August 2018, resolution on issue 320: the presentation
//! attribute is path data, while CSS takes none or path(<string>).
//! Preserve command kinds (including H/V, S/T and arcs) rather than
//! interpolating the renderer's approximation by cubic curves.

use std::fmt::Write;
use svgtypes::{PathParser, PathSegment as S};

pub(super) const PRESENTATION: &str = "\0trust-svg-path-data";

#[derive(Clone, Debug)]
pub(super) struct Data {
    commands: Vec<u8>,
    values: Vec<f64>,
}

pub(super) fn width(command: u8) -> usize {
    match command.to_ascii_uppercase() {
        b'Z' => 0,
        b'V' | b'H' => 1,
        b'M' | b'L' | b'T' => 2,
        b'S' | b'Q' => 4,
        b'C' => 6,
        b'A' => 7,
        _ => unreachable!(),
    }
}

impl Data {
    fn parse(input: &str, absolute: bool, recover: bool) -> Option<Self> {
        let mut path = Self {
            commands: Vec::new(),
            values: Vec::new(),
        };
        let mut x = 0.;
        let mut y = 0.;
        let mut origin = (0., 0.);
        for segment in PathParser::from(input) {
            let Ok(segment) = segment else {
                if recover {
                    break;
                }
                return None;
            };
            let code = segment.command();
            let (dx, dy) = if absolute && !segment.is_abs() {
                (x, y)
            } else {
                (0., 0.)
            };
            let at = path.values.len();
            match segment {
                S::MoveTo { x, y, .. }
                | S::LineTo { x, y, .. }
                | S::SmoothQuadratic { x, y, .. } => path.values.extend([x + dx, y + dy]),
                S::HorizontalLineTo { x, .. } => path.values.push(x + dx),
                S::VerticalLineTo { y, .. } => path.values.push(y + dy),
                S::CurveTo {
                    x1,
                    y1,
                    x2,
                    y2,
                    x,
                    y,
                    ..
                } => path
                    .values
                    .extend([x1 + dx, y1 + dy, x2 + dx, y2 + dy, x + dx, y + dy]),
                S::SmoothCurveTo { x2, y2, x, y, .. } => {
                    path.values.extend([x2 + dx, y2 + dy, x + dx, y + dy])
                }
                S::Quadratic { x1, y1, x, y, .. } => {
                    path.values.extend([x1 + dx, y1 + dy, x + dx, y + dy])
                }
                S::EllipticalArc {
                    rx,
                    ry,
                    x_axis_rotation,
                    large_arc,
                    sweep,
                    x,
                    y,
                    ..
                } => {
                    path.values.extend([
                        rx,
                        ry,
                        x_axis_rotation,
                        f64::from(large_arc),
                        f64::from(sweep),
                        x + dx,
                        y + dy,
                    ]);
                }
                S::ClosePath { .. } => {}
            }
            let params = &path.values[at..];
            if params.iter().any(|v| !v.is_finite()) {
                return None;
            }
            if absolute {
                match code.to_ascii_uppercase() {
                    b'Z' => (x, y) = origin,
                    b'H' => x = params[0],
                    b'V' => y = params[0],
                    _ => {
                        x = params[params.len() - 2];
                        y = params[params.len() - 1];
                        if code.eq_ignore_ascii_case(&b'M') {
                            origin = (x, y);
                        }
                    }
                }
            }
            path.commands.push(if absolute || code == b'z' {
                code.to_ascii_uppercase()
            } else {
                code
            });
        }
        Some(path)
    }

    pub(super) fn from_attribute(text: &str) -> Option<Self> {
        Self::parse(text, true, false)
    }

    pub(super) fn presentation(text: &str) -> Option<String> {
        Some(Self::parse(text, true, true)?.css())
    }

    pub(super) fn from_css(text: &str, absolute: bool) -> Option<Self> {
        let mut p = cssparser::Parser::new(text);
        if p.try_parse(|p| p.expect_ident_matching("none")).is_ok() {
            p.expect_exhausted().ok()?;
            return Self::parse("", absolute, false);
        }
        p.expect_function_matching("path").ok()?;
        let raw = p
            .parse_nested_block(|nested| {
                let value = nested.expect_string_cloned()?;
                nested.expect_exhausted()?;
                Ok::<_, cssparser::ParseError<()>>(value)
            })
            .ok()?;
        p.expect_exhausted().ok()?;
        let path = Self::parse(&raw, absolute, false)?;
        (!path.commands.is_empty()).then_some(path)
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.commands.capacity() + self.values.capacity() * std::mem::size_of::<f64>()
    }

    /// SVG 2 interpolates equal structures parameter by parameter.
    /// Mismatches during additive composition invalidate the effect.
    pub(super) fn combine(&self, other: &Self, left: f64, right: f64) -> Option<Self> {
        if self.commands != other.commands {
            return None;
        }
        if self.commands.is_empty() {
            return None;
        }
        let mut result = self.clone();
        for (v, other) in result.values.iter_mut().zip(&other.values) {
            *v = *v * left + *other * right;
            if !v.is_finite() {
                return None;
            }
        }
        Some(result)
    }

    pub(super) fn attribute(&self) -> String {
        let mut result = String::new();
        let mut start = 0;
        for &c in &self.commands {
            if start > 0 {
                result.push(' ');
            }
            result.push(c as char);
            let end = start + width(c);
            for (i, &v) in self.values[start..end].iter().enumerate() {
                let v = if c.eq_ignore_ascii_case(&b'A') && matches!(i, 3 | 4) {
                    f64::from(v != 0.)
                } else {
                    v
                };
                let _ = write!(result, " {}", if v == 0. { 0. } else { v });
            }
            start = end;
        }
        result
    }

    pub(super) fn css(&self) -> String {
        css_path(&self.attribute())
    }
}

/// Only parsed SVG commands and finite decimal numbers reach this step.
pub(super) fn css_path(path: &str) -> String {
    if path.is_empty() {
        return "none".into();
    }
    format!("path(\"{path}\")")
}

impl super::Dom {
    /// Raw data for the renderer. Ordinary presentation hints keep their
    /// original spelling, so icon-heavy pages do not have to parse every
    /// path just to put the same attribute back.
    pub(super) fn svg_path_override(&self, id: super::NodeId) -> Option<String> {
        if let Some(animated) = self.svg_animated_value(id, "d") {
            return Some(animated.to_owned());
        }
        let maps = self.cascaded_maps(id);
        if maps.elem.get("d")? == PRESENTATION {
            return None;
        }
        let css = self.computed_value_resolved(id, "d")?;
        Some(Data::from_css(&css, true)?.attribute())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::{Dom, cssom, svg_animation::Action, svg_geometry::BoundingBoxOptions};

    #[test]
    fn declared_commands_keep_their_case_and_computed_commands_are_absolute() {
        let text = r#"path("m 10.0 20 h5 v 6 Z l 2 4 z m 1 2 q 3 4 5 6")"#;
        assert_eq!(
            Data::from_css(text, false).unwrap().attribute(),
            "m 10 20 h 5 v 6 Z l 2 4 Z m 1 2 q 3 4 5 6"
        );
        assert_eq!(
            Data::from_css(text, true).unwrap().attribute(),
            "M 10 20 H 15 V 26 Z L 12 24 Z M 11 22 Q 14 26 16 28"
        );
        assert!(cssom::supports("d", text));
        for invalid in [
            "path(none)",
            r#"path(evenodd, "M0 0Z")"#,
            "M0 0",
            r#"path("M0 0L1")"#,
            r#"path("M0 0") none"#,
        ] {
            assert!(!cssom::supports("d", invalid), "{invalid}");
        }
        assert_eq!(
            Data::presentation("M10 10L20 20 30").unwrap(),
            r#"path("M 10 10 L 20 20")"#
        );
    }

    #[test]
    fn presentation_attribute_cascades_below_author_css_and_above_initial() {
        let dom = Dom::parse_document(
            r#"<style>#b {d:path('M 50 20 l 30 10')}</style><svg>
          <path id="a" d="M0 0h8v20z"/><path id="b" d="M0 0L2 8"/>
          <path id="c" style="d:none" d="M12 10H28V40Z"/>
          <path id="d" style="d:path('M 2 3 H 32 V 43 Z')"/>
        </svg>"#,
        );
        let value = |name| {
            dom.cssom_resolved_value(dom.get_by_id(name).unwrap(), "d")
                .unwrap_or_default()
        };
        let bbox = |name| {
            dom.svg_bbox(
                dom.get_by_id(name).unwrap(),
                BoundingBoxOptions::OBJECT,
                (200., 100.),
            )
        };
        assert_eq!(value("a"), r#"path("M 0 0 H 8 V 20 Z")"#);
        assert_eq!(value("b"), r#"path("M 50 20 L 80 30")"#);
        assert_eq!(value("c"), "none");
        assert_eq!(bbox("b"), [50., 20., 30., 10.]);
        assert_eq!(bbox("c"), [0.; 4]);
        assert_eq!(bbox("d"), [2., 3., 30., 40.]);
    }

    #[test]
    fn relative_segments_arcs_and_incompatible_additions_use_the_same_path_data() {
        let mut dom = Dom::parse_document(
            r#"<svg id="svg">
          <path id="a" d="M0 0H8"><animate attributeName="d" from="M10 10 a5 5 0 0 1 20 0" to="M10 10 A15 15 0 1 0 70 10" dur="2s"/></path>
          <path id="b" d="M0 0H8"><animate attributeName="d" by="M0 0h10" dur="2s"/></path>
          <path id="c" d="M0 0H8"><animate attributeName="d" by="M0 0V10" dur="2s"/></path>
          <path id="d" d="M0 0H8"><animate attributeName="d" from="M0 0H10" to="M0 0V20" dur="2s"/></path>
        </svg>"#,
        );
        let doc = dom.document();
        dom.svg_advance(doc, 0., Action::Load("en"));
        dom.svg_advance(doc, 1., Action::Tick);
        let read = |name| {
            dom.cssom_resolved_value(dom.get_by_id(name).unwrap(), "d")
                .unwrap_or_default()
        };
        assert_eq!(read("a"), r#"path("M 10 10 A 10 10 0 1 1 50 10")"#);
        assert_eq!(read("b"), r#"path("M 0 0 H 13")"#);
        assert_eq!(read("c"), r#"path("M 0 0 H 8")"#);
        assert_eq!(read("d"), r#"path("M 0 0 V 20")"#);
    }
}
