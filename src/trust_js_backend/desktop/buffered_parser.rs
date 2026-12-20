//! The ordinary page actor can take the decoded navigation input directly.
//! Speculative parsing starts only from an actual pending parsing-blocking
//! script. It cannot affect the tokenizer, element insertion or script order.

mod speculative;

use super::*;
use crate::dom::html_parser::{
    Boundary, DocumentParser, Effect, Mutation, MutationKind, PARSER_CUSTOM_ELEMENT,
};
use html5ever::buffer_queue::BufferQueue;
use html5ever::tendril::StrTendril;
use html5ever::tree_builder::{ElementHookStep, ElementPlacement};
use html5ever::{Attribute, QualName, ns};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The load-delay token follows the resource completion to its originating
/// writer even when the Window replaces the Document or opens it again.
pub(in crate::trust_js_backend) struct ChildLoadDelay {
    pending: Arc<AtomicUsize>,
    document: usize,
}

impl ChildLoadDelay {
    pub(in crate::trust_js_backend) fn document(&self) -> usize {
        self.document
    }
}

impl Drop for ChildLoadDelay {
    fn drop(&mut self) {
        self.pending.fetch_sub(1, Ordering::Relaxed);
    }
}

enum BlockedSource {
    Inline(String),
    External,
}

struct BlockedScript {
    node: usize,
    source: BlockedSource,
    _lease: DomResourceLease,
}

#[derive(Clone, Copy)]
enum BlockingSheet {
    Link { node: usize, serial: u64 },
    Style(usize),
}

/// HTML #parsing-main-incdata, #document-write-steps, and #abort-a-parser
/// (local snapshot c4aab9ee). The input and tree-builder handles are owned by
/// the actor and are reachable while author scripts and other tasks run.
pub(in crate::trust_js_backend) struct BufferedParser {
    tree: DocumentParser,
    speculation: speculative::Scanner,
    document: usize,
    child_context: Option<u64>,
    pub(in crate::trust_js_backend) frame_input: Option<frame_input::Reader>,
    child_load_delays: Option<Arc<AtomicUsize>>,
    dcl_fired: Cell<bool>,
    arena: usize,
    constructing: Cell<bool>,
    input: BufferQueue,
    written_tail: RefCell<Vec<StrTendril>>,
    blocked: RefCell<Option<BlockedScript>>,
    deferred: RefCell<VecDeque<usize>>,
    blocking_sheets: RefCell<Vec<BlockingSheet>>,
    insertion_depth: Cell<usize>,
    /// The driver has taken the blocked script to await a sheet or fetch.
    waiting_for_script: Cell<bool>,
    script_created: bool,
    /// Completed parser-owned scripts wait here until their source-order
    /// turn. The initial navigation owns a separate receiver and queue.
    resident: Option<RefCell<HashMap<usize, TrustJsHostTask>>>,
    close_requested: Cell<bool>,
    ended: Cell<bool>,
    source_abort: Option<tokio::task::AbortHandle>,
    aborted: Cell<bool>,
}

impl BufferedParser {
    fn new(
        dom: Rc<RefCell<Dom>>,
        child: Option<(u64, usize)>,
        html: &str,
        script_created: bool,
        resident: bool,
        source_abort: Option<tokio::task::AbortHandle>,
    ) -> Self {
        let input = BufferQueue::default();
        let document = child.map_or_else(|| dom.borrow().document(), |(_, document)| document);
        let arena = Rc::as_ptr(&dom) as usize;
        let xml = dom.borrow().is_xml_document(document);
        if !xml {
            dom.borrow_mut().begin_render_blocking(document);
        }
        let tree = if xml {
            DocumentParser::xml(dom, document, &dom_text_out(html))
        } else {
            // HTML sources enter the tokenizer as DOM strings. Decoded
            // bytes are converted once at the navigation boundary.
            input.push_back(StrTendril::from(html));
            if child.is_some() {
                DocumentParser::for_document(dom, document)
            } else {
                DocumentParser::new(dom)
            }
        };
        Self::with_tree(
            tree,
            arena,
            document,
            child.map(|(context, _)| context),
            input,
            script_created,
            resident.then(RefCell::default),
            source_abort,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_tree(
        tree: DocumentParser,
        arena: usize,
        document: usize,
        child_context: Option<u64>,
        input: BufferQueue,
        script_created: bool,
        resident: Option<RefCell<HashMap<usize, TrustJsHostTask>>>,
        source_abort: Option<tokio::task::AbortHandle>,
    ) -> Self {
        Self {
            arena,
            tree,
            speculation: Default::default(),
            document,
            child_context,
            child_load_delays: child_context.map(|_| Arc::new(AtomicUsize::new(0))),
            frame_input: None,
            dcl_fired: Cell::new(false),
            constructing: Cell::new(false),
            input,
            written_tail: RefCell::new(Vec::new()),
            blocked: RefCell::new(None),
            deferred: RefCell::new(VecDeque::new()),
            blocking_sheets: RefCell::new(Vec::new()),
            insertion_depth: Cell::new(0),
            waiting_for_script: Cell::new(false),
            script_created,
            resident,
            close_requested: Cell::new(false),
            ended: Cell::new(false),
            source_abort,
            aborted: Cell::new(false),
        }
    }

    pub(in crate::trust_js_backend) fn constructing(&self) -> bool {
        self.constructing.get()
    }

    pub(in crate::trust_js_backend) fn arena_identity(&self) -> usize {
        self.arena
    }

    pub(in crate::trust_js_backend) fn trace_handles(&self, trace: &mut dyn FnMut(usize)) {
        self.tree.trace_handles(trace);
        for &node in self.deferred.borrow().iter() {
            trace(node);
        }
    }

    pub(in crate::trust_js_backend) fn abort_stream(&self) {
        self.tree.abort_fragment();
        self.abort();
    }

    pub(in crate::trust_js_backend) fn abort(&self) {
        self.aborted.set(true);
        if let Some(source) = &self.source_abort {
            source.abort();
        }
        // A constructor can abort while a token is being processed out of
        // document.write's local queue. Yield after that token as well as
        // clearing the outer stream's buffered input.
        self.tree.stop_after_token();
        while self.input.pop_front().is_some() {}
        self.written_tail.borrow_mut().clear();
    }

    pub(in crate::trust_js_backend) fn reading_frame(&self) -> bool {
        self.frame_input.is_some() && !self.close_requested.get() && self.parsing()
    }

    pub(in crate::trust_js_backend) fn parsing(&self) -> bool {
        !self.stopped() && !self.ended.get()
    }

    pub(in crate::trust_js_backend) fn has_open_element(&self, node: usize) -> bool {
        self.parsing() && self.tree.element_is_open(node)
    }

    pub(in crate::trust_js_backend) fn has_open_script(&self, id: usize) -> bool {
        !self.stopped() && !self.ended.get() && self.tree.script_is_open(id)
    }

    pub(in crate::trust_js_backend) fn has_open_select(&self, id: usize) -> bool {
        if self.stopped() || self.ended.get() {
            return false;
        }
        // Of the parser's retained handles, only its stack of open
        // elements can refer to a select (never an active formatting node).
        let mut open = false;
        self.tree.trace_handles(&mut |node| open |= node == id);
        open
    }

    pub(super) fn stopped(&self) -> bool {
        self.aborted.get()
    }

    pub(super) fn has_author_input(&self) -> bool {
        self.ended.get()
            || self.close_requested.get()
            || !self.input.is_empty()
            || self.blocked.borrow().is_some()
            || !self.deferred.borrow().is_empty()
    }

    fn paused(&self) -> bool {
        self.blocked.borrow().is_some()
            || (self.waiting_for_script.get() && self.insertion_depth.get() == 0)
    }

    fn end(&self, ctx: &mut Ctx<'_>) {
        if self.aborted.get() || self.ended.replace(true) {
            return;
        }
        self.tree.end();
        self.apply_effects(ctx);
        if self.child_context.is_some()
            && !self.script_created
            && let Some(state) = ctx.host_mut::<HostState>()
        {
            state
                .service_workers
                .prefetched_frames
                .finish_parsing(self.document);
        }
        if !self.aborted.get() {
            if self.child_context.is_none()
                && let Some(state) = ctx.host_mut::<HostState>()
            {
                state.parser.active = false;
            }
            let _ = host_call_trust(ctx, "parserFinished", &[]);
        }
    }

    pub(super) fn insertion_point(&self) -> InsertionPoint<'_> {
        self.insertion_depth.set(self.insertion_depth.get() + 1);
        InsertionPoint(self)
    }

    fn observed_mutations(ctx: &mut Ctx<'_>) -> u8 {
        host_call_trust(ctx, "parserObserverKinds", &[])
            .ok()
            .and_then(|value| value.as_num_opt())
            .unwrap_or(0.0) as u8
    }

    fn step(&self, ctx: &mut Ctx<'_>, input: &BufferQueue, empty_stack: bool) -> Boundary {
        let kinds = Self::observed_mutations(ctx);
        self.tree.set_observer_kinds(kinds);
        // Even without a registry a foster insertion can run script
        // during reconstruction. The hook only processes author
        // constructors if this Window actually has definitions.
        let boundary = {
            self.tree
                .step_with_element_creation(input, |step| match step {
                    ElementHookStep::Create {
                        placement,
                        name,
                        attrs,
                    } if kinds & PARSER_CUSTOM_ELEMENT != 0 => {
                        self.construct_parser_element(ctx, placement, name, attrs, empty_stack)
                    }
                    ElementHookStep::Create { .. } => None,
                    ElementHookStep::AfterPlacement => {
                        // A successful declarative template never enters its
                        // parent, so the sink has no insertion to clear.
                        self.tree.set_constructed_node(None);
                        let _callback = self.protect_callback();
                        self.apply_effects(ctx);
                        None
                    }
                })
        };
        self.apply_effects(ctx);
        boundary
    }

    fn protect_callback(&self) -> RestoreCallback<'_> {
        RestoreCallback(&self.constructing, self.constructing.replace(true))
    }

