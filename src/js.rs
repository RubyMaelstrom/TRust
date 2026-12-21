//! Engine-neutral browser contract and TRust JS-backed page actor.
//!
//! The browser-facing contract delegates JavaScript execution to the sibling
//! TRust JS engine in every build configuration.

use crate::dom::{Dom, ScriptKind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::error::TrySendError;

/// What a page's scripts did, for status and diagnostics.
#[derive(Default, Clone)]
pub struct Outcome {
    pub errors: Vec<String>,
    pub elapsed: Duration,
    pub modules_skipped: usize,
    pub panicked: bool,
    pub fetches: usize,
    pub console: Vec<String>,
    pub(crate) rendered: Option<Box<crate::http::RenderedPage>>,
    /// This presentation only advanced style-origin CSS animations; no DOM,
    /// resource or environment change contributed to it.
    pub(crate) animation_frame: bool,
    /// The first presentation arrived before the parser finished running its
    /// deferred scripts and firing `DOMContentLoaded`.
    pub(crate) before_dom_content_loaded: bool,
    /// The top-level Document's policy container referrer policy, after its
    /// `<meta name=referrer>` elements (HTML #meta-referrer), for navigations
    /// the frontend starts from this presentation.
    pub referrer_policy: Option<crate::referrer_policy::ReferrerPolicy>,
}

impl std::fmt::Debug for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Outcome")
            .field("errors", &self.errors)
            .field("elapsed", &self.elapsed)
            .field("modules_skipped", &self.modules_skipped)
            .field("panicked", &self.panicked)
            .field("fetches", &self.fetches)
            .field("console", &self.console)
            .field("rendered", &self.rendered.is_some())
            .field("animation_frame", &self.animation_frame)
            .finish()
    }
}

impl Outcome {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn notice(&self) -> Option<String> {
        let first = self.errors.first()?;
        match self.errors.len() {
            1 => Some(format!("JS: {first}")),
            n => Some(format!("JS: {first} (+{} more)", n - 1)),
        }
    }
}

#[path = "web_storage.rs"]
pub(crate) mod web_storage;
pub use web_storage::{StorageMaps, WebStorage};

/// A new top-level traversable's storage shed (Storage
/// #traversable-storage-shed): its sessionStorage, which no other
/// traversable shares. Shed 0 is that of frontends that present a single
/// traversable.
pub fn new_storage_shed() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Storage #legacy-clone-a-traversable-storage-shed: `to` begins with a copy
/// of `from`'s session storage (HTML #copy-session-storage).
pub(crate) fn clone_storage_shed(storage: &WebStorage, from: u64, to: u64) {
    let source = format!("session:{from}:");
    let mut storage = storage
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let copies: Vec<(String, std::collections::HashMap<String, String>)> = storage
        .iter()
        .filter_map(|(bucket, entries)| {
            let origin = bucket.strip_prefix(&source)?;
            Some((format!("session:{to}:{origin}"), entries.clone()))
        })
        .collect();
    storage.extend(copies);
}

/// A closed top-level traversable's session storage goes with it.
pub fn forget_storage_shed(shed: u64) {
    forget_storage_shed_in(&crate::site_storage::web_storage(), shed);
}

pub(crate) fn forget_storage_shed_in(storage: &WebStorage, shed: u64) {
    if shed == 0 {
        return;
    }
    let prefix = format!("session:{shed}:");
    storage
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|bucket, _| !bucket.starts_with(&prefix));
}

#[derive(Debug)]
pub enum WorkerOut {
    Message(String),
    Error(String),
    /// Developer-console lines the worker's console and unhandled-rejection
    /// reporting produced during one task, separated by U+001E.
    Console(String),
}

/// The page's blob URL store (File API #url-model), shared by its Windows, frames and workers
/// and by the frontend that presents the page's `blob:` images.
pub type BlobMap = std::sync::Arc<crate::blob_url_store::BlobUrlStore>;

pub(crate) use crate::js_bootstrap::{PRELUDE, private_bootstrap};
pub use crate::service_worker::DocumentClient;

/// Concurrency bound for the HTML module graph. A required import can
/// wait for a slot but must never be dropped due to a fetch budget.
pub(crate) const MAX_CONCURRENT_MODULE_FETCHES: usize = 64;

pub(crate) fn host_boundary_signatures() -> impl Iterator<Item = (&'static str, usize)> {
    crate::js_host_boundary::HOST_BOUNDARY_SIGNATURES
        .iter()
        .copied()
}

pub(crate) fn parse_header_blob(blob: &str) -> Vec<(String, String)> {
    if blob.is_empty() {
        return Vec::new();
    }
    blob.split('\n')
        .collect::<Vec<_>>()
        .chunks(2)
        .filter_map(|chunk| match chunk {
            [name, value] if !name.is_empty() => Some(((*name).to_string(), (*value).to_string())),
            _ => None,
        })
        .collect()
}

pub(crate) fn response_body_is_binary(content_type: &str) -> bool {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if essence.is_empty() || essence.starts_with("text/") {
        return false;
    }
    if essence.starts_with("image/")
        || essence.starts_with("audio/")
        || essence.starts_with("video/")
        || essence.starts_with("font/")
    {
        return true;
    }
    if essence.starts_with("application/") {
        return !(essence == "application/json"
            || essence.ends_with("+json")
            || essence == "application/xml"
            || essence.ends_with("+xml")
            || essence == "application/javascript"
            || essence == "application/ecmascript"
            || essence == "application/x-www-form-urlencoded"
            || essence == "application/graphql")
            && !matches!(
                essence.as_str(),
                "application/xhtml+xml" | "application/sql" | "application/rtf"
            );
    }
    false
}

/// MIME Sniffing #xml-mime-type: a MIME type whose subtype ends in "+xml",
/// or whose essence is "text/xml" or "application/xml".
pub(crate) fn is_xml_mime_type(essence: &str) -> bool {
    essence == "text/xml" || essence == "application/xml" || essence.ends_with("+xml")
}

pub(crate) fn headers_to_blob(headers: &[(String, String)]) -> String {
    let mut blob = String::new();
    for (name, value) in headers {
        if name.is_empty() {
            continue;
        }
        if !blob.is_empty() {
            blob.push('\n');
        }
        blob.push_str(name);
        blob.push('\n');
        blob.push_str(&value.replace('\n', " "));
    }
    blob
}

pub struct PageEnv {
    pub url: String,
    pub navigation_timing: Option<Box<crate::http::FetchTiming>>,
    pub(crate) navigation_history: crate::history::Load,
    /// The original Document's loading transition, retained through inert
    /// presentation and later Realm materialization (Navigation Timing 2).
    pub(crate) document_creation_time: Option<f64>,
    pub(crate) resource_timings: Vec<crate::performance::ResourceTiming>,
    pub viewport: (u16, u16),
    pub cell_px: (u16, u16),
    pub device_pixel_ratio: f32,
    /// Native presentation may change while fetch, stylesheets and realm
    /// setup are in flight. Sample it again before the document runs scripts.
    pub(crate) initial_window: Option<tokio::sync::watch::Receiver<crate::core::WindowEnvironment>>,
    /// Retain metadata for CSS-pixel-to-terminal-cell adaptation. Native
    /// windows consume the graphical product directly and can omit this work.
    pub(crate) terminal_presentation: bool,
    /// Client-window origin in CSS pixels; zero when the frontend has no
    /// screen coordinates (CSSOM View #dom-window-screenx).
    pub screen_position: (i32, i32),
    pub externals: Vec<(String, Option<std::sync::Arc<Vec<u8>>>)>,
    pub sheets: std::sync::Arc<[crate::http::PageSheet]>,
    pub cache: std::sync::Arc<crate::http::PageCache>,
    pub net: Option<tokio::runtime::Handle>,
    pub storage: Option<WebStorage>,
    pub blobs: BlobMap,
    pub(crate) service_client: Option<DocumentClient>,
    /// Completed inert-frame navigations retained if a child script promotes
    /// the document to the resident actor. Each container owns its response.
    pub(crate) prefetched_frames: crate::http::frames::FrameDocuments,
    /// Materialize globals for an already loaded inert native document.
    pub(crate) resume_static: bool,
    /// A frame document of this page has scripts. Nested documents run
    /// their own scripts (HTML #the-iframe-element), which only the live
    /// actor can do, so the page stays live even without scripts of its own.
    pub(crate) frames_need_live_dom: bool,
    /// The document's last modification time in ms since the epoch, from
    /// its `Last-Modified` header or file metadata (HTML
    /// #dom-document-lastmodified); None when unknown.
    pub(crate) last_modified: Option<f64>,
    /// HTML #documentEncoding: the encoding the document's bytes were
    /// decoded with (`document.characterSet`).
    pub(crate) document_encoding: &'static encoding_rs::Encoding,
    pub(crate) document_language: Option<String>,
    pub(crate) encoding_change: Option<Box<crate::document_encoding::EncodingChange>>,
    /// The response's MIME type essence: an XML MIME type makes the page an
    /// XML document built by the XML parser (HTML #read-xml).
    pub(crate) content_type: String,
    /// HTML #read-media. Bytes of the original top-level raster response.
    pub(crate) navigation_image: Option<std::sync::Arc<crate::page_images::FetchedImage>>,
    /// HTML #policy-container-referrer-policy of the Document's policy container: from
    /// the navigation response's `Referrer-Policy` header, or cloned from the
    /// initiator for a local URL (HTML #determining-navigation-params-policy-container).
    pub(crate) referrer_policy: crate::referrer_policy::ReferrerPolicy,
    pub(crate) content_policies: Vec<crate::http::embedding::ContentPolicy>,
    /// Response declarations. Inheritance is applied when the Document
    /// is installed, before its first script (HTML #initialise-the-document-object).
    pub(crate) permissions_policy: crate::http::permissions_policy::Policy,
    /// The final navigation response's Origin-Agent-Cluster Item.
    pub(crate) requests_origin_cluster: bool,
    /// HTML #dom-document-referrer: the navigation request's final referrer, or empty.
    pub(crate) referrer: String,
    /// Fullscreen API #fullscreen-is-supported: whether the frontend can
    /// present this page fullscreen (`document.fullscreenEnabled` and
    /// `requestFullscreen()` consult it).
    pub(crate) fullscreen_supported: bool,
    /// How the frontend presents the page's top-level traversable as the
    /// document is created: its initial visibility state and system focus.
    pub(crate) traversable: TraversableState,
    /// Test-only concrete isolation. Production supports logical isolation
    /// and keeps capability-gated shared memory disabled.
    #[cfg(test)]
    pub(crate) test_cross_origin_isolated: bool,
}

pub use crate::http::sandbox::Sandbox;

/// The frontend's presentation of a top-level traversable, which its pages
/// observe: HTML #page-visibility's system visibility state, HTML
/// #system-focus, and Page Lifecycle #discarding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TraversableState {
    /// CSSOM View #the-features-argument-to-the-open()-method. A
    /// windowless frontend can provide one screen for all of its windows.
    pub virtual_screen: Option<(u16, u16)>,
    /// HTML #is-popup, distinct from the popup creation allowance.
    pub is_popup: bool,
    /// HTML #popup-sandboxing-flag-set, retained across navigations.
    pub popup_sandbox: Sandbox,
    /// The traversable cannot be seen: a background tab, or an occluded or
    /// minimized window.
    pub hidden: bool,
    /// The traversable has system focus: it is shown in the focused window.
    pub focused: bool,
    /// This document replaces one the user agent discarded to save memory
    /// (Page Lifecycle #dom-document-wasdiscarded).
    pub was_discarded: bool,
    /// The user agent can create new top-level traversables (tabs) beside
    /// this one. Without them it is configured to choose the current
    /// navigable whenever a page requests a new one (HTML
    /// #the-rules-for-choosing-a-navigable).
    pub new_traversables: bool,
    /// HTML #the-rules-for-choosing-a-navigable. Zero keeps the usual
    /// transient activation requirement. Headless tests can explicitly
    /// allow a bounded number of new contexts in a browsing context group.
    pub popup_allowance: u8,
    /// HTML #allowed-to-play and Web Audio #allowed-to-start. The
    /// headless frontend can explicitly opt into silent playback.
    pub allow_autoplay: bool,
    /// The traversable's storage shed (`new_storage_shed`), which holds its
    /// sessionStorage across its Documents.
    pub storage_shed: u64,
    /// The user muted the traversable (a muted tab): HTML
    /// #effective-media-volume's override by the user, which makes its
    /// media elements and audio contexts heard as silence while they play
    /// on unchanged. Pages cannot observe it.
    pub audio_muted: bool,
}

impl TraversableState {
    /// A traversable that can be seen and has the keyboard, as a single-page
    /// frontend's always does.
    pub const SHOWN: Self = Self {
        virtual_screen: None,
        is_popup: false,
        popup_sandbox: Sandbox::NONE,
        hidden: false,
        focused: true,
        was_discarded: false,
        new_traversables: false,
        popup_allowance: 0,
        allow_autoplay: false,
        storage_shed: 0,
        audio_muted: false,
    };
}

impl PageEnv {
    pub(crate) fn sandbox(&self) -> Sandbox {
        self.traversable
            .popup_sandbox
            .union(Sandbox::policies(&self.content_policies))
    }

    pub(crate) fn navigation_bootstrap(
        &self,
        url: &url::Url,
    ) -> Option<crate::history::Restoration> {
        let snapshot = self.navigation_history.as_ref()?;
        let origin = self
            .service_client
            .as_ref()
            .map_or_else(|| url.origin(), |client| client.client().origin());
        snapshot.bootstrap(
            url,
            &origin,
            self.navigation_timing
                .as_ref()
                .is_some_and(|t| t.navigation_cross_origin_redirect),
        )
    }

