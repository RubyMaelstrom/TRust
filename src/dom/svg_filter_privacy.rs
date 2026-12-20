//! Filter Effects 1 #tainted-filter-primitives, Selectors 4 #visited,
//! and HTML #security-with-canvas-elements. The drawing bitmap must not
//! become a way to observe link history or cross-origin image pixels.
//!
//! Ordinary selector matching treats every link as unvisited. Compare
//! the potential visited color in an isolated copy of the matching view.
//! No history is read and no hypothetical matches enter the DOM caches.

use super::*;
use crate::render::PaintColor;

impl Dom {
    fn link_color_winner(&self, id: NodeId, link: NodeId, property: &str) -> Option<String> {
        let index = self.style_index();
        let scope = self.tree_scope(id);
        let rules = index.scopes.get(&scope)?;
        let buckets = index.buckets.get(&scope)?;
        let mut view = self.style_view();
        view.hypothetical_visited = Some(link);
        let mut matched = Vec::new();
        view.match_rules(
            id,
            buckets,
            |ri| &rules[ri as usize].selector,
            self.shadow_hosts.get(&scope).copied(),
            ClassMemo::Document(&self.class_cache),
            |_| true,
            &mut Vec::new(),
            &mut matched,
        );
        if index.has_container_queries {
            matched.retain(|&ri| {
                let rule = &rules[ri as usize];
                rule_pseudo(rule).is_some()
                    || rule.containers.iter().all(|q| q.matches(self, id, false))
            });
        }
        if *self.matched_rules(id) == matched {
            return self.cascaded(id, property);
        }
        let slotted = self.slotted_rules(&index, id);
        let parts = self.part_rules(&index, id);
        let winners = view.cascade_winners(
            id,
            CascadeSources {
                purpose: super::CascadePurpose::Normal,
                depth: view.tree_depth(scope),
                rules,
                matched: &matched,
                slotted: &slotted,
                parts: &parts,
                host_rules: self
                    .shadow_root(id)
                    .and_then(|root| index.scopes.get(&root))
                    .map(Vec::as_slice),
                revert_layer: index.has_revert_layer,
            },
            &|node| self.document_base(node),
        );
        winners
            .elem
            .get(property)
            .map(|v| v.resolve(|_| false).to_owned())
    }

    /// This also covers relative colors and color-mix() using currentColor.
    /// Compare resolved color values, so spelling differences and overridden
    /// :visited declarations do not disable readback.
    pub(super) fn svg_filter_color_sensitive(&self, node: NodeId, property: &str) -> bool {
        let color = |value: Option<String>| {
            let value = value
                .map(|s| self.resolve_vars_owned(node, s))
                .unwrap_or_else(|| {
                    if property == "lighting-color" {
                        "white".into()
                    } else {
                        "black".into()
                    }
                });
            if value.to_ascii_lowercase().contains("currentcolor")
                && super::replace_css_current_color(&value, "#000") != value
            {
                return None;
            }
            Some(
                PaintColor::parse_css(&value).unwrap_or(if property == "lighting-color" {
                    PaintColor::Rgba(255, 255, 255, 255)
                } else {
                    PaintColor::Rgba(0, 0, 0, 255)
                }),
            )
        };
        let ordinary = color(self.svg_property(node, property, false));
        if ordinary.is_none() {
            return true;
        }
        let view = self.style_view();
        let mut current = self.nodes[node].parent;
        while let Some(link) = current {
            if self
                .tag_name(link)
                .is_some_and(|tag| view.is_hyperlink(link, tag))
            {
                let other = self.svg_property_with(node, property, false, |id| {
                    self.link_color_winner(id, link, property)
                });
                return ordinary != color(other);
            }
            current = self.nodes[link].parent;
        }
        false
    }

    /// Standard filter inputs are sensitive for displacement and timing.
    /// For canvas readback SourceGraphic is the user's own drawing. Check
    /// the SVG primitives that introduce *additional* protected sources.
    pub(super) fn canvas_filter_sensitive(&self, mut filter: NodeId, document: NodeId) -> bool {
        let base = self
            .properties
            .document_bases
            .get(&document)
            .or(self.doc_url.as_ref());
        let mut seen = Vec::new();
        loop {
            if seen.contains(&filter) {
                return false;
            }
            if seen.len() >= 32 {
                return true;
            }
            seen.push(filter);
            let mut primitives = false;
            for (index, child) in self.child_iter(filter).enumerate() {
                if index >= svg_resources::MAX_FILTER_CHILDREN {
                    return true;
                }
                if self.namespace_uri(child) != Some("http://www.w3.org/2000/svg") {
                    continue;
                }
                let Some(name) = self.tag_name(child) else {
                    continue;
                };
                if name.starts_with("fe") {
                    primitives = true;
                }
                let protected = match name {
                    "feFlood" | "feDropShadow" => {
                        self.svg_filter_color_sensitive(child, "flood-color")
                    }
                    "feSpecularLighting" | "feDiffuseLighting" => {
                        self.svg_filter_color_sensitive(child, "lighting-color")
                    }
                    "feImage" => self.attr(child, "href").is_some_and(|href| {
                        if href.trim_start().starts_with('#') {
                            return true;
                        }
                        if self.attr(child, "crossorigin").is_some() {
                            return false;
                        }
                        let resolved = base
                            .and_then(|u| u.join(href).ok())
                            .or_else(|| url::Url::parse(href).ok());
                        resolved.is_some_and(|u| {
                            u.scheme() != "data"
                                && base.is_none_or(|doc| doc.origin() != u.origin())
                        })
                    }),
                    _ => false,
                };
                if protected {
                    return true;
                }
            }
            if primitives {
                return false;
            }
            let Some(next) = self
                .attr(filter, "href")
                .and_then(|href| self.svg_resource_target(filter, href, base))
                .filter(|&next| self.tag_name(next) == Some("filter"))
            else {
                return false;
            };
            filter = next;
        }
    }
}
