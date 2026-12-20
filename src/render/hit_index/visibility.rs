//! Intersection Observer #visibility / #calculate-effective-transformation-matrix.
//!
//! Compile an additional index only on demand for trackVisibility. A hit
//! region locates a principal box in CSS 2 Appendix E paint order. Only
//! actual ink later in that order can cover it, irrespective of pointer
//! eligibility. Reuse the retained property nodes, clips and per-space
//! median partitions so scrolling needs no repaint or raster readback.
//!
//! CSS Overflow 3 #ink-overflow: effects and glyphs can paint outside
//! layout boxes. Use conservative bounds, including shadows and filters.
//! If a clip shape or filter prevents proving a box clear, return false.

use super::*;
use rustc_hash::FxHashMap;

#[derive(Clone, Copy, Default)]
struct Effects {
    transparent: bool,
    altered: bool,
    spread: [f32; 4],
}

impl Effects {
    fn group(mut self, layer: &CompositingLayer) -> Self {
        self.transparent |= layer.opacity <= 0.;
        self.altered |=
            layer.opacity != 1. || !layer.filters.is_empty() || layer.backdrop.is_some();
        for filter in layer.filters.iter() {
            let (x, y, radius) = match filter {
                CssFilter::Blur(sigma) => (0., 0., 3. * sigma),
                CssFilter::DropShadow {
                    dx,
                    dy,
                    std_deviation,
                    ..
                } => (*dx, *dy, 3. * std_deviation),
                _ => continue,
            };
            // Filter Effects 1 #funcdef-filter-blur and drop-shadow().
            // The rasterizer truncates the Gaussian. Round outward.
            let r = radius.ceil();
            for (extent, delta) in self.spread.iter_mut().zip([r - y, r + x, r + y, r - x]) {
                *extent += delta.max(0.);
            }
        }
        self
    }
    fn expand(self, rect: CssRect) -> CssRect {
        let [t, r, b, l] = self.spread;
        CssRect::new(
            rect.x - l,
            rect.y - t,
            rect.width + l + r,
            rect.height + t + b,
        )
    }
}

struct Ink {
    owner: Option<usize>,
    clip: Option<usize>,
    rect: CssRect,
}
impl Bounded for Ink {
    fn bounds(&self) -> Bounds {
        Bounds::of(self.rect)
    }
}

#[derive(Clone, Copy)]
struct BoxMark {
    entry: usize,
    after: usize,
    altered: bool,
    previous: Option<usize>,
}

#[derive(Default)]
pub(super) struct Visibility {
    latest: FxHashMap<usize, usize>,
    boxes: Vec<BoxMark>,
    ink: Vec<Ink>,
    groups: Vec<Group>,
    effects: Effects,
    layers: Vec<Effects>,
}

impl Visibility {
    pub(super) fn mark(&mut self, node: usize, entry: usize) {
        let previous = self.latest.insert(node, self.boxes.len());
        self.boxes.push(BoxMark {
            entry,
            after: self.ink.len(),
            altered: self.effects.altered,
            previous,
        });
    }

    pub(super) fn record(&mut self, command: &Primitive, space: SpaceRef, clip: Option<usize>) {
        match command {
            Primitive::PushLayer(layer) => {
                self.layers.push(self.effects);
                self.effects = self.effects.group(layer);
                if self.effects.transparent {
                    return;
                }
                if let Some(backdrop) = &layer.backdrop
                    && let Some(rect) = shape_css_bounds(&backdrop.shape)
                {
                    self.push(None, rect, space, clip);
                }
                for filter in layer.filters.iter() {
                    if let CssFilter::Graph(graph) = filter {
                        self.push(None, graph.region, space, clip);
                    }
                }
                return;
            }
            Primitive::PopLayer => {
                self.effects = self.layers.pop().unwrap_or_default();
                return;
            }
            _ if self.effects.transparent => return,
            Primitive::Fill {
                brush: PaintBrush::Solid(PaintColor::Rgba(_, _, _, 0)),
                ..
            }
            | Primitive::Stroke {
                brush: PaintBrush::Solid(PaintColor::Rgba(_, _, _, 0)),
                ..
            }
            | Primitive::FillRect {
                color: PaintColor::Rgba(_, _, _, 0),
                ..
            }
            | Primitive::FillPolygon {
                color: PaintColor::Rgba(_, _, _, 0),
                ..
            }
            | Primitive::Shadow {
                color: PaintColor::Rgba(_, _, _, 0),
                ..
            } => return,
            _ => {}
        }
        let Some(mut rect) = leaf_command_bounds(command) else {
            return;
        };
        let owner = match command {
            Primitive::GlyphRun { node, shadows, .. } => {
                let glyphs = rect;
                for shadow in shadows {
                    if matches!(shadow.color, PaintColor::Rgba(_, _, _, 0)) {
                        continue;
                    }
                    rect = union_rect(
                        rect,
                        expand_rect(
                            glyphs.translate(shadow.offset.x, shadow.offset.y),
                            shadow.spread.abs() + 2. * shadow.blur_radius,
                        ),
                    );
                }
                Some(*node)
            }
            Primitive::Image { node, .. } => Some(*node),
            _ => None,
        };
        self.push(owner, rect, space, clip);
    }

