//! SVG 2 #hit-testing and #PointerEventsProp. Build one geometry document
//! per inline SVG viewport, in rendering order. Shape data remains local
//! to the paint item. Neither a mouse move nor an elementsFromPoint call
//! needs to reserialize a single shape or rasterize the image.

use super::*;
use crate::render::{CssRect, HitGeometry, PaintShape, hit_geometry::HitClip};
use std::sync::Arc;

pub(crate) struct Target {
    pub node: NodeId,
    pub rect: CssRect,
    pub geometry: Arc<HitGeometry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PointerEvents {
    None,
    Painted,
    Fill,
    Stroke,
    All,
    BoundingBox,
}

impl PointerEvents {
    pub(super) fn of(dom: &Dom, node: NodeId) -> Self {
        let value = dom.computed_value(node, "pointer-events");
        let value = value.as_deref().unwrap_or("auto").trim();
        let visible = || !dom.visibility_hidden(node);
        match value.to_ascii_lowercase().as_str() {
            "none" => Self::None,
            "bounding-box" => Self::BoundingBox,
            "fill" => Self::Fill,
            "stroke" => Self::Stroke,
            "all" => Self::All,
            "painted" => Self::Painted,
            _ if !visible() => Self::None,
            "visiblefill" => Self::Fill,
            "visiblestroke" => Self::Stroke,
            "visible" => Self::All,
            _ => Self::Painted,
        }
    }

    pub(super) fn force_fill(self) -> bool {
        matches!(self, Self::Fill | Self::All)
    }

    pub(super) fn force_stroke(self) -> bool {
        matches!(self, Self::Stroke | Self::All)
    }

    fn interactive(dom: &Dom, node: NodeId) -> Self {
        if dom.is_inert(node)
            || dom.computed_value(node, "interactivity").as_deref() == Some("inert")
        {
            return Self::None;
        }
        Self::of(dom, node)
    }
}

impl Dom {
    pub(crate) fn svg_hit_targets(&self, root: NodeId, object: CssRect) -> Vec<Target> {
        if object.width <= 0.
            || object.height <= 0.
            || self.is_inert(root)
            || !self.is_svg_element(root)
        {
            return Vec::new();
        }
        let zoom = self.effective_zoom(root);
        let size = (
            f64::from(object.width) / zoom,
            f64::from(object.height) / zoom,
        );
        let Some((markup, nodes)) = self.svg_geometry_document(root, Purpose::Hit, size) else {
            return Vec::new();
        };
        if nodes.is_empty() {
            return Vec::new();
        }
        let Some(tree) =
            crate::img::document_svg_geometry_tree(&markup, self.svg_geometry_fonts(root), true)
        else {
            return Vec::new();
        };
        let mut hits = Targets {
            dom: self,
            nodes: &nodes,
            world: Affine::translate((f64::from(object.x), f64::from(object.y)))
                * Affine::scale(zoom),
            targets: Vec::new(),
        };
        let root_transform = self.svg_view_box_transform(root, size);
        hits.group(tree.root(), root_transform, None, None);
        hits.targets
    }

    /// SVG 2 #Links. A link is sensitive only over its individual graphics.
    /// Do not follow an invalid nested link or a resource in a use shadow.
    pub(crate) fn svg_link(
        &self,
        mut node: NodeId,
        root: NodeId,
        base: &url::Url,
    ) -> Option<crate::doc::Link> {
        let mut active = None;
        while node != root {
            if self.tag_name(node) == Some("a")
                && let Some(raw) = self.svg_href(node)
            {
                active = Some((node, raw));
            }
            node = self.svg_parent(node)?;
        }
        let (node, href) = active?;
        let text = super::super::display_text(href);
        Some(if self.render_live() {
            crate::doc::Link::JsClick {
                node,
                href: text.into_owned(),
            }
        } else {
            crate::http::resolve(base, &text)
        })
    }
}

struct Targets<'a> {
    dom: &'a Dom,
    nodes: &'a [NodeId],
    world: Affine,
    targets: Vec<Target>,
}

type Clip = Option<Arc<HitClip>>;
type Paths = Vec<(BezPath, bool)>;