    pub(crate) fn page_geometry(&self) -> (crate::layout2::Viewport, f32) {
        if let Some(window) = &self.initial_window {
            return window.borrow().page_geometry();
        }
        (
            crate::layout2::Viewport::new(
                f32::from(self.viewport.0) * f32::from(self.cell_px.0.max(1)),
                f32::from(self.viewport.1) * f32::from(self.cell_px.1.max(1)),
            ),
            self.device_pixel_ratio,
        )
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn bare(url: &str) -> Self {
        Self {
            url: url.to_string(),
            navigation_timing: None,
            navigation_history: None,
            document_creation_time: None,
            resource_timings: Vec::new(),
            viewport: (80, 24),
            cell_px: (8, 16),
            device_pixel_ratio: 1.0,
            initial_window: None,
            terminal_presentation: true,
            screen_position: (0, 0),
            externals: Vec::new(),
            sheets: Default::default(),
            cache: Default::default(),
            net: None,
            storage: None,
            blobs: Default::default(),
            service_client: None,
            prefetched_frames: Default::default(),
            resume_static: false,
            frames_need_live_dom: false,
            last_modified: None,
            document_encoding: encoding_rs::UTF_8,
            document_language: None,
            encoding_change: None,
            content_type: String::from("text/html"),
            navigation_image: None,
            referrer_policy: Default::default(),
            content_policies: Vec::new(),
            permissions_policy: Default::default(),
            requests_origin_cluster: false,
            referrer: String::new(),
            fullscreen_supported: true,
            traversable: TraversableState::SHOWN,
            #[cfg(test)]
            test_cross_origin_isolated: false,
        }
    }
}

/// Parse static ModuleRequests only. Text inside a comment, a string or
/// import() cannot start a fetch. The actual Realm creates and reports
/// syntax errors when it consumes the module.
pub(crate) fn module_inspection(bytes: &[u8]) -> trust_js::ModuleInspection {
    let text = crate::document_encoding::decode_utf8(bytes);
    // Import and export declarations cannot escape their keywords. Avoid
    // a parser pass on leaves that cannot possibly have dependencies.
    if !text.contains("import") && !(text.contains("export") && text.contains("from")) {
        return Default::default();
    }
    trust_js::inspect_module(&text).unwrap_or_default()
}

pub fn css_bake(
    html: &str,
    sheets: &[crate::http::PageSheet],
    viewport: (u16, u16),
    cell_px: (u16, u16),
) -> String {
    css_finish(css_prepare(html, viewport, cell_px), sheets)
}

pub fn css_prepare(html: &str, viewport: (u16, u16), cell_px: (u16, u16)) -> Dom {
    css_prepare_css(
        html,
        crate::layout2::Viewport::new(
            f32::from(viewport.0) * f32::from(cell_px.0.max(1)),
            f32::from(viewport.1) * f32::from(cell_px.1.max(1)),
        ),
    )
}

pub fn css_prepare_css(html: &str, viewport: crate::layout2::Viewport) -> Dom {
    let mut dom = Dom::parse_document(html);
    dom.set_viewport_px(viewport.width, viewport.height);
    dom
}

pub fn css_finish(mut dom: Dom, sheets: &[crate::http::PageSheet]) -> String {
    if !sheets.is_empty() {
        dom.attach_external_sheets(sheets);
    }
    dom.serialize(dom.document())
}

pub fn transform(html: &str, env: &PageEnv) -> (String, Outcome) {
    crate::trust_js_backend::transform(html, env)
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextEdit {
    pub input_type: String,
    pub data: Option<String>,
    pub selection: Option<crate::doc::ControlSelection>,
    pub composing: bool,
}

/// Native presentation of the focused editing host. Text offsets are UTF-16;
/// the resident DOM Selection remains the authority for structural endpoints.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct EditableState {
    pub node: usize,
    pub text: String,
    pub selection: crate::doc::ControlSelection,
}

/// One system clipboard offer containing the supported text representations.
/// An offer without representations is an explicit clear.
#[derive(Debug, PartialEq, Eq)]
pub struct ClipboardContents {
    pub text: Option<String>,
    pub html: Option<String>,
}

#[derive(Debug)]
pub enum PageCmd {
    /// HTML #find-in-page. Only the selected node crosses the actor boundary.
    RevealFindMatch(usize),
    Click(usize),
    /// HTML same-document navigation keeps the resident Document and realm.
    NavigateFragment {
        url: String,
        replace: bool,
    },
    /// Apply the destination history index before firing popstate. A
    /// handler can push another entry before the SessionHistory report.
    /// The saved viewport, in CSS pixels, is only a fallback for entries
    /// that predate this actor's own record of the scroll position.
    TraverseHistory {
        url: String,
        delta: i32,
        index: usize,
        length: usize,
        applied: u64,
        fallback_scroll: (f64, f64),
    },
    /// The top-level traversable's session history, which the frontend owns:
    /// the current entry's `index` and the number of entries (`length`),
    /// after the frontend applied `applied` of this page's
    /// `PageEvt::HistoryUpdate`s. The frontend reports it whenever it changes
    /// (HTML #dom-history-length and #script-closable).
    SessionHistory {
        index: usize,
        length: usize,
        applied: u64,
    },
    PointerLockResult {
        request: u64,
        error: Option<String>,
    },
    /// The frontend's answer to `PageEvt::ClipboardWrite` or `PageEvt::ClipboardWriteFormats`.
    /// A frontend without the requested clipboard support answers `false`.
    ClipboardResult {
        request: u64,
        ok: bool,
    },
    /// The frontend's answer to `PageEvt::FilePicker` (HTML #show-the-picker,-if-applicable):
    /// the paths the user chose, or `None` when the prompt was dismissed. Only these paths
    /// become readable by the page.
    FilePickerResult {
        request: u64,
        files: Option<Vec<std::path::PathBuf>>,
    },
    /// Native files dragged over the page from another application.
    FileDrag(FileDrag),
    /// A semantic drag gesture from a non-pointing frontend.
    PageDrag(PageDrag),
    /// Unconditional native release (Escape, focus loss, or retired window).
    ReleasePointerLock,
    /// HTML #close-requests: the user's close request for the page (the
    /// Escape key press). The actor runs the close request steps (exit
    /// fullscreen, else the Escape keydown and the close watchers) and
    /// answers `PageEvt::CloseRequestHandled`.
    CloseRequest {
        modifiers: crate::core::Modifiers,
    },
    /// The user agent's "stop loading" of the top-level navigable (HTML
    /// #nav-stop): the actor aborts its active Document and their
    /// descendants' as a task (#abort-a-document-and-its-descendants),
    /// canceling every fetch of theirs, scripts' fetch() and XMLHttpRequest
    /// included. The page and its scripts keep running.
    StopLoading,
    /// HTML #checking-if-unloading-is-canceled for the top-level
    /// traversable's Document and its descendants', before the user closes
    /// the traversable or navigates it from the browser's own interface:
    /// the actor fires beforeunload at each, asks the user when one asks
    /// for that (`PageEvt::UnloadPrompt`), and answers
    /// `PageEvt::UnloadChecked`.
    CheckUnload {
        request: u64,
    },
    /// HTML #unload-a-document-and-its-descendants as the page ends
    /// (`PageHandle::unload`): pagehide, visibilitychange and unload, after
    /// which the actor ends with its Documents.
    Unload,
    /// Fire pageswap before unloading. Omit activation on an origin change.
    SwapAndUnload(Option<String>),
    /// Page Lifecycle #discarding to free memory (`PageHandle::discard`):
    /// the actor runs the freeze steps for its Documents, then ends without
    /// unloading them.
    Discard,
    /// The user's copy action (Clipboard API #copy-action): the page fires
    /// `copy`, then the selection's text, or the data its listeners set,
    /// reaches the frontend as a clipboard write.
    Copy,
    CopyWithEditor {
        /// A frontend text-selection projection for controls without a DOM text-selection API.
        editor: EditableState,
    },
    /// The Clipboard API paste action on the currently focused navigable.
    Paste {
        text: Option<String>,
        /// The native cursor for controls without a DOM text-selection API.
        editor: Option<EditableState>,
    },
    /// The frontend's answer to `PageEvt::FullscreenRequest` (whether its
    /// viewport now fills the screen) or `PageEvt::FullscreenExit`, sent after
    /// the resized viewport.
    FullscreenResult {
        request: u64,
        ok: bool,
    },
    /// The user agent ended fullscreen itself (Fullscreen API #ui), e.g. the
    /// native window left fullscreen; the page fully exits fullscreen.
    ExitFullscreen,
    InputModifiers(crate::core::Modifiers),
    PointerMotion {
        dx: f64,
        dy: f64,
    },
    LockedPointerButton {
        button: i16,
        pressed: bool,
    },
    LockedWheel {
        dx: f64,
        dy: f64,
    },
    Wheel(WheelInput),
    /// Actual pointer transitions, before the separate primary click action.
    Touch(crate::touch::TouchInput),
    PointerButton {
        node: Option<usize>,
        pressed: bool,
        x: f64,
        y: f64,
        button: i16,
        metadata: PointerMetadata,
    },
    /// Native focus navigation. None focuses the document viewport; a hit on
    /// an element resolves to its nearest click-focusable ancestor.
    Focus(Option<usize>),
    /// `Focus` by sequential (keyboard) focus navigation, which indicates
    /// focus (Selectors 4 #the-focus-visible-pseudo).
    KeyboardFocus(Option<usize>),
    Key {
        /// None resolves the currently focused area in the resident page.
        node: Option<usize>,
        input: crate::core::KeyInput,
    },
    /// A native insertion or release resolved against live focus. The node
    /// identifies the originating editor for its preview acknowledgement.
    /// Actor-owned defaults run before later keys without waiting for paint.
    EditKey {
        node: Option<usize>,
        input: crate::core::KeyInput,
        text: Option<String>,
    },
    /// A native paste shortcut waits for keydown cancellation before reading the clipboard.
    PasteKey(crate::core::KeyInput),
    /// A native copy shortcut waits for keydown cancellation before its default action.
    CopyKey(crate::core::KeyInput),
    SetValue {
        node: usize,
        value: String,
        checked: Option<bool>,
        /// The terminal's whole-field editor has an explicit commit action.
        commit: bool,
    },
    EditText {
        node: usize,
        value: String,
        edit: TextEdit,
    },
    StepNumber {
        node: usize,
        direction: i8,
        click: bool,
    },
    EditRange {
        node: usize,
        edit: crate::doc::RangeEdit,
    },
    /// HTML #selector-open: the frontend showed (`open`) or closed a
    /// select's drop-down box or an input's picker.
    PickerOpen {
        node: usize,
        open: bool,
    },
    /// An explicit native choice. The actor revalidates against the live
    /// element and its current option list before committing it.
    PickerChoice {
        node: usize,
        choice: Box<crate::input_picker::Choice>,
    },
    /// HTML #the-select-element: the user picked `option` of `select`
    /// (#concept-select-pick), or toggled it (#concept-select-toggle) in a
    /// select with `multiple`, through the frontend's drop-down box.
    SelectPick {
        select: usize,
        option: usize,
        toggle: bool,
    },
    Submit {
        form: usize,
        submitter: Option<usize>,
    },
    Ws {
        id: usize,
        event: crate::ws::WsIn,
    },
    Worker {
        id: usize,
        event: WorkerOut,
    },
    Scroll {
        x: f64,
        y: f64,
    },
    Hover {
        node: Option<usize>,
        x: f64,
        y: f64,
        metadata: PointerMetadata,
    },
    RegionGeom {
        items: Vec<(usize, f64, f64)>,
    },
    SetScroll {
        node: usize,
        top: f64,
        left: f64,
    },
    Resync,
    LiveRegions(Vec<usize>),
    LiveBoundaries(Vec<usize>),
    ImageSizes(Vec<(String, (u32, u32))>),
    Viewport(crate::layout2::Viewport),
    /// The controller's viewport at one revision of its native window geometry.
    NativeViewport {
        viewport: crate::layout2::Viewport,
        revision: u64,
    },
    DevicePixelRatio(f32),
    ScreenPosition(i32, i32),
    /// HTML #page-visibility: the traversable's system visibility state
    /// changed (`true`: hidden, as a background tab or an occluded window).
    /// The actor updates its Documents' visibility state; hidden Documents
    /// get no rendering opportunities.
    SystemVisibility(bool),
    /// HTML #system-focus: the traversable gained or lost system focus. The
    /// actor runs the focus update steps for its current focus chain.
    SystemFocus(bool),
    /// The user muted (`true`) or unmuted the traversable
    /// (`TraversableState::audio_muted`).
    AudioMuted(bool),
}

impl PageCmd {
    pub(crate) fn is_user_interaction(&self) -> bool {
        matches!(
            self,
            Self::Click(_)
                | Self::RevealFindMatch(_)
                | Self::NavigateFragment { .. }
                | Self::TraverseHistory { .. }
                | Self::PointerLockResult { .. }
                | Self::ClipboardResult { .. }
                | Self::FilePickerResult { .. }
                | Self::FileDrag(_)
                | Self::PageDrag(_)
                | Self::ReleasePointerLock
                | Self::CloseRequest { .. }
                | Self::StopLoading
                | Self::CheckUnload { .. }
                | Self::FullscreenResult { .. }
                | Self::ExitFullscreen
                | Self::InputModifiers(_)
                | Self::PointerMotion { .. }
                | Self::LockedPointerButton { .. }
                | Self::LockedWheel { .. }
                | Self::Wheel(_)
                | Self::PointerButton { .. }
                | Self::Touch(_)
                | Self::Focus(_)
                | Self::KeyboardFocus(_)
                | Self::PickerOpen { .. }
                | Self::PickerChoice { .. }
                | Self::SelectPick { .. }
                | Self::Key { .. }
                | Self::EditKey { .. }
                | Self::PasteKey(_)
                | Self::CopyKey(_)
                | Self::SetValue { .. }
                | Self::EditText { .. }
                | Self::StepNumber { .. }
                | Self::EditRange { .. }
                | Self::Submit { .. }
                | Self::Scroll { .. }
                | Self::Hover { .. }
                | Self::SetScroll { .. }
                | Self::Copy
                | Self::CopyWithEditor { .. }
                | Self::Paste { .. }
        )
    }
}

/// HTML #show-the-picker,-if-applicable for a File Upload control: the prompt the page asks
/// its frontend to display. The frontend answers with `PageCmd::FilePickerResult`, one prompt
/// at a time ("optionally, wait until any prior execution of this algorithm has terminated").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePickerRequest {
    pub request: u64,
    /// The control's `accept` attribute (HTML #attr-input-accept), a hint for the prompt.
    pub accept: String,
    /// Without `multiple` the user may choose no more than one file.
    pub multiple: bool,
    /// File and Directory Entries API `webkitdirectory`: the user chooses a directory, which
    /// selects every file below it.
    pub directory: bool,
}

