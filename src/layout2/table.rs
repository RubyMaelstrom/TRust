//! Table layout (CSS 2.1 §17), ported onto the box-tree inputs.
//!
//! A `Content::Table` box carries its cells already placed on a grid
//! (`colspan`/`rowspan` resolved in `tree.rs`), its column width preferences,
//! and its captions. This module computes the used column widths — the
//! automatic algorithm (§17.5.2.2), or the fixed algorithm (§17.5.2.1) when
//! `table-layout:fixed` meets a definite width — lays each cell as its own
//! independent formatting context at its spanned width (via `item_frag`, so
//! nested tables recurse), sizes each row to its tallest cell (§17.5.3), and
//! places the cells with vertical alignment (§17.5.4).
//!
//! Everything is f32 CSS px; only the terminal adapter quantizes the resulting
//! fragments. Cell fragments retain their row and row-group background
//! positioning rectangles for CSS 2.2 §17.5.1's layered painting model.

use crate::dom::NodeId;
use crate::layout2::{Units, css_length_px};

use super::flow::{Flow, Frag, FragKind};
use super::intrinsic::IMode;
use super::style::{Align2, BOTTOM, InlineStyle, LEFT, RIGHT, TOP};
use super::tree::{BoxNode, ColSpec, TableBox, declared_track_width};
use super::value::{LENGTH_LIMIT, Len, Node};

#[derive(Clone, Copy)]
enum CellAlign {
    Baseline,
    Block(super::style::BlockContentAlign),
    Offset(f32),
}

/// The resolved column geometry of a table.
pub(super) struct TableCols {
    /// Per-column used width (px): the border-box width available to a
    /// single-span cell in that column.
    pub widths: Vec<f32>,
    /// Horizontal border-spacing between columns (px).
    pub bs: f32,
    pub bs_y: f32,
    /// The table's used content width (px): `Σ widths + bs·(ncols−1)` over
    /// the visible columns.
    pub table_w: f32,
    /// CSS Tables 3 #visible-track: the columns `visibility: collapse`
    /// removes (on the column or its column group). Their widths remain the
    /// as-if-visible widths that cell layout uses.
    pub collapsed: Vec<bool>,
}

/// How the width offered to the table grid was determined.
#[derive(Clone, Copy)]
pub(super) enum TableWidth {
    /// Available content band for an intrinsically-sized table.
    Auto,
    /// A flex/grid layout assigned the used width of a table with auto width.
    Imposed,
    /// The table's own declared width was resolved before column layout.
    Specified,
}

/// Which dimensions an item formatting context assigned to the table wrapper.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum TableItemSize {
    Band,
    Inline,
    /// Externally allotted wrapper block size. The limits apply to the grid.
    Wrapper([f32; 2]),
}