impl Targets<'_> {
    fn node(&self, value: &str) -> Option<NodeId> {
        let index = value.strip_prefix("hit")?.parse::<usize>().ok()?;
        self.nodes.get(index).copied()
    }

    fn add(&mut self, node: NodeId, paths: Paths, clip: Clip) {
        if let Some((rect, geometry)) = HitGeometry::build(paths, clip) {
            self.targets.push(Target {
                node,
                rect,
                geometry,
            });
        }
    }

    fn group(
        &mut self,
        group: &usvg::Group,
        transform: Affine,
        clip: Clip,
        instance: Option<NodeId>,
    ) {
        let transform = transform * to_affine(group.transform());
        if !transform.is_finite() || transform.determinant() == 0. {
            return;
        }
        let position = self.world * transform;
        let mut clip = clip;
        if let Some(path) = group.clip_path() {
            let geometry = clip_geometry(path, usvg::Transform::identity());
            clip = Some(HitClip::new(
                PaintShape::Geometry(Arc::new(geometry)),
                position,
                clip,
            ));
        }
        let owner = instance.or_else(|| self.node(group.id()));
        let mut instance = instance;
        if let Some(id) = owner
            && instance.is_none()
        {
            if self.dom.tag_name(id) == Some("use") {
                instance = Some(id);
            }
            if PointerEvents::interactive(self.dom, id) == PointerEvents::BoundingBox
                && self.dom.tag_name(id) != Some("a")
                && let Some(bounds) = group.bounding_box()
            {
                self.add(
                    id,
                    vec![(quad(position, to_rect(bounds)), false)],
                    clip.clone(),
                );
                if instance.is_some() {
                    return;
                }
            }
        }
        for node in group.children() {
            match node {
                usvg::Node::Group(g) => self.group(g, transform, clip.clone(), instance),
                usvg::Node::Path(path) => {
                    if let Some(id) = instance.or_else(|| self.node(path.id())) {
                        self.path(id, path, transform, clip.clone());
                    }
                }
                usvg::Node::Text(text) => {
                    if let Some(id) = instance.or_else(|| self.node(text.id())) {
                        self.text(id, text, position, clip.clone(), instance.is_some());
                    }
                }
                usvg::Node::Image(image) => {
                    if let Some(id) = instance
                        && PointerEvents::interactive(self.dom, id) != PointerEvents::None
                    {
                        self.add(
                            id,
                            vec![(quad(position, to_rect(image.bounding_box())), false)],
                            clip.clone(),
                        );
                    }
                }
            }
        }
    }

    fn path(&mut self, id: NodeId, path: &usvg::Path, transform: Affine, clip: Clip) {
        let events = PointerEvents::interactive(self.dom, id);
        if events == PointerEvents::None {
            return;
        }
        let position = self.world * transform;
        if events == PointerEvents::BoundingBox
            || matches!(self.dom.tag_name(id), Some("image" | "foreignObject"))
        {
            if let Some(bounds) = path.bounding_box() {
                self.add(id, vec![(quad(position, to_rect(bounds)), false)], clip);
            }
            return;
        }
        let fill =
            events.force_fill() || (events == PointerEvents::Painted && path.fill().is_some());
        let stroke =
            (events.force_stroke() || events == PointerEvents::Painted) && path.stroke().is_some();
        if !fill && !stroke {
            return;
        }
        let data = self.dom.svg_path_data(id, path, Affine::IDENTITY, stroke);
        let mut paths = Vec::new();
        if fill {
            paths.push((position * implicitly_closed(&data.path), data.even_odd));
        }
        if let Some(stroke) = data.stroke {
            // SVG 2 #non-scaling-stroke. Transform the centerline into
            // the outer SVG viewport before stroking in that space.
            let non_scaling = self.dom.computed_value(id, "vector-effect").as_deref()
                == Some("non-scaling-stroke");
            let (path, matrix) = if non_scaling {
                (transform * data.path, self.world)
            } else {
                (data.path, position)
            };
            let outline = kurbo::stroke(path.iter(), &stroke, &kurbo::StrokeOpts::default(), 0.01);
            paths.push((matrix * outline, false));
        }
        self.add(id, paths, clip);
    }

    fn text(&mut self, id: NodeId, text: &usvg::Text, matrix: Affine, clip: Clip, instance: bool) {
        if PointerEvents::interactive(self.dom, id) == PointerEvents::BoundingBox {
            self.add(
                id,
                vec![(quad(matrix, to_rect(text.bounding_box())), false)],
                clip.clone(),
            );
        }
        for span in text.layouted() {
            let owner = if instance {
                id
            } else {
                span.source_element
                    .as_deref()
                    .and_then(|name| self.node(name))
                    .unwrap_or(id)
            };
            let mode = PointerEvents::interactive(self.dom, owner);
            if mode == PointerEvents::None
                || (mode == PointerEvents::Painted && span.fill.is_none() && span.stroke.is_none())
            {
                continue;
            }
            let cells = span
                .positioned_clusters
                .iter()
                .map(|cluster| {
                    let [x, y, w, h] = cluster.glyph_cell.map(f64::from);
                    (
                        quad(
                            matrix * to_affine(cluster.transform),
                            Rect::new(x, y, x + w, y + h),
                        ),
                        false,
                    )
                })
                .collect();
            self.add(owner, cells, clip.clone());
        }
    }
}

fn quad(matrix: Affine, rect: Rect) -> BezPath {
    matrix * rect.to_path(0.01)
}
