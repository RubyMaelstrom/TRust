//! HTML Rendering #the-input-element-as-a-range-control and CSS Forms 1
//! #slider-pseudos. Keep the two part boxes and the pointer travel in the
//! same paint scope as the replaced control and its ancestor transforms.

use super::*;
use crate::layout2::inline::ControlTrack;
use crate::layout2::style::{BOTTOM, BoxStyle, LEFT, RIGHT, TOP};

pub(super) fn paint(
    builder: &mut Builder<'_>,
    node: NodeId,
    content: CssRect,
    range: &ControlTrack,
    link: &Option<crate::doc::Link>,
    clip: Option<CssRect>,
) {
    let dom = builder.dom;
    let vp = builder.viewport();
    let em = Units::used(dom, node).used_font_size().max(1.0);
    let track_default = if range.vertical {
        [content.width.min(em * 0.25), content.height]
    } else {
        [content.width, content.height.min(em * 0.25)]
    };
    let track_style = BoxStyle::of_pseudo(dom, node, PseudoEl::SliderTrack, vp);
    let track = part(&track_style, content, track_default);
    let track_bounds = box_rect(&track);
    let thumb_style = BoxStyle::of_pseudo(dom, node, PseudoEl::SliderThumb, vp);
    let margin: [f32; 4] = std::array::from_fn(|side| {
        thumb_style.margin[side]
            .resolve(Some(track_bounds.width))
            .unwrap_or(0.0)
    });
    let mut thumb = part(&thumb_style, track_bounds, [em; 2]);
    let endpoints = |start: f32, length: f32, thumb: f32, before: f32, after: f32| {
        if length < thumb + before + after {
            let middle = start + length / 2.0;
            [middle, middle]
        } else {
            [
                start + before + thumb / 2.0,
                start + length - after - thumb / 2.0,
            ]
        }
    };
    let [mut minimum, mut maximum] = if range.vertical {
        let cross = track_bounds.x + (track_bounds.width + margin[LEFT] - margin[RIGHT]) / 2.0;
        endpoints(
            track_bounds.y,
            track_bounds.height,
            thumb.h,
            margin[TOP],
            margin[BOTTOM],
        )
        .map(|y| CssPoint::new(cross, y))
    } else {
        let cross = track_bounds.y + (track_bounds.height + margin[TOP] - margin[BOTTOM]) / 2.0;
        endpoints(
            track_bounds.x,
            track_bounds.width,
            thumb.w,
            margin[LEFT],
            margin[RIGHT],
        )
        .map(|x| CssPoint::new(x, cross))
    };
    if range.reversed {
        std::mem::swap(&mut minimum, &mut maximum);
    }
    thumb.x = minimum.x + (maximum.x - minimum.x) * range.fraction - thumb.w / 2.0;
    thumb.y = minimum.y + (maximum.y - minimum.y) * range.fraction - thumb.h / 2.0;

    // CSS UI 4 #appearance-switching keeps the range operable when its
    // native look is suppressed. Authors may paint the host as the track
    // and the compatibility pseudo-element as the thumb.
    let native = !dom
        .computed_value_resolved(node, "appearance")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("none"));
    let scheme = dom.color_scheme(node);
    let accent = dom
        .computed_value_resolved(node, "accent-color")
        .as_deref()
        .and_then(|value| resolve_color_for_style(dom, PaintStyle::Element(node), value))
        .unwrap_or_else(|| scheme_color(scheme, "accentcolor"));
    let disabled = dom.actually_disabled(node, "input");
    let muted = |color| match color {
        PaintColor::Rgba(r, g, b, a) if disabled => PaintColor::Rgba(r, g, b, a / 2),
        _ => color,
    };
    let track_color = native.then(|| muted(scheme_color(scheme, "buttonborder")));
    let active_color = native.then(|| muted(accent));
    // CSS Forms 1 #slider-pseudos places the progressed portion inside the
    // track. Its logical start is the end that represents the minimum.
    let fill = (range.fraction > 0.0).then(|| {
        let area = track.content_box();
        let natural = if range.vertical {
            [area.width, area.height * range.fraction]
        } else {
            [area.width * range.fraction, area.height]
        };
        let style = BoxStyle::of_pseudo(dom, node, PseudoEl::SliderFill, vp);
        let mut fill = part(&style, area, natural);
        if range.vertical {
            fill.y = area.y
                + if range.reversed {
                    area.height - fill.h
                } else {
                    0.0
                };
        } else {
            fill.x = area.x
                + if range.reversed {
                    area.width - fill.w
                } else {
                    0.0
                };
        }
        fill
    });
    let pushed = clip.is_some_and(|clip| builder.push_hard_clip(clip));
    if dom.point_hit_testable(node) {
        builder.commands.push(DisplayCommand::HitRegion(HitRegion {
            geometry: None,
            rect: content,
            node,
            scroll_target: builder.hit_scroll_target(node),
            actor: interaction_actor(dom, node),
            link: link.clone(),
            cursor: cursor_value(dom, node),
        }));
    }
    let (track, fill) = paint_part(
        builder,
        node,
        &track,
        track_color,
        link,
        fill.as_ref().map(|fill| (fill, active_color)),
    );
    // HTML #range-state-(type=range). The ticks use the same logical
    // endpoints as the thumb, including vertical and reversed tracks.
    // Coalesce positions that round to the same device pixel.
    if native && !range.ticks.is_empty() {
        let scale = dom.device_pixel_ratio().max(f32::EPSILON);
        let color = muted(scheme_color(scheme, "canvastext"));
        let mut previous = None;
        for &n in &range.ticks {
            let x = minimum.x + (maximum.x - minimum.x) * n;
            let y = minimum.y + (maximum.y - minimum.y) * n;
            let point = ((x * scale).round(), (y * scale).round());
            if previous == Some(point) {
                continue;
            }
            previous = Some(point);
            let rect = if range.vertical {
                let len = (content.width / 4.).min(4.);
                CssRect::new(content.x + content.width - len, y - 0.5, len, 1.)
            } else {
                let len = (content.height / 4.).min(4.);
                CssRect::new(x - 0.5, content.y + content.height - len, 1., len)
            };
            builder
                .commands
                .push(DisplayCommand::FillRect { rect, color });
        }
    }
    let (thumb, _) = paint_part(builder, node, &thumb, active_color, link, None);
    builder.commands.push(DisplayCommand::RangeControl {
        node,
        minimum,
        maximum,
        vertical: range.vertical,
        reversed: range.reversed,
        track,
        fill,
        thumb,
    });
    if pushed {
        builder.pop_hard_clip();
    }
}