impl Flow<'_> {
    /// Resolve column widths within the offered content width (CSS 2 §17.5.2
    /// and CSS Tables 3 #computing-the-table-width).
    pub(super) fn table_columns(
        &self,
        tb: &TableBox,
        table: &BoxNode,
        avail_w: f32,
        width: TableWidth,
        inl: &InlineStyle,
    ) -> TableCols {
        let ncols = tb.ncols;
        let (bs, bs_y) = self.table_border_spacing(tb.style_source);
        let caption_min = self.table_caption_min_width(tb, table, inl);
        let avail_w = avail_w.max(caption_min);
        if ncols == 0 {
            return TableCols {
                widths: Vec::new(),
                bs,
                bs_y,
                table_w: if matches!(width, TableWidth::Auto) || table.style.vertical.is_some() {
                    caption_min
                } else {
                    avail_w
                },
                collapsed: Vec::new(),
            };
        }
        let collapsed = self.collapsed_tracks(&tb.col_boxes, ncols);
        // CSS 2.2 §17.5.5: a collapsed column's space is made available;
        // the layout is otherwise as if it were visible.
        let hidden = |widths: &[f32]| -> f32 {
            (0..ncols)
                .filter(|&c| collapsed[c])
                .map(|c| widths.get(c).copied().unwrap_or(0.0) + bs)
                .sum()
        };
        let spacing = bs * (ncols + 1) as f32;
        if tb.fixed_layout && matches!(width, TableWidth::Specified) {
            let specs = self.fixed_column_specs(tb, bs);
            let widths = fixed_columns(&specs, (avail_w - spacing).max(0.0));
            let table_w = (widths.iter().sum::<f32>() + spacing - hidden(&widths)).max(0.0);
            return TableCols {
                widths,
                bs,
                bs_y,
                table_w,
                collapsed,
            };
        }

        // Space available to the columns' content (the band, less spacing).
        let avail = (avail_w - spacing).max(1.0);

        // Per-column min/max content widths + explicit width preferences (the
        // shared metrics; a declared px cap clamps to the band for layout).
        let (col_min, col_max, col_w) = self.table_col_metrics(tb, bs, Some(avail), avail, inl);

        let min_sum = col_min.iter().sum::<f32>().max(caption_min - spacing);
        let max_sum = percent_expanded_max(&col_max, &col_w);
        // Used table content width (§17.5.2.2): auto uses MAX when it fits the
        // band, else the band; a definite width fills the band (which already
        // equals `width − spacing`); never below MIN.
        let used = if matches!(width, TableWidth::Auto) {
            if max_sum <= avail {
                max_sum.max(min_sum)
            } else {
                avail.max(min_sum)
            }
        } else {
            avail.max(min_sum)
        };

        let target = distribute_widths(&col_min, &col_max, &col_w, used);
        let table_w = (target.iter().sum::<f32>() + spacing - hidden(&target)).max(0.0);
        TableCols {
            widths: target,
            bs,
            bs_y,
            table_w,
            collapsed,
        }
    }

    /// CSS 2.2 #fixed-table-layout and CSS Tables 3 #computing-column-measures:
    /// column declarations take precedence over the first row's cells.
    fn fixed_column_specs(&self, tb: &TableBox, spacing: f32) -> Vec<Option<FixedWidth>> {
        let mut specs = vec![None; tb.ncols];
        for (spec, &(column, group)) in specs.iter_mut().zip(&tb.col_boxes) {
            if let Some(node) = column.or(group) {
                let raw = self.dom.computed_value_resolved(node, "width");
                let width = Len::parse_or(
                    raw.as_deref(),
                    Units::of(self.dom, node),
                    self.vp,
                    Len::Auto,
                );
                *spec = FixedWidth::from_len(&width, || declared_track_width(self.dom, node));
            }
        }
        for cell in tb.cells.iter().take_while(|cell| cell.row == 0) {
            let style = &cell.b.style;
            let Some(mut width) =
                FixedWidth::from_len(&style.width, || declared_track_width(self.dom, cell.b.node))
            else {
                continue;
            };
            // CSS Tables 3 #width-distribution-in-fixed-mode: percentage
            // widths ignore cell edges. A length uses the cell's outer width.
            if width.percent == 0.0 {
                let edges = style.border[LEFT]
                    + style.border[RIGHT]
                    + self.pad(style, LEFT, 0.0)
                    + self.pad(style, RIGHT, 0.0);
                width.length = if style.border_box {
                    width.length.max(edges)
                } else {
                    width.length + edges
                };
            }
            let cols = &mut specs[cell.col..(cell.col + cell.colspan).min(tb.ncols)];
            width.length = (width.length - spacing * cols.len().saturating_sub(1) as f32).max(0.0)
                / cols.len() as f32;
            width.percent /= cols.len() as f32;
            for spec in cols {
                spec.get_or_insert(width);
            }
        }
        specs
    }

    /// CSS Tables 3 #visible-track: whether each track (or its group) has
    /// `visibility: collapse`.
    fn collapsed_tracks(
        &self,
        boxes: &[(Option<NodeId>, Option<NodeId>)],
        count: usize,
    ) -> Vec<bool> {
        let collapse = |node: Option<NodeId>| {
            node.is_some_and(|node| {
                self.dom
                    .computed_value_resolved(node, "visibility")
                    .is_some_and(|value| value.trim().eq_ignore_ascii_case("collapse"))
            })
        };
        (0..count)
            .map(|index| {
                boxes
                    .get(index)
                    .is_some_and(|&(track, group)| collapse(track) || collapse(group))
            })
            .collect()
    }

    /// Lay the table's cells at their resolved column widths and return the
    /// cell fragments (positioned absolutely at `content_x`/`content_top`) and
    /// the grid's height (px). Row heights come from the laid cell heights
    /// (§17.5.3); vertical alignment places each cell in its row band
    /// (§17.5.4).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn table_grid(
        &self,
        tb: &TableBox,
        cols: &TableCols,
        content_x: f32,
        content_top: f32,
        def_ch: Option<f32>,
        inl: &InlineStyle,
        anchors: &mut Vec<(NodeId, f32)>,
    ) -> (Vec<Frag>, f32) {
        let ncols = tb.ncols;
        let nrows = tb.nrows;
        if ncols == 0 || nrows == 0 {
            return (Vec::new(), 0.0);
        }
        let bs = cols.bs;
        let bs_y = cols.bs_y;
        // Column left edges (with inter-column spacing). CSS Tables 3
        // #bounding-box-assignment positions boxes by the visible tracks
        // only: a collapsed column takes no width and no spacing.
        let col_collapsed = |c: usize| cols.collapsed.get(c).copied().unwrap_or(false);
        let mut col_x = vec![0.0f32; ncols];
        let mut acc = bs;
        for (c, x) in col_x.iter_mut().enumerate() {
            *x = acc;
            if !col_collapsed(c) {
                acc += cols.widths.get(c).copied().unwrap_or(1.0) + bs;
            }
        }
        let row_collapsed = self.collapsed_tracks(&tb.row_boxes, nrows);
        // The breadth of the visible tracks a span covers, with the spacing
        // between them.
        let visible_span =
            |sizes: &[f32], hidden: &dyn Fn(usize) -> bool, start: usize, end: usize, gap: f32| {
                let visible: Vec<usize> = (start..end).filter(|&i| !hidden(i)).collect();
                visible
                    .iter()
                    .map(|&i| sizes.get(i).copied().unwrap_or(0.0))
                    .sum::<f32>()
                    + gap * visible.len().saturating_sub(1) as f32
            };

        // Lay every cell at its spanned-column width. HTML's `cellpadding`
        // is an ordinary padding hint on the cells (HTML Rendering #tables-2).
        struct Laid {
            frag: Frag,
            anchors: Vec<(NodeId, f32)>,
            /// The cell's spanned border-box width (px) — its CB for %.
            cell_w: f32,
            /// The border-box height its content needs, which vertical
            /// alignment distributes the rest of the row against (CSS 2.2
            /// §17.5.3), even when its 'height' made the cell taller.
            content_h: f32,
            align: CellAlign,
            baseline: f32,
        }
        let mut row_baselines = vec![0_f32; nrows];
        let mut laid: Vec<Laid> = Vec::with_capacity(tb.cells.len());
        for cell in &tb.cells {
            let end = (cell.col + cell.colspan).min(ncols);
            let span = end.saturating_sub(cell.col).max(1);
            let cell_w = cols.widths[cell.col..end].iter().sum::<f32>() + bs * (span - 1) as f32;
            let s = &cell.b.style;
            // The cell's own border+padding wrap its content (item_frag adds
            // them around the imposed content width).
            let cbp = s.border[LEFT]
                + s.border[RIGHT]
                + self.pad(s, LEFT, cell_w)
                + self.pad(s, RIGHT, cell_w);
            let content_w = (cell_w - cbp).max(0.0);
            // CSS 2.2 §17.5.3: a cell's 'height' is a minimum for its row;
            // content taller than it grows the cell. Quirks Mode #the-table-
            // cell-height-box-sizing-quirk measures it as a border box.
            let vertical_edges = s.border[TOP]
                + s.border[BOTTOM]
                + self.pad(s, TOP, cell_w)
                + self.pad(s, BOTTOM, cell_w);
            let def_h = s.height.resolve(def_ch).map(|v| {
                if self.in_quirks_document(cell.b.node) {
                    (v - vertical_edges).max(0.0)
                } else {
                    v.max(0.0)
                }
            });
            let natural = self.item_frag(&cell.b, content_w, cell_w, None, inl);
            let content_h = natural.0.h;
            let (frag, anc) = match def_h {
                Some(h) if natural.0.h - vertical_edges < h => {
                    self.item_frag(&cell.b, content_w, cell_w, Some(h), inl)
                }
                _ => natural,
            };
            let align = self.cell_align(cell.b.node);
            let mut baseline = 0.;
            if matches!(align, CellAlign::Baseline) && cell.row < nrows {
                baseline = super::flow::first_baseline(&frag)
                    .unwrap_or_else(|| content_h - s.border[BOTTOM] - self.pad(s, BOTTOM, cell_w));
                row_baselines[cell.row] = row_baselines[cell.row].max(baseline);
            }
            laid.push(Laid {
                align,
                baseline,
                frag,
                anchors: anc,
                cell_w,
                content_h,
            });
        }

        // CSS 2.2 §17.5.1: row backgrounds extend through cells originating
        // in that row (including rowspans), but their image positioning area
        // remains the ordinary row rectangle. Separate-border gaps retain
        // the TABLE background. Row-group layers precede row layers.
        // https://www.w3.org/TR/CSS22/tables.html#table-layers
        let mut group_rows = std::collections::HashMap::<NodeId, (usize, usize)>::new();
        let cell_rows: Vec<_> = tb
            .cells
            .iter()
            .map(|cell| {
                let row = (cell.b.node != super::NO_NODE)
                    .then(|| self.dom.parent_flat(cell.b.node))
                    .flatten()
                    .filter(|&n| self.dom.effective_display(n).as_deref() == Some("table-row"));
                let group = row.and_then(|r| self.dom.parent_flat(r)).filter(|&n| {
                    matches!(
                        self.dom.effective_display(n).as_deref(),
                        Some("table-row-group" | "table-header-group" | "table-footer-group")
                    )
                });
                if let Some(group) = group {
                    let end = (cell.row + cell.rowspan).min(nrows);
                    group_rows
                        .entry(group)
                        .and_modify(|span| {
                            span.0 = span.0.min(cell.row);
                            span.1 = span.1.max(end);
                        })
                        .or_insert((cell.row, end));
                }
                (row, group)
            })
            .collect();

        // CSS 2.2 §17.5.3: space above each baseline-aligned cell is
        // part of the height needed in its row or row span. The tallest
        // single-row cell (including this space) sets each row; a
        // row-spanning cell whose box exceeds its spanned rows pushes the
        // deficit onto its last row.
        let required = |l: &Laid, row: usize| {
            if matches!(l.align, CellAlign::Baseline) {
                l.frag.h.max(l.content_h + row_baselines[row] - l.baseline)
            } else {
                l.frag.h
            }
        };
        let mut row_h = vec![0.0f32; nrows];
        for (cell, l) in tb.cells.iter().zip(&laid) {
            if cell.rowspan <= 1 && cell.row < nrows {
                row_h[cell.row] = row_h[cell.row].max(required(l, cell.row));
            }
        }
        // A row's own 'height' is also a minimum (HTML maps `tr height`).
        // Rows sized only by their content are the auto-height rows of CSS
        // Tables 3 #height-distribution-algorithm.
        let mut sized = vec![false; nrows];
        for (cell, &(row, _)) in tb.cells.iter().zip(&cell_rows) {
            if cell.row >= nrows {
                continue;
            }
            if cell.rowspan <= 1 && !cell.b.style.height.is_auto() {
                sized[cell.row] = true;
            }
            if let Some(height) = row.and_then(|row| self.row_height(row, def_ch)) {
                row_h[cell.row] = row_h[cell.row].max(height);
                sized[cell.row] = true;
            }
        }
        for (cell, l) in tb.cells.iter().zip(&laid) {
            if cell.rowspan <= 1 {
                continue;
            }
            let end = (cell.row + cell.rowspan).min(nrows);
            if end <= cell.row {
                continue;
            }
            let need = required(l, cell.row);
            let have: f32 =
                row_h[cell.row..end].iter().sum::<f32>() + bs_y * (end - cell.row - 1) as f32;
            if need > have {
                row_h[end - 1] += need - have;
            }
        }
        // CSS Tables 3 #height-distribution-algorithm: a definite table
        // height beyond its rows grows them. Like Gecko, auto-height rows
        // share the extra in proportion to their heights (equally when all
        // are empty); with no auto-height row, every row does.
        if let Some(target) = def_ch {
            let used = row_h.iter().sum::<f32>() + bs_y * (nrows + 1) as f32;
            let extra = target - used;
            if extra > 0.0 {
                let auto: Vec<usize> = (0..nrows).filter(|&r| !sized[r]).collect();
                let rows = if auto.is_empty() {
                    (0..nrows).collect()
                } else {
                    auto
                };
                let total: f32 = rows.iter().map(|&r| row_h[r]).sum();
                for &r in &rows {
                    row_h[r] += if total > 0.0 {
                        extra * row_h[r] / total
                    } else {
                        extra / rows.len() as f32
                    };
                }
            }
        }
        let mut row_y = vec![0.0f32; nrows];
        let mut acc = bs_y;
        for r in 0..nrows {
            row_y[r] = acc;
            if !row_collapsed[r] {
                acc += row_h[r] + bs_y;
            }
        }
        let table_h = acc.max(0.0);

        // Place each cell at its column/row origin, vertically aligned in its
        // (possibly taller) row band per `vertical-align`/`valign`.
        let mut frags: Vec<Frag> = Vec::with_capacity(laid.len());
        for ((cell, mut l), (row, group)) in tb.cells.iter().zip(laid).zip(cell_rows) {
            let end = (cell.row + cell.rowspan).min(nrows);
            let hidden_row = |r: usize| row_collapsed[r];
            let span_h = visible_span(&row_h, &hidden_row, cell.row, end, bs_y);
            let col_end = (cell.col + cell.colspan).min(ncols);
            let spans_collapsed =
                (cell.row..end).any(hidden_row) || (cell.col..col_end).any(col_collapsed);
            // CSS Tables 3 #bounding-box-assignment: the tracks set the
            // cell's final width, even when its padding exceeds that width.
            l.frag.w = if spans_collapsed {
                visible_span(&cols.widths, &col_collapsed, cell.col, col_end, bs)
            } else {
                l.cell_w
            };
            if cell.b.style.border_box
                && let Some(size) = &mut l.frag.css_size
            {
                size[0] = l.frag.w;
            }
            let slack = span_h - l.content_h;
            let dy_valign = match l.align {
                CellAlign::Baseline => row_baselines[cell.row] - l.baseline,
                CellAlign::Block(align) => align.offset(slack),
                CellAlign::Offset(fraction) => slack.max(0.) * fraction,
            };
            if let Some(baseline) = &mut l.frag.flow.baseline {
                *baseline += dy_valign;
            }
            // §9.4.3 relative offset / transform translation — a cell's CB for
            // percentages is its own box.
            let (rx, ry) = self.paint_offset(&cell.b.style, l.cell_w, Some(span_h), &mut l.frag);
            let x = content_x + col_x[cell.col] + rx;
            let y = content_top + row_y[cell.row] + ry;
            // Vertical alignment moves content, not the cell's background
            // and border. Every cell occupies its full resolved row span.
            for child in &mut l.frag.children {
                Flow::offset_frag(child, 0.0, dy_valign);
            }
            if spans_collapsed {
                // CSS 2.2 §17.5.5: the cell keeps only its visible tracks.
                l.frag.h = span_h;
            } else {
                l.frag.h = span_h.max(l.frag.h);
            }
            let mut layers = Vec::new();
            if let Some(group) = group {
                let (first, end) = group_rows[&group];
                let h = row_y[end - 1] + row_h[end - 1] - row_y[first];
                layers.push((
                    group,
                    [
                        content_x + bs - x,
                        content_top + row_y[first] - y,
                        cols.table_w - 2.0 * bs,
                        h,
                    ],
                ));
            }
            if let Some(row) = row {
                layers.push((
                    row,
                    [
                        content_x + bs - x,
                        content_top + row_y[cell.row] - y,
                        cols.table_w - 2.0 * bs,
                        row_h[cell.row],
                    ],
                ));
            }
            if !layers.is_empty() {
                l.frag.kind = FragKind::TableCell(layers.into_boxed_slice());
            }
            l.frag.paint.border_collapsed = tb.collapsed.is_some();
            Flow::offset_frag(&mut l.frag, x, y);
            for (n, ay) in l.anchors {
                anchors.push((n, ay + y + dy_valign));
            }
            frags.push(l.frag);
        }
        // CSS 2.2 §17.6.2: collapsed borders are centered on the grid lines
        // and painted once each, by the table, after every cell background
        // (Appendix E). A zero-size fragment at the grid origin carries the
        // lines, so later fragment offsets move them with the cells. A
        // positioned cell paints later still, so it keeps a reference to
        // repaint them over its own background.
        if let Some(borders) = &tb.collapsed {
            let mut xs = col_x.clone();
            xs.push(col_x[ncols - 1] + cols.widths.get(ncols - 1).copied().unwrap_or(1.0));
            let mut ys = row_y.clone();
            ys.push(row_y[nrows - 1] + row_h[nrows - 1]);
            let paint = std::sync::Arc::new(CollapsedPaint {
                borders: borders.clone(),
                xs: xs.into_boxed_slice(),
                ys: ys.into_boxed_slice(),
            });
            for (cell, frag) in tb.cells.iter().zip(&mut frags) {
                if frag.paint.positioned || frag.paint.sc {
                    frag.paint.collapsed_borders = Some(std::sync::Arc::new(CollapsedRef {
                        paint: paint.clone(),
                        origin: [content_x - frag.x, content_top - frag.y],
                        cell: Some([
                            cell.row,
                            cell.col,
                            (cell.row + cell.rowspan).min(nrows),
                            (cell.col + cell.colspan).min(ncols),
                        ]),
                    }));
                }
            }
            let mut painter = Frag::empty();
            painter.x = content_x;
            painter.y = content_top;
            painter.paint.collapsed_borders = Some(std::sync::Arc::new(CollapsedRef {
                paint,
                origin: [0.0; 2],
                cell: None,
            }));
            frags.push(painter);
        }
        (frags, table_h)
    }

    /// Per-column min/max content widths (px) and the explicit width
    /// preferences (CSS 2.1 §17.5.2.2): single-column cell contributions
    /// first, then spanning cells widen their columns, then a declared px
    /// column width raises that column's max-content. Shared by the layout
    /// (a definite `cap`/`pct_basis` = the band) and the intrinsic-size query
    /// (`cap` = None, `pct_basis` = 0 — percentages behave as auto, declared
    /// widths uncapped, per css-sizing-3 §5.2.2).
    fn table_col_metrics(
        &self,
        tb: &TableBox,
        bs: f32,
        cap: Option<f32>,
        pct_basis: f32,
        inl: &InlineStyle,
    ) -> (Vec<f32>, Vec<f32>, Vec<Option<ColSpec>>) {
        let ncols = tb.ncols;
        // Explicit width preference: a `<col>`/`<colgroup>` width first
        // (§17.5.2.1 lists column elements ahead of first-row cells), else a
        // declared width on the column's first single-span cell.
        let mut col_w: Vec<Option<ColSpec>> = (0..ncols)
            .map(|c| tb.col_specs.get(c).copied().flatten())
            .collect();
        // A fixed width replaces the max-content preference of its column:
        // the column's other cells then contribute only their min-content.
        // Find those columns and each cell's width in one pass, rather than
        // rescanning every cell once per column. Keep the first specified
        // single-cell width as the column preference, even if a later cell
        // contributes a fixed width to its constrainedness.
        let mut fixed_cols: Vec<bool> = col_w
            .iter()
            .map(|width| matches!(width, Some(ColSpec::Px(_))))
            .collect();
        let mut single_widths = Vec::with_capacity(tb.cells.len());
        for cell in &tb.cells {
            let width = if cell.colspan == 1 && cell.col < ncols {
                let width = declared_track_width(self.dom, cell.b.node);
                if col_w[cell.col].is_none() {
                    col_w[cell.col] = width;
                }
                fixed_cols[cell.col] |= matches!(width, Some(ColSpec::Px(_)));
                width
            } else {
                None
            };
            single_widths.push(width);
        }

        let mut col_min = vec![0.0f32; ncols];
        let mut col_max = vec![0.0f32; ncols];
        // Single-column cells first.
        for (cell, width) in tb.cells.iter().zip(single_widths) {
            if cell.colspan != 1 || cell.col >= ncols {
                continue;
            }
            let (mn, mx) = self.cell_min_max(cell, width, cap, pct_basis, inl);
            let fixed = matches!(width, Some(ColSpec::Px(_)));
            col_min[cell.col] = col_min[cell.col].max(mn);
            col_max[cell.col] = col_max[cell.col].max(if fixed_cols[cell.col] && !fixed {
                mn
            } else {
                mx
            });
        }
        // CSS Tables 3 #computing-column-measures: cells spanning N columns
        // update the measures based on cells of span up to N-1, in order of
        // increasing span.
        let mut spans: Vec<_> = tb
            .cells
            .iter()
            .filter_map(|cell| {
                let span = (cell.col + cell.colspan)
                    .min(ncols)
                    .saturating_sub(cell.col);
                (span > 1).then_some((span, cell))
            })
            .collect();
        // Stable ordering preserves document order among equal spans. Both
        // percentage and content sizing can now visit each spanning cell once,
        // while still considering the preceding span's completed measures.
        spans.sort_by_key(|(span, _)| *span);
        if !tb.fixed_layout {
            span_percentages(self.dom, &spans, &col_max, &mut col_w);
        }
        for group in spans.chunk_by(|a, b| a.0 == b.0) {
            let n = group[0].0;
            let (base_min, base_max) = (col_min.clone(), col_max.clone());
            for &(_, cell) in group {
                let end = (cell.col + cell.colspan).min(ncols);
                let width = declared_track_width(self.dom, cell.b.node);
                let (mn, mx) = self.cell_min_max(cell, width, cap, pct_basis, inl);
                let columns = cell.col..end;
                let contributions = span_contributions(
                    &base_min[columns.clone()],
                    &base_max[columns.clone()],
                    mn,
                    mx,
                    bs * (n - 1) as f32,
                );
                for (c, (min, max)) in columns.zip(contributions) {
                    col_min[c] = col_min[c].max(min);
                    col_max[c] = col_max[c].max(max);
                }
            }
        }
        // A declared px column width is its preference, never below its
        // min-content.
        for c in 0..ncols {
            if let Some(ColSpec::Px(px)) = col_w[c] {
                col_max[c] = col_max[c].max(col_min[c].max(cap.map_or(px, |a| px.min(a))));
            }
        }
        (col_min, col_max, col_w)
    }

    /// The greatest caption min-content contribution (CSS Tables 3 #capmin).
    /// `contribution` applies CSS Sizing 3 #cyclic-percentage-contribution.
    fn table_caption_min_width(&self, tb: &TableBox, table: &BoxNode, inl: &InlineStyle) -> f32 {
        if table.style.vertical.is_some() {
            return 0.0;
        }
        let caption = tb
            .top_captions
            .iter()
            .chain(&tb.bottom_captions)
            .map(|caption| self.contribution(caption, IMode::Min, inl, None))
            .fold(0.0, f32::max);
        // Collapsed captions span the grid's border box (see table_contents).
        if tb.collapsed.is_some() {
            (caption - table.style.border[LEFT] - table.style.border[RIGHT]).max(0.0)
        } else {
            caption
        }
    }

    /// CSS Tables 3 #table-layout-algorithm: intrinsic width is the greater
    /// of the grid's intrinsic width and the captions' minimum contribution.
    pub(super) fn table_intrinsic(
        &self,
        tb: &TableBox,
        table: &BoxNode,
        mode: IMode,
        inl: &InlineStyle,
    ) -> f32 {
        let caption_min = self.table_caption_min_width(tb, table, inl);
        let ncols = tb.ncols;
        if ncols == 0 {
            return caption_min;
        }
        let (bs, _) = self.table_border_spacing(tb.style_source);
        let (col_min, col_max, _) = self.table_col_metrics(tb, bs, None, 0.0, inl);
        let cols = match mode {
            IMode::Min => col_min,
            IMode::Max => col_max,
        };
        (cols.iter().sum::<f32>() + bs * (ncols + 1) as f32).max(caption_min)
    }

    /// A cell's min-content and max-content OUTER (border-box) widths (px):
    /// its content intrinsic widths plus its own border and padding (margins
    /// don't apply to table cells — §17.5.1). CSS Tables 3 #outer-min-content:
    /// a declared width is no minimum (unlike CSS 2's informative §17.5.2.2),
    /// so a table narrower than its cells' declared widths shrinks them to
    /// their content, as Gecko and Blink do; it replaces the max-content
    /// preference, clamped to `cap` when set (the band) so one huge declared
    /// cell can't dominate the layout. `pct_basis` resolves percentage padding.
    fn cell_min_max(
        &self,
        cell: &super::tree::TableCell,
        width: Option<ColSpec>,
        cap: Option<f32>,
        pct_basis: f32,
        inl: &InlineStyle,
    ) -> (f32, f32) {
        let s = &cell.b.style;
        let bp = s.border[LEFT]
            + s.border[RIGHT]
            + self.pad(s, LEFT, pct_basis)
            + self.pad(s, RIGHT, pct_basis);
        let mn = self.intrinsic_w(&cell.b, IMode::Min, inl) + bp;
        let mut mx = self.intrinsic_w(&cell.b, IMode::Max, inl) + bp;
        if let Some(ColSpec::Px(px)) = width {
            // CSS Tables 3 #outer-max-content: the declared width is the
            // cell's box-sizing box; outer widths include padding and border.
            let outer = if s.border_box { px } else { px + bp };
            let outer = cap.map_or(outer, |a| outer.min(a));
            mx = mn.max(outer);
        }
        (mn.max(1.0), mx.max(mn))
    }

    /// The used border-spacing (px) from the cascade: the HTML UA default
    /// is 2px, and `cellspacing` is a presentational hint for it (HTML
    /// Rendering #tables-2). CSS 2.2 §17.6.1: one length sets both axes, two set horizontal and
    /// vertical. Spacing includes the outside edges and does not participate
    /// in the collapsed border model. Read inherited values from the cascade.
    fn table_border_spacing(&self, table: NodeId) -> (f32, f32) {
        if self
            .dom
            .computed_value_resolved(table, "border-collapse")
            .as_deref()
            == Some("collapse")
        {
            return (0.0, 0.0);
        }
        let Some(raw) = self.dom.computed_value_resolved(table, "border-spacing") else {
            return (0.0, 0.0);
        };
        let mut parts = raw.split_whitespace();
        let first = parts.next().unwrap_or("0");
        let second = parts.next().unwrap_or(first);
        let u = Units::of(self.dom, table);
        let length = |value: &str| {
            css_length_px(value, u)
                .or_else(|| value.parse::<f32>().ok())
                .unwrap_or(0.0)
                .max(0.0)
        };
        (length(first), length(second))
    }

    /// A table row's used minimum height from its computed 'height' (px),
    /// percentages against the table's definite height.
    fn row_height(&self, row: NodeId, table_h: Option<f32>) -> Option<f32> {
        let value = self.dom.computed_value_resolved(row, "height")?;
        let length = super::value::Len::parse_or(
            Some(&value),
            Units::of(self.dom, row),
            self.vp,
            super::value::Len::Auto,
        );
        length.resolve(table_h).filter(|height| *height > 0.0)
    }

    /// CSS 2.2 §17.5.3. HTML cells inherit alignment through the row
    /// and its group. CSS anonymous cells, MathML and ordinary CSS cells
    /// have initial baseline alignment.
    fn cell_align(&self, cell: NodeId) -> CellAlign {
        if cell == super::NO_NODE {
            return CellAlign::Baseline;
        }
        if let Some(align) = super::style::block_content_align(self.dom, cell) {
            return CellAlign::Block(align);
        }
        let html =
            self.dom.is_html_element(cell) && matches!(self.dom.tag_name(cell), Some("td" | "th"));
        let mut cur = Some(cell);
        while let Some(n) = cur {
            if let Some(value) = self.dom.computed_style(n, "vertical-align").or_else(|| {
                html.then(|| self.dom.attr(n, "valign").map(str::to_owned))
                    .flatten()
            }) {
                match value.trim().to_ascii_lowercase().as_str() {
                    "top" => return CellAlign::Offset(0.),
                    "middle" => return CellAlign::Offset(0.5),
                    "bottom" => return CellAlign::Offset(1.),
                    "inherit" => {}
                    _ => return CellAlign::Baseline,
                }
            } else if !html {
                break;
            }
            cur = self.dom.parent_composed(n).filter(|&p| {
                matches!(
                    self.dom.tag_name(p),
                    Some("tr" | "tbody" | "thead" | "tfoot")
                )
            });
        }
        if html {
            CellAlign::Offset(0.5)
        } else {
            CellAlign::Baseline
        }
    }

    /// Position an auto-width table narrower than its band (CSS 2.1 §17.4 /
    /// HTML `align`): centered for `margin:0 auto` or a centering context,
    /// right-aligned for `margin-left:auto`/`align=right`, else flush left.
    /// A DEFINITE-width table is already positioned by §10.3.3 auto margins in
    /// `horizontal`, so this only runs for the shrink-to-fit case.
    pub(super) fn table_lead(&self, id: NodeId, table_w: f32, band: f32) -> f32 {
        if id == super::NO_NODE {
            return 0.;
        }
        let slack = (band - table_w).max(0.0);
        if slack <= 0.0 {
            return 0.0;
        }
        let ml_auto = self.dom.computed_style(id, "margin-left").as_deref() == Some("auto");
        let mr_auto = self.dom.computed_style(id, "margin-right").as_deref() == Some("auto");
        match (ml_auto, mr_auto) {
            (true, false) => slack,      // margin-left:auto → right
            (true, true) => slack / 2.0, // margin:0 auto → center
            // HTML Rendering #tables-2 maps a table's own `align=center` to
            // auto inline margins; otherwise only `<center>` and legacy
            // `align` ancestors move it (#align-descendants). `text-align`
            // positions inline content, never this block-level box.
            _ => {
                let own = self.dom.attr(id, "align").map(str::trim);
                let align = if own.is_some_and(|v| v.eq_ignore_ascii_case("center")) {
                    Some(Align2::Center)
                } else {
                    super::style::legacy_descendant_align(self.dom, id)
                };
                match align {
                    Some(Align2::Center) => slack / 2.0,
                    Some(Align2::Right) => slack,
                    _ => 0.0,
                }
            }
        }
    }
}

