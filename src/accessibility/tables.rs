//! HTML #table-model and #algorithm-for-assigning-header-cells. Native
//! table coordinates are independent of CSS layout and visual reordering.
//! Sweep occupied intervals, never allocate a matrix of rowspan × colspan.

use super::{Dom, NodeId, Role, SemanticTree, names::Names};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableLocation {
    Table {
        rows: usize,
        columns: usize,
    },
    Row(usize),
    Cell {
        row: usize,
        column: usize,
        row_span: usize,
        column_span: usize,
        headers: Vec<u64>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Data,
    Auto,
    Row,
    Column,
    RowGroup,
    ColumnGroup,
    Neither,
}

#[derive(Clone, Copy)]
struct Cell {
    node: NodeId,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    row_group: Option<NodeId>,
    scope: Scope,
    empty: bool,
    explicit: bool,
}

impl Cell {
    fn interval(self, rows: bool) -> (usize, usize) {
        if rows {
            (self.y, self.y + self.height)
        } else {
            (self.x, self.x + self.width)
        }
    }
}

#[derive(Default)]
pub(super) struct Tables {
    locations: HashMap<NodeId, Box<TableLocation>>,
    headers: HashMap<NodeId, Role>,
}

impl Tables {
    pub(super) fn take(&mut self, id: NodeId) -> Option<Box<TableLocation>> {
        self.locations.remove(&id)
    }

    pub(super) fn role(&self, id: NodeId) -> Role {
        self.headers.get(&id).copied().unwrap_or(Role::Cell)
    }

    pub(super) fn add(&mut self, dom: &Dom, table: NodeId, names: &Names<'_>) {
        let mut grid = Grid::default();
        let mut footers = Vec::new();
        let mut direct = Vec::new();
        for child in dom.child_iter(table).filter(|&c| dom.is_html_element(c)) {
            match dom.tag_name(child) {
                Some("colgroup") => {
                    let columns = dom
                        .child_iter(child)
                        .filter(|&c| dom.is_html_element(c) && dom.tag_name(c) == Some("col"))
                        .map(|c| dom.table_span(c, "span"))
                        .sum::<usize>();
                    let width = if columns == 0 {
                        dom.table_span(child, "span")
                    } else {
                        columns
                    };
                    grid.columns += width;
                    grid.col_groups.push(grid.columns);
                }
                Some("tr") => direct.push(child),
                Some("thead" | "tbody" | "tfoot") => {
                    grid.rows(dom, None, direct.drain(..), self);
                    if dom.tag_name(child) == Some("tfoot") {
                        footers.push(child);
                    } else {
                        grid.group(dom, child, self);
                    }
                }
                _ => {}
            }
        }
        grid.rows(dom, None, direct.into_iter(), self);
        for footer in footers {
            grid.group(dom, footer, self);
        }
        self.locations.insert(
            table,
            Box::new(TableLocation::Table {
                rows: grid.rows,
                columns: grid.columns,
            }),
        );
        grid.finish(dom, names, self);
    }
}

#[derive(Default)]
struct Grid {
    columns: usize,
    rows: usize,
    col_groups: Vec<usize>,
    cells: Vec<Cell>,
}

impl Grid {
    fn group(&mut self, dom: &Dom, id: NodeId, result: &mut Tables) {
        self.rows(
            dom,
            Some(id),
            dom.child_iter(id)
                .filter(|&child| dom.is_html_element(child) && dom.tag_name(child) == Some("tr")),
            result,
        );
    }

    fn rows(
        &mut self,
        dom: &Dom,
        group: Option<NodeId>,
        rows: impl Iterator<Item = NodeId>,
        result: &mut Tables,
    ) {
        let mut spans = BTreeMap::<usize, (usize, usize)>::new();
        let mut growing = Vec::new();
        let mut row = self.rows;
        for node in rows {
            result
                .locations
                .insert(node, Box::new(TableLocation::Row(row)));
            self.rows = self.rows.max(row + 1);
            let mut x = 0;
            for cell in dom.child_iter(node).filter(|&id| {
                dom.is_html_element(id) && matches!(dom.tag_name(id), Some("td" | "th"))
            }) {
                // A previously anchored cell can span any number of these
                // rows. Skip contiguous occupied stretches in one step.
                while let Some(&(end, until)) = spans.get(&x) {
                    if until <= row {
                        spans.remove(&x);
                        break;
                    }
                    x = end;
                }
                let width = dom.table_span(cell, "colspan");
                let height = dom.table_span(cell, "rowspan");
                if height == 0 {
                    growing.push(self.cells.len());
                }
                if height != 1 {
                    spans.insert(
                        x,
                        (
                            x + width,
                            if height == 0 {
                                usize::MAX
                            } else {
                                row + height
                            },
                        ),
                    );
                }
                self.rows = self.rows.max(row + height);
                let scope = if dom.tag_name(cell) != Some("th") {
                    Scope::Data
                } else {
                    match dom
                        .attr(cell, "scope")
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .as_str()
                    {
                        "row" => Scope::Row,
                        "col" => Scope::Column,
                        "rowgroup" => Scope::RowGroup,
                        "colgroup" => Scope::ColumnGroup,
                        _ => Scope::Auto,
                    }
                };
                let empty = dom
                    .child_iter(cell)
                    .all(|child| match &dom.node(child).data {
                        crate::dom::NodeData::Element { .. } => false,
                        crate::dom::NodeData::Text(t) | crate::dom::NodeData::CData(t) => t
                            .bytes()
                            .all(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 12)),
                        _ => true,
                    });
                self.cells.push(Cell {
                    node: cell,
                    x,
                    y: row,
                    width,
                    height,
                    scope,
                    row_group: group,
                    empty,
                    explicit: dom.attr(cell, "headers").is_some(),
                });
                x += width;
            }
            self.columns = self.columns.max(x);
            row += 1;
        }
        for idx in growing {
            self.cells[idx].height = self.rows - self.cells[idx].y;
        }
    }

    fn finish(mut self, dom: &Dom, names: &Names<'_>, result: &mut Tables) {
        let rows = data_ranges(&self.cells, true);
        let cols = data_ranges(&self.cells, false);
        let mut row_groups: HashMap<NodeId, Vec<usize>> = HashMap::new();
        let mut col_groups: HashMap<usize, Vec<usize>> = HashMap::new();
        let col_group = |x: usize| self.col_groups.partition_point(|&end| end <= x);
        for (index, c) in self.cells.iter_mut().enumerate() {
            if c.scope == Scope::Auto {
                c.scope = if !overlaps(&rows, c.interval(true)) {
                    Scope::Column
                } else if !overlaps(&cols, c.interval(false)) {
                    Scope::Row
                } else {
                    Scope::Neither
                };
            }
            match c.scope {
                Scope::RowGroup if c.row_group.is_some() => row_groups
                    .entry(c.row_group.unwrap())
                    .or_default()
                    .push(index),
                Scope::ColumnGroup if col_group(c.x) < self.col_groups.len() => {
                    col_groups.entry(col_group(c.x)).or_default().push(index)
                }
                _ => {}
            }
            match c.scope {
                Scope::Column | Scope::ColumnGroup => {
                    result.headers.insert(c.node, Role::ColumnHeader);
                }
                Scope::Row | Scope::RowGroup => {
                    result.headers.insert(c.node, Role::RowHeader);
                }
                _ => {}
            }
        }
        let mut assigned = vec![Vec::new(); self.cells.len()];
        if self.cells.iter().any(|c| c.scope != Scope::Data) {
            scan(&self.cells, true, &mut assigned);
            scan(&self.cells, false, &mut assigned);
        }
        let by_node: HashMap<_, _> = if self.cells.iter().any(|c| c.explicit) {
            self.cells
                .iter()
                .enumerate()
                .map(|(i, c)| (c.node, i))
                .collect()
        } else {
            HashMap::new()
        };
        for (c, mut indices) in self.cells.iter().zip(assigned) {
            if let Some(headers) = dom.attr(c.node, "headers") {
                indices.extend(
                    headers
                        .split_ascii_whitespace()
                        .filter_map(|id| names.reference(c.node, id))
                        .filter_map(|id| by_node.get(&id).copied()),
                );
            } else {
                let row = c.row_group.and_then(|g| row_groups.get(&g));
                let col = col_groups.get(&col_group(c.x));
                for &idx in row.into_iter().chain(col).flatten() {
                    let h = self.cells[idx];
                    if h.x < c.x + c.width && h.y < c.y + c.height {
                        indices.push(idx);
                    }
                }
            }
            let mut seen = HashSet::new();
            let headers = indices
                .into_iter()
                .filter_map(|idx| {
                    let h = self.cells[idx];
                    (!h.empty && c.node != h.node && seen.insert(h.node))
                        .then(|| SemanticTree::id(h.node))
                })
                .collect();
            result.locations.insert(
                c.node,
                Box::new(TableLocation::Cell {
                    row: c.y,
                    column: c.x,
                    row_span: c.height,
                    column_span: c.width,
                    headers,
                }),
            );
        }
    }
}

