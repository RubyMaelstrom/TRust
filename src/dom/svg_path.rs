//! SVG 2 #TheDProperty, #PathDataAnimation and #PathDataErrorHandling.
//! SVG WG 20 August 2018, resolution on issue 320: the presentation
//! attribute is path data, while CSS takes none or path(<string>).
//! Preserve command kinds (including H/V, S/T and arcs) rather than
//! interpolating the renderer's approximation by cubic curves.

use std::fmt::Write;
use svgtypes::{PathParser, PathSegment as S};

pub(super) const PRESENTATION: &str = "\0trust-svg-path-data";

#[derive(Clone, Debug, PartialEq)]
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
                    // SVG 2 #TheDProperty, CSS Shapes 1 #shape-interpolation.
                    // Flags are fractions in [0,1]. Clamp an overshooting
                    // easing result to that range before the boolean test.
                    f64::from(v > 0.)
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
        if maps.elem.get("d").is_none_or(|value| value == PRESENTATION)
            && self.animations.value(id, "d").is_none()
            && self.transitions.value(id, "d").is_none()
        {
            return None;
        }
        let css = self.computed_value_resolved(id, "d")?;
        Some(Data::from_css(&css, true)?.attribute())
    }
}

/// SVG Paths #InterfaceSVGPathData and #InterfaceSVGPathElement. Keep the
/// authored command and its length association even when normalization
/// converts the command into several cubic segments.
#[derive(serde::Serialize, Debug)]
pub(crate) struct Segment {
    #[serde(rename = "type")]
    kind: char,
    values: Vec<f64>,
}

impl Data {
    fn steps(&self) -> impl Iterator<Item = (u8, &[f64])> {
        let mut at = 0;
        self.commands.iter().map(move |&command| {
            let size = width(command);
            let args = &self.values[at..at + size];
            at += size;
            (command, args)
        })
    }

    /// Receives absolute data. A smooth control reflects only a preceding
    /// control from the same family. ClosePath restores the subpath origin.
    pub(super) fn normalized(&self, mut emit: impl FnMut(usize, vello_cpu::kurbo::PathEl)) {
        use vello_cpu::kurbo::{Arc, PathEl::*, Point, SvgArc};
        let mut from = Point::ZERO;
        let mut origin = from;
        let mut cubic = None;
        let mut quadratic = None;
        for (index, (c, args)) in self.steps().enumerate() {
            let pair = |i: usize| Point::new(args[i], args[i + 1]);
            let end = match c {
                b'Z' => origin,
                b'H' => Point::new(args[0], from.y),
                b'V' => Point::new(from.x, args[0]),
                _ => pair(args.len() - 2),
            };
            let prev_cubic = cubic.take();
            let prev_quad = quadratic.take();
            let reflect = |prev: Option<Point>| from + (from - prev.unwrap_or(from));
            match c {
                b'M' => {
                    origin = end;
                    emit(index, MoveTo(end));
                }
                b'Z' => emit(index, ClosePath),
                b'C' | b'S' => {
                    let c1 = if c == b'C' {
                        pair(0)
                    } else {
                        reflect(prev_cubic)
                    };
                    let c2 = pair(args.len() - 4);
                    cubic = Some(c2);
                    emit(index, CurveTo(c1, c2, end));
                }
                b'Q' | b'T' => {
                    let q = if c == b'Q' {
                        pair(0)
                    } else {
                        reflect(prev_quad)
                    };
                    quadratic = Some(q);
                    emit(
                        index,
                        CurveTo(from.lerp(q, 2. / 3.), end.lerp(q, 2. / 3.), end),
                    );
                }
                b'A' if from != end => {
                    let arc = SvgArc {
                        from,
                        to: end,
                        radii: (args[0].abs(), args[1].abs()).into(),
                        x_rotation: args[2].to_radians(),
                        large_arc: args[3] > 0.,
                        sweep: args[4] > 0.,
                    };
                    if let Some(arc) = Arc::from_svg_arc(&arc) {
                        // Relative tolerance limits subdivision to at most
                        // four quarter arcs for any finite ellipse size.
                        let tolerance = arc.radii.x.max(arc.radii.y) / 1024.;
                        for el in arc.append_iter(tolerance.max(f64::MIN_POSITIVE)).take(4) {
                            emit(index, el);
                        }
                    } else {
                        emit(index, LineTo(end));
                    }
                }
                b'A' => {}
                _ => emit(index, LineTo(end)),
            }
            from = end;
        }
    }