/// A `<line-style>` as CSS 2.2 §17.6.2.1 border conflict resolution ranks
/// it: at equal width rule 3 prefers double, then solid, dashed, dotted,
/// ridge, outset, groove and lastly inset, and rule 2 gives `none` the lowest
/// priority. `hidden` (rule 1) never ranks: it suppresses its edge outright.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum EdgeStyle {
    None,
    Inset,
    Groove,
    Outset,
    Ridge,
    Dotted,
    Dashed,
    Solid,
    Double,
    Hidden,
}

impl EdgeStyle {
    fn parse(value: Option<&str>) -> EdgeStyle {
        let value = value.map(str::trim).unwrap_or("none");
        [
            ("hidden", EdgeStyle::Hidden),
            ("double", EdgeStyle::Double),
            ("solid", EdgeStyle::Solid),
            ("dashed", EdgeStyle::Dashed),
            ("dotted", EdgeStyle::Dotted),
            ("ridge", EdgeStyle::Ridge),
            ("outset", EdgeStyle::Outset),
            ("groove", EdgeStyle::Groove),
            ("inset", EdgeStyle::Inset),
        ]
        .into_iter()
        .find_map(|(keyword, style)| value.eq_ignore_ascii_case(keyword).then_some(style))
        .unwrap_or(EdgeStyle::None)
    }