    fn construct_parser_element(
        &self,
        ctx: &mut Ctx<'_>,
        placement: &ElementPlacement<usize>,
        name: &QualName,
        attrs: &[Attribute],
        empty_stack: bool,
    ) -> Option<usize> {
        if name.ns != ns!(html) || self.aborted.get() {
            return None;
        }
        let is = attrs
            .iter()
            .find(|attr| attr.name.ns.is_empty() && &*attr.name.local == "is");
        if !name.local.contains('-') && is.is_none() {
            return None;
        }
        // HTML #attr-customelementregistry is processed before custom
        // element definition lookup, even when this name is defined.
        if attrs
            .iter()
            .any(|a| a.name.ns.is_empty() && &*a.name.local == "customelementregistry")
        {
            return None;
        }
        use crate::dom::custom_registry::CeRegistry;
        let document = host_dom(ctx);
        let (owner, registry) = {
            let dom = document.borrow();
            // HTML #appropriate-place-for-inserting-a-node resolves the
            // current physical table parent, or the previous open element
            // when a script has removed the table. The creation registry is
            // selected at this point, before any constructor changes it.
            let parent = match *placement {
                ElementPlacement::LastChild(parent) => parent,
                ElementPlacement::BeforeSibling(reference) => dom.node(reference).parent?,
                ElementPlacement::TableFosterParenting {
                    element,
                    prev_element,
                } => dom.node(element).parent.unwrap_or(prev_element),
            };
            let parent = self.tree.insertion_parent(&dom, parent);
            let owner = dom.owner_document(parent)?;
            if owner != self.document {
                return None;
            }
            let registry = match dom.lookup_registry(parent) {
                CeRegistry::Null => return None,
                CeRegistry::Global => 0,
                CeRegistry::Scoped(id) => id,
            };
            (owner, registry)
        };
        let _callback = self.protect_callback();
        let local = ctx.string_from_engine_text(name.local.to_string());
        let arguments = [
            Value::Num(owner as f64),
            Value::Num(f64::from(registry)),
            local,
            is.map_or(Value::Null, |attr| {
                ctx.string_from_engine_text(attr.value.to_string())
            }),
        ];
        if !host_call_trust(ctx, "hasParserDefinition", &arguments)
            .is_ok_and(|value| matches!(value.kind(), ValueKind::Bool(true)))
        {
            return None;
        }
        let doc = Value::Num(owner as f64);
        let _ = host_call_trust(ctx, "parserEnterMarkupConstruction", &[doc]);
        let result = (|| {
            // HTML #create-an-element-for-the-token calls a checkpoint with
            // no author stack, before construction. Nested document.write
            // remains inside the calling script's stack.
            self.apply_effects(ctx);
            if empty_stack && ctx.has_pending_jobs() {
                let _ = ctx.run_microtasks_interruptible();
            }
            if self.aborted.get() {
                return None;
            }
            let entries: Vec<_> = attrs
                .iter()
                .map(|attr| {
                    let ns = if attr.name.ns.is_empty() {
                        Value::Null
                    } else {
                        ctx.string(attr.name.ns.to_string())
                    };
                    let prefix = attr
                        .name
                        .prefix
                        .as_ref()
                        .map_or(Value::Null, |p| ctx.string(p.to_string()));
                    let name = ctx.string_from_engine_text(attr.name.local.to_string());
                    let value = ctx.string_from_engine_text(attr.value.to_string());
                    ctx.make_array(vec![ns, prefix, name, value])
                })
                .collect();
            let attrs = ctx.make_array(entries);
            let [doc, registry, local, is] = arguments;
            let prefix = name
                .prefix
                .as_ref()
                .map_or(Value::Null, |p| ctx.string_from_engine_text(p.to_string()));
            let mut result = host_call_trust(
                ctx,
                "constructParserDefinedElement",
                &[
                    doc,
                    registry,
                    local,
                    is,
                    attrs,
                    Value::Bool(empty_stack),
                    prefix,
                ],
            )
            .ok()?;
            // Web IDL #construct-a-callback-function and HTML
            // #clean-up-after-running-script: leave the JS call before
            // the checkpoint. Validation of the constructor's return
            // value and each subsequent attribute callback resume here.
            // The throw-on-dynamic-markup-insertion counter is still up.
            while empty_stack && result.is_callable() {
                if ctx.has_pending_jobs() {
                    let _ = ctx.run_microtasks_interruptible();
                }
                result = ctx.invoke(result, Value::Undefined, &[]).ok()?;
            }
            Some(result.as_num_opt()? as usize)
        })();
        let _ = host_call_trust(
            ctx,
            "parserLeaveMarkupConstruction",
            &[Value::Num(owner as f64)],
        );
        let node = result?;
        if !document.borrow().is_valid(node) {
            return None;
        }
        // Constructor and attribute reactions can register an observer
        // before the tree builder inserts their element.
        self.tree.set_observer_kinds(Self::observed_mutations(ctx));
        self.tree.set_constructed_node(Some(node));
        Some(node)
    }

    fn feed_write(&self, ctx: &mut Ctx<'_>, text: StrTendril) {
        // Writes from another task while a written script is pending are
        // appended at the ambient insertion point. Writes by the pending
        // script itself instead go before the input that follows it.
        if self.script_created && self.insertion_depth.get() == 0 && self.paused() {
            self.input.push_back(text);
            return;
        }
        let written = BufferQueue::default();
        let input = if self.resident.is_some() && self.insertion_depth.get() == 0 {
            // A resident parser can yield between tasks with earlier input
            // still queued. An ambient write follows that earlier input.
            &self.input
        } else {
            &written
        };
        input.push_back(text);
        while !self.aborted.get() && self.blocked.borrow().is_none() {
            let boundary = self.step(ctx, input, false);
            match boundary {
                Boundary::Effects => {}
                Boundary::Script(node) => {
                    self.prepare_script(ctx, node, input);
                    // A nested inline classic can run inside document.write.
                    // A pending external script (or a style-blocked classic)
                    // instead pauses all nested parsing until the stack unwinds.
                    let has_sheet = ctx
                        .host::<HostState>()
                        .is_some_and(|state| self.has_blocking_sheet(state));
                    let inline = !has_sheet
                        && self.blocked.borrow().as_ref().is_some_and(|script| {
                            matches!(&script.source, BlockedSource::Inline(_))
                        });
                    if inline {
                        let script = self.blocked.borrow_mut().take().expect("inline script");
                        let _insertion = self.insertion_point();
                        if let BlockedSource::Inline(source) = script.source {
                            host_eval_inline_classic(
                                ctx,
                                script.node,
                                "written script",
                                source,
                                true,
                            );
                        }
                    }
                }
                Boundary::InputNeeded => return,
            }
        }
        if self.aborted.get() {
            return;
        }
        // Each recursive caller contributes the text left before its own
        // insertion point, from the innermost caller outward. Writes made
        // while a script is pending follow earlier text at that point.
        let mut tail = self.written_tail.borrow_mut();
        while let Some(piece) = written.pop_front() {
            tail.push(piece);
        }
    }

    fn restore_written_input(&self) {
        for piece in self.written_tail.borrow_mut().drain(..).rev() {
            self.input.push_front(piece);
        }
    }

    fn apply_effects(&self, ctx: &mut Ctx<'_>) {
        self.apply_document_effects(ctx, true);
    }

