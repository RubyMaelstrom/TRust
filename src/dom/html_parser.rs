//! Buffered navigation's single DOM tree builder. The HTML tokenizer is
//! suspended at script end tags and after tokens that admit a resource.
//! See WHATWG HTML c4aab9ee, #read-html and #parsing-main-incdata.

mod speculative;
pub(crate) use speculative::SpeculativeFetch;

use super::xml::Token as XmlToken;
use super::{Dom, NodeData, NodeId, Sink, html_parse_opts, sanitizer};
use html5ever::interface::{NodeOrText, TreeSink};
use html5ever::tokenizer::{Token, TokenSink, TokenSinkResult, Tokenizer};
use html5ever::tree_builder::{ElementHookStep, ElementPlacement, Tracer, TreeBuilder};
use html5ever::{TokenizerResult, buffer_queue::BufferQueue};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

pub(crate) enum Effect {
    Base,
    Details(NodeId),
    SelectInserted(NodeId),
    Nonce(NodeId),
    WindowHandler(NodeId, html5ever::LocalName),
    SelectParsed(NodeId, Vec<NodeId>),
    MetaRefresh(String),
    Link(NodeId),
    Image(NodeId),
    Frame(NodeId),
    StyleClosed(NodeId),
    ScriptChildren(NodeId),
    MediaCreated(NodeId),
    MediaClosed(NodeId),
    SlotChange,
    Mutation(Mutation),
    CustomInserted(NodeId),
    FormId(NodeId),
    FragmentReaction(NodeId, bool),
    FragmentTemplate(NodeId),
    /// #prepare-content-patching also guards the scope and parser
    /// Documents. The later removal of the markers needs no guard.
    PatchRemove(Vec<NodeId>, Option<(NodeId, NodeId)>),
}

pub(crate) struct Mutation {
    pub target: NodeId,
    pub ancestors: Vec<NodeId>,
    pub kind: MutationKind,
}

pub(crate) enum MutationKind {
    Child {
        node: NodeId,
        added: bool,
        previous: Option<NodeId>,
        next: Option<NodeId>,
    },
    Data {
        old: String,
    },
    Attribute {
        local: String,
        namespace: Option<String>,
    },
}

pub(super) const CHILD_LIST: u8 = 1;
pub(super) const ATTRIBUTES: u8 = 2;
pub(super) const CHARACTER_DATA: u8 = 4;
pub(crate) const PARSER_CUSTOM_ELEMENT: u8 = 8;

/// HTML #initialise-the-html-fragment-parser. The tree builder keeps its
/// private document and html root. Only the *insertion location* of this
/// root is redirected, so open elements, table foster parenting, and the
/// template stack continue to work across arbitrary input boundaries.
pub(super) struct Fragment {
    pub temp: NodeId,
    pub root: Cell<Option<NodeId>>,
    pub target: NodeId,
    pub reference: Option<NodeId>,
    pub invalid: Cell<bool>,
    pub script: Cell<Option<NodeId>>,
    pub style: Cell<Option<NodeId>>,
}

struct PendingEncoding {
    encoding: &'static encoding_rs::Encoding,
    after: html5ever::tendril::StrTendril,
    replacement: Option<html5ever::tendril::StrTendril>,
}

#[derive(Default)]
pub(super) struct LiveEffects {
    pending_encoding: Cell<Option<Box<PendingEncoding>>>,
    /// The parser's Document may share its arena with parent and sibling
    /// Documents. The container edge of a frame belongs to presentation.
    pub document: NodeId,
    pub fragment: Option<Fragment>,
    pub items: RefCell<Vec<Effect>>,
    pub observer_kinds: Cell<u8>,
    /// HTML #parser-inserted, Trusted Types #prepare-script-text. Retain
    /// just the tokenizer's characters across writes and checkpoints. An
    /// API edit to a Text node (even one we continue appending to) must
    /// not enter the parser's trusted value. SVG permits nested scripts.
    pub scripts: RefCell<Vec<(NodeId, html5ever::tendril::StrTendril)>>,
    /// Consecutive character writes to one Text share HTML's pending-text
    /// flush. Native text is already concatenated, and no script runs here,
    /// so one DOM record describes the resulting append at the boundary.
    pub pending_text: Cell<Option<NodeId>>,
    /// The constructor's returned identity still needs insertion reactions.
    pub constructed: Cell<Option<NodeId>>,
    /// A native element awaiting first placement, where the live parser
    /// can assign the ordinary child's intended parent's registry.
    pub created: Cell<Option<NodeId>>,
    pub stop_after_token: Cell<bool>,
}

pub(crate) enum Boundary {
    Effects,
    Script(NodeId),
    InputNeeded,
}

type Tree = TreeBuilder<NodeId, Sink<Rc<RefCell<Dom>>>>;

struct BoundaryTree(Tree);

impl TokenSink for BoundaryTree {
    type Handle = Boundary;

