//! CSSOM View §5 #dom-document-caretpositionfrompoint and §5.1.
//! Look up only the runs of the frontmost hit. Reuse the same visual
//! clusters, source offsets, transforms and scroll displacement as a
//! selection. Construct the reverse mapping lazily on the first query.

use super::{
    CssPoint, CssRect, FxHashMap, Index, IndexedLine, NodeId, Piece, ShapedText, TextSourceSpan,
    physical,
};
use crate::core::TextPoint;
use crate::dom::Dom;
use crate::layout2::{ItemKind, NO_NODE, Units, graphics, transform, value::Vp};
use crate::render::selection::{byte_at_x, byte_in_run, point_in_run, utf16_len};

#[derive(Debug, Default)]
pub(super) struct Pieces(FxHashMap<NodeId, Vec<(usize, usize)>>);

impl Pieces {
    pub(super) fn bytes(&self) -> usize {
        self.0.capacity() * std::mem::size_of::<(NodeId, Vec<(usize, usize)>)>()
            + self
                .0
                .values()
                .map(|v| v.capacity() * std::mem::size_of::<(usize, usize)>())
                .sum::<usize>()
    }
    fn new(index: &Index, dom: &Dom) -> Self {
        let mut all = Self::default();
        for (l, line) in index.lines.iter().enumerate() {
            for (p, piece) in line.line.laid_pieces().iter().enumerate() {
                if piece.sources.is_empty() && piece.item.kind != ItemKind::Form {
                    continue;
                }
                let mut register = |node| {
                    if node == NO_NODE {
                        return;
                    }
                    let list = all.0.entry(node).or_default();
                    if list.last() != Some(&(l, p)) {
                        list.push((l, p));
                    }
                };
                register(piece.item.node);
                for span in &piece.sources {
                    register(span.node);
                    if let Some(node) = dom.node(span.node).parent {
                        register(node);
                    }
                }
            }
        }
        all
    }
}

fn run_x(shaped: &ShapedText, byte: usize) -> f32 {
    let mut end = 0.;
    for c in &shaped.clusters {
        if c.text_range.contains(&byte) {
            return if c.rtl { c.x + c.advance } else { c.x };
        }
        if c.text_range.end == byte {
            end = if c.rtl { c.x } else { c.x + c.advance };
        }
    }
    end
}

fn to_visual(line: &IndexedLine, local: CssPoint) -> CssPoint {
    if line.line.sideways {
        CssPoint::new(
            local.y - line.bounds.y,
            line.bounds.x + line.bounds.width - local.x,
        )
    } else {
        CssPoint::new(local.x - line.bounds.x, local.y - line.bounds.y)
    }
}

struct Candidate {
    distance: (f32, f32),
    point: TextPoint,
    rect: CssRect,
}
struct Probe<'a> {
    target: NodeId,
    // HTML #concept-textarea/input-relevant-value uses UTF-16 in
    // the input value or the normalized textarea API value.
    control: Option<&'a str>,
    requested: Option<u32>,
    local: CssPoint,
}

