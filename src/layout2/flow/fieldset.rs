//! HTML Rendering #the-fieldset-and-legend-elements. The legend is an
//! independent formatting context. Measure it against the original
//! fieldset, then hand the remaining block size to the anonymous content
//! box. This order breaks the percentage-size dependency.

use super::*;

/// A legend's position before relative offsets, in the fieldset border
/// box. Painting uses this rectangle even when the legend is transformed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LegendGap {
    pub rect: crate::render::CssRect,
    pub start: usize,
    pub spill: f32,
    // Start of the painted border within the space reserved for the
    // legend, and the extent of its opening along the block axis.
    inset: f32,
    cut_start: f32,
    cut_end: f32,
}

impl Frag {
    /// HTML #the-fieldset-and-legend-elements gives overflow and
    /// padding to the anonymous content box following the legend.
    /// CSS Overflow 3 #scrollport uses that box's padding edges.
    pub(in crate::layout2) fn scroll_padding_box(&self) -> crate::render::CssRect {
        let mut edges = self.border;
        if let Some(g) = &self.paint.legend_gap {
            edges[g.start] += g.spill;
        }
        let [top, right, bottom, left] = edges;
        crate::render::CssRect::new(
            self.x + left,
            self.y + top,
            (self.w - left - right).max(0.),
            (self.h - top - bottom).max(0.),
        )
    }

    pub(in crate::layout2) fn scroll_children(&self) -> &[Frag] {
        self.children
            .get(usize::from(self.paint.legend_gap.is_some())..)
            .unwrap_or_default()
    }

    /// HTML #the-fieldset-and-legend-elements. Center the border on
    /// the legend's static border box, within the reserved space. The
    /// decoration can be inset from the layout and hit-test rectangle.
    pub(in crate::layout2) fn decoration_box(&self) -> crate::render::CssRect {
        let mut r = crate::render::CssRect::new(self.x, self.y, self.w, self.h);
        if let Some(g) = &self.paint.legend_gap {
            if g.start == TOP {
                r.y += g.inset;
                r.height = (r.height - g.inset).max(0.);
            } else {
                if g.start == LEFT {
                    r.x += g.inset;
                }
                r.width = (r.width - g.inset).max(0.);
            }
        }
        r
    }

    /// The opening follows the legend's border edges in the inline
    /// direction and covers the complete start border and legend
    /// margins in the block direction. Intersect it with the painted
    /// area, which can include border-image outsets.
    pub(in crate::layout2) fn legend_opening(
        &self,
        area: crate::render::CssRect,
    ) -> Option<crate::render::CssRect> {
        let g = self.paint.legend_gap.as_deref()?;
        let (x0, y0, x1, y1) = if g.start == TOP {
            (g.rect.x, g.cut_start, g.rect.x + g.rect.width, g.cut_end)
        } else {
            let (a, b) = if g.start == RIGHT {
                (self.w - g.cut_end, self.w - g.cut_start)
            } else {
                (g.cut_start, g.cut_end)
            };
            (a, g.rect.y, b, g.rect.y + g.rect.height)
        };
        let x = (self.x + x0).max(area.x);
        let y = (self.y + y0).max(area.y);
        let w = (self.x + x1).min(area.x + area.width) - x;
        let h = (self.y + y1).min(area.y + area.height) - y;
        (w > 0. && h > 0.).then(|| crate::render::CssRect::new(x, y, w, h))
    }
}

pub(super) struct LaidLegend {
    frag: Frag,
    anchors: Vec<(NodeId, f32)>,
    relative: [f32; 2],
    gap: LegendGap,
}

impl LaidLegend {
    pub(super) fn spill(&self, edge: usize) -> f32 {
        if edge == self.gap.start {
            self.gap.spill
        } else {
            0.
        }
    }

    pub(super) fn attach(mut self, fieldset: &mut Frag, anchors: &mut Vec<(NodeId, f32)>) {
        let x = fieldset.x + self.gap.rect.x + self.relative[0];
        let y = fieldset.y + self.gap.rect.y + self.relative[1];
        Flow::offset_frag(&mut self.frag, x, y);
        self.frag.flow.offset_y = self.relative[1];
        anchors.extend(self.anchors.into_iter().map(|(node, dy)| (node, y + dy)));
        fieldset.children.insert(0, self.frag);
        fieldset.paint.legend_gap = Some(Box::new(self.gap));
    }
}