    /// The `border-style` keyword the edge paints with.
    pub(crate) fn keyword(self) -> &'static str {
        match self {
            EdgeStyle::None => "none",
            EdgeStyle::Inset => "inset",
            EdgeStyle::Groove => "groove",
            EdgeStyle::Outset => "outset",
            EdgeStyle::Ridge => "ridge",
            EdgeStyle::Dotted => "dotted",
            EdgeStyle::Dashed => "dashed",
            EdgeStyle::Solid => "solid",
            EdgeStyle::Double => "double",
            EdgeStyle::Hidden => "hidden",
        }
    }
}

/// The kind of table box a collapsed border comes from. CSS 2.2 §17.6.2.1
/// rule 4: when borders differ only in color, a cell's wins over a row's,
/// a row group's, a column's, a column group's and lastly the table's.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum EdgeOrigin {
    Table,
    ColumnGroup,
    Column,
    RowGroup,
    Row,
    Cell,
}

/// The border that won one grid edge segment of a table in the collapsing
/// border model.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct CollapsedEdge {
    /// Used width (px), always positive.
    pub width: f32,
    pub style: EdgeStyle,
    pub origin: EdgeOrigin,
    /// The element whose border won, and which of its sides (`TOP`…`LEFT`):
    /// the painter resolves the edge's `border-*-color` from them.
    pub source: NodeId,
    pub side: u8,
}

