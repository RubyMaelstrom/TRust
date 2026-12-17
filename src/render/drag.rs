//! HTML #drag-and-drop-processing-model feedback. Keep a single bounded
//! source snapshot in browser chrome for a drag. The data store and the
//! pixels are never shared with a drop target.

use super::*;
use crate::core::{PhysicalSize, ScaleFactor};
use crate::js::{DragFeedback, DragOperation};

pub struct DragPreview {
    pub source: usize,
    snapshot: Option<(CanvasImage, f32)>,
}

impl DragPreview {
    pub fn capture(scene: &Scene, source: usize) -> Self {
        Self {
            source,
            snapshot: Self::snapshot(scene, source),
        }
    }
    fn snapshot(scene: &Scene, source: usize) -> Option<(CanvasImage, f32)> {
        let mut rect = None;
        let mut bitmap = None;
        let mut transforms = vec![Affine2d::IDENTITY];
        for command in &scene.primitives {
            let transform = *transforms.last()?;
            let area = match command {
                Primitive::PushTransform(t) => {
                    transforms.push(transform.then(*t));
                    continue;
                }
                Primitive::PopTransform if transforms.len() > 1 => {
                    transforms.pop();
                    continue;
                }
                Primitive::Image { node, rect, .. } if *node == source => {
                    // The supplied image, without occluding page elements.
                    bitmap = Some(command.clone());
                    Some(*rect)
                }
                Primitive::HitRegion(region) if region.node == source => {
                    Some(transformed_bounds(region.rect, transform))
                }
                Primitive::GlyphRun {
                    node,
                    origin,
                    shaped,
                    ..
                } if *node == source => Some(transformed_bounds(
                    CssRect::new(origin.x, origin.y, shaped.advance, shaped.line_height),
                    transform,
                )),
                _ => None,
            };
            if let Some(area) = area {
                if bitmap.is_some() {
                    rect = Some(area);
                    break;
                }
                rect = Some(rect.map_or(area, |prev| union_rect(prev, area)));
            }
        }
        let mut bounds = rect?;
        if bitmap.is_none() {
            bounds = intersect_css_rect(bounds, scene.content_viewport)?;
        }
        if !bounds.width.is_finite()
            || !bounds.height.is_finite()
            || bounds.width <= 0.
            || bounds.height <= 0.
        {
            return None;
        }
        let scale = (240. / bounds.width).min(160. / bounds.height).min(1.);
        let size = PhysicalSize::new(
            (scale * bounds.width).ceil().max(1.) as u32,
            (scale * bounds.height).ceil().max(1.) as u32,
        );
        let viewport = ViewportMetrics::from_physical(size, ScaleFactor::default());
        let transform =
            Affine2d::scale(scale, scale).then(Affine2d::translate(-bounds.x, -bounds.y));
        let mut primitives = vec![Primitive::PushTransform(transform)];
        if let Some(mut image) = bitmap {
            if let Primitive::Image { clip, .. } = &mut image {
                *clip = None;
            }
            primitives.push(image);
        } else {
            // Never duplicate an unbounded page to paint drag feedback.
            if scene.primitives.len() > 32_768 {
                return None;
            }
            primitives.extend_from_slice(&scene.primitives);
        }
        primitives.push(Primitive::PopTransform);
        let preview = Scene {
            viewport,
            primitives,
            controls: vec![],
            content_viewport: CssRect::new(0., 0., viewport.css.width, viewport.css.height),
            image_store: scene.image_store.clone(),
            canvas_images: scene.canvas_images.clone(),
            page_scroll_containers: Vec::new(),
            page_size: viewport.css,
        };
        let mut frame = vello_cpu::VelloCpuRenderer::new()
            .render_rgba(&preview)
            .ok()?;
        for px in frame.pixels.as_chunks_mut::<4>().0 {
            px[3] = (u16::from(px[3]) * 3 / 4) as u8;
        }
        let image = ImageResource {
            svg_source: None,
            width: size.width,
            height: size.height,
            rgba: frame.pixels.into(),
            has_alpha: true,
        };
        Some((CanvasImage::new(ImageHandle::for_canvas(), 1, image), scale))
    }
    pub fn paint(&self, scene: &mut Scene, at: CssPoint, feedback: DragFeedback) {
        if self.source != feedback.node {
            return;
        }
        let viewport = scene.content_viewport;
        if !viewport.contains(at) {
            return;
        }
        if let Some((image, scale)) = &self.snapshot {
            let (dx, dy) = feedback
                .hotspot
                .map_or((-14., -18.), |(x, y)| (x * scale, y * scale));
            let rect = CssRect::new(
                at.x - dx,
                at.y - dy,
                image.image.width as f32,
                image.image.height as f32,
            );
            if intersect_css_rect(rect, viewport).is_some() {
                scene.canvas_images.insert(image.handle, image.clone());
                scene.primitives.push(Primitive::Image {
                    rect,
                    handle: image.handle,
                    source_rect: None,
                    fit: ImageFit::Fill,
                    sampling: ImageSampling::Smooth,
                    clip: Some(viewport),
                    node: 0,
                    link: None,
                });
            }
        }
        let (label, color) = match feedback.operation {
            DragOperation::Copy => ("Copy", theme_color(crate::theme::NEON_CYAN)),
            DragOperation::Link => ("Link", theme_color(crate::theme::AMBER)),
            DragOperation::Move => ("Move", theme_color(crate::theme::PASTEL_GREEN)),
            DragOperation::None => ("No drop", theme_color(crate::theme::NEON_PINK)),
        };
        let rect = CssRect::new(
            (at.x + 12.)
                .min(viewport.x + viewport.width - 70.)
                .max(viewport.x),
            (at.y - 30.).max(viewport.y),
            68.,
            23.,
        );
        context_menu::fill(&mut scene.primitives, rect, theme_color(crate::theme::BG));
        context_menu::label(&mut scene.primitives, label, rect, 12., color, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn drag_image_captures_once_at_requested_hotspot_without_a_hit_region() {
        let base = url::Url::parse("https://example.com/").unwrap();
        let mut scene = headless::scene_for_html(
            "<section style='width:320px;height:128px;background:red'>value</section>",
            &base,
            CssSize::new(600., 400.),
        );
        let node = scene
            .page_element_hits_at(CssPoint::new(50., 50.))
            .first()
            .unwrap()
            .node;
        let preview = DragPreview::capture(&scene, node);
        let image = &preview.snapshot.as_ref().expect("snapshot").0.image;
        assert!(image.width <= 240 && image.height <= 160);
        let (pixels, remainder) = image.rgba.as_chunks::<4>();
        assert!(remainder.is_empty());
        assert!(pixels.contains(&[255, 0, 0, 191]));
        let point = CssPoint::new(250., 220.);
        let before = scene.page_element_hits_at(point);
        let feedback = DragFeedback {
            node,
            operation: DragOperation::Copy,
            hotspot: Some((4., 8.)),
        };
        preview.paint(&mut scene, point, feedback);
        let scale = preview.snapshot.as_ref().unwrap().1;
        assert!(
            scene
                .primitives
                .iter()
                .any(|cmd| matches!(cmd,Primitive::Image{rect,node:0,..}
            if rect.x==250.-4.*scale && rect.y==220.-8.*scale))
        );
        assert_eq!(before, scene.page_element_hits_at(point));
    }
}
