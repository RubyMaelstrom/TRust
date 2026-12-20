//! Paint Timing (FP, FCP), Largest Contentful Paint (LCP) and Element Timing.
//!
//! W3C local snapshots largest-contentful-paint@f79fc4c8 (2026-09-06),
//! #sec-report-largest-contentful-paint / #sec-effective-visual-size, and
//! paint-timing@4bceb4c #sec-recording-paint-timing/#sec-reporting-paint-timing. Only a completed rendering
//! update calls `report`: geometry reads do not manufacture paints. The
//! presentation timestamp is unavailable, as Paint Timing explicitly permits;
//! the entry uses the rendering-update end timestamp instead.
//!
//! Each active document reports its own paints in its Window's realm.
//! A frame contributes its enclosing box, never its content, to its
//! parent's first paint. LCP candidates belong to the top-level page.
//! Element Timing 1b9eb2bd #sec-report-element-timing reuses this same
//! paint pass, but reports marked elements in each document's own realm.

use super::*;
use crate::core::{CssPoint, CssSize, ViewportMetrics};
use crate::render::{Affine2d, CssRect, DisplayCommand, ImageHandle, PaintColor, Scene};
use std::borrow::Cow;
use std::collections::HashMap;

#[derive(Clone, Debug)]
struct ImageData {
    width: u32,
    height: u32,
    // Element Timing uses the density-corrected size of the accepted
    // request. LCP discounts upscaling using its physical pixel count.
    natural: (u32, u32),
    bytes: usize,
    loaded_at: f64,
    request_key: String,
}

#[derive(Clone, Debug)]
struct Candidate {
    node: usize,
    document: usize,
    visible: CssRect,
    natural: (u32, u32),
    size: f64,
    width: f32,
    height: f32,
    url: String,
    loaded_at: f64,
    id: String,
    request_key: String,
}

fn transformed(rect: CssRect, transform: Affine2d) -> CssRect {
    let points = [
        CssPoint::new(rect.x, rect.y),
        CssPoint::new(rect.x + rect.width, rect.y),
        CssPoint::new(rect.x, rect.y + rect.height),
        CssPoint::new(rect.x + rect.width, rect.y + rect.height),
    ]
    .map(|point| transform.map_point(point));
    let left = points
        .iter()
        .map(|point| point.x)
        .fold(f32::INFINITY, f32::min);
    let top = points
        .iter()
        .map(|point| point.y)
        .fold(f32::INFINITY, f32::min);
    let right = points
        .iter()
        .map(|point| point.x)
        .fold(f32::NEG_INFINITY, f32::max);
    let bottom = points
        .iter()
        .map(|point| point.y)
        .fold(f32::NEG_INFINITY, f32::max);
    CssRect::new(left, top, (right - left).max(0.), (bottom - top).max(0.))
}

fn exposed(dom: &Dom, node: usize) -> bool {
    if !dom.is_valid(node) || dom.tag_name(node).is_none() {
        return false;
    }
    let Some(owner) = dom.owner_document(node) else {
        return false;
    };
    (owner == dom.document() || !dom.element_timing_targets.is_empty())
        && dom.tree_scope(node) == owner
}

/// CSS 2.2 §10.1: inline text's containing block is its nearest block
/// container ancestor. Inline wrappers do not split a paragraph's candidate.
fn text_owner(dom: &Dom, mut text: usize) -> Option<usize> {
    loop {
        text = dom.node(text).parent?;
        if dom.tag_name(text).is_none() {
            continue;
        }
        let display = dom.effective_display(text);
        let inline = display.as_deref().is_some_and(|display| {
            matches!(
                display,
                "inline" | "contents" | "ruby" | "ruby-base" | "ruby-text"
            )
        });
        if !inline {
            return Some(text);
        }
    }
}

fn nontransparent(color: PaintColor) -> bool {
    !matches!(color, PaintColor::Rgba(_, _, _, 0))
}

fn text_stroke_is_painted(dom: &Dom, text: usize) -> bool {
    let Some(element) = dom.node(text).parent else {
        return false;
    };
    let width = dom
        .computed_value_resolved(element, "-webkit-text-stroke-width")
        .and_then(|value| {
            crate::dom::text_stroke_width_px(
                &value,
                crate::layout2::Units::of(dom, element),
                dom.viewport_px(),
            )
        });
    if width.is_none_or(|width| width <= 0.) {
        return false;
    }
    dom.computed_value_resolved(element, "-webkit-text-stroke-color")
        .and_then(|value| {
            let color = dom
                .computed_value_resolved(element, "color")
                .unwrap_or_else(|| "black".into());
            PaintColor::parse_css(&crate::dom::replace_css_current_color(&value, &color))
        })
        .is_some_and(nontransparent)
}

/// LCP's effective visual size algorithm. Dimensions are rounded up before
/// area comparison; upscaling discounts area but leaves width/height intact
/// for the subsequent three-CSS-pixel candidate replacement rule.
fn effective_size(
    visible: CssRect,
    concrete: CssRect,
    viewport: CssRect,
    image: Option<&ImageData>,
) -> Option<(f64, f32, f32)> {
    let width = visible.width.ceil();
    let height = visible.height.ceil();
    let mut size = f64::from(width) * f64::from(height);
    if !size.is_finite()
        || size <= 0.
        || size == f64::from(viewport.width) * f64::from(viewport.height)
    {
        return None;
    }
    if let Some(image) = image {
        if (image.bytes as f64) < size * 0.004 || image.width == 0 || image.height == 0 {
            return None;
        }
        let scale = f64::from(concrete.width) * f64::from(concrete.height)
            / (f64::from(image.width) * f64::from(image.height));
        if scale > 1. {
            size /= scale;
        }
    }
    Some((size, width, height))
}

