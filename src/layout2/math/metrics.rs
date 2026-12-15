//! MathML Core #layout-constants-mathconstants. Scale design units only
//! at the boundary with the selected face. A constant of zero is valid.
use super::*;

pub(super) struct Metrics<'a> {
    pub face: Option<ttf_parser::Face<'a>>,
    pub constants: Option<ttf_parser::math::Constants<'a>>,
    pub scale: f32,
    pub em: f32,
    pub x_height: f32,
    pub rule: f32,
    pub axis: f32,
}

pub(super) fn with_font<T>(ctx: &InlineStyle, f: impl FnOnce(&Metrics<'_>) -> T) -> T {
    let selected = crate::text::first_available_font(&ctx.text_style());
    let face = selected
        .as_ref()
        .and_then(|data| ttf_parser::Face::parse(data.data.as_ref(), data.index).ok());
    let em = ctx.font_size;
    let scale = face
        .as_ref()
        .map_or(0., |font| em / f32::from(font.units_per_em()));
    let constants = face.as_ref().and_then(|font| font.tables().math?.constants);
    let x_height = face
        .as_ref()
        .and_then(ttf_parser::Face::x_height)
        .map_or(em * 0.5, |v| f32::from(v) * scale);
    let rule = face
        .as_ref()
        .and_then(ttf_parser::Face::underline_metrics)
        .map_or(0., |v| f32::from(v.thickness) * scale);
    let axis = constants.map_or(x_height * 0.5, |c| f32::from(c.axis_height().value) * scale);
    f(&Metrics {
        face,
        constants,
        scale,
        em,
        x_height,
        rule,
        axis,
    })
}

impl Metrics<'_> {
    pub fn get(
        &self,
        read: impl FnOnce(ttf_parser::math::Constants<'_>) -> i16,
        fallback: f32,
    ) -> f32 {
        self.constants
            .map_or(fallback, |c| f32::from(read(c)) * self.scale)
    }
}

/// MathML Core #layout-of-mtext: one typographic run exports its ink
/// bounds. The original glyph baseline and UTF-16 source spans survive
/// the shift. Complex content continues to use its CSS block metrics.
pub(super) fn ink(fragment: &mut Frag, edges: [f32; 4], auto_height: bool) -> Option<(f32, f32)> {
    use super::super::flow::FragKind;
    if crate::text::cell_metrics().is_some() {
        return None;
    }
    let [line] = fragment.children.as_mut_slice() else {
        return None;
    };
    let FragKind::Line(content) = &line.kind else {
        return None;
    };
    if !content.atom_boxes.is_empty() || content.pieces.is_empty() {
        return None;
    }
    let mut top = f32::INFINITY;
    let mut bottom = f32::NEG_INFINITY;
    let mut italic = 0.;
    let mut glyph_count = 0;
    for piece in &content.pieces {
        let shaped = piece.shaped.as_ref()?;
        for run in &shaped.runs {
            let data = run.font.data();
            let face = ttf_parser::Face::parse(data.data.as_ref(), data.index).ok()?;
            let scale = run.font_size / f32::from(face.units_per_em());
            for glyph in &run.glyphs {
                let g = ttf_parser::GlyphId(glyph.id.try_into().ok()?);
                let Some(bounds) = face.glyph_bounding_box(g) else {
                    continue;
                };
                let y = piece.y + glyph.y;
                top = top.min(y - f32::from(bounds.y_max) * scale);
                bottom = bottom.max(y - f32::from(bounds.y_min) * scale);
                glyph_count += 1;
                if glyph_count == 1
                    && let Some(correction) = face
                        .tables()
                        .math
                        .and_then(|t| t.glyph_info)
                        .and_then(|g| g.italic_corrections)
                        .and_then(|c| c.get(g))
                {
                    italic = f32::from(correction.value) * scale;
                }
            }
        }
    }
    if top > bottom {
        return None;
    }
    let baseline = edges[TOP] + content.baseline - top;
    line.y = edges[TOP] - top;
    if auto_height {
        let height = bottom - top;
        let old = fragment.h;
        fragment.h = edges[TOP] + height + edges[BOTTOM];
        if let Some(size) = fragment.content_size.as_mut() {
            size[1] = height;
        }
        if let Some(size) = fragment.css_size.as_mut() {
            size[1] = (size[1] + fragment.h - old).max(0.);
        }
    }
    fragment.flow.baseline = Some(baseline);
    Some((baseline, if glyph_count == 1 { italic } else { 0. }))
}