    fn segments(&self) -> Vec<Segment> {
        self.steps()
            .map(|(command, args)| Segment {
                kind: command as char,
                values: args.to_vec(),
            })
            .collect()
    }

    fn normalized_segments(&self) -> Vec<Segment> {
        use vello_cpu::kurbo::PathEl::*;
        let mut segments = Vec::new();
        self.normalized(|_, element| {
            let (kind, values) = match element {
                MoveTo(p) => ('M', vec![p.x, p.y]),
                LineTo(p) => ('L', vec![p.x, p.y]),
                CurveTo(a, b, p) => ('C', vec![a.x, a.y, b.x, b.y, p.x, p.y]),
                ClosePath => ('Z', vec![]),
                QuadTo(..) => unreachable!(),
            };
            segments.push(Segment { kind, values });
        });
        segments
    }

    fn segment_index(&self, distance: f64) -> Option<usize> {
        use vello_cpu::kurbo::{CubicBez, ParamCurveArclen, PathEl::*, Point};
        if self.commands.is_empty() {
            return None;
        }
        let mut current = Point::ZERO;
        let mut origin = current;
        let mut remaining = distance.max(0.);
        let mut found = None;
        let mut last = 0;
        self.normalized(|index, element| {
            if found.is_some() {
                return;
            }
            let (end, length) = match element {
                MoveTo(p) => {
                    origin = p;
                    (p, 0.)
                }
                LineTo(p) => (p, current.distance(p)),
                CurveTo(a, b, p) => {
                    let curve = CubicBez::new(current, a, b, p);
                    let accuracy = (current.distance(a) + a.distance(b) + b.distance(p)) * 1e-9;
                    (p, curve.arclen(accuracy.max(1e-6)))
                }
                ClosePath => (origin, current.distance(origin)),
                QuadTo(..) => unreachable!(),
            };
            if remaining <= length {
                found = Some(index);
            }
            if length > 0. {
                last = index;
            }
            remaining -= length;
            current = end;
        });
        Some(found.unwrap_or(last))
    }
}