    fn apply_document_effects(&self, ctx: &mut Ctx<'_>, active: bool) {
        let effects = self.tree.take_effects();
        if effects.is_empty() {
            return;
        }
        // A platform call can allocate or execute JS. Retain all pending
        // effect targets until their ordered batch is consumed.
        let _leases: Vec<_> = if let Some(state) = ctx.host_mut::<HostState>() {
            let mut nodes = HashSet::new();
            for effect in &effects {
                match effect {
                    Effect::Base | Effect::MetaRefresh(_) | Effect::SlotChange => {}
                    Effect::Link(node)
                    | Effect::ScriptChildren(node)
                    | Effect::Details(node)
                    | Effect::SelectInserted(node)
                    | Effect::Nonce(node)
                    | Effect::WindowHandler(node, _)
                    | Effect::Image(node)
                    | Effect::Frame(node)
                    | Effect::StyleClosed(node)
                    | Effect::MediaCreated(node)
                    | Effect::MediaClosed(node)
                    | Effect::FragmentTemplate(node)
                    | Effect::FragmentReaction(node, _)
                    | Effect::FormId(node)
                    | Effect::CustomInserted(node) => {
                        nodes.insert(*node);
                    }
                    Effect::PatchRemove(ids, documents) => {
                        nodes.extend(ids.iter().copied());
                        if let Some((scope, parser)) = documents {
                            nodes.extend([*scope, *parser]);
                        }
                    }
                    Effect::SelectParsed(select, pairs) => {
                        nodes.insert(*select);
                        nodes.extend(pairs.iter().copied());
                    }
                    Effect::Mutation(mutation) => {
                        nodes.extend(mutation.ancestors.iter().copied());
                        if let MutationKind::Child {
                            node,
                            previous,
                            next,
                            ..
                        } = mutation.kind
                        {
                            nodes.insert(node);
                            nodes.extend(previous);
                            nodes.extend(next);
                        }
                    }
                }
            }
            nodes
                .into_iter()
                .map(|node| {
                    state.dom_gc.start_resource(node);
                    state.dom_gc.resource_lease(node)
                })
                .collect()
        } else {
            Vec::new()
        };
        for effect in effects {
            if self.aborted.get() {
                break;
            }
            // An inactive Document has no navigable, linked resource
            // pipeline or Window load to drive. Its DOM observers, option
            // state and disclosure groups still see each parsed token.
            if !active
                && !matches!(
                    effect,
                    Effect::Mutation(_)
                        | Effect::SlotChange
                        | Effect::SelectInserted(_)
                        | Effect::SelectParsed(..)
                        | Effect::Details(_)
                        | Effect::FormId(_)
                        | Effect::PatchRemove(..)
                )
            {
                continue;
            }
            match effect {
                Effect::SlotChange => {
                    let _ = host_call_trust(ctx, "parserSlotChange", &[]);
                }
                Effect::Mutation(mutation) => deliver_mutation(ctx, mutation),
                Effect::PatchRemove(ids, documents) => {
                    let removed = host_ids_array(ctx, ids);
                    let id = |doc: usize| Value::Num(doc as f64);
                    let (scope, parser) =
                        documents.map_or((Value::Null, Value::Null), |(s, p)| (id(s), id(p)));
                    let _ = host_call_trust(ctx, "parserPatchRemove", &[removed, scope, parser]);
                }
                Effect::FragmentTemplate(node) => {
                    let _ =
                        host_call_trust(ctx, "parserTemplateUpgrade", &[Value::Num(node as f64)]);
                }
                Effect::FragmentReaction(node, added) => {
                    let _ = host_call_trust(
                        ctx,
                        "parserFragmentReaction",
                        &[Value::Num(node as f64), Value::Bool(added)],
                    );
                }
                Effect::FormId(node) => {
                    let _ = host_call_trust(ctx, "parserFormId", &[Value::Num(node as f64)]);
                }
                Effect::CustomInserted(node) => {
                    let _ =
                        host_call_trust(ctx, "parserCustomInserted", &[Value::Num(node as f64)]);
                }

                Effect::WindowHandler(node, attr) => {
                    parser_window_handler(ctx, node, &attr);
                }
                Effect::Nonce(node) => {
                    let _ = host_call_trust(ctx, "hideConnectedNonce", &[Value::Num(node as f64)]);
                }
                Effect::SelectInserted(node) => {
                    let _ = host_call_trust(ctx, "parserSelectStep", &[Value::Num(node as f64)]);
                }
                Effect::SelectParsed(select, pairs) => {
                    let copies = host_ids_array(ctx, pairs);
                    let _ = host_call_trust(
                        ctx,
                        "parserSelectStep",
                        &[Value::Num(select as f64), copies],
                    );
                }
                Effect::Details(node) => {
                    let _ =
                        host_call_trust(ctx, "processDetailsChanges", &[Value::Num(node as f64)]);
                }
                Effect::Base => {
                    if self.child_context.is_some() {
                        // The child resolves its base through its own Document.
                        // The top-level actor's fetch base never follows it.
                        let _ = host_call_trust(ctx, "parserBaseChanged", &[]);
                    } else if let Some(base) = host_call_trust(ctx, "parserBaseChanged", &[])
                        .ok()
                        .and_then(|value| ctx.coerce_string(&value).ok())
                        .and_then(|value| url::Url::parse(value.as_ref()).ok())
                        && let Some(state) = ctx.host_mut::<HostState>()
                        && let Some(response_url) =
                            state.window_request_urls.get(&state.top_context)
                    {
                        state
                            .dom
                            .borrow_mut()
                            .set_buffered_document_base(response_url.clone(), base.clone());
                        state.base = base;
                    }
                }
                Effect::MetaRefresh(content) => {
                    register_meta_refresh(ctx, self.document, &content);
                }
                Effect::Link(node) => {
                    let dom = host_dom(ctx);
                    if dom.borrow().tag_name(node) == Some("link") {
                        dom.borrow().process_render_link(node);
                    }
                    if dom.borrow().is_style_pi(node) {
                        let updates = dom.borrow_mut().take_instruction_updates();
                        process_instruction_updates(ctx, updates, Some(node));
                    } else {
                        let _ = host_call_trust(ctx, "parserLoadLink", &[Value::Num(node as f64)]);
                    }
                    if let Some(state) = ctx.host::<HostState>()
                        && let Some(request) = state.link_stylesheet_requests.pending.get(&node)
                        && can_block_script(&state.dom.borrow(), self.document, node)
                    {
                        self.note_sheet(
                            &state.dom.borrow(),
                            BlockingSheet::Link {
                                node,
                                serial: request.request,
                            },
                        );
                    }
                }
                Effect::ScriptChildren(node) => {
                    let _ = host_call_trust(
                        ctx,
                        "parserScriptChildrenChanged",
                        &[Value::Num(node as f64)],
                    );
                }
                Effect::StyleClosed(node) => {
                    let dom = host_dom(ctx);
                    let mut dom = dom.borrow_mut();
                    dom.note_parser_style_block(node);
                    if can_block_script(&dom, self.document, node) {
                        self.note_sheet(&dom, BlockingSheet::Style(node));
                    }
                }
                Effect::Frame(node) => {
                    if self.child_context.is_some()
                        && !self.script_created
                        && self.insertion_depth.get() == 0
                        && let Some(state) = ctx.host_mut::<HostState>()
                    {
                        state
                            .service_workers
                            .prefetched_frames
                            .parser_child(&state.dom.borrow(), node);
                    }
                    let _ = host_call_trust(ctx, "parserFrameInserted", &[Value::Num(node as f64)]);
                }
                Effect::Image(node) => {
                    let ids = ctx.make_array(vec![Value::Num(node as f64)]);
                    let _ = host_call_trust(ctx, "startCreatedImages", &[ids]);
                }
                Effect::MediaCreated(node) | Effect::MediaClosed(node) => {
                    let method = if matches!(effect, Effect::MediaCreated(_)) {
                        "parserMediaCreated"
                    } else {
                        "parserMediaPopped"
                    };
                    let ids = ctx.make_array(vec![Value::Num(node as f64)]);
                    let _ = host_call_trust(ctx, method, &[ids]);
                }
            }
        }
    }

    fn note_sheet(&self, dom: &Dom, sheet: BlockingSheet) {
        self.blocking_sheets.borrow_mut().push(sheet);
        if let BlockingSheet::Style(node) = sheet
            && crate::js::resource_render_blocking(dom, node, true, 0)
        {
            dom.block_render_resource(node, crate::dom::render_blocking::Resource::Style, true);
        }
    }

    fn has_blocking_sheet(&self, state: &HostState) -> bool {
        let sheets = &self.blocking_sheets;
        let dom = state.dom.borrow();
        let mut sheets = sheets.borrow_mut();
        sheets.retain(|sheet| match *sheet {
            BlockingSheet::Link { node, serial } => state
                .link_stylesheet_requests
                .pending
                .get(&node)
                .is_some_and(|request| {
                    request.request == serial
                        && request.is_current(&dom, node)
                        && can_block_script(&dom, self.document, node)
                }),
            BlockingSheet::Style(node) => {
                can_block_script(&dom, self.document, node)
                    && dom
                        .critical_subresources(node, &|url| {
                            state
                                .in_flight_imports
                                .get(&self.document)
                                .is_some_and(|requests| requests.contains(url))
                        })
                        .keyword()
                        == "pending"
            }
        });
        !sheets.is_empty()
    }

    fn prepare_script(&self, ctx: &mut Ctx<'_>, node: usize, input: &BufferQueue) {
        let edited = self.tree.take_script_changed(node);
        let dom = host_dom(ctx);
        let initial_kind = {
            let mut dom = dom.borrow_mut();
            let Some(kind) = dom.prepare_document_script(node, self.document) else {
                return;
            };
            kind
        };
        let Ok(source) = host_call_trust(
            ctx,
            "prepareParserScript",
            &[Value::Num(node as f64), Value::Bool(edited)],
        ) else {
            return;
        };
        if !matches!(source.kind(), ValueKind::Bool(true)) && source.as_engine_text().is_none() {
            return;
        }
        // A default policy is author code. It can move the element or
        // change its type, src or scheduling attributes before preparation.
        let (kind, asynchronous, defer, inline) = {
            let dom = dom.borrow();
            let kind = if edited {
                if dom.owner_document(node) != Some(self.document) {
                    return;
                }
                let Some(kind) = dom.preparable_script(node) else {
                    return;
                };
                kind
            } else {
                initial_kind
            };
            if kind == ScriptKind::Suppressed {
                return;
            }
            let module = kind == ScriptKind::Module;
            let src = dom.script_source(node).is_some();
            let asynchronous =
                (src || module) && dom.get_attribute_ns(node, None, "async").is_some();
            (
                kind,
                asynchronous,
                !asynchronous
                    && (module || (src && dom.get_attribute_ns(node, None, "defer").is_some())),
                (kind == ScriptKind::Classic && !src).then(|| {
                    source
                        .as_text()
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|| dom_text_out(&dom.child_text_content(node)).into_owned())
                }),
            )
        };
        if inline.is_none() {
            if let Err(error) = host_run_injected_script(
                ctx,
                Value::Undefined,
                &[Value::Num(node as f64), Value::Bool(true), source],
            ) {
                let message = describe_throw(ctx, error, "prepare parser script");
                host_push_injected_error(ctx, message);
                return;
            }
            if kind.is_metadata() {
                return;
            }
            if defer {
                self.deferred.borrow_mut().push_back(node);
            }
            if defer || asynchronous {
                return;
            }
        }
        if inline.is_none() && !self.stopped() {
            self.speculation
                .start(ctx, &self.tree, self.document, input);
        }
        let Some(state) = ctx.host_mut::<HostState>() else {
            return;
        };
        state.dom_gc.start_resource(node);
        self.blocked.borrow_mut().replace(BlockedScript {
            node,
            source: inline.map_or(BlockedSource::External, BlockedSource::Inline),
            _lease: state.dom_gc.resource_lease(node),
        });
    }
}

pub(super) struct InsertionPoint<'a>(&'a BufferedParser);
impl Drop for InsertionPoint<'_> {
    fn drop(&mut self) {
        self.0.insertion_depth.set(self.0.insertion_depth.get() - 1);
    }
}