fn box_rect(fragment: &Frag) -> CssRect {
    CssRect::new(fragment.x, fragment.y, fragment.w, fragment.h)
}

fn part(style: &BoxStyle, parent: CssRect, natural: [f32; 2]) -> Frag {
    let [top, right, bottom, left] = std::array::from_fn(|side| {
        let padding = style.padding[side]
            .resolve(Some(parent.width))
            .unwrap_or(0.0)
            .max(0.0);
        style.border[side] + padding
    });
    let used = |preferred: &Len, min: &Len, max: &Len, basis, natural, edges| {
        let border_box = |size| if style.border_box { size } else { size + edges };
        let mut size = preferred.resolve(Some(basis)).map_or(natural, border_box);
        if let Some(maximum) = max.resolve(Some(basis)) {
            size = f32::min(size, border_box(maximum));
        }
        if let Some(minimum) = min.resolve(Some(basis)) {
            size = f32::max(size, border_box(minimum));
        }
        size.max(edges)
    };
    let w = used(
        &style.width,
        &style.min_width,
        &style.max_width,
        parent.width,
        natural[0],
        left + right,
    );
    let h = used(
        &style.height,
        &style.min_height,
        &style.max_height,
        parent.height,
        natural[1],
        top + bottom,
    );
    Frag {
        flow: Default::default(),
        node: NO_NODE,
        x: parent.x + (parent.width - w) / 2.0,
        y: parent.y + (parent.height - h) / 2.0,
        w,
        h,
        border: style.border,
        css_size: None,
        content_size: Some([w - left - right, h - top - bottom]),
        content_offset: [left, top],
        paint: super::super::flow::paint_flags(style, false),
        clip: None,
        kind: FragKind::Block,
        children: Vec::new(),
    }
}

