//! HTML #find-in-page and #interaction-with-details-and-hidden=until-found.
//! Use logical text for deferred subtrees and measured pieces for laid
//! content. Searching never opens a disclosure or makes a DOM mutation.
//! Only choosing a result sends a node to its browsing context.

use super::{
    GraphicalLayout,
    flow::{Frag, FragKind},
};
use crate::dom::{Dom, NodeId};
use rustc_hash::FxHashMap;
use std::sync::Arc;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FindContent(Option<Arc<SkippedText>>);

#[derive(Debug, PartialEq, Eq)]
struct SkippedText {
    order: Arc<[NodeId]>,
    lines: Vec<Line>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Line {
    folded: String,
    // Byte offsets refer to the case-folded string, even when one
    // character becomes several during conversion.
    starts: Vec<(usize, NodeId)>,
}

impl Line {
    fn finish(&mut self, out: &mut Vec<Self>) {
        if !self.starts.is_empty() {
            out.push(std::mem::take(self));
        }
    }
    fn push(&mut self, node: NodeId, text: &str, space: bool) {
        if space && !self.folded.is_empty() && !self.folded.ends_with(' ') {
            self.folded.push(' ');
        }
        if self.starts.last().is_none_or(|&(_, id)| id != node) {
            self.starts.push((self.folded.len(), node));
        }
        self.folded
            .extend(text.chars().flat_map(char::to_lowercase));
    }
}

impl FindContent {
    pub(crate) fn capture(dom: &Dom, layout: &GraphicalLayout) -> Self {
        let Some(cache) = &layout.paint_cache else {
            return Self::default();
        };
        if !dom.may_have_content_visibility() {
            return Self::default();
        }
        let order = dom.flat_document_order();
        if !order.iter().any(|&id| {
            dom.hidden_until_found(id)
                || (dom.tag_name(id) == Some("details") && dom.attr(id, "open").is_none())
        }) {
            return Self::default();
        }
        let mut lines = Vec::new();
        let mut previous = None;
        for fragment in std::iter::once(&cache.root)
            .chain(&cache.fixed)
            .chain(cache.top_layer.iter().map(|top| &top.fragment))
        {
            visit(fragment, dom, &mut previous, &mut lines);
        }
        Self((!lines.is_empty()).then(|| Arc::new(SkippedText { order, lines })))
    }