fn deliver_mutation(ctx: &mut Ctx<'_>, mutation: Mutation) {
    let ids = ctx.make_array(
        mutation
            .ancestors
            .into_iter()
            .map(|id| Value::Num(id as f64))
            .collect(),
    );
    let optional_id = |id: Option<usize>| id.map_or(Value::Null, |id| Value::Num(id as f64));
    let (kind, value, other, next) = match mutation.kind {
        MutationKind::Child {
            node,
            added,
            previous,
            next,
        } => (
            if added { "insert" } else { "remove" },
            Value::Num(node as f64),
            optional_id(previous),
            optional_id(next),
        ),
        MutationKind::Data { old } => (
            "data",
            ctx.string_from_engine_text(&old),
            Value::Null,
            Value::Null,
        ),
        MutationKind::Attribute { local, namespace } => (
            "attribute",
            ctx.string(local),
            namespace.map_or(Value::Null, |ns| ctx.string(ns)),
            Value::Null,
        ),
    };
    let kind = ctx.string(kind.to_string());
    let _ = host_call_trust(
        ctx,
        "parserMutation",
        &[
            kind,
            Value::Num(mutation.target as f64),
            ids,
            value,
            other,
            next,
        ],
    );
}

struct RestoreCallback<'a>(&'a Cell<bool>, bool);

impl Drop for RestoreCallback<'_> {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

/// HTML 'contributes a script-blocking style sheet'. Only the parser's
/// own Document and parser-created candidates can block its later scripts.
fn can_block_script(dom: &Dom, document: usize, node: usize) -> bool {
    // HTML #a-style-sheet-that-is-blocking-scripts: the corresponding
    // rules also apply to parser-created xml-stylesheet instructions.
    if dom.is_style_pi(node) {
        return dom.owner_document(node) == Some(document) && dom.instruction_blocks_script(node);
    }
    dom.owner_document(node) == Some(document)
        && dom.is_dom_connected(node)
        && !dom.in_shadow_tree(node)
        && dom.attr(node, "disabled").is_none()
        && dom
            .attr(node, "media")
            .is_none_or(|media| media.is_empty() || dom.media_matches_for(node, media))
        && !dom.attr(node, "rel").is_some_and(|rel| {
            rel.split_ascii_whitespace()
                .any(|word| word.eq_ignore_ascii_case("alternate"))
        })
}

#[derive(Clone, Copy)]
struct ParserOwner {
    context: u64,
    document: usize,
    child: bool,
}

fn parser_owner(ctx: &Ctx<'_>, doc: Option<f64>) -> Option<ParserOwner> {
    let state = ctx.host::<HostState>()?;
    let context = ctx.host_job_context();
    let dom = state.dom.borrow();
    let document = doc? as usize;
    if Some(document as f64) != doc || !dom.is_valid(document) {
        return None;
    }
    let child = context != state.top_context;
    // A same-origin Window can survive the initial navigation. Validate the
    // current native Document in addition to its Realm's settings token.
    if child {
        let frame = dom.node(document).parent?;
        if !dom.is_connected(frame)
            || state.frame_contexts.get(&frame) != Some(&context)
            || dom.frame_document(frame) != Some(document)
        {
            return None;
        }
    } else if document != dom.document() {
        return None;
    }
    Some(ParserOwner {
        context,
        document,
        child,
    })
}

impl ParserOwner {
    fn child(self) -> Option<(u64, usize)> {
        self.child.then_some((self.context, self.document))
    }

    fn parser(self, state: &HostState) -> Option<&Rc<BufferedParser>> {
        match self.child() {
            Some(key) => state.parser.child_writers.get(&key),
            None => state.parser.buffered.as_ref(),
        }
    }
}

fn document_parser(ctx: &Ctx<'_>, doc: Option<f64>) -> Option<Rc<BufferedParser>> {
    parser_owner(ctx, doc)?
        .parser(ctx.host::<HostState>()?)
        .cloned()
}

fn retire_writer(state: &mut HostState, previous: &Rc<BufferedParser>) {
    if previous.child_context.is_some() && !previous.script_created {
        state
            .service_workers
            .prefetched_frames
            .finish_parsing(previous.document);
    }
    previous.abort();
    discard_resident_scripts(state, previous);
    state
        .parser
        .retired
        .retain(|retired| retired.strong_count() > 0);
    state.parser.retired.push(Rc::downgrade(previous));
}

/// Clear a reused or released frame settings context's writer before a
/// later Document can share that context.
pub(in crate::trust_js_backend) fn retire_child_writer(
    state: &mut HostState,
    context: u64,
) -> bool {
    let key = state
        .parser
        .child_writers
        .keys()
        .find(|key| key.0 == context)
        .copied();
    if let Some(previous) = key.and_then(|key| state.parser.child_writers.remove(&key)) {
        let active = !previous.ended.get() && !previous.stopped();
        retire_writer(state, &previous);
        active
    } else {
        false
    }
}

pub(in crate::trust_js_backend) fn start_child_load_delay(
    state: &HostState,
    context: u64,
    node: usize,
) -> Option<ChildLoadDelay> {
    if context == state.top_context || state.parser.child_writers.is_empty() {
        return None;
    }
    let document = state.dom.borrow().owner_document(node)?;
    let parser = state.parser.child_writers.get(&(context, document))?;
    let pending = parser.child_load_delays.as_ref()?;
    pending.fetch_add(1, Ordering::Relaxed);
    Some(ChildLoadDelay {
        pending: pending.clone(),
        document,
    })
}

/// WHATWG HTML c4aab9ee #stream-html and #run-a-fragment-parser.
/// A write appends input independently of stepping the tokenizer. This lets
/// a blocked parser, or a reentrant write, queue more input without taking
/// a second mutable borrow of the tree builder. Never run the document
/// parser's readiness or stylesheet waits for a fragment.
pub(in crate::trust_js_backend) fn host_stream_html<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let Some(token) = args.get(2) else {
        return Ok(Value::Bool(false));
    };
    let Some(identity) = token.as_obj().map(|o| o.addr()) else {
        return Ok(Value::Bool(false));
    };
    let op = args.get(3).and_then(Value::as_num_opt).unwrap_or(-1.) as i32;
    let dom = host_dom(ctx);
    if op == 0 {
        let filter = host_parser_filter(ctx, args, 4)?;
        let flags = args.get(5).and_then(Value::as_num_opt).unwrap_or(0.) as u8;
        let (target, reference, document) = {
            let dom = dom.borrow();
            let Some(target) = host_arg_node(&dom, args, 0) else {
                return Ok(Value::Bool(false));
            };
            (
                target,
                host_arg_node(&dom, args, 1),
                dom.owner_document(target).unwrap_or(target),
            )
        };
        let Some(tree) = DocumentParser::fragment(
            dom.clone(),
            target,
            reference,
            flags & 1 != 0,
            flags & 2 != 0,
            filter,
        ) else {
            return Ok(Value::Bool(false));
        };
        let owner = hold_weakly(ctx, token);
        let child_context = parser_owner(ctx, Some(document as f64))
            .and_then(|p| p.child())
            .map(|(id, _)| id);
        let parser = BufferedParser::with_tree(
            tree,
            Rc::as_ptr(&dom) as usize,
            document,
            child_context,
            BufferQueue::default(),
            true,
            None,
            None,
        );
        ctx.host_mut::<HostState>()
            .expect("DOM host")
            .parser
            .fragments
            .insert(identity, (owner, Rc::new(parser)));
        return Ok(Value::Bool(true));
    }
    if matches!(op, 5..=7) {
        let Some(node) = host_arg_node(&dom.borrow(), args, 4) else {
            return Ok(Value::Bool(false));
        };
        if op == 5 {
            let owner = hold_weakly(ctx, token);
            let state = ctx.host_mut::<HostState>().expect("DOM host");
            state
                .parser
                .fragment_deferred
                .insert(node, DeferredFragmentScript { owner, task: None });
        } else {
            let state = ctx.host_mut::<HostState>().expect("DOM host");
            if op == 7 {
                state.parser.abandoned.insert(node);
            }
            if let Some(DeferredFragmentScript {
                task: Some(task), ..
            }) = state.parser.fragment_deferred.remove(&node)
                && let Some(events) = &state.task_events
            {
                let _ = events.send(*task);
            }
        }
        return Ok(Value::Undefined);
    }
    let Some(parser) = ctx
        .host::<HostState>()
        .and_then(|state| state.parser.fragments.get(&identity))
        .map(|(_, p)| p.clone())
    else {
        return Ok(Value::Bool(false));
    };
    match op {
        1 => {
            let text = host_arg_string(ctx, args, 4);
            if !text.is_empty() {
                parser.input.push_back(StrTendril::from(text.as_str()));
            }
            return Ok(Value::Undefined);
        }
        2 => parser.close_requested.set(true),
        3 => {}
        8 => {
            let Some(node) = host_arg_node(&dom.borrow(), args, 4) else {
                return Ok(Value::Bool(false));
            };
            return Ok(Value::Bool(parser.tree.take_script_changed(node)));
        }
        4 => {
            parser.abort_stream();
            ctx.host_mut::<HostState>()
                .unwrap()
                .parser
                .fragments
                .remove(&identity);
            return Ok(Value::Undefined);
        }
        _ => return Ok(Value::Bool(false)),
    }
    loop {
        if parser.aborted.get() || parser.tree.fragment_invalid() {
            return Ok(Value::Bool(false));
        }
        let kinds = BufferedParser::observed_mutations(ctx);
        parser.tree.set_observer_kinds(kinds);
        let boundary = if kinds & PARSER_CUSTOM_ELEMENT != 0 {
            parser
                .tree
                .step_with_element_creation(&parser.input, |step| {
                    if matches!(step, ElementHookStep::AfterPlacement) {
                        let _callback = parser.protect_callback();
                        parser.apply_effects(ctx);
                    }
                    None
                })
        } else {
            parser.tree.step(&parser.input)
        };
        parser.apply_effects(ctx);
        if parser.aborted.get() || parser.tree.fragment_invalid() {
            return Ok(Value::Bool(false));
        }
        match boundary {
            Boundary::Effects => continue,
            Boundary::Script(script) => return Ok(Value::Num(script as f64)),
            Boundary::InputNeeded => {
                if !parser.close_requested.get() {
                    return Ok(Value::Null);
                }
                parser.tree.end();
                parser.apply_effects(ctx);
                if parser.tree.fragment_invalid() {
                    return Ok(Value::Bool(false));
                }
                ctx.host_mut::<HostState>()
                    .unwrap()
                    .parser
                    .fragments
                    .remove(&identity);
                return Ok(Value::Bool(true));
            }
        }
    }
}