fn eligible_image(dom: &Dom, node: usize, source: &str, base: &url::Url) -> bool {
    if !exposed(dom, node) {
        return false;
    }
    if matches!(dom.tag_name(node), Some("img" | "image" | "video")) {
        return true;
    }
    is_background(dom, node, source, base)
}

fn is_background(dom: &Dom, node: usize, source: &str, base: &url::Url) -> bool {
    dom.computed_value_resolved(node, "background-image")
        .is_some_and(|value| {
            crate::dom::css_image_urls(&value, dom.device_pixel_ratio())
                .iter()
                .any(|url| base.join(url).is_ok_and(|url| url.as_str() == source) || url == source)
        })
}

fn svg_image_is_painted(dom: &Dom, node: usize, outer: usize) -> bool {
    if !dom.is_valid(node)
        || dom.owner_document(node) != dom.owner_document(outer)
        || dom.visibility_hidden(node)
    {
        return false;
    }
    let mut current = Some(node);
    while let Some(node) = current {
        if dom.computed_value_resolved(node, "display").as_deref() == Some("none")
            || dom
                .computed_value_resolved(node, "opacity")
                .and_then(|v| v.parse::<f32>().ok())
                .is_some_and(|v| v <= 0.)
            || matches!(
                dom.tag_name(node),
                Some("defs" | "symbol" | "clipPath" | "mask" | "marker" | "pattern" | "filter")
            )
        {
            return false;
        }
        if node == outer {
            return true;
        }
        current = dom.node(node).parent;
    }
    false
}

/// Paint Timing #sec-terminology. The paintable bounding rect is
/// clipped to the Document's scrolling area, not to today's viewport or
/// an intervening scroll container. LCP uses the narrower visible area.
/// Reuse the same composition/transform pass and stop classifying once
/// FCP is known. Nested documents have independent paint histories.
struct FirstPaint {
    document: usize,
    area: CssRect,
    painted: bool,
    contentful: bool,
}

impl FirstPaint {
    fn new(
        dom: &Dom,
        paint: &crate::render::PagePaint,
        viewport: crate::layout2::Viewport,
        scroll: CssPoint,
    ) -> Self {
        // CSS Writing Modes 4 #principal-flow, CSS Contain 2.
        // The body can reverse the viewport's reachable scrolling area
        // even when the root element's computed direction is unchanged.
        let [left, up] = dom.document_element().map_or([false; 2], |root| {
            let contained = |node| {
                let c = dom.used_containment(node);
                c.size != 0 || c.paint || c.layout || c.style
            };
            let source = if dom.is_html_element(root)
                && dom.tag_name(root) == Some("html")
                && !contained(root)
            {
                dom.child_iter(root)
                    .find(|&n| {
                        dom.tag_name(n) == Some("body")
                            && dom.is_html_element(n)
                            && dom.effective_display(n).as_deref() != Some("none")
                    })
                    .filter(|&n| !contained(n))
                    .unwrap_or(root)
            } else {
                root
            };
            let (vertical, reversed) = dom.inline_axis(source);
            if vertical {
                [
                    dom.computed_value_resolved(source, "writing-mode")
                        .is_some_and(|wm| wm.ends_with("-rl")),
                    reversed,
                ]
            } else {
                [reversed, false]
            }
        });
        let width = paint.width.max(viewport.width);
        let height = paint.height.max(viewport.height);
        Self {
            document: dom.document(),
            area: CssRect::new(
                -scroll.x + if left { viewport.width - width } else { 0. },
                -scroll.y + if up { viewport.height - height } else { 0. },
                width,
                height,
            ),
            painted: paint.background.is_some_and(nontransparent),
            contentful: false,
        }
    }

    fn mask(&self) -> u8 {
        if self.contentful {
            3
        } else {
            u8::from(self.painted)
        }
    }

