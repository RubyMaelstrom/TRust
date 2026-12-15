//! MathML Core #global-attributes, #the-math-depth-property and the
//! user-agent stylesheet (W3C source snapshot 66256baa0e71). Keep hints
//! in the cascade so authors, presentation snapshots and live changes
//! all resolve them the same way.

use super::*;
pub(crate) const NS: &str = "http://www.w3.org/1998/Math/MathML";

fn unsigned(value: &str) -> Option<i32> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(value.parse().unwrap_or(i32::MAX))
}

fn scriptlevel(value: &str) -> Option<String> {
    if let Some(n) = value.strip_prefix('+') {
        Some(format!("add({})", unsigned(n)?))
    } else if let Some(n) = value.strip_prefix('-') {
        Some(format!("add({})", -unsigned(n)?))
    } else {
        Some(unsigned(value)?.to_string())
    }
}

impl StyleView<'_> {
    pub(super) fn math_hints(&self, id: NodeId, mut hint: impl FnMut(&'static str, String)) {
        let tag = self.tag_name(id).unwrap_or("");
        for (attr, property) in [
            ("mathcolor", "color"),
            ("mathbackground", "background-color"),
        ] {
            if let Some(v) = self.attr(id, attr).map(str::trim)
                && properties::grammar::math_color(v)
            {
                hint(property, v.into());
            }
        }
        if let Some(v) = self.attr(id, "mathsize").map(str::trim)
            && properties::grammar::math_length(v, true)
        {
            hint("font-size", v.into());
        }
        if let Some(v) = self.attr(id, "dir") {
            if v.eq_ignore_ascii_case("ltr") {
                hint("direction", "ltr".into());
            } else if v.eq_ignore_ascii_case("rtl") {
                hint("direction", "rtl".into());
            }
        }
        if let Some(v) = self.attr(id, "displaystyle") {
            if v.eq_ignore_ascii_case("true") {
                hint("math-style", "normal".into());
            } else if v.eq_ignore_ascii_case("false") {
                hint("math-style", "compact".into());
            }
        }
        if let Some(v) = self.attr(id, "scriptlevel").and_then(scriptlevel) {
            hint("math-depth", v);
        }
        if tag == "mi"
            && self
                .attr(id, "mathvariant")
                .is_some_and(|v| v.eq_ignore_ascii_case("normal"))
        {
            hint("text-transform", "none".into());
        }
        if matches!(tag, "mspace" | "mpadded") {
            let read = |attr| {
                self.attr(id, attr)
                    .map(str::trim)
                    .filter(|v| properties::grammar::math_length(v, false))
            };
            if let Some(v) = read("width") {
                hint("width", v.into());
            }
            if tag == "mspace" {
                match (read("height"), read("depth")) {
                    (Some(a), Some(b)) => hint("height", format!("calc({a} + {b})")),
                    (Some(a), None) | (None, Some(a)) => hint("height", a.into()),
                    _ => {}
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Depth {
    AutoAdd,
    Add(i32),
    Absolute(i32),
}

pub(super) fn depth(value: &str) -> Option<Depth> {
    let v = value.trim();
    if v.eq_ignore_ascii_case("auto-add") {
        return Some(Depth::AutoAdd);
    }
    if let Some(n) = v
        .get(..4)
        .filter(|head| head.eq_ignore_ascii_case("add("))
        .and_then(|_| v[4..].strip_suffix(')'))
    {
        return n.trim().parse().ok().map(Depth::Add);
    }
    v.parse().ok().map(Depth::Absolute)
}

impl<B: StyleBackend + ?Sized> ComputeView<'_, B> {
    pub(super) fn math_default(
        &self,
        id: NodeId,
        tag: &str,
        property: &str,
    ) -> Option<&'static str> {
        let display_block = || {
            self.attr(id, "display")
                .is_some_and(|d| d.eq_ignore_ascii_case("block"))
        };
        let view = self.style_view();
        let parent = view
            .nodes
            .parent(id)
            .filter(|&p| self.namespace_uri(p) == Some(NS));
        let container = parent.and_then(|p| self.tag_name(p)).unwrap_or("");
        if property == "display" {
            return Some(
                if matches!(container, "maction" | "semantics")
                    && view.prev_element_sibling(id).is_some()
                {
                    "none"
                } else {
                    match tag {
                        "math" if !display_block() => "inline math",
                        "mtable" => "inline-table",
                        "mtr" => "table-row",
                        "mtd" => "table-cell",
                        _ => "block math",
                    }
                },
            );
        }
        match (tag, property) {
            ("math", "direction") => return Some("ltr"),
            ("math", "text-indent") => return Some("0px"),
            ("math", "word-spacing") => return Some("0px"),
            ("math", "font-family") => return Some("math"),
            ("math", "font-weight") => return Some("400"),
            ("math", "font-style" | "letter-spacing" | "line-height" | "math-shift") => {
                return Some("normal");
            }
            ("math", "math-style") => {
                return Some(if display_block() { "normal" } else { "compact" });
            }
            ("math", "math-depth") => return Some("0"),
            ("mi", "text-transform") => return Some("math-auto"),
            ("mphantom", "visibility") => return Some("hidden"),
            ("mtd", "text-align") => return Some("center"),
            ("mtd", "padding-left" | "padding-right") => return Some("0.4em"),
            ("mtd", "padding-top" | "padding-bottom") => return Some("0.5ex"),
            ("mtable", "math-style") => return Some("compact"),
            ("mfrac", "padding-left" | "padding-right") => return Some("1px"),
            ("mroot" | "msqrt", "math-shift") => return Some("compact"),
            ("merror", "background-color") => return Some("lightyellow"),
            ("merror", p) if p.starts_with("border-") => {
                return if p.ends_with("-color") {
                    Some("red")
                } else if p.ends_with("-width") {
                    Some("1px")
                } else if p.ends_with("-style") {
                    Some("solid")
                } else {
                    None
                };
            }
            _ => {}
        }
        if !matches!(
            property,
            "math-depth" | "math-shift" | "math-style" | "font-size"
        ) {
            return None;
        }
        let scripted = matches!(
            container,
            "msub"
                | "msup"
                | "msubsup"
                | "mmultiscripts"
                | "munder"
                | "mover"
                | "munderover"
                | "mroot"
        );
        if !scripted && container != "mfrac" {
            return None;
        }
        let previous = view.prev_element_sibling(id);
        let second = || previous.is_some_and(|p| view.prev_element_sibling(p).is_none());
        let accent = |name| {
            parent
                .and_then(|p| self.attr(p, name))
                .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        };
        match property {
            "math-style" if container == "mfrac" || previous.is_some() => Some("compact"),
            "math-depth" if container == "mfrac" => Some("auto-add"),
            "math-depth" if previous.is_some() => Some(if container == "mroot" {
                "add(2)"
            } else {
                "add(1)"
            }),
            "font-size"
                if (second()
                    && matches!(container, "munder" | "munderover")
                    && accent("accentunder"))
                    || (second() && container == "mover" && accent("accent"))
                    || (container == "munderover"
                        && accent("accent")
                        && previous
                            .and_then(|p| view.prev_element_sibling(p))
                            .is_some_and(|pp| view.prev_element_sibling(pp).is_none())) =>
            {
                Some("inherit")
            }
            "math-shift"
                if (matches!(container, "mfrac" | "msub" | "msubsup") && second())
                    || (matches!(container, "mover" | "munderover")
                        && previous.is_none()
                        && accent("accent")) =>
            {
                Some("compact")
            }
            "math-shift" if container == "mmultiscripts" => {
                let mut n = 0;
                let mut p = previous;
                while let Some(node) = p {
                    if self.tag_name(node) == Some("mprescripts") {
                        return (n % 2 == 0).then_some("compact");
                    }
                    p = view.prev_element_sibling(node);
                    n += 1;
                }
                (n % 2 == 1).then_some("compact")
            }
            _ => None,
        }
    }
    pub(super) fn computed_math_depth(&self, id: NodeId, value: &str) -> String {
        let parent = self.style_parent(id);
        let inherited = || {
            parent
                .and_then(|p| self.computed_value_resolved(p, "math-depth"))
                .and_then(|n| n.parse::<i32>().ok())
                .unwrap_or(0)
        };
        let value = self.resolve_property_functions(id, None, "math-depth", value.to_string());
        match depth(&value) {
            Some(Depth::Absolute(n)) => n,
            Some(Depth::Add(n)) => inherited().saturating_add(n),
            Some(Depth::AutoAdd)
                if parent
                    .and_then(|p| self.computed_value_resolved(p, "math-style"))
                    .as_deref()
                    == Some("compact") =>
            {
                inherited().saturating_add(1)
            }
            _ => inherited(),
        }
        .to_string()
    }

    pub(super) fn math_scale(&self, id: NodeId, size: f32) -> f32 {
        let parent = self.style_parent(id);
        let read = |node| {
            self.computed_value_resolved(node, "math-depth")
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(0)
        };
        let a = parent.map_or(0, read);
        let b = read(id);
        if a == b || size <= 0. {
            return size;
        }
        let (lo, hi) = (a.min(b), a.max(b));
        let mut e = i64::from(hi) - i64::from(lo);
        let mut factor = 1.;
        if lo <= 1
            && hi >= 1
            && let Some(p) = parent
        {
            let style = crate::text::TextStyle {
                family: self
                    .computed_value_resolved(p, "font-family")
                    .unwrap_or_else(|| "sans-serif".into()),
                font_set: self.metric_font_set(p, None),
                size,
                weight: self
                    .computed_value_resolved(p, "font-weight")
                    .as_deref()
                    .and_then(crate::layout2::css_font_weight)
                    .unwrap_or(400.),
                italic: self
                    .computed_value_resolved(p, "font-style")
                    .is_some_and(|v| crate::layout2::css_is_italic(&v)),
                ..Default::default()
            };
            if let Some(data) = crate::text::first_available_font(&style)
                && let Ok(face) = ttf_parser::Face::parse(data.data.as_ref(), data.index)
                && let Some(table) = face.tables().math
            {
                let (first, second) = table.constants.map_or((0, 0), |c| {
                    (
                        c.script_percent_scale_down(),
                        c.script_script_percent_scale_down(),
                    )
                });
                let first = if first > 0 {
                    f64::from(first) / 100.
                } else {
                    0.71
                };
                let second = if second > 0 {
                    f64::from(second) / 100.
                } else {
                    0.5041
                };
                if lo <= 0 && hi >= 2 {
                    factor = second;
                    e -= 2;
                } else if lo == 1 {
                    factor = second / first;
                    e -= 1;
                } else if hi == 1 {
                    factor = first;
                    e -= 1;
                }
            }
        }
        // Bound the exponent outside the representable range. Avoid an
        // infinity in CSS geometry even for opposite i32 endpoints.
        factor *= 0.71_f64.powi(e.min(2048) as i32);
        let adjusted = if b < a {
            f64::from(size) / factor
        } else {
            f64::from(size) * factor
        };
        adjusted.clamp(0., f64::from(crate::layout2::value::LENGTH_LIMIT)) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mathml_hints_and_ua_rules_obey_namespace_and_author_cascade() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html>
           <style>#a { color:blue } #m{writing-mode:vertical-rl} #fake{display:inline math}</style>
           <span id=fake mathsize=33px>text</span><math id=m display=Block dir=RtL>
             <mi id=a mathcolor=red mathvariant=normal>x</mi><mi id=b mathsize=30px>abc</mi>
             <semantics><mi id=c>z</mi><annotation id=d>source</annotation></semantics>
             <mspace id=s width=12px height=7px depth=4px></mspace></math>"#,
        );
        let id = |name| dom.get_by_id(name).unwrap();
        for (element, key, value) in [
            ("m", "display", "block math"),
            ("m", "direction", "rtl"),
            ("m", "writing-mode", "horizontal-tb"),
            ("a", "color", "rgb(0, 0, 255)"),
            ("a", "text-transform", "none"),
            ("b", "text-transform", "math-auto"),
            ("b", "font-size", "30px"),
            ("fake", "font-size", "16px"),
            ("fake", "display", "inline"),
            ("d", "display", "none"),
            ("c", "display", "block math"),
            ("s", "width", "12px"),
            ("s", "height", "11px"),
        ] {
            assert_eq!(
                dom.cssom_resolved_value(id(element), key).as_deref(),
                Some(value),
                "{element} {key}"
            );
        }
        let m = id("m");
        dom.set_attr(m, "display", "inline");
        assert_eq!(
            dom.cssom_resolved_value(m, "display").as_deref(),
            Some("inline math")
        );
    }

    #[test]
    fn mathml_depth_and_compact_style_change_for_each_script_level() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><math id=m style="font-size:20px;font-family:monospace">
          <mfrac><msup id=n><mi>x</mi><mn id=p>2</mn></msup>
            <mi id=q>y</mi></mfrac><msqrt id=s><mi id=deep scriptlevel="+3">z</mi></msqrt>
          <mrow id=t scriptlevel="-1"></mrow><mi id=bad scriptlevel="3px">b</mi></math>"#,
        );
        let check = |dom: &Dom, items: &[(&str, &str)]| {
            for &(id, expected) in items {
                assert_eq!(
                    dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), "math-depth")
                        .as_deref(),
                    Some(expected),
                    "#{id}"
                );
            }
        };
        check(
            &dom,
            &[
                ("m", "0"),
                ("n", "1"),
                ("p", "2"),
                ("q", "1"),
                ("deep", "3"),
                ("t", "-1"),
                ("bad", "0"),
            ],
        );
        let n = dom.get_by_id("n").unwrap();
        let p = dom.get_by_id("p").unwrap();
        assert!(dom.font_px(p) > 0. && dom.font_px(p) < dom.font_px(n));
        dom.set_attr(dom.get_by_id("m").unwrap(), "display", "block");
        check(&dom, &[("n", "0"), ("p", "1"), ("q", "0")]);
        assert_eq!(dom.font_px(n), 20.);
        assert_eq!(
            dom.cssom_resolved_value(dom.get_by_id("q").unwrap(), "math-shift")
                .as_deref(),
            Some("compact")
        );
        dom.set_attr(n, "scriptlevel", "-2147483648");
        assert!(dom.font_px(n).is_finite());
    }
}
