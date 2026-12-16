//! Persistent CSS formatting subtrees (CSS Display 3 #box-tree).
//!
//! A hit shares immutable children, not a deep copy or an old DOM. Parent
//! reconstruction still performs anonymous-box generation and itemization.
//! The builder's input/output list state is explicit: a
//! sibling's counter mutation may change this subtree without restyling it.

use super::tree::{Atom, AtomKind, BoxNode, Built, Content, Inline, SharedBox};
use crate::dom::NodeId;
use rustc_hash::FxHashMap;
use std::mem::size_of;

const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 8192;

mod ownership;

struct Entry {
    before: Vec<(i64, i64)>,
    after: Vec<(i64, i64)>,
    built: Built,
    bytes: usize,
    payload: ownership::Payload,
}

/// Cache entries and their transitive shared allocations are accounted once.
/// This bounds requested cache storage, not allocator/RSS or other owners.
#[derive(Default)]
pub(crate) struct BoxTreeCache {
    entries: FxHashMap<NodeId, Entry>,
    bytes: usize,
    ownership: ownership::Ownership,
    recency: super::cache_order::Recency,
    pub(super) hits: usize,
    pub(super) builds: usize,
}

impl BoxTreeCache {
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.ownership.clear();
        self.recency.clear();
        self.bytes = 0;
    }

    pub(crate) fn invalidate(&mut self, node: NodeId) {
        self.recency.remove(node);
        if let Some(entry) = self.entries.remove(&node) {
            self.bytes -= entry.bytes;
            self.ownership.release(entry.payload);
        }
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.bytes
            + self.ownership.retained_bytes()
            + self.entries.capacity() * size_of::<(NodeId, Entry)>()
            + self.recency.retained_bytes()
    }

    pub(super) fn get(
        &mut self,
        node: NodeId,
        lists: &[(i64, i64)],
    ) -> Option<(Built, Vec<(i64, i64)>)> {
        let entry = self.entries.get_mut(&node)?;
        if entry.before != lists {
            return None;
        }
        self.recency.touch(node);
        self.hits += 1;
        Some((entry.built.clone(), entry.after.clone()))
    }

    pub(super) fn insert(
        &mut self,
        node: NodeId,
        before: Vec<(i64, i64)>,
        after: &[(i64, i64)],
        built: &Built,
    ) {
        self.builds += 1;
        self.invalidate(node);
        let after = after.to_vec();
        let built = built.clone();
        let previous_bytes = self.ownership.retained_bytes();
        let payload = self.ownership.retain(&built);
        let bytes =
            payload.bytes + (before.capacity() + after.capacity()) * size_of::<(i64, i64)>();
        // One oversized addition must not flush every unrelated cache entry.
        // Reject based on actual newly retained storage, not duplicated
        // descendant size or an arbitrary fraction of the cache budget.
        if bytes + self.ownership.retained_bytes() - previous_bytes > MAX_BYTES {
            self.ownership.release(payload);
            self.ownership.compact();
            return;
        }
        self.entries.insert(
            node,
            Entry {
                before,
                after,
                built,
                bytes,
                payload,
            },
        );
        self.bytes += bytes;
        self.recency.touch(node);
        while self.retained_bytes() > MAX_BYTES || self.entries.len() > MAX_ENTRIES {
            let Some(oldest) = self.recency.oldest() else {
                break;
            };
            self.invalidate(oldest);
        }
    }
}

fn atom_bytes(atom: &Atom) -> usize {
    match &atom.kind {
        AtomKind::Img { url, alt, .. } => url.as_ref().map_or(0, String::capacity) + alt.capacity(),
        AtomKind::GeneratedImage { url } => url.capacity(),
        AtomKind::Control { .. } | AtomKind::Media { .. } | AtomKind::Gauge => 0,
    }
}

