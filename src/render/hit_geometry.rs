//! Shape-sensitive pointer regions. These are semantic data only. Even a
//! fully transparent path can receive pointer events (SVG 2 #PointerEventsProp).
//! Clip-stack sharing keeps a group with a long clip and many children linear.
//! The same prepared geometry serves the retained index and the composed scene.

use super::{CssPoint, CssRect, PaintShape, shape_contains};
use ::vello_cpu::kurbo::{Affine, BezPath, ParamCurveNearest, PathEl, Point, Shape};
use std::sync::Arc;

#[derive(Debug, PartialEq)]
pub(crate) struct HitClip {
    shape: PaintShape,
    inverse: Affine,
    parent: Option<Arc<Self>>,
}

impl HitClip {
    pub(crate) fn new(
        shape: PaintShape,
        transform: Affine,
        parent: Option<Arc<Self>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            shape,
            inverse: transform.inverse(),
            parent,
        })
    }
}

/// A union of filled contours, intersected with the enclosing clips.
/// The paths and the region's enclosing rectangle use the same local
/// coordinates as the image, before scrolling and CSS transforms.
#[derive(Debug, PartialEq)]
pub struct HitGeometry {
    paths: Box<[(BezPath, bool)]>,
    clip: Option<Arc<HitClip>>,
}

impl HitGeometry {
    pub(crate) fn build(
        paths: Vec<(BezPath, bool)>,
        clip: Option<Arc<HitClip>>,
    ) -> Option<(CssRect, Arc<Self>)> {
        let bounds = paths
            .iter()
            .filter(|(p, _)| !p.is_empty())
            .map(|(p, _)| p.bounding_box())
            .reduce(|a, b| a.union(b))?;
        let rect = CssRect::new(
            bounds.x0 as f32,
            bounds.y0 as f32,
            bounds.width() as f32,
            bounds.height() as f32,
        );
        if !(rect.width > 0. && rect.height > 0.)
            || ![rect.x, rect.y, rect.width, rect.height]
                .into_iter()
                .all(f32::is_finite)
        {
            return None;
        }
        Some((
            rect,
            Arc::new(Self {
                paths: paths.into_boxed_slice(),
                clip,
            }),
        ))
    }

    pub(super) fn contains(&self, p: CssPoint) -> bool {
        let point = Point::new(f64::from(p.x), f64::from(p.y));
        let mut link = self.clip.as_deref();
        while let Some(clip) = link {
            let local = clip.inverse * point;
            if !shape_contains(&clip.shape, CssPoint::new(local.x as f32, local.y as f32)) {
                return false;
            }
            link = clip.parent.as_deref();
        }
        self.paths.iter().any(|(path, even_odd)| {
            let winding = path.winding(point);
            (if *even_odd {
                winding % 2 != 0
            } else {
                winding != 0
            }) || on_path(path, point)
        })
    }

    pub(super) fn retained_bytes(&self) -> usize {
        let mut bytes = size_of::<Self>() + size_of_val(self.paths.as_ref());
        for (path, _) in &self.paths {
            bytes = bytes.saturating_add(size_of_val(path.elements()));
        }
        let mut link = self.clip.as_deref();
        while let Some(clip) = link {
            bytes = bytes.saturating_add(size_of::<HitClip>() + clip.shape.retained_bytes());
            link = clip.parent.as_deref();
        }
        bytes
    }
}

/// SVG 2 #__svg__SVGGeometryElement__isPointInFill includes the boundary,
/// even on the right and bottom edges of an axis-aligned rectangle.
pub(crate) fn on_path(path: &BezPath, point: Point) -> bool {
    const TOLERANCE: f64 = 1e-6;
    let tolerance = TOLERANCE * TOLERANCE;
    path.segments()
        .any(|segment| segment.nearest(point, TOLERANCE).distance_sq <= tolerance)
        || path.elements().iter().any(|element| {
            matches!(element, PathEl::MoveTo(start) if start.distance_squared(point) <= tolerance)
        })
}
