//! MathML Core #algorithms-for-glyph-stretching and #the-glyphassembly-table.
//! Shapes keep one source cluster even when painted as a series of parts.
use super::*;
use crate::text::{ShapedGlyph, ShapedText};
use ttf_parser::{Face, GlyphId, math::GlyphPart};

/// A requested size may come from untrusted CSS or from a font with a tiny
/// extender. Fall back to the largest available variant over this budget.
const MAX_PARTS: usize = 4096;

#[derive(Clone, Copy)]
pub(super) enum Target {
    Block(f32, f32),
    Inline(f32),
}

pub(super) struct Shape {
    pub text: ShapedText,
    pub correction: f32,
}

struct Assembly {
    parts: Vec<GlyphPart>,
    min: f32,
    correction: f32,
}

struct Glyph<'a> {
    face: Face<'a>,
    scale: f32,
    id: GlyphId,
    ch: char,
    inline: bool,
}

impl Glyph<'_> {
    fn width(&self, g: GlyphId) -> f32 {
        f32::from(self.face.glyph_hor_advance(g).unwrap_or(0))
    }
    fn bounds(&self, g: GlyphId) -> (f32, f32) {
        self.face
            .glyph_bounding_box(g)
            .map_or((0., 0.), |b| (f32::from(b.y_max), -f32::from(b.y_min)))
    }
    fn advance(&self, g: GlyphId) -> f32 {
        if self.inline {
            self.width(g)
        } else {
            let (a, d) = self.bounds(g);
            a + d
        }
    }
    fn construction(&self) -> Option<ttf_parser::math::GlyphConstruction<'_>> {
        let v = self.face.tables().math?.variants?;
        if self.inline {
            v.horizontal_constructions.get(self.id)
        } else {
            v.vertical_constructions.get(self.id)
        }
    }
    fn assembly(&self) -> Option<Assembly> {
        if let Some(c) = self.construction() {
            let a = c.assembly?;
            let min = self.face.tables().math?.variants?.min_connector_overlap;
            if usize::from(a.parts.len()) > MAX_PARTS {
                return None;
            }
            return Some(Assembly {
                parts: a.parts.into_iter().collect(),
                min: f32::from(min),
                correction: f32::from(a.italics_correction.value),
            });
        }
        // Optional Unicode construction for ordinary text fonts. Use only
        // parts in this face so all coordinates are in the same design units.
        let (sequence, extender) = dictionary::assembly(self.ch, self.inline)?;
        let mut parts = Vec::with_capacity(sequence.len());
        for (i, c) in sequence.chars().enumerate() {
            let id = self.face.glyph_index(c)?;
            let advance = self.advance(id);
            if advance <= 0. {
                return None;
            }
            parts.push(GlyphPart {
                glyph_id: id,
                start_connector_length: 0,
                end_connector_length: 0,
                full_advance: advance as u16,
                part_flags: ttf_parser::math::PartFlags(u16::from((extender >> i) & 1)),
            });
        }
        Some(Assembly {
            parts,
            min: 0.,
            correction: 0.,
        })
    }
    fn preferred(&self) -> f32 {
        let mut width = self.width(self.id);
        if let Some(c) = self.construction() {
            for v in c.variants.into_iter().take(MAX_PARTS) {
                width = width.max(self.width(v.variant_glyph));
            }
        }
        if let Some(a) = self.assembly()
            && a.plan(0.).is_some()
        {
            for p in a.parts {
                width = width.max(self.width(p.glyph_id));
            }
        }
        width * self.scale
    }
    fn simple(&self, id: GlyphId) -> Drawing {
        let (up, down) = self.bounds(id);
        let width = self.width(id);
        let correction = self
            .face
            .tables()
            .math
            .and_then(|m| m.glyph_info)
            .and_then(|g| g.italic_corrections);
        Drawing {
            size: Size {
                width,
                ascent: up,
                descent: down,
            },
            glyphs: vec![ShapedGlyph {
                id: u32::from(id.0),
                x: 0.,
                y: 0.,
                advance: width,
            }],
            correction: correction
                .and_then(|table| table.get(id))
                .map_or(0., |v| f32::from(v.value)),
        }
    }
    fn draw(&self, target: f32, root: bool) -> Option<Drawing> {
        let target = target / self.scale;
        let mut id = self.id;
        let c = self.construction();
        if c.is_none() && !root && dictionary::assembly(self.ch, self.inline).is_none() {
            return None;
        }
        if self.advance(id) < target {
            if let Some(c) = c {
                for variant in c.variants.into_iter().take(MAX_PARTS) {
                    id = variant.variant_glyph;
                    if f32::from(variant.advance_measurement) >= target {
                        return Some(self.simple(id));
                    }
                }
            }
            if let Some(a) = self.assembly()
                && let Some(plan) = a.plan(target)
            {
                return Some(a.draw(self, plan));
            }
            if c.is_none() && !root {
                return None;
            }
        }
        Some(self.simple(id))
    }
}