/// The non-pointing alternative to a pointer drag. Only an explicit
/// Drop represents a successful user release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageDrag {
    Lift(usize),
    Over(Option<usize>),
    Drop(Option<usize>),
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragOperation {
    None,
    Copy,
    Link,
    Move,
}

/// Browser chrome needs only the feedback source and effect. The data
/// store stays in the page agent and keeps its protected/read-only modes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DragFeedback {
    pub node: usize,
    pub operation: DragOperation,
    pub hotspot: Option<(f32, f32)>,
}

/// A drag of native files from another application (HTML #drag-and-drop-processing-model:
/// "the drag actually started in another document or application"). Frontends translate their
/// platform's drag notifications into these steps; the page actor runs the processing model.
#[derive(Clone, Debug, PartialEq)]
pub enum FileDrag {
    /// Files entered the window. One drag data item per file, with its type string: the MIME
    /// type of the file if known, or `application/octet-stream`.
    Enter { types: Vec<String> },
    /// One iteration of the processing model with the immediate user selection under the
    /// pointer (CSS pixels in the viewport).
    Over {
        node: Option<usize>,
        x: f64,
        y: f64,
        metadata: PointerMetadata,
    },
    /// The user ended the drag over the page by dropping these files.
    Drop {
        node: Option<usize>,
        x: f64,
        y: f64,
        metadata: PointerMetadata,
        files: Vec<std::path::PathBuf>,
    },
    /// The drag left the window or was canceled.
    Leave,
}

