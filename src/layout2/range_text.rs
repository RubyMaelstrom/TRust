//! CSSOM View #dom-range-getclientrects text geometry from canonical lines.
//! The index is built only when a Range needs text coordinates. Its owner is
//! the immutable layout snapshot, so mutations cannot reuse stale source spans.

use std::{
    mem::size_of,
    ops::Range,
    sync::{Arc, OnceLock},
};

use rustc_hash::FxHashMap;
use unicode_segmentation::UnicodeSegmentation;

use crate::core::CssPoint;
use crate::dom::NodeId;
use crate::render::{Affine2d, CssRect, selection::TextSourceSpan};
use crate::text::ShapedText;

use super::flow::{Frag, FragKind, LineFrag, TopFrag};
use super::inline::Piece;
mod caret;

#[derive(Debug, Default)]
pub(super) struct Index {
    lines: Vec<IndexedLine>,
    text: FxHashMap<NodeId, IndexedText>,
    caret_pieces: OnceLock<caret::Pieces>,
}

#[derive(Debug)]
struct IndexedLine {
    line: Arc<LineFrag>,
    shapes: Vec<OnceLock<Box<PieceShape>>>,
    bounds: CssRect,
    transform: Affine2d,
    // Unlike an element's own border box, the line moves with the contents
    // of its containing fragment, including that fragment's scroll offset.
    owner: Option<NodeId>,
}

#[derive(Debug, Default)]
struct IndexedText {
    pieces: Intervals<PieceIndex>,
    graphemes: OnceLock<Vec<Range<usize>>>,
}

#[derive(Debug)]
struct PieceIndex {
    line: usize,
    piece: usize,
    first_span: usize,
    more_spans: Vec<usize>,
    queries: OnceLock<Box<PieceQueries>>,
}

/// Together, sorted starts and prefix end maxima bound a range query even
/// when text-transform causes several fragments to share a DOM interval.
#[derive(Debug)]
struct Intervals<T>(Vec<Interval<T>>);

#[derive(Debug)]
struct Interval<T> {
    range: Range<usize>,
    end_limit: usize,
    value: T,
}

impl<T> Default for Intervals<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> Intervals<T> {
    fn push(&mut self, range: Range<usize>, value: T) {
        self.0.push(Interval {
            range,
            end_limit: 0,
            value,
        });
    }

    fn finish(&mut self) {
        if !self.0.is_sorted_by_key(|entry| entry.range.start) {
            self.0.sort_by_key(|entry| entry.range.start);
        }
        let mut end = 0;
        for entry in &mut self.0 {
            end = end.max(entry.range.end);
            entry.end_limit = end;
        }
    }

    // Include endpoint contacts here, since a collapsed caret can sit at
    // either edge. The callers apply inclusive or strict overlap as needed.
    fn touches(&self, range: &Range<usize>) -> impl Iterator<Item = &Interval<T>> {
        let start = self
            .0
            .partition_point(|entry| entry.end_limit < range.start);
        let end = self
            .0
            .partition_point(|entry| entry.range.start <= range.end);
        self.0[start..end]
            .iter()
            .filter(|entry| entry.range.end >= range.start)
    }

    fn retained_bytes(&self) -> usize {
        self.0.capacity() * size_of::<Interval<T>>()
    }
}

impl Index {
    pub(super) fn new(root: &Frag, fixed: &[Frag], top_layer: &[TopFrag]) -> Self {
        let mut index = Self::default();
        for fragment in std::iter::once(root)
            .chain(fixed)
            .chain(top_layer.iter().map(|top| &top.fragment))
        {
            index.visit(fragment, Affine2d::IDENTITY, None);
        }
        for text in index.text.values_mut() {
            text.pieces.finish();
        }
        index
    }