    fn process_token(&self, token: Token, line: u64) -> TokenSinkResult<Boundary> {
        let tag = matches!(token, Token::TagToken(_));
        match self.0.process_token(token, line) {
            TokenSinkResult::Continue
                if tag
                    && self.0.sink.live_effects.as_ref().is_some_and(|effects| {
                        effects.stop_after_token.get() || !effects.items.borrow().is_empty()
                    }) =>
            {
                // Only the tokenizer's tag emitter accepts an interruption.
                // It is already in the Data state on Continue. Text/comments
                // and tag results that switch to a raw-text mode keep their
                // tokenizer behavior.
                TokenSinkResult::Script(Boundary::Effects)
            }
            TokenSinkResult::Continue => TokenSinkResult::Continue,
            TokenSinkResult::Script(node) => TokenSinkResult::Script(Boundary::Script(node)),
            TokenSinkResult::Plaintext => TokenSinkResult::Plaintext,
            TokenSinkResult::RawData(kind) => TokenSinkResult::RawData(kind),
            TokenSinkResult::EncodingIndicator(label) => TokenSinkResult::EncodingIndicator(label),
        }
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.0
            .adjusted_current_node_present_but_not_in_html_namespace()
    }

    fn end(&self) {
        self.0.end();
    }
}

type LiveSink = Sink<Rc<RefCell<Dom>>>;

/// HTML #read-html and #read-xml use distinct syntax. Both reach the same
/// live Document, mutation delivery, element hooks and script scheduler.
pub(crate) struct DocumentParser(Builder);
enum Builder {
    Html(Box<Tokenizer<BoundaryTree>>),
    Xml(Box<XmlBuilder>),
}

struct XmlBuilder {
    sink: LiveSink,
    tokens: RefCell<std::vec::IntoIter<XmlToken>>,
    open: RefCell<Vec<NodeId>>,
}

impl XmlBuilder {
    fn step(
        &self,
        mut hook: impl FnMut(ElementHookStep<'_, NodeId>) -> Option<NodeId>,
    ) -> Boundary {
        let sink = &self.sink;
        let effects = sink.live_effects.as_ref().expect("live XML sink");
        loop {
            // No borrow of the parser or DOM can cross a constructor,
            // callback, or checkpoint. Open nodes remain traced throughout.
            let token = self.tokens.borrow_mut().next();
            let Some(token) = token else {
                return Boundary::InputNeeded;
            };
            let current = *self.open.borrow().last().expect("XML document");
            let parent = sink.dom.borrow().content_target(current);
            match token {
                XmlToken::Start { name, attrs, line } => {
                    sink.set_current_line(line);
                    let constructed = hook(ElementHookStep::Create {
                        placement: &ElementPlacement::LastChild(parent),
                        name: &name,
                        attrs: &attrs,
                    });
                    if effects.stop_after_token.get() {
                        return Boundary::Effects;
                    }
                    let node = constructed.unwrap_or_else(|| {
                        html5ever::tree_builder::create_element(sink, name, attrs)
                    });
                    self.open.borrow_mut().push(node);
                    sink.insert_unfiltered(
                        &mut sink.dom.borrow_mut(),
                        parent,
                        None,
                        NodeOrText::AppendNode(node),
                    );
                    if constructed.is_some() {
                        hook(ElementHookStep::AfterPlacement);
                    }
                }
                XmlToken::End => {
                    self.open.borrow_mut().pop();
                    sink.pop(&current);
                    if effects
                        .scripts
                        .borrow()
                        .iter()
                        .any(|(node, _)| *node == current)
                    {
                        return Boundary::Script(current);
                    }
                }
                XmlToken::Leaf(data) => {
                    if let NodeData::Text(text) | NodeData::CData(text) = &data
                        && let Some((_, emitted)) = effects
                            .scripts
                            .borrow_mut()
                            .iter_mut()
                            .rev()
                            .find(|(id, _)| *id == parent)
                    {
                        emitted.push_slice(text);
                    }
                    let mut dom = sink.dom.borrow_mut();
                    let node = dom.new_node(data);
                    dom.nodes[node].owner_document = effects.document;
                    sink.insert_unfiltered(&mut dom, parent, None, NodeOrText::AppendNode(node));
                }
            }
            if effects.stop_after_token.get() || !effects.items.borrow().is_empty() {
                return Boundary::Effects;
            }
        }
    }
}

impl DocumentParser {
    fn sink(&self) -> &LiveSink {
        match &self.0 {
            Builder::Html(t) => &t.sink.0.sink,
            Builder::Xml(tree) => &tree.sink,
        }
    }

    pub(crate) fn xml(dom: Rc<RefCell<Dom>>, document: NodeId, source: &str) -> Self {
        let tokens = Dom::xml_tokens(source).unwrap_or_else(|error| {
            dom.borrow_mut().append_parser_error(document, &error);
            Vec::new()
        });
        let sink = Sink {
            current_line: Default::default(),
            patches: Default::default(),
            integration_points: Default::default(),
            dom,
            allow_declarative_shadow_roots: false,
            filter: None,
            live_effects: Some(LiveEffects {
                document,
                ..LiveEffects::default()
            }),
        };
        Self(Builder::Xml(Box::new(XmlBuilder {
            sink,
            tokens: RefCell::new(tokens.into_iter()),
            open: RefCell::new(vec![document]),
        })))
    }