struct Plan {
    repeats: usize,
    overlap: f32,
    count: usize,
    span: f32,
}

impl Assembly {
    fn plan(&self, target: f32) -> Option<Plan> {
        let mut fixed = 0.;
        let mut growing = 0.;
        let mut n = 0;
        let mut max = f32::INFINITY;
        for (i, p) in self.parts.iter().enumerate() {
            let a = f32::from(p.start_connector_length);
            let b = f32::from(p.end_connector_length);
            let ext = p.part_flags.extender();
            // OpenType MATH §GlyphPart: start means bottom/left,
            // *opposite* the edge order in MathML Core §5.3.1's omax
            // list. An absent outer connector is encoded as zero.
            // Every joining edge (both edges on a repeater) must be
            // able to provide minConnectorOverlap.
            if ext || i > 0 {
                max = max.min(a);
            }
            if ext || i + 1 < self.parts.len() {
                max = max.min(b);
            }
            if max < self.min {
                return None;
            }
            if ext {
                growing += f32::from(p.full_advance);
                n += 1;
            } else {
                fixed += f32::from(p.full_advance);
            }
        }
        let step = growing - self.min * n as f32;
        if n == 0 || step <= 0. {
            return None;
        }
        let fixed_count = self.parts.len() - n;
        let repeats = ((target - fixed + self.min * (fixed_count as f32 - 1.)) / step)
            .ceil()
            .max(0.) as usize;
        let count = fixed_count.checked_add(repeats.checked_mul(n)?)?;
        if count > MAX_PARTS {
            return None;
        }
        let total = fixed + repeats as f32 * growing;
        let joins = count.saturating_sub(1) as f32;
        let overlap = if count <= 1 {
            0.
        } else {
            ((total - target) / joins).min(max).max(self.min)
        };
        Some(Plan {
            repeats,
            count,
            overlap,
            span: total - overlap * joins,
        })
    }
    fn draw(&self, g: &Glyph<'_>, plan: Plan) -> Drawing {
        let mut glyphs = Vec::with_capacity(plan.count);
        let mut pen = 0.;
        let mut size = Size::default();
        for part in &self.parts {
            let id = part.glyph_id;
            let (a, d) = g.bounds(id);
            let width = g.width(id);
            if g.inline {
                size.width = plan.span;
                size.ascent = size.ascent.max(a);
                size.descent = size.descent.max(d);
            } else {
                size.width = size.width.max(width);
                size.ascent = plan.span;
            }
            let step = f32::from(part.full_advance) - plan.overlap;
            let repeats = if part.part_flags.extender() {
                plan.repeats
            } else {
                1
            };
            for _ in 0..repeats {
                let (x, y) = if g.inline { (pen, 0.) } else { (0., -pen - d) };
                glyphs.push(ShapedGlyph {
                    id: u32::from(id.0),
                    x,
                    y,
                    advance: if g.inline { step } else { width },
                });
                pen += step;
            }
        }
        Drawing {
            size,
            glyphs,
            correction: self.correction,
        }
    }
}

