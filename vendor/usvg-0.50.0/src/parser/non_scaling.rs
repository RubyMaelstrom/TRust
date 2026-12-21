// SVG 2 painting.html#non-scaling-stroke.
//
// Resolve this only for a raster tree and only after paint servers have
// been mapped through the original object's bounding box. Geometry clients
// need the original centerline, stroke metrics and path identity.
use crate::{Fill, FillRule, Group, Node, PaintOrder, Path, Stroke, StrokeWidth, Transform};
use std::sync::Arc;

// Do not let a short input with a very small dash interval retain millions
// of curve segments. The budget is shared by the whole document, including
// repeated instantiations of a single definition.
const OUTLINE_POINTS: usize = 1 << 20;

pub(super) fn resolve(group: &mut Group) {
    let mut remaining = OUTLINE_POINTS;
    visit(group, &mut remaining);
}

fn visit(group: &mut Group, remaining: &mut usize) -> bool {
    let mut changed = false;
    for node in &mut group.children {
        match node {
            Node::Group(child) => changed |= visit(child, remaining),
            #[cfg(feature = "text")]
            Node::Text(text) => changed |= visit(&mut text.flattened, remaining),
            Node::Path(path) if path.stroke.as_ref().is_some_and(|s| s.non_scaling) => {
                changed = true;
                path.bounding_boxes.take();
                let stroke = path.stroke.as_mut().unwrap();
                stroke.non_scaling = false;
                if let Some(scale) = similarity(path.abs_transform) {
                    // Uniform scales and rotations keep circles circular.
                    // Preserve the native stroke (including hairlines).
                    if !rescale(stroke, scale) {
                        path.stroke = None;
                    }
                    continue;
                }
                let stroke = path.stroke.take().unwrap();
                let Some(data) = outline(path, &stroke, remaining) else {
                    // A singular inverse or exhausted budget cannot erase
                    // an independently paintable fill or the next shape.
                    continue;
                };
                let mut outline = Path::new(
                    Box::default(),
                    path.visible,
                    Some(Fill {
                        paint: stroke.paint,
                        opacity: stroke.opacity,
                        rule: FillRule::NonZero,
                        context_element: stroke.context_element,
                    }),
                    None,
                    PaintOrder::FillAndStroke,
                    path.rendering_mode,
                    Arc::new(data),
                    path.abs_transform,
                );
                outline.id = std::mem::take(&mut path.id);
                if path.fill.is_none() {
                    **path = outline;
                    continue;
                }
                // Keep the two paints in one node at the original place
                // among the markers and siblings. Parent opacity, clips
                // and masks still apply to their combined result.
                let mut pair = Group::empty();
                pair.abs_transform = path.abs_transform;
                pair.id = std::mem::take(&mut outline.id).into();
                let stroke_first = path.paint_order == PaintOrder::StrokeAndFill;
                let stroke = Node::Path(Box::new(outline));
                let first = std::mem::replace(node, Node::Group(Box::new(pair)));
                if let Node::Group(pair) = node {
                    pair.children = if stroke_first {
                        vec![stroke, first]
                    } else {
                        vec![first, stroke]
                    };
                }
            }
            _ => {}
        }
    }
    if changed {
        group.bounding_boxes.take();
    }
    changed
}

// A linear map is a similarity exactly when its columns are orthogonal
// and equally long. Include reflections and avoid squaring in f32.
fn similarity(t: Transform) -> Option<f32> {
    let [a, b, c, d] = [t.sx, t.ky, t.kx, t.sy].map(f64::from);
    let length2 = a * a + b * b;
    if length2 > 0.0 && length2 == c * c + d * d && a * c + b * d == 0.0 {
        Some(length2.sqrt() as f32)
    } else {
        None
    }
}

fn rescale(stroke: &mut Stroke, scale: f32) -> bool {
    if scale == 1.0 {
        return true;
    }
    let Some(width) = StrokeWidth::new(stroke.width.get() / scale) else {
        return false;
    };
    stroke.width = width;
    if let Some(intervals) = &mut stroke.dasharray {
        for interval in intervals {
            *interval /= scale;
        }
        stroke.dashoffset /= scale;
    }
    true
}

fn outline(path: &Path, stroke: &Stroke, remaining: &mut usize) -> Option<tiny_skia_path::Path> {
    let transform = path.abs_transform;
    let inverse = transform.invert()?;
    let mut charge = |count: usize| {
        *remaining = remaining.saturating_sub(count);
        (*remaining != 0).then_some(())
    };
    charge(path.data.points().len())?;
    let mut center = (*path.data).clone().transform(transform)?;
    let mut pen = stroke.to_tiny_skia();
    if let Some(dash) = pen.dash.take() {
        // The control polygon bounds the arc length. Include a return
        // segment per subpath for closed contours.
        let intervals = stroke.dasharray.as_ref()?;
        let period = intervals.iter().map(|v| f64::from(*v)).sum::<f64>();
        let upper = center
            .points()
            .windows(2)
            .map(|w| {
                let x = f64::from(w[1].x) - f64::from(w[0].x);
                let y = f64::from(w[1].y) - f64::from(w[0].y);
                x.abs() + y.abs()
            })
            .sum::<f64>()
            * 2.0;
        charge((upper / period * intervals.len() as f64).ceil() as usize)?;
        center = center.dash(&dash, 1.0)?;
        charge(center.points().len())?;
    }
    let result = center.stroke(&pen, 1.0)?;
    charge(result.points().len())?;
    result.transform(inverse)
}