    pub(crate) fn new(dom: Rc<RefCell<Dom>>) -> Self {
        let document = dom.borrow().document();
        Self::for_document(dom, document)
    }

    /// HTML #document-open-steps associates the parser with the existing
    /// owner Document, even when the native arena also contains the frame's
    /// ancestors (local HTML c4aab9ee and DOM e4f4f4f0).
    pub(crate) fn for_document(dom: Rc<RefCell<Dom>>, document: NodeId) -> Self {
        let scripting = !dom
            .borrow()
            .document_sandbox(document)
            .contains(crate::http::sandbox::Sandbox::SCRIPTS);
        Self::document_stream(dom, document, scripting, true)
    }

    pub(crate) fn document_stream(
        dom: Rc<RefCell<Dom>>,
        document: NodeId,
        scripting: bool,
        allow_declarative_shadow_roots: bool,
    ) -> Self {
        debug_assert!(matches!(
            dom.borrow().node(document).data,
            super::NodeData::Document
        ));
        let mut options = html_parse_opts();
        options.tree_builder.scripting_enabled = scripting;
        options.tree_builder.sink_checks_form_attribute = true;
        let sink = Sink {
            current_line: Default::default(),
            patches: Default::default(),
            integration_points: Default::default(),
            dom,
            allow_declarative_shadow_roots,
            filter: None,
            live_effects: Some(LiveEffects {
                document,
                ..LiveEffects::default()
            }),
        };
        let mut tree = TreeBuilder::new(sink, options.tree_builder);
        tree.before_template_close = Some(Sink::finish_patch);
        tree.template_content_namespace = Some(Sink::template_content_namespace);
        Self(Builder::Html(Box::new(Tokenizer::new(
            BoundaryTree(tree),
            options.tokenizer,
        ))))
    }

    pub(crate) fn fragment(
        dom: Rc<RefCell<Dom>>,
        target: NodeId,
        reference: Option<NodeId>,
        run_scripts: bool,
        sandboxed: bool,
        filter: Option<std::sync::Arc<sanitizer::Config>>,
    ) -> Option<Self> {
        let mut options = html_parse_opts();
        let (context, document, temp, form) = {
            let mut dom = dom.borrow_mut();
            let context = match dom.node(target).data {
                NodeData::Element { .. } => target,
                NodeData::Fragment => dom.fragment_host(target)?,
                _ => return None,
            };
            let document = dom.owner_document(context)?;
            options.tree_builder.quirks_mode = dom.document_mode(document);
            options.tree_builder.scripting_enabled =
                !sandboxed && dom.scripting_enabled_for(context);
            options.tree_builder.sink_reparents_on_insert = true;
            options.tree_builder.fragment_run_scripts = run_scripts;
            options.tree_builder.sink_checks_form_attribute = true;
            let temp = dom.new_node(NodeData::Document);
            dom.nodes[temp].owner_document = temp;
            dom.document_modes
                .insert(temp, options.tree_builder.quirks_mode);
            (
                context,
                document,
                temp,
                dom.inclusive_form_ancestor(context),
            )
        };
        let sink = Sink {
            current_line: Default::default(),
            patches: Default::default(),
            integration_points: Default::default(),
            dom,
            allow_declarative_shadow_roots: true,
            filter: filter.map(|c| sanitizer::ParserFilter::new(c, true)),
            live_effects: Some(LiveEffects {
                document,
                fragment: Some(Fragment {
                    temp,
                    target,
                    reference,
                    root: Cell::new(None),
                    invalid: Cell::new(false),
                    script: Cell::new(None),
                    style: Cell::new(None),
                }),
                ..LiveEffects::default()
            }),
        };
        let mut tree = TreeBuilder::new_for_fragment(sink, context, form, options.tree_builder);
        tree.before_template_close = Some(Sink::finish_patch);
        tree.template_content_namespace = Some(Sink::template_content_namespace);
        if tree.sink.filter.is_some() {
            tree.after_formatting_reconstruction = Some(Sink::retarget_replacements);
        }
        options.tokenizer.initial_state =
            Some(tree.tokenizer_state_for_context_elem(options.tree_builder.scripting_enabled));
        Some(Self(Builder::Html(Box::new(Tokenizer::new(
            BoundaryTree(tree),
            options.tokenizer,
        )))))
    }

    /// A template content fragment normally supplies its own inert
    /// registry. While patching, the actual parent supplies the registry.
    pub(crate) fn insertion_parent(&self, dom: &Dom, parent: NodeId) -> NodeId {
        if matches!(dom.node(parent).data, NodeData::Fragment) {
            self.sink()
                .patch_location(dom, parent)
                .map_or(parent, |(id, _)| id)
        } else {
            parent
        }
    }