impl super::Dom {
    pub(crate) fn svg_base_path_segments(
        &self,
        node: super::NodeId,
        normalize: bool,
        distance: Option<f64>,
    ) -> Vec<Segment> {
        let d = self.get_attribute_ns(node, None, "d").unwrap_or("");
        let Some(path) = Data::parse(d, normalize || distance.is_some(), true) else {
            return Vec::new();
        };
        if let Some(distance) = distance {
            let Some(index) = path.segment_index(distance) else {
                return Vec::new();
            };
            let Some(raw) = Data::parse(d, false, true) else {
                return Vec::new();
            };
            return raw
                .steps()
                .nth(index)
                .map(|(c, args)| {
                    vec![Segment {
                        kind: c as char,
                        values: args.to_vec(),
                    }]
                })
                .unwrap_or_default();
        }
        if normalize {
            path.normalized_segments()
        } else {
            path.segments()
        }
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
    fn arc_flags_are_bounded_even_when_easing_moves_past_the_endpoints() {
        let a = Data::from_attribute("M0 0A20 10 0 0 1 10 10").unwrap();
        let b = Data::from_attribute("M0 0A20 10 0 1 0 20 10").unwrap();
        let at = |t| a.combine(&b, 1. - t, t).unwrap().attribute();
        assert_eq!(at(-1.), "M 0 0 A 20 10 0 0 1 0 10");
        assert_eq!(at(0.5), "M 0 0 A 20 10 0 1 1 15 10");
        assert_eq!(at(2.), "M 0 0 A 20 10 0 1 0 30 10");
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

#[cfg(test)]
mod normalized_tests {
    use super::*;
    #[test]
    fn arcs_keep_one_command_for_distance_boundaries() {
        let path = Data::from_attribute("M0 0H5A50 50 0 1 1 105 0H110").unwrap();
        assert_eq!(path.segment_index(5.), Some(1));
        assert_eq!(path.segment_index(8.), Some(2));
        assert_eq!(path.segment_index(144.), Some(2));
        assert_eq!(path.segment_index(200.), Some(3));
        let list = path.normalized_segments();
        assert_eq!(list.iter().map(|s| s.kind).collect::<String>(), "MLCCL");
        assert!((list[3].values[4] - 105.).abs() < 1e-6);
    }
}

#[cfg(test)]
mod style_tests {
    use crate::dom::{Dom, cssom};

    #[test]
    fn css_path_animations_interpolate_relative_coordinates_and_clamp_lengths() {
        let mut dom = Dom::parse_document(
            r#"<style>
            @keyframes move {
              from { d:path("M0 0h10");path-length:1em }
              to { d:path("M 10 20 H 30");path-length:30px }
            }
            path {font-size:10px;animation:move 2s linear both}
        </style><svg><path id="p" d="M0 0H8" /></svg>"#,
        );
        let p = dom.get_by_id("p").unwrap();
        dom.update_css_animations(0.);
        dom.update_css_animations(1.);
        assert_eq!(
            dom.computed_value_resolved(p, "d").as_deref(),
            Some(r#"path("M 5 10 H 20")"#)
        );
        assert_eq!(
            dom.computed_value_resolved(p, "path-length").as_deref(),
            Some("20px")
        );
        assert!((dom.svg_geometry_path(p, (100., 50.)).total_length() - 15.).abs() < 0.01);
        assert_eq!(dom.attr(p, "d"), Some("M0 0H8"));
    }

    #[test]
    fn css_path_transition_updates_the_geometry_and_preserves_base_data() {
        let mut dom = Dom::parse_document(
            r#"<style>
             path{transition:d 2s linear} .go {d:path('M0 0 h60')}
             </style><svg><path id="p" d="M0 0 H20"/></svg>"#,
        );
        let id = dom.get_by_id("p").unwrap();
        dom.set_viewport_px(400., 300.);
        dom.update_css_transitions(0.);
        dom.set_attr(id, "class", "go");
        dom.update_css_transitions(1.);
        dom.update_css_transitions(2.);
        assert_eq!(
            dom.computed_value_resolved(id, "d").as_deref(),
            Some(r#"path("M 0 0 H 40")"#)
        );
        assert_eq!(dom.attr(id, "d"), Some("M0 0 H20"));
        assert!((dom.svg_geometry_path(id, (100., 50.)).total_length() - 40.).abs() < 0.01);
    }

    #[test]
    fn css_path_length_affects_dashes_without_changing_measured_geometry() {
        let mut dom = Dom::parse_document(
            r#"<svg id="s" width="100" height="20">
          <path id="p" pathLength="10" d="M0 10 H100" stroke="red" stroke-width="6" stroke-dasharray="1 1" />
        </svg>"#,
        );
        let p = dom.get_by_id("p").unwrap();
        let s = dom.get_by_id("s").unwrap();
        assert!(cssom::supports("path-length", "none"));
        assert!(cssom::supports("path-length", "0"));
        assert!(!cssom::supports("path-length", "-2px"));
        assert!(!cssom::supports("path-length", "10%"));
        let sample = |dom: &Dom, x: u32| {
            let (url, _) = dom.svg_image_data(s, None).unwrap();
            let image =
                crate::img::decode_graphical(&crate::img::decode_data_url(&url).unwrap()).unwrap();
            image.rgba[((10 * image.width + x) * 4 + 3) as usize]
        };
        assert_eq!(
            dom.cssom_resolved_value(p, "path-length").as_deref(),
            Some("10px")
        );
        let geometry = dom.svg_geometry_path(p, (100., 20.));
        assert_eq!(geometry.total_length(), 100.);
        assert!(geometry.contains_in_stroke(5., 10.));
        assert!(!geometry.contains_in_stroke(15., 10.));
        assert_eq!((sample(&dom, 5), sample(&dom, 15)), (255, 0));
        dom.set_attr(p, "style", "path-length:5px");
        assert_eq!(sample(&dom, 15), 255);
        dom.set_attr(p, "style", "path-length:0");
        assert_eq!(sample(&dom, 95), 255);
        dom.set_attr(p, "style", "path-length:none");
        assert_eq!(sample(&dom, 15), 0);
        dom.set_attr(p, "style", "path-length:1000000000000px");
        let geometry = dom.svg_geometry_path(p, (100., 20.));
        assert!(geometry.contains_in_stroke(15., 10.));
        assert_eq!(sample(&dom, 15), 255);
    }
}
