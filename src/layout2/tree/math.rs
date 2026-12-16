//! MathML Core #visual-formatting-model. Keep token content in the
//! existing CSS text engine, but group mathematical operands into boxes.
//! Only inter-element whitespace is dropped. HTML #mathml requires
//! ordinary character data in a row to behave as an anonymous mtext.

use super::*;
use crate::layout2::{NO_NODE, math::MathBox};

fn anonymous(content: Content) -> SharedBox {
    Arc::new(BoxNode {
        node: NO_NODE,
        style: BoxStyle::anonymous(),
        content,
        marker: None,
        marker_image: None,
        marker_inside: false,
        legend: None,
        oof: Vec::new(),
    })
}

impl Builder<'_> {
    pub(super) fn math_element(&mut self, node: NodeId, tag: &str, block: bool) -> Built {
        let mut style = BoxStyle::of(self.dom, node, self.vp);
        let parent_math = self.dom.parent_flat(node).is_some_and(|p| {
            self.dom.namespace_uri(p) == Some(crate::dom::mathml::NS)
                && matches!(
                    self.dom.effective_display(p).as_deref(),
                    Some("block math" | "inline math")
                )
        });
        if parent_math {
            style.float = None;
        }
        let mut oof = Vec::new();
        let mut kids = if tag == "mspace" {
            Vec::new()
        } else {
            self.children(node)
        };
        let b = if matches!(tag, "mi" | "mn" | "mo" | "ms" | "mtext")
            && !kids.iter().any(Built::is_block)
        {
            let mut inlines = Vec::new();
            for b in kids {
                if let Built::Inline(i) = b {
                    inlines.push(i);
                }
            }
            BoxNode {
                node,
                style,
                content: Content::Inlines(inlines),
                marker: None,
                marker_image: None,
                marker_inside: false,
                legend: None,
                oof,
            }
        } else {
            let mut children = Vec::with_capacity(kids.len());
            for child in kids.drain(..) {
                match child {
                    Built::Block(b) | Built::Inline(Inline::AtomBox(b)) => children.push(b),
                    Built::Inline(Inline::OutOfFlow(b)) => oof.push((children.len(), b)),
                    Built::Inline(Inline::Float(b)) => {
                        let mut b = Arc::unwrap_or_clone(b);
                        b.style.float = None;
                        children.push(Arc::new(b));
                    }
                    Built::Inline(Inline::Text(ref text, _))
                        if text.chars().all(is_collapsible_space) => {}
                    Built::Inline(Inline::Box { node, style, kids }) => {
                        children.push(Arc::new(BoxNode {
                            node,
                            style: (*style).clone(),
                            content: Content::Inlines(kids.to_vec()),
                            marker: None,
                            marker_image: None,
                            marker_inside: false,
                            legend: None,
                            oof: Vec::new(),
                        }))
                    }
                    Built::Inline(i) => children.push(anonymous(Content::Inlines(vec![i]))),
                    _ => {}
                }
            }
            let content = Content::Math(Box::new(MathBox::new(self.dom, tag, children)));
            BoxNode {
                node,
                style,
                content,
                marker: None,
                marker_image: None,
                marker_inside: false,
                legend: None,
                oof,
            }
        };
        let b = Arc::new(b);
        if b.style.position.out_of_flow() {
            Built::Inline(Inline::OutOfFlow(b))
        } else if b.style.float.is_some() {
            Built::Inline(Inline::Float(b))
        } else if block || self.items_parent {
            Built::Block(b)
        } else {
            Built::Inline(Inline::AtomBox(b))
        }
    }
}
