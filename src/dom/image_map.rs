//! HTML #image-map-processing-model and #rules-for-parsing-a-hash-name-reference
//! (WHATWG HTML c4aab9ee4477). The index is built only for a document that
//! actually paints a mapped image. Keep geometry relative to the image: a
//! single map can serve several images of different sizes and positions.

use super::{Arc, Dom, FxHashMap, FxHashSet, NodeId};
use crate::core::CssPoint;
use crate::render::{CornerRadii, CssRect, PaintShape};

#[derive(Default)]
pub(super) struct Maps {
    names: FxHashMap<NodeId, FxHashMap<String, NodeId>>,
    areas: FxHashMap<NodeId, Arc<[Area]>>,
}

impl Maps {
    fn new(dom: &Dom) -> Self {
        let mut maps = Maps::default();
        for &id in dom.composed_document_order().iter() {
            if dom.tag_name(id) != Some("map") || !dom.is_html_element(id) {
                continue;
            }
            let names = maps.names.entry(dom.tree_scope(id)).or_default();
            for attr in ["name", "id"] {
                if let Some(name) = dom.attr(id, attr).filter(|s| !s.is_empty()) {
                    names.entry(name.to_owned()).or_insert(id);
                }
            }
        }
        maps
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.names.capacity() * size_of::<(NodeId, FxHashMap<String, NodeId>)>()
            + self
                .names
                .values()
                .map(|names| {
                    names.capacity() * size_of::<(String, NodeId)>()
                        + names.keys().map(String::capacity).sum::<usize>()
                })
                .sum::<usize>()
            + self.areas.capacity() * size_of::<(NodeId, Arc<[Area]>)>()
            + self
                .areas
                .values()
                .map(|areas| {
                    size_of_val(areas.as_ref())
                        + areas
                            .iter()
                            .map(|a| match &a.shape {
                                Shape::Polygon(p) => size_of_val(p.as_ref()),
                                _ => 0,
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}

impl Dom {
    pub(crate) fn image_map_areas(&self, image: NodeId) -> Option<Arc<[Area]>> {
        if self.tag_name(image) != Some("img") || !self.is_html_element(image) {
            return None;
        }
        let (_, name) = self.attr(image, "usemap")?.split_once('#')?;
        if name.is_empty() {
            return None;
        }
        let scope = self.tree_scope(image);
        let stale = self
            .document_orders
            .borrow()
            .image_maps
            .as_ref()
            .is_none_or(|(epoch, _)| *epoch != self.epoch);
        if stale {
            let maps = Maps::new(self);
            self.document_orders.borrow_mut().image_maps = Some((self.epoch, Box::new(maps)));
        }
        let mut orders = self.document_orders.borrow_mut();
        let maps = &mut orders.image_maps.as_mut()?.1;
        let map = *maps.names.get(&scope)?.get(name)?;
        Some(
            maps.areas
                .entry(map)
                .or_insert_with(|| {
                    self.descendants(map)
                        .filter(|&node| {
                            self.tag_name(node) == Some("area") && self.is_html_element(node)
                        })
                        .map(|node| Area {
                            node,
                            shape: Shape::parse(
                                self.attr(node, "shape").unwrap_or(""),
                                self.attr(node, "coords").unwrap_or(""),
                            ),
                        })
                        .collect()
                })
                .clone(),
        )
    }

    /// The text alternative algorithm is independent of the shape's
    /// validity. Suppress only unlabelled duplicates of a named destination.
    pub(crate) fn image_map_links(&self, image: NodeId) -> Vec<NodeId> {
        let Some(areas) = self.image_map_areas(image) else {
            return Vec::new();
        };
        let named = |n| self.attr(n, "alt").is_some_and(|text| !text.is_empty());
        let labelled: FxHashSet<_> = areas
            .iter()
            .filter(|a| named(a.node))
            .filter_map(|a| self.attr(a.node, "href"))
            .collect();
        areas
            .iter()
            .map(|a| a.node)
            .filter(|&n| {
                self.attr(n, "href")
                    .is_some_and(|href| named(n) || !labelled.contains(href))
            })
            .collect()
    }

    pub(crate) fn image_map_link(&self, node: NodeId, base: &url::Url) -> Option<crate::doc::Link> {
        let href = self.attr(node, "href")?;
        Some(if self.render_live() {
            crate::doc::Link::JsClick {
                node,
                href: crate::dom::display_text(href).into_owned(),
            }
        } else {
            crate::http::resolve(base, &crate::dom::display_text(href))
        })
    }
}

pub(crate) struct Area {
    pub node: NodeId,
    shape: Shape,
}

#[derive(Debug, PartialEq)]
enum Shape {
    Empty,
    Default,
    Rect(f32, f32, f32, f32),
    Circle(f32, f32, f32),
    Polygon(Box<[CssPoint]>),
}

// HTML #rules-for-parsing-a-list-of-floating-point-numbers. In particular,
// delimiters exclude vertical tab and only the prefix of each token matters.
// Parsing stops as soon as the shape has enough coordinates.
fn numbers(coords: &str) -> impl Iterator<Item = f32> + '_ {
    coords
        .split(['\t', '\n', '\x0c', '\r', ' ', ',', ';'])
        .filter(|s| !s.is_empty())
        .map(|s| {
            let s = s.trim_start_matches(|c: char| !c.is_ascii_digit() && !matches!(c, '.' | '-'));
            // The renderer uses f32. Keep sums and polygon cross products finite
            // even when given coordinates far outside any representable viewport.
            crate::input::parse_number(s)
                .unwrap_or(0.)
                .clamp(-1e18, 1e18) as f32
        })
}

impl Shape {
    fn parse(shape: &str, coords: &str) -> Self {
        let mut it = numbers(coords);
        if shape.eq_ignore_ascii_case("default") {
            return Self::Default;
        }
        if shape.eq_ignore_ascii_case("poly") || shape.eq_ignore_ascii_case("polygon") {
            let points: Box<[_]> =
                std::iter::from_fn(|| Some(CssPoint::new(it.next()?, it.next()?))).collect();
            return if points.len() >= 3 {
                Self::Polygon(points)
            } else {
                Self::Empty
            };
        }
        let (Some(x), Some(y), Some(z)) = (it.next(), it.next(), it.next()) else {
            return Self::Empty;
        };
        if shape.eq_ignore_ascii_case("circ") || shape.eq_ignore_ascii_case("circle") {
            return if z > 0. {
                Self::Circle(x, y, z)
            } else {
                Self::Empty
            };
        }
        let Some(w) = it.next() else {
            return Self::Empty;
        };
        Self::Rect(x.min(z), y.min(w), x.max(z), y.max(w))
    }
}

impl Area {
    /// Bounds in displayed CSS pixels, clipped to this image's content box.
    /// Intrinsic bitmap dimensions and density descriptors play no part.
    pub(crate) fn bounds(&self, image: CssRect) -> Option<CssRect> {
        let (x0, y0, x1, y1) = match &self.shape {
            Shape::Empty => return None,
            Shape::Default => (0., 0., image.width, image.height),
            Shape::Rect(x, y, r, b) => (*x, *y, *r, *b),
            Shape::Circle(x, y, r) => (x - r, y - r, x + r, y + r),
            Shape::Polygon(points) => {
                let p = points[0];
                points
                    .iter()
                    .skip(1)
                    .fold((p.x, p.y, p.x, p.y), |(l, t, r, b), p| {
                        (l.min(p.x), t.min(p.y), r.max(p.x), b.max(p.y))
                    })
            }
        };
        let (left, top) = (x0.max(0.), y0.max(0.));
        let (right, bottom) = (x1.min(image.width), y1.min(image.height));
        (right > left && bottom > top)
            .then(|| CssRect::new(image.x + left, image.y + top, right - left, bottom - top))
    }

    /// The same narrow-phase geometry used by scene and indexed hit tests.
    pub(crate) fn clip(&self, image: CssRect) -> Option<PaintShape> {
        match &self.shape {
            Shape::Circle(x, y, r) => Some(PaintShape::RoundedRect {
                rect: CssRect::new(image.x + x - r, image.y + y - r, 2. * r, 2. * r),
                radii: CornerRadii {
                    corners: [(*r, *r); 4],
                },
            }),
            Shape::Polygon(points) => Some(PaintShape::Polygon {
                points: points
                    .iter()
                    .map(|p| CssPoint::new(image.x + p.x, image.y + p.y))
                    .collect(),
                evenodd: true,
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_map_parses_coordinates_and_shared_text_alternatives() {
        assert_eq!(
            Shape::parse("bogus", " ;'10px; 5%,2.5, .1e1 more"),
            Shape::Rect(2.5, 1., 10., 5.)
        );
        assert_eq!(Shape::parse("rect", "0\x0b0,5,9"), Shape::Empty);
        assert_eq!(Shape::parse("CiRc", "20,40,-5"), Shape::Empty);
        assert_eq!(
            Shape::parse("circle", "bad,0,4,7"),
            Shape::Circle(0., 0., 4.)
        );
        assert!(matches!(Shape::parse("POLYGON","0 0 20 0 1 9 1"),Shape::Polygon(p) if p.len()==3));
        let mut dom = Dom::parse_document(
            r##"<img id=i usemap="path#Map"><img id=j usemap="#Map"><img id=k usemap="#map">
        <map id=Map><area id=a href=x><span><area id=b alt=Good href=x></span>
          <area id=c alt=Dead><area id=d href=y></map><map name=Map><area id=e href=f></map>"##,
        );
        let id = |s| dom.get_by_id(s).unwrap();
        let (i, j, k, b, d, e) = (id("i"), id("j"), id("k"), id("b"), id("d"), id("e"));
        let first = dom.image_map_areas(i).unwrap();
        assert!(Arc::ptr_eq(&first, &dom.image_map_areas(j).unwrap()));
        assert!(dom.image_map_areas(k).is_none());
        assert_eq!(dom.image_map_links(i), [b, d]);
        dom.set_attr(id("Map"), "id", "map");
        assert_eq!(dom.image_map_links(i), [e]);
        assert_eq!(dom.image_map_links(k), [b, d]);
        dom.set_attr(b, "coords", "0 0 32 32");
        let areas = dom.image_map_areas(k).unwrap();
        assert_eq!(
            areas[1].bounds(CssRect::new(15., 12., 20., 20.)),
            Some(CssRect::new(15., 12., 20., 20.))
        );
    }
}