struct Drawing {
    size: Size,
    glyphs: Vec<ShapedGlyph>,
    correction: f32,
}

fn with_glyph<T>(text: &ShapedText, inline: bool, f: impl FnOnce(&Glyph<'_>) -> T) -> Option<T> {
    let [run] = text.runs.as_slice() else {
        return None;
    };
    let [glyph] = run.glyphs.as_slice() else {
        return None;
    };
    let data = run.font.data();
    let face = Face::parse(data.data.as_ref(), data.index).ok()?;
    let id = GlyphId(glyph.id.try_into().ok()?);
    let scale = run.font_size / f32::from(face.units_per_em());
    if id.0 == 0 || scale <= 0. {
        return None;
    }
    let mut chars = text.text.chars();
    let mut ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if run.rtl {
        ch = crate::text::visual_text(&text.text).chars().next()?;
    }
    Some(f(&Glyph {
        face,
        scale,
        id,
        ch,
        inline,
    }))
}

pub(super) fn preferred(text: &ShapedText) -> f32 {
    with_glyph(text, false, |g| g.preferred()).unwrap_or(text.advance)
}

fn place(mut text: ShapedText, mut drawing: Drawing, scale: f32, center: Option<f32>) -> Shape {
    let width = drawing.size.width * scale;
    let height = (drawing.size.ascent + drawing.size.descent) * scale;
    let base = drawing.size.ascent * scale;
    let ascent = center.map_or(base, |mid| height * 0.5 + mid);
    for glyph in &mut drawing.glyphs {
        glyph.x *= scale;
        glyph.y = glyph.y * scale + base;
        glyph.advance *= scale;
    }
    text.runs[0].glyphs = drawing.glyphs;
    if let [c] = text.clusters.as_mut_slice() {
        c.x = 0.;
        c.advance = width;
    }
    text.advance = width;
    text.line_height = height;
    text.ascent = ascent;
    text.baseline = ascent;
    text.descent = height - ascent;
    text.leading = 0.;
    Shape {
        text,
        correction: drawing.correction * scale,
    }
}

pub(super) fn radical(text: ShapedText, target: f32) -> ShapedText {
    if let Some((Some(d), scale)) = with_glyph(&text, false, |g| (g.draw(target, true), g.scale)) {
        place(text, d, scale, None).text
    } else {
        text
    }
}

pub(super) fn shape(
    flow: &Flow<'_>,
    id: NodeId,
    op: Operator,
    target: Option<Target>,
    text: ShapedText,
) -> Option<Shape> {
    let inline = op.stretchy && op.inline;
    let (draw, scale, center) = with_glyph(&text, inline, |g| {
        let constants = g.face.tables().math.and_then(|m| m.constants);
        let axis = constants.map_or_else(
            || {
                g.face
                    .x_height()
                    .map_or(g.face.units_per_em() as f32 / 2., f32::from)
                    * 0.5
            },
            |c| f32::from(c.axis_height().value),
        ) * g.scale;
        let (target, center) = if op.stretchy {
            match target? {
                Target::Inline(w) if inline => (w, None),
                Target::Block(mut a, mut d) if !inline => {
                    if op.symmetric {
                        let half = (a - axis).max(d + axis);
                        a = half + axis;
                        d = half - axis;
                    }
                    let basis = g.advance(g.id) * g.scale;
                    let size = |name| operator::length(flow.dom, id, name, flow.vp, Some(basis));
                    let min = size("minsize").unwrap_or(basis).max(0.);
                    let max = size("maxsize").unwrap_or(f32::INFINITY).max(min);
                    let sum = a + d;
                    let t = sum.clamp(min, max);
                    if sum <= 0. {
                        a = min * 0.5 + axis;
                    } else if t != sum {
                        a = ((a - axis) * t / sum + axis).max(0.);
                    }
                    (t, Some(a - t * 0.5))
                }
                _ => return None,
            }
        } else if op.large
            && flow
                .dom
                .computed_value_resolved(id, "math-style")
                .as_deref()
                == Some("normal")
        {
            let target =
                constants.map_or(0., |c| f32::from(c.display_operator_min_height()) * g.scale);
            (target, op.symmetric.then_some(axis))
        } else {
            return None;
        };
        Some((g.draw(target, false)?, g.scale, center))
    })??;
    Some(place(text, draw, scale, center))
}

pub(super) fn apply(
    flow: &Flow<'_>,
    b: &BoxNode,
    op: Operator,
    target: Option<Target>,
    frag: &mut Frag,
    edges: [f32; 4],
    auto: [bool; 2],
) -> Option<(f32, f32)> {
    use crate::layout2::flow::FragKind;
    if op.core != Some(b.node)
        || (!op.stretchy && !op.large)
        || crate::text::cell_metrics().is_some()
    {
        return None;
    }
    let [line] = frag.children.as_mut_slice() else {
        return None;
    };
    let FragKind::Line(arc) = &mut line.kind else {
        return None;
    };
    let [piece] = arc.pieces.as_slice() else {
        return None;
    };
    let source = piece.shaped.as_ref()?;
    if !arc.atom_boxes.is_empty()
        || source.text.chars().count() != 1
        || flow.dom.text_content(b.node) != source.text
    {
        return None;
    }
    let Shape { text, correction } = shape(flow, b.node, op, target, source.clone())?;
    let w = text.advance;
    let h = text.line_height;
    let a = text.ascent;
    let d = text.descent;
    // Retain the run's source, style and selection metadata. Only glyphs
    // and their positions change. Never edit a cached sibling's fragment.
    let l = std::sync::Arc::make_mut(arc);
    let piece = &mut l.pieces[0];
    piece.shaped = Some(text);
    piece.x = 0.;
    piece.y = 0.;
    piece.box_width = w;
    piece.paint_width = w;
    piece.box_height = h;
    piece.paint_height = h;
    piece.ascent = a;
    piece.descent = d;
    l.width = w;
    l.height = h;
    l.ascent = a;
    l.descent = d;
    l.baseline = a;
    l.alignment_offset = 0.;
    l.band = [0., w];
    line.x = edges[LEFT];
    line.y = edges[TOP];
    line.w = w;
    line.h = h;
    let old = [frag.w, frag.h];
    if auto[0] {
        frag.w = w + edges[LEFT] + edges[RIGHT];
    }
    if auto[1] {
        frag.h = h + edges[TOP] + edges[BOTTOM];
    }
    for i in 0..2 {
        if !auto[i] {
            continue;
        }
        if let Some(size) = frag.content_size.as_mut() {
            size[i] = [w, h][i];
        }
        if let Some(size) = frag.css_size.as_mut() {
            size[i] = (size[i] + [frag.w, frag.h][i] - old[i]).max(0.);
        }
    }
    let baseline = edges[TOP] + a;
    frag.flow.baseline = Some(baseline);
    Some((baseline, correction))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mathml_assembly_validates_joins_and_limits_extender_work() {
        let part = |a, b, w, ext| GlyphPart {
            glyph_id: GlyphId(1),
            start_connector_length: a,
            end_connector_length: b,
            full_advance: w,
            part_flags: ttf_parser::math::PartFlags(ext),
        };
        let mut a = Assembly {
            parts: vec![part(0, 1000, 3000, 0), part(1000, 1000, 2000, 1)],
            min: 500.,
            correction: 0.,
        };
        let layout = a.plan(5000.).unwrap();
        assert_eq!(
            (layout.repeats, layout.overlap, layout.span),
            (2, 1000., 5000.)
        );
        assert!(a.plan(f32::MAX).is_none());
        a.parts[1].start_connector_length = 400;
        assert!(a.plan(5000.).is_none());
        a.parts[1] = part(1000, 1000, 500, 1);
        assert!(a.plan(5000.).is_none());
        a.parts.truncate(1);
        assert!(a.plan(5000.).is_none());
    }
}