fn document_open_targets(ctx: &Ctx<'_>, root: usize) -> Vec<usize> {
    let state = ctx.host::<HostState>().expect("current Document");
    let mut dom = state.dom.borrow_mut();
    let mut wrappers = Vec::new();
    for id in dom.shadow_including_subtree(root) {
        // The arena also contains the Documents of descendant
        // navigables, which are separate DOM trees.
        if (id == root || dom.owner_document(id) == Some(root))
            && (dom.deactivate_handler_attributes(id) || state.dom_gc.listener_nodes.contains(&id))
        {
            wrappers.push(id);
        }
    }
    wrappers
}

// HTML #document-open-steps and #document-write-steps also apply to
// Documents without a browsing context. Keep a tokenizer across writes,
// owned by a private token in the Document's slots. The weak stream table
// already traces parser handles conditionally on that token. Neither a
// new Window nor a permanently rooted Document is needed.
fn open_inactive_stream<'s>(
    ctx: &mut Ctx<'s>,
    args: &[Value<'s>],
    token: &Value<'s>,
    identity: usize,
) -> Result<Value<'s>, Value<'s>> {
    let dom = host_dom(ctx);
    let Some(document) = host_arg_node(&dom.borrow(), args, 0)
        .filter(|&id| matches!(dom.borrow().node(id).data, NodeData::Document))
    else {
        return Ok(Value::Bool(false));
    };
    let allow_roots = matches!(args.get(3).map(Value::kind), Some(ValueKind::Bool(true)));
    let owner = hold_weakly(ctx, token);
    let tree = DocumentParser::document_stream(dom.clone(), document, false, allow_roots);
    let parser = BufferedParser::with_tree(
        tree,
        Rc::as_ptr(&dom) as usize,
        document,
        None,
        BufferQueue::default(),
        true,
        None,
        None,
    );
    if let Some((_, old)) = ctx
        .host_mut::<HostState>()
        .unwrap()
        .parser
        .fragments
        .insert(identity, (owner, Rc::new(parser)))
    {
        old.abort_stream();
    }
    let nodes = document_open_targets(ctx, document);
    Ok(host_ids_array(ctx, nodes))
}

fn run_inactive_stream(ctx: &mut Ctx<'_>, identity: usize, text: Option<String>) -> bool {
    let Some(parser) = ctx
        .host::<HostState>()
        .and_then(|state| state.parser.fragments.get(&identity))
        .map(|(_, p)| p.clone())
    else {
        return false;
    };
    if parser.stopped() || parser.ended.get() {
        return false;
    }
    if let Some(text) = text {
        parser.input.push_back(StrTendril::from(text.as_str()));
    } else {
        parser.close_requested.set(true);
    }
    // No synchronous constructor/script execution or microtask checkpoint
    // on this path. A disabled script reaches "already started" before
    // preparation stops (HTML #script-processing-noscript).
    parser
        .tree
        .set_observer_kinds(BufferedParser::observed_mutations(ctx) & !PARSER_CUSTOM_ELEMENT);
    while !parser.stopped() {
        let boundary = parser.tree.step(&parser.input);
        parser.apply_document_effects(ctx, false);
        match boundary {
            Boundary::Effects => (),
            Boundary::Script(node) => {
                parser.tree.take_script_changed(node);
                let dom = host_dom(ctx);
                let mut dom = dom.borrow_mut();
                if dom.prepare_parser_script(node).is_some() {
                    dom.mark_script_started(node);
                }
            }
            Boundary::InputNeeded => break,
        }
    }
    if !parser.stopped() && parser.close_requested.get() && !parser.ended.replace(true) {
        parser.tree.end();
        parser.apply_document_effects(ctx, false);
        let streams = &mut ctx.host_mut::<HostState>().unwrap().parser.fragments;
        if streams
            .get(&identity)
            .is_some_and(|(_, p)| Rc::ptr_eq(p, &parser))
        {
            streams.remove(&identity);
        }
    }
    true
}

pub(in crate::trust_js_backend) fn host_buffered_parser_open<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    if let Some(identity) = args.get(2).and_then(Value::as_obj).map(|o| o.addr()) {
        return open_inactive_stream(ctx, args, &args[2], identity);
    }
    if let Some(source) = args.get(2).and_then(Value::as_engine_text) {
        let pending = args.get(4).and_then(Value::as_num_opt).map(|prefix| {
            (
                host_arg_encoding(ctx, args, 3),
                prefix as usize,
                args.get(5).and_then(Value::as_engine_text),
            )
        });
        // Navigation EOF is implicit. document.close() must not end this
        // parser. Only execution of its blocking scripts defines an
        // insertion point for document.write().
        let state = ctx.host_mut::<HostState>().expect("DOM host");
        let owner = {
            let dom = state.dom.borrow();
            host_arg_node(&dom, args, 0).and_then(|document| {
                let frame = dom.node(document).parent?;
                let context = *state.frame_contexts.get(&frame)?;
                (dom.frame_document(frame) == Some(document)).then_some((context, document))
            })
        };
        let Some(key) = owner else {
            return Ok(Value::Bool(false));
        };
        let stream = args
            .get(6)
            .and_then(Value::as_num_opt)
            .and_then(|id| frame_input::Reader::begin(state, id as usize, key));
        let mut parser =
            BufferedParser::new(state.dom.clone(), Some(key), &source, false, true, None);
        if let Some((input, abort)) = stream {
            parser.frame_input = Some(input);
            parser.source_abort = Some(abort);
        } else {
            parser.close_requested.set(true);
        }
        let parser = Rc::new(parser);
        if let Some((initial, prefix, tail)) = pending {
            parser
                .tree
                .defer_encoding_change(&parser.input, initial, prefix, tail.as_deref());
        }
        if let Some(old) = state.parser.child_writers.insert(key, parser) {
            retire_writer(state, &old);
        }
        return Ok(Value::Bool(true));
    }
    let Some(owner) = parser_owner(ctx, args.first().and_then(Value::as_num_opt)) else {
        return Ok(Value::Bool(false));
    };
    let state = ctx.host::<HostState>().expect("current Document");
    let resident = if owner.child {
        state.task_events.is_some()
    } else {
        state.parser.resident_allowed
    };
    let implicit = args
        .get(1)
        .is_some_and(|value| matches!(value.kind(), ValueKind::Bool(true)));
    if implicit {
        let suppress = if owner.child {
            state
                .parser
                .child_destructive_writes
                .contains_key(&owner.context)
        } else {
            state.parser.ignore_destructive_writes != 0
        };
        if suppress {
            return Ok(Value::Null);
        }
    }
    let previous = owner.parser(state);
    // A nested parser script's open is ignored. Replacing the parser leaves
    // the Document's separate "active parser was aborted" state alone.
    // A parser that is presenting a prebuilt snapshot has no tokenizer
    // to suspend here. A standalone Document still supports a synchronous
    // stream in embedders without a resident event loop.
    if !owner.child && state.parser.active && previous.is_none() {
        return Ok(Value::Bool(false));
    }
    if (!owner.child && state.parser.aborted)
        || previous
            .as_ref()
            .is_some_and(|parser| parser.stopped() || parser.insertion_depth.get() > 0)
    {
        return Ok(Value::Null);
    }
    // #document-open-steps. Only after the parser and destructive-write
    // guards, stop an ongoing navigation ID. Abort handlers can themselves
    // remove the frame, open a stream or replace the active document.
    if matches!(args.get(2).map(Value::kind), Some(ValueKind::Bool(true))) {
        stop_loading_navigable(ctx, owner.context);
        if parser_owner(ctx, args.first().and_then(Value::as_num_opt)).is_none() {
            return Ok(Value::Null);
        }
    }
    let state = ctx.host_mut::<HostState>().expect("current Document");
    if let Some(previous) = owner.parser(state).cloned() {
        retire_writer(state, &previous);
    }
    let writer = Rc::new(BufferedParser::new(
        state.dom.clone(),
        owner.child(),
        "",
        true,
        resident,
        None,
    ));
    if let Some(key) = owner.child() {
        state.parser.child_writers.insert(key, writer);
    } else {
        state.parser.buffered = Some(writer);
        state.parser.active = true;
        state.parser.position = None;
        state.parser.watermark = 0;
    }

    let nodes = document_open_targets(ctx, owner.document);
    Ok(host_ids_array(ctx, nodes))
}