    fn observe(
        &mut self,
        dom: &Dom,
        command: &DisplayCommand,
        transform: Affine2d,
        sources: &HashMap<ImageHandle, Cow<'_, str>>,
        image_data: &mut impl FnMut(usize, ImageHandle, &str) -> Option<ImageData>,
    ) {
        let belongs = |node| dom.is_valid(node) && dom.owner_document(node) == Some(self.document);
        let intersects = |rect| {
            crate::render::intersect_css_rect(self.area, transformed(rect, transform))
                .is_some_and(|r| r.width > 0. && r.height > 0.)
        };
        let nonempty = |text: &str| {
            text.chars()
                .any(|c| !matches!(c, '\t' | '\n' | '\u{000c}' | '\r' | ' '))
        };
        match command {
            DisplayCommand::GlyphRun {
                origin,
                shaped,
                selection,
                node,
                ..
            } if nonempty(&shaped.text)
                && intersects(CssRect::new(
                    origin.x,
                    origin.y,
                    shaped.advance,
                    shaped.line_height,
                )) =>
            {
                // A transparent text color is still contentful. Visibility,
                // opacity and font block periods are handled by the painter.
                if let Some(spans) = selection
                    .sources
                    .as_ref()
                    .or(selection.paint_timing_sources.as_ref())
                {
                    self.contentful = spans.iter().any(|span| belongs(span.node));
                } else if belongs(*node) {
                    self.contentful = match dom.tag_name(*node) {
                        Some("input") => nonempty(&dom.input_value(*node)),
                        Some("textarea" | "img" | "video" | "audio" | "canvas") => false,
                        _ => true,
                    };
                }
            }
            DisplayCommand::Image {
                rect, handle, node, ..
            } if belongs(*node) && intersects(*rect) => {
                self.contentful = match dom.tag_name(*node) {
                    Some("canvas") if dom.canvases.borrow().contains_key(node) => true,
                    Some("svg")
                        if sources
                            .get(handle)
                            .is_some_and(|s| crate::img::is_document_svg_source(s)) =>
                    {
                        dom.descendants(*node).any(|id| {
                            matches!(
                                dom.tag_name(id),
                                Some(
                                    "use"
                                        | "circle"
                                        | "ellipse"
                                        | "rect"
                                        | "path"
                                        | "line"
                                        | "polygon"
                                        | "polyline"
                                        | "text"
                                        | "image"
                                        | "foreignObject"
                                )
                            ) && svg_image_is_painted(dom, id, *node)
                        })
                    }
                    Some("video") if !sources.contains_key(handle) => handle
                        .video_surface()
                        .and_then(crate::media::player::surface)
                        .is_some_and(|surface| surface.current().is_some()),
                    _ => sources.get(handle).is_some_and(|source| {
                        image_data(*node, *handle, source)
                            .is_some_and(|data| data.width > 0 && data.height > 0)
                    }),
                };
            }
            DisplayCommand::HitRegion(hit) if belongs(hit.node) && intersects(hit.rect) => {
                match dom.tag_name(hit.node) {
                    Some("iframe" | "frame") => self.painted = true,
                    Some("canvas") => {
                        self.contentful = dom.canvases.borrow().contains_key(&hit.node)
                    }
                    Some("input") => {
                        self.contentful = dom.attr(hit.node, "value").is_some_and(nonempty)
                            || (matches!(
                                dom.input_type(hit.node).as_str(),
                                "text" | "search" | "tel" | "url" | "email" | "password" | "number"
                            ) && nonempty(&dom.input_value(hit.node)))
                    }
                    _ => {}
                }
            }
            DisplayCommand::Fill { shape, brush } | DisplayCommand::Stroke { shape, brush, .. }
                if !self.painted
                    && !matches!(brush,crate::render::PaintBrush::Solid(color) if !nontransparent(*color)) =>
            {
                self.painted = crate::render::shape_css_bounds(shape).is_some_and(intersects);
            }
            DisplayCommand::FillRect { rect, color } if !self.painted && nontransparent(*color) => {
                self.painted = intersects(*rect);
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct PaintBatch {
    top: Option<FirstPaint>,
    // Document -> Window context and the viewport origin in the scene.
    element_frames: HashMap<usize, (u64, CssPoint)>,
    children: HashMap<usize, (u64, FirstPaint)>,
}

impl PaintBatch {
    // HTML #update-the-rendering orders the parent before descendants.
    // Only child boxes consume a frame's content coordinates. All
    // timestamps use the same instant, converted in the receiving realm.
    fn from_page(
        state: &HostState,
        dom: &Dom,
        paint: &crate::render::PagePaint,
        viewport: crate::layout2::Viewport,
        scroll: CssPoint,
        demand: u8,
    ) -> Self {
        let mut batch = Self {
            top: (demand & 1 != 0).then(|| FirstPaint::new(dom, paint, viewport, scroll)),
            ..Self::default()
        };
        if !state.frame_contexts.is_empty() {
            for port in &paint.scroll_containers {
                let Some(&context) = state.frame_contexts.get(&port.node) else {
                    continue;
                };
                let Some(document) = dom.frame_document(port.node) else {
                    continue;
                };
                if !state.window_realms.contains_key(&context)
                    || port.viewport.width <= 0.
                    || port.viewport.height <= 0.
                    || render_blocked_until(state, document).is_some()
                {
                    continue;
                }
                if !dom.element_timing_targets.is_empty() {
                    batch.element_frames.insert(
                        document,
                        (
                            context,
                            CssPoint::new(port.viewport.x - scroll.x, port.viewport.y - scroll.y),
                        ),
                    );
                }
                if state.parser.child_paints.get(&context) == Some(&(document, 3)) {
                    continue;
                }
                let area = CssRect::new(
                    port.viewport.x - scroll.x - port.offset.x,
                    port.viewport.y - scroll.y - port.offset.y,
                    port.content.width.max(port.viewport.width),
                    port.content.height.max(port.viewport.height),
                );
                batch.children.insert(
                    document,
                    (
                        context,
                        FirstPaint {
                            document,
                            area,
                            painted: false,
                            contentful: false,
                        },
                    ),
                );
            }
        }
        batch
    }

    fn for_command(&mut self, dom: &Dom, command: &DisplayCommand) -> Option<&mut FirstPaint> {
        if !self.children.is_empty() {
            let node = match command {
                DisplayCommand::Image { node, .. } | DisplayCommand::GlyphRun { node, .. } => {
                    Some(*node)
                }
                DisplayCommand::HitRegion(hit) => Some(hit.node),
                _ => None,
            };
            if let Some(node) = node
                && dom.is_valid(node)
                && let Some(doc) = dom.owner_document(node)
                && doc != dom.document()
            {
                return self.children.get_mut(&doc).map(|(_, paint)| paint);
            }
        }
        self.top.as_mut()
    }

    fn report(&self, ctx: &mut Ctx<'_>, now: f64) {
        if let Some(first) = &self.top
            && first.mask() != 0
        {
            let _ = host_call_trust(
                ctx,
                "recordPaintTiming",
                &[Value::Num(f64::from(first.mask())), Value::Num(now)],
            );
        }
        for (&document, &(context, ref paint)) in &self.children {
            let mask = paint.mask();
            if mask == 0
                || ctx
                    .host::<HostState>()
                    .is_some_and(|s| s.parser.child_paints.get(&context) == Some(&(document, mask)))
            {
                continue;
            }
            if call_trust_in_context(
                ctx,
                context,
                "recordPaintTiming",
                &[Value::Num(f64::from(mask)), Value::Num(now)],
            )
            .is_some()
                && let Some(state) = ctx.host_mut::<HostState>()
            {
                state.parser.child_paints.insert(context, (document, mask));
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn collect(
    dom: &Dom,
    paint: &crate::render::PagePaint,
    viewport: crate::layout2::Viewport,
    scroll: CssPoint,
    elapsed: f32,
    base: &url::Url,
    image_data: impl FnMut(usize, ImageHandle, &str) -> Option<ImageData>,
) -> Vec<Candidate> {
    collect_paints(
        dom,
        paint,
        viewport,
        scroll,
        elapsed,
        base,
        &mut PaintBatch::default(),
        image_data,
    )
}

#[allow(clippy::too_many_arguments)]
fn collect_paints(
    dom: &Dom,
    paint: &crate::render::PagePaint,
    viewport: crate::layout2::Viewport,
    scroll: CssPoint,
    elapsed: f32,
    base: &url::Url,
    batch: &mut PaintBatch,
    mut image_data: impl FnMut(usize, ImageHandle, &str) -> Option<ImageData>,
) -> Vec<Candidate> {
    let viewport_rect = CssRect::new(0., 0., viewport.width, viewport.height);
    // The normal frontend composition resolves scroll, fixed/sticky offsets,
    // transformed descendants and animation scopes before collecting bounds.
    let mut scene = Scene {
        viewport: ViewportMetrics {
            css: CssSize::new(viewport.width, viewport.height),
            ..Default::default()
        },
        primitives: Vec::new(),
        controls: Vec::new(),
        content_viewport: viewport_rect,
        image_store: Default::default(),
        canvas_images: Default::default(),
        page_scroll_containers: Vec::new(),
        page_size: CssSize::default(),
    };
    scene.append_page_at(paint, scroll, elapsed);
    let mut sources: HashMap<_, Cow<'_, str>> = paint
        .image_requests
        .iter()
        .map(|request| (request.handle, Cow::Borrowed(request.source.as_str())))
        .collect();
    let mut transforms = vec![Affine2d::IDENTITY];
    let mut clips = vec![viewport_rect];
    let mut layers = vec![(1.0_f32, viewport_rect)];
    let mut text: Vec<(usize, CssRect)> = Vec::new();
    let mut images: Vec<(usize, ImageHandle, CssRect, CssRect)> = Vec::new();
    let mut text_indices = HashMap::new();
    let mut image_indices = HashMap::new();
    let mut svg_image_data = HashMap::new();
    // Scene always clears the viewport first, even for a blank page.
    // FirstPaint::new has already accounted for an authored background.
    let commands = match scene.primitives.as_slice() {
        [DisplayCommand::FillRect { rect, .. }, rest @ ..] if *rect == viewport_rect => rest,
        commands => commands,
    };
    for command in commands {
        let transform = *transforms.last().unwrap();
        let clip = *clips.last().unwrap();
        let (opacity, layer_clip) = *layers.last().unwrap();
        if opacity > 0.
            && let Some(first) = batch.for_command(dom, command)
            && !first.contentful
        {
            first.observe(dom, command, transform, &sources, &mut image_data);
        }
        match command {
            DisplayCommand::PushTransform(next) => transforms.push(transform.then(*next)),
            DisplayCommand::PopTransform if transforms.len() > 1 => {
                transforms.pop();
            }
            DisplayCommand::PushClip(shape) => {
                let next = crate::render::shape_css_bounds(shape)
                    .and_then(|rect| {
                        crate::render::intersect_css_rect(clip, transformed(rect, transform))
                    })
                    .unwrap_or_default();
                clips.push(next);
            }
            DisplayCommand::PopClip if clips.len() > 1 => {
                clips.pop();
            }
            DisplayCommand::PushLayer(layer) => layers.push((
                opacity * layer.opacity,
                layer.clip.map_or(layer_clip, |rect| {
                    crate::render::intersect_css_rect(layer_clip, transformed(rect, transform))
                        .unwrap_or_default()
                }),
            )),
            DisplayCommand::PopLayer if layers.len() > 1 => {
                layers.pop();
            }
            DisplayCommand::GlyphRun {
                origin,
                shaped,
                color,
                shadows,
                clip: own_clip,
                selection,
                node,
                ..
            } if opacity > 0.
                && !shaped
                    .text
                    .chars()
                    .all(|ch| matches!(ch, '\t' | '\n' | '\u{000c}' | '\r' | ' ')) =>
            {
                // Generated/control labels have no DOM Text sources. Font
                // block-period glyphs are absent from the painted display list.
                let source_nodes: Vec<_> = match selection
                    .sources
                    .as_ref()
                    .or(selection.paint_timing_sources.as_ref())
                {
                    Some(sources) => sources.iter().map(|source| source.node).collect(),
                    None if dom.is_valid(*node)
                        && matches!(
                            &dom.node(*node).data,
                            crate::dom::NodeData::Text(_) | crate::dom::NodeData::CData(_)
                        ) =>
                    {
                        vec![*node]
                    }
                    None => continue,
                };
                if !nontransparent(*color)
                    && !shadows.iter().any(|shadow| nontransparent(shadow.color))
                    && !source_nodes
                        .iter()
                        .any(|source| text_stroke_is_painted(dom, *source))
                {
                    continue;
                }
                let rect = CssRect::new(origin.x, origin.y, shaped.advance, shaped.line_height);
                let rect = match own_clip {
                    Some(own) => crate::render::intersect_css_rect(rect, *own),
                    None => Some(rect),
                };
                let Some(rect) = rect
                    .map(|rect| transformed(rect, transform))
                    .and_then(|rect| crate::render::intersect_css_rect(rect, clip))
                    .and_then(|rect| crate::render::intersect_css_rect(rect, layer_clip))
                else {
                    continue;
                };
                for source in source_nodes {
                    let Some(owner) = text_owner(dom, source).filter(|node| exposed(dom, *node))
                    else {
                        continue;
                    };
                    if let Some(&index) = text_indices.get(&owner) {
                        let (_, old) = &mut text[index];
                        *old = crate::render::union_css_rects(*old, rect);
                    } else {
                        text_indices.insert(owner, text.len());
                        text.push((owner, rect));
                    }
                }
            }
            DisplayCommand::Image {
                rect,
                handle,
                clip: own_clip,
                node,
                ..
            } if opacity > 0. => {
                // Inline SVG paints as a retained raster snapshot. Attribute
                // its rendered <image> resources to their own DOM elements,
                // never to that implementation-owned data URL. SVG 2
                // #ImageElement / #BoundingBoxes / getScreenCTM, c403ca46.
                if dom.is_valid(*node)
                    && dom.tag_name(*node) == Some("svg")
                    && exposed(dom, *node)
                    && sources
                        .get(handle)
                        .is_some_and(|source| crate::img::is_document_svg_source(source))
                {
                    let outer_rect = transformed(*rect, transform);
                    let viewport_clip = crate::render::intersect_css_rect(outer_rect, clip)
                        .and_then(|rect| crate::render::intersect_css_rect(rect, layer_clip));
                    let viewport_clip = match own_clip {
                        Some(own) => viewport_clip.and_then(|rect| {
                            crate::render::intersect_css_rect(rect, transformed(*own, transform))
                        }),
                        None => viewport_clip,
                    };
                    let Some(viewport_clip) = viewport_clip else {
                        continue;
                    };
                    let outer = (f64::from(rect.width), f64::from(rect.height));
                    let origin = transform.then(Affine2d::translate(rect.x, rect.y));
                    for image in dom
                        .descendants(*node)
                        .filter(|image| dom.tag_name(*image) == Some("image"))
                    {
                        if !svg_image_is_painted(dom, image, *node) {
                            continue;
                        }
                        let Some(href) = dom
                            .attr(image, "href")
                            .or_else(|| dom.attr(image, "xlink:href"))
                        else {
                            continue;
                        };
                        let Ok(source) = dom.resource_base_url(image, base).join(href.trim())
                        else {
                            continue;
                        };
                        let source = source.to_string();
                        let handle = ImageHandle::for_source(&source);
                        let Some(data) = image_data(image, handle, &source) else {
                            continue;
                        };
                        let Some(matrix) = dom.svg_ctm(image, true, outer) else {
                            continue;
                        };
                        let matrix = origin.then(Affine2d(matrix.map(|v| v as f32)));
                        let bbox = dom.svg_bbox(
                            image,
                            crate::dom::svg_geometry::BoundingBoxOptions::OBJECT,
                            outer,
                        );
                        let concrete = transformed(
                            CssRect::new(
                                bbox[0] as f32,
                                bbox[1] as f32,
                                bbox[2] as f32,
                                bbox[3] as f32,
                            ),
                            matrix,
                        );
                        let Some(visible) =
                            crate::render::intersect_css_rect(concrete, viewport_clip)
                        else {
                            continue;
                        };
                        sources.insert(handle, Cow::Owned(source));
                        svg_image_data.insert((image, handle), data);
                        if let Some(&index) = image_indices.get(&(image, handle)) {
                            let (_, _, old, _) = &mut images[index];
                            *old = crate::render::union_css_rects(*old, visible);
                        } else {
                            image_indices.insert((image, handle), images.len());
                            images.push((image, handle, visible, concrete));
                        }
                    }
                    continue;
                }
                let Some(source) = sources.get(handle) else {
                    continue;
                };
                if !eligible_image(dom, *node, source, base) {
                    continue;
                }
                let concrete = transformed(*rect, transform);
                let rect = match own_clip {
                    Some(own) => crate::render::intersect_css_rect(*rect, *own),
                    None => Some(*rect),
                };
                let Some(rect) = rect
                    .map(|rect| transformed(rect, transform))
                    .and_then(|rect| crate::render::intersect_css_rect(rect, clip))
                    .and_then(|rect| crate::render::intersect_css_rect(rect, layer_clip))
                else {
                    continue;
                };
                if let Some(&index) = image_indices.get(&(*node, *handle)) {
                    let (_, _, visible, _) = &mut images[index];
                    *visible = crate::render::union_css_rects(*visible, rect);
                } else {
                    image_indices.insert((*node, *handle), images.len());
                    images.push((*node, *handle, rect, concrete));
                }
            }
            _ => {}
        }
    }
    let mut result = Vec::new();
    // The specification examines images before text and retains the first
    // entry on equal sizes. Keep stable paint order within each category.
    for (node, handle, visible, concrete) in images {
        let source = sources[&handle].as_ref();
        let Some(image) = svg_image_data
            .remove(&(node, handle))
            .or_else(|| image_data(node, handle, source))
        else {
            continue;
        };
        let (size, width, height) =
            effective_size(visible, concrete, viewport_rect, Some(&image)).unwrap_or((0., 0., 0.));
        result.push(Candidate {
            node,
            document: dom.owner_document(node).unwrap_or(dom.document()),
            visible,
            natural: image.natural,
            size,
            width,
            height,
            url: source.into(),
            loaded_at: image.loaded_at,
            id: dom.attr(node, "id").unwrap_or_default().into(),
            request_key: image.request_key,
        });
    }
    for (node, visible) in text {
        let (size, width, height) =
            effective_size(visible, visible, viewport_rect, None).unwrap_or((0., 0., 0.));
        result.push(Candidate {
            node,
            document: dom.owner_document(node).unwrap_or(dom.document()),
            visible,
            natural: (0, 0),
            size,
            width,
            height,
            url: String::new(),
            loaded_at: 0.,
            id: dom.attr(node, "id").unwrap_or_default().into(),
            request_key: "text".into(),
        });
    }
    result
}

struct TimedElement {
    index: usize,
    identifier: String,
    rect: CssRect,
}

struct ElementEntries {
    document: usize,
    context: u64,
    rows: Vec<TimedElement>,
}

impl ElementEntries {
    fn report(&self, ctx: &mut Ctx<'_>, candidates: &[Candidate], now: f64) {
        let rows = ctx.make_array(
            self.rows
                .iter()
                .map(|row| {
                    let item = &candidates[row.index];
                    let rect = row.rect;
                    // Element Timing #dom-performanceelementtiming-url. URLs are
                    // already serialized. Do not copy large data URLs into the VM.
                    let url = if item.url.starts_with("data:") {
                        item.url.get(..100).unwrap_or(&item.url)
                    } else {
                        &item.url
                    };
                    ctx.make_array(vec![
                        Value::Num(item.node as f64),
                        ctx.string(item.id.clone()),
                        ctx.string(row.identifier.clone()),
                        ctx.string(url.to_owned()),
                        Value::Num(item.loaded_at),
                        Value::Num(f64::from(item.natural.0)),
                        Value::Num(f64::from(item.natural.1)),
                        Value::Num(f64::from(rect.x)),
                        Value::Num(f64::from(rect.y)),
                        Value::Num(f64::from(rect.width)),
                        Value::Num(f64::from(rect.height)),
                    ])
                })
                .collect(),
        );
        call_trust_in_context(
            ctx,
            self.context,
            "recordElementTiming",
            &[rows, Value::Num(now), Value::Num(self.document as f64)],
        );
    }
}

// Paint Timing #mark-paint-timing processes images first, then text.
// Retire repeated requests and text here, before allocating any JS arrays.
// LCP stops at input. Element Timing can still observe later renders.
fn first_paints(
    dom: &mut Dom,
    batch: &PaintBatch,
    top_context: u64,
    candidates: &mut Vec<Candidate>,
) -> Vec<ElementEntries> {
    let document = dom.document();
    let mut entries: Vec<ElementEntries> = Vec::new();
    dom.begin_paint_timing();
    let mut count = 0;
    candidates.retain(|item| {
        let doc = item.document;
        if doc != document && !batch.element_frames.contains_key(&doc) {
            return false;
        }
        let fresh = if item.url.is_empty() {
            dom.first_text_paint(item.node, doc)
        } else {
            dom.first_image_paint(item.node, doc, &item.request_key)
        };
        if !fresh {
            return false;
        }
        if dom.element_timing_targets.contains(&item.node)
            && let Some(identifier) = dom.get_attribute_ns(item.node, None, "elementtiming")
        {
            let (context, offset) = batch
                .element_frames
                .get(&doc)
                .copied()
                .unwrap_or((top_context, CssPoint::default()));
            let zoom = dom.document_zoom(item.node) as f32;
            let rect = CssRect::new(
                (item.visible.x - offset.x) / zoom,
                (item.visible.y - offset.y) / zoom,
                item.visible.width / zoom,
                item.visible.height / zoom,
            );
            let pos = entries
                .iter()
                .position(|group| group.document == doc)
                .unwrap_or_else(|| {
                    let pos = entries.len();
                    entries.push(ElementEntries {
                        document: doc,
                        context,
                        rows: Vec::new(),
                    });
                    pos
                });
            entries[pos].rows.push(TimedElement {
                index: count,
                identifier: identifier.into(),
                rect,
            });
        }
        count += 1;
        true
    });
    // Queue the top document before its children. Each realm has a
    // separate performance task queue and an independent time origin.
    if let Some(i) = entries.iter().position(|group| group.document == document) {
        entries[..=i].rotate_right(1);
    }
    entries
}

/// Report the end of an actual page rendering update. The private JS control
/// owns per-Document first-paint sets, candidate selection and observer queues.
pub(super) fn report(engine: &mut trust_js::Engine, paint: &crate::render::PagePaint) {
    let scroll = engine.scope(|cx| {
        let demand = host_call_trust(cx, "paintTimingDemand", &[])
            .ok()?
            .as_num_opt()? as u8;
        if demand == 0 {
            let state = cx.host::<HostState>()?;
            if state.frame_contexts.is_empty()
                && state.dom.borrow().element_timing_targets.is_empty()
            {
                return None;
            }
        }
        let mut scroll = |name| {
            host_call_trust(cx, name, &[])
                .ok()
                .and_then(|v| v.as_num_opt())
                .unwrap_or(0.) as f32
        };
        let x = scroll("windowScrollX");
        Some((CssPoint::new(x, scroll("windowScrollY")), demand))
    });
    let Some((scroll, demand)) = scroll else {
        return;
    };
    let now = crate::performance::now_ms();
    let Some(state) = engine.host_mut::<HostState>() else {
        return;
    };
    let dom = state.dom.borrow();
    let viewport = state.viewport.get();
    let images = state.images.borrow();
    let store = state.network.as_ref().map(|network| network.cache.images());
    let mut batch = PaintBatch::from_page(state, &dom, paint, viewport, scroll, demand);
    if demand == 0 && batch.children.is_empty() && dom.element_timing_targets.is_empty() {
        return;
    }
    let mut candidates = collect_paints(
        &dom,
        paint,
        viewport,
        scroll,
        ((now - paint.timeline_origin_ms.unwrap_or(now)) / 1000.) as f32,
        &state.base,
        &mut batch,
        |node, handle, source| {
            let (width, height) = images.get(source).copied().or_else(|| {
                source
                    .starts_with("data:")
                    .then(|| {
                        crate::img::decode_data_url(source)
                            .and_then(|bytes| crate::img::natural_size(&bytes).ok())
                    })
                    .flatten()
            })?;
            if let Some((token, payload)) = state
                .element_image_payloads
                .get(&node)
                .and_then(|token| {
                    state
                        .image_payloads
                        .get(token)
                        .map(|payload| (*token, payload))
                })
                .filter(|(_, payload)| payload.source_handle == handle)
            {
                return Some(ImageData {
                    width,
                    height,
                    natural: payload.natural,
                    bytes: payload.len(),
                    loaded_at: payload.loaded_at,
                    request_key: format!("{:x}:{token}", handle.0),
                });
            }
            // Paint Timing #sec-recording-paint-timing and HTML #img-load.
            // A decoded resource can reach layout before the element task
            // accepts it. In a live image element only the installed request
            // above can produce an image record. A CSS background on the
            // same element is a separate request.
            if dom.uses_live_image_requests()
                && dom.is_image_element(node)
                && !is_background(&dom, node, source, &state.base)
            {
                return None;
            }
            if source.starts_with("data:") {
                let bytes = crate::img::decode_data_url(source)?;
                return Some(ImageData {
                    width,
                    height,
                    natural: (width, height),
                    bytes: bytes.len(),
                    loaded_at: now,
                    request_key: format!("{:x}", handle.0),
                });
            }
            let response = store.as_ref()?.ready_for_paint_timing(source)?;
            Some(ImageData {
                width,
                height,
                natural: (width, height),
                bytes: response.body.len(),
                loaded_at: response
                    .timing
                    .as_ref()
                    .filter(|timing| timing.response_end > 0.)
                    .map_or(now, |timing| timing.response_end),
                request_key: format!("{:x}:{:p}", handle.0, Arc::as_ptr(&response)),
            })
        },
    );
    drop(images);
    let document = dom.document();
    drop(dom);
    // Frame eligibility also inspects the DOM. Take an exclusive borrow
    // only to advance the weak paint history after sampling is complete.
    let entries = first_paints(
        &mut state.dom.borrow_mut(),
        &batch,
        state.top_context,
        &mut candidates,
    );
    engine.scope(|ctx| {
        batch.report(ctx, now);
        if demand & 2 != 0 && !candidates.is_empty() {
            let values: Vec<_> = candidates
                .iter()
                .filter(|item| item.document == document)
                .map(|item| {
                    ctx.make_array(vec![
                        Value::Num(item.node as f64),
                        Value::Num(item.size),
                        Value::Num(f64::from(item.width)),
                        Value::Num(f64::from(item.height)),
                        ctx.string(item.url.clone()),
                        Value::Num(item.loaded_at),
                        ctx.string(item.id.clone()),
                    ])
                })
                .collect();
            if !values.is_empty() {
                let rows = ctx.make_array(values);
                let _ = host_call_trust(
                    ctx,
                    "recordLargestContentfulPaint",
                    &[
                        rows,
                        Value::Num(now),
                        Value::Num(document as f64),
                        Value::Bool(true),
                    ],
                );
            }
        }
        for group in entries {
            group.report(ctx, &candidates, now);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lcp_effective_size_rounds_clips_discounts_upscaling_and_filters_placeholders() {
        let viewport = CssRect::new(0., 0., 500., 400.);
        let concrete = CssRect::new(0., 0., 200., 100.);
        let visible = CssRect::new(0., 0., 99.1, 49.1);
        let mut image = ImageData {
            width: 100,
            height: 50,
            natural: (100, 50),
            bytes: 1000,
            loaded_at: 1.,
            request_key: "test".into(),
        };
        assert_eq!(
            effective_size(visible, concrete, viewport, Some(&image)),
            Some((1250., 100., 50.))
        );
        image.bytes = 19;
        assert!(effective_size(visible, concrete, viewport, Some(&image)).is_none());
        assert!(effective_size(viewport, viewport, viewport, None).is_none());
        image.bytes = 1000;
        image.width = 0;
        assert!(effective_size(visible, concrete, viewport, Some(&image)).is_none());
    }

    #[test]
    fn lcp_real_paint_aggregates_unselectable_inline_text_and_excludes_hidden_content() {
        let base = url::Url::parse("https://example.test/").unwrap();
        let dom = Dom::parse_document(
            "<style>body{margin:0}p{margin:0;font-size:20px;user-select:none}#hidden{opacity:0}</style><p id=p>alpha <span>beta</span></p><p id=hidden>invisible text</p>",
        );
        let viewport = crate::layout2::Viewport::new(500., 400.);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            viewport,
            &[],
            &Default::default(),
            &Default::default(),
        );
        let candidates = collect(
            &dom,
            &layout.paint,
            viewport,
            CssPoint::default(),
            0.,
            &base,
            |_, _, _| None,
        );
        assert_eq!(candidates.len(), 1, "{candidates:?}");
        assert_eq!(candidates[0].id, "p");
        assert!(candidates[0].size > 100.);
        assert_eq!(candidates[0].loaded_at, 0.);
        assert!(candidates[0].url.is_empty());
    }

    #[test]
    fn lcp_painted_images_wait_for_resource_and_apply_transform_and_overflow_clip() {
        let base = url::Url::parse("https://example.test/").unwrap();
        let dom = Dom::parse_document(
            "<style>body{margin:0}#clip{width:100px;height:50px;overflow:hidden}img{display:block;width:100px;height:50px;transform:scale(2);transform-origin:top left}</style><div id=clip><img id=hero src=/photo.png></div>",
        );
        let viewport = crate::layout2::Viewport::new(500., 400.);
        let sizes = HashMap::from([("https://example.test/photo.png".into(), (100, 50))]);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            viewport,
            &[],
            &Default::default(),
            &sizes,
        );
        assert!(
            collect(
                &dom,
                &layout.paint,
                viewport,
                CssPoint::default(),
                0.,
                &base,
                |_, _, _| None
            )
            .is_empty()
        );
        let candidates = collect(
            &dom,
            &layout.paint,
            viewport,
            CssPoint::default(),
            0.,
            &base,
            |_, _, _| {
                Some(ImageData {
                    width: 100,
                    height: 50,
                    natural: (100, 50),
                    bytes: 1000,
                    loaded_at: 42.,
                    request_key: "test".into(),
                })
            },
        );
        assert_eq!(candidates.len(), 1, "{candidates:?}");
        assert_eq!(candidates[0].id, "hero");
        assert_eq!(candidates[0].url, "https://example.test/photo.png");
        assert_eq!(candidates[0].loaded_at, 42.);
        assert_eq!(candidates[0].size, 1250.);
    }

    #[test]
    fn lcp_transparent_text_counts_only_with_visible_shadow_or_stroke() {
        let base = url::Url::parse("https://example.test/").unwrap();
        let dom = Dom::parse_document(
            "<style>p{color:transparent;font:20px sans-serif;margin:0}#shadow{text-shadow:1px 1px black}#stroke{-webkit-text-stroke:1px black}</style><p id=clear>clear</p><p id=shadow>shadow</p><p id=stroke>stroke</p>",
        );
        let viewport = crate::layout2::Viewport::new(500., 400.);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            viewport,
            &[],
            &Default::default(),
            &Default::default(),
        );
        let candidates = collect(
            &dom,
            &layout.paint,
            viewport,
            CssPoint::default(),
            0.,
            &base,
            |_, _, _| None,
        );
        let ids: Vec<_> = candidates
            .iter()
            .map(|candidate| candidate.id.as_str())
            .collect();
        assert_eq!(ids, ["shadow", "stroke"]);
    }

    #[test]
    fn lcp_inline_svg_image_uses_the_element_resource_and_viewport_transform() {
        let base = url::Url::parse("https://example.test/").unwrap();
        let source = "data:image/svg+xml,%3Csvg%20xmlns%3D%22http%3A%2F%2Fwww.w3.org%2F2000%2Fsvg%22%20width%3D%22100%22%20height%3D%2250%22%3E%3Crect%20width%3D%22100%22%20height%3D%2250%22%20fill%3D%22blue%22%2F%3E%3C%2Fsvg%3E";
        let dom = Dom::parse_document(&format!(
            "<style>body{{margin:0}}</style><svg xmlns='http://www.w3.org/2000/svg' width='200' height='120' viewBox='0 0 100 60'><defs><image id='defined' href='{source}' width='90' height='50'/></defs><g transform='translate(5,10)'><image id='inner' href='{source}' x='10' y='5' width='50' height='25'/></g><image id='hidden' opacity='0' href='{source}' width='90' height='50'/></svg>"
        ));
        let viewport = crate::layout2::Viewport::new(500., 400.);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            viewport,
            &[],
            &Default::default(),
            &Default::default(),
        );
        let candidates = collect(
            &dom,
            &layout.paint,
            viewport,
            CssPoint::default(),
            0.,
            &base,
            |_, _, _| {
                Some(ImageData {
                    width: 100,
                    height: 50,
                    natural: (100, 50),
                    bytes: 500,
                    loaded_at: 42.,
                    request_key: "svg-image".into(),
                })
            },
        );
        assert_eq!(candidates.len(), 1, "{candidates:?}");
        assert_eq!(candidates[0].id, "inner");
        assert_eq!(candidates[0].url, source);
        assert_eq!(candidates[0].size, 5000.);
    }
}