fn data_ranges(cells: &[Cell], rows: bool) -> Vec<(usize, usize)> {
    let mut ranges = cells
        .iter()
        .filter(|c| c.scope == Scope::Data)
        .map(|c| c.interval(rows))
        .collect::<Vec<_>>();
    ranges.sort_unstable();
    let mut end = 0;
    for range in &mut ranges {
        end = end.max(range.1);
        range.1 = end;
    }
    ranges
}

fn overlaps(ranges: &[(usize, usize)], (start, end): (usize, usize)) -> bool {
    let count = ranges.partition_point(|&(a, _)| a < end);
    count != 0 && ranges[count - 1].1 > start
}

/// Scan left and up in compressed runs. A run of adjacent header cells
/// only obscures headers with an equal origin and extent in earlier blocks.
/// The active set has one entry per cell, irrespective of the span sizes.
fn scan(cells: &[Cell], rows: bool, assigned: &mut [Vec<usize>]) {
    let wanted = if rows { Scope::Row } else { Scope::Column };
    if !cells.iter().any(|c| c.scope == wanted) {
        return;
    }
    let mut changes = BTreeMap::<usize, Vec<(bool, usize)>>::new();
    for (i, c) in cells.iter().enumerate() {
        let (start, end) = c.interval(rows);
        changes.entry(start).or_default().push((true, i));
        changes.entry(end).or_default().push((false, i));
    }
    let mut line = BTreeSet::new();
    for batch in changes.into_values() {
        for (add, index) in batch {
            let key = (cells[index].interval(!rows).0, index);
            if add {
                line.insert(key);
            } else {
                line.remove(&key);
            }
        }
        let mut candidates = BTreeSet::new();
        let mut blocks: HashMap<(usize, usize), (usize, Vec<(usize, usize)>)> = HashMap::new();
        let mut generation = 0;
        let mut in_header = false;
        for &(offset, index) in &line {
            let cell = cells[index];
            let header = cell.scope != Scope::Data;
            if header {
                if !in_header {
                    generation += 1;
                }
                let (last, items) = blocks.entry(cell.interval(rows)).or_default();
                if *last != generation {
                    for old in items.drain(..) {
                        candidates.remove(&old);
                    }
                    *last = generation;
                }
                if cell.scope == wanted {
                    items.push((offset, index));
                }
            }
            if !cell.explicit {
                assigned[index].extend(candidates.iter().rev().map(|&(_, id)| id));
            }
            if cell.scope == wanted {
                candidates.insert((offset, index));
            }
            in_header = header;
        }
    }
}
