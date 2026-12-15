//! MathML Core #fractions-mfrac. The no-bar case is a stack, with a
//! separately computed minimum gap shared by its two baseline shifts.
use super::*;

pub(super) fn fraction(
    flow: &Flow<'_>,
    node: NodeId,
    ctx: &InlineStyle,
    n: &mut Item,
    d: &mut Item,
) -> (Size, Option<Bar>) {
    let compact = flow
        .dom
        .computed_value_resolved(node, "math-style")
        .as_deref()
        == Some("compact");
    let width = n.width.max(d.width);
    n.start = (width - n.width) * 0.5;
    d.start = (width - d.width) * 0.5;
    metrics::with_font(ctx, |font| {
        let default = font.get(|c| c.fraction_rule_thickness().value, font.rule);
        let t = operator::length(flow.dom, node, "linethickness", flow.vp, Some(default))
            .unwrap_or(default)
            .max(0.);
        let mut bar = None;
        let (up, down) = if let Some(cell) = crate::text::cell_metrics() {
            let gap = if t > 0. { cell.height } else { 0. };
            if gap > 0. {
                bar = Some((n.ascent + n.descent, gap));
            }
            (n.descent + gap, d.ascent)
        } else if t == 0. {
            let up = font.get(
                |c| {
                    if compact {
                        c.stack_top_shift_up().value
                    } else {
                        c.stack_top_display_style_shift_up().value
                    }
                },
                0.,
            );
            let down = font.get(
                |c| {
                    if compact {
                        c.stack_bottom_shift_down().value
                    } else {
                        c.stack_bottom_display_style_shift_down().value
                    }
                },
                0.,
            );
            let gap = font.get(
                |c| {
                    if compact {
                        c.stack_gap_min().value
                    } else {
                        c.stack_display_style_gap_min().value
                    }
                },
                font.rule * if compact { 3. } else { 7. },
            );
            let extra = (gap - (up - n.descent + down - d.ascent)).max(0.) * 0.5;
            (up + extra, down + extra)
        } else {
            let default_gap = font.rule * if compact { 1. } else { 3. };
            let ng = font.get(
                |c| {
                    if compact {
                        c.fraction_numerator_gap_min().value
                    } else {
                        c.fraction_num_display_style_gap_min().value
                    }
                },
                default_gap,
            );
            let dg = font.get(
                |c| {
                    if compact {
                        c.fraction_denominator_gap_min().value
                    } else {
                        c.fraction_denom_display_style_gap_min().value
                    }
                },
                default_gap,
            );
            let up = font.get(
                |c| {
                    if compact {
                        c.fraction_numerator_shift_up().value
                    } else {
                        c.fraction_numerator_display_style_shift_up().value
                    }
                },
                0.,
            );
            let down = font.get(
                |c| {
                    if compact {
                        c.fraction_denominator_shift_down().value
                    } else {
                        c.fraction_denominator_display_style_shift_down().value
                    }
                },
                0.,
            );
            (
                up.max(font.axis + t * 0.5 + ng + n.descent),
                down.max(t * 0.5 + dg + d.ascent - font.axis),
            )
        };
        n.shift = -up;
        d.shift = down;
        let mut size = Size {
            width,
            ascent: (up + n.ascent).max(d.ascent - down),
            descent: (down + d.descent).max(n.descent - up).max(0.),
        };
        if t > 0. && crate::text::cell_metrics().is_none() {
            size.ascent = size.ascent.max(font.axis + t * 0.5);
            size.descent = size.descent.max(-font.axis + t * 0.5);
            bar = Some((size.ascent - font.axis - t * 0.5, t));
        }
        (
            size,
            bar.map(|(top, thickness)| Bar {
                start: 0.,
                top,
                width,
                thickness,
            }),
        )
    })
}