impl CollapsedEdge {
    /// CSS 2.2 §17.6.2.1 rule 3: wider borders win, then the style order.
    fn outranks(&self, other: &CollapsedEdge) -> bool {
        self.width > other.width || (self.width == other.width && self.style > other.style)
    }

    /// Whether this edge wins a grid-line junction over `other` meeting it
    /// there: rules 3 and 4, with the edge considered first keeping a tie.
    pub(crate) fn beats(&self, other: &CollapsedEdge) -> bool {
        self.outranks(other)
            || (self.width == other.width
                && self.style == other.style
                && self.origin > other.origin)
    }
}

/// A table's resolved collapsed borders (CSS 2.2 §17.6.2): one entry per
/// grid edge segment, `None` where no border shows — inside a spanning
/// cell, where `hidden` suppresses it, or where every box has `none`.
#[derive(Debug)]
pub(crate) struct CollapsedBorders {
    pub table: NodeId,
    pub nrows: usize,
    pub ncols: usize,
    /// Grid line `r` (0..=nrows) above column `c`, at `r * ncols + c`.
    horizontal: Box<[Option<CollapsedEdge>]>,
    /// Grid line `c` (0..=ncols) beside row `r`, at `r * (ncols + 1) + c`.
    vertical: Box<[Option<CollapsedEdge>]>,
}

/// A grid holding more slots than this keeps the separated rendering rather
/// than allocate per-slot edges for a pathological span/column structure.
const MAX_COLLAPSED_SLOTS: usize = 1 << 20;

impl CollapsedBorders {
    /// The horizontal edge on grid line `row` (0..=nrows) above `col`.
    pub(crate) fn horizontal(&self, row: usize, col: usize) -> Option<&CollapsedEdge> {
        self.horizontal.get(row * self.ncols + col)?.as_ref()
    }

    /// The vertical edge on grid line `col` (0..=ncols) beside `row`.
    pub(crate) fn vertical(&self, row: usize, col: usize) -> Option<&CollapsedEdge> {
        self.vertical.get(row * (self.ncols + 1) + col)?.as_ref()
    }