impl FileDrag {
    /// The drag data item type strings for `paths` (HTML #drag-and-drop-processing-model).
    pub fn item_types<P: AsRef<std::path::Path>>(paths: &[P]) -> Vec<String> {
        paths
            .iter()
            .map(|path| {
                if path.as_ref().is_dir() {
                    return String::new();
                }
                crate::file_select::mime_type_for_name(&crate::file_select::file_name_of(
                    path.as_ref(),
                ))
                .unwrap_or("application/octet-stream")
                .to_string()
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PageHover {
    pub(crate) node: Option<usize>,
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) metadata: PointerMetadata,
}

/// Normalized native wheel input and the retained scrollport chain under its
/// pointer. A live page dispatches the event before committing its default.
#[derive(Clone, Debug, PartialEq)]
pub struct WheelInput {
    pub target_hint: Option<usize>,
    pub position: crate::core::CssPoint,
    pub delta: crate::core::CssPoint,
    pub metadata: PointerMetadata,
    pub at: Instant,
    pub begins: bool,
    pub ends: bool,
    /// The frontend observed no possible blocking listener when sampling
    /// this input and already owns the visual default and its scroll writes.
    pub frontend_default: bool,
    pub chain: Vec<WheelScrollport>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WheelScrollport {
    pub node: usize,
    pub axes: [bool; 2],
    pub contain_overscroll: [bool; 2],
}

/// Observed native input, kept intact through coalescing and iframe routing.
/// Terminals without an exposed screen origin leave `screen` unspecified.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PointerMetadata {
    pub screen: Option<(f64, f64)>,
    pub modifiers: crate::core::Modifiers,
    /// The frontend's text selection under the pointer, for a frontend that
    /// lets the user select page text: the page runs Selection API §2's
    /// user interactions as the default actions of the primary button's
    /// press, the motion while it is held, and its release.
    pub selection: Option<PointerSelection>,
    /// Pointer Events #maybe-show-context-menu, bypassed by the user (the
    /// desktop's Shift+secondary button): the user agent shows its own menu
    /// without firing `contextmenu`, which the page could cancel.
    pub bypass_context_menu: bool,
    /// The painted part under this native hover sample. CSS uses the part
    /// while DOM pointer events target its originating input.
    pub slider_part: Option<crate::dom::PseudoEl>,
    /// Hit testing repeated after a scene change without real pointer motion.
    pub hover_rehit: bool,
    /// A native range gesture mapped to a fraction of its painted track.
    /// The page applies these as default actions of uncanceled input events.
    pub range: Option<RangePointer>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RangePointer {
    Begin {
        node: usize,
        serial: u32,
        fraction: Option<f64>,
    },
    Move {
        node: usize,
        serial: u32,
        fraction: f64,
    },
    End {
        node: usize,
        serial: u32,
        fraction: Option<f64>,
    },
    Cancel {
        node: usize,
        serial: u32,
    },
}

impl RangePointer {
    pub(crate) fn sample(self) -> (&'static str, usize, u32, Option<f64>) {
        match self {
            Self::Begin {
                node,
                serial,
                fraction,
            } => ("begin", node, serial, fraction),
            Self::Move {
                node,
                serial,
                fraction,
            } => ("move", node, serial, Some(fraction)),
            Self::End {
                node,
                serial,
                fraction,
            } => ("end", node, serial, fraction),
            Self::Cancel { node, serial } => ("cancel", node, serial, None),
        }
    }
}

/// The boundary point the frontend's layout paints nearest the pointer
/// (`None` where no selectable text is), and the serial of the frontend's
/// selection gesture, which the page's `PageEvt::Selection` reports echo.
/// Kept flat so pointer commands stay small enough to queue by value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PointerSelection {
    node: usize,
    offset: u32,
    pub serial: u32,
}

impl PointerSelection {
    pub fn new(point: Option<crate::core::TextPoint>, serial: u32) -> Self {
        let (node, offset) = point.map_or((usize::MAX, 0), |point| (point.node, point.offset));
        Self {
            node,
            offset,
            serial,
        }
    }

    pub fn point(&self) -> Option<crate::core::TextPoint> {
        (self.node != usize::MAX).then_some(crate::core::TextPoint {
            node: self.node,
            offset: self.offset,
        })
    }
}

impl Default for PointerSelection {
    fn default() -> Self {
        Self::new(None, 0)
    }
}

/// The selections of a page's Documents for its frontend to paint and copy
/// (Selection API §2): the selected parts of each Text node and the
/// replaced elements selected whole, with `user-select: none` content left
/// out, and the anchor and focus where they are in Text nodes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SelectionReport {
    /// The last frontend selection gesture (`PointerSelection::serial`) the
    /// page processed before this report.
    pub serial: u32,
    pub segments: std::sync::Arc<crate::render::SelectionSegments>,
    pub anchor: Option<crate::core::TextPoint>,
    pub focus: Option<crate::core::TextPoint>,
}

impl PointerMetadata {
    pub(crate) fn modifier_bits(self) -> u8 {
        u8::from(self.modifiers.shift)
            | (u8::from(self.modifiers.control) << 1)
            | (u8::from(self.modifiers.alt) << 2)
            | (u8::from(self.modifiers.meta) << 3)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryTier {
    Paint,
    Size,
    WidthStable,
}

#[derive(Debug)]
pub struct SubtreePatch {
    pub node: usize,
    pub html: String,
    pub tier: BoundaryTier,
}

/// A form submission planned by the page (HTML #form-submission-algorithm):
/// the parsed action URL and method; for GET, `body` is the
/// application/x-www-form-urlencoded query that replaces the action URL's
/// query ("mutate action URL"); for POST it is the entity body, in the MIME
/// type `content_type` selected by the submitter's enctype
/// ("submit as entity body").
#[derive(Debug, Clone)]
pub struct FormSubmission {
    pub action: String,
    pub method: String,
    pub content_type: String,
    pub body: Vec<u8>,
    /// The form's node document as the navigation's source, with the form's
    /// `noreferrer` referrer policy (`None`: the frontend's current document).
    pub initiator: Option<Box<crate::http::NavigationInitiator>>,
}

impl FormSubmission {
    /// The GET query, which the page's urlencoded serializer keeps ASCII.
    /// HTML #submit-mutate-action sets the action URL's query to it even
    /// when the entry list is empty.
    pub fn query(&self) -> Option<&str> {
        std::str::from_utf8(&self.body).ok()
    }
}

/// CSSOM View #the-features-argument-to-the-open()-method. The same
/// limits apply when window.open creates the initial Window synchronously
/// and when a frontend creates a window in a separate group.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WindowFeatures {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

impl WindowFeatures {
    pub(crate) fn from_getter(get: impl Fn(usize) -> Option<f64>) -> Self {
        let integer = |key| get(key).unwrap_or_default() as i32;
        Self {
            left: integer(0),
            top: integer(1),
            width: integer(2),
            height: integer(3),
        }
    }

    pub(crate) fn on_screen(
        self,
        screen: Option<(u16, u16)>,
    ) -> Option<(crate::layout2::Viewport, (i32, i32))> {
        let (w, h) = screen?;
        let axis = |origin: i32, size: i32, available: u16| {
            let limit = i32::from(available.max(1));
            // A zero or unparseable dimension leaves the default size.
            // Fit each requested axis to the virtual display, with a
            // 100 CSS pixel minimum when the display permits it.
            let extent = if size == 0 {
                limit
            } else {
                size.clamp(limit.min(100), limit)
            };
            (extent as f32, origin.clamp(0, limit - extent))
        };
        let (width, x) = axis(self.left, self.width, w);
        let (height, y) = axis(self.top, self.height, h);
        Some((crate::layout2::Viewport::new(width, height), (x, y)))
    }
}

/// A navigation the page asks to happen in a new top-level traversable
/// (HTML #the-rules-for-choosing-a-navigable: "a new top-level traversable
/// is being requested"), or a hyperlink the user asked to follow in one.
#[derive(Debug)]
pub struct NewTraversable {
    pub(crate) features: WindowFeatures,
    pub popup: bool,
    /// HTML #popup-sandboxing-flag-set, retained across navigations.
    pub popup_sandbox: Sandbox,
    pub url: String,
    /// The navigation's source Document's request context (`None`: none).
    pub initiator: Option<Box<crate::http::NavigationInitiator>>,
    /// The new traversable's target name; empty for `_blank`.
    pub name: String,
    /// The new traversable starts a new browsing context group, without an
    /// opener (HTML #get-an-element's-noopener).
    pub noopener: bool,
    /// Show it at once; a link the user opened in the background is not.
    pub foreground: bool,
    /// A form's submission to run there instead of a GET of `url`.
    pub submission: Option<FormSubmission>,
}

/// A top-level traversable a page created in its own browsing context
/// group (HTML #creating-a-new-auxiliary-browsing-context: `window.open`, or
/// a hyperlink's or form's named target without `noopener`). Its initial
/// `about:blank` Document runs in the opener's page engine, where the
/// opener and it reach each other synchronously; `handle` and `events` are
/// its page, as `spawn_page` returns them. The frontend presents it beside
/// the opener and keeps `handle.link()` while it shares the group.
#[derive(Debug)]
pub struct AuxiliaryTraversable {
    pub(crate) features: WindowFeatures,
    pub(crate) opener_policy: crate::http::opener::Policy,
    pub(crate) agent_group: crate::agent_cluster::Group,
    /// HTML #popup-sandboxing-flag-set, retained across navigations.
    pub popup_sandbox: Sandbox,
    pub handle: PageHandle,
    pub events: tokio::sync::mpsc::Receiver<PageEvt>,
    /// Its target name (`window.name`); empty for `_blank`.
    pub name: String,
    /// The page asked for a popup window (HTML #popup-window-is-requested),
    /// whose bars `BarProp.visible` reports hidden.
    pub popup: bool,
    /// Its storage shed, a copy of the opener's (HTML #copy-session-storage).
    pub storage_shed: u64,
}

/// A page's request that the user confirm unloading it (HTML
/// #steps-to-fire-beforeunload). The page is paused (HTML #pause) until the
/// frontend answers; the question is the user agent's own, never the page's
/// text. Dropping it unanswered lets the page unload.
#[derive(Debug)]
pub struct UnloadPrompt {
    answer: tokio::sync::oneshot::Sender<bool>,
}

impl UnloadPrompt {
    pub(crate) fn new(answer: tokio::sync::oneshot::Sender<bool>) -> Self {
        Self { answer }
    }

    /// The user's answer: `true` when they confirmed leaving the page.
    pub fn answer(self, leave: bool) {
        let _ = self.answer.send(leave);
    }
}

/// The MIME type of form-encoded POST bodies TRust sends itself.
pub const FORM_URLENCODED: &str = "application/x-www-form-urlencoded";

#[derive(Debug)]
pub enum PageEvt {
    Updated {
        html: String,
        outcome: Outcome,
    },
    Patched {
        patches: Vec<SubtreePatch>,
        outcome: Outcome,
    },
    Static {
        html: String,
        outcome: Outcome,
    },
    /// A top-level navigation with its source Document's request context
    /// (`None`: the frontend's current document).
    Navigate(String, Option<Box<crate::http::NavigationInitiator>>),
    Replace(String, Option<Box<crate::http::NavigationInitiator>>),
    /// An initial HTML document's refresh becomes eligible at complete load.
    DeclarativeRefresh {
        due: std::time::Instant,
        url: url::Url,
    },
    Reload(String),
    HistoryUpdate {
        url: String,
        replace: bool,
    },
    HistoryPrune(Vec<i32>),
    /// A serialized top-level entry. This does not change history.length.
    HistoryMetadata(Box<crate::history::Metadata>),
    /// Move the frontend cursor to match an already applied joint step.
    HistoryMove {
        delta: i32,
    },
    HistoryTraverse {
        delta: i32,
    },
    ScrollToFragment(String),
    /// Script-requested viewport offset, in CSS pixels (CSSOM View scroll()).
    ViewportScrolled {
        x: f64,
        y: f64,
    },
    /// The actor's decision for a wheel default follows its scroll writes.
    WheelDefaultSettled,
    PointerLock {
        request: u64,
        node: Option<usize>,
        unadjusted: bool,
    },
    /// Clipboard API: place plain text on the frontend's system clipboard
    /// and answer with `PageCmd::ClipboardResult`.
    ClipboardWrite {
        request: u64,
        text: String,
    },
    /// Clipboard API #to-write-content-to-clipboard: an offer with HTML
    /// or an explicit clear, answered with `PageCmd::ClipboardResult`.
    ClipboardWriteFormats {
        request: u64,
        contents: ClipboardContents,
    },
    /// HTML #custom-handlers: request a choice in browser chrome without
    /// aborting the live Document or authorizing any network traffic.
    ProtocolLink(String),
    /// A browser-owned input or select picker, after activation consumption.
    ShowPicker(Box<crate::input_picker::Request>),
    /// HTML #show-the-picker,-if-applicable: display a file prompt and answer with
    /// `PageCmd::FilePickerResult`. A frontend without a picker answers `None` (dismissed).
    FilePicker(FilePickerRequest),
    /// HTML #downloading-resources. A user decision independent of page navigation.
    Download(Box<crate::download::DownloadOffer>),
    Trouble(Vec<String>),
    Settled,
    /// The top-level Document's title (HTML #document.title) changed.
    Title(String),
    /// The page started or stopped making sound: a media element plays
    /// audibly or an audio context renders sound.
    Audible(bool),
    /// The user started or stopped having unsubmitted edits in the page's
    /// form controls or editing hosts.
    UserEdits(bool),
    /// A navigation in a new top-level traversable.
    OpenTraversable(Box<NewTraversable>),
    /// The page opened an auxiliary browsing context: a new top-level
    /// traversable of its browsing context group (`AuxiliaryTraversable`).
    OpenAuxiliary(Box<AuxiliaryTraversable>),
    /// The page asked to close its top-level traversable and nothing
    /// stopped it (HTML #definitely-close-a-top-level-traversable): the
    /// frontend closes it as it does for the user.
    CloseTraversable,
    /// The page asked that its top-level traversable be shown (HTML
    /// #dom-window-focus): the frontend brings it to the front.
    FocusTraversable,
    /// Whether the page listens for beforeunload, so that closing it or
    /// navigating it away must first check whether unloading is canceled
    /// (`PageCmd::CheckUnload`).
    BeforeUnloadListeners(bool),
    /// HTML #steps-to-fire-beforeunload: a Document asks the user to
    /// confirm that they want to unload it. The page waits for the answer.
    UnloadPrompt(UnloadPrompt),
    /// The answer to `PageCmd::CheckUnload`: whether unloading continues.
    UnloadChecked {
        request: u64,
        proceed: bool,
    },
    /// The close request steps for `PageCmd::CloseRequest` finished.
    /// `consumed` is false when nothing handled the request: HTML's
    /// "alternative processing", which the frontend performs (it stops
    /// loading, keeping the page and its scripts).
    CloseRequestHandled {
        consumed: bool,
    },
    /// HTML #drag-and-drop-processing-model: feedback while a page
    /// drag is active. None removes the drag image and cursor override.
    DragFeedback(Option<DragFeedback>),
    /// Pointer Events #maybe-show-context-menu: the page fired `contextmenu`
    /// for the user's secondary button or menu key; `show` when no listener
    /// canceled it, so the frontend shows its own context menu.
    ContextMenu {
        show: bool,
    },
    /// The page's selection changed (Selection API §2), by the user or by
    /// script, or the DOM changed under a selected range.
    Selection(SelectionReport),
    /// Fullscreen API #dom-element-requestfullscreen: resize the top-level
    /// viewport to the screen (the frontend's fullscreen presentation) and
    /// answer with `PageCmd::FullscreenResult`.
    FullscreenRequest {
        request: u64,
    },
    /// Fullscreen API #exit-fullscreen: restore the normal viewport, then
    /// answer with `PageCmd::FullscreenResult`.
    FullscreenExit {
        request: u64,
    },
    /// Acknowledges a native key. Suppress the frontend default when canceled
    /// by keyboard handlers, already applied by the actor, or inapplicable
    /// (e.g. Enter in a formless input).
    KeyDefault {
        prevented: bool,
        /// Canonical text-control state after this key's checkpoint. This
        /// acknowledges native feedback without waiting for page layout.
        state: Option<EditableState>,
    },
    /// The canonical HTML focused area changed. The desktop editor follows
    /// this actor decision, including focus from label activation and script.
    Focused {
        node: Option<usize>,
    },
    EditableState(Option<EditableState>),
    /// The edit and its input-event microtask checkpoint have completed. This
    /// follows any resulting render, so a native editor can accept script
    /// changes without overwriting newer edits still queued in the actor.
    FormValueApplied {
        node: usize,
    },
    Scrolled {
        node: usize,
        top: f64,
        #[allow(dead_code)]
        left: f64,
    },
    SubmitDefault,
    SubmitForm {
        form: usize,
        submitter: Option<usize>,
        submission: Option<FormSubmission>,
    },
}

#[derive(Debug)]
pub struct PageHandle {
    pub cmds: tokio::sync::mpsc::Sender<PageCmd>,
    state: Box<PageHandleState>,
}

#[derive(Debug)]
struct PageHandleState {
    interactions: Option<tokio::sync::mpsc::Sender<PageCmd>>,
    hover: Option<tokio::sync::watch::Sender<PageHover>>,
    /// The page's top-level traversable, which keeps its engine running.
    link: TraversableLink,
}

/// A page engine's life as its frontends see it: while any of them holds one
/// of its traversables (`TraversableLink`), its scripts and fetches go on;
/// the last one gone cancels both.
#[derive(Debug)]
pub(crate) struct EngineLife {
    interrupt: std::sync::Arc<trust_js::RuntimeInterrupt>,
    cache: std::sync::Arc<crate::http::PageCache>,
}

impl EngineLife {
    pub(crate) fn new(
        interrupt: std::sync::Arc<trust_js::RuntimeInterrupt>,
        cache: std::sync::Arc<crate::http::PageCache>,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self { interrupt, cache })
    }

    fn cancel(&self) {
        self.interrupt.cancel();
        self.cache.cancel();
    }
}

impl Drop for EngineLife {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Synchronous observation of potential nonpassive wheel listeners. Keep
/// the markup hint and explicit-listener count in one word so the frontend
/// can observe only a moment at which both were absent.
#[derive(Debug, Default)]
pub(crate) struct WheelCancellation(AtomicUsize);

impl WheelCancellation {
    const INLINE_HANDLER: usize = 1 << (usize::BITS - 1);

    pub(crate) fn has_inline_handler(&self) -> bool {
        self.0.load(Ordering::Relaxed) & Self::INLINE_HANDLER != 0
    }

    pub(crate) fn note_inline_handler(&self) {
        self.0.fetch_or(Self::INLINE_HANDLER, Ordering::Release);
    }

    pub(crate) fn change_listener_count(&self, change: isize) {
        let _ = self
            .0
            .try_update(Ordering::Release, Ordering::Relaxed, |state| {
                let count = (state & !Self::INLINE_HANDLER)
                    .saturating_add_signed(change)
                    .min(!Self::INLINE_HANDLER);
                Some((state & Self::INLINE_HANDLER) | count)
            });
    }

    fn requires_decision(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }
}

/// A browsing context group (HTML #browsing-context-group-set) whose
/// top-level traversables one page actor's Agent runs: what its frontends
/// share with the actor. A group begins with the page actor's first
/// Document; a page opening an auxiliary browsing context (`window.open`,
/// a named target) adds a traversable to it, which a frontend presents
/// beside the opener (`PageEvt::OpenAuxiliary`).
#[derive(Debug)]
pub struct GroupShared {
    commands: tokio::sync::mpsc::UnboundedSender<GroupCmd>,
    /// How many top-level traversables the group has; the actor keeps it.
    members: std::sync::atomic::AtomicUsize,
    life: std::sync::Weak<EngineLife>,
    /// The network state the group's Documents share: their fetches, image
    /// responses and blob URL store, which every frontend of the group
    /// presents from.
    cache: std::sync::Arc<crate::http::PageCache>,
    blobs: BlobMap,
    wheel_cancellation: std::sync::Arc<WheelCancellation>,
}

impl GroupShared {
    pub(crate) fn new(
        commands: tokio::sync::mpsc::UnboundedSender<GroupCmd>,
        life: &std::sync::Arc<EngineLife>,
        cache: std::sync::Arc<crate::http::PageCache>,
        blobs: BlobMap,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            commands,
            members: std::sync::atomic::AtomicUsize::new(1),
            life: std::sync::Arc::downgrade(life),
            cache,
            blobs,
            wheel_cancellation: Default::default(),
        })
    }

    pub(crate) fn wheel_cancellation(&self) -> std::sync::Arc<WheelCancellation> {
        self.wheel_cancellation.clone()
    }

    /// The actor's count of the group's traversables changed.
    pub(crate) fn set_members(&self, members: usize) {
        self.members
            .store(members, std::sync::atomic::Ordering::Release);
    }

    /// A frontend's hold on the group's traversable `traversable`, or `None`
    /// once no frontend keeps the engine running.
    pub(crate) fn link(self: &std::sync::Arc<Self>, traversable: u32) -> Option<TraversableLink> {
        let life = self.life.upgrade()?;
        Some(TraversableLink(std::sync::Arc::new(LinkInner {
            group: self.clone(),
            life,
            traversable,
        })))
    }
}

/// Requests a group's frontends make of its page actor.
pub enum GroupCmd {
    /// The frontend's navigation of a traversable produced its next Document
    /// (`spawn_page_in`).
    Load(Box<GroupLoad>),
    /// No frontend holds the traversable any more: once its Document has
    /// unloaded, it is discarded (HTML #destroy-a-top-level-traversable).
    Release { traversable: u32 },
}

/// A Document for a traversable of a page actor's group: what
/// `spawn_page` would give a new actor.
pub struct GroupLoad {
    pub(crate) traversable: u32,
    pub(crate) html: String,
    pub(crate) env: PageEnv,
    pub(crate) cmds: tokio::sync::mpsc::Receiver<PageCmd>,
    pub(crate) interactions: tokio::sync::mpsc::Receiver<PageCmd>,
    pub(crate) hover: tokio::sync::watch::Receiver<PageHover>,
    pub(crate) events: tokio::sync::mpsc::Sender<PageEvt>,
}

/// A frontend's hold on a top-level traversable of a page engine's browsing
/// context group. Every page handle holds its traversable's; a frontend
/// keeps one across its navigations while the traversable shares its group
/// with others (`shared`), so that its next Document is created in the same
/// engine (`spawn_page_in`), where its opener and the Windows it opened can
/// still reach it. The traversable is discarded once its last link is
/// dropped and its Document has unloaded.
#[derive(Clone, Debug)]
pub struct TraversableLink(std::sync::Arc<LinkInner>);

#[derive(Debug)]
struct LinkInner {
    group: std::sync::Arc<GroupShared>,
    life: std::sync::Arc<EngineLife>,
    traversable: u32,
}

impl Drop for LinkInner {
    fn drop(&mut self) {
        let _ = self.group.commands.send(GroupCmd::Release {
            traversable: self.traversable,
        });
    }
}

impl TraversableLink {
    /// Whether the traversable's group has other traversables, which a
    /// navigation must keep it with.
    pub fn shared(&self) -> bool {
        self.0
            .group
            .members
            .load(std::sync::atomic::Ordering::Acquire)
            > 1
    }

    /// The network state the group's Documents share (`GroupShared`).
    pub(crate) fn cache(&self) -> std::sync::Arc<crate::http::PageCache> {
        self.0.group.cache.clone()
    }

    pub(crate) fn blobs(&self) -> BlobMap {
        self.0.group.blobs.clone()
    }

    pub(crate) fn traversable(&self) -> u32 {
        self.0.traversable
    }

    pub(crate) fn send(&self, command: GroupCmd) -> bool {
        self.0.group.commands.send(command).is_ok()
    }

    /// Whether this frontend's hold is the only one keeping the engine
    /// running.
    fn sole(&self) -> bool {
        std::sync::Arc::strong_count(&self.0.life) == 1
    }

    /// The engine's interrupt, which its page thread polls.
    pub(crate) fn interrupt(&self) -> std::sync::Arc<trust_js::RuntimeInterrupt> {
        self.0.life.interrupt.clone()
    }

    /// The first traversable of a group no actor serves, for handles that
    /// tests drive themselves.
    #[cfg(test)]
    pub(crate) fn for_test(interrupt: std::sync::Arc<trust_js::RuntimeInterrupt>) -> Self {
        let cache = std::sync::Arc::<crate::http::PageCache>::default();
        let life = EngineLife::new(interrupt, cache.clone());
        let (commands, _) = tokio::sync::mpsc::unbounded_channel();
        GroupShared::new(commands, &life, cache, Default::default())
            .link(0)
            .expect("the test group's engine life is held")
    }
}

impl PageHandle {
    pub(crate) fn from_trust_js_parts(
        cmds: tokio::sync::mpsc::Sender<PageCmd>,
        interactions: tokio::sync::mpsc::Sender<PageCmd>,
        hover: tokio::sync::watch::Sender<PageHover>,
        link: TraversableLink,
    ) -> Self {
        Self {
            cmds,
            state: Box::new(PageHandleState {
                interactions: Some(interactions),
                hover: Some(hover),
                link,
            }),
        }
    }

    /// The page's top-level traversable, which a frontend keeps across a
    /// navigation while it shares its browsing context group with others.
    pub fn link(&self) -> &TraversableLink {
        &self.state.link
    }

    pub(crate) fn wheel_needs_actor_default(&self) -> bool {
        self.state
            .link
            .0
            .group
            .wheel_cancellation
            .requires_decision()
    }

    /// Queue one user interaction. A failed send returns the unsent command
    /// with the channel's full or closed status.
    #[allow(
        clippy::result_large_err,
        reason = "The public Tokio error returns the unsent command by value"
    )]
    pub fn try_send_user(&self, command: PageCmd) -> Result<(), TrySendError<PageCmd>> {
        debug_assert!(command.is_user_interaction());
        self.user_input_sender().try_send(command)
    }

