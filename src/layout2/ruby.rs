//! CSS Ruby 1 #interlinear-layout, #line-height and #rubypos.
//! Keep the base and its readings in source order for selection. Only
//! translate the fragments, never splice annotation text into base text.

use super::NO_NODE;
mod breaks;

use super::flow::{Flow, Frag, first_baseline};
use super::intrinsic::IMode;
use super::style::{InlineStyle, LEFT, RIGHT};
use super::tree::SharedBox;
use crate::dom::NodeId;

pub(super) struct Column {
    pub children: Vec<Frag>,
    pub anchors: Vec<(NodeId, f32)>,
    pub height: f32,
    pub baseline: f32,
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Base,
    Over,
    Under,
    Right,
}

impl Flow<'_> {
    fn ruby_position(&self, b: &SharedBox, ctx: &InlineStyle) -> String {
        // The annotation container owns the position. A bare rt has
        // an anonymous container inheriting from the ruby, not the rt.
        let node = if b.node != NO_NODE
            && self.dom.effective_display(b.node).as_deref() == Some("ruby-text-container")
        {
            b.node
        } else {
            ctx.node
        };
        self.dom
            .computed_value_resolved(node, "ruby-position")
            .unwrap_or_else(|| "alternate".into())
    }

    pub(super) fn ruby_width(&self, levels: &[SharedBox], ctx: &InlineStyle) -> f32 {
        let mut width = 0_f32;
        let mut right = 0.;
        for (i, level) in levels.iter().enumerate() {
            let w = self.contribution(level, IMode::Max, ctx, None);
            if i != 0
                && self.ruby_position(level, ctx) == "inter-character"
                && level.style.vertical.is_none()
            {
                right += w;
            } else {
                width = width.max(w);
            }
        }
        width + right
    }

    pub(super) fn ruby_column(
        &self,
        levels: &[SharedBox],
        width: f32,
        ctx: &InlineStyle,
    ) -> Column {
        let mut box_only = true;
        let mut previous = None;
        let mut over = 0.;
        let mut under = 0.;
        let mut right = 0.;
        let mut side_height = 0_f32;
        let mut items = Vec::with_capacity(levels.len());
        for (i, level) in levels.iter().enumerate() {
            let s = &level.style;
            let side = if i == 0 {
                Side::Base
            } else {
                let pos = self.ruby_position(level, ctx);
                let side = if pos == "inter-character" && s.vertical.is_none() {
                    Side::Right
                } else if pos.contains("alternate")
                    && let Some(prev) = previous
                {
                    if prev == Side::Over {
                        Side::Under
                    } else {
                        Side::Over
                    }
                } else if pos.contains("under") {
                    Side::Under
                } else {
                    Side::Over
                };
                if side != Side::Right {
                    previous = Some(side);
                }
                side
            };
            let (margin, _) = self.margins_of(s, width);
            let edges = [LEFT, RIGHT].map(|i| margin[i] + self.pad(s, i, width) + s.border[i]);
            let natural = self.contribution(level, IMode::Max, ctx, None);
            let (mut fragment, anchors) = self.item_frag(
                level,
                (natural - edges[0] - edges[1]).max(0.),
                width,
                None,
                ctx,
            );
            // CSS Ruby 1 #interlinear-block: a level containing only
            // atomic boxes spans their margin boxes. A synthetic line
            // strut under a baseline-aligned box is not another reading.
            if let [line, atom] = fragment.children.as_slice()
                && let super::flow::FragKind::Line(line) = &line.kind
                && line.pieces.is_empty()
                && line.atom_boxes.len() == 1
                && atom.flow.inline_box
                && s.height.is_auto()
                && s.border == [0.; 4]
                && fragment.content_offset == [0.; 2]
            {
                let end = line.atom_boxes[0].y + line.atom_boxes[0].box_height;
                if end > 0. && end < fragment.h {
                    fragment.h = end;
                    if let Some(size) = &mut fragment.content_size {
                        size[1] = end;
                    }
                    if let Some(size) = &mut fragment.css_size {
                        size[1] = end;
                    }
                }
            } else {
                box_only = false;
            }
            let dy = match side {
                Side::Over => {
                    over += fragment.h;
                    -over
                }
                Side::Under => {
                    let y = under;
                    under += fragment.h;
                    y
                }
                Side::Right => {
                    side_height = side_height.max(fragment.h);
                    let x = right;
                    right += fragment.w;
                    x
                }
                Side::Base => 0.,
            };
            items.push((fragment, anchors, side, dy));
        }
        let base = &items[0].0;
        let font = crate::text::shape(" ", &ctx.text_style());
        let base_height = if base.h == 0. {
            font.line_height
        } else {
            base.h
        };
        let base_line = first_baseline(base).unwrap_or(font.baseline);
        // Reuse half-leading before adding height to the line. A cell font
        // consumes one physical row per level.
        let leading = if box_only || crate::text::cell_metrics().is_some() {
            0.
        } else {
            ((font.line_height - ctx.font_size) * 0.5).max(0.)
        };
        // CSS Ruby 1 #line-height: ensure identical consecutive lines
        // fit. Both half-leadings between those lines are available.
        let spare = 2. * leading;
        let top = (over - spare).max(0.);
        let bottom = (under - (spare - over).max(0.)).max(0.);
        let height = (top + base_height + bottom).max(side_height);
        let base_y = top + (height - (top + base_height + bottom)) * 0.5;
        let mut result = Column {
            height,
            baseline: base_y + base_line,
            children: Vec::with_capacity(items.len()),
            anchors: Vec::new(),
        };
        for (level, (mut frag, anchors, side, offset)) in levels.iter().zip(items) {
            let node = if level.node == NO_NODE {
                level.style.inline_context.unwrap_or(ctx.node)
            } else {
                level.node
            };
            let extra = (width - right - frag.w).max(0.);
            let start = self
                .dom
                .computed_value_resolved(node, "ruby-align")
                .as_deref()
                == Some("start");
            let dx = if side == Side::Right {
                width - right + offset
            } else if start {
                if self
                    .dom
                    .computed_value_resolved(node, "direction")
                    .as_deref()
                    == Some("rtl")
                {
                    extra
                } else {
                    0.
                }
            } else {
                extra * 0.5
            };
            let dy = match side {
                Side::Base => base_y,
                Side::Over => base_y + leading + offset,
                Side::Under => base_y + base_height - leading + offset,
                Side::Right => (height - frag.h) * 0.5,
            };
            let (x, y) = self.paint_offset(&level.style, width, Some(height), &mut frag);
            let dy = dy + y;
            Self::offset_frag(&mut frag, dx + x, dy);
            result.children.push(frag);
            result
                .anchors
                .extend(anchors.into_iter().map(|(id, y)| (id, y + dy)));
        }
        result
    }
}