impl Flow<'_> {
    pub(super) fn lay_legend(
        &self,
        fieldset: &BoxNode,
        content_width: f32,
        height: Option<f32>,
        fieldset_basis: f32,
        inl: &InlineStyle,
    ) -> Option<LaidLegend> {
        let legend = fieldset.legend.as_deref()?;
        let s = &legend.style;
        let fs = &fieldset.style;
        let vertical = fs.vertical;
        let rtl = fs.rtl;
        let legend_inl = InlineStyle::for_box(self.dom, legend.node, s, inl, self.base);
        let h = self.horizontal(
            legend,
            content_width,
            height,
            &legend_inl,
            rtl,
            content_width,
        );
        let top = s.border[TOP] + self.pad(s, TOP, content_width);
        let bottom = s.border[BOTTOM] + self.pad(s, BOTTOM, content_width);
        let resolve =
            |length: &Len| self.height_value(length, legend, top, bottom, height, content_width);
        let min = resolve(&s.min_height).unwrap_or(0.);
        let max = resolve(&s.max_height).unwrap_or(f32::INFINITY).max(min);
        let def_h = resolve(&s.height).map(|v| v.clamp(min, max));
        let (mut frag, mut anchors) =
            self.item_frag(legend, h.content_w, content_width, def_h, inl);
        if def_h.is_none() {
            let natural = (frag.h - top - bottom).max(0.);
            let clamped = natural.clamp(min, max);
            if clamped != natural {
                (frag, anchors) =
                    self.item_frag(legend, h.content_w, content_width, Some(clamped), inl);
            }
        }
        // CSS Box Alignment #justify-self-property. The legend aligns
        // inside the fieldset's inline padding. Auto margins get first
        // claim on positive free space.
        let (margins, auto) = self.margins_of(s, content_width);
        let align = self
            .dom
            .computed_value_resolved(legend.node, "justify-self");
        let (before, after, inline_extent, available) = if vertical.is_some() {
            (TOP, BOTTOM, frag.h, height.unwrap_or(frag.h))
        } else {
            (LEFT, RIGHT, frag.w, content_width)
        };
        let free = available - inline_extent - margins[before] - margins[after];
        let offset = if auto[before] || auto[after] {
            match (auto[before], auto[after]) {
                (true, true) => free.max(0.) * 0.5,
                (true, false) => free.max(0.),
                _ => 0.,
            }
        } else {
            let value = align.as_deref().unwrap_or("normal");
            let free = if value.starts_with("safe ") {
                free.max(0.)
            } else {
                free
            };
            match value.split_ascii_whitespace().last().unwrap_or("") {
                "center" => free * 0.5,
                "left" if vertical.is_none() => 0.,
                "right" if vertical.is_none() => free,
                "end" | "flex-end" => {
                    if rtl {
                        0.
                    } else {
                        free
                    }
                }
                "self-start" if s.rtl => free,
                "self-end" if !s.rtl => free,
                _ => {
                    if rtl {
                        free
                    } else {
                        0.
                    }
                }
            }
        };
        let inline_pos =
            fs.border[before] + self.pad(fs, before, fieldset_basis) + margins[before] + offset;
        let (start, end, block_extent) = match vertical {
            None => (TOP, BOTTOM, frag.h),
            Some(false) => (LEFT, RIGHT, frag.w),
            Some(true) => (RIGHT, LEFT, frag.w),
        };
        let spill = (block_extent + margins[start] + margins[end] - fs.border[start]).max(0.);
        let border = fs.border[start];
        let block_pos = if spill > 0. {
            margins[start]
        } else if block_extent <= border {
            (border - block_extent) * 0.5
        } else {
            // Negative margins can make the margin box smaller than
            // the border. Keep the border behind the legend.
            margins[start].clamp(border - block_extent, 0.)
        };
        let inset = (block_pos + (block_extent - border) * 0.5).clamp(0., spill);
        let (x, y) = match vertical {
            None => (inline_pos, block_pos),
            Some(false) => (block_pos, inline_pos),
            Some(true) => {
                let border_width = content_width
                    + fs.border[LEFT]
                    + fs.border[RIGHT]
                    + self.pad(fs, LEFT, fieldset_basis)
                    + self.pad(fs, RIGHT, fieldset_basis);
                ((border_width - frag.w - block_pos).max(0.), inline_pos)
            }
        };
        let (dx, dy) = self.paint_offset(s, content_width, height, &mut frag);
        let gap = LegendGap {
            rect: crate::render::CssRect::new(x, y, frag.w, frag.h),
            start,
            spill,
            inset,
            cut_start: (block_pos - margins[start]).min(inset),
            cut_end: (block_pos + block_extent + margins[end]).max(inset + border),
        };
        Some(LaidLegend {
            frag,
            anchors,
            relative: [dx, dy],
            gap,
        })
    }
}