pub(in crate::trust_js_backend) fn host_buffered_parser_reset<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    if args.get(2).is_some_and(|v| v.as_obj().is_some()) {
        let dom = host_dom(ctx);
        let mut dom = dom.borrow_mut();
        if let Some(document) = host_arg_node(&dom, args, 0) {
            dom.reset_document_mode(document);
        }
        return Ok(Value::Undefined);
    }
    let Some(owner) = parser_owner(ctx, args.first().and_then(Value::as_num_opt)) else {
        return Ok(Value::Undefined);
    };
    if owner
        .parser(ctx.host::<HostState>().expect("current Document"))
        .is_some_and(|parser| parser.script_created)
    {
        let url = host_call_trust(ctx, "parserRefreshDocumentURL", &[])
            .ok()
            .and_then(|value| ctx.coerce_string(&value).ok())
            .and_then(|value| url::Url::parse(value.as_ref()).ok());
        let base = args
            .get(1)
            .and_then(Value::as_text)
            .and_then(|value| url::Url::parse(value.as_ref()).ok());
        let state = ctx.host_mut::<HostState>().expect("current Document");
        let mut dom = state.dom.borrow_mut();
        dom.reset_document_mode(owner.document);
        if let Some(url) = url {
            if owner.child {
                // Native relative resource resolution uses the child's
                // fallback base independently of the top-level Document.
                dom.set_child_writer_document_base(
                    owner.document,
                    base.unwrap_or_else(|| url.clone()),
                );
                state.window_request_urls.insert(owner.context, url);
            } else {
                let fallback = base.unwrap_or_else(|| url.clone());
                dom.set_buffered_document_base(fallback.clone(), fallback.clone());
                state.base = fallback;
            }
        }
    }
    Ok(Value::Undefined)
}

pub(in crate::trust_js_backend) fn host_buffered_parser_write<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    if let Some(identity) = args.get(2).and_then(Value::as_obj).map(|o| o.addr()) {
        let text = host_arg_string(ctx, args, 1);
        return Ok(Value::Bool(run_inactive_stream(ctx, identity, Some(text))));
    }
    let Some(parser) = document_parser(ctx, args.first().and_then(Value::as_num_opt)) else {
        return Ok(Value::Bool(false));
    };
    if parser.ended.get() || (parser.insertion_depth.get() == 0 && !parser.script_created) {
        return Ok(Value::Bool(false));
    }
    let text = host_arg_string(ctx, args, 1);
    if !parser.stopped() {
        parser.feed_write(ctx, StrTendril::from(text.as_str()));
    }
    Ok(Value::Bool(true))
}

pub(in crate::trust_js_backend) fn host_buffered_parser_close<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    if let Some(identity) = args.get(1).and_then(Value::as_obj).map(|o| o.addr()) {
        return Ok(Value::Bool(run_inactive_stream(ctx, identity, None)));
    }
    let Some(parser) = document_parser(ctx, args.first().and_then(Value::as_num_opt)) else {
        return Ok(Value::Undefined);
    };
    if parser.script_created && !parser.ended.get() && !parser.stopped() {
        parser.close_requested.set(true);
        // An explicit EOF can be observed synchronously. If a script or its
        // caller still owns pending input, that parser reaches EOF on resume.
        if !parser.paused()
            && parser.insertion_depth.get() == 0
            && parser.input.is_empty()
            && parser.written_tail.borrow().is_empty()
        {
            parser.end(ctx);
        }
    }
    Ok(Value::Undefined)
}

pub(super) fn run(
    page: &mut TrustJsPage,
    html: &str,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<TrustJsHostTask>,
    events: &tokio::sync::mpsc::Sender<PageEvt>,
    input: Option<(
        tokio::sync::mpsc::Receiver<NavigationInput>,
        tokio::task::AbortHandle,
    )>,
    refresh: crate::http::ParserRefresh,
    env: &PageEnv,
) -> bool {
    let (mut input, source_abort) =
        input.map_or((None, None), |(input, abort)| (Some(input), Some(abort)));
    let mut parser = Rc::new(BufferedParser::new(
        page.dom.clone(),
        None,
        &dom_text_in(html),
        false,
        false,
        source_abort,
    ));
    if let Some(change) = &env.encoding_change {
        let tail = change.tentative_tail.as_deref().map(dom_text_in);
        parser.tree.defer_encoding_change(
            &parser.input,
            change.initial,
            change.prefix,
            tail.as_deref(),
        );
    }
    if let Some(state) = page.engine.host_mut::<HostState>() {
        state.parser = ParserProgress {
            active: true,
            buffered: Some(parser.clone()),
            refresh: Some(refresh),
            ..ParserProgress::default()
        };
    }
    if page
        .engine
        .host::<HostState>()
        .and_then(|s| s.parser.refresh.as_ref())
        .is_some_and(|refresh| refresh.directive.is_some() || !refresh.allow_meta)
    {
        page.engine.scope(|ctx| {
            let _ = host_call_trust(ctx, "reserveDeclarativeRefresh", &[]);
        });
    }
    let result = loop {
        let result = drive(page, &parser, receiver, events, input.as_mut(), env);
        let Some(next) = page
            .engine
            .host::<HostState>()
            .and_then(|state| state.parser.buffered.as_ref())
            .filter(|next| !Rc::ptr_eq(next, &parser) && !events.is_closed())
            .cloned()
        else {
            break result;
        };
        // The writer is a different parser of this same Document. The old
        // producer was canceled in open(), and its receiver never crosses
        // the generation boundary.
        drop(input.take());
        parser = next;
        page.before_dom_content_loaded = true;
    };
    if let Some(state) = page.engine.host_mut::<HostState>() {
        state.parser.active = false;
        state.parser.buffered = None;
        state
            .parser
            .retired
            .retain(|retired| retired.strong_count() > 0);
        if !result || state.parser.aborted {
            state.parser.refresh = None;
        }
    }
    result
}

pub(in crate::trust_js_backend) fn host_meta_refresh<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let (document, content) = {
        let dom = host_dom(ctx);
        let dom = dom.borrow();
        let Some(node) = host_arg_node(&dom, args, 0) else {
            return Ok(Value::Undefined);
        };
        let Some(content) = dom.refresh_meta_content(node) else {
            return Ok(Value::Undefined);
        };
        (dom.tree_scope(node), content.to_owned())
    };
    register_meta_refresh(ctx, document, &content);
    Ok(Value::Undefined)
}

fn register_meta_refresh(ctx: &mut Ctx<'_>, root: usize, content: &str) {
    let Some((context, encoding, frontend)) = ctx.host::<HostState>().and_then(|state| {
        let dom = state.dom.borrow();
        let context = node_window_context(state, &dom, root)?;
        let frontend = root == dom.document() && state.parser.refresh.is_some();
        if frontend
            && state
                .parser
                .refresh
                .as_ref()
                .is_some_and(|r| !r.allow_meta || r.directive.is_some())
        {
            return None;
        }
        Some((context, dom.document_encoding(root), frontend))
    }) else {
        return;
    };
    let Some(document_url) = call_trust_in_context(ctx, context, "parserRefreshDocumentURL", &[])
        .and_then(|value| ctx.coerce_string(&value).ok())
        .map(|url| url.to_string())
        .and_then(|url| url::Url::parse(&url).ok())
    else {
        return;
    };
    // Use the live Document's base at insertion, after any preceding source
    // base element or same-document URL change during a blocking script.
    let base = call_trust_in_context(ctx, context, "resourceBaseURL", &[Value::Num(root as f64)])
        .and_then(|value| ctx.coerce_string(&value).ok())
        .and_then(|url| url::Url::parse(&url).ok())
        .unwrap_or_else(|| document_url.clone());
    let directive = crate::http::resolve_declarative_refresh(
        &dom_text_out(content),
        &document_url,
        &base,
        encoding,
    );
    let Some(directive) = directive else {
        return;
    };
    if frontend {
        if let Some(refresh) = ctx
            .host_mut::<HostState>()
            .and_then(|state| state.parser.refresh.as_mut())
        {
            refresh.directive = Some(directive);
            let _ = call_trust_in_context(ctx, context, "reserveDeclarativeRefresh", &[]);
        }
    } else {
        let url = ctx.string(directive.url.to_string());
        let delay = Value::Num(directive.delay.as_secs_f64() * 1000.);
        let _ = call_trust_in_context(ctx, context, "installDeclarativeRefresh", &[url, delay]);
    }
}

fn execute_inline_parser_script(
    page: &mut TrustJsPage,
    parser: &BufferedParser,
    node: usize,
    source: &str,
    checkpoint_label: &str,
) {
    let _insertion = parser.insertion_point();
    let engine = &mut page.engine;
    let run = |engine: &mut trust_js::Engine| {
        let url = engine.scope(|ctx| element_request_client_url(ctx, node));
        run_injected_classic_task(engine, node, "inline script", url.as_str(), source, None)
    };
    let result = if let Some(context) = parser.child_context {
        engine
            .host::<HostState>()
            .and_then(|state| state.window_realm(context))
            .map(|realm| engine.with_embed_realm(&realm, run))
            .transpose()
            .map_err(|error| format!("writer script Realm: {error}"))
            .and_then(|result| result.unwrap_or(Ok(())))
    } else {
        run(engine)
    };
    if let Err(error) = result {
        page.outcome.errors.push(error);
    }
    checkpoint(page, checkpoint_label);
}

fn resident_parser(state: &HostState) -> Option<&Rc<BufferedParser>> {
    state
        .parser
        .buffered
        .as_ref()
        .filter(|parser| parser.resident.is_some())
}

pub(super) fn resident_active(state: &HostState) -> bool {
    resident_parser(state).is_some()
}

pub(super) fn has_resident_writer(state: &HostState) -> bool {
    resident_active(state) || !state.parser.child_writers.is_empty()
}

enum ResidentTurn {
    Aborted,
    Parse,
    BlockingScript,
    DeferredScript,
    DomContentLoaded,
    CompleteChild,
}