    /// A cell's used border widths: half of the collapsed border on each
    /// side (CSS 2.2 §17.6.2: "borders are centered on the grid lines between
    /// the cells"; CSS Tables 3 #border-conflict-resolution-algorithm:
    /// "Divide the used width of all borders by two"), the widest one where
    /// a spanning side meets several edges.
    pub(super) fn cell_border(&self, cell: &super::tree::TableCell) -> [f32; 4] {
        let rows = cell.row..(cell.row + cell.rowspan).min(self.nrows);
        let cols = cell.col..(cell.col + cell.colspan).min(self.ncols);
        let widest = |edges: &mut dyn Iterator<Item = Option<&CollapsedEdge>>| {
            edges.fold(0.0f32, |widest, edge| {
                widest.max(edge.map_or(0.0, |e| e.width))
            }) / 2.0
        };
        let mut border = [0.0; 4];
        border[TOP] = widest(&mut cols.clone().map(|c| self.horizontal(rows.start, c)));
        border[BOTTOM] = widest(&mut cols.clone().map(|c| self.horizontal(rows.end, c)));
        border[LEFT] = widest(&mut rows.clone().map(|r| self.vertical(r, cols.start)));
        border[RIGHT] = widest(&mut rows.map(|r| self.vertical(r, cols.end)));
        border
    }

    /// The table's used border widths. CSS Tables 3
    /// #conflict-resolution-for-collapsed-borders harmonizes each table-root
    /// border with every cell forming that border of the table and sets the
    /// border width to "half the maximum width found": the widest collapsed
    /// edge down each side and across the first and last rows. This
    /// supersedes CSS 2.2 §17.6.2's first-row rule for the left and right
    /// borders, and matches Chromium and Gecko.
    pub(super) fn table_border(&self) -> [f32; 4] {
        let widest = |edges: &mut dyn Iterator<Item = Option<&CollapsedEdge>>| {
            edges.fold(0.0f32, |widest, edge| {
                widest.max(edge.map_or(0.0, |e| e.width))
            }) / 2.0
        };
        let mut border = [0.0; 4];
        border[TOP] = widest(&mut (0..self.ncols).map(|c| self.horizontal(0, c)));
        border[BOTTOM] = widest(&mut (0..self.ncols).map(|c| self.horizontal(self.nrows, c)));
        border[LEFT] = widest(&mut (0..self.nrows).map(|r| self.vertical(r, 0)));
        border[RIGHT] = widest(&mut (0..self.nrows).map(|r| self.vertical(r, self.ncols)));
        border
    }

    pub(super) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + std::mem::size_of_val(self.horizontal.as_ref())
            + std::mem::size_of_val(self.vertical.as_ref())
    }
}

/// CSS 2.2 §17.6.2.1 border conflict resolution over a table's grid. Each
/// grid edge segment collects the borders of every box meeting there — the
/// cells on either side, the rows, row groups, columns and column groups
/// whose edges coincide with it (§17.5: in this model they lie on the grid
/// lines), and the table at its outer edges — then rule 1 lets `hidden`
/// suppress the segment, and rules 2–4 pick the most eye-catching border.
/// `rows`/`cols` give each grid track's (track, track group) elements.
pub(super) fn resolve_collapsed_borders(
    dom: &crate::dom::Dom,
    table: NodeId,
    cells: &[super::tree::TableCell],
    (nrows, ncols): (usize, usize),
    rows: &[(Option<NodeId>, Option<NodeId>)],
    cols: &[(Option<NodeId>, Option<NodeId>)],
    anonymous: bool,
) -> Option<CollapsedBorders> {
    if nrows == 0 || ncols == 0 || nrows.saturating_mul(ncols) > MAX_COLLAPSED_SLOTS {
        return None;
    }
    // Which cell occupies each slot. Overlapping cells (a table model
    // error) leave the slot with the first.
    let mut owner = vec![u32::MAX; nrows * ncols];
    let mut work = 0usize;
    for (index, cell) in cells.iter().enumerate() {
        for row in cell.row..(cell.row + cell.rowspan).min(nrows) {
            let cols = cell.col.min(ncols)..(cell.col + cell.colspan).min(ncols);
            work += cols.len();
            if work > 4 * MAX_COLLAPSED_SLOTS {
                return None;
            }
            for slot in &mut owner[row * ncols + cols.start..row * ncols + cols.end] {
                if *slot == u32::MAX {
                    *slot = index as u32;
                }
            }
        }
    }
    let at = |row: usize, col: usize| {
        let index = owner[row * ncols + col];
        (index != u32::MAX).then(|| (index as usize, &cells[index as usize]))
    };
    let track = |tracks: &[(Option<NodeId>, Option<NodeId>)], index: usize| {
        tracks.get(index).copied().unwrap_or((None, None))
    };
    let mut sides = rustc_hash::FxHashMap::<(NodeId, usize), (EdgeStyle, f32)>::default();
    let mut candidates: Vec<(NodeId, usize, EdgeOrigin)> = Vec::with_capacity(12);
    // Candidates arrive in rule 4's order — cell, row, row group, column,
    // column group, table — and, within one kind, the box further up or
    // left first, so only a strictly more eye-catching border replaces the
    // current winner.
    let mut resolve = |candidates: &[(NodeId, usize, EdgeOrigin)]| {
        let mut best: Option<CollapsedEdge> = None;
        for &(source, side, origin) in candidates {
            let (style, width) = *sides.entry((source, side)).or_insert_with(|| {
                let (style, width) = super::style::border_edge(dom, source, side);
                (EdgeStyle::parse(style.as_deref()), width)
            });
            // Rule 1: any `hidden` border suppresses all borders here.
            if style == EdgeStyle::Hidden {
                return None;
            }
            let edge = CollapsedEdge {
                width,
                style,
                origin,
                source,
                side: side as u8,
            };
            if best.is_none_or(|best| edge.outranks(&best)) {
                best = Some(edge);
            }
        }
        // Rule 2: only if every box has `none` is the border omitted.
        best.filter(|edge| edge.width > 0.0 && edge.style != EdgeStyle::None)
    };

    let mut horizontal = Vec::with_capacity((nrows + 1) * ncols);
    for row in 0..=nrows {
        let (row_above, group_above) = row.checked_sub(1).map_or((None, None), |r| track(rows, r));
        let (row_below, group_below) = if row < nrows {
            track(rows, row)
        } else {
            (None, None)
        };
        for col in 0..ncols {
            let above = row.checked_sub(1).and_then(|r| at(r, col));
            let below = (row < nrows).then(|| at(row, col)).flatten();
            if above.is_some() && above.map(|a| a.0) == below.map(|b| b.0) {
                // Inside a row-spanning cell: no edge.
                horizontal.push(None);
                continue;
            }
            candidates.clear();
            if let Some((_, cell)) = above
                && cell.row + cell.rowspan == row
                && cell.b.node != super::NO_NODE
            {
                candidates.push((cell.b.node, BOTTOM, EdgeOrigin::Cell));
            }
            if let Some((_, cell)) = below
                && cell.row == row
                && cell.b.node != super::NO_NODE
            {
                candidates.push((cell.b.node, TOP, EdgeOrigin::Cell));
            }
            candidates.extend(row_above.map(|r| (r, BOTTOM, EdgeOrigin::Row)));
            candidates.extend(row_below.map(|r| (r, TOP, EdgeOrigin::Row)));
            if group_above != group_below {
                candidates.extend(group_above.map(|g| (g, BOTTOM, EdgeOrigin::RowGroup)));
                candidates.extend(group_below.map(|g| (g, TOP, EdgeOrigin::RowGroup)));
            }
            if row == 0 || row == nrows {
                let side = if row == 0 { TOP } else { BOTTOM };
                let (column, group) = track(cols, col);
                candidates.extend(column.map(|c| (c, side, EdgeOrigin::Column)));
                candidates.extend(group.map(|g| (g, side, EdgeOrigin::ColumnGroup)));
                if !anonymous {
                    candidates.push((table, side, EdgeOrigin::Table));
                }
            }
            horizontal.push(resolve(&candidates));
        }
    }

    let mut vertical = Vec::with_capacity(nrows * (ncols + 1));
    for row in 0..nrows {
        let (track_row, group) = track(rows, row);
        for col in 0..=ncols {
            let left = col.checked_sub(1).and_then(|c| at(row, c));
            let right = (col < ncols).then(|| at(row, col)).flatten();
            if left.is_some() && left.map(|l| l.0) == right.map(|r| r.0) {
                // Inside a column-spanning cell: no edge.
                vertical.push(None);
                continue;
            }
            candidates.clear();
            if let Some((_, cell)) = left
                && cell.col + cell.colspan == col
                && cell.b.node != super::NO_NODE
            {
                candidates.push((cell.b.node, RIGHT, EdgeOrigin::Cell));
            }
            if let Some((_, cell)) = right
                && cell.col == col
                && cell.b.node != super::NO_NODE
            {
                candidates.push((cell.b.node, LEFT, EdgeOrigin::Cell));
            }
            let outer = (col == 0 || col == ncols).then_some(if col == 0 { LEFT } else { RIGHT });
            if let Some(side) = outer {
                candidates.extend(track_row.map(|r| (r, side, EdgeOrigin::Row)));
                candidates.extend(group.map(|g| (g, side, EdgeOrigin::RowGroup)));
            }
            let (column_left, group_left) =
                col.checked_sub(1).map_or((None, None), |c| track(cols, c));
            let (column_right, group_right) = if col < ncols {
                track(cols, col)
            } else {
                (None, None)
            };
            candidates.extend(column_left.map(|c| (c, RIGHT, EdgeOrigin::Column)));
            candidates.extend(column_right.map(|c| (c, LEFT, EdgeOrigin::Column)));
            if group_left != group_right {
                candidates.extend(group_left.map(|g| (g, RIGHT, EdgeOrigin::ColumnGroup)));
                candidates.extend(group_right.map(|g| (g, LEFT, EdgeOrigin::ColumnGroup)));
            }
            if let Some(side) = outer {
                if !anonymous {
                    candidates.push((table, side, EdgeOrigin::Table));
                }
            }
            vertical.push(resolve(&candidates));
        }
    }
    Some(CollapsedBorders {
        table,
        nrows,
        ncols,
        horizontal: horizontal.into_boxed_slice(),
        vertical: vertical.into_boxed_slice(),
    })
}