    fn visit(&mut self, fragment: &Frag, inherited: Affine2d, owner: Option<NodeId>) {
        let transform = inherited.then(super::transform::matrix(fragment));
        let owner = if fragment.node != super::NO_NODE
            && matches!(fragment.kind, FragKind::Block | FragKind::TableCell(_))
        {
            Some(fragment.node)
        } else {
            owner
        };
        if let FragKind::Line(line) = &fragment.kind {
            let line_id = self.lines.len();
            let mut has_text = false;
            for (piece_index, piece) in line.laid_pieces().iter().enumerate() {
                if piece.item.kind == crate::layout2::ItemKind::Form {
                    has_text = true;
                }
                for (span_index, span) in piece.sources.iter().enumerate() {
                    has_text = true;
                    let pieces = &mut self.text.entry(span.node).or_default().pieces;
                    let start = span.offset as usize;
                    let end = span.offset_end as usize;
                    if let Some(last) = pieces.0.last_mut()
                        && last.value.line == line_id
                        && last.value.piece == piece_index
                    {
                        last.range.start = last.range.start.min(start);
                        last.range.end = last.range.end.max(end);
                        last.value.more_spans.push(span_index);
                    } else {
                        pieces.push(
                            start..end,
                            PieceIndex {
                                line: line_id,
                                piece: piece_index,
                                first_span: span_index,
                                more_spans: Vec::new(),
                                queries: OnceLock::new(),
                            },
                        );
                    }
                }
            }
            if has_text {
                self.lines.push(IndexedLine {
                    line: line.clone(),
                    shapes: (0..line.laid_pieces().len())
                        .map(|_| OnceLock::new())
                        .collect(),
                    bounds: CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h),
                    transform,
                    owner,
                });
            }
        }
        // A nested Document has an independent initial containing block
        // and inherits none of the embedding frame's CSS transforms.
        let transform = if fragment.paint.child_viewport {
            Affine2d::IDENTITY
        } else {
            transform
        };
        for child in &fragment.children {
            self.visit(child, transform, owner);
        }
    }

    pub(super) fn rects(
        &self,
        node: NodeId,
        data: &str,
        units: Range<u32>,
        mut displacement: impl FnMut(Option<NodeId>) -> CssPoint,
    ) -> Vec<CssRect> {
        let Some(text) = self.text.get(&node) else {
            return Vec::new();
        };
        let collapsed = units.is_empty();
        let units = units.start as usize..units.end as usize;
        let units = if collapsed {
            units
        } else {
            expand_graphemes(
                text.graphemes.get_or_init(|| grapheme_intervals(data)),
                units,
            )
        };
        let mut hits: Vec<_> = text
            .pieces
            .touches(&units)
            .filter_map(|entry| {
                (collapsed || overlaps(&entry.range, &units)).then_some(&entry.value)
            })
            .collect();
        if !hits.is_sorted_by_key(|entry| (entry.line, entry.piece)) {
            hits.sort_unstable_by_key(|entry| (entry.line, entry.piece));
        }
        let mut rects = Vec::new();
        // Assemble adjacent equal-metric pieces before applying the line's
        // transform. Unioning rotated rectangles afterward changes the box.
        let mut pending: Option<(usize, CssRect)> = None;
        let mut flush = |line_id: usize, rect| {
            let line = &self.lines[line_id];
            let mut rect = super::transform::bounds(line.transform, rect);
            let delta = displacement(line.owner);
            rect.x += delta.x;
            rect.y += delta.y;
            rects.push(rect);
        };
        for piece_index in hits {
            let line = &self.lines[piece_index.line];
            let piece = &line.line.laid_pieces()[piece_index.piece];
            let Some(shaped) = &piece.shaped else {
                continue;
            };
            let shape = line.shapes[piece_index.piece]
                .get_or_init(|| Box::new(PieceShape::new(&piece.item.text, shaped)));
            let queries = piece_index
                .queries
                .get_or_init(|| Box::new(PieceQueries::new(piece, piece_index, shape)));
            let Some([left, right]) =
                queries.bounds(&piece.item.text, shaped, shape, &units, collapsed)
            else {
                continue;
            };
            let ascent = shaped.ascent;
            let descent = shaped.descent;
            let x = piece.x + piece.paint_x + left;
            let y = piece.y + piece.paint_y + shaped.baseline - ascent;
            let advance = right - left;
            let height = ascent + descent;
            let rect = CssRect::new(x, y, advance, height);
            if collapsed {
                flush(piece_index.line, physical(line, rect));
                break;
            }
            if let Some((id, previous)) = &mut pending
                && *id == piece_index.line
                && (previous.y - rect.y).abs() < 0.01
                && (previous.height - rect.height).abs() < 0.01
                && (previous.x + previous.width + 0.01 >= rect.x)
                && (rect.x + rect.width + 0.01 >= previous.x)
            {
                let right = (previous.x + previous.width).max(rect.x + rect.width);
                previous.x = previous.x.min(rect.x);
                previous.width = right - previous.x;
                continue;
            }
            if let Some((id, previous)) = pending.replace((piece_index.line, rect)) {
                flush(id, physical(&self.lines[id], previous));
            }
        }
        if let Some((id, rect)) = pending {
            flush(id, physical(&self.lines[id], rect));
        }
        rects
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.caret_pieces.get().map_or(0, caret::Pieces::bytes)
            + self.lines.capacity() * size_of::<IndexedLine>()
            + self
                .lines
                .iter()
                .map(|line| {
                    line.shapes.capacity() * size_of::<OnceLock<Box<PieceShape>>>()
                        + line
                            .shapes
                            .iter()
                            .filter_map(OnceLock::get)
                            .map(|shape| size_of::<PieceShape>() + shape.retained_bytes())
                            .sum::<usize>()
                })
                .sum::<usize>()
            + self.text.capacity() * size_of::<(NodeId, IndexedText)>()
            + self
                .text
                .values()
                .map(|text| {
                    text.pieces.retained_bytes()
                        + text
                            .graphemes
                            .get()
                            .map_or(0, |units| units.capacity() * size_of::<Range<usize>>())
                        + text
                            .pieces
                            .0
                            .iter()
                            .map(|piece| piece.value.more_spans.capacity() * size_of::<usize>())
                            .sum::<usize>()
                        + text
                            .pieces
                            .0
                            .iter()
                            .filter_map(|piece| piece.value.queries.get())
                            .map(|query| size_of::<PieceQueries>() + query.retained_bytes())
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}

fn physical(line: &IndexedLine, rect: CssRect) -> CssRect {
    if line.line.sideways {
        CssRect::new(
            line.bounds.x + line.bounds.width - rect.y - rect.height,
            line.bounds.y + rect.x,
            rect.height,
            rect.width,
        )
    } else {
        CssRect::new(
            line.bounds.x + rect.x,
            line.bounds.y + rect.y,
            rect.width,
            rect.height,
        )
    }
}

// The Range's offsets are in original DOM UTF-16, even after CSS text
// transformations. Only original graphemes with an interior boundary can
// change a requested interval, so the usual ASCII case retains no table.
fn grapheme_intervals(data: &str) -> Vec<Range<usize>> {
    if data.is_ascii() && !data.contains('\r') {
        return Vec::new();
    }
    let mut start = 0;
    let mut intervals = Vec::new();
    for grapheme in data.graphemes(true) {
        let end = start + crate::render::selection::utf16_len(grapheme) as usize;
        if end - start > 1 {
            intervals.push(start..end);
        }
        start = end;
    }
    intervals
}

fn expand_graphemes(graphemes: &[Range<usize>], units: Range<usize>) -> Range<usize> {
    let containing = |unit| {
        let at = graphemes.partition_point(|grapheme| grapheme.end <= unit);
        graphemes.get(at).filter(|grapheme| grapheme.start < unit)
    };
    containing(units.start).map_or(units.start, |g| g.start)
        ..containing(units.end).map_or(units.end, |g| g.end)
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

#[derive(Debug)]
enum SourceBytes {
    Shaped {
        span: TextSourceSpan,
        /// Starting UTF-16 offset in the laid-out piece if the source map
        /// preserves length, including unchanged non-ASCII text.
        exact: Option<usize>,
    },
    CollapsedSpace(Range<usize>),
}

#[derive(Debug)]
struct PieceShape {
    /// Offsets between UTF-16 code units in the shaped piece. A boundary
    /// inside a surrogate pair maps forward to the next UTF-8 boundary.
    utf16_bytes: Vec<usize>,
    /// Most pieces are already in byte order. Mixed-direction pieces keep
    /// an index into the original glyph geometry.
    reordered_clusters: Option<Intervals<usize>>,
}

impl PieceShape {
    fn new(text: &str, shaped: &ShapedText) -> Self {
        let mut utf16_bytes = Vec::new();
        if !text.is_ascii() {
            utf16_bytes.push(0);
            for (byte, ch) in text.char_indices() {
                utf16_bytes.extend(std::iter::repeat_n(byte + ch.len_utf8(), ch.len_utf16()));
            }
        }
        let ordered = shaped.clusters.windows(2).all(|pair| {
            let first = &pair[0].text_range;
            let second = &pair[1].text_range;
            first.start <= second.start && first.end <= second.end
        });
        let reordered_clusters = (!ordered).then(|| {
            let mut intervals = Intervals::default();
            for (index, cluster) in shaped.clusters.iter().enumerate() {
                intervals.push(cluster.text_range.clone(), index);
            }
            intervals.finish();
            intervals
        });
        Self {
            utf16_bytes,
            reordered_clusters,
        }
    }

    fn unit_at(&self, byte: usize) -> usize {
        if self.utf16_bytes.is_empty() {
            byte
        } else {
            self.utf16_bytes
                .partition_point(|&offset| offset <= byte)
                .saturating_sub(1)
        }
    }

    fn byte_at(
        &self,
        text: &str,
        span: TextSourceSpan,
        exact: Option<usize>,
        source: usize,
    ) -> usize {
        match exact {
            Some(start) => {
                let unit = start + source - span.offset as usize;
                self.utf16_bytes.get(unit).copied().unwrap_or(unit)
            }
            None => span.byte_at(text, source as u32),
        }
    }

    fn each_cluster(
        &self,
        shaped: &ShapedText,
        bytes: &Range<usize>,
        mut visit: impl FnMut(usize),
    ) {
        if let Some(reordered) = &self.reordered_clusters {
            for entry in reordered.touches(bytes) {
                visit(entry.value);
            }
        } else {
            let start = shaped
                .clusters
                .partition_point(|c| c.text_range.end < bytes.start);
            let end = shaped
                .clusters
                .partition_point(|c| c.text_range.start <= bytes.end);
            for i in start..end {
                visit(i);
            }
        }
    }

    fn retained_bytes(&self) -> usize {
        self.utf16_bytes.capacity() * size_of::<usize>()
            + self
                .reordered_clusters
                .as_ref()
                .map_or(0, Intervals::retained_bytes)
    }
}

#[derive(Debug)]
struct PieceQueries {
    sources: Intervals<SourceBytes>,
}

impl PieceQueries {
    fn new(piece: &Piece, index: &PieceIndex, shape: &PieceShape) -> Self {
        let mut sources = Intervals::default();
        for i in std::iter::once(index.first_span).chain(index.more_spans.iter().copied()) {
            let span = piece.sources[i];
            let start = span.offset as usize;
            let end = span.offset_end as usize;
            let first = shape.unit_at(span.start as usize);
            let last = shape.unit_at(span.end as usize);
            let exact = (last - first == end - start).then_some(first);
            sources.push(start..end, SourceBytes::Shaped { span, exact });
            // CSS Text #white-space-phase-1: the first space owns the
            // materialized advance. The remaining offsets mark its gap.
            if let Some(after) = piece.sources.get(i + 1)
                && after.node == span.node
                && span.end < after.start
                && span.offset_end < after.offset
            {
                sources.push(
                    end..after.offset as usize,
                    SourceBytes::CollapsedSpace(span.end as usize..after.start as usize),
                );
            }
        }
        sources.finish();
        Self { sources }
    }

    fn caret(
        &self,
        text: &str,
        shaped: &ShapedText,
        shape: &PieceShape,
        units: &Range<usize>,
    ) -> Option<f32> {
        let point = units.start;
        let mut byte = None;
        let mut space = None;
        for source in self.sources.touches(units) {
            match &source.value {
                SourceBytes::Shaped { span, exact } => {
                    byte = Some(shape.byte_at(text, *span, *exact, point));
                    break;
                }
                SourceBytes::CollapsedSpace(bytes)
                    if source.range.start < point && point < source.range.end =>
                {
                    space = Some(bytes.start);
                }
                SourceBytes::CollapsedSpace(_) => {}
            }
        }
        let byte = byte.or(space)?;
        let mut start = usize::MAX;
        let mut end = usize::MAX;
        shape.each_cluster(shaped, &(byte..byte), |index| {
            let cluster = &shaped.clusters[index];
            if cluster.text_range.contains(&byte) {
                start = start.min(index);
            } else if cluster.text_range.end == byte {
                end = end.min(index);
            }
        });
        let x = if let Some(cluster) = shaped.clusters.get(start) {
            if cluster.rtl {
                cluster.x + cluster.advance
            } else {
                cluster.x
            }
        } else if let Some(cluster) = shaped.clusters.get(end) {
            if cluster.rtl {
                cluster.x
            } else {
                cluster.x + cluster.advance
            }
        } else {
            shaped.advance
        };
        Some(x)
    }

    fn bounds(
        &self,
        text: &str,
        shaped: &ShapedText,
        shape: &PieceShape,
        units: &Range<usize>,
        collapsed: bool,
    ) -> Option<[f32; 2]> {
        if collapsed {
            let x = self.caret(text, shaped, shape, units)?;
            return Some([x, x]);
        }

        let mut bounds: Option<[f32; 2]> = None;
        for source in self.sources.touches(units) {
            let from = units.start.max(source.range.start);
            let to = units.end.min(source.range.end);
            if from >= to {
                continue;
            }
            let bytes = match &source.value {
                SourceBytes::Shaped { span, exact } => {
                    shape.byte_at(text, *span, *exact, from)..shape.byte_at(text, *span, *exact, to)
                }
                SourceBytes::CollapsedSpace(bytes) if units.contains(&source.range.start) => {
                    bytes.clone()
                }
                SourceBytes::CollapsedSpace(_) => continue,
            };
            shape.each_cluster(shaped, &bytes, |index| {
                let cluster = &shaped.clusters[index];
                if overlaps(&bytes, &cluster.text_range) {
                    let bounds = bounds.get_or_insert([cluster.x, cluster.x + cluster.advance]);
                    bounds[0] = bounds[0].min(cluster.x);
                    bounds[1] = bounds[1].max(cluster.x + cluster.advance);
                }
            });
        }
        bounds
    }

    fn retained_bytes(&self) -> usize {
        self.sources.retained_bytes()
    }
}