fn next_resident_turn(state: &HostState, parser: &BufferedParser) -> Option<ResidentTurn> {
    let ready = parser.resident.as_ref()?.borrow();
    if parser.stopped() {
        return Some(ResidentTurn::Aborted);
    }
    if let Some(script) = parser.blocked.borrow().as_ref() {
        return (!parser.has_blocking_sheet(state)
            && (matches!(script.source, BlockedSource::Inline(_))
                || ready.contains_key(&script.node)))
        .then_some(ResidentTurn::BlockingScript);
    }
    if parser.ended.get() {
        if let Some(node) = parser.deferred.borrow().front() {
            return (ready.contains_key(node) && !parser.has_blocking_sheet(state))
                .then_some(ResidentTurn::DeferredScript);
        }
        if parser.dcl_fired.get() {
            return parser
                .child_load_delays
                .as_ref()
                .filter(|pending| pending.load(Ordering::Relaxed) == 0)
                .map(|_| ResidentTurn::CompleteChild);
        }
        return Some(ResidentTurn::DomContentLoaded);
    }
    (!parser.input.is_empty()
        || parser.close_requested.get()
        || parser
            .frame_input
            .as_ref()
            .is_some_and(frame_input::Reader::ready))
    .then_some(ResidentTurn::Parse)
}

fn next_writer_turn(
    page: &mut TrustJsPage,
    include_top: bool,
) -> Option<(Rc<BufferedParser>, ResidentTurn)> {
    // Snapshot the available turns before asking a child Realm about its
    // own pending images, sheets or subframe navigations.
    let state = page.engine.host::<HostState>()?;
    if include_top
        && let Some(parser) = resident_parser(state)
        && let Some(turn) = next_resident_turn(state, parser)
    {
        return Some((parser.clone(), turn));
    }
    let ready: Vec<_> = state
        .parser
        .child_writers
        .values()
        .filter_map(|parser| next_resident_turn(state, parser).map(|turn| (parser.clone(), turn)))
        .collect();
    ready.into_iter().find(|(parser, turn)| {
        !matches!(turn, ResidentTurn::CompleteChild)
            || page.engine.scope(|ctx| {
                let context = parser.child_context.expect("child writer");
                call_trust_in_context(ctx, context, "writerMayCompleteLoad", &[])
                    .is_some_and(|ready| ctx.to_boolean(&ready))
            })
    })
}

/// Classify only runnable writers. A pending response, a blocked script
/// or an open input stream with no data never postpones another source.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WriterReady {
    NavigationInput,
    ChildCompletion,
    Other,
}

pub(super) fn resident_runnable(page: &mut TrustJsPage) -> Option<WriterReady> {
    let (parser, turn) = next_writer_turn(page, true)?;
    Some(match turn {
        ResidentTurn::Parse if !parser.script_created => WriterReady::NavigationInput,
        ResidentTurn::DomContentLoaded | ResidentTurn::CompleteChild
            if parser.child_context.is_some() =>
        {
            WriterReady::ChildCompletion
        }
        _ => WriterReady::Other,
    })
}

/// Keep the fetch completion in its owning Document until the parser has
/// reached this script and its applicable earlier style sheets are ready.
/// Other host, rendering and input tasks continue through the resident loop.
pub(super) fn retain_resident_script(
    page: &TrustJsPage,
    task: TrustJsHostTask,
) -> Option<TrustJsHostTask> {
    let TrustJsHostTask::ResourceDone {
        context,
        node_id,
        traversable,
        kind: TrustJsResourceKind::ClassicScript | TrustJsResourceKind::ModuleScript,
        child_load_delay,
        ..
    } = &task
    else {
        return Some(task);
    };
    let Some(state) = page.engine.host::<HostState>() else {
        return Some(task);
    };
    if *traversable != selected_id(page) {
        return Some(task);
    }
    let parser = if *context == state.top_context {
        resident_parser(state)
    } else {
        // An adopted script still belongs to the parser that prepared it.
        // Its result must unblock that parser even if execution is skipped.
        child_load_delay.as_ref().and_then(|delay| {
            state
                .parser
                .child_writers
                .get(&(*context, delay.document()))
        })
    };
    let Some(parser) = parser else {
        return Some(task);
    };
    if parser.resident.is_none()
        || parser.stopped()
        || !(parser.deferred.borrow().contains(node_id)
            || parser.blocked.borrow().as_ref().is_some_and(|script| {
                script.node == *node_id && matches!(script.source, BlockedSource::External)
            }))
    {
        return Some(task);
    }
    parser
        .resident
        .as_ref()
        .unwrap()
        .borrow_mut()
        .insert(*node_id, task);
    None
}

fn discard_resident_scripts(state: &mut HostState, parser: &BufferedParser) {
    let Some(ready) = &parser.resident else {
        return;
    };
    state
        .parser
        .abandoned
        .extend(parser.deferred.borrow_mut().drain(..));
    if let Some(script) = parser.blocked.borrow_mut().take()
        && matches!(script.source, BlockedSource::External)
    {
        state.parser.abandoned.insert(script.node);
    }
    if let Some(events) = &state.task_events {
        // Let ordinary dispatch retire the pending counts and node leases.
        for (_, task) in ready.borrow_mut().drain() {
            let _ = events.send(task);
        }
    }
}

pub(super) fn run_resident_turn(page: &mut TrustJsPage) {
    if let Some((parser, turn)) = next_writer_turn(page, true) {
        run_writer_turn(page, parser, turn);
    }
}

pub(super) fn run_child_turn(page: &mut TrustJsPage) -> bool {
    let Some((parser, turn)) = next_writer_turn(page, false) else {
        return false;
    };
    run_writer_turn(page, parser, turn);
    true
}

/// HTML #read-html / #scriptTagParserResumes. A parser script in a
/// buffered response pauses tokenization inside the input task. After
/// its microtask checkpoint, consume the tail before yielding to other
/// task sources. A real wait for a sheet, script or more input yields
/// immediately. Deferred scripts, DOMContentLoaded and load have their
/// own turns. Limit long chains of inline scripts as well as effects.
fn run_writer_turn(page: &mut TrustJsPage, parser: Rc<BufferedParser>, mut turn: ResidentTurn) {
    let mut effects = 256;
    for _ in 0..32 {
        let resumable = matches!(turn, ResidentTurn::Parse | ResidentTurn::BlockingScript);
        run_writer_step(page, &parser, turn, &mut effects);
        if !resumable
            || parser.stopped()
            || parser.ended.get()
            || effects == 0
            || page.engine.has_pending_jobs()
        {
            break;
        }
        let Some(state) = page.engine.host::<HostState>() else {
            break;
        };
        // A script or its checkpoint can replace the writer or its
        // entire Realm. Never consume the old input in the replacement.
        let current = match parser.child_context {
            Some(context) => state.parser.child_writers.get(&(context, parser.document)),
            None => resident_parser(state),
        };
        if !current.is_some_and(|current| Rc::ptr_eq(current, &parser)) {
            break;
        }
        match next_resident_turn(state, &parser) {
            Some(ResidentTurn::BlockingScript) => turn = ResidentTurn::BlockingScript,
            Some(ResidentTurn::Parse) if !parser.input.is_empty() => turn = ResidentTurn::Parse,
            _ => break,
        }
    }
}

fn run_writer_step(
    page: &mut TrustJsPage,
    parser: &Rc<BufferedParser>,
    turn: ResidentTurn,
    effects: &mut usize,
) {
    let ready = parser.resident.as_ref().expect("resident writer");
    let context = parser
        .child_context
        .unwrap_or_else(|| page.engine.host_job_context());
    let child = parser
        .child_context
        .map(|context| (context, parser.document));
    match turn {
        ResidentTurn::Aborted => {
            let state = page
                .engine
                .host_mut::<HostState>()
                .expect("resident parser");
            if let Some((context, _)) = child {
                retire_child_writer(state, context);
            } else {
                discard_resident_scripts(state, parser);
                state.parser.active = false;
                state.parser.buffered = None;
                state.parser.refresh = None;
                page.lifecycle_complete = true;
            }
        }
        ResidentTurn::Parse => {
            // HTML #read-html queues a distinct task for the implicit EOF.
            if parser.input.is_empty()
                && let Some(input) = parser
                    .frame_input
                    .as_ref()
                    .and_then(frame_input::Reader::next)
            {
                match input {
                    NavigationInput::Text(text) => {
                        parser
                            .input
                            .push_back(StrTendril::from(dom_text_in(&text).as_ref()));
                    }
                    NavigationInput::Eof => parser.close_requested.set(true),
                    NavigationInput::Failed(error) => {
                        // Preserve the usable prefix and finish the document
                        // after failure instead of stranding its parent load.
                        page.outcome
                            .errors
                            .push(format!("iframe response: {error}"));
                        parser.close_requested.set(true);
                    }
                }
            }
            let eof =
                parser.close_requested.get() && (parser.script_created || parser.input.is_empty());
            let mut boundary = Boundary::InputNeeded;
            if let Err(error) =
                run_in_context_realm(&mut page.engine, context, "writer parser", |ctx| {
                    // HTML #read-html: consume the available chunk up to
                    // a script or EOF. A link admission isn't a task
                    // boundary. Bound unusually resource-heavy turns so
                    // input and repaint work can still make progress.
                    while *effects != 0 {
                        *effects -= 1;
                        boundary = parser.step(ctx, &parser.input, true);
                        if !matches!(boundary, Boundary::Effects) || parser.stopped() {
                            break;
                        }
                    }
                    Ok(())
                })
            {
                page.outcome.errors.push(error);
                parser.abort();
                return;
            }
            if let Boundary::Script(node) = boundary {
                if page.engine.has_pending_jobs() {
                    checkpoint(page, "before resident parser script");
                }
                if !parser.stopped() {
                    let _ = run_in_context_realm(
                        &mut page.engine,
                        context,
                        "prepare writer script",
                        |ctx| {
                            parser.prepare_script(ctx, node, &parser.input);
                            Ok(())
                        },
                    );
                }
            } else if matches!(boundary, Boundary::InputNeeded) && eof {
                let _ = run_in_context_realm(&mut page.engine, context, "writer EOF", |ctx| {
                    parser.end(ctx);
                    Ok(())
                });
            }
            if let Some(state) = page.engine.host::<HostState>() {
                page.base = state.base.clone();
            }
            start_style_import_fetches(page);
        }
        ResidentTurn::BlockingScript => {
            let script = parser
                .blocked
                .borrow_mut()
                .take()
                .expect("runnable blocking script");
            match script.source {
                BlockedSource::Inline(source) => {
                    execute_inline_parser_script(
                        page,
                        parser,
                        script.node,
                        &source,
                        "resident inline parser script",
                    );
                }
                BlockedSource::External => {
                    let task = ready
                        .borrow_mut()
                        .remove(&script.node)
                        .expect("ready blocking script");
                    let _insertion = parser.insertion_point();
                    ParserTasks::dispatch(page, task);
                }
            }
            if !parser.stopped() {
                parser.restore_written_input();
            }
        }
        ResidentTurn::DeferredScript => {
            let node = parser
                .deferred
                .borrow_mut()
                .pop_front()
                .expect("runnable deferred script");
            let task = ready
                .borrow_mut()
                .remove(&node)
                .expect("ready deferred script");
            ParserTasks::dispatch(page, task);
        }
        ResidentTurn::DomContentLoaded if child.is_some() => {
            parser.dcl_fired.set(true);
            page.engine.scope(|ctx| {
                call_trust_in_context(ctx, context, "fireDOMContentLoaded", &[]);
            });
        }
        ResidentTurn::CompleteChild => {
            if let Some(key) = child
                && let Some(state) = page.engine.host_mut::<HostState>()
                && state
                    .parser
                    .child_writers
                    .get(&key)
                    .is_some_and(|current| Rc::ptr_eq(current, parser))
            {
                state.parser.child_writers.remove(&key);
                page.engine.scope(|ctx| {
                    call_trust_in_context(ctx, context, "completeWriterFrameLoad", &[]);
                });
            }
        }
        ResidentTurn::DomContentLoaded => {
            let _ = call_trust(
                page,
                "fireDOMContentLoaded",
                &[],
                "resident DOMContentLoaded",
            );
            if let Some(state) = page.engine.host_mut::<HostState>()
                && resident_parser(state).is_some_and(|current| Rc::ptr_eq(current, parser))
                && !parser.stopped()
            {
                // The next ordinary lifecycle task waits for the replacement
                // document's load-delaying resources.
                state.parser.buffered = None;
                page.lifecycle_complete = false;
            }
        }
    }
}