fn inline_bytes(inline: &Inline, child: &mut dyn FnMut(&SharedBox) -> usize) -> usize {
    match inline {
        Inline::Text(t, _) => t.capacity(),
        Inline::Box { style, kids, .. } => {
            size_of::<super::style::BoxStyle>()
                + 4 * size_of::<usize>()
                + super::memo::box_style_bytes(style)
                + kids.len() * size_of::<Inline>()
                + kids
                    .iter()
                    .map(|kid| inline_bytes(kid, child))
                    .sum::<usize>()
        }
        Inline::Atom(atom) => atom_bytes(atom),
        Inline::OutOfFlow(b) | Inline::Float(b) | Inline::AtomBox(b) => child(b),
        Inline::Br(_) | Inline::Opportunity => 0,
    }
}

fn boxes_bytes(
    boxes: &[SharedBox],
    capacity: usize,
    child: &mut dyn FnMut(&SharedBox) -> usize,
) -> usize {
    capacity * size_of::<SharedBox>() + boxes.iter().map(child).sum::<usize>()
}

/// Requested storage of a box subtree, every shared descendant counted.
#[cfg(test)]
pub(super) fn box_bytes(b: &BoxNode) -> usize {
    box_bytes_with(b, &mut |child| box_bytes(child))
}

/// `box_bytes` with each shared descendant box measured by `child`, so a
/// caller can reuse the totals of unchanged shared subtrees.
pub(super) fn box_bytes_with(b: &BoxNode, child: &mut dyn FnMut(&SharedBox) -> usize) -> usize {
    size_of::<BoxNode>()
        + 2 * size_of::<usize>()
        + super::memo::box_style_bytes(&b.style)
        + b.marker.as_ref().map_or(0, String::capacity)
        + b.marker_image.as_ref().map_or(0, String::capacity)
        + b.legend.as_ref().map_or(0, &mut *child)
        + b.oof.capacity() * std::mem::size_of::<(usize, SharedBox)>()
        + b.oof.iter().map(|(_, b)| child(b)).sum::<usize>()
        + match &b.content {
            Content::Blocks(bs)
            | Content::RubyColumn(bs)
            | Content::Flex(bs)
            | Content::Grid(bs) => boxes_bytes(bs, bs.capacity(), child),
            Content::Inlines(is) => {
                is.capacity() * size_of::<Inline>()
                    + is.iter().map(|i| inline_bytes(i, child)).sum::<usize>()
            }
            Content::Math(m) => {
                size_of::<super::math::MathBox>()
                    + boxes_bytes(&m.children, m.children.capacity(), child)
            }
            Content::Atomic(a) => atom_bytes(a),
            Content::Table(t) => {
                size_of::<super::tree::TableBox>()
                    + boxes_bytes(&t.top_captions, t.top_captions.capacity(), child)
                    + boxes_bytes(&t.bottom_captions, t.bottom_captions.capacity(), child)
                    + t.col_specs.capacity() * size_of::<Option<super::tree::ColSpec>>()
                    + t.cells.capacity() * size_of::<super::tree::TableCell>()
                    + t.cells.iter().map(|c| child(&c.b)).sum::<usize>()
                    + t.collapsed.as_ref().map_or(0, |c| c.retained_bytes())
            }
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::Dom;
    use crate::layout2::{
        ControlMap, ImageSizes, LayoutWork, TerminalViewport, Viewport, adapt_terminal,
        measure_retained_layout, paint_retained_layout,
    };
    use std::sync::Arc;
    use url::Url;

    fn measure(dom: &Dom) -> crate::layout2::RetainedMeasurement {
        measure_retained_layout(
            dom,
            &Url::parse("https://example.com/").unwrap(),
            Viewport::new(720., 480.),
            &[],
            &ControlMap::new(),
            &ImageSizes::new(),
        )
    }

    #[test]
    fn measured_terminal_metadata_preserves_full_adapter_output() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let dom = Dom::parse_document(
            r#"<style>
            #hidden { display:none } #contents { display:contents }
            #scroll { overflow:auto; width:160px; height:40px }
            #fixed { position:fixed; top:120px }
            </style><div id=hidden><button>hidden</button><span>hidden</span></div>
            <main id=contents><a id=anchor href='/next'>A link with wrapped text</a>
            <div id=scroll><p>one</p><p>two</p><p>three</p></div>
            <div contenteditable=true>editable <b>text</b></div></main>
            <div id=fixed>fixed</div>"#,
        );
        let base = Url::parse("https://example.com/").unwrap();
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let images = ImageSizes::new();
        let measured = measure_retained_layout(
            &dom,
            &base,
            Viewport::new(720., 480.),
            &forms,
            &controls,
            &images,
        );
        let optimized = paint_retained_layout(
            &dom,
            &base,
            &controls,
            &images,
            measured.fragments.unwrap(),
            measured.boxes,
            measured.tracks,
            true,
        );
        let mut full = optimized.clone();
        let native = paint_retained_layout(
            &dom,
            &base,
            &controls,
            &images,
            optimized.paint_cache.as_ref().unwrap().fragments.clone(),
            optimized.boxes.clone(),
            optimized.grid_tracks.clone(),
            false,
        );
        let mut expected_native = optimized.clone();
        expected_native.paint_cache.as_mut().unwrap().terminal = None;
        assert!(
            native.presentation_eq(&expected_native),
            "native-only painting must preserve all graphics, geometry, and hit-test metadata"
        );
        full.paint_cache.as_mut().unwrap().terminal = Some(
            crate::layout2::terminal::TerminalPaintModel::from_dom(&dom, &base, &controls),
        );
        let viewport = TerminalViewport::new(90, 30, 8., 16.);
        let optimized = adapt_terminal(&optimized, viewport, &Default::default());
        let full = adapt_terminal(&full, viewport, &Default::default());
        assert_eq!(optimized.rows, full.rows);
        assert_eq!(optimized.anchor_rows, full.anchor_rows);
        assert_eq!(optimized.fixed, full.fixed);
        assert_eq!(optimized.regions, full.regions);
    }

    fn equivalent_to_cold(dom: &mut Dom) -> LayoutWork {
        let base = Url::parse("https://example.com/").unwrap();
        let images = ImageSizes::new();
        let warm = measure(dom);
        let work = warm.work;
        let paint = paint_retained_layout(
            dom,
            &base,
            &Default::default(),
            &images,
            warm.fragments.unwrap(),
            warm.boxes.clone(),
            warm.tracks.clone(),
            true,
        );
        dom.force_cold_style_layout_for_test();
        let cold = measure(dom);
        assert_eq!(cold.work.tree_hits, 0);
        assert_eq!(cold.work.item_hits, 0);
        assert_eq!(warm.boxes, cold.boxes, "box geometry");
        assert_eq!(warm.tracks, cold.tracks, "grid tracks");
        assert_eq!(
            warm.scrolling_areas, cold.scrolling_areas,
            "scrolling extents"
        );
        let cold_paint = paint_retained_layout(
            dom,
            &base,
            &Default::default(),
            &images,
            cold.fragments.unwrap(),
            cold.boxes,
            cold.tracks,
            true,
        );
        assert!(
            paint.presentation_eq(&cold_paint),
            "paint / hit-test payload"
        );
        let terminal = TerminalViewport::new(90, 30, 8., 16.);
        assert_eq!(
            adapt_terminal(&paint, terminal, &Default::default()).rows,
            adapt_terminal(&cold_paint, terminal, &Default::default()).rows
        );
        dom.layout_cache.borrow_mut().cold = false;
        work
    }

    fn block(dom: &Dom, name: &str) -> Arc<BoxNode> {
        match &dom.box_tree_cache.borrow().entries[&dom.get_by_id(name).unwrap()].built {
            Built::Block(b) => b.clone(),
            _ => panic!("{name} must generate a block"),
        }
    }

    const HTML: &str = r#"<style>
      body {margin:0} main {display:grid;grid-template-columns:1fr 1fr;gap:9px}
      section {border:2px solid black;padding:5%;min-width:0}
      article {display:flex;gap:3px;flex-wrap:wrap}
      .wide {font-size:25px;padding:9px;color:blue}
    </style><main><section id=changing><article id=list><b id=first>first</b><i id=second>second</i></article><aside id=emptiness>empty state</aside></section>
    <section id=stable><article><a href=/next>linked text</a><span>another item</span></article></section></main>"#;

    #[test]
    fn state_and_relational_mutations_retain_independent_formatting_subtrees() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        for count in [16, 256] {
            let mut dom = Dom::parse_document(&format!(
                "<style>body{{margin:0}} input:checked + nav{{height:80px}}\
                 header:has(input:checked) nav{{padding:5px}} article{{display:flow-root}}\
                 </style><header><input id=check type=checkbox><nav>menu</nav></header>\
                 <main id=stable>{}</main>",
                "<article>independent text</article>".repeat(count)
            ));
            let check = dom.get_by_id("check").unwrap();
            for state in [true, false, true] {
                measure(&dom);
                let stable = block(&dom, "stable");
                if state {
                    dom.set_attr(check, "checked", "");
                } else {
                    dom.remove_attr(check, "checked");
                }
                let measured = measure(&dom);
                assert!(Arc::ptr_eq(&stable, &block(&dom, "stable")));
                assert!(
                    measured.work.tree_builds <= 8,
                    "unrelated tree size {count}: {:?}",
                    measured.work
                );
                equivalent_to_cold(&mut dom);
            }
        }
    }

    #[test]
    fn local_class_changes_retain_layout_despite_unrelated_sibling_selectors() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = Dom::parse_document(&format!(
            "{HTML}<style>.some-other-class + section{{height:91px}} .local{{height:40px}} .local.open{{height:80px}}</style>"
        ));
        let changing = dom.get_by_id("changing").unwrap();
        for class in ["local", "local open", "local"] {
            measure(&dom);
            let stable = block(&dom, "stable");
            dom.set_attr(changing, "class", class);
            measure(&dom);
            assert!(Arc::ptr_eq(&stable, &block(&dom, "stable")));
            equivalent_to_cold(&mut dom);
        }
    }

    #[test]
    fn transition_frames_reuse_independent_subtrees_and_match_cold_layout() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = Dom::parse_document(HTML);
        let changing = dom.get_by_id("changing").unwrap();
        dom.set_attr(changing, "style", "height:40px;transition:height 1s linear");
        dom.update_css_transitions(0.);
        dom.set_attr(
            changing,
            "style",
            "height:140px;transition:height 1s linear",
        );
        dom.update_css_transitions(1.);
        for time in [1.25, 1.5, 2.] {
            measure(&dom);
            let stable = block(&dom, "stable");
            dom.update_css_transitions(time);
            measure(&dom);
            assert!(Arc::ptr_eq(&stable, &block(&dom, "stable")));
            equivalent_to_cold(&mut dom);
        }
    }

    #[test]
    fn immutable_subtrees_survive_local_attributes_and_child_list_edits() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = Dom::parse_document(HTML);
        let list = dom.get_by_id("list").unwrap();
        for op in 0..6 {
            measure(&dom);
            let stable = block(&dom, "stable");
            let old_root = Arc::downgrade(&block(&dom, "changing"));
            match op {
                0 => dom.set_attr(list, "class", "wide"),
                1 => dom.remove_attr(list, "class"),
                2 => {
                    let new = dom.create_element("strong");
                    dom.append_text(new, "new item");
                    dom.append(list, new);
                }
                3 => dom.detach(dom.get_by_id("second").unwrap()),
                4 => dom.set_text(
                    dom.get_by_id("first").unwrap(),
                    "much longer first child wrapping now",
                ),
                5 => dom.set_attr(list, "style", "display:block;width:100px"),
                _ => unreachable!(),
            }
            // Cache retirement now batches writes until the next style/layout
            // observation. Verify ownership after that invalidation boundary.
            dom.flush_style_invalidations();
            assert!(
                old_root.upgrade().is_none(),
                "invalidated ancestor must not retain an old tree"
            );
            measure(&dom);
            assert!(
                Arc::ptr_eq(&stable, &block(&dom, "stable")),
                "must share, not deep-clone, the independent subtree"
            );
            let work = equivalent_to_cold(&mut dom);
            assert!(work.tree_hits > 0);
        }
    }

    #[test]
    fn structural_selectors_anonymous_boxes_and_reparenting_match_cold() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        for selector in [
            "#list > :nth-child(2n) {padding:7px}",
            "#list > b + i {font-size:22px}",
            "#list:empty + aside {height:65px}",
            "main:has(#list > strong) #stable {font-size:27px}",
            "#list > :nth-child(2 of :not(.skip)) {border:9px solid blue}",
        ] {
            let html = format!("{HTML}<style>{selector}</style>");
            let mut dom = Dom::parse_document(&html);
            let list = dom.get_by_id("list").unwrap();
            let first = dom.get_by_id("first").unwrap();
            for op in 0..7 {
                measure(&dom);
                match op {
                    0 => {
                        let e = dom.create_element("strong");
                        dom.append_text(e, "inserted");
                        dom.insert_before(list, e, Some(first));
                    }
                    1 => dom.set_attr(list, "style", "display:block"),
                    2 => dom.set_attr(first, "style", "display:block"),
                    3 => dom.set_attr(list, "style", "display:contents"),
                    4 => dom.append(dom.get_by_id("stable").unwrap(), first),
                    5 => dom.set_attr(list, "style", "display:none"),
                    6 => dom.replace_all_children(list, Vec::new()),
                    _ => unreachable!(),
                }
                equivalent_to_cold(&mut dom);
            }
        }
    }

    #[test]
    fn reused_list_subtrees_transfer_counter_state_in_tree_order() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = Dom::parse_document(
            r#"<style>li {display:list-item} main{display:flex} aside{width:100px}</style>
          <main><ol id=list start=3><li id=a>alpha</li><li id=b>beta<ol reversed><li>nested</li><li>nested two</li></ol></li><li id=c value=20>gamma</li><li id=d>delta</li></ol>
          <aside id=stable>independent</aside></main>"#,
        );
        let list = dom.get_by_id("list").unwrap();
        for (name, attr, value) in [
            ("a", "value", "8"),
            ("a", "style", "display:none"),
            ("a", "style", "display:list-item"),
            ("list", "reversed", ""),
            ("list", "start", "30"),
            ("c", "value", "-3"),
        ] {
            measure(&dom);
            dom.set_attr(dom.get_by_id(name).unwrap(), attr, value);
            equivalent_to_cold(&mut dom);
        }
        measure(&dom);
        let new = dom.create_element("li");
        dom.append_text(new, "last");
        dom.append(list, new);
        equivalent_to_cold(&mut dom);
    }

    #[test]
    fn structural_edits_retain_layout_outside_changed_generated_values() {
        use crate::dom::{GeneratedContent, JournalDelta, PseudoEl};

        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = Dom::parse_document(
            r#"<style>
                body {counter-reset:note; quotes:'[' ']' '(' ')'}
                #editor.deep::before {content:no-open-quote}
                #container {container-type:inline-size; width:180px}
                li {counter-increment:note}
                @container (width >= 200px) { li {counter-increment:note 2} }
                li::before {content:counter(note) open-quote}
                li::after {content:close-quote}
            </style><main><div id=editor contenteditable>draft</div>
            <section id=container><ol id=list reversed start=3><li id=first>first</li>
            <li id=explicit value=8>explicit</li><li id=last>last</li></ol></section>
            <aside id=stable>independent</aside></main>"#,
        );
        let editor = dom.get_by_id("editor").unwrap();
        let first = dom.get_by_id("first").unwrap();
        let explicit = dom.get_by_id("explicit").unwrap();
        let last = dom.get_by_id("last").unwrap();
        let stable = dom.get_by_id("stable").unwrap();
        let opening = |dom: &Dom, id, text: &str| {
            assert_eq!(
                dom.pseudo_content_items(id, PseudoEl::Before),
                Some(vec![GeneratedContent::Text(text.into())])
            );
        };
        let marker = |dom: &Dom, id, number| {
            assert!(
                dom.css_list_marker(id, "decimal")
                    .starts_with(&format!("{number}."))
            );
        };
        measure(&dom);
        marker(&dom, first, 3);
        marker(&dom, explicit, 8);
        marker(&dom, last, 7);
        opening(&dom, first, "1[");

        let span = dom.create_element("span");
        dom.append(editor, span);
        assert!(equivalent_to_cold(&mut dom).tree_hits > 0);
        measure(&dom);
        dom.detach(span);
        assert!(equivalent_to_cold(&mut dom).tree_hits > 0);

        // An early content read must reconcile the preceding layout, too.
        measure(&dom);
        assert!(dom.box_tree_cache.borrow().entries.contains_key(&stable));
        let cursor = dom.paint_journal().cursor();
        dom.set_attr(editor, "class", "deep");
        opening(&dom, first, "1(");
        assert!(dom.box_tree_cache.borrow().entries.contains_key(&stable));
        let JournalDelta::Roots(roots) = dom.paint_journal().since(cursor) else {
            panic!("generated quote changes must journal their owning boxes");
        };
        assert!(roots.iter().any(|root| root.node == first));
        assert!(equivalent_to_cold(&mut dom).tree_hits > 0);

        measure(&dom);
        dom.set_attr(explicit, "value", "4");
        marker(&dom, last, 3);
        equivalent_to_cold(&mut dom);

        measure(&dom);
        dom.insert_before(dom.get_by_id("list").unwrap(), last, Some(first));
        marker(&dom, first, 2);
        equivalent_to_cold(&mut dom);

        measure(&dom);
        dom.set_attr(dom.get_by_id("container").unwrap(), "style", "width:220px");
        equivalent_to_cold(&mut dom);
        opening(&dom, first, "4(");

        // An automatically reversed list's new last item also renumbers
        // earlier items. Removing it again restores the previous markers.
        let list = dom.get_by_id("list").unwrap();
        dom.remove_attr(list, "start");
        dom.remove_attr(explicit, "value");
        measure(&dom);
        marker(&dom, first, 2);
        let added = dom.create_element("li");
        dom.append(list, added);
        marker(&dom, first, 3);
        assert!(equivalent_to_cold(&mut dom).tree_hits > 0);
        measure(&dom);
        dom.detach(added);
        marker(&dom, first, 2);
        assert!(equivalent_to_cold(&mut dom).tree_hits > 0);
    }

    #[test]
    fn referenced_svg_mutations_do_not_leave_shared_resources_stale() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = Dom::parse_document(
            r##"<svg style="display:none"><symbol id="shape" viewBox="0 0 20 20"><path id="path" d="M0 0H20V20Z"/><text id="text">old</text></symbol></svg>
          <main style="display:flex"><section><svg width="40" height="40"><use href="#shape"/></svg></section><section>other</section></main>"##,
        );
        for op in 0..3 {
            measure(&dom);
            match op {
                0 => dom.set_attr(dom.get_by_id("path").unwrap(), "d", "M0 0H10V10Z"),
                1 => dom.set_text(dom.get_by_id("text").unwrap(), "replacement"),
                2 => dom.detach(dom.get_by_id("path").unwrap()),
                _ => unreachable!(),
            }
            equivalent_to_cold(&mut dom);
        }
    }

    #[test]
    fn tree_cache_bounds_and_replacement_account_for_shared_ownership() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut cache = BoxTreeCache::default();
        let value = Built::Inline(Inline::Text(
            "x".repeat(16384),
            crate::layout2::tree::TextOrigin::NONE,
        ));
        for node in 0..5000 {
            cache.insert(node, vec![(node as i64, 1)], &[], &value);
            assert!(cache.entries.len() <= MAX_ENTRIES);
            assert!(cache.retained_bytes() <= MAX_BYTES);
        }
        assert!(cache.entries.len() < 5000);
        assert_eq!(
            cache.bytes,
            cache.entries.values().map(|e| e.bytes).sum::<usize>()
        );
        for _ in 0..1000 {
            cache.insert(4999, vec![], &[], &Built::Skip);
        }
        assert!(cache.retained_bytes() <= MAX_BYTES);
        cache.clear();
        assert_eq!(cache.bytes, 0);
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn disabled_selectors_keep_local_edits_local_but_expire_first_legend_state() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = Dom::parse_document(
            r#"<style>
              input:disabled + span {font-size:30px;color:red}
              input:enabled + span {font-size:12px;color:blue}
              a:any-link {padding:2px}
            </style><main><div id=changing>local</div><section id=stable>independent</section>
              <fieldset id=group disabled><legend id=first><input id=a><span>A</span></legend>
                <legend id=second><input id=b><span>B</span></legend></fieldset>
            </main>"#,
        );
        measure(&dom);
        let stable = block(&dom, "stable");
        let child = dom.create_element("span");
        dom.set_text(child, "new");
        dom.append(dom.get_by_id("changing").unwrap(), child);
        measure(&dom);
        assert!(Arc::ptr_eq(&stable, &block(&dom, "stable")));
        equivalent_to_cold(&mut dom);
        let first = dom.get_by_id("first").unwrap();
        let second = dom.get_by_id("second").unwrap();
        let group = dom.get_by_id("group").unwrap();
        for op in 0..3 {
            measure(&dom);
            match op {
                0 => dom.insert_before(group, second, Some(first)),
                1 => dom.detach(second),
                2 => dom.append(second, first),
                _ => unreachable!(),
            }
            equivalent_to_cold(&mut dom);
        }
    }

    #[test]
    fn picture_source_siblings_and_shadow_distribution_expire_affected_trees() {
        let _inputs = crate::layout2::stable_global_layout_inputs();
        let mut dom = Dom::parse_document(
            r#"<picture id=picture><source id=source srcset='a.png 1x'><img id=image width=80 height=40 src=fallback.png></picture>"#,
        );
        let image_source = |dom: &Dom| {
            let cache = dom.box_tree_cache.borrow();
            let Built::Inline(Inline::Atom(Atom {
                kind: AtomKind::Img { url, .. },
                ..
            })) = &cache.entries[&dom.get_by_id("image").unwrap()].built
            else {
                panic!("image atom")
            };
            url.clone().unwrap()
        };
        measure(&dom);
        assert_eq!(image_source(&dom), "https://example.com/a.png");
        dom.set_attr(dom.get_by_id("source").unwrap(), "srcset", "b.png 1x");
        measure(&dom);
        assert_eq!(image_source(&dom), "https://example.com/b.png");
        equivalent_to_cold(&mut dom);
        measure(&dom);
        let earlier = dom.create_element("source");
        dom.set_attr(earlier, "srcset", "first.png 1x");
        dom.insert_before(
            dom.get_by_id("picture").unwrap(),
            earlier,
            dom.get_by_id("source"),
        );
        measure(&dom);
        assert_eq!(image_source(&dom), "https://example.com/first.png");
        equivalent_to_cold(&mut dom);

        let mut dom =
            Dom::parse_document("<div id=host><span id=a slot=one>A</span><b id=b>B</b></div>");
        let host = dom.get_by_id("host").unwrap();
        let shadow = dom.attach_shadow(host);
        let slot = dom.create_element("slot");
        dom.set_attr(slot, "name", "one");
        dom.append(shadow, slot);
        for op in 0..3 {
            measure(&dom);
            match op {
                0 => dom.set_attr(dom.get_by_id("b").unwrap(), "slot", "one"),
                1 => dom.remove_attr(dom.get_by_id("a").unwrap(), "slot"),
                2 => dom.set_attr(slot, "name", "other"),
                _ => unreachable!(),
            }
            equivalent_to_cold(&mut dom);
        }
    }
}