    fn push(&mut self, owner: Option<usize>, rect: CssRect, space: SpaceRef, clip: Option<usize>) {
        let rect = transformed_bounds(self.effects.expand(rect), space.local);
        if rect.width <= 0. || rect.height <= 0. {
            return;
        }
        if self.groups.len() <= space.dynamic {
            self.groups.resize_with(space.dynamic + 1, Group::default);
        }
        self.groups[space.dynamic].entries.push(self.ink.len());
        self.ink.push(Ink { owner, clip, rect });
    }

    pub(super) fn finish(&mut self) {
        for group in &mut self.groups {
            group.build(&self.ink);
        }
    }

    pub(super) fn bytes(&self) -> usize {
        use std::mem::size_of;
        size_of::<Self>()
            + self.latest.capacity() * size_of::<(usize, usize)>()
            + self.boxes.capacity() * size_of::<BoxMark>()
            + self.layers.capacity() * size_of::<Effects>()
            + self.ink.capacity() * size_of::<Ink>()
            + self.groups.capacity() * size_of::<Group>()
            + self
                .groups
                .iter()
                .map(|g| {
                    g.entries.capacity() * size_of::<usize>()
                        + g.branches.capacity() * size_of::<Branch>()
                })
                .sum::<usize>()
    }
}

fn overlaps(bounds: Bounds, r: CssRect) -> bool {
    bounds.right > r.x
        && bounds.left < r.x + r.width
        && bounds.bottom > r.y
        && bounds.top < r.y + r.height
}

fn own_content(dom: &crate::dom::Dom, target: usize, mut owner: usize) -> bool {
    if !dom.is_valid(owner) {
        return false;
    }
    loop {
        if owner == target {
            return true;
        }
        let Some(parent) = dom.parent_flat(owner) else {
            return false;
        };
        owner = parent;
    }
}

impl PageHitIndex {
    fn visible_portion(&self, mut rect: CssRect, mut clip: Option<usize>) -> Option<CssRect> {
        while let Some(id) = clip {
            let node = &self.clips[id];
            let transform = self.world[node.space.dynamic].then(node.space.local);
            let bounds = shape_css_bounds(&node.shape)?;
            rect = intersect_css_rect(rect, transformed_bounds(bounds, transform))?;
            clip = node.parent;
        }
        Some(rect)
    }

    fn visible_motion(&self, mut id: usize, elapsed: f32) -> bool {
        while id > 0 {
            let space = &self.spaces[id];
            if let Motion::Animation(scope) = &space.motion
                && sample_css_animation_opacity(scope, elapsed).is_some_and(|opacity| opacity != 1.)
            {
                return false;
            }
            id = space.parent.dynamic;
        }
        true
    }

    /// Geometric occlusion is intentionally independent of event delivery.
    /// Never substitute a point sample for the entire visible rectangle.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn observer_visible(
        &mut self,
        dom: &crate::dom::Dom,
        page: &PagePaint,
        viewport: CssSize,
        scroll: CssPoint,
        elapsed: f32,
        target: usize,
        root: Option<usize>,
    ) -> bool {
        self.sample_spaces(page, viewport, scroll, elapsed);
        let Some(ref index) = self.visibility else {
            return false;
        };
        let matrix = |item: &Entry| self.world[item.space.dynamic].then(item.space.local);
        let root_inverse = if let Some(root) = root {
            let Some(&mark) = index.latest.get(&root) else {
                return false;
            };
            let Some(inv) = matrix(&self.entries[index.boxes[mark].entry]).inverse() else {
                return false;
            };
            inv
        } else {
            Affine2d::IDENTITY
        };
        let port = CssRect::new(0., 0., viewport.width, viewport.height);
        let mut current = index.latest.get(&target).copied();
        let mut any = false;
        let mut stack = Vec::new();
        while let Some(id) = current {
            let mark = index.boxes[id];
            let entry = &self.entries[mark.entry];
            current = mark.previous;
            if mark.altered || !self.visible_motion(entry.space.dynamic, elapsed) {
                return false;
            }
            let transform = matrix(entry);
            let [a, b, c, d, _, _] = root_inverse.then(transform).0;
            if a < 1. || a != d || b != 0. || c != 0. || !a.is_finite() {
                return false;
            }
            let Some(area) =
                intersect_css_rect(port, transformed_bounds(entry.region.rect, transform))
                    .and_then(|r| self.visible_portion(r, entry.clip))
            else {
                continue;
            };
            any = true;
            if mark.after >= index.ink.len() {
                continue;
            }
            for (dynamic, group) in index.groups.iter().enumerate() {
                if group.branches.is_empty() {
                    continue;
                }
                let world = self.world[dynamic];
                let Some(inv) = world.inverse() else {
                    continue;
                };
                let local = transformed_bounds(area, inv);
                stack.push(0);
                while let Some(i) = stack.pop() {
                    let branch = &group.branches[i];
                    if !overlaps(branch.bounds, local) {
                        continue;
                    }
                    if let Some((left, right)) = branch.children {
                        stack.extend([left, right]);
                        continue;
                    }
                    for &j in &group.entries[branch.start..branch.end] {
                        if j < mark.after {
                            continue;
                        }
                        let ink = &index.ink[j];
                        if !overlaps(ink.bounds(), local) {
                            continue;
                        }
                        let Some(r) = intersect_css_rect(area, transformed_bounds(ink.rect, world))
                        else {
                            continue;
                        };
                        if self.visible_portion(r, ink.clip).is_some()
                            && !ink
                                .owner
                                .is_some_and(|owner| own_content(dom, target, owner))
                        {
                            return false;
                        }
                    }
                }
            }
        }
        any
    }
}
