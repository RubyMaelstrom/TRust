//! CSS Ruby 1 #break-within. Only split a column too large for a
//! *whole* line. Use the chosen breakpoints on its widest level to
//! proportion the other levels, always at their own text boundaries.
//! No glyph or generated separator becomes part of the source DOM.

use super::*;
use crate::layout2::is_collapsible_space;
use crate::layout2::style::{BoxStyle, WordBrk};
use crate::layout2::tree::{BoxNode, Content, Inline};
use std::sync::Arc;
use unicode_segmentation::UnicodeSegmentation;

struct Unit {
    advance: f32,
    normal: bool,
    emergency: bool,
    space: bool,
}

struct Level {
    units: Vec<Unit>,
    // One wrapper path per text run (or nested column), shared by all
    // graphemes in that run. Byte and UTF-16 positions stay distinct.
    runs: Vec<Run>,
}

struct Run {
    first: usize,
    item: Inline,
    path: Vec<(NodeId, Arc<BoxStyle>)>,
    ends: Vec<(usize, u32)>,
}

impl Level {
    fn collect(
        &mut self,
        flow: &Flow<'_>,
        items: &[Inline],
        ctx: &InlineStyle,
        path: &mut Vec<(NodeId, Arc<BoxStyle>)>,
    ) -> Option<()> {
        for item in items {
            let first = self.units.len();
            let mut ends = Vec::new();
            match item {
                Inline::Box { node, style, kids } => {
                    let next = InlineStyle::for_box(flow.dom, *node, style, ctx, flow.base);
                    path.push((*node, style.clone()));
                    self.collect(flow, kids, &next, path)?;
                    path.pop();
                    continue;
                }
                Inline::Text(t, _) => {
                    let text = ctx.text_style();
                    let mut clusters = crate::text::shape(t, &text).clusters.clone();
                    clusters.sort_by_key(|cluster| cluster.text_range.start);
                    let breaks = ctx.text_break_style(false);
                    let mut boundaries =
                        crate::text::line_opportunities(t, breaks.word_break).peekable();
                    let mut cluster = 0;
                    let mut utf16 = 0;
                    ends.push((0, 0));
                    for (at, g) in t.grapheme_indices(true) {
                        let end = at + g.len();
                        utf16 += crate::render::selection::utf16_len(g);
                        ends.push((end, utf16));
                        let mut advance = 0.;
                        while let Some(c) =
                            clusters.get(cluster).filter(|c| c.text_range.start < end)
                        {
                            advance += c.advance;
                            cluster += 1;
                        }
                        while boundaries.peek().is_some_and(|&b| b < end) {
                            boundaries.next();
                        }
                        self.units.push(Unit {
                            advance,
                            normal: breaks.wrap && boundaries.peek() == Some(&end) && end < t.len(),
                            emergency: breaks.wrap
                                && matches!(
                                    ctx.brk,
                                    WordBrk::BreakWord | WordBrk::Anywhere | WordBrk::BreakAll
                                ),
                            space: ctx.ws.collapses_spaces() && g.chars().all(is_collapsible_space),
                        });
                    }
                }
                Inline::AtomBox(b) if matches!(b.content, Content::RubyColumn(_)) => {
                    self.units.push(Unit {
                        advance: flow.contribution(b, IMode::Max, ctx, None),
                        normal: false,
                        emergency: ctx.ws.wraps() && ctx.brk != WordBrk::Normal,
                        space: false,
                    });
                }
                Inline::Opportunity => {
                    if let Some(last) = self.units.last_mut() {
                        last.normal = true;
                    }
                    continue;
                }
                _ => return None,
            }
            if first < self.units.len() {
                self.runs.push(Run {
                    first,
                    item: item.clone(),
                    path: path.clone(),
                    ends,
                });
            }
        }
        Some(())
    }

    fn cuts(&self, available: f32) -> Vec<usize> {
        let mut start = 0;
        let mut cuts = Vec::new();
        while start < self.units.len() {
            let mut width = 0.;
            let mut normal = None;
            let mut fallback = None;
            let mut stop = self.units.len();
            for (j, u) in self.units.iter().enumerate().skip(start) {
                width += u.advance;
                if j > start
                    && !u.space
                    && !crate::layout2::css_px_fits(width, available)
                    && let Some(cut) = normal.or(fallback)
                {
                    stop = cut;
                    break;
                }
                if u.normal {
                    normal = Some(j + 1);
                }
                if u.emergency {
                    fallback = Some(j + 1);
                }
            }
            cuts.push(stop);
            start = stop;
        }
        cuts
    }