    pub(crate) fn fragment_invalid(&self) -> bool {
        self.sink().fragment().is_some_and(|f| f.invalid.get())
    }

    pub(crate) fn abort_fragment(&self) {
        // HTML #abort-a-parser. A partly received script must remain
        // inert even if author code later moves or edits it.
        let sink = self.sink();
        if let Some(fragment) = sink.fragment() {
            fragment.invalid.set(true);
            if let Ok(mut dom) = sink.dom.try_borrow_mut() {
                if let Some(script) = fragment.script.take() {
                    dom.mark_script_started(script);
                }
                if let Some(style) = fragment.style.take() {
                    dom.finish_stream_style(style);
                }
            }
        }
    }

    pub(crate) fn set_observer_kinds(&self, kinds: u8) {
        let effects = self
            .sink()
            .live_effects
            .as_ref()
            .expect("live tree builder");
        effects.observer_kinds.set(kinds);
    }

    /// HTML #change-the-encoding. The same prefix has the same bytes and
    /// characters under both decoders. Only when the live parser reaches
    /// the declaration may its new encoding affect URL parsing. In
    /// particular, a document.write can put the whole tail in PLAINTEXT.
    pub(crate) fn defer_encoding_change(
        &self,
        input: &BufferQueue,
        initial: &'static encoding_rs::Encoding,
        prefix: usize,
        tentative_tail: Option<&str>,
    ) {
        use html5ever::tendril::StrTendril;
        let sink = self.sink();
        let Some(effects) = sink.live_effects.as_ref() else {
            return;
        };
        let Some(mut source) = input.pop_front() else {
            return;
        };
        if !input.is_empty() || !source.get(..prefix).is_some_and(str::is_ascii) {
            input.push_front(source);
            return;
        }
        let mut after = source.subtendril(prefix as u32, (source.len() - prefix) as u32);
        let replacement = tentative_tail.map(|tentative| {
            source.pop_back((source.len() - prefix) as u32);
            source.push_slice(tentative);
            std::mem::replace(&mut after, StrTendril::from(tentative))
        });
        input.push_front(source);
        let mut dom = sink.dom.borrow_mut();
        let encoding = dom.document_encoding(effects.document);
        dom.set_document_encoding(effects.document, initial);
        effects.pending_encoding.set(Some(Box::new(PendingEncoding {
            encoding,
            after,
            replacement,
        })));
    }

    fn encoding_indicator(&self, input: &BufferQueue) {
        let sink = self.sink();
        let effects = sink.live_effects.as_ref().expect("live tree builder");
        let Some(change) = effects.pending_encoding.take() else {
            return;
        };
        // The declaration scan records the undecoded suffix at this token.
        // Ignore unrelated indicators, including those in inserted input.
        let tail = input.pop_front().unwrap_or_default();
        if !input.is_empty() || tail != change.after {
            input.push_front(tail);
            effects.pending_encoding.set(Some(change));
            return;
        }
        input.push_front(change.replacement.unwrap_or(tail));
        let mut dom = sink.dom.borrow_mut();
        dom.set_document_encoding(effects.document, change.encoding);
        // HTML #bidi-rendering: the encoding is a UA style input.
        dom.touch();
    }

    pub(crate) fn step(&self, input: &BufferQueue) -> Boundary {
        let tokenizer = match &self.0 {
            Builder::Xml(tree) => return tree.step(|_| None),
            Builder::Html(tokenizer) => tokenizer,
        };
        loop {
            match tokenizer.feed(input) {
                TokenizerResult::Script(boundary) => return boundary,
                TokenizerResult::Done => return Boundary::InputNeeded,
                TokenizerResult::EncodingIndicator(_) => self.encoding_indicator(input),
            }
        }
    }