    #[allow(
        clippy::result_large_err,
        reason = "Navigation clicks have the same public send error as other user interactions"
    )]
    pub fn try_send_navigation_click(&self, node: usize) -> Result<(), TrySendError<PageCmd>> {
        // HTML #user-interaction-task-source / #event-loop-processing-model:
        // a link click is a queued task, not a committed navigation. Its
        // handler may cancel the default and retain this realm. Aborting a
        // running task here skips finally blocks and can strand its scheduler
        // or controlled inputs. Actual navigation/Stop still calls retire().
        self.try_send_user(PageCmd::Click(node))
    }

    pub(crate) fn user_input_sender(&self) -> &tokio::sync::mpsc::Sender<PageCmd> {
        self.state.interactions.as_ref().unwrap_or(&self.cmds)
    }

    pub(crate) fn send_reserved_user(
        &self,
        permit: tokio::sync::mpsc::OwnedPermit<PageCmd>,
        command: PageCmd,
    ) {
        permit.send(command);
    }

    pub fn send_hover(&self, node: Option<usize>, x: f64, y: f64) -> bool {
        self.send_hover_with_metadata(node, x, y, PointerMetadata::default())
    }

    pub fn send_hover_with_metadata(
        &self,
        node: Option<usize>,
        x: f64,
        y: f64,
        metadata: PointerMetadata,
    ) -> bool {
        let hover = PageHover {
            node,
            x,
            y,
            metadata,
        };
        let Some(sender) = self.state.hover.as_ref() else {
            return self
                .try_send_user(PageCmd::Hover {
                    node,
                    x,
                    y,
                    metadata,
                })
                .is_ok();
        };
        sender.send(hover).is_ok()
    }

    /// End the page now, its scripts and fetches with it, unless other
    /// traversables of its group keep its engine running: then only this
    /// Document's frontend goes away when the handle is dropped.
    pub fn retire(&self) {
        if self.state.link.sole() {
            self.state.link.0.life.cancel();
        }
    }

    /// End the page as its Documents unload (HTML
    /// #unload-a-document-and-its-descendants): its pagehide,
    /// visibilitychange and unload handlers run, and keepalive fetches they
    /// start outlive it. A page still running after [`PAGE_END_GRACE`] is
    /// retired regardless.
    pub fn unload(self, runtime: &tokio::runtime::Handle) {
        self.end_with(PageCmd::Unload, runtime, None);
    }

    /// End the page to free memory (Page Lifecycle #discarding): its
    /// Documents are frozen (their freeze handlers run) and not unloaded.
    pub fn discard(self, runtime: &tokio::runtime::Handle) {
        self.end_with(PageCmd::Discard, runtime, None);
    }

    pub(crate) fn end_with(
        self,
        command: PageCmd,
        runtime: &tokio::runtime::Handle,
        event_forwarder: Option<tokio::task::JoinHandle<()>>,
    ) {
        if self.cmds.try_send(command).is_err() {
            // The actor cannot take it: retire now (dropping `self`).
            if let Some(forwarder) = event_forwarder {
                forwarder.abort();
            }
            return;
        }
        runtime.spawn(async move {
            // The parser treats a closed event receiver as abandoned browsing.
            // Its frontend therefore remains attached for the unload/freeze
            // task, even after the controller has replaced its presentation.
            let _ = tokio::time::timeout(PAGE_END_GRACE, self.cmds.closed()).await;
            if let Some(forwarder) = event_forwarder {
                forwarder.abort();
            }
            drop(self);
        });
    }

    /// HTML #nav-stop for a page whose actor and scripts stay alive (the
    /// user's stop, or the alternative processing of an unconsumed close
    /// request): the actor runs #abort-a-document-and-its-descendants as a
    /// task (`PageCmd::StopLoading`), which cancels the document's fetches,
    /// its scripts' fetch() and XMLHttpRequest included, with their
    /// script-visible results. Returns whether any fetch was still loading.
    pub fn stop_loading(&self) -> bool {
        let cache = &self.state.link.0.life.cache;
        let loading = cache.loading();
        if self.try_send_user(PageCmd::StopLoading).is_err() {
            // The actor cannot take the task: still stop the browser's own
            // fetches for the document.
            return cache.stop_loading() || loading;
        }
        loading
    }

    #[cfg(test)]
    pub(crate) fn from_test_sender(cmds: tokio::sync::mpsc::Sender<PageCmd>) -> Self {
        Self {
            cmds,
            state: Box::new(PageHandleState {
                interactions: None,
                hover: None,
                link: TraversableLink::for_test(Default::default()),
            }),
        }
    }
}

#[cfg(test)]
mod page_handle_tests {
    use super::*;
    use tokio::sync::{mpsc, watch};