    fn proportional(&self, primary: &[usize]) -> Option<Vec<usize>> {
        let len = self.units.len();
        let legal = self
            .units
            .iter()
            .take(len.saturating_sub(1))
            .enumerate()
            .filter_map(|(i, u)| (u.normal || u.emergency).then_some(i + 1))
            .collect::<Vec<_>>();
        if legal.len() + 1 < primary.len() {
            return None;
        }
        let total = *primary.last()?;
        let mut next = 0;
        let mut out = Vec::with_capacity(primary.len());
        for (i, &cut) in primary[..primary.len() - 1].iter().enumerate() {
            let target = ((cut as f64 / total as f64) * len as f64).round() as usize;
            let last = legal.len() - (primary.len() - 1 - i);
            let j = legal.partition_point(|&a| a < target).clamp(next, last);
            let chosen = if j > next && legal[j - 1].abs_diff(target) < legal[j].abs_diff(target) {
                j - 1
            } else {
                j
            };
            out.push(legal[chosen]);
            next = chosen + 1;
        }
        out.push(len);
        Some(out)
    }

    fn fragment(&self, start: usize, end: usize) -> Vec<Inline> {
        let index = self
            .runs
            .partition_point(|run| run.first <= start)
            .saturating_sub(1);
        let mut result = Vec::new();
        for run in self.runs[index..].iter().take_while(|r| r.first < end) {
            let mut piece = if let Inline::Text(t, origin) = &run.item {
                let (a, delta) = run.ends[start.saturating_sub(run.first)];
                let (b, _) = run.ends[(end - run.first).min(run.ends.len() - 1)];
                let mut origin = *origin;
                origin.offset = origin.offset.saturating_add(delta);
                Inline::Text(t[a..b].to_owned(), origin)
            } else {
                run.item.clone()
            };
            for (node, style) in run.path.iter().rev() {
                piece = Inline::Box {
                    node: *node,
                    style: style.clone(),
                    kids: Arc::from([piece]),
                };
            }
            result.push(piece);
        }
        result
    }
}

impl Flow<'_> {
    pub(in crate::layout2) fn split_ruby(
        &self,
        b: &BoxNode,
        width: f32,
        ctx: &InlineStyle,
    ) -> Option<Vec<BoxNode>> {
        let Content::RubyColumn(levels) = &b.content else {
            return None;
        };
        if width <= 0. || !ctx.ws.wraps() {
            return None;
        }
        let mut plans = Vec::new();
        let mut primary = 0;
        for level in levels {
            let Content::Inlines(items) = &level.content else {
                return None;
            };
            let mut plan = Level {
                units: Vec::new(),
                runs: Vec::new(),
            };
            let mut path = Vec::new();
            let next = InlineStyle::for_box(self.dom, level.node, &level.style, ctx, self.base);
            if !next.ws.wraps() {
                return None;
            }
            if level.node != NO_NODE {
                path.push((level.node, Arc::new(level.style.clone())));
            }
            plan.collect(self, items, &next, &mut path)?;
            let cuts = plan.cuts(width);
            if cuts.len() > primary {
                primary = cuts.len();
            }
            plans.push((plan, cuts));
        }
        if primary <= 1 {
            return None;
        }
        let (_, reference) = plans.iter().find(|(_, cuts)| cuts.len() == primary)?;
        let mut groups = vec![Vec::with_capacity(plans.len()); primary];
        for (i, (plan, cuts)) in plans.iter().enumerate() {
            let proportional;
            let cuts = if cuts.len() == primary {
                cuts
            } else {
                proportional = plan.proportional(reference)?;
                &proportional
            };
            let mut start = 0;
            for (group, &end) in groups.iter_mut().zip(cuts) {
                // Split levels must not share the unsplit element's
                // intrinsic/item cache entry. An anonymous level carries
                // the original inline boxes and TextOrigin offsets.
                let mut part = (*levels[i]).clone();
                part.node = NO_NODE;
                part.style = BoxStyle::anonymous();
                part.style.inline_context = (levels[i].node != NO_NODE).then_some(levels[i].node);
                part.content = Content::Inlines(plan.fragment(start, end));
                group.push(Arc::new(part));
                start = end;
            }
        }
        Some(
            groups
                .into_iter()
                .map(|group| {
                    let mut fragment = b.clone();
                    fragment.content = Content::RubyColumn(group);
                    fragment
                })
                .collect(),
        )
    }
}
