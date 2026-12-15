//! MathML Core #script-and-limit-schemata. The same pairing and shifts
//! handle a single index, dual scripts and paired pre/post tensor indices.
use super::*;
use metrics::Metrics;

#[derive(Clone, Copy)]
pub(super) enum Scripts {
    Side(Option<usize>, Option<usize>),
    Limits(Option<usize>, Option<usize>),
    Tensor(usize),
}

pub(super) fn resolve(
    dom: &Dom,
    b: &BoxNode,
    m: &MathBox,
    name: &str,
    ops: &[Operator],
) -> Option<Scripts> {
    let n = m.children.len();
    let pair = match (name, n) {
        ("msub" | "munder", 2) => (Some(1), None),
        ("msup" | "mover", 2) => (None, Some(1)),
        ("msubsup" | "munderover", 3) => (Some(1), Some(2)),
        ("mmultiscripts", 1..) => {
            let mut boundary = None;
            for (i, item) in m.children.iter().enumerate() {
                if dom.tag_name(item.node) == Some("mprescripts") {
                    if boundary.is_some() || i % 2 == 0 {
                        return None;
                    }
                    boundary = Some(i);
                }
            }
            if boundary.map_or(n.is_multiple_of(2), |i| !(n - 1 - i).is_multiple_of(2)) {
                return None;
            }
            return Some(Scripts::Tensor(boundary.unwrap_or(n)));
        }
        _ => return None,
    };
    let stacked = matches!(name, "mover" | "munder" | "munderover")
        && !(ops[0].movable
            && dom.computed_value_resolved(b.node, "math-style").as_deref() == Some("compact"));
    Some(if stacked {
        Scripts::Limits(pair.0, pair.1)
    } else {
        Scripts::Side(pair.0, pair.1)
    })
}

fn space(m: &Metrics<'_>) -> f32 {
    if crate::text::cell_metrics().is_some() {
        0.
    } else {
        m.get(|c| c.space_after_script().value, m.em / 24.)
    }
}

impl Scripts {
    pub(super) fn width(self, widths: &[f32], font: &Metrics<'_>) -> f32 {
        let gap = space(font);
        match self {
            Self::Limits(..) => widths.iter().copied().fold(0., f32::max),
            Self::Side(..) => widths[0] + widths[1..].iter().copied().fold(0., f32::max) + gap,
            Self::Tensor(split) => {
                widths[0]
                    + widths[1..split]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .chain(
                            widths
                                .get(split + 1..)
                                .unwrap_or_default()
                                .as_chunks::<2>()
                                .0
                                .iter(),
                        )
                        .map(|pair| pair[0].max(pair[1]) + gap)
                        .sum::<f32>()
            }
        }
    }
    pub(super) fn layout(
        self,
        dom: &Dom,
        id: NodeId,
        items: &mut [Item],
        font: &Metrics<'_>,
    ) -> Size {
        if let Self::Limits(sub, sup) = self {
            return limits(dom, id, items, font, sub, sup);
        }
        let shifts = Shifts::new(dom, id, font, &items[0]);
        let mut below = 0_f32;
        let mut above = 0_f32;
        let mut find = |low: Option<usize>, high: Option<usize>| {
            let (down, up) = shifts.pair(low.map(|i| &items[i]), high.map(|i| &items[i]));
            below = below.max(down);
            above = above.max(up);
        };
        let gap = space(font);
        let correction = items[0].italic;
        let (sub_offset, sup_offset) = if items[0].op.large {
            (-correction, 0.)
        } else {
            (0., correction)
        };
        let width = match self {
            Self::Side(low, high) => {
                find(low, high);
                let base = items[0].width;
                let mut extent = 0_f32;
                if let Some(i) = low {
                    items[i].start = base + sub_offset;
                    items[i].shift = below;
                    extent = items[i].width + sub_offset;
                }
                if let Some(i) = high {
                    items[i].start = base + sup_offset;
                    items[i].shift = -above;
                    extent = extent.max(items[i].width + sup_offset);
                }
                base + extent + gap
            }
            Self::Tensor(split) => {
                let n = items.len();
                let pres = (split + 1..n).step_by(2);
                let posts = (1..split).step_by(2);
                for i in pres.clone().chain(posts.clone()) {
                    find(Some(i), Some(i + 1));
                }
                let mut pen = 0.;
                for i in pres {
                    let span = items[i].width.max(items[i + 1].width);
                    pen += gap + span;
                    items[i].start = pen - items[i].width;
                    items[i + 1].start = pen - items[i + 1].width;
                    items[i].shift = below;
                    items[i + 1].shift = -above;
                }
                items[0].start = pen;
                if split < n {
                    items[split].start = pen;
                }
                pen += items[0].width;
                for i in posts {
                    items[i].start = pen + sub_offset;
                    items[i + 1].start = pen + sup_offset;
                    items[i].shift = below;
                    items[i + 1].shift = -above;
                    pen += items[i].width.max(items[i + 1].width) + gap;
                }
                pen
            }
            Self::Limits(..) => unreachable!(),
        };
        let mut size = Size {
            width,
            ..Size::default()
        };
        for item in items {
            size.ascent = size.ascent.max(item.ascent - item.shift);
            size.descent = size.descent.max(item.descent + item.shift);
        }
        size
    }
}

struct Shifts {
    down: f32,
    top_max: f32,
    up: f32,
    bottom_min: f32,
    gap_min: f32,
    bottom_max: f32,
}

