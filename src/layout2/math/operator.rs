//! MathML Core #dictionary-based-attributes. The computed form belongs
//! to the outer embellished operator. Lengths use the core mo's font.
use super::dictionary;
use crate::dom::{Dom, NodeId, mathml::NS};
use crate::layout2::{
    NO_NODE, Units,
    tree::{BoxNode, Content, SharedBox},
    value::{Len, Vp},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Space,
    Operator(NodeId),
    Ordinary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Form {
    Prefix,
    Infix,
    Postfix,
}

pub(super) fn scripted(name: &str) -> bool {
    matches!(
        name,
        "msub" | "msup" | "msubsup" | "mmultiscripts" | "munder" | "mover" | "munderover"
    )
}

pub(crate) fn classify(dom: &Dom, b: &BoxNode) -> Class {
    if let Content::Math(m) = &b.content {
        return m.class;
    }
    if b.node == NO_NODE {
        return Class::Space;
    }
    if dom.namespace_uri(b.node) != Some(NS) {
        return Class::Ordinary;
    }
    match dom.tag_name(b.node) {
        Some("mo") => Class::Operator(b.node),
        Some("mtext" | "mspace") => Class::Space,
        _ => Class::Ordinary,
    }
}

pub(crate) fn group(dom: &Dom, name: &str, children: &[SharedBox]) -> Class {
    if name == "mspace" {
        return Class::Space;
    }
    if scripted(name) || name == "mfrac" {
        return children
            .first()
            .map_or(Class::Ordinary, |first| match classify(dom, first) {
                op @ Class::Operator(_) => op,
                _ => Class::Ordinary,
            });
    }
    if matches!(name, "msqrt" | "mroot" | "mtable") {
        return Class::Ordinary;
    }
    let mut group = Class::Space;
    for child in children {
        match classify(dom, child) {
            Class::Space => (),
            op @ Class::Operator(_) if group == Class::Space => group = op,
            _ => return Class::Ordinary,
        }
    }
    group
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Operator {
    pub before: f32,
    pub after: f32,
    pub stretchy: bool,
    pub symmetric: bool,
    pub large: bool,
    pub movable: bool,
    pub inline: bool,
    pub core: Option<NodeId>,
}

pub(super) fn length(dom: &Dom, id: NodeId, attr: &str, vp: Vp, basis: Option<f32>) -> Option<f32> {
    let value = dom.get_attribute_ns(id, None, attr)?.trim();
    // A unitless nonzero number isn't a MathML <length-percentage>.
    if value.parse::<f64>().is_ok_and(|v| v != 0.) {
        return None;
    }
    Len::parse(value, Units::used(dom, id), vp)?.resolve(basis)
}

fn bool_attr(dom: &Dom, node: NodeId, attr: &str, default: bool) -> bool {
    match dom.get_attribute_ns(node, None, attr) {
        Some(v) if v.eq_ignore_ascii_case("true") => true,
        Some(v) if v.eq_ignore_ascii_case("false") => false,
        _ => default,
    }
}

impl Operator {
    fn read(dom: &Dom, id: NodeId, form: Form, vp: Vp) -> Self {
        let explicit = dom.get_attribute_ns(id, None, "form").and_then(|s| {
            match s.to_ascii_lowercase().as_str() {
                "prefix" => Some(Form::Prefix),
                "postfix" => Some(Form::Postfix),
                "infix" => Some(Form::Infix),
                _ => None,
            }
        });
        let text = if dom.child_iter(id).any(|c| dom.tag_name(c).is_some()) {
            String::new()
        } else {
            dom.text_content(id)
        };
        let cat = dictionary::category(&text, explicit.unwrap_or(form))
            .or_else(|| {
                if explicit.is_some() {
                    None
                } else {
                    [Form::Infix, Form::Postfix, Form::Prefix]
                        .into_iter()
                        .find_map(|f| dictionary::category(&text, f))
                }
            })
            .unwrap_or(b'0');
        let (l, r) = match cat {
            b'B' => (4., 4.),
            b'C' | b'H' | b'J' => (3., 3.),
            b'D'..=b'G' | b'I' | b'K' => (0., 0.),
            b'L' => (3., 0.),
            b'M' => (0., 3.),
            _ => (5., 5.),
        };
        let unit = Units::used(dom, id).used_font_size() / 18.;
        let space = |name, default| length(dom, id, name, vp, Some(default)).unwrap_or(default);
        let mut chars = text.chars();
        Self {
            before: space("lspace", l * unit),
            after: space("rspace", r * unit),
            stretchy: bool_attr(
                dom,
                id,
                "stretchy",
                matches!(cat, b'A' | b'F' | b'G' | b'I'),
            ),
            symmetric: bool_attr(
                dom,
                id,
                "symmetric",
                matches!(cat, b'F' | b'G' | b'H' | b'J'),
            ),
            large: bool_attr(dom, id, "largeop", matches!(cat, b'H' | b'J')),
            movable: bool_attr(dom, id, "movablelimits", cat == b'J'),
            inline: chars.next().is_some_and(dictionary::inline_stretch) && chars.next().is_none(),
            core: Some(id),
        }
    }
}

/// Classify a row in two passes. Neither operator lookup nor inferred
/// form scans all of an operator's siblings individually.
pub(super) fn row(dom: &Dom, name: &str, children: &[SharedBox], vp: Vp) -> Vec<Operator> {
    let mut non_spaces = children
        .iter()
        .enumerate()
        .filter_map(|(i, b)| (classify(dom, b) != Class::Space).then_some(i));
    let first = non_spaces.next();
    let last = non_spaces.next_back();
    children
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let Class::Operator(op) = classify(dom, b) else {
                return Operator::default();
            };
            let form = if scripted(name) {
                if i == 0 { Form::Infix } else { Form::Postfix }
            } else if matches!(name, "mfrac" | "mroot") || last.is_none() {
                Form::Infix
            } else if Some(i) == first {
                Form::Prefix
            } else if Some(i) == last {
                Form::Postfix
            } else {
                Form::Infix
            };
            Operator::read(dom, op, form, vp)
        })
        .collect()
}
