//! CSS Ruby 1 #box-fixup, #ruby-pairing and #hiding. Generate anonymous
//! boxes only in the layout tree. Keep every TextOrigin so selection,
//! hit testing and glyph shaping continue to use the author's nodes.

use super::*;
use crate::layout2::NO_NODE;

fn box_node(node: NodeId, style: BoxStyle, content: Content) -> SharedBox {
    Arc::new(BoxNode {
        node,
        style,
        content,
        marker: None,
        marker_image: None,
        marker_inside: false,
        legend: None,
        oof: Vec::new(),
    })
}

fn plain_text(items: &[Inline], text: &mut String) -> bool {
    for i in items {
        match i {
            Inline::Text(t, _) => text.push_str(t),
            Inline::Box { kids, .. } if plain_text(kids, text) => {}
            Inline::Opportunity => {}
            _ => return false,
        }
    }
    true
}

fn same_text(a: &[Inline], b: &[Inline]) -> bool {
    let (mut left, mut right) = (String::new(), String::new());
    plain_text(a, &mut left) && plain_text(b, &mut right) && left == right
}

#[derive(Default)]
struct Segment {
    bases: Vec<Vec<Inline>>,
    levels: Vec<Vec<Vec<Inline>>>,
    run: Vec<Inline>,
}
impl Segment {
    fn base(&mut self) {
        if !self.run.is_empty() {
            self.bases.push(std::mem::take(&mut self.run));
        }
    }

    fn annotation(&mut self, item: Inline, container: bool) {
        self.base();
        if self.bases.is_empty() {
            self.bases.push(Vec::new());
        }
        if container
            || self
                .levels
                .last()
                .is_none_or(|l| l.len() >= self.bases.len())
        {
            self.levels.push(Vec::new());
        }
        self.levels.last_mut().unwrap().push(vec![item]);
    }
}

impl Builder<'_> {
    pub(super) fn ruby(&mut self, id: NodeId, block: bool) -> Built {
        let mut out = Vec::new();
        let mut segment = Segment::default();
        let mut spaces = Vec::new();
        for built in self.children(id) {
            let item = match built {
                Built::Inline(i) => i,
                // In-flow blocks are inlinified (CSS Display 3 #transformations).
                Built::Block(b) => Inline::AtomBox(b),
                _ => continue,
            };
            if matches!(&item,Inline::Text(t,_) if t.chars().all(is_collapsible_space)) {
                if !out.is_empty() || !segment.run.is_empty() || !segment.bases.is_empty() {
                    spaces.push(item);
                }
                continue;
            }
            let role = match &item {
                Inline::Box { node, .. } if *node != NO_NODE => self.dom.effective_display(*node),
                _ => None,
            };
            match role.as_deref() {
                Some("ruby-text" | "ruby-text-container") => {
                    spaces.clear();
                    segment.annotation(item, role.as_deref() == Some("ruby-text-container"));
                }
                _ => {
                    if !segment.levels.is_empty() {
                        self.finish_ruby(&mut out, std::mem::take(&mut segment), id);
                        out.append(&mut spaces);
                    }
                    if matches!(&item, Inline::OutOfFlow(_) | Inline::Float(_)) {
                        out.push(item);
                        continue;
                    }
                    segment.run.append(&mut spaces);
                    if matches!(role.as_deref(), Some("ruby-base" | "ruby-base-container")) {
                        segment.base();
                        segment.bases.push(vec![item]);
                    } else {
                        segment.run.push(item);
                    }
                }
            }
        }
        self.finish_ruby(&mut out, segment, id);
        let style = BoxStyle::of(self.dom, id, self.vp);
        let positioned = style.position.out_of_flow();
        let float = super::super::float::float_side(self.dom, id).is_some();
        if !positioned && !float && !block && !self.items_parent {
            return Built::Inline(Inline::Box {
                node: id,
                style: Arc::new(style),
                kids: out.into(),
            });
        }
        let b = box_node(id, style, Content::Inlines(out));
        if positioned {
            Built::Inline(Inline::OutOfFlow(b))
        } else if float {
            Built::Inline(Inline::Float(b))
        } else {
            Built::Block(b)
        }
    }

    fn finish_ruby(&self, out: &mut Vec<Inline>, mut segment: Segment, id: NodeId) {
        segment.base();
        if segment.levels.is_empty() {
            out.extend(segment.bases.into_iter().flatten());
            return;
        }
        // A single anonymous reading of an explicit container spans the
        // whole base level. 'merge' typesets adjacent readings together.
        let merge = self
            .dom
            .computed_value_resolved(id, "ruby-merge")
            .as_deref()
            == Some("merge");
        let spans=segment.levels.iter().any(|level| match level.as_slice(){
            [note] => matches!(note.as_slice(), [Inline::Box{node,..}] if self.dom.effective_display(*node).as_deref()==Some("ruby-text-container")),
            _=>false
        });
        if (spans || merge) && segment.bases.len() > 1 {
            segment.bases = vec![segment.bases.into_iter().flatten().collect()];
            for row in &mut segment.levels {
                *row = vec![std::mem::take(row).into_iter().flatten().collect()];
            }
        }
        let mut levels = segment
            .levels
            .into_iter()
            .map(Vec::into_iter)
            .collect::<Vec<_>>();
        for base in segment.bases {
            let mut readings = Vec::new();
            for row in &mut levels {
                let Some(note) = row.next() else { continue };
                if !merge && same_text(&base, &note)
                    || matches!(&note[..],
                    [Inline::Box{node,..}] if self.dom.computed_value_resolved(*node,"visibility").as_deref()==Some("collapse"))
                {
                    continue;
                }
                readings.push(note);
            }
            if readings.is_empty() {
                out.extend(base);
                continue;
            }
            let mut column = Vec::with_capacity(readings.len() + 1);
            column.push(self.ruby_level(base, false));
            column.extend(readings.into_iter().map(|r| self.ruby_level(r, true)));
            out.push(Inline::AtomBox(box_node(
                NO_NODE,
                BoxStyle::anonymous(),
                Content::RubyColumn(column),
            )));
        }
    }

    fn ruby_level(&self, level: Vec<Inline>, reading: bool) -> SharedBox {
        if let [Inline::Box { node, style, kids }] = level.as_slice()
            && *node != NO_NODE
            && (reading
                || self
                    .dom
                    .effective_display(*node)
                    .is_some_and(|d| d.starts_with("ruby-base")))
        {
            return box_node(*node, (**style).clone(), Content::Inlines(kids.to_vec()));
        }
        let mut style = BoxStyle::anonymous();
        if reading && let Some(Inline::Box { node, .. }) = level.first() {
            style.inline_context = Some(*node);
        }
        box_node(NO_NODE, style, Content::Inlines(level))
    }
}