/// A table's collapsed borders positioned for painting: its grid lines,
/// relative to the grid origin (CSS 2.2 §17.6.2: "borders are centered on
/// the grid lines between the cells").
#[derive(Debug)]
pub(crate) struct CollapsedPaint {
    pub borders: std::sync::Arc<CollapsedBorders>,
    /// Vertical grid line x offsets, `ncols + 1` of them.
    pub xs: Box<[f32]>,
    /// Horizontal grid line y offsets, `nrows + 1` of them.
    pub ys: Box<[f32]>,
}

/// A fragment's reference to its table's collapsed borders. The zero-size
/// fragment closing a collapsed grid paints them all. A positioned cell
/// paints after them (CSS 2.2 Appendix E), so it repaints them over its own
/// background, within its border box.
#[derive(Debug)]
pub(crate) struct CollapsedRef {
    pub paint: std::sync::Arc<CollapsedPaint>,
    /// The grid origin relative to the fragment.
    pub origin: [f32; 2],
    /// A positioned cell's grid area: its first row and column and the
    /// rows and columns past its last.
    pub cell: Option<[usize; 4]>,
}

impl CollapsedRef {
    /// The border fragment counts the shared grid too, conservatively, as
    /// the layout caches count other shared box-tree data.
    pub(super) fn retained_bytes(&self) -> usize {
        let paint = &self.paint;
        std::mem::size_of::<Self>()
            + if self.cell.is_some() {
                0
            } else {
                std::mem::size_of::<CollapsedPaint>()
                    + std::mem::size_of_val(paint.xs.as_ref())
                    + std::mem::size_of_val(paint.ys.as_ref())
                    + paint.borders.retained_bytes()
            }
    }
}

/// CSS Tables 3 #width-distribution-algorithm: the used column widths for
/// an assignable width `assignable` (the table's content width less border
/// spacing). Four sizing-guesses — min-content, min-content-percentage,
/// min-content-specified and max-content — are nondecreasing per column;
/// the used widths interpolate linearly between the two consecutive guesses
/// whose sums bound the assignable width, or start from the max-content
/// guess and distribute the excess width to columns.
fn distribute_widths(
    min: &[f32],
    max: &[f32],
    specs: &[Option<ColSpec>],
    assignable: f32,
) -> Vec<f32> {
    let ncols = min.len();
    let percent = |c: usize| match specs[c] {
        Some(ColSpec::Pct(p)) if p > 0.0 => Some(p),
        _ => None,
    };
    let constrained = |c: usize| matches!(specs[c], Some(ColSpec::Px(_)));
    let percent_width = |c: usize, p: f32| (p * assignable).max(min[c]);
    let guesses: [Vec<f32>; 4] = [
        min.to_vec(),
        (0..ncols)
            .map(|c| percent(c).map_or(min[c], |p| percent_width(c, p)))
            .collect(),
        (0..ncols)
            .map(|c| match percent(c) {
                Some(p) => percent_width(c, p),
                None if constrained(c) => max[c].max(min[c]),
                None => min[c],
            })
            .collect(),
        (0..ncols)
            .map(|c| percent(c).map_or(max[c].max(min[c]), |p| percent_width(c, p)))
            .collect(),
    ];
    let sums: Vec<f32> = guesses.iter().map(|g| g.iter().sum()).collect();
    if assignable <= sums[0] {
        return guesses[0].iter().map(|w| w.max(1.0)).collect();
    }
    for i in 0..3 {
        if assignable <= sums[i + 1] {
            let span = sums[i + 1] - sums[i];
            let t = if span > 0.0 {
                (assignable - sums[i]) / span
            } else {
                1.0
            };
            return (0..ncols)
                .map(|c| (guesses[i][c] + (guesses[i + 1][c] - guesses[i][c]) * t).max(1.0))
                .collect();
        }
    }
    // #distributing-width-to-columns: the excess over the max-content guess.
    let mut widths = guesses[3].clone();
    let excess = assignable - sums[3];
    let unconstrained: Vec<usize> = (0..ncols)
        .filter(|&c| percent(c).is_none() && !constrained(c))
        .collect();
    let with_content =
        |cols: &[usize]| -> Vec<usize> { cols.iter().copied().filter(|&c| max[c] > 0.0).collect() };
    let constrained_cols: Vec<usize> = (0..ncols)
        .filter(|&c| percent(c).is_none() && constrained(c))
        .collect();
    let percent_cols: Vec<usize> = (0..ncols).filter(|&c| percent(c).is_some()).collect();
    let all: Vec<usize> = (0..ncols).collect();
    let by_max = |cols: &[usize]| cols.iter().map(|&c| max[c]).sum::<f32>();
    if !with_content(&unconstrained).is_empty() {
        let cols = with_content(&unconstrained);
        grow_by_weight(&mut widths, &cols, excess, |c| max[c], by_max(&cols));
    } else if !unconstrained.is_empty() {
        grow_by_weight(
            &mut widths,
            &unconstrained,
            excess,
            |_| 1.0,
            unconstrained.len() as f32,
        );
    } else if !with_content(&constrained_cols).is_empty() {
        let cols = with_content(&constrained_cols);
        grow_by_weight(&mut widths, &cols, excess, |c| max[c], by_max(&cols));
    } else if !percent_cols.is_empty() {
        let total: f32 = percent_cols.iter().filter_map(|&c| percent(c)).sum();
        grow_by_weight(
            &mut widths,
            &percent_cols,
            excess,
            |c| percent(c).unwrap_or(0.0),
            total,
        );
    } else {
        grow_by_weight(&mut widths, &all, excess, |_| 1.0, ncols as f32);
    }
    widths.iter().map(|w| w.max(1.0)).collect()
}