type PartHit = (CssRect, Affine2d);

fn paint_part(
    builder: &mut Builder<'_>,
    node: NodeId,
    part: &Frag,
    fallback: Option<PaintColor>,
    link: &Option<crate::doc::Link>,
    child: Option<(&Frag, Option<PaintColor>)>,
) -> (Option<PartHit>, Option<PartHit>) {
    let dom = builder.dom;
    let Some((_, pseudo)) = part.paint.pseudo else {
        return (None, None);
    };
    let style = PaintStyle::Pseudo(node, pseudo);
    if part.w <= 0.0
        || part.h <= 0.0
        || style.value(dom, "display").as_deref() == Some("none")
        || matches!(
            style.value(dom, "visibility").as_deref(),
            Some("hidden" | "collapse")
        )
    {
        return (None, None);
    }
    let rect = box_rect(part);
    let declared = |property| {
        dom.pseudo_style(node, pseudo, property).is_some()
            || dom.baked_pseudo_value(node, pseudo, property).is_some()
    };
    let fallback = fallback.filter(|_| {
        !declared("background-color")
            && !declared("background-image")
            && !style
                .value(dom, "appearance")
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("none"))
    });
    let mut radii = border_radii(dom, style, rect);
    if fallback.is_some()
        && radii.corners.iter().all(|&(x, y)| x == 0.0 && y == 0.0)
        && ![
            "border-top-left-radius",
            "border-top-right-radius",
            "border-bottom-right-radius",
            "border-bottom-left-radius",
        ]
        .into_iter()
        .any(declared)
    {
        let radius = rect.width.min(rect.height) / 2.0;
        radii.corners = [(radius, radius); 4];
    }
    let shape = rounded_shape(rect, radii);
    let transform = super::super::transform::matrix(part);
    let transformed = !transform.is_identity();
    if transformed {
        builder
            .commands
            .push(DisplayCommand::PushTransform(transform));
    }
    let opacity = part.paint.opacity;
    let layered = opacity < 1.0 || !part.paint.filters.is_empty();
    if layered {
        builder
            .commands
            .push(DisplayCommand::PushLayer(CompositingLayer::new(
                opacity,
                BlendMode::Normal,
                part.paint.filters.clone(),
            )));
    }
    paint_box_shadows(builder, style, rect, radii, part.border, false);
    paint_background_color(builder, part, style, &shape, fallback);
    paint_background_images(part, shape, builder, None);
    paint_box_shadows(builder, style, rect, radii, part.border, true);
    paint_borders(part, radii, builder);
    let hit = dom.point_hit_testable(node)
        && style.value(dom, "pointer-events").as_deref() != Some("none");
    if hit {
        builder.commands.push(DisplayCommand::HitRegion(HitRegion {
            geometry: None,
            rect,
            node,
            scroll_target: builder.hit_scroll_target(node),
            actor: interaction_actor(dom, node),
            link: link.clone(),
            cursor: style.value(dom, "cursor"),
        }));
    }
    let child_hit = child.and_then(|(child, fallback)| {
        let (hit, _) = paint_part(builder, node, child, fallback, link, None);
        hit.map(|(rect, child_transform)| (rect, transform.then(child_transform)))
    });
    if layered {
        builder.commands.push(DisplayCommand::PopLayer);
    }
    if transformed {
        builder.commands.push(DisplayCommand::PopTransform);
    }
    (hit.then_some((rect, transform)), child_hit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{PhysicalSize, ScaleFactor, ViewportMetrics};
    use crate::layout2::{GraphicalLayout, Viewport};
    use crate::render::{ImageStore, Scene};

    fn layout(html: &str) -> (Dom, GraphicalLayout) {
        let dom = Dom::parse_document(html);
        let base = Url::parse("https://example.test/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            Viewport::new(500.0, 400.0),
            &forms,
            &controls,
            &HashMap::new(),
        );
        (dom, layout)
    }

    fn scene(paint: &PagePaint, scroll: CssPoint) -> Scene {
        let mut scene = Scene {
            viewport: ViewportMetrics::from_physical(
                PhysicalSize::new(500, 400),
                ScaleFactor::new(1.0),
            ),
            primitives: Vec::new(),
            controls: Vec::new(),
            content_viewport: CssRect::new(0.0, 0.0, 500.0, 400.0),
            image_store: ImageStore::default(),
            canvas_images: HashMap::new(),
            page_scroll_containers: Vec::new(),
            page_size: CssSize::default(),
        };
        scene.append_page(paint, scroll);
        scene
    }

    #[test]
    fn default_range_has_a_track_and_thumb_when_blockified() {
        for display in ["block", "flex", "grid"] {
            let html = format!(
                "<!doctype html><div style='display:{display}'>\
                 <input id=s dir=rtl type=range value=25 style='width:160px;height:20px;accent-color:green'>\
                 </div>"
            );
            let (dom, layout) = layout(&html);
            let node = dom.get_by_id("s").unwrap();
            let (track, fill, thumb) = layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    DisplayCommand::RangeControl {
                        node: owner,
                        track: Some((track, _)),
                        fill: Some((fill, _)),
                        thumb: Some((thumb, _)),
                        ..
                    } if *owner == node => Some((*track, *fill, *thumb)),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("range parts in {display}"));
            assert_eq!(fill.width, track.width / 4.0);
            assert_eq!(fill.x + fill.width, track.x + track.width);
            for area in [thumb, fill] {
                assert!(layout.paint.primitives.iter().any(|command| matches!(command,
                    DisplayCommand::Fill { shape, brush: PaintBrush::Solid(PaintColor::Rgba(0, 128, 0, 255)) }
                        if crate::render::shape_css_bounds(shape) == Some(area))),
                    "native accent on {area:?} in {display}");
            }
        }
    }

    #[test]
    fn primitive_range_paints_only_its_authored_progress() {
        const HTML: &str = "<!doctype html><style>
            input { appearance:none; width:100px; height:4px; accent-color:green; background:blue }
            #styled::slider-fill { height:2px }
            #styled::-moz-range-progress { background:red }
            </style><input id=styled dir=rtl type=range value=25><input type=range value=25>";
        let (dom, layout) = layout(HTML);
        let node = dom.get_by_id("styled").unwrap();
        let (track, fill) = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                DisplayCommand::RangeControl {
                    node: owner,
                    track: Some((track, _)),
                    fill: Some((fill, _)),
                    ..
                } if *owner == node => Some((*track, *fill)),
                _ => None,
            })
            .unwrap();
        assert_eq!(fill.width, 25.0);
        assert_eq!(fill.height, 2.0);
        assert_eq!(fill.x + 25.0, track.x + track.width);
        let red = layout
            .paint
            .primitives
            .iter()
            .filter_map(|command| match command {
                DisplayCommand::Fill {
                    shape,
                    brush: PaintBrush::Solid(PaintColor::Rgba(255, 0, 0, 255)),
                } => crate::render::shape_css_bounds(shape),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(red, [fill]);
        assert!(!layout.paint.primitives.iter().any(|command| matches!(
            command,
            DisplayCommand::Fill {
                brush: PaintBrush::Solid(PaintColor::Rgba(0, 128, 0, 255)),
                ..
            }
        )));
        let scene = scene(&layout.paint, CssPoint::default());
        let geometry = scene.range_control(node).unwrap();
        assert!(geometry.is_on_fill(CssPoint::new(fill.x + 22.0, fill.y + 1.0)));
        assert!(!geometry.is_on_fill(CssPoint::new(track.x + 5.0, fill.y + 1.0)));
    }

    #[test]
    fn primitive_range_paints_a_styled_thumb_without_a_text_label() {
        const HTML: &str = "<!doctype html><style>
            body { margin: 0; padding: 35px }
            input { appearance: none; width: 100px; height: 4px; margin: 0;
                background: linear-gradient(90deg,cyan,magenta) }
            input::-webkit-slider-thumb { appearance: none; width:18px; height:18px;
                box-sizing: border-box; border:2px solid cyan; border-radius:50%;
                background:#04060c; box-shadow:0 0 10px cyan }
            </style><input id=s type=range min=0 max=2 step=0.05 value=1>";
        let (dom, layout) = layout(HTML);
        let node = dom.get_by_id("s").unwrap();
        let (minimum, maximum, thumb) = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                DisplayCommand::RangeControl {
                    node: owner,
                    minimum,
                    maximum,
                    thumb: Some((thumb, _)),
                    ..
                } if *owner == node => Some((*minimum, *maximum, *thumb)),
                _ => None,
            })
            .expect("the native range's geometry");
        assert_eq!(thumb.width, 18.0);
        assert_eq!(thumb.height, 18.0);
        assert_eq!(maximum.x - minimum.x, 82.0);
        assert_eq!(thumb.x + 9.0, (minimum.x + maximum.x) / 2.0);
        assert_eq!(layout.boxes[&node].height, 4.0);
        assert!(!layout.paint.primitives.iter().any(|command| {
            matches!(command, DisplayCommand::GlyphRun { node: owner, .. } if *owner == node)
        }));
        assert!(layout.paint.primitives.iter().any(|command| {
            matches!(
                command,
                DisplayCommand::Shadow {
                    blur_radius: 10.0,
                    color: PaintColor::Rgba(0, 255, 255, 255),
                    ..
                }
            )
        }));
        assert!(layout.paint.primitives.iter().any(|command| {
            matches!(
                command,
                DisplayCommand::Fill {
                    shape: PaintShape::RoundedRect { .. },
                    brush: PaintBrush::Solid(PaintColor::Rgba(4, 6, 12, 255))
                }
            )
        }));
        let scene = scene(&layout.paint, CssPoint::default());
        let geometry = scene.range_control(node).unwrap();
        let point = CssPoint::new(thumb.x + 9.0, thumb.y + 2.0);
        assert!(geometry.is_on_thumb(point));
        assert!(!geometry.is_on_track(point));
        assert_eq!(scene.page_hit_at(point).unwrap().node, node);
        assert_eq!(geometry.unit_at(point), Some(0.5));
    }

    #[test]
    fn styled_range_parts_resolve_container_units_on_first_paint_and_resize() {
        // CSS Conditional 5 #container-lengths: a slider part can query the
        // input itself or another ancestor, independently for each axis.
        // The host boxes use px only, so no layout style reads these units.
        const HTML: &str = "<!doctype html><style>
            #container { container-type: size; width: 240px; height: 80px }
            #container.wide { width: 300px; height: 120px }
            input { display: block; width: 100px; height: 35px; margin: 0; appearance: none }
            #nested { container-type: inline-size }
            input::-moz-range-track { height: var(--track-height); background: transparent }
            input::-moz-range-thumb {
                font-size: var(--thumb-size);
                width: calc(1em + 2px);
                height: var(--track-height);
                background: red;
            }
            </style><section id=container style='--thumb-size:10cqw; --track-height:25cqh'>
                <input id=outer type=range value=25>
                <input id=nested type=range value=25>
            </section>";
        let mut dom = Dom::parse_document(HTML);
        let base = Url::parse("https://example.test/").unwrap();
        let viewport = Viewport::new(500.0, 400.0);
        dom.set_viewport_px(viewport.width, viewport.height);
        let container = dom.get_by_id("container").unwrap();
        for (class, outer_width, height) in [("", 26.0, 20.0), ("wide", 32.0, 30.0)] {
            if !class.is_empty() {
                dom.set_attr(container, "class", class);
            }
            let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
            let rendered = crate::layout2::lay_out_graphical(
                &dom,
                &base,
                viewport,
                &forms,
                &controls,
                &HashMap::new(),
            );
            for (id, expected_width) in [("outer", outer_width), ("nested", 12.0)] {
                let node = dom.get_by_id(id).unwrap();
                let (minimum, maximum, track, thumb) = rendered
                    .paint
                    .primitives
                    .iter()
                    .find_map(|command| match command {
                        DisplayCommand::RangeControl {
                            node: owner,
                            minimum,
                            maximum,
                            track: Some((track, _)),
                            thumb: Some((thumb, _)),
                            ..
                        } if *owner == node => Some((*minimum, *maximum, *track, *thumb)),
                        _ => None,
                    })
                    .expect("styled parts of the range");
                assert_eq!([track.width, track.height], [100.0, height]);
                assert_eq!([thumb.width, thumb.height], [expected_width, height]);
                assert_eq!(maximum.x - minimum.x, 100.0 - expected_width);
                assert_eq!(
                    thumb.x + thumb.width / 2.0,
                    minimum.x + (maximum.x - minimum.x) * 0.25
                );
            }
        }
    }

    #[test]
    fn range_endpoints_follow_direction_writing_mode_and_host_transform() {
        // HTML Rendering #the-input-element-as-a-range-control explicitly
        // sets minimum to bottom in a vertical RTL range. CSS Transforms 1
        // #transform-rendering applies the host's matrix to the painted box.
        const HTML: &str = "<!doctype html><style>
            body { margin: 0 }
            input { display: block; width: 24px; height: 100px; writing-mode: vertical-lr;
                position: relative; top: 20px; transform: matrix(1, 0, .5, 1, 20, 0) }
            input::-moz-range-track { width: 6px; height: 80px; background: blue }
            input::-moz-range-thumb { width: 20px; height: 10px; border-radius: 10px }
            </style><input id=s dir=rtl type=range min=-2 max=2 step=1 value=-1>";
        let (dom, layout) = layout(HTML);
        let node = dom.get_by_id("s").unwrap();
        let (minimum, maximum, thumb) = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                DisplayCommand::RangeControl {
                    node: owner,
                    minimum,
                    maximum,
                    thumb: Some((thumb, _)),
                    ..
                } if *owner == node => Some((*minimum, *maximum, *thumb)),
                _ => None,
            })
            .expect("the blockified vertical range's geometry");
        assert_eq!(minimum.y - maximum.y, 70.0);
        assert_eq!(thumb.y + 5.0, minimum.y - 17.5);
        let matrix = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                DisplayCommand::PushTransform(matrix) if matrix.0[2] == 0.5 => Some(*matrix),
                _ => None,
            })
            .expect("the authored transform");
        let scroll = CssPoint::new(0.0, 5.0);
        let scene = scene(&layout.paint, scroll);
        let geometry = scene.range_control(node).unwrap();
        assert!(geometry.vertical && geometry.reversed);
        let window = |point| {
            let point = matrix.map_point(point);
            CssPoint::new(point.x, point.y - scroll.y)
        };
        assert_eq!(geometry.unit_at(window(minimum)), Some(0.0));
        assert_eq!(geometry.unit_at(window(maximum)), Some(1.0));
        let thumb_center = window(CssPoint::new(thumb.x + 10.0, thumb.y + 5.0));
        assert_eq!(geometry.unit_at(thumb_center), Some(0.25));
        assert!(geometry.is_on_thumb(thumb_center));
        assert_eq!(scene.page_hit_at(thumb_center).unwrap().node, node);
        let off_axis = window(CssPoint::new(thumb.x + 16.0, thumb.y + 5.0));
        assert_eq!(geometry.unit_at(off_axis), Some(0.25));
        assert!(geometry.is_on_thumb(off_axis));
    }
}