    pub(crate) fn step_with_element_creation(
        &self,
        input: &BufferQueue,
        mut hook: impl FnMut(ElementHookStep<'_, NodeId>) -> Option<NodeId>,
    ) -> Boundary {
        match &self.0 {
            Builder::Xml(tree) => tree.step(hook),
            Builder::Html(tokenizer) => tokenizer
                .sink
                .0
                .with_element_creation_hook(&mut hook, || self.step(input)),
        }
    }

    pub(crate) fn stop_after_token(&self) {
        self.sink()
            .live_effects
            .as_ref()
            .expect("live tree builder")
            .stop_after_token
            .set(true);
    }

    pub(crate) fn set_constructed_node(&self, node: Option<NodeId>) {
        self.sink()
            .live_effects
            .as_ref()
            .expect("live tree builder")
            .constructed
            .set(node);
    }

    pub(crate) fn take_effects(&self) -> Vec<Effect> {
        let effects = self
            .sink()
            .live_effects
            .as_ref()
            .expect("live tree builder");
        effects.pending_text.set(None);
        std::mem::take(&mut *effects.items.borrow_mut())
    }

    /// HTML #rel-expect refers specifically to the stack. Retained
    /// formatting elements and the form pointer do not qualify.
    pub(crate) fn element_is_open(&self, id: NodeId) -> bool {
        match &self.0 {
            Builder::Xml(tree) => tree.open.borrow().contains(&id),
            Builder::Html(tokenizer) => tokenizer.sink.0.is_open_element(&id),
        }
    }

    pub(crate) fn script_is_open(&self, id: NodeId) -> bool {
        self.sink()
            .live_effects
            .as_ref()
            .unwrap()
            .scripts
            .borrow()
            .iter()
            .any(|(node, _)| *node == id)
    }

    /// Call after the end-tag microtask checkpoint, before preparation.
    /// Compare across Text boundaries without copying the DOM string.
    pub(crate) fn take_script_changed(&self, node: NodeId) -> bool {
        let sink = self.sink();
        let mut scripts = sink.live_effects.as_ref().unwrap().scripts.borrow_mut();
        let Some(index) = scripts.iter().rposition(|(id, _)| *id == node) else {
            return false;
        };
        let (_, emitted) = scripts.remove(index);
        let dom = sink.dom.borrow();
        let mut rest: &str = &emitted;
        for part in dom.child_text_parts(node) {
            let Some(tail) = rest.strip_prefix(part) else {
                return true;
            };
            rest = tail;
        }
        !rest.is_empty()
    }

    pub(crate) fn end(&self) {
        match &self.0 {
            Builder::Xml(tree) => tree.open.borrow_mut().clear(),
            Builder::Html(tokenizer) => tokenizer.end(),
        }
        self.sink()
            .live_effects
            .as_ref()
            .unwrap()
            .scripts
            .borrow_mut()
            .clear();
    }

    pub(crate) fn trace_handles(&self, trace: &mut dyn FnMut(NodeId)) {
        struct Trace<'a>(RefCell<&'a mut dyn FnMut(NodeId)>);
        impl Tracer for Trace<'_> {
            type Handle = NodeId;
            fn trace_handle(&self, id: &NodeId) {
                (self.0.borrow_mut())(*id);
            }
        }
        let sink = self.sink();
        if let Some(f) = sink.fragment() {
            trace(f.target);
            trace(f.temp);
            trace(sink.live_effects.as_ref().unwrap().document);
            if let Some(id) = f.reference {
                trace(id);
            }
            if let Some(id) = f.script.get() {
                trace(id);
            }
        }
        for (node, _) in sink.live_effects.as_ref().unwrap().scripts.borrow().iter() {
            trace(*node);
        }
        for patch in sink.patches.borrow().iter() {
            patch.trace(trace);
        }
        if let Some(filter) = &sink.filter {
            filter.trace(trace);
        }
        match &self.0 {
            Builder::Xml(tree) => {
                for &node in tree.open.borrow().iter() {
                    trace(node);
                }
            }
            Builder::Html(tokenizer) => tokenizer.sink.0.trace_handles(&Trace(RefCell::new(trace))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use html5ever::tendril::StrTendril;

    fn empty_frame_document() -> (Rc<RefCell<Dom>>, NodeId, NodeId) {
        let mut dom = Dom::parse_document(
            "<!doctype html><main id=outer>Outer content</main><iframe id=frame></iframe>",
        );
        let frame = dom.get_by_id("frame").unwrap();
        dom.install_frame_document(
            frame,
            "<!doctype html><p>Prior content</p>",
            "http://localhost/",
        )
        .unwrap();
        let document = dom.frame_document(frame).unwrap();
        for child in dom.children(document) {
            dom.detach(child);
        }
        (Rc::new(RefCell::new(dom)), frame, document)
    }

    fn consume_until_boundary(parser: &DocumentParser, input: &BufferQueue) -> Boundary {
        loop {
            let boundary = parser.step(input);
            if !matches!(boundary, Boundary::Effects) {
                return boundary;
            }
        }
    }

    #[test]
    fn live_charset_changes_at_the_actual_meta_token_and_preserves_unread_bytes() {
        // HTML #change-the-encoding and #speculative-html-parsing. The
        // parser can consume a different token stream after a script.
        use crate::document_encoding::{SniffContext, decode_html};
        for changed_input in [false, true] {
            let mut raw = format!(
                r#"<!doctype html>{}<script>pause()</script><meta charset=windows-1251><p id=t>"#,
                " ".repeat(1024)
            )
            .into_bytes();
            raw.push(0xe6);
            let result = decode_html(&raw, SniffContext::default());
            let change = result.change.unwrap();
            assert_eq!(result.encoding, encoding_rs::WINDOWS_1251);
            assert_eq!(change.initial, encoding_rs::WINDOWS_1252);
            let arena = Rc::new(RefCell::new(Dom::new()));
            let doc = arena.borrow().document();
            arena
                .borrow_mut()
                .set_document_encoding(doc, result.encoding);
            let parser = DocumentParser::new(arena.clone());
            let input = BufferQueue::default();
            input.push_back(StrTendril::from(result.text.as_str()));
            parser.defer_encoding_change(
                &input,
                change.initial,
                change.prefix,
                change.tentative_tail.as_deref(),
            );
            assert!(matches!(
                consume_until_boundary(&parser, &input),
                Boundary::Script(_)
            ));
            assert_eq!(
                arena.borrow().document_encoding(doc),
                encoding_rs::WINDOWS_1252
            );
            if changed_input {
                input.push_front(StrTendril::from("<plaintext>"));
            }
            assert!(matches!(
                consume_until_boundary(&parser, &input),
                Boundary::InputNeeded
            ));
            parser.end();
            let dom = arena.borrow();
            if changed_input {
                assert_eq!(dom.document_encoding(doc), encoding_rs::WINDOWS_1252);
                assert!(dom.get_by_id("t").is_none());
                assert!(dom.text_content(doc).ends_with("æ"));
            } else {
                assert_eq!(dom.document_encoding(doc), encoding_rs::WINDOWS_1251);
                assert_eq!(dom.text_content(dom.get_by_id("t").unwrap()), "ж");
            }
        }
    }

    #[test]
    fn xml_navigation_keeps_open_elements_and_preserves_cdata_at_script_boundaries() {
        let arena = Rc::new(RefCell::new(Dom::empty_page("application/xhtml+xml", None)));
        let doc = arena.borrow().document();
        let parser = DocumentParser::xml(
            arena.clone(),
            doc,
            r#"<html xmlns="http://www.w3.org/1999/xhtml"><body id="before"><script id="s"><![CDATA[test()]]></script><i id="after"/></body></html>"#,
        );
        let input = BufferQueue::default();
        let Boundary::Script(script) = consume_until_boundary(&parser, &input) else {
            panic!("script did not suspend XML");
        };
        assert_eq!(arena.borrow().child_text_content(script), "test()");
        assert!(!parser.take_script_changed(script));
        assert!(arena.borrow().get_by_id("after").is_none());
        let parent = arena.borrow().get_by_id("before").unwrap();
        arena.borrow_mut().detach(parent);
        let mut retained = false;
        parser.trace_handles(&mut |id| retained |= id == parent);
        assert!(retained);
        let _ = consume_until_boundary(&parser, &input);
        parser.end();
        let dom = arena.borrow();
        let children = dom.children(parent);
        assert_eq!(children.len(), 2);
        assert_eq!(dom.tag_name(children[1]), Some("i"));
    }

    #[test]
    fn xml_navigation_never_exposes_invalid_documents_to_a_prefix_script() {
        let arena = Rc::new(RefCell::new(Dom::empty_page("application/xhtml+xml", None)));
        let doc = arena.borrow().document();
        let parser = DocumentParser::xml(
            arena.clone(),
            doc,
            r#"<html xmlns="http://www.w3.org/1999/xhtml"><script>unreachable()</script><p></html>"#,
        );
        assert!(matches!(
            parser.step(&BufferQueue::default()),
            Boundary::InputNeeded
        ));
        let dom = arena.borrow();
        assert_eq!(
            dom.tag_name(dom.document_element().unwrap()),
            Some("parsererror")
        );
        assert!(dom.script_nodes().is_empty());
    }

    #[test]
    fn adoption_agency_rejects_a_moved_ancestor_including_a_template_or_shadow_host() {
        for kind in ["ordinary", "template", "shadow", "inner-loop"] {
            let arena = Rc::new(RefCell::new(Dom::new()));
            let parser = DocumentParser::new(arena.clone());
            let input = BufferQueue::default();
            let inner = if kind == "inner-loop" { "<i>" } else { "" };
            input.push_back(StrTendril::from(
                format!(
                    "<!doctype html><body><div id=ca><b>{inner}<p id=fb><script>move()</script>"
                )
                .as_str(),
            ));
            assert!(matches!(
                consume_until_boundary(&parser, &input),
                Boundary::Script(_)
            ));
            let (body, ancestor, block) = {
                let mut dom = arena.borrow_mut();
                let block = dom.get_by_id("fb").unwrap();
                let ancestor = dom.get_by_id("ca").unwrap();
                let body = dom.node(ancestor).parent.unwrap();
                dom.append(body, block);
                let target = match kind {
                    "template" => {
                        let template = dom.create_element("template");
                        dom.append(block, template);
                        dom.content_target(template)
                    }
                    "shadow" => {
                        let host = dom.create_element("div");
                        dom.append(block, host);
                        dom.attach_shadow(host)
                    }
                    _ => block,
                };
                dom.append(target, ancestor);
                (body, ancestor, block)
            };
            input.push_back(StrTendril::from("</b></div><p id=after>after"));
            assert!(matches!(
                consume_until_boundary(&parser, &input),
                Boundary::InputNeeded
            ));
            let dom = arena.borrow();
            assert!(!dom.is_connected(ancestor), "{kind}");
            assert!(!dom.is_connected(block), "{kind}");
            if kind != "inner-loop" {
                assert_eq!(dom.node(block).parent, None, "{kind}");
            }
            assert_eq!(
                dom.node(dom.get_by_id("after").unwrap()).parent,
                Some(body),
                "{kind}"
            );
        }
    }

    #[test]
    fn parser_skips_doctype_in_an_occupied_document_even_after_leading_comments() {
        for element in [false, true] {
            let dom = Rc::new(RefCell::new(Dom::new()));
            let parser = DocumentParser::new(dom.clone());
            let document = dom.borrow().document();
            let first = if element {
                dom.borrow_mut().create_element("x")
            } else {
                dom.borrow_mut().create_doctype("x", "", "")
            };
            dom.borrow_mut().append(document, first);
            let input = BufferQueue::default();
            input.push_back(StrTendril::from("<!--first--><!doctype html>"));
            assert!(matches!(
                consume_until_boundary(&parser, &input),
                Boundary::InputNeeded
            ));
            let dom = dom.borrow();
            assert_eq!(dom.children(document).len(), 2);
            assert!(matches!(
                dom.node(dom.children(document)[1]).data,
                NodeData::Comment(_)
            ));
        }
    }

    #[test]
    fn foster_parent_redirects_both_text_and_elements_into_template_contents() {
        let arena = Rc::new(RefCell::new(Dom::new()));
        let parser = DocumentParser::new(arena.clone());
        let input = BufferQueue::default();
        input.push_back(StrTendril::from("<table id=t><tr><script>move()</script>"));
        assert!(matches!(
            consume_until_boundary(&parser, &input),
            Boundary::Script(_)
        ));
        let (template, table) = {
            let mut dom = arena.borrow_mut();
            let table = dom.get_by_id("t").unwrap();
            let template = dom.create_element("template");
            dom.append(template, table);
            (template, table)
        };
        input.push_back(StrTendril::from("<b>x</b>text</table>"));
        assert!(matches!(
            consume_until_boundary(&parser, &input),
            Boundary::InputNeeded
        ));
        let dom = arena.borrow();
        assert_eq!(dom.children(template), vec![table]);
        let contents = dom.content_target(template);
        assert_eq!(dom.text_content(contents), "xtext");
        assert_eq!(dom.tag_name(dom.children(contents)[0]), Some("b"));
    }

    #[test]
    fn foster_insertion_cannot_add_text_or_a_second_root_to_a_document() {
        for remainder in ["text", "<b>"] {
            let arena = Rc::new(RefCell::new(Dom::new()));
            let parser = DocumentParser::new(arena.clone());
            let input = BufferQueue::default();
            input.push_back(StrTendril::from("<table id=t><tr><script>move()</script>"));
            assert!(matches!(
                consume_until_boundary(&parser, &input),
                Boundary::Script(_)
            ));
            let (doc, table) = {
                let mut dom = arena.borrow_mut();
                let doc = dom.document();
                let table = dom.get_by_id("t").unwrap();
                let root = dom.document_element().unwrap();
                dom.detach(root);
                dom.append(doc, table);
                (doc, table)
            };
            input.push_back(StrTendril::from(remainder));
            let _ = consume_until_boundary(&parser, &input);
            parser.end();
            assert_eq!(arena.borrow().children(doc), vec![table]);
        }
    }

    #[test]
    fn mathml_annotation_html_integration_uses_the_token_even_after_encoding_changes() {
        let arena = Rc::new(RefCell::new(Dom::new()));
        let parser = DocumentParser::new(arena.clone());
        let input = BufferQueue::default();
        input.push_back(StrTendril::from(
            "<math><annotation-xml id=a encoding='aPPlication/xhtmL+xMl'>",
        ));
        let _ = consume_until_boundary(&parser, &input);
        let annotation = arena.borrow().get_by_id("a").unwrap();
        arena.borrow_mut().set_attr(annotation, "encoding", "xml");
        input.push_back(StrTendril::from("\0<div id=d></div>"));
        let _ = consume_until_boundary(&parser, &input);
        parser.end();
        let dom = arena.borrow();
        let div = dom.get_by_id("d").unwrap();
        assert!(dom.is_html_element(div));
        assert_eq!(dom.children(annotation), vec![div]);
    }

    #[test]
    fn svg_script_boundaries_use_href_and_leave_fragment_scripts_inert() {
        let arena = Rc::new(RefCell::new(Dom::new()));
        let parser = DocumentParser::new(arena.clone());
        let input = BufferQueue::default();
        input.push_back(StrTendril::from("<svg><script href='x' xlink:href='ignored'/><script xlink:href='y'></script><script><![CDATA[abc]]></script></svg><div id=after>"));
        for (source, text) in [(Some("x"), ""), (Some("y"), ""), (None, "abc")] {
            let Boundary::Script(node) = consume_until_boundary(&parser, &input) else {
                panic!("parser did not pause after SVG script");
            };
            assert_eq!(arena.borrow().script_source(node), source);
            assert_eq!(arena.borrow().child_text_content(node), text);
            assert!(arena.borrow().get_by_id("after").is_none());
        }
        let _ = consume_until_boundary(&parser, &input);
        assert!(arena.borrow().get_by_id("after").is_some());
        let mut dom = arena.borrow_mut();
        let roots = dom.parse_fragment_into("div", "<svg><script>ignored()</script></svg>");
        let script = dom
            .descendants(roots[0])
            .find(|&n| dom.tag_name(n) == Some("script"))
            .unwrap();
        assert!(dom.script_started(script));
    }

    #[test]
    fn child_tokenizer_preserves_document_scope_through_a_split_script_boundary() {
        // HTML #document-open-steps creates the new parser on the existing
        // Document. DOM #queue-a-mutation-record ends at that Document.
        let (arena, frame, document) = empty_frame_document();
        let (parent_root, parent_marker, template_owner) = {
            let mut dom = arena.borrow_mut();
            let parent_document = dom.document();
            let parent_owner = dom.appropriate_template_contents_owner(parent_document);
            let template_owner = dom.appropriate_template_contents_owner(document);
            assert_ne!(parent_owner, template_owner);
            (
                dom.document_element().unwrap(),
                dom.get_by_id("outer").unwrap(),
                template_owner,
            )
        };
        let parser = DocumentParser::for_document(arena.clone(), document);
        parser.set_observer_kinds(CHILD_LIST | ATTRIBUTES);
        let input = BufferQueue::default();
        input.push_back(StrTendril::from(
            "<!doctype html><!--before--><link rel=stylesheet href=/child.css>\
             <template><p>inert</p></template><p id=prefix>child source</p><sc",
        ));
        assert!(matches!(
            consume_until_boundary(&parser, &input),
            Boundary::InputNeeded
        ));
        input.push_back(StrTendril::from(
            "ript>window.loaded = true;</script><p id=tail>next</p><!--after-->",
        ));
        let Boundary::Script(script) = consume_until_boundary(&parser, &input) else {
            panic!("the split child script did not pause the tokenizer");
        };
        {
            let dom = arena.borrow();
            assert_eq!(dom.owner_document(script), Some(document));
            assert_eq!(dom.text_content(script), "window.loaded = true;");
            assert!(
                !dom.descendants(document)
                    .any(|id| dom.attr(id, "id") == Some("tail"))
            );
            let children = dom.children(document);
            assert!(matches!(dom.node(children[0]).data, NodeData::Doctype(_)));
            assert!(matches!(&dom.node(children[1]).data, NodeData::Comment(c) if c == "before"));
            assert_eq!(dom.tag_name(children[2]), Some("html"));
            let contents = dom
                .descendants(document)
                .find_map(|id| match dom.node(id).data {
                    NodeData::Element {
                        template_contents, ..
                    } => template_contents,
                    _ => None,
                })
                .unwrap();
            assert_eq!(dom.owner_document(contents), Some(template_owner));
        }

        assert!(matches!(
            consume_until_boundary(&parser, &input),
            Boundary::InputNeeded
        ));
        parser.end();
        let effects = parser.take_effects();
        let dom = arena.borrow();
        assert!(effects.iter().any(|effect| matches!(effect,
            Effect::Link(node) if dom.owner_document(*node) == Some(document))));
        let mut mutation_count = 0;
        for effect in &effects {
            if let Effect::Mutation(mutation) = effect {
                mutation_count += 1;
                // The separate template contents tree can have its own root.
                assert!(!mutation.ancestors.contains(&frame));
                assert!(!mutation.ancestors.contains(&dom.document()));
                if dom.owner_document(mutation.target) == Some(document) {
                    assert_eq!(mutation.ancestors.last(), Some(&document));
                }
            }
        }
        assert!(mutation_count >= 6);
        assert_eq!(dom.frame_document(frame), Some(document));
        assert_eq!(dom.document_element(), Some(parent_root));
        assert_eq!(dom.text_content(parent_marker), "Outer content");
        assert!(
            dom.descendants(document)
                .any(|id| dom.attr(id, "id") == Some("tail"))
        );
    }

    #[test]
    fn child_tokenizer_sets_quirks_mode_on_its_own_document() {
        let (arena, frame, document) = empty_frame_document();
        let parser = DocumentParser::for_document(arena.clone(), document);
        let input = BufferQueue::default();
        input.push_back(StrTendril::from("<p>Missing doctype in child</p>"));
        assert!(matches!(
            consume_until_boundary(&parser, &input),
            Boundary::InputNeeded
        ));
        parser.end();
        let dom = arena.borrow();
        assert!(dom.in_quirks_mode(document));
        assert!(!dom.in_quirks_mode(dom.document()));
        assert_eq!(dom.frame_document(frame), Some(document));
    }
}