fn drive(
    page: &mut TrustJsPage,
    parser: &Rc<BufferedParser>,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<TrustJsHostTask>,
    events: &tokio::sync::mpsc::Sender<PageEvt>,
    mut input: Option<&mut tokio::sync::mpsc::Receiver<NavigationInput>>,
    env: &PageEnv,
) -> bool {
    let mut tasks = ParserTasks::new(receiver, Some(events), page, true);
    if !parser.script_created {
        tasks.initial_environment = Some(env);
    }
    tasks.canonical_parser = Some(parser.clone());
    if input.is_some() || parser.script_created {
        tasks.render_after = Some(page.started + RENDER_INTERVAL);
    }
    let mut deferred = Vec::new();
    'parse: while !parser.stopped() && !events.is_closed() {
        collect_deferred(parser, &mut tasks, &mut deferred);
        if parser.ended.get() {
            break;
        }
        let block = parser.blocked.borrow_mut().take();
        if let Some(script) = block {
            let _waiting = RestoreCallback(
                &parser.waiting_for_script,
                parser.waiting_for_script.replace(true),
            );
            if matches!(script.source, BlockedSource::External) {
                // Hold its completion while earlier applicable style sheets
                // are loading. Reuse the parser's ordinary task scheduler.
                tasks.deferred.insert(script.node);
            }
            if !wait_for_sheets(page, parser, &mut tasks) || parser.stopped() {
                break;
            }
            match script.source {
                BlockedSource::Inline(source) => {
                    tasks.sample_initial_geometry(page);
                    execute_inline_parser_script(
                        page,
                        parser,
                        script.node,
                        &source,
                        "buffered inline parser script",
                    );
                }
                BlockedSource::External => {
                    if !tasks.execute_when_ready_with_parser(page, script.node, Some(parser)) {
                        break;
                    }
                }
            }
            if parser.stopped() {
                break;
            }
            parser.restore_written_input();
        } else {
            let boundary = page
                .engine
                .scope(|ctx| parser.step(ctx, &parser.input, true));
            if let Boundary::Script(node) = boundary {
                // HTML "in text" script end tag performs the checkpoint
                // before preparing the next script when no script is running.
                if page.engine.has_pending_jobs() {
                    checkpoint(page, "before parser script");
                }
                if !parser.stopped() {
                    page.engine
                        .scope(|ctx| parser.prepare_script(ctx, node, &parser.input));
                }
            }
            if parser.stopped() {
                break;
            }
            if matches!(boundary, Boundary::InputNeeded) {
                let wait_for_author = parser.script_created && !parser.close_requested.get();
                if input.is_some() || wait_for_author {
                    start_style_import_fetches(page);
                    loop {
                        match tasks.next_or_input(page, input.as_deref_mut(), wait_for_author) {
                            Some(Ready::NavigationInput(Some(NavigationInput::Text(text)))) => {
                                parser
                                    .input
                                    .push_back(StrTendril::from(dom_text_in(&text).as_ref()));
                                continue 'parse;
                            }
                            Some(Ready::NavigationInput(Some(NavigationInput::Eof))) => break,
                            Some(Ready::NavigationInput(Some(NavigationInput::Failed(error)))) => {
                                page.outcome
                                    .errors
                                    .push(format!("navigation body: {error}"));
                                page.engine.scope(|ctx| {
                                    abort_active_parser(ctx);
                                });
                                break 'parse;
                            }
                            Some(Ready::NavigationInput(None)) => {
                                page.outcome
                                    .errors
                                    .push("navigation body closed before EOF".into());
                                page.engine.scope(|ctx| {
                                    abort_active_parser(ctx);
                                });
                                break 'parse;
                            }
                            Some(Ready::Host(Some(task))) => {
                                retain_or_dispatch(page, &mut tasks, task);
                            }
                            Some(Ready::ParserAuthorInput) => continue 'parse,
                            _ => break 'parse,
                        }
                    }
                }
                page.engine.scope(|ctx| parser.end(ctx));
                break;
            }
        }
        if let Some(state) = page.engine.host::<HostState>() {
            page.base = state.base.clone();
        }
        // A prior link's load event and author tasks wait for the same nested
        // event loop. If nothing blocks, no extra task checkpoint is needed.
        start_style_import_fetches(page);
    }

    let mut finished = false;
    if !parser.stopped() && parser.ended.get() && !events.is_closed() {
        collect_deferred(parser, &mut tasks, &mut deferred);
        checkpoint(page, "buffered parser EOF");
        if !deferred.is_empty() {
            tasks.render_after = Some(page.started + RENDER_INTERVAL);
        }
        if !parser.stopped()
            && (deferred.is_empty() || wait_for_sheets(page, parser, &mut tasks))
            && deferred
                .into_iter()
                .all(|node| tasks.execute_when_ready(page, node))
            && !parser.stopped()
            && tasks.maybe_publish_first_render(page)
        {
            page.before_dom_content_loaded = false;
            let _ = call_trust(page, "fireDOMContentLoaded", &[], "DOMContentLoaded");
            checkpoint(page, "DOMContentLoaded");
            // The load event and rendering have independent blockers.
            // Continue running ordinary tasks without waiting for unrelated
            // resources, and return to the shell as soon as it can paint.
            if !page.hidden && ParserTasks::blocked_until(page).is_some() {
                tasks.awaiting_render = true;
                tasks.render_after = None;
                while let Some(task) = tasks.next(page) {
                    retain_or_dispatch(page, &mut tasks, task);
                }
            }

            finished = true;
        }
    }
    if parser.stopped() && !events.is_closed() {
        let blocked = parser.blocked.borrow_mut().take().and_then(|script| {
            matches!(script.source, BlockedSource::External).then_some(script.node)
        });
        // Later ResourceDone tasks still own their leases. Release those
        // normally while preventing any prepared script from this parser
        // from executing in the replacement generation.
        abandon_parser_scripts(
            page,
            tasks
                .deferred
                .drain()
                .chain(parser.deferred.borrow_mut().drain(..))
                .chain(blocked),
        );
        for (_, task) in tasks.ready.drain() {
            ParserTasks::dispatch(page, task);
        }
        return true;
    }
    finished
}

fn collect_deferred(
    parser: &BufferedParser,
    tasks: &mut ParserTasks<'_>,
    deferred: &mut Vec<usize>,
) {
    for node in parser.deferred.borrow_mut().drain(..) {
        tasks.deferred.insert(node);
        deferred.push(node);
    }
}

fn wait_for_sheets(
    page: &mut TrustJsPage,
    parser: &BufferedParser,
    tasks: &mut ParserTasks<'_>,
) -> bool {
    while !parser.aborted.get()
        && page
            .engine
            .host::<HostState>()
            .is_some_and(|state| parser.has_blocking_sheet(state))
    {
        start_style_import_fetches(page);
        let Some(task) = tasks.next(page) else {
            return false;
        };
        retain_or_dispatch(page, tasks, task);
    }
    true
}

fn retain_or_dispatch(page: &mut TrustJsPage, tasks: &mut ParserTasks<'_>, task: TrustJsHostTask) {
    if let TrustJsHostTask::ResourceDone {
        context,
        node_id,
        traversable,
        ..
    } = &task
        && *traversable == selected_id(page)
        && *context == page.engine.host_job_context()
        && tasks.deferred.contains(node_id)
    {
        tasks.ready.insert(*node_id, task);
    } else {
        tasks.dispatch_parser_task(page, task);
    }
}