    #[test]
    fn sends_return_the_unsent_command_when_full_or_closed() {
        let (commands, mut command_rx) = mpsc::channel(1);
        let (interactions, mut interaction_rx) = mpsc::channel(1);
        let (hover, _hover_rx) = watch::channel(PageHover {
            node: None,
            x: 0.0,
            y: 0.0,
            metadata: PointerMetadata::default(),
        });
        let page = PageHandle::from_trust_js_parts(
            commands,
            interactions,
            hover,
            TraversableLink::for_test(Default::default()),
        );
        page.try_send_navigation_click(1).unwrap();
        assert!(matches!(
            page.try_send_navigation_click(2),
            Err(TrySendError::Full(PageCmd::Click(2)))
        ));

        let fragment = "https://example.test/#details";
        let error = page
            .try_send_user(PageCmd::NavigateFragment {
                url: fragment.to_owned(),
                replace: true,
            })
            .unwrap_err();
        assert!(matches!(error, TrySendError::Full(_)));
        assert!(matches!(interaction_rx.try_recv(), Ok(PageCmd::Click(1))));
        page.try_send_user(error.into_inner()).unwrap();
        let command = interaction_rx.try_recv().unwrap();
        assert!(matches!(
            &command,
            PageCmd::NavigateFragment { url, replace: true } if url == fragment
        ));

        interaction_rx.close();
        assert!(matches!(
            page.try_send_navigation_click(3),
            Err(TrySendError::Closed(PageCmd::Click(3)))
        ));
        assert!(matches!(
            page.try_send_user(command),
            Err(TrySendError::Closed(PageCmd::NavigateFragment { url, replace: true }))
                if url == fragment
        ));
        assert!(matches!(
            command_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}

/// How long a page's unload or freeze handlers may run once it ends before
/// it is retired regardless (`PageHandle::unload`, `PageHandle::discard`).
pub const PAGE_END_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Finish resident page cleanup before the process unloads native GPU drivers.
/// Call once at process shutdown, after dropping the frontend's page handles
/// and event receivers. Keep the network runtime alive to service cancellation.
/// Further page actors are rejected; ordinary navigation remains asynchronous.
pub fn shutdown_page_threads() {
    crate::trust_js_backend::shutdown_spare_engine();
    crate::page_threads::shutdown();
}

/// [`shutdown_page_threads`] for a browser that has just unloaded its pages
/// ([`PageHandle::unload`]): first give their unload handlers, and the
/// keepalive fetches they started (Fetch #request-keepalive-flag), up to
/// `grace` to finish. Keep the network runtime alive meanwhile.
pub fn shutdown_page_threads_after(grace: std::time::Duration) {
    crate::trust_js_backend::shutdown_spare_engine();
    let deadline = std::time::Instant::now() + grace;
    while std::time::Instant::now() < deadline
        && (crate::page_threads::running() || crate::http::keepalive_fetches_in_flight() > 0)
    {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    crate::page_threads::shutdown();
}

/// Let navigations in this process claim a pre-warmed spare page engine
/// instead of building a cold one. Browsing frontends call this once at
/// startup. With `refill`, each navigation that renders starts warming the
/// next spare; without it, only [`prewarm_page_engine`] creates one. Returns
/// false when `TRUST_NO_SPARE_ENGINE` keeps every navigation cold. Library
/// users and tests never get a spare implicitly.
pub fn enable_spare_page_engine(refill: bool) -> bool {
    crate::trust_js_backend::set_spare_engine_enabled(true, refill)
}

/// Start warming a spare page engine now, if enabled and none is waiting,
/// so that it can serve the next (typically the first) navigation.
pub fn prewarm_page_engine() {
    crate::trust_js_backend::prewarm_spare_engine();
}

/// Whether the startup target can lead to a scripted HTML document. Reuse
/// the navigation parser so a bare hostname, local path, or explicit service
/// port is classified the same way here as at navigation time.
pub fn start_address_may_use_page_engine(address: &str) -> bool {
    match crate::core::parse_navigation_target(address) {
        Ok((crate::doc::Link::Http(url), _)) => matches!(url.scheme(), "http" | "https" | "file"),
        Ok((crate::doc::Link::Gopher(url), _)) => url.is_html() && !url.needs_query(),
        _ => false,
    }
}

/// A navigation's document rendered: warm the next navigation's engine.
pub(crate) fn refill_spare_page_engine() {
    crate::trust_js_backend::refill_spare_engine();
}

pub fn spawn_page(
    html: String,
    env: PageEnv,
) -> (PageHandle, tokio::sync::mpsc::Receiver<PageEvt>) {
    crate::trust_js_backend::spawn_page(html, env)
}

/// [`spawn_page`] for the next Document of `link`'s traversable, which the
/// engine running its browsing context group creates (HTML #navigate keeps a
/// navigable in its group). The handle and events behave as `spawn_page`'s;
/// the events end at once when the engine has gone.
pub fn spawn_page_in(
    link: &TraversableLink,
    html: String,
    env: PageEnv,
) -> (PageHandle, tokio::sync::mpsc::Receiver<PageEvt>) {
    let (cmd_tx, cmds) = tokio::sync::mpsc::channel(16);
    let (interaction_tx, interactions) = tokio::sync::mpsc::channel(16);
    let (hover_tx, hover) = tokio::sync::watch::channel(PageHover {
        node: None,
        x: 0.0,
        y: 0.0,
        metadata: PointerMetadata::default(),
    });
    let (events, event_rx) = tokio::sync::mpsc::channel(16);
    // Without the engine, `events` is dropped with the command.
    link.send(GroupCmd::Load(Box::new(GroupLoad {
        traversable: link.traversable(),
        html,
        env,
        cmds,
        interactions,
        hover,
        events,
    })));
    (
        PageHandle::from_trust_js_parts(cmd_tx, interaction_tx, hover_tx, link.clone()),
        event_rx,
    )
}

/// The worker platform bootstrap source, before [`private_bootstrap`] encloses it.
pub(crate) fn worker_prelude() -> &'static str {
    static PRELUDE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PRELUDE
        .get_or_init(|| {
            let ports = platform_block("/*__PORTS_BEGIN__*/", "/*__PORTS_END__*/");
            let codec = platform_block("/*__SC_CODEC_BEGIN__*/", "/*__SC_CODEC_END__*/");
            let features = platform_block("/*__FEATURES_BEGIN__*/", "/*__FEATURES_END__*/");
            let cookies = platform_block("/*__COOKIE_STORE_BEGIN__*/", "/*__COOKIE_STORE_END__*/");
            let bitmap = platform_block("/*__IMAGE_BITMAP_BEGIN__*/", "/*__IMAGE_BITMAP_END__*/");
            // HTML OffscreenCanvas, its 2D and bitmaprenderer contexts and
            // WebGL are [Exposed=(Window,Worker)].
            let typed=include_str!("js_typed_om.js");
            let canvas = platform_block("/*__CANVAS_BEGIN__*/", "/*__CANVAS_END__*/");
            let fonts = wrapped_platform_block("/*__FONT_LOADING_BEGIN__*/", "/*__FONT_LOADING_END__*/");
            let crypto = platform_block("/*__CRYPTO_BEGIN__*/", "/*__CRYPTO_END__*/");
            let domexception = platform_block("/*__DOMEXCEPTION_BEGIN__*/", "/*__DOMEXCEPTION_END__*/");
            let abort = platform_block("/*__ABORT_BEGIN__*/", "/*__ABORT_END__*/");
            let streams = platform_block("/*__STREAMS_BEGIN__*/", "/*__STREAMS_END__*/");
            let file = platform_block("/*__FILE_BEGIN__*/", "/*__FILE_END__*/");
            let blob_url = platform_block("/*__BLOB_URL_BEGIN__*/", "/*__BLOB_URL_END__*/");
            let fetch = platform_block("/*__FETCH_BEGIN__*/", "/*__FETCH_END__*/");
            let xhr = platform_block("/*__XHR_BEGIN__*/", "/*__XHR_END__*/");
            let websocket = platform_block("/*__WEBSOCKET_BEGIN__*/", "/*__WEBSOCKET_END__*/");
            let eventsource = platform_block("/*__EVENTSOURCE_BEGIN__*/", "/*__EVENTSOURCE_END__*/");
            let dedicated_worker =
                platform_block("/*__DEDICATED_WORKER_BEGIN__*/", "/*__DEDICATED_WORKER_END__*/");
            let cache_storage =
                platform_block("/*__CACHE_STORAGE_BEGIN__*/", "/*__CACHE_STORAGE_END__*/");
            let indexed_db = platform_block("/*__INDEXEDDB_BEGIN__*/", "/*__INDEXEDDB_END__*/");
            let rejection = platform_block("/*__REJECTION_BEGIN__*/", "/*__REJECTION_END__*/");
            let wasm = platform_block("/*__WASM_BEGIN__*/", "/*__WASM_END__*/");
            let urlpattern = platform_block("/*__URLPATTERN_BEGIN__*/", "/*__URLPATTERN_END__*/");
            let permissions =
                platform_block("/*__PERMISSIONS_BEGIN__*/", "/*__PERMISSIONS_END__*/");
            let navigator = platform_block("/*__NAVIGATOR_BEGIN__*/", "/*__NAVIGATOR_END__*/");
            let performance = platform_block("/*__PERFORMANCE_BEGIN__*/", "/*__PERFORMANCE_END__*/");
            let geometry = wrapped_platform_block("/*__GEOMETRY_BEGIN__*/", "/*__GEOMETRY_END__*/");
            let string_list =
                wrapped_platform_block("/*__DOM_STRING_LIST_BEGIN__*/", "/*__DOM_STRING_LIST_END__*/");
            let class_strings =
                platform_block("/*__CLASS_STRINGS_BEGIN__*/", "/*__CLASS_STRINGS_END__*/");
            // The URL and text codec interfaces run inside the worker scope's
            // own function, so its later code binds the pristine interfaces.
            let worker_scope = WORKER_SCOPE
                .replacen(
                    "/*__URL_SHARED__*/",
                    platform_block("/*__URL_BEGIN__*/", "/*__URL_END__*/"),
                    1,
                )
                .replacen(
                    "/*__BASE64_SHARED__*/",
                    platform_block("/*__BASE64_BEGIN__*/", "/*__BASE64_END__*/"),
                    1,
                )
                .replacen(
                    "/*__TEXT_CODEC_SHARED__*/",
                    platform_block("/*__TEXT_CODEC_BEGIN__*/", "/*__TEXT_CODEC_END__*/"),
                    1,
                )
                .replacen(
                    "/*__HANDLER_NAMES_SHARED__*/",
                    platform_block("/*__HANDLER_NAMES_BEGIN__*/", "/*__HANDLER_NAMES_END__*/"),
                    1,
                )
                .replacen(
                    "/*__TRUSTED_TYPES_SHARED__*/",
                    platform_block("/*__TRUSTED_TYPES_BEGIN__*/", "/*__TRUSTED_TYPES_END__*/"),
                    1,
                )
                .replacen(
                    "/*__HTML_EVENTS_SHARED__*/",
                    platform_block("/*__HTML_EVENTS_BEGIN__*/", "/*__HTML_EVENTS_END__*/"),
                    1,
                )
                .replacen(
                    "/*__CONSOLE_SHARED__*/",
                    platform_block("/*__CONSOLE_BEGIN__*/", "/*__CONSOLE_END__*/"),
                    1,
                );
            format!(
                "{domexception}\n{worker_scope}\n{geometry}\n{string_list}\n{navigator}\n{permissions}\n{ports}\n{codec}\n{features}\n{cookies}\n{abort}\n{streams}\n{file}\n{blob_url}\n{fetch}\n{cache_storage}\n{indexed_db}\n{xhr}\n{websocket}\n{eventsource}\n{dedicated_worker}\n{rejection}\n__rejection_bind(__rejection_api);\n{bitmap}\n{WEBGL}\n{typed}\ninstallTypedOM(globalThis,{{__proto__:null}});\n{canvas}\n{fonts}\n{crypto}\n{urlpattern}\n{wasm}\n\
                 __port_api.setCodec(__sc_serialize, __sc_deserialize);\n\
                 __port_api.setStreams(__streams_api);\n\
                 __port_api.setBitmaps(__bitmap_api); __sc_bitmap_codec(__bitmap_api);\n\
                 delete globalThis.__bitmap_api; delete globalThis.__sc_bitmap_codec;\n\
                 __port_api.setCanvases(__canvas_api.offscreenCodec); __sc_canvas_codec(__canvas_api.offscreenCodec);\n\
                 delete globalThis.__canvas_api; delete globalThis.__sc_canvas_codec;\n\
                 __sc_platform_codecs(__crypto_key_api, __file_api);\n\
                 __html_events_ports(__port_api.state); delete globalThis.__html_events_ports;\n\
                 delete globalThis.__crypto_key_api; delete globalThis.__sc_platform_codecs;\n\
                 (function (control) {{\n\
                 \x20   control.installBindings(__port_api);\n\
                 \x20   control.privateResponseEnded = __fetch_api.privateResponseEnded;\n\
                 \x20   control.messageCodec = {{ serialize: __sc_serialize, deserialize: __sc_deserialize }};\n\
                 }})(Reflect.apply(WeakMap.prototype.get, __platform_slots(\"controls\", new WeakMap()), [globalThis]));\n\
                 delete globalThis.__port_api;\n{performance}\n{service_client}\n{service_events}\n{class_strings}",
                WEBGL = include_str!("js_webgl.js"),
                service_client = include_str!("service_worker/client.js"),
                service_events = include_str!("service_worker/events.js"),
            )
        })
        .as_str()
}

/// The AudioWorkletGlobalScope bootstrap (Web Audio #AudioWorkletGlobalScope):
/// the worker platform with the worklet layer, which still sees the port
/// API the worker bootstrap hands out.
pub(crate) fn audio_worklet_prelude() -> &'static str {
    static PRELUDE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PRELUDE
        .get_or_init(|| {
            // The worklet layer sees the port API the worker bootstrap hands
            // out; the interfaces a worklet lacks go after everything else.
            let (layer, cleanup) = include_str!("js_audio_worklet.js")
                .split_once("/*__AUDIO_WORKLET_SCOPE_END__*/")
                .expect("the worklet layer has its cleanup part");
            format!(
                "{}\n{cleanup}",
                worker_prelude().replacen(
                    "delete globalThis.__port_api;",
                    &format!("{layer}\ndelete globalThis.__port_api;"),
                    1,
                )
            )
        })
        .as_str()
}

fn platform_block(begin: &str, end: &str) -> &'static str {
    PRELUDE
        .split_once(begin)
        .and_then(|(_, rest)| rest.split_once(end))
        .map_or("", |(block, _)| block)
}

fn wrapped_platform_block(begin: &str, end: &str) -> String {
    let block = platform_block(begin, end);
    if block.is_empty() {
        String::new()
    } else {
        format!("(function(g) {{\n{block}\n}})(globalThis);")
    }
}

const WORKER_SCOPE: &str = include_str!("js_worker.js");
pub(crate) fn decode_history_updates(json: &str) -> Vec<crate::history::Change> {
    serde_json::from_str(json).unwrap_or_default()
}

fn phase(label: &str) {
    if std::env::var_os("TRUST_NET_TRACE").is_some() {
        eprintln!("js : @{:>6}ms {label}", crate::http::trace_ms());
    }
}

/// HTML activation behavior is independent of author scripts. Both initial
/// loading paths must retain the canonical page actor for native controls.
pub(crate) fn needs_live_dom(dom: &Dom, inline_media: bool) -> bool {
    dom.hover_css_affects_rendering()
        || dom.focus_css_affects_rendering()
        // CSS Animations 1 #animations: the page actor samples the animation
        // origin on the document timeline.
        || dom.css_animations_declared()
        // CSS Containment 2 #update-content-relevancy-for-a-document: auto
        // depends on rendering opportunities even without author scripts.
        || dom.may_have_auto_content_visibility()
        || any_interactive_element(dom, |node, name| {
            // HTML #media-elements, #referrer-policy-attributes and
            // #cors-settings-attribute. A scriptless document can still
            // require an element loader or an inline player.
            (inline_media && matches!(name, "audio" | "video"))
                || (matches!(name, "img" | "image" | "iframe" | "link" | "script")
                    && dom.attr(node, "referrerpolicy").is_some())
                || (dom.is_image_element(node) && dom.attr(node, "crossorigin").is_some())
                || (name == "form" && has_noreferrer(dom, node))
        })
}

/// Deciding whether to keep a realm needs only one matching element.
/// Avoid constructing click targets, removing their ancestors, and
/// collecting two more full descendant lists just to ask if any exist.
/// No listeners are registered during admission. During retirement we
/// check them first. An inline handler itself already keeps the page live.
fn any_interactive_element(dom: &Dom, extra: impl Fn(usize, &str) -> bool) -> bool {
    let mut found = false;
    dom.visit_shadow_including_subtree(dom.document(), |node| {
        if let Some(name) = dom.tag_name(node) {
            found = native_input_target(dom, node)
                || dom.has_tabindex(node)
                || (!matches!(name, "html" | "body") && click_candidate(dom, node))
                || (matches!(name, "a" | "area")
                    && (hyperlink_chooses_referrer(dom, node) || javascript_link(dom, node)))
                || extra(node, name);
        }
        !found
    });
    found
}

pub(crate) fn has_interaction(dom: &Dom, listeners: &std::collections::HashSet<usize>) -> bool {
    !listeners.is_empty() || any_interactive_element(dom, |_, _| false)
}

fn native_input_target(dom: &Dom, node: usize) -> bool {
    matches!(
        dom.tag_name(node),
        Some("form" | "input" | "button" | "select" | "textarea" | "object" | "embed")
    ) || dom.is_contenteditable_host(node)
        || dom.hidden_until_found(node)
        || dom.has_native_input_handler(node)
        || dom.assigned_access_key(node).is_some()
}

/// An `a` or `area` whose hyperlink referrer policy (HTML
/// #hyperlink-referrer-policy) is its own rather than the Document's.
fn hyperlink_chooses_referrer(dom: &Dom, node: usize) -> bool {
    matches!(dom.tag_name(node), Some("a" | "area"))
        && (dom.attr(node, "referrerpolicy").is_some() || has_noreferrer(dom, node))
}

fn has_noreferrer(dom: &Dom, node: usize) -> bool {
    dom.attr(node, "rel").is_some_and(|rel| {
        rel.split_ascii_whitespace()
            .any(|token| token.eq_ignore_ascii_case("noreferrer"))
    })
}

/// A javascript: URL needs an active target Window even when the page
/// contains no script or event handlers. Match the scheme with the same
/// preprocessing as URL #concept-basic-url-parser, without resolving every
/// hyperlink or copying the URL's potentially large source.
fn javascript_link(dom: &Dom, node: usize) -> bool {
    dom.attr(node, "href")
        .or_else(|| dom.attr(node, "xlink:href"))
        .is_some_and(|href| {
            let mut bytes = href
                .bytes()
                .skip_while(|&b| b <= 0x20)
                .filter(|b| !matches!(b, b'\t' | b'\r' | b'\n'));
            b"javascript:".iter().all(|expected| {
                bytes
                    .next()
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
            })
        })
}

#[test]
fn live_dom_probe_matches_interaction_extraction_without_creating_hit_targets() {
    let mut listeners = std::collections::HashSet::new();
    for html in [
        "<p>Plain text</p>",
        "<a href=/page>Ordinary hyperlink</a>",
        "<a href=/page accesskey=p>Command</a>",
        "<a href=/page referrerpolicy=no-referrer>Private</a>",
        "<body onclick='run()'><div style='cursor:pointer'>Action</div>",
        "<div role=button><button>Nested</button></div>",
        "<div tabindex=-1><div tabindex=0>Nested</div></div>",
        "<main hidden=until-found>Disclosure</main>",
        "<div contenteditable=plaintext-only></div>",
        "<details><p>Fallback summary</p></details>",
        "<template><input></template>",
        "<a href='java&#10;script:void 0'>Action</a>",
        "<div><template shadowrootmode=closed><a href=/help accesskey=h>Help</a></template></div>",
        "<svg><a href='javascript:0'><text>Go</text></a></svg>",
        "<html role=button><body role=button>Read</body>",
    ] {
        let dom = Dom::parse_document(html);
        listeners.clear();
        for supplied_listener in [false, true] {
            if supplied_listener {
                listeners.insert(dom.document());
            }
            assert_eq!(
                has_interaction(&dom, &listeners),
                clickable_set_for_dom(&dom, &listeners).1,
                "{html} listener={supplied_listener}"
            );
        }
    }
    let media = Dom::parse_document("<video src='clip.webm'></video>");
    assert!(needs_live_dom(&media, true));
    assert!(!needs_live_dom(&media, false));
    for html in [
        "<a href=/page accesskey=p>Command</a>",
        "<div><template shadowrootmode=closed><a href=/help accesskey=h>Help</a></template></div>",
    ] {
        let dom = Dom::parse_document(html);
        assert!(has_interaction(&dom, &Default::default()), "{html}");
        assert!(needs_live_dom(&dom, false), "{html}");
    }
}

#[test]
#[ignore = "release measurement of document interaction detection"]
fn live_dom_interaction_probe_bench() {
    use std::hint::black_box;
    let empty = Default::default();
    let group =
        "<section><h2>Heading</h2><a href=/chapter>Read</a><p>Text</p></section>".repeat(1000);
    for (name, html) in [
        ("plain", group.clone()),
        ("first", format!("<button>Open</button>{group}")),
        ("last", format!("{group}<input>")),
        (
            "nested",
            "<div role=button><button>Go</button></div>".repeat(1000),
        ),
    ] {
        let dom = Dom::parse_document(&html);
        let old = || clickable_set_for_dom(black_box(&dom), &empty).1;
        let new = || has_interaction(black_box(&dom), &empty);
        assert_eq!(old(), new());
        let elapsed = |probe: &dyn Fn() -> bool| {
            let start = Instant::now();
            for _ in 0..10 {
                black_box(probe());
            }
            start.elapsed().as_nanos() / 10
        };
        let mut times = [[0; 9]; 2];
        let [full, probe] = &mut times;
        for (i, (full, probe)) in full.iter_mut().zip(probe).enumerate() {
            // Alternate the order to balance cache warmup.
            if i.is_multiple_of(2) {
                *full = elapsed(&old);
                *probe = elapsed(&new);
            } else {
                *probe = elapsed(&new);
                *full = elapsed(&old);
            }
        }
        for row in &mut times {
            row.sort_unstable();
        }
        eprintln!(
            "{name} interaction detection in ns, full {}, probe {}",
            times[0][4], times[1][4]
        );
    }
}

#[test]
fn javascript_url_links_keep_a_page_actor_without_other_active_content() {
    for href in [
        "javascript:1",
        "  JavaScRiPt:void 0",
        "jav&#x9;a&#10;script:'new'",
    ] {
        let dom = Dom::parse_document(&format!(r#"<a id="link" href="{href}">x</a>"#));
        let (links, live) = clickable_set_for_dom(&dom, &Default::default());
        assert!(
            live && links.contains(&dom.get_by_id("link").unwrap()),
            "{href}"
        );
    }
    for href in [
        "/javascript:path",
        "./?javascript:test",
        "java script:",
        "javascript2:",
    ] {
        let dom = Dom::parse_document(&format!(r#"<a id="link" href="{href}">x</a>"#));
        assert!(
            !javascript_link(&dom, dom.get_by_id("link").unwrap()),
            "{href}"
        );
    }
}

#[cfg(test)]
pub(crate) fn clickable_set_for_dom(
    dom: &Dom,
    listeners: &std::collections::HashSet<usize>,
) -> (std::collections::HashSet<usize>, bool) {
    clickable_set_in(dom, &listening_walk(dom, listeners), listeners)
}

/// Every composed descendant of the Document (as `Dom::composed_descendants`
/// visits them), with whether it or a composed ancestor (shadow roots
/// included, as `parent_composed` reaches them) has a click listener or an
/// `onclick` content attribute. One walk replaces a composed-ancestor walk
/// per element.
fn listening_walk(dom: &Dom, listeners: &std::collections::HashSet<usize>) -> Vec<(usize, bool)> {
    let listens = |node: usize| listeners.contains(&node) || dom.attr(node, "onclick").is_some();
    let mut walk = Vec::new();
    let mut stack = vec![(dom.document(), listens(dom.document()))];
    while let Some((node, listening)) = stack.pop() {
        if node != dom.document() {
            walk.push((node, listening));
        }
        dom.push_composed_children_with(
            node,
            (node, listening),
            &mut stack,
            |(_, ancestor), child| (child, ancestor || listens(child)),
        );
    }
    walk
}

fn click_candidate(dom: &Dom, node: usize) -> bool {
    match dom.tag_name(node) {
        None => false,
        Some("button") => true,
        // HTML #the-a-element: keep the original image click target and
        // derive ismap coordinates only for an uncancelled activation.
        Some("img") if dom.attr(node, "ismap").is_some() => true,
        Some("a" | "area")
            if dom.attr(node, "download").is_some() && dom.attr(node, "href").is_some() =>
        {
            true
        }
        Some("summary") if dom.is_details_summary(node) => true,
        Some("details") if dom.has_default_summary(node) => true,
        Some(_) => dom.attr(node, "onclick").is_some() || dom.attr(node, "role") == Some("button"),
    }
}

fn clickable_set_in(
    dom: &Dom,
    walk: &[(usize, bool)],
    listeners: &std::collections::HashSet<usize>,
) -> (std::collections::HashSet<usize>, bool) {
    use rustc_hash::FxHashSet;
    use std::collections::HashSet;

    let mut candidates: FxHashSet<usize> = walk
        .iter()
        .map(|&(node, _)| node)
        .filter(|&node| click_candidate(dom, node))
        .collect();
    // A hyperlink with its own referrer policy is followed by the page actor,
    // which applies it (HTML #following-hyperlinks-2).
    let anchors: Vec<usize> = walk
        .iter()
        .filter(|&&(node, listening)| {
            matches!(dom.tag_name(node), Some("a" | "area"))
                && (listening
                    || hyperlink_chooses_referrer(dom, node)
                    || javascript_link(dom, node))
        })
        .map(|&(node, _)| node)
        .collect();
    candidates.extend(listeners.iter().copied());
    let cursor_started = Instant::now();
    // Only an element with a click listener on itself or a composed ancestor
    // becomes an activation target by its `cursor: pointer`.
    let listening: Vec<usize> = walk
        .iter()
        .filter(|&&(_, listening)| listening)
        .map(|&(node, _)| node)
        .collect();
    for node in dom.cursor_style_candidates(&listening) {
        if dom.computed_style(node, "cursor").as_deref() == Some("pointer") {
            candidates.insert(node);
        }
    }
    phase(&format!(
        "extract_live: cursor loop over {} nodes +{}ms",
        listening.len(),
        cursor_started.elapsed().as_millis()
    ));
    candidates.retain(|&node| !matches!(dom.tag_name(node), None | Some("html" | "body")));
    let mut containers = FxHashSet::default();
    for node in candidates.iter().chain(&anchors) {
        let mut current = dom.parent_composed(*node);
        while let Some(parent) = current {
            // Every recorded container's composed ancestors were recorded
            // along with it; the rest of this chain is already present.
            if !containers.insert(parent) {
                break;
            }
            current = dom.parent_composed(parent);
        }
    }
    let mut clickable: HashSet<usize> = candidates
        .iter()
        .copied()
        .filter(|node| !containers.contains(node))
        .collect();
    clickable.extend(anchors);
    // HTML #tabindex-value / #click-focusable: generic focusable elements
    // need their own native activation identity, including nested menus.
    // Do not prune a focus target merely because it contains another target.
    clickable.extend(
        walk.iter()
            .map(|&(node, _)| node)
            .filter(|&node| dom.has_tabindex(node)),
    );
    // An event can bubble to a non-activatable ancestor. Keep
    // dispatch available without making every descendant clickable
    // or redirecting the hit to the listener's target.
    let has_any = !clickable.is_empty()
        || !listeners.is_empty()
        || walk.iter().any(|&(node, _)| native_input_target(dom, node));
    (clickable, has_any)
}

/// The rendering update's activation and hover hit-test metadata from one
/// composed walk: `clickable_set_for_dom` and `hover_set_for_dom`.
pub(crate) fn interaction_sets_for_dom(
    dom: &Dom,
    click_listeners: &std::collections::HashSet<usize>,
    hover_listeners: &std::collections::HashSet<usize>,
) -> InteractionSets {
    let walk = listening_walk(dom, click_listeners);
    let (clickable, has_interaction) = clickable_set_in(dom, &walk, click_listeners);
    let (hover, complete_hover_hits) =
        hover_set_in(dom, walk.iter().map(|&(node, _)| node), hover_listeners);
    InteractionSets {
        clickable,
        has_interaction,
        hover,
        complete_hover_hits,
    }
}

pub(crate) struct InteractionSets {
    pub(crate) clickable: std::collections::HashSet<usize>,
    pub(crate) has_interaction: bool,
    pub(crate) hover: std::collections::HashSet<usize>,
    pub(crate) complete_hover_hits: bool,
}

const HOVER_ATTRS: &[&str] = &[
    "onmouseover",
    "onmouseout",
    "onmouseenter",
    "onmouseleave",
    "onmousemove",
    "onpointerover",
    "onpointerout",
    "onpointerenter",
    "onpointerleave",
    "onpointermove",
];

/// The hover hit-test hosts: elements with pointer/mouse boundary listeners
/// or handler attributes, and whether there are any. With such listeners UI
/// Events needs every element as a possible target (`Dom::set_hover_hosts`
/// treats the set as complete); otherwise the CSS `:hover` candidates.
#[cfg(test)]
pub(crate) fn hover_set_for_dom(
    dom: &Dom,
    listener_hosts: &std::collections::HashSet<usize>,
) -> (std::collections::HashSet<usize>, bool) {
    hover_set_in(
        dom,
        dom.composed_descendants(dom.document()).into_iter(),
        listener_hosts,
    )
}

fn hover_set_in(
    dom: &Dom,
    nodes: impl Iterator<Item = usize>,
    listener_hosts: &std::collections::HashSet<usize>,
) -> (std::collections::HashSet<usize>, bool) {
    let mut hosts = listener_hosts.clone();
    hosts.extend(nodes.filter(|&node| dom.has_any_attr(node, HOVER_ATTRS)));
    let complete = !hosts.is_empty();
    let mut marked = if complete {
        hosts
    } else {
        dom.hover_css_candidates().into_iter().collect()
    };
    marked.retain(|&node| dom.tag_name(node).is_some());
    (marked, complete)
}

#[cfg(test)]
mod interaction_set_tests {
    use super::*;

    /// The single listening walk agrees with the definition it replaces:
    /// a node listens when it or a composed ancestor (`parent_composed`,
    /// which reaches shadow roots and then their hosts) has a click listener
    /// or an `onclick` attribute.
    #[test]
    fn the_listening_walk_matches_the_composed_ancestor_definition() {
        let mut dom = Dom::parse_document(
            "<div id=a onclick=''><p id=p>x<b>y</b></p></div><div id=h><span id=s>light</span></div>\
             <section id=q><a id=link href=/x>z</a><i id=i>w</i></section>\
             <iframe id=f srcdoc='<p>inner</p>'></iframe>",
        );
        let host = dom.get_by_id("h").unwrap();
        let root = dom.attach_shadow(host);
        let wrap = dom.create_element("div");
        let slot = dom.create_element("slot");
        let deep = dom.create_element("em");
        dom.append(wrap, deep);
        dom.append(wrap, slot);
        dom.append(root, wrap);
        let i = dom.get_by_id("i").unwrap();
        assert_eq!(
            dom.composed_children(host),
            [wrap, dom.get_by_id("s").unwrap()]
        );
        for listeners in [
            std::collections::HashSet::new(),
            std::collections::HashSet::from([root]),
            std::collections::HashSet::from([host, i]),
            std::collections::HashSet::from([dom.document()]),
        ] {
            let walk = listening_walk(&dom, &listeners);
            let nodes: Vec<usize> = walk.iter().map(|&(node, _)| node).collect();
            assert_eq!(nodes, dom.composed_descendants(dom.document()));
            for (node, listening) in walk {
                let mut expected = false;
                let mut current = Some(node);
                while let Some(candidate) = current {
                    if listeners.contains(&candidate) || dom.attr(candidate, "onclick").is_some() {
                        expected = true;
                    }
                    current = dom.parent_composed(candidate);
                }
                assert_eq!(listening, expected, "node {node} with {listeners:?}");
            }
        }
    }

    /// With pointer boundary listeners every element is a hover target; the
    /// set then holds only the listener hosts and the serializer marks all.
    #[test]
    fn complete_hover_hits_mark_every_element_without_listing_them() {
        let mut dom =
            Dom::parse_document("<div id=a onmouseover=''><p id=p>x</p></div><span id=s>y</span>");
        let (a, s) = (dom.get_by_id("a").unwrap(), dom.get_by_id("s").unwrap());
        let sets = interaction_sets_for_dom(&dom, &Default::default(), &Default::default());
        assert!(sets.complete_hover_hits);
        assert_eq!(sets.hover, std::collections::HashSet::from([a]));
        dom.set_hover_hosts(sets.hover, sets.complete_hover_hits);
        let html = dom.serialize_live(dom.document(), &Default::default());
        assert!(
            html.contains(&format!("data-trust-hover=\"{s}\"")),
            "{html}"
        );
    }
}

#[cfg(test)]
pub(crate) fn confined_boundaries(
    dom: &Dom,
    live_regions: &std::collections::HashSet<usize>,
    live_boundaries: &std::collections::HashSet<usize>,
    targets: Option<&[(crate::dom::NodeId, crate::dom::DirtyKind)]>,
) -> Option<Vec<(crate::dom::NodeId, BoundaryTier)>> {
    let targets = targets.filter(|targets| !targets.is_empty())?;
    let mut boundaries = Vec::new();
    for &(node, kind) in targets {
        let boundary = dom
            .relayout_boundary(node, kind, live_regions)
            .map(|node| (node, BoundaryTier::Size))
            .or_else(|| {
                dom.nearest_cached_boundary(node, kind, live_boundaries)
                    .map(|node| {
                        let tier = if kind == crate::dom::DirtyKind::Paint {
                            BoundaryTier::Paint
                        } else {
                            BoundaryTier::WidthStable
                        };
                        (node, tier)
                    })
            })?;
        if boundary.1 != BoundaryTier::Paint && !patchable_boundary(dom, boundary.0) {
            return None;
        }
        if !boundaries.iter().any(|(node, _)| *node == boundary.0) {
            boundaries.push(boundary);
        }
    }
    Some(boundaries)
}

#[cfg(test)]
fn patchable_boundary(dom: &Dom, boundary: crate::dom::NodeId) -> bool {
    let mut current = dom.parent_composed(boundary);
    while let Some(node) = current {
        if dom.tag_name(node) == Some("a") && dom.attr(node, "href").is_some() {
            return false;
        }
        current = dom.parent_composed(node);
    }
    !dom.composed_descendants(boundary).iter().any(|&node| {
        matches!(dom.tag_name(node), Some("input" | "select" | "textarea"))
            || dom.is_contenteditable_host(node)
    })
}

#[cfg(test)]
pub(crate) fn render_canonical(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b' ' {
            let mut name_end = index + 1;
            while name_end < bytes.len()
                && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
            {
                name_end += 1;
            }
            if name_end > index + 1
                && bytes.get(name_end) == Some(&b'=')
                && bytes.get(name_end + 1) == Some(&b'"')
            {
                let name = &html[index + 1..name_end];
                if matches!(name, "class" | "alt" | "title") || name.starts_with("aria-") {
                    let mut value_end = name_end + 2;
                    while value_end < bytes.len() && bytes[value_end] != b'"' {
                        value_end += 1;
                    }
                    index = (value_end + 1).min(bytes.len());
                    continue;
                }
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(output).unwrap_or_else(|_| html.to_string())
}

pub fn external_scripts(html: &str) -> Vec<String> {
    let dom = Dom::parse_document(html);
    dom.script_nodes()
        .into_iter()
        .filter(|&node| dom.script_kind(node) == Some(ScriptKind::Classic))
        .filter_map(|node| dom.script_source(node).map(str::to_owned))
        .collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExternalResourceKind {
    Script,
    Sheet,
    Preload,
    Sprite,
}

pub(crate) struct ExternalResource {
    pub(crate) nonce: Option<String>,
    /// The owning Document's mode at discovery (HTML #link-type-stylesheet).
    pub quirks: bool,
    pub kind: ExternalResourceKind,
    pub source: String,
    pub cross_origin: Option<String>,
    pub initiator: &'static str,
    pub render_blocking: bool,
    /// The element's `charset` attribute: a style sheet's environment
    /// encoding label (HTML #link-type-stylesheet).
    pub charset: Option<String>,
    /// The state of the element's `referrerpolicy` attribute (HTML
    /// #referrer-policy-attributes); `None` is the empty string, which takes
    /// the Document's policy container's policy.
    pub referrer_policy: Option<crate::referrer_policy::ReferrerPolicy>,
}

impl ExternalResource {
    pub fn destination(&self) -> &'static str {
        match self.kind {
            ExternalResourceKind::Script | ExternalResourceKind::Preload => "script",
            ExternalResourceKind::Sheet => "style",
            ExternalResourceKind::Sprite => "image",
        }
    }

    pub fn cors_credentials(&self) -> Option<crate::http::CredentialsMode> {
        element_cors_credentials(
            self.cross_origin.as_deref(),
            self.kind == ExternalResourceKind::Preload,
        )
    }
}

/// HTML #translate-a-preload-destination: the `as` keywords (an enumerated
/// attribute without missing or invalid value defaults) that are preload
/// destinations, translated by Fetch #concept-potential-destination-translate.
pub(crate) fn preload_destination(value: &str) -> Option<&'static str> {
    [
        ("fetch", ""),
        ("font", "font"),
        ("image", "image"),
        ("script", "script"),
        ("style", "style"),
        ("track", "track"),
    ]
    .into_iter()
    .find_map(|(keyword, destination)| value.eq_ignore_ascii_case(keyword).then_some(destination))
}

/// HTML #match-preload-type, with MIME Sniffing's MIME type groups.
pub(crate) fn preload_type_matches(type_: &str, destination: &str) -> bool {
    if type_.is_empty() || destination.is_empty() {
        return true;
    }
    let Some((kind, subtype)) = type_.split(';').next().and_then(|essence| {
        let (kind, subtype) = essence.trim().split_once('/')?;
        (!kind.is_empty() && !subtype.trim().is_empty()).then(|| {
            (
                kind.to_ascii_lowercase(),
                subtype.trim().to_ascii_lowercase(),
            )
        })
    }) else {
        return false;
    };
    let essence = format!("{kind}/{subtype}");
    match destination {
        "script" => crate::http::is_javascript_mime_type(&essence),
        "image" => {
            matches!(
                subtype.as_str(),
                "png"
                    | "apng"
                    | "jpeg"
                    | "pjpeg"
                    | "gif"
                    | "webp"
                    | "avif"
                    | "bmp"
                    | "svg+xml"
                    | "x-icon"
                    | "vnd.microsoft.icon"
            ) && kind == "image"
        }
        "font" => {
            kind == "font"
                || matches!(
                    essence.as_str(),
                    "application/font-cff"
                        | "application/font-off"
                        | "application/font-sfnt"
                        | "application/font-ttf"
                        | "application/font-woff"
                        | "application/vnd.ms-fontobject"
                        | "application/vnd.ms-opentype"
                )
        }
        "style" => essence == "text/css",
        "track" => essence == "text/vtt",
        _ => false,
    }
}

/// HTML #link-type-modulepreload and Fetch's script-like destinations. An
/// unknown `as` keyword is in no state, so the algorithm uses `script`.
pub(crate) fn modulepreload_destination(value: &str) -> Option<&'static str> {
    const MODULE_DESTINATIONS: &[&str] = &[
        "audioworklet",
        "json",
        "paintworklet",
        "script",
        "serviceworker",
        "sharedworker",
        "style",
        "text",
        "worker",
    ];
    if let Some(&destination) = MODULE_DESTINATIONS
        .iter()
        .find(|key| value.eq_ignore_ascii_case(key))
    {
        Some(destination)
    } else if ["fetch", "font", "image", "track"]
        .iter()
        .any(|key| value.eq_ignore_ascii_case(key))
    {
        None
    } else {
        Some("script")
    }
}

/// HTML #create-a-potential-cors-request and #fetch-a-single-module-script:
/// absent/anonymous module crossorigin uses same-origin credentials, whereas
/// an ordinary no-CORS element includes credentials. Invalid values select
/// Anonymous, not No CORS. Keep this separate from the Referer policy.
pub(crate) fn element_cors_credentials(
    cross_origin: Option<&str>,
    module: bool,
) -> Option<crate::http::CredentialsMode> {
    match cross_origin {
        Some(value) if value.eq_ignore_ascii_case("use-credentials") => {
            Some(crate::http::CredentialsMode::Include)
        }
        Some(_) => Some(crate::http::CredentialsMode::SameOrigin),
        None if module => Some(crate::http::CredentialsMode::SameOrigin),
        None => None,
    }
}

/// Preserve the element's request context when the preload scanner starts its
/// fetch. The old URL-only lists lost crossorigin/mode. One parse also replaces
/// four independent scans, while retaining the existing per-kind/source order.
pub(crate) fn external_resources(html: &str) -> Vec<ExternalResource> {
    external_resources_at(html, 640.0, 384.0, 1.0)
}

pub(crate) fn external_resources_at(
    html: &str,
    width: f32,
    height: f32,
    density: f32,
) -> Vec<ExternalResource> {
    let mut dom = Dom::parse_document(html);
    dom.set_viewport_px(width, height);
    dom.set_device_pixel_ratio(density);
    external_resources_in(&dom)
}

/// HTML #render-blocking-mechanism, #link-type-stylesheet and
/// #prepare-the-script-element. Snapshot this at request setup, before a body
/// appears or the author changes media/blocking. The preload scanner and
/// prebuilt parser can see nodes the parser has not reached (below watermark).
pub(crate) fn resource_render_blocking(
    dom: &Dom,
    node: usize,
    parser_inserted: bool,
    watermark: usize,
) -> bool {
    if dom.is_style_pi(node) {
        return parser_inserted && dom.instruction_blocks_script(node);
    }
    let implicit = parser_inserted
        && match dom.tag_name(node) {
            Some("link" | "style") => true,
            Some("script") => {
                dom.script_kind(node) == Some(ScriptKind::Classic)
                    && dom.attr(node, "async").is_none()
                    && dom.attr(node, "defer").is_none()
            }
            _ => false,
        };
    if !implicit && !has_render_token(dom, node) {
        return false;
    }
    let Some(document) = dom.owner_document(node) else {
        return false;
    };
    if dom.document_content_type(document) != "text/html" || !dom.is_html_element(node) {
        return false;
    }
    if matches!(dom.tag_name(node), Some("link" | "style"))
        && (dom.attr(node, "disabled").is_some()
            || dom
                .attr(node, "media")
                .is_some_and(|media| !media.is_empty() && !dom.media_matches_for(node, media)))
    {
        return false;
    }
    let body = dom
        .child_iter(document)
        .find(|&id| dom.tag_name(id).is_some())
        .filter(|&id| dom.is_html_element(id) && dom.tag_name(id) == Some("html"))
        .and_then(|root| {
            dom.child_iter(root).find(|&id| {
                matches!(dom.tag_name(id), Some("body" | "frameset")) && dom.is_html_element(id)
            })
        });
    body.is_none_or(|id| parser_inserted && node < id && id < watermark)
}

pub(crate) fn has_render_token(dom: &Dom, node: usize) -> bool {
    dom.attr(node, "blocking").is_some_and(|tokens| {
        tokens
            .split_ascii_whitespace()
            .any(|token| token.eq_ignore_ascii_case("render"))
    })
}

pub(crate) fn external_resources_in(dom: &Dom) -> Vec<ExternalResource> {
    let blocks = |node| resource_render_blocking(dom, node, true, usize::MAX);
    let mut scripts = Vec::new();
    let mut sheets = Vec::new();
    let mut modules = Vec::new();
    let mut sprites = Vec::new();
    let mut seen_sheets = std::collections::HashSet::new();
    let mut seen_modules = std::collections::HashSet::new();
    let mut seen_sprites = std::collections::HashSet::new();
    // HTML #speculative-html-parsing. The scanner may discover a meta
    // policy whose execution boundary only the real parser knows. Defer
    // script fetches there. Reuse this parse, including character references.
    let scan_scripts = !dom
        .content_policies(dom.document())
        .iter()
        .any(crate::http::embedding::ContentPolicy::controls_scripts);
    if scan_scripts {
        for node in dom.script_nodes() {
            if let Some(source) = dom.script_source(node)
                && dom.script_kind(node) == Some(ScriptKind::Classic)
            {
                scripts.push(ExternalResource {
                    nonce: None,
                    quirks: dom.in_quirks_mode(node),
                    kind: ExternalResourceKind::Script,
                    source: source.to_owned(),
                    cross_origin: dom.attr(node, "crossorigin").map(str::to_string),
                    initiator: "script",
                    render_blocking: blocks(node),
                    charset: dom.attr(node, "charset").map(str::to_string),
                    referrer_policy: dom
                        .attr(node, "referrerpolicy")
                        .and_then(crate::referrer_policy::ReferrerPolicy::parse_attribute),
                });
            }
        }
    }
    for node in dom.shadow_including_subtree(dom.document()) {
        let tag = dom.tag_name(node);
        let rel_has = |name: &str| {
            dom.attr(node, "rel").is_some_and(|rel| {
                rel.split_ascii_whitespace()
                    .any(|part| part.eq_ignore_ascii_case(name))
            })
        };
        let request = |kind, source: &str| ExternalResource {
            nonce: (kind == ExternalResourceKind::Sheet)
                .then(|| dom.script_nonce(node))
                .filter(|n| !n.is_empty())
                .map(str::to_owned),
            quirks: dom.in_quirks_mode(node),
            kind,
            source: source.to_string(),
            cross_origin: dom.attr(node, "crossorigin").map(str::to_string),
            // HTML #default-fetch-and-process-the-linked-resource uses css
            // for stylesheets; #fetch-a-single-module-script uses script,
            // including modulepreload. Some current engines instead expose
            // link for both; Resource Timing's informative table is not the
            // request-construction algorithm.
            initiator: match (kind, tag) {
                (ExternalResourceKind::Sheet, _) => "css",
                (ExternalResourceKind::Preload, _) => "script",
                (_, Some("link")) => "link",
                (_, Some("script")) => "script",
                _ => "other",
            },
            render_blocking: (kind == ExternalResourceKind::Sheet || tag == Some("script"))
                && blocks(node),
            charset: dom.attr(node, "charset").map(str::to_string),
            // SVG `use` has no referrerpolicy attribute.
            referrer_policy: matches!(tag, Some("link" | "script"))
                .then(|| dom.attr(node, "referrerpolicy"))
                .flatten()
                .and_then(crate::referrer_policy::ReferrerPolicy::parse_attribute),
        };
        if tag == Some("link")
            && dom.is_stylesheet_link(node)
            && let Some(source) = dom.attr(node, "href")
            && seen_sheets.insert(source.to_string())
        {
            sheets.push(request(ExternalResourceKind::Sheet, source));
        }
        let module = if !scan_scripts {
            None
        } else if tag == Some("link") && rel_has("modulepreload") {
            // Only matching script-destination requests can feed the authoritative
            // modulepreload fetch. A differently configured link will fetch when processed.
            (modulepreload_destination(dom.attr(node, "as").unwrap_or_default()) == Some("script"))
                .then(|| dom.attr(node, "href"))
                .flatten()
        } else if tag == Some("script") && dom.script_kind(node) == Some(ScriptKind::Module) {
            dom.script_source(node)
        } else {
            None
        };
        if let Some(source) = module
            && seen_modules.insert(source.to_string())
        {
            modules.push(request(ExternalResourceKind::Preload, source));
        }
        if tag == Some("use")
            && let Some(file) = sprite_file(dom, node)
            && seen_sprites.insert(file.to_string())
        {
            sprites.push(request(ExternalResourceKind::Sprite, file));
        }
    }
    scripts.extend(sheets);
    scripts.extend(modules);
    scripts.extend(sprites);
    scripts
}

pub fn external_stylesheets(html: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    Dom::parse_document(html)
        .stylesheet_links()
        .into_iter()
        .filter(|href| seen.insert(href.clone()))
        .collect()
}

fn sprite_file(dom: &Dom, node: usize) -> Option<&str> {
    let href = dom.external_use_href(node)?;
    let file = href.split_once('#').map_or(href, |(file, _)| file);
    // SVG 2 #UseElement disallows data URLs, irrespective of the
    // optional fragment. Origin checks follow URL resolution.
    (!file
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("data:")))
    .then_some(file)
}

pub fn sprite_use_sheets(html: &str) -> Vec<String> {
    let dom = Dom::parse_document(html);
    let mut seen = std::collections::HashSet::new();
    let mut sheets = Vec::new();
    for node in dom.shadow_including_subtree(dom.document()) {
        if let Some(file) = sprite_file(&dom, node)
            && seen.insert(file.to_string())
        {
            sheets.push(file.to_string());
        }
    }
    sheets
}

pub fn module_preloads(html: &str) -> Vec<String> {
    let dom = Dom::parse_document(html);
    let mut seen = std::collections::HashSet::new();
    let mut targets = Vec::new();
    for node in dom.shadow_including_subtree(dom.document()) {
        let target = match dom.tag_name(node) {
            Some("link")
                if dom.attr(node, "rel").is_some_and(|rel| {
                    rel.split_ascii_whitespace()
                        .any(|word| word.eq_ignore_ascii_case("modulepreload"))
                }) =>
            {
                dom.attr(node, "href")
            }
            Some("script") if dom.script_kind(node) == Some(ScriptKind::Module) => {
                dom.script_source(node)
            }
            _ => None,
        };
        if let Some(target) = target
            && seen.insert(target.to_string())
        {
            targets.push(target.to_string());
        }
    }
    targets
}
