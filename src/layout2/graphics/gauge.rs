//! HTML Rendering #the-meter-element-2 and #the-progress-element-2.
//! The indicator is paint only. In particular it has no draggable thumb,
//! extra hit targets or timer for an idle indeterminate progress bar.

use super::*;
use crate::dom::gauge::Indication;
use crate::layout2::inline::ControlTrack;

pub(super) fn paint(
    builder: &mut Builder<'_>,
    node: NodeId,
    content: CssRect,
    track: &ControlTrack,
    indication: Indication,
    clip: Option<CssRect>,
) {
    let dom = builder.dom;
    let scheme = dom.color_scheme(node);
    let active = match indication {
        Indication::Progress | Indication::Indeterminate => dom
            .computed_value_resolved(node, "accent-color")
            .as_deref()
            .and_then(|v| resolve_color_for_style(dom, PaintStyle::Element(node), v))
            .unwrap_or_else(|| scheme_color(scheme, "accentcolor")),
        Indication::Optimum => PaintColor::Rgba(22, 148, 81, 255),
        Indication::Suboptimal => PaintColor::Rgba(210, 133, 0, 255),
        Indication::EvenLessGood => PaintColor::Rgba(204, 54, 40, 255),
    };
    // Preserve the contrast between filled and empty portions even for a
    // light author accent in a light theme (and conversely in dark mode).
    let empty = match contrasting_mark(active) {
        PaintColor::Rgba(0, 0, 0, _) => PaintColor::Rgba(67, 74, 82, 255),
        _ => PaintColor::Rgba(218, 223, 229, 255),
    };
    let em = Units::used(dom, node).used_font_size().max(1.);
    let mut bar = content;
    if track.vertical {
        bar.width = bar.width.min(0.6 * em);
        bar.x += (content.width - bar.width) * 0.5;
    } else {
        bar.height = bar.height.min(0.6 * em);
        bar.y += (content.height - bar.height) * 0.5;
    }
    let radius = bar.width.min(bar.height) * 0.5;
    let outline = rounded_shape(
        bar,
        CornerRadii {
            corners: [(radius, radius); 4],
        },
    );
    let mut push = |op| builder.push_marquee_content(node, op);
    if let Some(rect) = clip {
        push(DisplayCommand::PushClip(PaintShape::Rect(rect)));
    }
    push(DisplayCommand::Fill {
        shape: outline.clone(),
        brush: PaintBrush::Solid(empty),
    });
    if track.fraction > 0. || indication == Indication::Indeterminate {
        push(DisplayCommand::PushClip(outline));
        let mut fill = |start: f32, end: f32| {
            let offset = if track.reversed { 1. - end } else { start };
            let mut rect = bar;
            if track.vertical {
                rect.y += rect.height * offset;
                rect.height *= end - start;
            } else {
                rect.x += rect.width * offset;
                rect.width *= end - start;
            }
            push(DisplayCommand::Fill {
                shape: PaintShape::Rect(rect),
                brush: PaintBrush::Solid(active),
            });
        };
        if indication == Indication::Indeterminate {
            for start in [0.1, 0.4, 0.7] {
                fill(start, start + 0.2);
            }
        } else {
            fill(0., track.fraction);
        }
        push(DisplayCommand::PopClip);
    }
    if clip.is_some() {
        push(DisplayCommand::PopClip);
    }
}