    /// Merge only when there are hits in skipped text. When none match,
    /// preserve the frontend's native order for pinned and scrolling areas.
    pub fn merge<T>(
        &self,
        query: &str,
        visible: &mut Vec<T>,
        source: impl Fn(&T) -> NodeId,
        mut reveal: impl FnMut(NodeId) -> T,
    ) {
        let Some(data) = &self.0 else { return };
        if query.is_empty() {
            return;
        }
        let query = query.to_lowercase();
        let before = visible.len();
        for line in &data.lines {
            for (byte, _) in line.folded.match_indices(&query) {
                let span = line.starts.partition_point(|&(start, _)| start <= byte);
                visible.push(reveal(line.starts[span - 1].1));
            }
        }
        if before == visible.len() || visible.len() < 2 {
            return;
        }
        // Do not retain a per-node hash table on the rendered page. Only
        // matching nodes need ranks, including text in projected slots.
        let mut rank: FxHashMap<NodeId, usize> = visible
            .iter()
            .map(|item| (source(item), usize::MAX))
            .collect();
        for (position, id) in data.order.iter().enumerate() {
            if let Some(r) = rank.get_mut(id) {
                *r = position;
            }
        }
        visible.sort_by_key(|item| rank[&source(item)]);
    }
}

fn visit(frag: &Frag, dom: &Dom, previous: &mut Option<(NodeId, bool)>, out: &mut Vec<Line>) {
    if frag.paint.skips_contents
        && frag.node != super::NO_NODE
        && frag.paint.pseudo.is_none()
        && dom.hidden_until_found(frag.node)
        && dom.defer_hidden_contents()
        && dom.hides_contents(frag.node)
    {
        let mut line = Line::default();
        super::rendered_text::find_text(dom, frag.node, |node, text| {
            for (i, part) in text.split(['\n', '\t']).enumerate() {
                if i > 0 {
                    line.finish(out);
                }
                if !part.is_empty() {
                    line.push(node, part, false);
                }
            }
        });
        line.finish(out);
        return;
    }
    if let FragKind::Line(line) = &frag.kind {
        let mut text = Line::default();
        for piece in line.laid_pieces() {
            let Some(span) = piece.sources.first() else {
                if !piece.item.text.is_empty() && !piece.item.text.trim().is_empty() {
                    text.finish(out);
                }
                continue;
            };
            let id = span.node;
            let eligible = match *previous {
                Some((node, eligible)) if node == id => eligible,
                _ => {
                    let eligible = dom.revealable_find_text(id);
                    *previous = Some((id, eligible));
                    eligible
                }
            };
            if !eligible {
                text.finish(out);
                continue;
            }
            let run = piece.item.text.as_str();
            let mut start = 0;
            let mut node = id;
            for source in &piece.sources[1..] {
                let end = source.start as usize;
                if source.node != node && end > start && run.is_char_boundary(end) {
                    text.push(node, &run[start..end], start == 0 && piece.space_before);
                    start = end;
                    node = source.node;
                }
            }
            if start < run.len() {
                text.push(node, &run[start..], start == 0 && piece.space_before);
            }
        }
        text.finish(out);
    }
    for child in &frag.children {
        visit(child, dom, previous, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn find_in_deferred_rows_uses_text_sources_without_opening_either_table() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html><style>
                [hidden=until-found] { display:block; position:absolute; width:0; height:0 }
            </style><table><tr hidden=until-found id=outer><td>
            <table><tr hidden=until-found id=inner><td>
            <div><span>Needle</span>   <b>point</b></div><p>Next</p>
            <div hidden>Needle</div><div inert>Needle</div>
            <div style="content-visibility:hidden">Needle</div>
            </td></tr></table></td></tr></table>"#,
        );
        let base = url::Url::parse("https://find.test/").unwrap();
        dom.set_render_clickables(Default::default(), true);
        let page = crate::http::render_arena(
            &dom,
            &base,
            super::super::Viewport::new(800., 600.),
            1.,
            None,
            &Default::default(),
        );
        assert!(
            !page
                .layout
                .boxes
                .contains_key(&dom.get_by_id("inner").unwrap())
        );
        for (query, expected) in [("needle", 1), ("needle point", 1), ("pointNext", 0)] {
            let mut matches = Vec::new();
            page.find_content
                .merge(query, &mut matches, |&id| id, |id| id);
            assert_eq!(matches.len(), expected, "{query} {:?}", page.find_content);
            if let Some(&node) = matches.first() {
                assert_eq!(dom.text_content(node), "Needle");
                assert!(dom.revealable_find_text(node));
            }
        }
        for id in ["outer", "inner"] {
            assert!(dom.hidden_until_found(dom.get_by_id(id).unwrap()));
        }
    }

    #[test]
    fn find_in_page_keeps_skipped_matches_in_order_and_ignores_non_searchable_content() {
        let mut dom = Dom::parse_document(
            r#"<!doctype html>
        <div id=first>needle</div>
        <div hidden=until-found><span>one</span><b>NEEDLE</b></div>
        <div id=mid>needle</div>
        <details><summary>Caption</summary>needle needle</details>
        <div hidden>needle</div>
        <div style="content-visibility:hidden"><div hidden=until-found>needle</div></div>
        <div hidden=until-found inert>needle</div>
        <div hidden=until-found><div style="display:none">needle</div></div>
        <div hidden=until-found><div style="visibility:hidden">needle</div></div>
        <div id=last>needle</div>"#,
        );
        let base = url::Url::parse("https://find.test/").unwrap();
        dom.set_doc_url(Some(base.clone()));
        let page = crate::http::render_arena(
            &dom,
            &base,
            super::super::Viewport {
                width: 800.,
                height: 600.,
            },
            1.,
            None,
            &Default::default(),
        );
        let content = FindContent::capture(&dom, &page.layout);
        let mut matches = vec!["first", "mid", "last"]
            .into_iter()
            .map(|name| (dom.get_by_id(name).unwrap(), false))
            .collect();
        content.merge("needle", &mut matches, |m| m.0, |id| (id, true));
        assert_eq!(
            matches.iter().map(|m| m.1).collect::<Vec<_>>(),
            [false, true, false, true, true, false],
            "{content:?}"
        );
        for &(node, hidden) in &matches {
            assert_eq!(dom.inside_hidden_contents(node), hidden);
        }
        let mut across = vec![];
        content.merge("oneNEEDLE", &mut across, |&id| id, |id| id);
        assert_eq!(across.len(), 1, "{content:?}");
        assert_eq!(dom.text_content(across[0]), "one");
    }
}