/// The max-content width (less border spacing) an auto-width table asks of
/// its containing block. CSS Tables 3 #computing-column-measures: a column's
/// intrinsic percentage width is "the percentage of the table width the
/// column desires to get, and could end up overriding its max-content
/// width". A column wanting `p` of the table with max-content `m` needs a
/// table of `m / p`, and the columns without a percentage need their
/// max-content sum to be the remaining `1 − Σp` of it; when the percentages
/// leave nothing for columns with content, the table wants all the room it
/// can get. Gecko (`BasicTableLayoutStrategy`'s percentage-expanded
/// preferred width) and Blink widen only the table's own used width this
/// way, never its max-content contribution to its ancestors, which
/// `table_intrinsic` reports. Bootstrap 3's input groups rely on it: their
/// `width: 1%` addon cells stretch the table to the containing block.
fn percent_expanded_max(max: &[f32], specs: &[Option<ColSpec>]) -> f32 {
    let mut percent_total = 0.0f32;
    let mut small_percent = 0.0f32;
    let mut other_max = 0.0f32;
    for (c, &width) in max.iter().enumerate() {
        // #intrinsic-percentage-width-of-a-column: at most 100% less the
        // columns before it.
        let percent = match specs.get(c).copied().flatten() {
            Some(ColSpec::Pct(p)) => p.min(1.0 - percent_total),
            _ => 0.0,
        };
        if percent > 0.0 {
            small_percent = small_percent.max(width / percent);
            percent_total += percent;
        } else {
            other_max += width;
        }
    }
    let mut expanded = max.iter().sum::<f32>().max(small_percent);
    if percent_total >= 1.0 - f32::EPSILON {
        if other_max > 0.0 {
            expanded = f32::INFINITY;
        }
    } else {
        expanded = expanded.max(other_max / (1.0 - percent_total));
    }
    expanded
}

#[derive(Clone, Copy)]
struct FixedWidth {
    length: f32,
    percent: f32,
}

impl FixedWidth {
    fn from_len(width: &Len, fallback: impl FnOnce() -> Option<ColSpec>) -> Option<Self> {
        // CSS Tables 3 treats a sum of a length and a percentage as separate
        // length and percentage tracks for distribution.
        if let Len::Val(Node::Lin { k, b }) = width
            && *k > 0.0
            && *b >= 0.0
        {
            return Some(Self {
                length: b.min(LENGTH_LIMIT),
                percent: k.min(LENGTH_LIMIT),
            });
        }
        if let Some(length) = width.resolve(None) {
            return Some(Self {
                length: length.max(0.0),
                percent: 0.0,
            });
        }
        match fallback()? {
            ColSpec::Px(length) => Some(Self {
                length,
                percent: 0.0,
            }),
            ColSpec::Pct(percent) => Some(Self {
                length: 0.0,
                percent: percent.clamp(0.0, LENGTH_LIMIT),
            }),
        }
    }
}

/// CSS Tables 3 #width-distribution-in-fixed-mode: keep the length widths
/// and proportionally reduce any percentage claims that exceed the space
/// left over. Distribute excess in order to auto, length, then percent tracks.
fn fixed_columns(specs: &[Option<FixedWidth>], content: f32) -> Vec<f32> {
    let autos = specs.iter().filter(|width| width.is_none()).count();
    let lengths: f32 = specs.iter().flatten().map(|width| width.length).sum();
    let percentages: f32 = specs.iter().flatten().map(|width| width.percent).sum();
    let content = content.max(lengths);
    let percent_width = (content * percentages).min(content - lengths);
    let excess = content - lengths - percent_width;
    let (length_width, percent_width, equal) = if autos > 0 {
        (lengths, percent_width, excess / autos as f32)
    } else if lengths > 0.0 {
        (lengths + excess, percent_width, 0.0)
    } else if percentages > 0.0 {
        (0.0, content, 0.0)
    } else {
        return vec![content / specs.len() as f32; specs.len()];
    };
    let length_scale = if lengths > 0.0 {
        length_width / lengths
    } else {
        0.0
    };
    let percent_scale = if percentages > 0.0 {
        percent_width / percentages
    } else {
        0.0
    };
    specs
        .iter()
        .map(|spec| {
            spec.map_or(equal, |w| {
                w.length * length_scale + w.percent * percent_scale
            })
        })
        .collect()
}

/// CSS Tables 3 #computing-column-measures, intrinsic percentage widths:
/// for spans of increasing size, a spanning cell's percentage width less
/// its columns' percentages goes to those of them without one, in
/// proportion to their non-spanning max-content widths (`nonspan_max`),
/// or equally when those are all zero. A column keeps the largest
/// contribution. Every column's percentage is then limited to 100% less
/// the columns before it. Columns with a length width keep it.
fn span_percentages(
    dom: &crate::dom::Dom,
    spans: &[(usize, &super::tree::TableCell)],
    nonspan_max: &[f32],
    col_w: &mut [Option<ColSpec>],
) {
    let ncols = col_w.len();
    let percent = |spec: &Option<ColSpec>| match spec {
        Some(ColSpec::Pct(p)) => *p,
        _ => 0.0,
    };
    for group in spans.chunk_by(|a, b| a.0 == b.0) {
        let mut contributions: Vec<f32> = vec![0.0; ncols];
        for &(_, cell) in group {
            let end = (cell.col + cell.colspan).min(ncols);
            let Some(ColSpec::Pct(cell_pct)) = declared_track_width(dom, cell.b.node) else {
                continue;
            };
            let columns = cell.col..end;
            let rest =
                (cell_pct - columns.clone().map(|c| percent(&col_w[c])).sum::<f32>()).max(0.0);
            let open: Vec<usize> = columns.filter(|&c| col_w[c].is_none()).collect();
            let weight: f32 = open.iter().map(|&c| nonspan_max[c]).sum();
            for &c in &open {
                let share = if weight > 0.0 {
                    nonspan_max[c] / weight
                } else {
                    1.0 / open.len() as f32
                };
                contributions[c] = contributions[c].max(rest * share);
            }
        }
        for (spec, contribution) in col_w.iter_mut().zip(contributions) {
            if spec.is_none() && contribution > 0.0 {
                *spec = Some(ColSpec::Pct(contribution));
            }
        }
    }
    let mut total = 0.0f32;
    for spec in col_w.iter_mut() {
        if let Some(ColSpec::Pct(p)) = spec {
            *p = p.min((1.0 - total).max(0.0));
            total += *p;
        }
    }
}

/// CSS Tables 3 #computing-column-measures: a spanning cell's min- and
/// max-content contributions to each column it spans, given those columns'
/// measures based on cells of smaller span. Min-content beyond the columns'
/// min-content sum first fills each column's gap up to its max-content, in
/// proportion to that gap; anything beyond their max-content sum, and any
/// max-content excess, grows them in proportion to their max-content. With
/// no max-content to weigh by, the columns share it equally.
fn span_contributions(
    min: &[f32],
    max: &[f32],
    cell_min: f32,
    cell_max: f32,
    inner_spacing: f32,
) -> Vec<(f32, f32)> {
    let base_min: f32 = min.iter().sum();
    let base_max: f32 = max.iter().sum();
    let gap = base_max - base_min;
    let fill = (cell_min - base_min - inner_spacing).clamp(0.0, gap.max(0.0));
    let min_excess = (cell_min - base_max - inner_spacing).max(0.0);
    let max_excess = (cell_max - base_max - inner_spacing).max(0.0);
    let share = |c: usize| {
        if base_max > 0.0 {
            max[c] / base_max
        } else {
            1.0 / min.len() as f32
        }
    };
    (0..min.len())
        .map(|c| {
            let slack = if gap > 0.0 {
                (max[c] - min[c]) / gap
            } else {
                0.0
            };
            (
                min[c] + slack * fill + share(c) * min_excess,
                max[c] + share(c) * max_excess,
            )
        })
        .collect()
}

/// Grow the listed `cols` of `target` by `extra` px total, in proportion to
/// each column's `weight` (exact in f32 — no integer remainder to hand out).
fn grow_by_weight(
    target: &mut [f32],
    cols: &[usize],
    extra: f32,
    weight: impl Fn(usize) -> f32,
    total_weight: f32,
) {
    if extra <= 0.0 || cols.is_empty() || total_weight <= 0.0 {
        return;
    }
    for &c in cols {
        target[c] += extra * weight(c) / total_weight;
    }
}
