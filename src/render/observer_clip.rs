//! CSS Masking 1 #clipping-paths and Intersection Observer
//! #calculate-intersection-rect-algo. Work in viewport coordinates,
//! independently of the device scale and raster antialiasing.

use super::{
    Affine2d, CssPoint, CssRect, PaintShape, shape_contains, shape_css_bounds, transformed_bounds,
};
use ::vello_cpu::kurbo::{Affine, Line, ParamCurve, ParamCurveExtrema, PathSeg, Point};

/// Bound the visible part of a rectangle. A rectangular clip uses the
/// axis-aligned fast path. For a curved outline, extrema can occur at a
/// corner of the subject, on a path segment or where it crosses an edge.
/// Bezier control points by themselves are not points on the outline.
pub(crate) fn observer_clip_bounds(
    shape: &PaintShape,
    transform: Affine2d,
    target: CssRect,
) -> Option<CssRect> {
    let clip = transformed_bounds(shape_css_bounds(shape)?, transform);
    let x0 = target.x.max(clip.x);
    let y0 = target.y.max(clip.y);
    let x1 = (target.x + target.width).min(clip.x + clip.width);
    let y1 = (target.y + target.height).min(clip.y + clip.height);
    if x0 > x1 || y0 > y1 || clip.width == 0. || clip.height == 0. {
        return None;
    }
    if matches!(shape, PaintShape::Rect(_)) && transform.0[1] == 0. && transform.0[2] == 0. {
        return Some(CssRect::new(x0, y0, x1 - x0, y1 - y0));
    }
    let inverse = transform.inverse()?;
    let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
    let edges = corners.map(|(x, y)| Point::new(f64::from(x), f64::from(y)));
    let [left, top, right, bottom] = [x0, y0, x1, y1].map(f64::from);
    let mut result: Option<::vello_cpu::kurbo::Rect> = None;
    let mut add = |point: Point| {
        if point.x >= left && point.x <= right && point.y >= top && point.y <= bottom {
            result = Some(match result {
                Some(bounds) => bounds.union_pt(point),
                None => ::vello_cpu::kurbo::Rect::from_points(point, point),
            });
        }
    };
    for (i, (x, y)) in corners.into_iter().enumerate() {
        if shape_contains(shape, inverse.map_point(CssPoint::new(x, y))) {
            add(edges[i]);
        }
    }
    let mut outline = super::vello_cpu::shape_path(shape);
    outline.apply_affine(Affine::new(transform.0.map(f64::from)));
    let mut visit = |seg: PathSeg| {
        add(seg.start());
        add(seg.end());
        for t in seg.extrema() {
            add(seg.eval(t));
        }
        for i in 0..4 {
            let line = Line::new(edges[i], edges[(i + 1) % 4]);
            for point in seg.intersect_line(line) {
                add(line.eval(point.line_t.clamp(0., 1.)));
            }
        }
    };
    // Filling closes open subpaths. Include those edges as well.
    let mut start = None;
    let mut last = None;
    for segment in outline.segments() {
        if last != Some(segment.start()) {
            if let (Some(a), Some(b)) = (last, start)
                && a != b
            {
                visit(PathSeg::Line(Line::new(a, b)));
            }
            start = Some(segment.start());
        }
        visit(segment);
        last = Some(segment.end());
    }
    if let (Some(a), Some(b)) = (last, start)
        && a != b
    {
        visit(PathSeg::Line(Line::new(a, b)));
    }
    result.map(|r| {
        CssRect::new(
            r.x0 as f32,
            r.y0 as f32,
            r.width() as f32,
            r.height() as f32,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::PathElement;
    #[test]
    fn observer_clip_uses_curve_extrema_and_transformed_edge_intersections() {
        let point = CssPoint::new;
        let path = PaintShape::Path(vec![
            PathElement::MoveTo(point(0., 0.)),
            PathElement::QuadTo(point(50., 100.), point(100., 0.)),
            PathElement::Close,
        ]);
        let m = Affine2d::translate(10., 15.).then(Affine2d::scale(2., 1.));
        assert_eq!(
            observer_clip_bounds(&path, m, CssRect::new(0., 0., 300., 200.)),
            Some(CssRect::new(10., 15., 200., 50.))
        );
        assert_eq!(
            observer_clip_bounds(&path, m, CssRect::new(10., 40., 5., 5.)),
            None
        );
        let part = observer_clip_bounds(&path, m, CssRect::new(10., 52.5, 200., 75.)).unwrap();
        assert!(
            (part.x - 60.).abs() < 1e-4
                && (part.width - 100.).abs() < 1e-4
                && (part.height - 12.5).abs() < 1e-4,
            "{part:?}"
        );
    }
}
