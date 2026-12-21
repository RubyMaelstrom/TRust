//! CSS Transforms 1 #svg-transform, #transform-origin-property and
//! #transform-box, Transforms 2 #ctm. SVG attributes retain the SVG
//! transform grammar. CSS declarations, transitions and animations use
//! the same parser and composition order as CSS layout.

use super::{Affine, BoundingBoxOptions, Dom, NodeId, parse_svg_transform};
use crate::layout2::{Units, transform::Transform, value::Vp};
use crate::render::CssRect;

#[derive(Default)]
pub(in crate::dom) struct ReferenceBoxes {
    // A group's box includes the transformed children. Bound recursive
    // references and share nested box work only within this calculation.
    depth: usize,
    entries: rustc_hash::FxHashMap<(NodeId, bool, [u64; 2]), Option<CssRect>>,
}

struct Measuring<'a>(&'a Dom);

impl Drop for Measuring<'_> {
    fn drop(&mut self) {
        let mut memo = self.0.svg_image_memo.borrow_mut();
        if let Some(boxes) = memo.references.as_mut() {
            boxes.depth -= 1;
            if boxes.depth == 0 {
                memo.references = None;
            }
        }
    }
}

fn matrix_text(matrix: Affine) -> String {
    let [a, b, c, d, e, f] = matrix.as_coeffs();
    format!("matrix({a},{b},{c},{d},{e},{f})")
}

impl Dom {
    fn svg_transform_bounds(&self, id: NodeId, outer: (f64, f64), stroke: bool) -> Option<CssRect> {
        let key = (id, stroke, [outer.0.to_bits(), outer.1.to_bits()]);
        {
            let mut memo = self.svg_image_memo.borrow_mut();
            let boxes = memo.references.get_or_insert_with(Default::default);
            if let Some(bounds) = boxes.entries.get(&key) {
                return *bounds;
            }
            if boxes.depth >= 16 || boxes.entries.len() >= 4096 {
                return None;
            }
            boxes.entries.insert(key, None);
            boxes.depth += 1;
        }
        let _scope = Measuring(self);
        let [x, y, w, h] = self.svg_bbox(
            id,
            BoundingBoxOptions {
                stroke,
                ..BoundingBoxOptions::OBJECT
            },
            outer,
        );
        let rect = CssRect::new(x as f32, y as f32, w as f32, h as f32);
        let result = [rect.x, rect.y, rect.width, rect.height]
            .into_iter()
            .all(f32::is_finite)
            .then_some(rect);
        if let Some(boxes) = self.svg_image_memo.borrow_mut().references.as_mut() {
            boxes.entries.insert(key, result);
        }
        result
    }

    fn svg_reference_box(
        &self,
        id: NodeId,
        outer: Option<(f64, f64)>,
        kind: Option<&str>,
    ) -> Option<CssRect> {
        let outer = outer.unwrap_or_else(|| {
            self.svg_outermost(id)
                .map_or((300., 150.), |svg| self.svg_initial_size(svg))
        });
        match kind.map(str::trim) {
            Some("content-box" | "fill-box") => self.svg_transform_bounds(id, outer, false),
            Some("border-box" | "stroke-box") => self.svg_transform_bounds(id, outer, true),
            _ => {
                let (w, h) = self
                    .svg_nearest_viewport(id)
                    .map_or(outer, |svg| self.svg_user_space_size(svg, outer));
                Some(CssRect::new(0., 0., w as f32, h as f32))
            }
        }
    }

