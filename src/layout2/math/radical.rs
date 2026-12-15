//! MathML Core #radicals-msqrt-mroot. A radical sign and rule belong
//! to the root's paint. Neither is a DOM text node or child operand.
use super::*;
use crate::layout2::{
    flow::{FragKind, LineFrag},
    inline::{InlineItem, Piece},
};
use crate::text::{ShapedText, shape_directed};

fn degree(font: &metrics::Metrics<'_>, width: f32) -> (f32, f32) {
    if crate::text::cell_metrics().is_some() {
        return (0., width);
    }
    let before = font
        .get(|c| c.radical_kern_before_degree().value, 5. * font.em / 18.)
        .max(0.);
    let after = font
        .get(
            |c| c.radical_kern_after_degree().value,
            -10. * font.em / 18.,
        )
        .max(-width);
    (before, before + width + after)
}

pub(super) fn width(ctx: &InlineStyle, rtl: bool, index: Option<f32>) -> f32 {
    let glyph = shape_directed("√", &ctx.text_style(), rtl);
    let sign = stretch::preferred(&glyph);
    sign + index.map_or(0., |w| metrics::with_font(ctx, |font| degree(font, w).1))
}

pub(super) fn layout(
    dom: &Dom,
    b: &BoxNode,
    ctx: &InlineStyle,
    items: &mut [Item],
    indexed: bool,
) -> (Size, Bar, Frag) {
    let (base_items, degree_items) = items.split_at_mut(if indexed { 1 } else { items.len() });
    let base = row(base_items, !indexed);
    let compact = dom.computed_value_resolved(b.node, "math-style").as_deref() == Some("compact");
    metrics::with_font(ctx, |font| {
        let (gap, thickness, extra) = if let Some(c) = crate::text::cell_metrics() {
            (0., c.height, 0.)
        } else {
            let gap = if compact {
                font.get(|c| c.radical_vertical_gap().value, 1.25 * font.rule)
            } else {
                font.get(
                    |c| c.radical_display_style_vertical_gap().value,
                    font.rule + 0.25 * font.x_height,
                )
            };
            (
                gap,
                font.get(|c| c.radical_rule_thickness().value, font.rule)
                    .max(0.),
                font.get(|c| c.radical_extra_ascender().value, font.rule),
            )
        };
        let glyph = stretch::radical(
            shape_directed("√", &ctx.text_style(), b.style.rtl),
            base.ascent + base.descent + gap + thickness,
        );
        let mut size = Size {
            width: base.width + glyph.advance,
            ascent: base.ascent + (gap + thickness + extra).max(0.),
            descent: base.descent,
        };
        size.descent = size.descent.max(glyph.line_height + extra - size.ascent);
        let mut top = extra;
        let mut start = 0.;
        if let [index] = degree_items {
            let (before, advance) = degree(font, index.width);
            start = advance;
            index.start = before;
            size.width += advance;
            let percent = font.constants.map_or(0.6, |c| {
                f32::from(c.radical_degree_bottom_raise_percent()) * 0.01
            });
            let bottom = size.descent - percent * (size.ascent + size.descent);
            index.shift = bottom - index.descent;
            let prev = size.ascent;
            size.ascent = size.ascent.max(index.ascent - index.shift);
            size.descent = size.descent.max(bottom + index.ascent);
            top += size.ascent - prev;
        }
        let base_start = start + glyph.advance;
        for item in base_items {
            item.start += base_start;
        }
        let bar = Bar {
            start: base_start,
            top,
            width: base.width,
            thickness,
        };
        let sign = sign(ctx, glyph, start, top);
        (size, bar, sign)
    })
}

fn sign(ctx: &InlineStyle, glyph: ShapedText, x: f32, y: f32) -> Frag {
    let (w, h, baseline) = (glyph.advance, glyph.line_height, glyph.baseline);
    let piece = Piece::shaped(
        InlineItem {
            text: "√".into(),
            terminal_text: None,
            kind: crate::layout2::ItemKind::Text,
            image: None,
            graphical_image: None,
            emph: ctx.emph,
            style_node: ctx.node,
            pseudo: ctx.pseudo,
            node: NO_NODE,
            link: None,
            crop: false,
            pixelated: false,
            invisible: ctx.invisible,
        },
        glyph,
    );
    Frag {
        x,
        y,
        w,
        h,
        kind: FragKind::Line(
            LineFrag {
                sideways: false,
                atom_boxes: Vec::new(),
                band: [0., w],
                alignment_offset: 0.,
                justification: 0.,
                pieces: vec![piece],
                contains_atomic_inline: false,
                empty_boxes: Vec::new(),
                width: w,
                height: h,
                baseline,
                ascent: baseline,
                descent: h - baseline,
                forced: false,
                laid: None,
            }
            .into(),
        ),
        ..Frag::empty()
    }
}