impl Shifts {
    fn new(dom: &Dom, id: NodeId, m: &Metrics<'_>, base: &Item) -> Self {
        if let Some(cell) = crate::text::cell_metrics() {
            return Self {
                down: cell.height,
                up: cell.height,
                top_max: cell.height,
                bottom_min: 0.,
                gap_min: 0.,
                bottom_max: 0.,
            };
        }
        let cramped = dom.computed_value_resolved(id, "math-shift").as_deref() == Some("compact");
        let sub = m
            .face
            .as_ref()
            .and_then(ttf_parser::Face::subscript_metrics)
            .map_or(0., |s| f32::from(s.y_offset) * m.scale);
        let sup = m
            .face
            .as_ref()
            .and_then(ttf_parser::Face::superscript_metrics)
            .map_or(0., |s| f32::from(s.y_offset) * m.scale);
        let rise = if cramped {
            m.get(|c| c.superscript_shift_up_cramped().value, 0.)
        } else {
            m.get(|c| c.superscript_shift_up().value, sup)
        };
        Self {
            down: m
                .get(|c| c.subscript_shift_down().value, sub)
                .max(base.descent + m.get(|c| c.subscript_baseline_drop_min().value, 0.)),
            top_max: m.get(|c| c.subscript_top_max().value, 0.8 * m.x_height),
            up: rise.max(base.ascent - m.get(|c| c.superscript_baseline_drop_max().value, 0.)),
            bottom_min: m.get(|c| c.superscript_bottom_min().value, 0.25 * m.x_height),
            gap_min: m.get(|c| c.sub_superscript_gap_min().value, 4. * m.rule),
            bottom_max: m.get(
                |c| c.superscript_bottom_max_with_subscript().value,
                0.8 * m.x_height,
            ),
        }
    }
    fn pair(&self, sub: Option<&Item>, sup: Option<&Item>) -> (f32, f32) {
        let mut down = sub.map_or(0., |item| self.down.max(item.ascent - self.top_max));
        let mut up = sup.map_or(0., |item| self.up.max(item.descent + self.bottom_min));
        if let (Some(a), Some(b)) = (sub, sup) {
            let missing = (self.gap_min - (down - a.ascent + up - b.descent)).max(0.);
            let rise = missing.min((self.bottom_max - (up - b.descent)).max(0.));
            up += rise;
            down += missing - rise;
        }
        (down, up)
    }
}

fn limits(
    dom: &Dom,
    id: NodeId,
    items: &mut [Item],
    m: &Metrics<'_>,
    sub: Option<usize>,
    sup: Option<usize>,
) -> Size {
    let attr = |key| {
        dom.get_attribute_ns(id, None, key)
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    };
    let large = items[0].op.large;
    let stretched = items[0].op.stretchy && items[0].op.inline;
    let correction = if large { items[0].italic * 0.5 } else { 0. };
    let base_ascent = items[0].ascent;
    let base_descent = items[0].descent;
    let mut size = Size {
        ascent: base_ascent,
        descent: base_descent,
        ..Default::default()
    };
    let mut left = 0_f32;
    let mut right = 0_f32;
    for (i, item) in items.iter_mut().enumerate() {
        let center = if Some(i) == sub {
            -correction
        } else if Some(i) == sup {
            correction
        } else {
            0.
        };
        item.start = center - item.width * 0.5;
        left = left.min(item.start);
        right = right.max(center + item.width * 0.5);
        if i == 0 {
            continue;
        }
        let (shift, extra) = if Some(i) == sub {
            if crate::text::cell_metrics().is_some() {
                (base_descent + item.ascent, 0.)
            } else if large {
                (
                    base_descent
                        + m.get(|c| c.lower_limit_baseline_drop_min().value, 0.)
                            .max(m.get(|c| c.lower_limit_gap_min().value, 0.) + item.ascent),
                    0.,
                )
            } else if stretched {
                (
                    base_descent
                        + m.get(|c| c.stretch_stack_bottom_shift_down().value, 0.)
                            .max(
                                m.get(|c| c.stretch_stack_gap_above_min().value, 0.) + item.ascent,
                            ),
                    0.,
                )
            } else {
                let gap = if attr("accentunder") {
                    0.
                } else {
                    m.get(|c| c.underbar_vertical_gap().value, 3. * m.rule)
                };
                (
                    base_descent + item.ascent + gap,
                    m.get(|c| c.underbar_extra_descender().value, m.rule),
                )
            }
        } else if crate::text::cell_metrics().is_some() {
            (-base_ascent - item.descent, 0.)
        } else if large {
            (
                -base_ascent
                    - m.get(|c| c.upper_limit_baseline_rise_min().value, 0.)
                        .max(m.get(|c| c.upper_limit_gap_min().value, 0.) + item.descent),
                0.,
            )
        } else if stretched {
            (
                -base_ascent
                    - m.get(|c| c.stretch_stack_top_shift_up().value, 0.)
                        .max(m.get(|c| c.stretch_stack_gap_below_min().value, 0.) + item.descent),
                0.,
            )
        } else {
            let gap = if attr("accent") {
                (m.get(|c| c.accent_base_height().value, m.x_height) - base_ascent).max(0.)
            } else {
                m.get(|c| c.overbar_vertical_gap().value, 3. * m.rule)
            };
            (
                -base_ascent - item.descent - gap,
                m.get(|c| c.overbar_extra_ascender().value, m.rule),
            )
        };
        item.shift = shift;
        size.ascent = size
            .ascent
            .max(item.ascent - shift + if Some(i) == sup { extra } else { 0. });
        size.descent = size
            .descent
            .max(item.descent + shift + if Some(i) == sub { extra } else { 0. });
    }
    for item in items {
        item.start -= left;
    }
    size.width = right - left;
    size
}