    /// Return a replacement only when the SVG-only grammar cannot
    /// describe the effect directly. Plain transform attributes remain
    /// in their original spelling, including rotate(a cx cy).
    fn svg_css_matrix(&self, id: NodeId, outer: Option<(f64, f64)>) -> Option<Affine> {
        let tag = self.tag_name(id)?;
        if !matches!(
            tag,
            "g" | "a"
                | "svg"
                | "use"
                | "image"
                | "rect"
                | "circle"
                | "ellipse"
                | "line"
                | "path"
                | "polygon"
                | "polyline"
                | "text"
                | "foreignObject"
                | "clipPath"
                | "switch"
                | "pattern"
                | "linearGradient"
                | "radialGradient"
        ) {
            return None;
        }
        const PROPERTIES: [&str; 6] = [
            "transform",
            "transform-origin",
            "transform-box",
            "scale",
            "rotate",
            "translate",
        ];
        let maps = self.cascaded_maps(id);
        let active = !self.animations.supplies_no_values()
            || PROPERTIES
                .iter()
                .any(|p| self.transitions.affects_computation(p));
        if !active
            && !PROPERTIES.iter().any(|name| maps.elem.contains_key(*name))
            && self.attr(id, "transform-origin").is_none()
        {
            return None;
        }
        if !self.is_svg_element(id) || (tag == "a" && self.svg_text_root(id).is_some()) {
            return None;
        }
        let style = |name: &str| {
            if maps.elem.contains_key(name)
                || (active
                    && (self.animations.value(id, name).is_some()
                        || self.transitions.value(id, name).is_some()))
            {
                self.computed_value_resolved(id, name)
            } else {
                None
            }
        };
        let css = style("transform");
        let translate = style("translate");
        let rotate = style("rotate");
        let scale = style("scale");
        let attribute = match tag {
            "pattern" => "patternTransform",
            "linearGradient" | "radialGradient" => "gradientTransform",
            _ => "transform",
        };
        let origin = style("transform-origin")
            .or_else(|| self.attr(id, "transform-origin").map(str::to_string));
        let reference = style("transform-box");
        if css.is_none()
            && translate.is_none()
            && rotate.is_none()
            && scale.is_none()
            && origin.is_none()
            && reference.is_none()
        {
            return None;
        }
        let original = self
            .svg_animated_value(id, attribute)
            .or_else(|| self.attr(id, attribute))
            .and_then(parse_svg_transform);
        let motion = self
            .svg_supplemental_transform(id)
            .and_then(parse_svg_transform)
            .unwrap_or(Affine::IDENTITY);
        // A top-level SVG embedded in HTML has a CSS box. The layout
        // transform already includes its CSS properties. Only an unmapped
        // attribute and supplemental motion belong in the raster.
        if tag == "svg" && self.svg_parent(id).is_none() {
            return Some(if css.is_some() {
                motion
            } else {
                original.unwrap_or(Affine::IDENTITY) * motion
            });
        }
        let css = css.or_else(|| original.map(matrix_text));
        let (w, h) = self.viewport_px();
        let parsed = Transform::parse(
            |name| match name {
                "translate" => translate.clone(),
                "rotate" => rotate.clone(),
                "scale" => scale.clone(),
                "transform" => css.clone(),
                "transform-origin" => Some(origin.clone().unwrap_or_else(|| "0 0".to_owned())),
                "transform-box" => reference.clone(),
                _ => None,
            },
            Units::of(self, id),
            Vp { w, h },
        );
        let Some(parsed) = parsed else {
            return Some(motion);
        };
        let bounds = self.svg_reference_box(id, outer, reference.as_deref())?;
        let mapped = parsed.matrix_for_boxes(bounds, bounds);
        let result = Affine::new(mapped.0.map(f64::from)) * motion;
        result
            .as_coeffs()
            .iter()
            .all(|v| v.is_finite())
            .then_some(result)
    }

    pub(super) fn svg_element_transform(&self, id: NodeId, outer: (f64, f64)) -> Affine {
        self.svg_css_matrix(id, Some(outer))
            .or_else(|| {
                self.svg_motion_transform(id)
                    .as_deref()
                    .and_then(parse_svg_transform)
            })
            .or_else(|| {
                self.svg_animated_value(id, "transform")
                    .and_then(parse_svg_transform)
            })
            .or_else(|| self.attr(id, "transform").and_then(parse_svg_transform))
            .unwrap_or(Affine::IDENTITY)
    }
    /// The standalone rasterizer has no access to the document's style
    /// system or animation timeline. Bake the matrix once, after the
    /// author's declarations, with the origin already incorporated.
    pub(in crate::dom) fn svg_project_transform(
        &self,
        id: NodeId,
        outer: Option<(f64, f64)>,
        paint: &mut String,
    ) {
        if let Some(matrix) = self.svg_css_matrix(id, outer) {
            super::push_declaration(paint, "transform-origin", "0 0");
            super::push_declaration(paint, "transform", &matrix_text(matrix));
        }
    }
}