impl Probe<'_> {
    fn run(
        &self,
        shaped: &ShapedText,
        spans: &[TextSourceSpan],
        origin: CssPoint,
    ) -> Option<Candidate> {
        let x = self.local.x - origin.x;
        let y = self.local.y - origin.y;
        let line_height = shaped.line_height.max(1.);
        let width = shaped.advance.max(0.);
        let distance = (
            (y - y.clamp(0., line_height)).abs(),
            (x - x.clamp(0., width)).abs(),
        );
        let byte = byte_at_x(shaped, x);
        if self.control.is_none() {
            if distance.0 > 0.01 || distance.1 > 0.01 {
                return None;
            }
            let point = point_in_run(&shaped.text, spans, byte)?;
            return Some(Candidate {
                distance,
                point,
                rect: CssRect::default(),
            });
        }
        let text = &shaped.text;
        let value = self.control?;
        let (offset, at) = if value.is_empty() {
            (0, 0)
        } else if !spans.is_empty() {
            if let Some(offset) = self.requested {
                (
                    offset,
                    byte_in_run(
                        text,
                        spans,
                        TextPoint {
                            node: self.target,
                            offset,
                        },
                    )?,
                )
            } else {
                (point_in_run(text, spans, byte)?.offset, byte)
            }
        } else {
            // Single-line values can use a glyph per character (e.g.
            // a password field). Count units in the unmasked value.
            if let Some(offset) = self.requested {
                let mut units = 0;
                let n = value
                    .chars()
                    .take_while(|c| {
                        units += c.len_utf16() as u32;
                        units <= offset
                    })
                    .count();
                (
                    offset.min(utf16_len(value)),
                    text.char_indices().nth(n).map_or(text.len(), |p| p.0),
                )
            } else {
                let n = text.get(..byte)?.chars().count();
                (
                    value.chars().take(n).map(|c| c.len_utf16() as u32).sum(),
                    byte,
                )
            }
        };
        let height = shaped.ascent + shaped.descent;
        Some(Candidate {
            distance,
            point: TextPoint {
                node: self.target,
                offset,
            },
            rect: CssRect::new(
                origin.x + run_x(shaped, at),
                origin.y + shaped.baseline - shaped.ascent,
                0.,
                height,
            ),
        })
    }

    fn piece(&self, dom: &Dom, piece: &Piece, vp: Vp) -> Option<Candidate> {
        let mut origin = CssPoint::new(piece.x + piece.paint_x, piece.y + piece.paint_y);
        let mut best = None;
        if let Some(control) = &piece.control_text {
            for run in &control.lines {
                let at = CssPoint::new(origin.x + run.x, origin.y + run.y);
                if let Some(hit) = self.run(&run.shaped, &run.sources, at) {
                    if self.requested.is_some() {
                        return Some(hit);
                    }
                    choose(&mut best, hit);
                }
            }
        } else if let Some(shaped) = &piece.shaped {
            if let Some(value) = self.control {
                origin.x += graphics::control_text_inset(
                    dom,
                    self.target,
                    piece,
                    shaped.advance,
                    value.is_empty(),
                    vp,
                );
            }
            best = self.run(shaped, &piece.sources, origin);
        }
        if best.is_none() && self.control == Some("") {
            let font = Units::used(dom, self.target);
            best = Some(Candidate {
                distance: (0., 0.),
                point: TextPoint {
                    node: self.target,
                    offset: 0,
                },
                rect: CssRect::new(origin.x, origin.y, 0., font.used_font_size().max(1.)),
            });
        }
        best
    }
}

fn choose(best: &mut Option<Candidate>, hit: Candidate) {
    if best.as_ref().is_none_or(|p| hit.distance < p.distance) {
        *best = Some(hit);
    }
}

impl Index {
    pub(in crate::layout2) fn caret(
        &self,
        dom: &Dom,
        target: NodeId,
        point: CssPoint,
        offset: Option<u32>,
        vp: Vp,
        mut displacement: impl FnMut(Option<NodeId>) -> CssPoint,
    ) -> Option<(TextPoint, CssRect)> {
        let pieces = self
            .caret_pieces
            .get_or_init(|| Pieces::new(self, dom))
            .0
            .get(&target)?;
        let control = match dom.tag_name(target) {
            Some("textarea") => Some(dom.textarea_api_value(target)),
            Some("input")
                if matches!(
                    dom.input_type(target).as_str(),
                    "text" | "password" | "search" | "tel" | "url" | "email" | "number"
                ) =>
            {
                Some(dom.input_value(target))
            }
            _ if offset.is_some() => return None,
            _ => None,
        };
        let mut best = None;
        for &(l, p) in pieces {
            let line = &self.lines[l];
            let piece = &line.line.laid_pieces()[p];
            if piece.item.invisible {
                continue;
            }
            // An input's synthetic line can share its parent's inline
            // formatting context. Include the editor's own scroll offset
            // for both point queries and the resulting caret rectangle.
            let owner = if control.is_some() && dom.tag_name(target) == Some("input") {
                Some(target)
            } else {
                line.owner
            };
            let delta = displacement(owner);
            let local = line
                .transform
                .inverse()?
                .map_point(CssPoint::new(point.x - delta.x, point.y - delta.y));
            let probe = Probe {
                target,
                control: control.as_deref(),
                requested: offset,
                local: to_visual(line, local),
            };
            if let Some(mut hit) = probe.piece(dom, piece, vp) {
                if offset.is_some() {
                    let rect = transform::bounds(line.transform, physical(line, hit.rect));
                    hit.rect = rect.translate(delta.x, delta.y);
                }
                choose(&mut best, hit);
                if best.as_ref().is_some_and(|p| p.distance == (0., 0.)) {
                    break;
                }
            }
        }
        best.map(|c| (c.point, c.rect))
    }
}
