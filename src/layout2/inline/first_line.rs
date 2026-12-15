//! CSS Pseudo 4 #first-text-line, #first-line-inheritance. Measure the
//! styled first line using the same line breaker and advances as normal
//! flow. Save its source endpoints (before case expansion), then split
//! only the text runs that straddle the line. This also lets innerText
//! use the very same spans when restoring whitespace across soft wraps.

use super::*;
use crate::text::transform::TextTransform;
use rustc_hash::FxHashMap;

pub(super) struct FirstLine {
    owner: NodeId,
    transform: TextTransform,
    ends: Option<FxHashMap<NodeId, u32>>,
}

fn inherited(dom: &Dom, node: NodeId) -> bool {
    dom.computed_value_resolved(node, "float")
        .is_none_or(|v| v == "none")
        && !matches!(
            dom.computed_value_resolved(node, "position").as_deref(),
            Some("absolute" | "fixed")
        )
}

// A first block child can supply the first formatted line of its parent.
// Stop at atomic inlines, table wrappers, flex/grid and out-of-flow boxes.
fn first_child_of(dom: &Dom, id: NodeId) -> Option<NodeId> {
    if !inherited(dom, id)
        || !matches!(
            dom.effective_display(id).as_deref(),
            Some("block" | "flow-root" | "list-item")
        )
    {
        return None;
    }
    let parent = dom.parent_flat(id)?;
    if !matches!(
        dom.effective_display(parent).as_deref(),
        Some("block" | "flow-root" | "list-item" | "inline-block" | "table-cell" | "table-caption")
    ) {
        return None;
    }
    for node in dom.flat_children(parent) {
        if node == id {
            return Some(parent);
        }
        match &dom.node(node).data {
            crate::dom::NodeData::Text(t) if !t.chars().all(is_collapsible_space) => return None,
            crate::dom::NodeData::Element { .. }
                if dom.effective_display(node).as_deref() != Some("none")
                    && inherited(dom, node) =>
            {
                return None;
            }
            _ => {}
        }
    }
    None
}

impl FirstLine {
    fn for_block(dom: &Dom, root: NodeId) -> Option<Self> {
        if root == NO_NODE || (!dom.has_line_rules() && !dom.has_first_line_style(root)) {
            return None;
        }
        let mut owner = root;
        loop {
            if dom.has_first_line_style(owner)
                && dom.pseudo_declares(owner, PseudoEl::FirstLine, "text-transform")
            {
                let transform = dom
                    .pseudo_layout_value(owner, PseudoEl::FirstLine, "text-transform")
                    .as_deref()
                    .and_then(TextTransform::from_css)?;
                return Some(Self {
                    owner,
                    transform,
                    ends: None,
                });
            }
            if dom.author_declares(owner, "text-transform") {
                return None;
            }
            owner = first_child_of(dom, owner)?;
        }
    }

    pub(super) fn styled_prefix(
        &self,
        dom: &Dom,
        origin: TextOrigin,
        text: &str,
        ctx: &InlineStyle,
    ) -> Option<(InlineStyle, usize, u32)> {
        if origin.is_none() || text.is_empty() {
            return None;
        }
        let limit = match &self.ends {
            None => u32::MAX,
            Some(ends) => ends.get(&origin.node)?.checked_sub(origin.offset)?,
        };
        if limit == 0 {
            return None;
        }
        let first_letter = matches!(ctx.pseudo, Some((_, PseudoEl::FirstLetter)));
        if let Some((owner, pseudo)) = ctx.pseudo
            && dom.pseudo_declares(owner, pseudo, "text-transform")
        {
            return None;
        }
        let mut ancestor = dom.parent_flat(origin.node);
        while let Some(node) = ancestor {
            if node == self.owner {
                break;
            }
            if dom.author_declares(node, "text-transform") {
                return None;
            }
            ancestor = dom.parent_flat(node);
        }
        let mut style = ctx.clone();
        style.transform = self.transform;
        if !first_letter {
            style.pseudo = Some((self.owner, PseudoEl::FirstLine));
        }
        let (mut end, mut units) = (text.len(), 0u32);
        if limit != u32::MAX {
            for (byte, c) in text.char_indices() {
                if units >= limit {
                    end = byte;
                    break;
                }
                units += c.len_utf16() as u32;
            }
        }
        Some((style, end, units))
    }
}

impl<'a, 'f, 't> Ifc<'a, 'f, 't> {
    pub(super) fn first_line_plan(
        &self,
        content: &'t [Inline],
        root: &InlineStyle,
        quirks: Option<NodeId>,
    ) -> Option<Box<FirstLine>> {
        if self.measuring || self.sideways || !self.on_first_line || root.pseudo.is_some() {
            return None;
        }
        let mut plan = FirstLine::for_block(self.dom, root.node)?;
        let mut floats = self.fc.as_deref().cloned();
        let env = floats.as_mut().map(|fc| FloatEnv {
            fc,
            boxes: self.float_boxes,
            left_x: self.content_left_x,
            top_y: self.content_top_y,
        });
        let mut trial = Ifc::new(
            self.dom,
            self.base,
            self.images,
            self.forms,
            self.vp,
            self.cb_w_px,
            self.cb_h_px,
            self.align,
            self.indent,
            env,
            self.atom_boxes,
        );
        trial.rtl = self.rtl;
        trial.line_budget = Some(1);
        trial.first_line_ascent = self.first_line_ascent;
        trial.first_line = Some(Box::new(plan));
        trial.run_resolved(content, root, quirks);
        if trial.lines.is_empty() {
            trial.finishing = true;
            trial.flush_line(false);
        }
        let first = trial.lines.first()?;
        let mut ends = FxHashMap::<NodeId, u32>::default();
        for span in first.pieces.iter().flat_map(|piece| &piece.sources) {
            let end = ends.entry(span.node).or_default();
            *end = (*end).max(span.offset_end);
        }
        if ends.is_empty() {
            return None;
        }
        plan = *trial.first_line.take()?;
        plan.ends = Some(ends);
        Some(Box::new(plan))
    }
}
