//! Frontend-neutral browser controller, input vocabulary, and coordinate types.
//!
//! CSSOM View exposes viewport and pointer geometry in CSS pixels, while the
//! native window surface is sized in physical device pixels.  This module keeps
//! those spaces distinct; only a frontend renderer applies [`ScaleFactor`].
//! See CSSOM View §4 and CSS Values and Units §6.2.

use std::collections::VecDeque;
use std::sync::Arc;
#[cfg(test)]
use std::sync::mpsc;

use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::doc::Link;
use crate::{gemini, gopher, http, oneshot};

mod events;
#[cfg(test)]
mod service_worker_no_content_tests;
#[cfg(test)]
mod service_worker_static_tests;

/// A DOM boundary point in a Text node (DOM #concept-boundary-point): the
/// node's arena id and an offset in UTF-16 code units of its data. Layout
/// attributes painted text to these points, so a user's selection is the
/// same in the frontend that paints it and the page that owns it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextPoint {
    pub node: usize,
    pub offset: u32,
}

/// A position in logical/CSS pixels relative to the content viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CssPoint {
    pub x: f32,
    pub y: f32,
}

impl CssPoint {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// A size in logical/CSS pixels. This is the coordinate space layout consumes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CssSize {
    pub width: f32,
    pub height: f32,
}

impl CssSize {
    pub fn new(width: f32, height: f32) -> Self {
        Self {
            width: finite_non_negative(width),
            height: finite_non_negative(height),
        }
    }
}

/// A size in physical framebuffer pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhysicalSize {
    pub width: u32,
    pub height: u32,
}

impl PhysicalSize {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// Device pixels per logical/CSS pixel, normally supplied by the windowing OS.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScaleFactor(f64);

impl ScaleFactor {
    pub fn new(value: f64) -> Self {
        if value.is_finite() && value > 0.0 {
            Self(value)
        } else {
            Self(1.0)
        }
    }

    pub const fn get(self) -> f64 {
        self.0
    }
}

impl Default for ScaleFactor {
    fn default() -> Self {
        Self(1.0)
    }
}

/// The explicit relationship between CSS layout and the physical surface.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ViewportMetrics {
    pub css: CssSize,
    pub physical: PhysicalSize,
    pub scale_factor: ScaleFactor,
}

impl ViewportMetrics {
    pub fn from_physical(physical: PhysicalSize, scale_factor: ScaleFactor) -> Self {
        let scale = scale_factor.get();
        Self {
            css: CssSize::new(
                (f64::from(physical.width) / scale) as f32,
                (f64::from(physical.height) / scale) as f32,
            ),
            physical,
            scale_factor,
        }
    }

    /// Convert a native physical-pixel pointer position to CSS coordinates.
    pub fn physical_to_css(self, x: f64, y: f64) -> CssPoint {
        let scale = self.scale_factor.get();
        CssPoint::new((x / scale) as f32, (y / scale) as f32)
    }
}

fn finite_non_negative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub meta: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Character(String),
    Enter,
    Escape,
    Backspace,
    Delete,
    Tab,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Home,
    End,
    PageUp,
    PageDown,
    Other(String),
}

impl Key {
    pub fn dom_name(&self) -> &str {
        match self {
            Key::Character(value) | Key::Other(value) => value,
            Key::Enter => "Enter",
            Key::Escape => "Escape",
            Key::Backspace => "Backspace",
            Key::Delete => "Delete",
            Key::Tab => "Tab",
            Key::ArrowLeft => "ArrowLeft",
            Key::ArrowRight => "ArrowRight",
            Key::ArrowUp => "ArrowUp",
            Key::ArrowDown => "ArrowDown",
            Key::Home => "Home",
            Key::End => "End",
            Key::PageUp => "PageUp",
            Key::PageDown => "PageDown",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyState {
    Pressed,
    Released,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyInput {
    pub key: Key,
    /// UI Events physical key identity; empty when the input source cannot provide it.
    pub code: String,
    pub location: u32,
    pub state: KeyState,
    pub modifiers: Modifiers,
    pub repeat: bool,
    pub composing: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerButton {
    Primary,
    Auxiliary,
    Secondary,
    Back,
    Forward,
    Other(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonState {
    Pressed,
    Released,
}

/// Unit for a wheel/touchpad delta, mirroring UI Events' `deltaMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollUnit {
    CssPixel,
    Line,
    Page,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollDelta {
    pub dx: f32,
    pub dy: f32,
    pub unit: ScrollUnit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImeAction {
    Enabled,
    Preedit {
        text: String,
        cursor: Option<(usize, usize)>,
    },
    Commit(String),
    Disabled,
}

/// A Fullscreen API change of the top-level viewport the embedding frontend
/// must present (see [`BrowserController::take_fullscreen_change`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullscreenChange {
    /// Make the page viewport fill the screen, then answer with
    /// `UserAction::FullscreenResult` for this request.
    Enter(u64),
    /// Restore the normal viewport. A page's exit request is answered with
    /// `UserAction::FullscreenResult` once the restored viewport was sent.
    Exit(Option<u64>),
}

/// Input and browser commands accepted by the shared controller. Native
/// frontends translate their own event types once at their boundary.
#[derive(Clone, Debug, PartialEq)]
pub enum UserAction {
    PointerLockResult {
        request: u64,
        error: Option<String>,
    },
    /// The frontend's answer to a page clipboard write.
    ClipboardResult {
        request: u64,
        ok: bool,
    },
    /// The frontend's answer to a file prompt from `take_file_picker`: the chosen paths, or
    /// `None` when the user dismissed it.
    FilePickerResult {
        request: u64,
        files: Option<Vec<std::path::PathBuf>>,
    },
    /// Native files dragged over the page from another application, with the immediate user
    /// selection resolved by the frontend's hit test.
    FileDrag(crate::js::FileDrag),
    ReleasePointerLock,
    InputModifiers(Modifiers),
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
    Navigate(String),
    Back,
    Forward,
    Reload,
    /// The user agent's "stop loading" (HTML #nav-stop): cancel the ongoing
    /// navigation and the document's in-flight fetches. A resident page and
    /// its scripts keep running.
    Stop,
    /// Drop the resident page and stop its scripts (the `kill` command).
    Kill,
    /// The user's copy action on the live page (Clipboard API
    /// #copy-action): its `copy` listeners decide what reaches the
    /// clipboard, delivered like a page clipboard write.
    Copy,
    /// Supply a text-selection projection for controls without a DOM text-selection API.
    CopyWithEditor {
        editor: crate::js::EditableState,
    },
    /// The user's native paste action, with the text representation supplied
    /// by the frontend after its key default (Clipboard API #paste-action).
    Paste {
        text: Option<String>,
        editor: Option<crate::js::EditableState>,
    },
    /// A close request (HTML #close-requests: the Escape key). With a live
    /// page the page runs the close request steps first; when nothing there
    /// consumes it, the controller stops loading ("alternative processing").
    CloseRequest(Modifiers),
    /// The frontend's answer to `FullscreenChange::Enter`.
    FullscreenResult {
        request: u64,
        ok: bool,
    },
    /// The frontend left fullscreen on its own (Fullscreen API #ui).
    ExitFullscreen,
    Resize(CssSize),
    /// Output-device pixels per CSS pixel (monitor scale / browser zoom
    /// density), kept separate from CSS viewport geometry.
    DevicePixelRatio(f32),
    /// Client-window origin in CSS pixels, independent of viewport scrolling.
    ScreenPosition(i32, i32),
    Focus(bool),
    /// The native window became hidden (`true`) or visible again.
    Occluded(bool),
    /// The frontend shows this controller's top-level traversable (`true`),
    /// or keeps it out of view, as a tab in the background (HTML
    /// #page-visibility: the traversable's system visibility state).
    Visible(bool),
    PointerMove(CssPoint),
    PointerButton {
        position: CssPoint,
        button: PointerButton,
        state: ButtonState,
    },
    Scroll(ScrollDelta),
    SetViewportScroll(CssPoint),
    Key(KeyInput),
    TextInput(String),
    Ime(ImeAction),
    /// Activate a semantic page target produced by layout hit testing.
    Activate(Link),
    /// Pointer transition target in the resident JavaScript actor.
    PageHover {
        actor: Option<usize>,
        position: CssPoint,
        metadata: crate::js::PointerMetadata,
    },
    PageTouch(crate::touch::TouchInput),
    PageWheel(crate::js::WheelInput),
    PagePointerButton {
        actor: Option<usize>,
        position: CssPoint,
        pressed: bool,
        button: i16,
        metadata: crate::js::PointerMetadata,
    },
    /// Move native page focus, including clicking non-interactive content.
    /// This is distinct from the window's system-focus notification above.
    PageFocus {
        actor: Option<usize>,
    },
    /// `PageFocus` by sequential (keyboard) focus navigation, which
    /// indicates focus (Selectors 4 #the-focus-visible-pseudo).
    KeyboardFocus {
        actor: Option<usize>,
    },
    /// User-edited value/checkedness for a live form control.
    SetFormValue {
        actor: Option<usize>,
        value: String,
        checked: Option<bool>,
    },
    /// HTML #selector-open: the frontend's drop-down box of a live select
    /// opened or closed.
    PickerOpen {
        node: usize,
        open: bool,
    },
    PickValue {
        node: usize,
        choice: Box<crate::input_picker::Choice>,
    },
    /// HTML #concept-select-pick / #concept-select-toggle of a live select's
    /// option through the frontend's drop-down box.
    PickSelectOption {
        select: usize,
        option: usize,
        toggle: bool,
    },
    EditFormText {
        node: usize,
        value: String,
        edit: crate::js::TextEdit,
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
    /// Deliver a native key press to the focused live DOM node. The resident
    /// actor reports whether to suppress the frontend's editing/form default.
    PageKey {
        node: usize,
        input: KeyInput,
    },
    PageEditKey {
        node: Option<usize>,
        input: KeyInput,
        text: Option<String>,
    },
    /// Dispatch the shortcut before the frontend reads a native clipboard.
    PagePasteKey(KeyInput),
    /// Dispatch the shortcut before the frontend requests Copy.
    PageCopyKey(KeyInput),
    /// Submit through the live actor first, falling back to HTML's native
    /// application/x-www-form-urlencoded submission when not canceled.
    SubmitForm {
        form: crate::doc::Form,
        submitter: Option<usize>,
    },
    SetNestedScroll {
        actor: Option<usize>,
        top: f32,
        left: f32,
    },
}

/// Cross-thread invalidation target. The winit frontend implements this with
/// `EventLoopProxy`; the browser controller never depends on winit itself.
pub trait WakeSink: Send + Sync {
    fn wake(&self);
}

/// Cloneable invalidation hook for network, image, JavaScript, and other
/// asynchronous browser workers. Calling it schedules native event-loop work;
/// it never renders on the worker thread.
#[derive(Clone)]
pub struct InvalidationHandle {
    wake: Arc<dyn WakeSink>,
}

impl InvalidationHandle {
    pub fn request_redraw(&self) {
        self.wake.wake();
    }
}

impl<F> WakeSink for F
where
    F: Fn() + Send + Sync,
{
    fn wake(&self) {
        self();
    }
}

#[derive(Clone, Debug)]
struct HistoryEntry {
    navigation: crate::history::Slot,
    same_document_generation: Option<u64>,
    target: Link,
    fallback_http: bool,
    /// Trusted in-process documents have no transport to refetch from.
    /// Retain their small source so Back/Forward uses the same history path.
    internal_source: Option<Vec<u8>>,
    dict_view: Option<crate::dict::SavedView>,
    gopher_page: Option<gopher::Page>,
    gemini_page: Option<Box<gemini::Response>>,
    scroll: CssPoint,
}

impl HistoryEntry {
    fn from_page(page: BrowserPage, scroll: CssPoint, navigation: crate::history::Slot) -> Self {
        let dict_view = match &page.document {
            FetchedDocument::Dict(dict) => Some(dict.saved_view()),
            _ => None,
        };
        let (internal_source, gopher_page, gemini_page) = match page.document {
            FetchedDocument::Internal(source) => (Some(source), None, None),
            FetchedDocument::Gopher(page) => (None, Some(page), None),
            FetchedDocument::Gemini(response) => (None, None, Some(response)),
            _ => (None, None, None),
        };
        Self {
            navigation,
            same_document_generation: None,
            target: page.target,
            fallback_http: page.fallback_http,
            internal_source,
            dict_view,
            gopher_page,
            gemini_page,
            scroll,
        }
    }
}

/// A traversable's session history as a closed or discarded tab keeps it:
/// each entry's address and scroll position, without its documents (HTML
/// #session-history-entry). Small cached replies are dropped too; the
/// entries load again when traversed.
#[derive(Clone, Debug, Default)]
pub struct SessionHistory {
    back: Vec<HistoryEntry>,
    current: Option<HistoryEntry>,
    /// Forward entries, the nearest last (as `BrowserController::forward`).
    forward: Vec<HistoryEntry>,
}

impl SessionHistory {
    /// A history of one entry at `address`, such as a Telnet session's.
    pub fn for_address(address: &str) -> Self {
        let (target, fallback_http) = parse_navigation_target(address)
            .unwrap_or_else(|_| (Link::External(address.to_owned()), false));
        Self {
            back: Vec::new(),
            current: Some(HistoryEntry {
                navigation: None,
                same_document_generation: None,
                target,
                fallback_http,
                internal_source: None,
                dict_view: None,
                gopher_page: None,
                gemini_page: None,
                scroll: CssPoint::default(),
            }),
            forward: Vec::new(),
        }
    }

    /// The address the history's current entry loads.
    pub fn current_address(&self) -> Option<String> {
        self.current.as_ref().map(|entry| entry.target.to_string())
    }

    fn light(entry: &HistoryEntry) -> HistoryEntry {
        HistoryEntry {
            same_document_generation: None,
            gopher_page: None,
            gemini_page: None,
            ..entry.clone()
        }
    }
}

/// The file-picker request id reserved for a Gopher+ form's `ChooseF:`.
const ASK_FILE_REQUEST: u64 = u64::MAX;

/// Raw protocol result retained by the shared controller. HTTP responses feed
/// the canonical DOM/CSS-pixel graphical layout path; the other protocol
/// presentation models can be added without changing navigation or wakeups.
#[derive(Debug)]
pub enum FetchedDocument {
    Gopher(crate::gopher::Page),
    Gemini(Box<gemini::Response>),
    Http(Box<http::Response>),
    OneShot(Vec<u8>),
    Finger(crate::finger::Page),
    Whois(crate::whois::Page),
    Rdap(crate::rdap::Page),
    Dict(Box<crate::dict::Page>),
    /// A trusted, in-process Gemtext document such as `about:help`.
    Internal(Vec<u8>),
}

#[derive(Debug)]
pub struct BrowserPage {
    target: Link,
    fallback_http: bool,
    pub document: FetchedDocument,
    pub status: String,
    /// Only documents without an HTTP response can need a separate
    /// presentation. A browser-owned HTTP document keeps a single current
    /// rendering with its bytes for viewport and decoded-image relayout.
    rendered: Option<Box<http::RenderedPage>>,
    /// Revision of the typed presentation or its static reflow inputs.
    /// Pure interaction changes can advance `revision` independently.
    rendered_revision: u64,
    /// Static source or base changed without a corresponding typed layout.
    static_render_invalidated: bool,
    revision: u64,
}

impl BrowserPage {
    pub fn address(&self) -> String {
        self.target.to_string()
    }

    pub fn rendered_page(&self) -> Option<&http::RenderedPage> {
        match &self.document {
            FetchedDocument::Http(response) => response.rendered.as_deref(),
            _ => self.rendered.as_deref(),
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn rendered_revision(&self) -> u64 {
        self.rendered_revision
    }

    pub fn static_render_invalidated(&self) -> bool {
        self.static_render_invalidated
    }

    fn adopt_rendered_page(&mut self, rendered: Box<http::RenderedPage>) {
        // Keep the settled serialization and all relayout inputs (fonts,
        // image policy and forms) together when a live page becomes static.
        match &mut self.document {
            FetchedDocument::Http(response) => response.rendered = Some(rendered),
            _ => self.rendered = Some(rendered),
        }
        self.static_render_invalidated = false;
    }

    pub fn target(&self) -> &Link {
        &self.target
    }

    /// HTML #meta-referrer: use the document's latest policy for actions
    /// initiated by the frontend.
    fn update_referrer_policy(&mut self, policy: Option<crate::referrer_policy::ReferrerPolicy>) {
        if let (FetchedDocument::Http(response), Some(policy)) = (&mut self.document, policy) {
            response.referrer_policy = Some(policy);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavigationIntent {
    New,
    Replace,
    Reload,
    Traverse(i32),
}

impl NavigationIntent {
    fn submission(source: Option<&http::NavigationInitiator>) -> Self {
        if source.is_some_and(|source| source.replace_submission) {
            Self::Replace
        } else {
            Self::New
        }
    }

    fn timing_type(self) -> http::NavigationType {
        match self {
            Self::Reload => http::NavigationType::Reload,
            Self::Traverse(_) => http::NavigationType::BackForward,
            Self::New | Self::Replace => http::NavigationType::Navigate,
        }
    }
}

/// What runs once the live page answers whether unloading is canceled
/// (HTML #checking-if-unloading-is-canceled).
enum AfterUnloadCheck {
    /// A navigation the user started from the browser's interface.
    Action(UserAction),
    /// The Document's declarative refresh (HTML #shared-declarative-refresh-steps).
    Refresh(url::Url),
    /// SW #client-navigate uses the same unload check as other navigations.
    ServiceNavigation(Arc<crate::service_worker::WindowAction>),
    /// The frontend leaves the page itself (`ask_unload`): closing the
    /// traversable, or a navigation the controller does not run.
    Frontend,
}

/// A `PageCmd::CheckUnload` the live page has yet to answer.
struct UnloadCheck {
    request: u64,
    after: AfterUnloadCheck,
    /// The page asked the user, who has the time they need to answer.
    prompted: bool,
}

/// How long a page may take to answer whether unloading is canceled before
/// the user agent goes on without it (a page that never answers cannot
/// keep the user on it). An unload prompt waits for the user instead.
#[cfg(not(test))]
const UNLOAD_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(test)]
const UNLOAD_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

/// How a live page ends.
enum PageEnd {
    Swap(Option<String>),
    /// Its Documents unload (navigation, closing).
    Unload,
    /// Page Lifecycle: freeze, then discard to save memory.
    Discard,
    /// At once: the user killed it, or the actor already ended.
    Retire,
}

struct PageEventForwarder {
    task: JoinHandle<()>,
    detach: tokio::sync::oneshot::Sender<()>,
}

impl PageEventForwarder {
    fn drain(self) -> JoinHandle<()> {
        let _ = self.detach.send(());
        self.task
    }
}

#[derive(Clone, Debug)]
struct PendingNavigation {
    generation: u64,
    target: Link,
    fallback_http: bool,
    intent: NavigationIntent,
}

/// A script-free document still supplies browser chrome metadata.
/// Cancel outstanding work when the controller or the page goes away.
struct IconTask(JoinHandle<()>);
impl Drop for IconTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug)]
enum CoreEvent {
    ServiceWindow(Arc<crate::service_worker::WindowAction>),
    Gemini {
        generation: u64,
        response: Box<crate::gemini::Response>,
    },
    GeminiImage {
        generation: u64,
        url: gemini::GeminiUrl,
        response: Box<http::Response>,
        status: String,
    },
    Gopher {
        generation: u64,
        reply: crate::text_reply::Reply,
    },
    Dict {
        generation: u64,
        reply: crate::dict::Reply,
    },
    Whois {
        generation: u64,
        reply: crate::whois::Reply,
    },
    Finger {
        generation: u64,
        reply: crate::finger::Reply,
    },
    UserInputReady {
        generation: u64,
        epoch: u64,
        permit: Option<tokio::sync::mpsc::OwnedPermit<crate::js::PageCmd>>,
    },
    LiveCommandReady {
        epoch: u64,
        permit: Option<tokio::sync::mpsc::OwnedPermit<crate::js::PageCmd>>,
    },
    Icon {
        generation: u64,
        icon: Option<crate::render::TabIcon>,
    },
    FilteredWindow {
        generation: u64,
    },
    FetchFinished {
        generation: u64,
        result: Result<FetchedDocument, String>,
    },
    Download {
        generation: u64,
        response: Box<crate::download::NavigationDownload>,
    },
    GopherDownload {
        generation: u64,
        offer: Box<crate::download::DownloadOffer>,
    },
    Page {
        generation: u64,
        epoch: u64,
        event: crate::js::PageEvt,
    },
    PageEventsClosed {
        generation: u64,
        epoch: u64,
    },
    DeclarativeRefresh {
        generation: u64,
        url: url::Url,
    },
    /// The live page took `UNLOAD_CHECK_TIMEOUT` to answer check `request`.
    UnloadCheckTimeout {
        request: u64,
    },
}

enum InteractiveFetch {
    FilteredWindow,
    Document(FetchedDocument),
    Download(Box<crate::download::NavigationDownload>),
    GopherDownload(Box<crate::download::DownloadOffer>),
}

/// Read-only state used by graphical chrome.
#[derive(Clone, Debug)]
pub struct BrowserSnapshot {
    pub address: String,
    pub status: String,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub focused: bool,
    pub viewport: CssSize,
    pub page_revision: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InteractionState {
    pub focused: bool,
    pub pointer: Option<CssPoint>,
    pub scroll: CssPoint,
    pub ime: Option<ImeAction>,
    pub nested_scroll: std::collections::HashMap<usize, CssPoint>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActionOutcome {
    pub invalidated: bool,
    /// The current document crossed a load-retirement boundary. Frontends must
    /// stop their own document-scoped work while retaining completed pixels
    /// needed to paint the frozen page until the replacement commits.
    pub loading_retired: bool,
}

/// Latest native geometry, including while a document fetch is in flight.
#[derive(Clone, Copy)]
pub(crate) struct WindowEnvironment {
    pub(crate) viewport: CssSize,
    pub(crate) viewport_revision: u64,
    pub(crate) device_pixel_ratio: f32,
    pub(crate) screen_position: (i32, i32),
    /// Fullscreen API #fullscreen-is-supported: whether this frontend can
    /// present a page fullscreen (`set_fullscreen_available`).
    pub(crate) fullscreen_supported: bool,
    /// The traversable's presentation, which a new document starts with.
    pub(crate) traversable: crate::js::TraversableState,
}

impl WindowEnvironment {
    pub(crate) fn page_geometry(&self) -> (crate::layout2::Viewport, f32) {
        (layout_viewport(self.viewport), self.device_pixel_ratio)
    }
}

/// Durable browser/protocol controller shared by native frontends.
///
/// It owns navigation state and production fetch tasks, but no Ratatui,
/// Crossterm, terminal image, or winit types. Completion is message-driven:
/// background work sends one event and invokes [`WakeSink`], so a frontend can
/// keep its native event loop in a blocking wait state at idle.
pub struct BrowserController {
    runtime: Handle,
    invalidation: InvalidationHandle,
    tx: events::Sender,
    rx: events::Receiver,
    current: Option<BrowserPage>,
    /// The last `process_async_events` round delivered only CSS animation
    /// frames (see `crate::js::Outcome::animation_frame`).
    animation_frames_only: bool,
    /// The native window cannot currently be seen.
    occluded: bool,
    /// The frontend keeps this traversable out of view (a background tab).
    tab_hidden: bool,
    /// HTML #popup-sandboxing-flag-set belongs to this top-level
    /// browsing context, independent of its active Document.
    popup_sandbox: crate::js::Sandbox,
    /// The user muted this traversable (`TraversableState::audio_muted`);
    /// it stays muted across its navigations.
    audio_muted: bool,
    /// The traversable's presentation as the live page last heard of it,
    /// starting from the one it was created with (`None`: no live page
    /// attached); `sync_traversable` sends what changed.
    live_traversable: Option<crate::js::TraversableState>,
    /// The next document replaces one discarded to save memory (Page
    /// Lifecycle #dom-document-wasdiscarded).
    restore_discarded: bool,
    /// The scroll position a restored session history's current entry
    /// returns to when the navigation of this generation commits.
    restore_scroll: Option<(u64, CssPoint)>,
    /// The live page's reports for the frontend's chrome: its top-level
    /// Document's title, whether it makes sound, and whether the user has
    /// unsubmitted edits in it.
    page_title: Option<String>,
    page_audible: bool,
    page_user_edits: bool,
    /// The live page listens for beforeunload: closing it or navigating it
    /// away from the browser's interface first asks it (`UnloadCheck`).
    page_beforeunload: bool,
    unload_check: Option<UnloadCheck>,
    next_unload_check: u64,
    /// `handle_action` runs the next navigation without checking again:
    /// the page already answered for it.
    unload_check_passed: bool,
    /// The page's requests that the user confirm unloading, for a frontend
    /// that can ask (`set_unload_prompts_available`).
    unload_prompts_available: bool,
    pending_unload_prompts: VecDeque<crate::js::UnloadPrompt>,
    /// Answers to `ask_unload` for the frontend: (request, whether to leave).
    unload_answers: VecDeque<(u64, bool)>,
    back: Vec<HistoryEntry>,
    forward: Vec<HistoryEntry>,
    /// The live page has not yet been told the current session history
    /// (`PageCmd::SessionHistory`, HTML #dom-history-length): set when a page
    /// attaches and when its history changes.
    session_history_unsent: bool,
    /// The live page's `PageEvt::HistoryUpdate`s applied so far.
    navigation: crate::history::Cursor,
    history_updates_applied: u64,
    pending: Option<PendingNavigation>,
    task: Option<JoinHandle<()>>,
    icon_task: Option<IconTask>,
    declarative_refresh_task: Option<JoinHandle<()>>,
    declarative_refresh_canceled: bool,
    live_task: Option<PageEventForwarder>,
    live_page: Option<crate::js::PageHandle>,
    /// Whether the current document's presentation is final: neither fetch nor
    /// a resident actor will deliver another render for it. See
    /// [`BrowserController::page_render_is_final`].
    render_is_final: bool,
    awaiting_dom_content_loaded: bool,
    pending_live_submit: Option<(crate::doc::Form, Option<usize>)>,
    /// Default-action results for keyboard events delivered to the resident
    /// page. Native frontends consume these after the actor runs `keydown`.
    page_key_defaults: VecDeque<(bool, Option<crate::js::EditableState>)>,
    page_text_control_state: Option<crate::js::EditableState>,
    /// Latest focused-area transition from the resident HTML actor. The
    /// outer Option distinguishes a blur from no new focus event.
    pending_page_focus: Option<Option<usize>>,
    page_editable_state: Option<crate::js::EditableState>,
    pending_form_values: std::collections::HashMap<usize, usize>,
    /// Preserve native input FIFO while the actor's bounded channel is full.
    pending_user_input: VecDeque<crate::js::PageCmd>,
    user_input_retry: Option<JoinHandle<()>>,
    wheel_defaults_in_flight: usize,
    /// Preserve ordering on the actor's bounded command lane, including
    /// viewport-before-fullscreen and successive visibility transitions.
    pending_live_commands: VecDeque<crate::js::PageCmd>,
    live_command_retry: Option<JoinHandle<()>>,
    /// Changes even when a new actor is attached to the same document.
    live_page_epoch: u64,
    pending_fragment: Option<String>,
    pending_pointer_lock: VecDeque<(u64, Option<usize>, bool)>,
    /// Fullscreen API viewport changes for a frontend that declared it can
    /// present fullscreen (`set_fullscreen_available`); others refuse them.
    fullscreen_available: bool,
    pending_fullscreen: VecDeque<FullscreenChange>,
    /// Page requests the frontend has yet to answer: true for an enter.
    fullscreen_requests: std::collections::HashMap<u64, bool>,
    /// The frontend presents the live page fullscreen.
    page_fullscreen: bool,
    /// Close requests sent to the live page and not yet answered, and the
    /// answers for the frontend (`take_close_request_result`).
    close_requests_in_flight: usize,
    close_request_results: VecDeque<bool>,
    /// Clipboard API writes for the embedding frontend's system clipboard. A frontend that
    /// has one opts in with `set_clipboard_available`; otherwise requests are refused here.
    clipboard_available: bool,
    pending_clipboard_writes: VecDeque<(u64, crate::js::ClipboardContents)>,
    /// The live page's selections as it last reported them (Selection API
    /// §2), and a generation that changes with each report.
    page_selection: Option<crate::js::SelectionReport>,
    page_selection_generation: u64,
    /// Pointer Events #maybe-show-context-menu answers from the live page:
    /// whether the frontend shows its context menu.
    context_menu_results: VecDeque<bool>,
    drag_feedback: Option<crate::js::DragFeedback>,
    /// HTML #show-the-picker,-if-applicable prompts for a frontend that can show a file
    /// picker (`set_file_picker_available`); otherwise each prompt is dismissed at once.
    file_picker_available: bool,
    pending_file_pickers: VecDeque<crate::js::FilePickerRequest>,
    input_picker: Option<Box<crate::input_picker::Request>>,
    /// Navigations the page asked to happen in new top-level traversables,
    /// for a frontend that can create them (`set_new_traversables_available`).
    new_traversables_available: bool,
    popup_allowance: u8,
    virtual_screen: Option<(u16, u16)>,
    is_popup: bool,
    allow_autoplay: bool,
    pending_new_traversables: VecDeque<NewTraversableRequest>,
    /// The page asked to close its traversable (`PageEvt::CloseTraversable`)
    /// or to show it (`PageEvt::FocusTraversable`).
    close_requested: bool,
    focus_requested: bool,
    service_focus: Vec<Arc<crate::service_worker::WindowAction>>,
    external_media: VecDeque<(url::Url, Option<url::Url>)>,
    download_offer: Option<crate::download::DownloadOffer>,
    prompt: Option<crate::prompt::Prompt>,
    /// The Gopher+ form file question awaiting the frontend's file picker:
    /// (document generation, question).
    ask_file: Option<(u64, usize)>,
    /// A DICT lookup waiting for the user to supply its AUTH secret.
    pending_dict: Option<crate::dict::Target>,
    /// This traversable's storage shed: its sessionStorage across its
    /// Documents, a sleeping tab's included (Storage
    /// #traversable-storage-shed).
    storage_shed: u64,
    /// While the traversable shares its browsing context group with others
    /// (`TraversableLink::shared`), its hold on it between Documents: a
    /// navigation's next Document is created in the group's engine. A
    /// Document without a page actor leaves the group (as a browsing
    /// context group switch would).
    group_link: Option<crate::js::TraversableLink>,
    storage: crate::js::WebStorage,
    external_address: Option<String>,
    generation: u64,
    document_generation: u64,
    status: String,
    viewport: CssSize,
    window_environment: tokio::sync::watch::Sender<WindowEnvironment>,
    device_pixel_ratio: f32,
    screen_position: (i32, i32),
    interaction: InteractionState,
    live_regions: Vec<usize>,
    live_boundaries: Vec<usize>,
    /// Most recent page-script outcome, for headless diagnostics: error text,
    /// captured console output, module skips, panic flag, and fetch count.
    last_js_outcome: Option<crate::js::Outcome>,
}

fn event_variant_name(event: &crate::js::PageEvt) -> &'static str {
    match event {
        crate::js::PageEvt::Updated { .. } => "Updated",
        crate::js::PageEvt::Patched { .. } => "Patched",
        crate::js::PageEvt::Static { .. } => "Static",
        crate::js::PageEvt::Navigate(..) => "Navigate",
        crate::js::PageEvt::Replace(..) => "Replace",
        crate::js::PageEvt::DeclarativeRefresh { .. } => "DeclarativeRefresh",
        crate::js::PageEvt::Reload(_) => "Reload",
        crate::js::PageEvt::HistoryUpdate { .. } => "HistoryUpdate",
        crate::js::PageEvt::HistoryPrune(_) => "HistoryPrune",
        crate::js::PageEvt::HistoryMetadata(_) => "HistoryMetadata",
        crate::js::PageEvt::HistoryMove { .. } => "HistoryMove",
        crate::js::PageEvt::ScrollToFragment(_) => "ScrollToFragment",
        crate::js::PageEvt::ViewportScrolled { .. } => "ViewportScrolled",
        crate::js::PageEvt::WheelDefaultSettled => "WheelDefaultSettled",
        crate::js::PageEvt::PointerLock { .. } => "PointerLock",
        crate::js::PageEvt::Download(_) => "Download",
        crate::js::PageEvt::Trouble(_) => "Trouble",
        crate::js::PageEvt::Settled => "Settled",
        crate::js::PageEvt::Focused { .. } => "Focused",
        crate::js::PageEvt::CloseRequestHandled { .. } => "CloseRequestHandled",
        crate::js::PageEvt::ContextMenu { .. } => "ContextMenu",
        crate::js::PageEvt::Selection(_) => "Selection",
        crate::js::PageEvt::FullscreenRequest { .. } => "FullscreenRequest",
        crate::js::PageEvt::FullscreenExit { .. } => "FullscreenExit",
        _ => "Other",
    }
}

/// A top-level traversable a page asked for (`take_new_traversable`).
#[derive(Debug)]
pub enum NewTraversableRequest {
    /// A navigation to start in a new browsing context group.
    Navigate(crate::js::NewTraversable),
    /// An auxiliary browsing context the page created in its own group.
    Auxiliary(crate::js::AuxiliaryTraversable),
}

impl BrowserController {
    pub fn new(runtime: Handle, wake: impl WakeSink + 'static, viewport: CssSize) -> Self {
        Self::with_storage(runtime, wake, viewport, crate::site_storage::web_storage())
    }

    /// Create a separate top-level traversable in the same browser profile.
    /// Storage #storage-sheds: this shares local storage and the profile's
    /// messaging registry even without persistence. Session storage starts
    /// empty unless adopt_auxiliary installs the opener's clone.
    pub fn new_in_same_profile(&self, wake: impl WakeSink + 'static, viewport: CssSize) -> Self {
        let mut child =
            Self::with_storage(self.runtime.clone(), wake, viewport, self.storage.clone());
        if self.allow_autoplay {
            child.set_allow_autoplay(true);
        }
        child
    }

    fn with_storage(
        runtime: Handle,
        wake: impl WakeSink + 'static,
        viewport: CssSize,
        storage: crate::js::WebStorage,
    ) -> Self {
        let invalidation = InvalidationHandle {
            wake: Arc::new(wake),
        };
        let (tx, rx) = events::channel(invalidation.clone());
        let storage_shed = crate::js::new_storage_shed();
        Self {
            runtime,
            storage_shed,
            group_link: None,
            invalidation,
            tx,
            rx,
            current: None,
            animation_frames_only: false,
            occluded: false,
            tab_hidden: false,
            popup_sandbox: crate::js::Sandbox::NONE,
            audio_muted: false,
            live_traversable: None,
            restore_discarded: false,
            restore_scroll: None,
            page_title: None,
            page_audible: false,
            page_user_edits: false,
            page_beforeunload: false,
            unload_check: None,
            next_unload_check: 0,
            unload_check_passed: false,
            unload_prompts_available: false,
            pending_unload_prompts: VecDeque::new(),
            unload_answers: VecDeque::new(),
            back: Vec::new(),
            forward: Vec::new(),
            session_history_unsent: false,
            navigation: Default::default(),
            history_updates_applied: 0,
            pending: None,
            task: None,
            icon_task: None,
            declarative_refresh_task: None,
            declarative_refresh_canceled: false,
            live_task: None,
            live_page: None,
            render_is_final: false,
            awaiting_dom_content_loaded: false,
            pending_live_submit: None,
            page_key_defaults: VecDeque::new(),
            page_text_control_state: None,
            pending_page_focus: None,
            page_editable_state: None,
            pending_form_values: Default::default(),
            pending_user_input: VecDeque::new(),
            user_input_retry: None,
            wheel_defaults_in_flight: 0,
            pending_live_commands: VecDeque::new(),
            live_command_retry: None,
            live_page_epoch: 0,
            pending_fragment: None,
            pending_pointer_lock: VecDeque::new(),
            fullscreen_available: false,
            pending_fullscreen: VecDeque::new(),
            fullscreen_requests: Default::default(),
            page_fullscreen: false,
            close_requests_in_flight: 0,
            close_request_results: VecDeque::new(),
            clipboard_available: false,
            file_picker_available: false,
            pending_file_pickers: VecDeque::new(),
            input_picker: None,
            new_traversables_available: false,
            popup_allowance: 0,
            virtual_screen: None,
            is_popup: false,
            allow_autoplay: false,
            pending_new_traversables: VecDeque::new(),
            close_requested: false,
            focus_requested: false,
            service_focus: Vec::new(),
            pending_clipboard_writes: VecDeque::new(),
            page_selection: None,
            page_selection_generation: 0,
            context_menu_results: VecDeque::new(),
            drag_feedback: None,
            external_media: VecDeque::new(),
            download_offer: None,
            prompt: None,
            ask_file: None,
            pending_dict: None,
            storage,
            external_address: None,
            generation: 0,
            document_generation: 0,
            status: String::from("Ready"),
            viewport,
            window_environment: tokio::sync::watch::channel(WindowEnvironment {
                viewport,
                viewport_revision: 0,
                device_pixel_ratio: 1.0,
                screen_position: (0, 0),
                fullscreen_supported: false,
                traversable: crate::js::TraversableState {
                    storage_shed,
                    ..crate::js::TraversableState::SHOWN
                },
            })
            .0,
            device_pixel_ratio: 1.0,
            screen_position: (0, 0),
            interaction: InteractionState::default(),
            live_regions: Vec::new(),
            live_boundaries: Vec::new(),
            last_js_outcome: None,
        }
    }

    /// The one-line input the frontend should collect in its command editor.
    pub fn prompt(&self) -> Option<&crate::prompt::Prompt> {
        self.prompt.as_ref()
    }
    pub fn cancel_prompt(&mut self) {
        if self
            .prompt
            .as_ref()
            .is_some_and(crate::prompt::Prompt::is_protocol_handler)
        {
            self.status = String::from("Link canceled.");
        }
        self.prompt = None;
        self.pending_dict = None;
    }
    pub fn submit_prompt(&mut self, text: &str) -> bool {
        use crate::prompt::Outcome;
        let Some(prompt) = self.prompt.take() else {
            return false;
        };
        match prompt.submit(text) {
            Ok(Outcome::Dismissed(status)) => self.status = status.to_owned(),
            Ok(Outcome::Navigate(link)) if prompt.is_protocol_handler() => {
                // Ask beforeunload only after the user authorizes the
                // handoff. As a chrome navigation it sends no referrer.
                self.handle_action(UserAction::Navigate(link.to_string()));
            }
            Ok(Outcome::Navigate(link)) => {
                // A new identity's retry replaces the page that asked for it.
                let intent =
                    if matches!(prompt.purpose, crate::prompt::Purpose::IdentityName { .. }) {
                        NavigationIntent::Replace
                    } else {
                        NavigationIntent::New
                    };
                self.begin_fetch(link, false, intent);
            }
            Ok(Outcome::Next(next)) => {
                self.status = next.label();
                self.prompt = Some(next);
            }
            Ok(Outcome::Answer {
                item,
                control,
                line,
                text,
            }) => match self.with_ask_form(&item, |form| form.set_text(control, line, &text)) {
                Ok(()) => self.status = String::from("Answer set."),
                Err(error) => {
                    self.status = error;
                    self.prompt = Some(prompt);
                }
            },
            Ok(Outcome::DictCredentials { server, status }) => {
                self.status = status;
                if let Some(target) = self
                    .pending_dict
                    .take()
                    .filter(|target| target.server() == server)
                {
                    self.begin_fetch(Link::Dict(target), false, NavigationIntent::New);
                } else if let Some(page) = &self.current
                    && let FetchedDocument::Dict(dict) = &page.document
                    && dict.target.server() == server
                {
                    let target = page.target.clone();
                    self.begin_fetch(target, false, NavigationIntent::Reload);
                }
            }
            Err(error) => {
                self.status = error;
                self.prompt = Some(prompt);
            }
        }
        self.invalidation.request_redraw();
        true
    }

    /// Change the current page's Gopher+ form, provided it is still `item`.
    fn with_ask_form<T>(
        &mut self,
        item: &gopher::GopherUrl,
        edit: impl FnOnce(&mut gopher::AskForm) -> Result<T, String>,
    ) -> Result<T, String> {
        let page = self
            .current
            .as_mut()
            .ok_or("The Gopher+ form is no longer open.")?;
        let FetchedDocument::Gopher(gopher) = &mut page.document else {
            return Err("The Gopher+ form is no longer open.".into());
        };
        let form = gopher
            .view
            .ask
            .as_deref_mut()
            .filter(|form| form.item() == item)
            .ok_or("The Gopher+ form is no longer open.")?;
        let result = edit(form)?;
        page.revision = page.revision.wrapping_add(1);
        Ok(result)
    }

    /// UMN Gopher+ §2.8: act on one of the current form's controls. Only the
    /// form's own page honors these links.
    fn ask_action(&mut self, action: gopher::AskAction) -> bool {
        use gopher::AskAction;
        let Some(page) = &self.current else {
            return false;
        };
        let (FetchedDocument::Gopher(gopher), Link::Gopher(target)) =
            (&page.document, &page.target)
        else {
            return false;
        };
        let Some(form) = gopher
            .view
            .ask
            .as_deref()
            .filter(|form| form.item() == target)
        else {
            return false;
        };
        let item = form.item().clone();
        match action {
            AskAction::Edit(_) | AskAction::EditLine(..) | AskAction::AddLine(_) => {
                match form.edit_for(action, gopher.view.encoding) {
                    Some(edit) => {
                        let prompt = crate::prompt::Prompt::gopher_answer(&item, edit);
                        self.status = prompt.label();
                        self.prompt = Some(prompt);
                    }
                    None => self.status = String::from("This question cannot be edited."),
                }
            }
            AskAction::File(control) => {
                if !form.accepts_file(control) {
                    self.status = String::from("This file question is not part of the form.");
                } else if !self.file_picker_available {
                    self.status = String::from("Choosing files is not available here.");
                } else {
                    self.ask_file = Some((self.document_generation, control));
                    self.pending_file_pickers
                        .push_back(crate::js::FilePickerRequest {
                            request: ASK_FILE_REQUEST,
                            accept: String::new(),
                            multiple: false,
                            directory: false,
                        });
                }
            }
            AskAction::Submit => self.submit_ask(),
            other => {
                if let Err(error) = self.with_ask_form(&item, |form| form.apply(other)) {
                    self.status = error;
                }
            }
        }
        self.invalidation.request_redraw();
        true
    }

    fn submit_ask(&mut self) {
        let Some(page) = &mut self.current else {
            return;
        };
        let FetchedDocument::Gopher(gopher) = &mut page.document else {
            return;
        };
        let encoding = gopher.view.encoding;
        let Some(form) = gopher.view.ask.as_deref_mut() else {
            return;
        };
        let submission = match form.submission(encoding) {
            Ok(submission) => submission,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        // The page goes into history; a typed password must not.
        form.clear_secrets();
        page.revision = page.revision.wrapping_add(1);
        if submission.save_as.is_some() || submission.url.is_download() {
            match crate::download::DownloadOffer::from_gopher_submission(&submission) {
                Ok(offer) => {
                    self.status = format!("Gopher+ form reply · {}", offer.summary());
                    self.download_offer = Some(offer);
                }
                Err(error) => self.status = error,
            }
            return;
        }
        self.begin_page_fetch(
            Link::Gopher(submission.url),
            false,
            NavigationIntent::New,
            None,
        );
    }

    fn security_action(&mut self, action: gemini::security::Action) -> bool {
        use gemini::security::{Context, Outcome};
        let address = self
            .current
            .as_ref()
            .map_or_else(|| Link::External(String::new()), |page| page.target.clone());
        let security = match self.current.as_ref().map(|page| &page.document) {
            Some(FetchedDocument::Gemini(response)) => response.view.security.clone(),
            _ => None,
        };
        match gemini::security::apply(
            &action,
            &Context {
                address: &address,
                security: security.as_ref(),
            },
        ) {
            Ok(Outcome::Navigate(link)) => self.begin_fetch(link, false, NavigationIntent::Replace),
            Ok(Outcome::Scope(index)) => {
                if let Some(page) = &mut self.current
                    && let FetchedDocument::Gemini(response) = &mut page.document
                    && let Some(security) = response.view.security.as_mut()
                    && gemini::security::choose_scope(security, index)
                {
                    page.revision = page.revision.wrapping_add(1);
                }
            }
            Ok(Outcome::Prompt(prompt)) => {
                self.status = prompt.label();
                self.prompt = Some(prompt);
            }
            Ok(Outcome::Manager(address)) => self.open_certificates(&address),
            Err(error) => self.status = error,
        }
        self.invalidation.request_redraw();
        true
    }

    /// The `identity` command for the current page (see
    /// `gemini::security::identity_command`).
    pub fn identity_command(&mut self, arguments: &str) {
        let current = match self.current.as_ref().map(|page| &page.target) {
            Some(Link::Gemini(url)) => Some(url.clone()),
            _ => None,
        };
        match gemini::security::identity_command(arguments, current.as_ref()) {
            Ok(result) => {
                if result.reload
                    && let Some(page) = &self.current
                {
                    let target = page.target.clone();
                    self.begin_fetch(target, false, NavigationIntent::Reload);
                }
                self.status = result.status;
            }
            Err(error) => self.status = error,
        }
        self.invalidation.request_redraw();
    }

    /// `dict-auth`: RFC 2229 §3.11 credentials for a DICT server.
    pub fn dict_auth_command(&mut self, arguments: &str) {
        let current = match self.current.as_ref().map(|page| &page.document) {
            Some(FetchedDocument::Dict(dict)) => Some(dict.target.clone()),
            _ => None,
        };
        match crate::dict::auth_command(arguments, current.as_ref()) {
            Ok(crate::dict::AuthCommand::Prompt(prompt)) => {
                self.status = prompt.label();
                self.prompt = Some(*prompt);
            }
            Ok(crate::dict::AuthCommand::Forgot(status)) => self.status = status,
            Err(error) => self.status = error,
        }
        self.invalidation.request_redraw();
    }

    /// `about:certificates`: Gemini identities, their scopes, and pins.
    pub fn open_certificates(&mut self, address: &str) {
        let source = gemini::security::manager(address);
        let _ = self.open_internal_gemtext(address.to_string(), source);
    }

    pub fn snapshot(&self) -> BrowserSnapshot {
        BrowserSnapshot {
            address: self.address(),
            status: self.status.clone(),
            loading: self.pending.is_some(),
            can_go_back: !self.back.is_empty(),
            can_go_forward: !self.forward.is_empty(),
            focused: self.interaction.focused,
            viewport: self.viewport,
            page_revision: self.current.as_ref().map_or(0, BrowserPage::revision),
        }
    }

    pub fn current_page(&self) -> Option<&BrowserPage> {
        self.current.as_ref()
    }

    /// Take a playback URL delegated by navigation. External-process spawning
    /// remains a frontend responsibility, while classification is centralized
    /// with navigation so typed, clicked, redirected, and scripted URLs agree.
    pub fn take_external_media(&mut self) -> Option<(url::Url, Option<url::Url>)> {
        self.external_media.pop_front()
    }

    pub fn download_offer(&self) -> Option<&crate::download::DownloadOffer> {
        self.download_offer.as_ref()
    }

    pub fn take_download_offer(&mut self) -> Option<crate::download::DownloadOffer> {
        self.download_offer.take()
    }

    pub fn dismiss_download_offer(&mut self) -> bool {
        let dismissed = self.download_offer.take().is_some();
        if dismissed {
            self.invalidation.request_redraw();
        }
        dismissed
    }

    /// The current document's title (HTML #document.title as the page's
    /// rendering last reported it), for tab and window titles.
    pub fn title(&self) -> Option<String> {
        if let Some(title) = self.page_title.as_deref().map(str::trim)
            && !title.is_empty()
        {
            return Some(title.to_owned());
        }
        let page = self.current.as_ref()?;
        page.rendered_page()
            .and_then(|rendered| rendered.semantics.nodes.first())
            .map(|root| root.name.trim().to_owned())
            .filter(|title| !title.is_empty())
    }

    /// The address the chrome shows: the pending navigation's, else the
    /// current document's.
    pub fn address(&self) -> String {
        self.pending
            .as_ref()
            .map(|p| p.target.to_string())
            .or_else(|| self.current.as_ref().map(BrowserPage::address))
            .or_else(|| self.external_address.clone())
            .unwrap_or_default()
    }

    /// A navigation is in progress.
    pub fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    /// The current document as the source of a link the user opens in
    /// another top-level traversable, such as a new tab (HTML
    /// #following-hyperlinks-2: the hyperlink's node document is the
    /// navigation's source).
    pub fn link_initiator(&self) -> Option<http::NavigationInitiator> {
        self.document_initiator()
    }

    /// Whether the current document may direct a navigation to `link`: a
    /// local file needs a document that may reach it.
    pub fn may_open_link(&self, link: &Link) -> bool {
        let Link::Http(url) = link else {
            return true;
        };
        url.scheme() != "file"
            || self.current.as_ref().is_some_and(|page| {
                (matches!(&page.document, FetchedDocument::Internal(_))
                    && matches!(&page.target, Link::External(address) if address == "about:bookmarks"))
                    || matches!(&page.target, Link::Http(client) if crate::file::allowed_from(client, url))
            })
    }

    /// Navigate this (new) traversable to `link`, opened from another
    /// traversable's document whose request context is `initiator`.
    pub fn open_link_from(&mut self, link: Link, initiator: Option<http::NavigationInitiator>) {
        match link {
            Link::Media(url) => self.queue_external_media(url),
            Link::JsClick { href, .. } => {
                if let Ok((target, fallback)) = parse_navigation_target(&href) {
                    self.begin_fetch_from(target, fallback, NavigationIntent::New, initiator);
                }
            }
            Link::Form { .. } => {}
            target => self.begin_fetch_from(target, false, NavigationIntent::New, initiator),
        }
    }

    fn current_service_client_id(&self) -> String {
        self.current
            .as_ref()
            .and_then(|page| match &page.document {
                FetchedDocument::Http(response) => response.service_client.as_ref(),
                _ => None,
            })
            .map(|document| document.client().id.clone())
            .unwrap_or_default()
    }

    fn service_window_action(&mut self, action: Arc<crate::service_worker::WindowAction>) {
        self.service_window_action_after_unload(action, false);
    }

    fn service_window_action_after_unload(
        &mut self,
        action: Arc<crate::service_worker::WindowAction>,
        unload_checked: bool,
    ) {
        use crate::service_worker::{Error, WindowOperation};
        let document = self.current.as_ref().and_then(|page| match &page.document {
            FetchedDocument::Http(response) => response.service_client.clone(),
            _ => None,
        });
        let Some(document) = document.filter(|d| d.contains(&action.client.id)) else {
            action.reply.complete(Err(Error::type_error(
                "The document is no longer fully active",
            )));
            return;
        };
        if action.client.id != document.client().id && self.live_page.is_none() {
            if let Some(live) =
                http::frames::resume_static_page(&document, self.traversable_state())
            {
                self.render_is_final = false;
                self.attach_live_page(self.document_generation, live);
                self.send_native_viewport();
                self.send_live(crate::js::PageCmd::DevicePixelRatio(
                    self.device_pixel_ratio,
                ));
                self.send_live(crate::js::PageCmd::ScreenPosition(
                    self.screen_position.0,
                    self.screen_position.1,
                ));
            } else {
                action.reply.complete(Err(Error::type_error(
                    "The nested document is no longer available",
                )));
                return;
            }
        }
        match &action.operation {
            WindowOperation::Focus => {
                self.service_focus.retain(|action| action.reply.pending());
                if self.service_focus.len() >= 32 {
                    action
                        .reply
                        .complete(Err(Error::type_error("Too many pending focus requests")));
                    return;
                }
                action.client.focus_window();
                self.focus_requested = true;
                let reply = action.reply.clone();
                let focused_client = action.client.clone();
                self.runtime.spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    if !focused_client.window_state().focused {
                        reply.complete(Err(Error::type_error(
                            "The frontend did not focus the window",
                        )));
                    }
                });
                self.service_focus.push(action);
                self.sync_traversable();
            }
            WindowOperation::Navigate(_) if action.client.id != document.client().id => {
                action.client.send_window_action(action.clone());
            }
            WindowOperation::Navigate(url) | WindowOperation::Open(url) => {
                if matches!(&action.operation, WindowOperation::Navigate(_))
                    && !unload_checked
                    && self.unload_needs_check()
                {
                    self.begin_unload_check(AfterUnloadCheck::ServiceNavigation(action));
                    return;
                }
                let mut initiator =
                    http::NavigationInitiator::document(&action.client.url(), Default::default());
                initiator.service_worker_context =
                    crate::trust_js_backend::service_worker_fetch::for_document(&document);
                initiator.service_worker_reply = Some(action.reply.clone());
                if matches!(&action.operation, WindowOperation::Open(_)) {
                    if !self.new_traversables_available {
                        action.reply.complete(Err(Error::type_error(
                            "This frontend cannot open another window",
                        )));
                        return;
                    }
                    self.pending_new_traversables
                        .push_back(NewTraversableRequest::Navigate(crate::js::NewTraversable {
                            popup: false,
                            features: Default::default(),
                            popup_sandbox: Default::default(),
                            url: url.to_string(),
                            initiator: Some(Box::new(initiator)),
                            name: String::new(),
                            noopener: true,
                            foreground: true,
                            submission: None,
                        }));
                } else {
                    self.begin_fetch_from(
                        Link::Http(url.clone()),
                        false,
                        NavigationIntent::New,
                        Some(initiator),
                    );
                }
            }
        }
    }

    /// HTML #page-visibility: this traversable cannot currently be seen,
    /// because its window is occluded or it is a background tab.
    fn system_hidden(&self) -> bool {
        self.occluded || self.tab_hidden
    }

    /// The traversable's presentation now (HTML #page-visibility,
    /// #system-focus): hidden while occluded or in the background, focused
    /// while shown in the focused window.
    fn traversable_state(&self) -> crate::js::TraversableState {
        crate::js::TraversableState {
            popup_sandbox: self.popup_sandbox,
            hidden: self.system_hidden(),
            focused: self.interaction.focused && !self.system_hidden(),
            was_discarded: false,
            new_traversables: self.new_traversables_available,
            popup_allowance: self.popup_allowance,
            virtual_screen: self.virtual_screen,
            is_popup: self.is_popup,
            allow_autoplay: self.allow_autoplay,
            storage_shed: self.storage_shed,
            audio_muted: self.audio_muted,
        }
    }

    /// Keep new documents and the live page in step with the traversable's
    /// presentation. Each change is queued once, including when the actor's
    /// bounded command channel is full.
    fn sync_traversable(&mut self) {
        let state = self.traversable_state();
        if let Some(page) = &self.current
            && let FetchedDocument::Http(response) = &page.document
            && let Some(client) = &response.service_client
        {
            client.presentation(state.hidden, state.focused);
            let tx = self.tx.clone();
            client.bind_actions(Arc::new(move |action| {
                let mut event = Some(CoreEvent::ServiceWindow(action));
                if tx.try_send(&mut event).is_err() {
                    let Some(CoreEvent::ServiceWindow(action)) = event else {
                        unreachable!()
                    };
                    action
                        .reply
                        .complete(Err(crate::service_worker::Error::type_error(
                            "The frontend cannot accept another Window action",
                        )));
                }
            }));
            client.committed();
        }
        if state.focused {
            for action in self.service_focus.drain(..) {
                let nested = action.client.window_state().frame_type == "nested";
                self.runtime.spawn(async move {
                    let result = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                        let attached = !nested || action.client.await_attachment().await;
                        if attached {
                            action.client.inspect().await
                        } else {
                            Err(crate::service_worker::Error::type_error(
                                "The window is no longer available",
                            ))
                        }
                    })
                    .await
                    .unwrap_or_else(|_| {
                        Err(crate::service_worker::Error::type_error(
                            "The window did not complete its focus task",
                        ))
                    })
                    .and_then(|info| {
                        if info.as_ref().is_some_and(|i| i.window.focused) {
                            Ok(info)
                        } else {
                            Err(crate::service_worker::Error::type_error(
                                "The window could not be focused",
                            ))
                        }
                    });
                    action.reply.complete(result);
                });
            }
        }
        self.window_environment.send_if_modified(|env| {
            let changed = env.traversable.hidden != state.hidden
                || env.traversable.focused != state.focused
                || env.traversable.audio_muted != state.audio_muted;
            env.traversable.hidden = state.hidden;
            env.traversable.focused = state.focused;
            env.traversable.audio_muted = state.audio_muted;
            changed
        });
        // The live page knows the presentation it was created with
        // (`attach_live_page`); it hears of each change from then on.
        let Some(mut sent) = self.live_traversable else {
            return;
        };
        if sent.hidden != state.hidden
            && self.send_live(crate::js::PageCmd::SystemVisibility(state.hidden))
        {
            sent.hidden = state.hidden;
        }
        if sent.focused != state.focused
            && self.send_live(crate::js::PageCmd::SystemFocus(state.focused))
        {
            sent.focused = state.focused;
        }
        if sent.audio_muted != state.audio_muted
            && self.send_live(crate::js::PageCmd::AudioMuted(state.audio_muted))
        {
            sent.audio_muted = state.audio_muted;
        }
        if self.live_page.is_some() {
            self.live_traversable = Some(sent);
        }
    }

    /// The live page's last report of its top-level Document's title.
    pub fn page_title(&self) -> Option<&str> {
        self.page_title.as_deref()
    }

    /// The current document is the result of a form's POST: loading it
    /// again would submit the form again.
    pub fn is_post_result(&self) -> bool {
        self.current.as_ref().is_some_and(
            |page| matches!(&page.document, FetchedDocument::Http(response) if response.from_post),
        )
    }

    /// The live page makes sound (a media element plays audibly, or an
    /// audio context renders sound).
    pub fn is_audible(&self) -> bool {
        self.page_audible
    }

    /// Whether the user muted this traversable.
    pub fn is_audio_muted(&self) -> bool {
        self.audio_muted
    }

    /// Mute or unmute this traversable at the user's request (HTML
    /// #effective-media-volume: the user overrides its media's volume).
    /// The live page silences its players and audio contexts at once;
    /// pages it navigates to start muted.
    pub fn set_audio_muted(&mut self, muted: bool) {
        if self.audio_muted == muted {
            return;
        }
        self.audio_muted = muted;
        self.sync_traversable();
        self.invalidation.request_redraw();
    }

    /// The user has edits in the live page that were not submitted.
    pub fn has_user_edits(&self) -> bool {
        self.page_user_edits
    }

    /// The next document this traversable loads replaces one the frontend
    /// discarded to save memory (Page Lifecycle #discarding).
    pub fn restore_discarded(&mut self) {
        self.restore_discarded = true;
    }

    /// The session history without its documents, for a tab that is
    /// closed or discarded. A navigation in progress is the current entry.
    pub fn session_history(&self) -> SessionHistory {
        let current = match (&self.pending, &self.current) {
            (Some(pending), _) => Some(HistoryEntry {
                navigation: self
                    .navigation
                    .pending
                    .as_deref()
                    .and_then(|v| v.selected()),
                same_document_generation: None,
                target: pending.target.clone(),
                fallback_http: pending.fallback_http,
                internal_source: None,
                dict_view: None,
                gopher_page: None,
                gemini_page: None,
                scroll: CssPoint::default(),
            }),
            (None, Some(page)) => Some(HistoryEntry {
                navigation: self.navigation.current.clone(),
                same_document_generation: None,
                target: page.target.clone(),
                fallback_http: page.fallback_http,
                internal_source: match &page.document {
                    FetchedDocument::Internal(source) => Some(source.clone()),
                    _ => None,
                },
                dict_view: None,
                gopher_page: None,
                gemini_page: None,
                scroll: self.interaction.scroll,
            }),
            (None, None) => None,
        };
        SessionHistory {
            back: self.back.iter().map(SessionHistory::light).collect(),
            current,
            forward: self.forward.iter().map(SessionHistory::light).collect(),
        }
    }

    /// Give this new traversable `history` and load its current entry
    /// again, returning to its scroll position. `discarded`: the document
    /// replaces one discarded to save memory.
    pub fn restore_session_history(&mut self, history: SessionHistory, discarded: bool) {
        let SessionHistory {
            back,
            current,
            forward,
        } = history;
        self.back = back;
        self.forward = forward;
        self.session_history_unsent = true;
        let Some(entry) = current else {
            return;
        };
        self.restore_discarded = discarded;
        self.navigation.current = entry.navigation;
        if let Some(source) = entry.internal_source {
            self.begin_internal_gemtext(entry.target, source, NavigationIntent::Replace);
        } else {
            self.begin_fetch(entry.target, entry.fallback_http, NavigationIntent::Replace);
        }
        if entry.scroll != CssPoint::default() {
            self.restore_scroll = Some((self.generation, entry.scroll));
        }
    }

    pub fn page_is_live(&self) -> bool {
        self.live_page.is_some()
    }

    /// The resident actor published a possible nonpassive wheel listener
    /// before making it observable to page code.
    pub fn wheel_needs_actor_default(&self) -> bool {
        self.wheel_defaults_in_flight != 0
            || self
                .live_page
                .as_ref()
                .is_some_and(crate::js::PageHandle::wheel_needs_actor_default)
    }

    /// Whether the current presentation is final, so a caller can stop waiting
    /// for renders without guessing from silence.
    ///
    /// This is the engine's own quiescence, not a wall-clock heuristic. It is
    /// true in exactly these cases:
    ///
    /// * a document committed and got no resident actor at all (a script-free
    ///   article, a Gopher menu, a Gemini capsule, an internal gemtext page,
    ///   or a failed fetch) — its first render is its last;
    /// * the resident actor classified the document as inert and sent
    ///   [`PageEvt::Static`], which retires the actor.
    ///
    /// * navigation was stopped before a document committed; there is no page
    ///   to wait for in that case;
    ///
    /// It stays false while a fetch is in flight and, crucially, for as long as
    /// the actor keeps a document alive for timers, workers, pending fetches,
    /// hover, or scroll work — a page with a timer loop is never reported final
    /// just because it happens to be quiet right now. It is false before any
    /// navigation, and true after a failed one, because no render can arrive
    /// from a document that never committed.
    /// A pending declarative refresh can still navigate after the actor retires.
    ///
    /// The hover and scroll clauses deserve a warning: a page that merely styles
    /// `a:hover` in a way that can change its render keeps the actor resident
    /// forever, so on much of the web this never answers true even though no
    /// further render is in fact pending. Those clauses say why the engine must
    /// stay *reachable*, not why it must keep *painting*, and a caller that
    /// wants to stop waiting is asking the painting question. Until the actor
    /// answers the two separately, callers must keep a bounded fallback wait.
    ///
    /// `PageEvt::Settled` is deliberately not part of this: it acknowledges one
    /// dispatch that changed no pixels, not page quiescence.
    /// Most recent page-script outcome (errors, console output, panic flag):
    /// surfaced by `trust-headless --js-diagnostics` for headless debugging of
    /// pages whose scripts misbehave; `None` before the first render event.
    pub fn last_js_outcome(&self) -> Option<&crate::js::Outcome> {
        self.last_js_outcome.as_ref()
    }

    pub fn page_render_is_final(&self) -> bool {
        self.render_is_final && self.declarative_refresh_task.is_none()
    }

    /// Whether the actor has presented the document and is still processing
    /// its deferred scripts and `DOMContentLoaded` task.
    pub fn page_awaiting_dom_content_loaded(&self) -> bool {
        self.awaiting_dom_content_loaded
    }

    /// Take the next resident-page keyboard default result. `true` suppresses
    /// the native default (canceled, already applied by the actor, composing,
    /// or Enter in a formless input); `false` allows editing/submission.
    pub fn take_page_key_default(&mut self) -> Option<bool> {
        self.page_key_defaults
            .pop_front()
            .map(|(prevented, _)| prevented)
    }

    pub fn take_page_key_result(&mut self) -> Option<(bool, Option<crate::js::EditableState>)> {
        self.page_key_defaults.pop_front()
    }

    pub fn page_text_control_state(&self, node: usize) -> Option<&crate::js::EditableState> {
        self.page_text_control_state
            .as_ref()
            .filter(|state| state.node == node)
    }

    pub fn take_page_focus(&mut self) -> Option<Option<usize>> {
        self.pending_page_focus.take()
    }

    pub fn page_editable_state(&self, node: usize) -> Option<&crate::js::EditableState> {
        self.page_editable_state
            .as_ref()
            .filter(|state| state.node == node)
    }

    /// Whether a native value is still ahead of the actor's canonical DOM.
    pub fn form_value_pending(&self, node: usize) -> bool {
        self.pending_form_values.contains_key(&node)
    }

    /// Publish graphical layout boundaries the resident actor may target.
    /// Values are canonical actor arena ids carried directly by the typed
    /// layout. Duplicate layouts are free; only a changed set crosses the
    /// actor channel.
    pub fn set_live_layout_boundaries(
        &mut self,
        mut regions: Vec<usize>,
        mut boundaries: Vec<usize>,
    ) {
        regions.sort_unstable();
        regions.dedup();
        boundaries.sort_unstable();
        boundaries.dedup();
        if regions != self.live_regions
            && self.send_live(crate::js::PageCmd::LiveRegions(regions.clone()))
        {
            self.live_regions = regions;
        }
        if boundaries != self.live_boundaries
            && self.send_live(crate::js::PageCmd::LiveBoundaries(boundaries.clone()))
        {
            self.live_boundaries = boundaries;
        }
    }

    /// Ask the resident page actor for the always-correct complete typed render.
    /// Retained for compatibility with the legacy patch protocol.
    pub fn request_live_resync(&mut self) {
        self.send_live(crate::js::PageCmd::Resync);
    }

    /// Identity of the committed document. It changes only when a replacement
    /// document commits, never while the old document remains visibly frozen
    /// behind an in-progress or failed navigation.
    pub fn document_generation(&self) -> u64 {
        self.document_generation
    }

    pub fn invalidation_handle(&self) -> InvalidationHandle {
        self.invalidation.clone()
    }

    pub fn interaction(&self) -> &InteractionState {
        &self.interaction
    }

    pub fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
        self.invalidation.request_redraw();
    }

    /// Apply the process-wide in-memory cookie preference through the shared
    /// browser boundary, so frontends do not reach through to HTTP internals.
    pub fn set_cookies_enabled(&mut self, enabled: bool) {
        http::set_cookies_enabled(enabled);
        self.set_status(if enabled {
            "Cookies on: first-party access; bookmarked sites may remember cookies."
        } else {
            "Cookies off."
        });
    }

    /// Start a typed COMMAND `post` through the same request and navigation
    /// commit path used by an HTML form submission.
    pub fn post(&mut self, url: url::Url, body: String) -> ActionOutcome {
        let generation_before = self.generation;
        self.begin_post(url, body, None);
        self.invalidation.request_redraw();
        ActionOutcome {
            invalidated: true,
            loading_retired: self.generation != generation_before,
        }
    }

    /// Commit a trusted in-process Gemtext document through the ordinary
    /// graphical document/history path. This is the desktop counterpart of
    /// the terminal frontend's `about:` pages and keeps their shared source
    /// scrollable, selectable, and reachable through browser history.
    pub fn open_internal_gemtext(
        &mut self,
        address: impl Into<String>,
        source: impl Into<Vec<u8>>,
    ) -> ActionOutcome {
        let generation_before = self.generation;
        let address = address.into();
        let intent = if self
            .current
            .as_ref()
            .is_some_and(|p| p.target == Link::External(address.clone()))
        {
            NavigationIntent::Reload
        } else {
            NavigationIntent::New
        };
        self.begin_internal_gemtext(Link::External(address), source.into(), intent);
        ActionOutcome {
            invalidated: true,
            loading_retired: self.generation != generation_before,
        }
    }

    fn begin_internal_gemtext(&mut self, target: Link, source: Vec<u8>, intent: NavigationIntent) {
        self.prompt = None;
        self.download_offer = None;
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.retire_query("Incomplete reply: left this page");
        self.abort_declarative_refresh();
        self.drop_live_page();
        self.external_address = None;
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.pending = Some(PendingNavigation {
            generation,
            target,
            fallback_http: false,
            intent,
        });
        // `finish_fetch` is deliberately reused so internal documents obey
        // exactly the same history, scroll reset, and commit transitions as a
        // protocol response, without starting a network task.
        let _ = self.finish_fetch(generation, Ok(FetchedDocument::Internal(source)));
        self.invalidation.request_redraw();
    }

    /// Install a frontend-owned protocol view (currently the graphical VT
    /// session) into shared chrome without introducing terminal-emulator state
    /// into the browser/layout core.
    pub fn open_external_session(&mut self, address: impl Into<String>) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.retire_query("Incomplete reply: left this page");
        self.abort_declarative_refresh();
        self.drop_live_page();
        self.pending = None;
        if let Some(old) = self.current.take() {
            self.back.push(HistoryEntry::from_page(
                old,
                self.interaction.scroll,
                self.navigation.current.take(),
            ));
            self.forward.clear();
        }
        self.trim_gopher_history();
        self.external_address = Some(address.into());
        self.generation = self.generation.wrapping_add(1);
        self.document_generation = self.generation;
        self.status = String::from("Connecting terminal session …");
        self.invalidation.request_redraw();
    }

    pub fn take_fragment_request(&mut self) -> Option<String> {
        self.pending_fragment.take()
    }

    pub fn take_pointer_lock_request(&mut self) -> Option<(u64, Option<usize>, bool)> {
        self.pending_pointer_lock.pop_front()
    }

    /// Declare whether this frontend can present a page fullscreen (Fullscreen
    /// API's viewport resize). Without it, page requests fail.
    pub fn set_fullscreen_available(&mut self, available: bool) {
        self.fullscreen_available = available;
        // Later documents learn it as their "fullscreen is supported".
        self.window_environment
            .send_modify(|env| env.fullscreen_supported = available);
    }

    /// Declare whether this frontend can ask the user to confirm leaving a
    /// page (HTML #steps-to-fire-beforeunload). Without it no page asks:
    /// the user agent judges such a prompt pointless and leaves.
    pub fn set_unload_prompts_available(&mut self, available: bool) {
        self.unload_prompts_available = available;
        if !available {
            while let Some(prompt) = self.pending_unload_prompts.pop_front() {
                prompt.answer(true);
            }
        }
    }

    /// The next request of the page that the user confirm leaving it. The
    /// page waits until it is answered (`UnloadPrompt::answer`).
    pub fn take_unload_prompt(&mut self) -> Option<crate::js::UnloadPrompt> {
        self.pending_unload_prompts.pop_front()
    }

    /// Whether the frontend must ask the live page before leaving it on the
    /// user's behalf (`ask_unload`): it listens for beforeunload.
    pub fn unload_needs_check(&self) -> bool {
        self.page_beforeunload && self.live_page.is_some()
    }

    /// Before the frontend closes this traversable (HTML
    /// #definitely-close-a-top-level-traversable) or navigates it away
    /// itself, check if unloading is canceled. The answer comes as
    /// `take_unload_answer` with the returned request; a newer navigation
    /// cancels the check, answering it `false`.
    pub fn ask_unload(&mut self) -> u64 {
        if !self.unload_needs_check() {
            self.next_unload_check += 1;
            let request = self.next_unload_check;
            self.unload_answers.push_back((request, true));
            self.invalidation.request_redraw();
            return request;
        }
        self.begin_unload_check(AfterUnloadCheck::Frontend)
    }

    /// The next answer to `ask_unload`: (request, whether to leave).
    pub fn take_unload_answer(&mut self) -> Option<(u64, bool)> {
        self.unload_answers.pop_front()
    }

    /// The traversable closes: its live page unloads (HTML
    /// #unload-a-document-and-its-descendants) and ends. Call after
    /// `ask_unload` allowed it.
    pub fn close(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.end_live_page(PageEnd::Unload);
        // The traversable leaves its group, and its sessionStorage goes.
        self.group_link = None;
        crate::js::forget_storage_shed_in(&self.storage, self.storage_shed);
    }

    /// Release the live page to save memory (Page Lifecycle #discarding):
    /// its Documents are frozen and destroyed without unloading.
    pub fn discard(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.end_live_page(PageEnd::Discard);
    }

    /// Declare whether this frontend can create new top-level traversables
    /// (tabs). Without them, a page's request for one navigates this
    /// traversable, the only one the frontend presents.
    pub fn set_new_traversables_available(&mut self, available: bool) {
        self.new_traversables_available = available;
        // Later documents choose their navigables accordingly.
        self.window_environment
            .send_modify(|env| env.traversable.new_traversables = available);
    }

    /// Set the user agent's playback preference for subsequent
    /// documents. This does not activate a Window, permit popups,
    /// change sandbox flags or start an audio device.
    pub fn set_allow_autoplay(&mut self, allow: bool) {
        self.allow_autoplay = allow;
        self.window_environment
            .send_modify(|env| env.traversable.allow_autoplay = allow);
    }

    /// Configure the popup blocker when creating a browsing context
    /// group. This is meaningful only if the frontend can present extra
    /// contexts. Sandboxing continues to apply independently.
    pub fn set_popup_allowance(&mut self, allowance: u8) {
        self.popup_allowance = allowance;
        self.window_environment
            .send_modify(|env| env.traversable.popup_allowance = allowance);
    }

    /// Set the virtual screen used by headless secondary windows before
    /// navigating. A desktop tab always uses its actual native viewport.
    pub fn set_virtual_screen(&mut self, screen: CssSize) {
        let size = Some((
            (screen.width.round() as u16).max(1),
            (screen.height.round() as u16).max(1),
        ));
        self.virtual_screen = size;
        self.window_environment
            .send_modify(|env| env.traversable.virtual_screen = size);
    }

    fn apply_window_features(&mut self, popup: bool, features: crate::js::WindowFeatures) {
        self.is_popup = popup;
        if let Some((view, (x, y))) = features.on_screen(self.virtual_screen) {
            self.handle_action(UserAction::Resize(CssSize::new(view.width, view.height)));
            self.handle_action(UserAction::ScreenPosition(x, y));
        }
    }

    /// The next top-level traversable the page asked for: a navigation to
    /// start in a new controller with
    /// [`BrowserController::open_new_traversable`], or an auxiliary browsing
    /// context the page already created, for a new controller to present
    /// with [`BrowserController::adopt_auxiliary`].
    pub fn take_new_traversable(&mut self) -> Option<NewTraversableRequest> {
        self.pending_new_traversables.pop_front()
    }

    /// Whether the page asked to close this traversable (HTML
    /// #definitely-close-a-top-level-traversable): the frontend closes it as
    /// it would for the user.
    pub fn take_close_request(&mut self) -> bool {
        std::mem::take(&mut self.close_requested)
    }

    /// Whether the page asked that this traversable be shown (HTML
    /// #dom-window-focus).
    pub fn take_focus_request(&mut self) -> bool {
        std::mem::take(&mut self.focus_requested)
    }

    /// Whether this traversable shares its browsing context group with
    /// others, which reach its Windows: it must keep its Documents (no
    /// sleeping) and their engine.
    pub fn in_shared_group(&self) -> bool {
        self.live_page
            .as_ref()
            .is_some_and(|page| page.link().shared())
            || self
                .group_link
                .as_ref()
                .is_some_and(crate::js::TraversableLink::shared)
    }

    /// The next fullscreen change the frontend must present. Answer
    /// `FullscreenChange::Enter` with `UserAction::FullscreenResult`.
    pub fn take_fullscreen_change(&mut self) -> Option<FullscreenChange> {
        self.pending_fullscreen.pop_front()
    }

    /// Whether the frontend presents the live page fullscreen.
    pub fn page_fullscreen(&self) -> bool {
        self.page_fullscreen
    }

    /// The outcome of the oldest answered `UserAction::CloseRequest`: true
    /// when the page consumed it, false when the controller performed the
    /// alternative processing (stopped loading).
    pub fn take_close_request_result(&mut self) -> Option<bool> {
        self.close_request_results.pop_front()
    }

    /// Whether a close request awaits the live page's answer.
    pub fn close_request_pending(&self) -> bool {
        self.close_requests_in_flight != 0
    }

    /// Declare whether this frontend can place text on a system clipboard. Without one,
    /// page clipboard writes are refused (Clipboard API: the permission is not granted).
    pub fn set_clipboard_available(&mut self, available: bool) {
        self.clipboard_available = available;
    }

    /// The next page clipboard write for a plain-text frontend. Answer with
    /// `UserAction::ClipboardResult`. Requests without plain text are rejected here.
    pub fn take_clipboard_write(&mut self) -> Option<(u64, String)> {
        while let Some((request, contents)) = self.take_clipboard_write_formats() {
            if let Some(text) = contents.text {
                return Some((request, text));
            }
            self.send_user(crate::js::PageCmd::ClipboardResult { request, ok: false });
        }
        None
    }

    /// The next page clipboard offer, including HTML and requests to clear
    /// the clipboard. Answer with `UserAction::ClipboardResult`.
    pub fn take_clipboard_write_formats(&mut self) -> Option<(u64, crate::js::ClipboardContents)> {
        self.pending_clipboard_writes.pop_front()
    }

    fn receive_clipboard_write(
        &mut self,
        request: u64,
        contents: crate::js::ClipboardContents,
    ) -> bool {
        if self.clipboard_available {
            self.pending_clipboard_writes.push_back((request, contents));
            true
        } else {
            self.send_user(crate::js::PageCmd::ClipboardResult { request, ok: false });
            false
        }
    }

    /// The Document selection reported for the current presentation, with
    /// the generation of that report.
    pub fn page_selection(&self) -> (u64, Option<&crate::js::SelectionReport>) {
        (self.page_selection_generation, self.page_selection.as_ref())
    }

    /// Clear a retained selection report when the static frontend changes
    /// the selection it owns.
    pub fn clear_static_page_selection(&mut self) {
        if self.live_page.is_none() && self.page_selection.take().is_some() {
            self.page_selection_generation = self.page_selection_generation.wrapping_add(1);
        }
    }

    /// The live page's next answer to a context menu request: whether the
    /// frontend shows its own menu (`contextmenu` was not canceled).
    pub fn take_context_menu_result(&mut self) -> Option<bool> {
        self.context_menu_results.pop_front()
    }

    pub fn drag_feedback(&self) -> Option<crate::js::DragFeedback> {
        self.drag_feedback
    }

    /// Declare whether this frontend can display a file picker. Without one, a page's file
    /// prompt is dismissed (HTML: the control then receives `cancel`).
    pub fn set_file_picker_available(&mut self, available: bool) {
        self.file_picker_available = available;
    }

    /// The next file prompt for a frontend that declared a picker, oldest first. Show one at a
    /// time and answer each with `UserAction::FilePickerResult`.
    pub fn take_file_picker(&mut self) -> Option<crate::js::FilePickerRequest> {
        self.pending_file_pickers.pop_front()
    }

    /// A new native input dialog supersedes an older one. A navigation
    /// drops any pending request before exposing the next document.
    pub fn take_input_picker(&mut self) -> Option<crate::input_picker::Request> {
        self.input_picker.take().map(|request| *request)
    }

    /// Activate a value picker on the static layout owned by this
    /// controller. Live pages use their actor's cancelable click instead.
    pub fn request_static_picker(&mut self, form: usize, field: usize) -> bool {
        if self.page_is_live() {
            return false;
        }
        let Some(request) = self
            .current_page()
            .and_then(BrowserPage::rendered_page)
            .and_then(|rendered| rendered.forms.get(form)?.fields.get(field))
            .and_then(|control| crate::input_picker::Request::from_field(control, form, field))
        else {
            return false;
        };
        self.input_picker = Some(Box::new(request));
        true
    }

    /// For a frontend with no separate layout cache, update form state
    /// and reflow with that state as the seed for later snapshots.
    pub fn apply_static_picker(&mut self, form: usize, field: usize, value: String) {
        if self.page_is_live() {
            return;
        }
        let Some(page) = &mut self.current else {
            return;
        };
        let FetchedDocument::Http(response) = &page.document else {
            return;
        };
        let Some(current) = page.rendered_page() else {
            return;
        };
        let mut forms = current.forms.clone();
        let Some(control) = forms.get_mut(form).and_then(|f| f.fields.get_mut(field)) else {
            return;
        };
        control.set_editing_value(value);
        if let Some(updated) = http::render_html_for_environment(
            response,
            current.viewport,
            current.device_pixel_ratio,
            Some(&forms),
            &Default::default(),
        ) {
            page.adopt_rendered_page(Box::new(updated));
            page.revision = page.revision.wrapping_add(1);
            page.rendered_revision = page.rendered_revision.wrapping_add(1);
            self.invalidation.request_redraw();
        }
    }

    /// Queue decoded intrinsic sizes without blocking the native event loop.
    /// A full actor channel retains the handoff and retries on capacity.
    pub fn send_image_sizes(&mut self, sizes: &crate::layout2::ImageSizes) -> bool {
        let values = sizes
            .iter()
            .map(|(source, size)| (source.clone(), *size))
            .collect();
        self.send_live(crate::js::PageCmd::ImageSizes(values))
    }

    pub fn handle_action(&mut self, action: UserAction) -> ActionOutcome {
        let Some(action) = self.check_unload_before(action) else {
            return ActionOutcome {
                invalidated: true,
                loading_retired: false,
            };
        };
        let generation_before = self.generation;
        let invalidated = match action {
            UserAction::PointerLockResult { request, error } => {
                self.send_user(crate::js::PageCmd::PointerLockResult { request, error });
                false
            }
            UserAction::ClipboardResult { request, ok } => {
                self.send_user(crate::js::PageCmd::ClipboardResult { request, ok });
                false
            }
            UserAction::FilePickerResult { request, files }
                if request == ASK_FILE_REQUEST && self.ask_file.is_some() =>
            {
                let (generation, control) = self.ask_file.take().expect("checked above");
                // Files chosen for a page the user has since left stay unused.
                if let Some(path) = files.as_ref().and_then(|files| files.first())
                    && generation == self.document_generation
                {
                    let item = match self.current.as_ref().map(|p| &p.document) {
                        Some(FetchedDocument::Gopher(gopher)) => {
                            gopher.view.ask.as_ref().map(|form| form.item().clone())
                        }
                        _ => None,
                    };
                    if let Some(item) = item {
                        match self.with_ask_form(&item, |form| form.set_file(control, path)) {
                            Ok(name) => self.status = format!("Selected {name}"),
                            Err(error) => self.status = error,
                        }
                    }
                }
                true
            }
            UserAction::FilePickerResult { request, files } => {
                self.send_user(crate::js::PageCmd::FilePickerResult { request, files });
                false
            }
            UserAction::FileDrag(drag) => {
                if self.live_page.is_some() {
                    self.send_user(crate::js::PageCmd::FileDrag(drag));
                }
                false
            }
            UserAction::ReleasePointerLock => {
                self.send_user(crate::js::PageCmd::ReleasePointerLock);
                false
            }
            UserAction::PointerMotion { dx, dy } => {
                // Preserve displacement under load while keeping the native
                // backlog bounded. Buttons/keys remain FIFO barriers.
                if let Some(crate::js::PageCmd::PointerMotion { dx: x, dy: y }) =
                    self.pending_user_input.back_mut()
                {
                    *x += dx;
                    *y += dy;
                } else {
                    self.send_user(crate::js::PageCmd::PointerMotion { dx, dy });
                }
                false
            }
            UserAction::InputModifiers(modifiers) => {
                self.send_user(crate::js::PageCmd::InputModifiers(modifiers));
                false
            }
            UserAction::LockedPointerButton { button, pressed } => {
                self.send_user(crate::js::PageCmd::LockedPointerButton { button, pressed });
                false
            }
            UserAction::LockedWheel { dx, dy } => {
                self.send_user(crate::js::PageCmd::LockedWheel { dx, dy });
                false
            }
            UserAction::Navigate(address) => self.begin_address(&address, NavigationIntent::New),
            UserAction::Back => self.begin_history(false),
            UserAction::Forward => self.begin_history(true),
            UserAction::Reload => {
                let Some(current) = &self.current else {
                    self.status = String::from("Nothing to reload.");
                    return ActionOutcome {
                        invalidated: true,
                        loading_retired: false,
                    };
                };
                self.begin_fetch(
                    current.target.clone(),
                    current.fallback_http,
                    NavigationIntent::Reload,
                );
                true
            }
            UserAction::Stop => self.stop_loading(),
            UserAction::Kill => self.stop(),
            UserAction::Copy => {
                self.send_user(crate::js::PageCmd::Copy);
                false
            }
            UserAction::CopyWithEditor { editor } => {
                self.send_user(crate::js::PageCmd::CopyWithEditor { editor });
                false
            }
            UserAction::Paste { text, editor } => {
                self.send_user(crate::js::PageCmd::Paste { text, editor });
                false
            }
            UserAction::CloseRequest(modifiers) => {
                if self.live_page.is_some() && self.pending.is_none() && self.prompt.is_none() {
                    self.close_requests_in_flight = self.close_requests_in_flight.saturating_add(1);
                    self.send_user(crate::js::PageCmd::CloseRequest { modifiers });
                    false
                } else {
                    // No page can watch for it: "alternative processing".
                    let stopped = self.stop_loading();
                    self.close_request_results.push_back(false);
                    stopped
                }
            }
            UserAction::FullscreenResult { request, ok } => {
                // An entered fullscreen is presented until its exit.
                if self.fullscreen_requests.remove(&request) == Some(true) && ok {
                    self.page_fullscreen = true;
                }
                // The frontend's resize reached the page as `Viewport` on the
                // same channel, which keeps it ahead of this answer.
                self.send_live(crate::js::PageCmd::FullscreenResult { request, ok });
                false
            }
            UserAction::ExitFullscreen => {
                if self.page_fullscreen {
                    self.page_fullscreen = false;
                    // After the restored `Viewport`, on the same channel.
                    self.send_live(crate::js::PageCmd::ExitFullscreen);
                }
                false
            }
            UserAction::Resize(size) => {
                if self.viewport == size {
                    false
                } else {
                    self.viewport = size;
                    self.window_environment.send_modify(|env| {
                        env.viewport = size;
                        env.viewport_revision = env.viewport_revision.wrapping_add(1);
                    });
                    self.send_native_viewport();
                    true
                }
            }
            UserAction::DevicePixelRatio(ratio) => {
                let ratio = if ratio.is_finite() && ratio > 0.0 {
                    ratio
                } else {
                    1.0
                };
                if self.device_pixel_ratio == ratio {
                    false
                } else {
                    self.device_pixel_ratio = ratio;
                    self.window_environment
                        .send_modify(|env| env.device_pixel_ratio = ratio);
                    self.send_live(crate::js::PageCmd::DevicePixelRatio(ratio));
                    true
                }
            }
            UserAction::ScreenPosition(x, y) => {
                if self.screen_position != (x, y) {
                    self.screen_position = (x, y);
                    self.window_environment
                        .send_modify(|env| env.screen_position = (x, y));
                    self.send_live(crate::js::PageCmd::ScreenPosition(x, y));
                }
                false
            }
            UserAction::Focus(focused) => {
                let changed = self.interaction.focused != focused;
                self.interaction.focused = focused;
                changed
            }
            UserAction::Occluded(occluded) => {
                self.occluded = occluded;
                false
            }
            UserAction::Visible(visible) => {
                self.tab_hidden = !visible;
                false
            }
            UserAction::PointerMove(point) => {
                self.interaction.pointer = Some(point);
                // Raw pointer coordinates are interaction state, not a visual
                // invalidation. Frontends separately send `PageHover` when
                // hit testing crosses a semantic target; that transition (or
                // the resulting live-DOM wake) is what can change pixels.
                false
            }
            UserAction::PageTouch(input) => {
                self.send_user(crate::js::PageCmd::Touch(input));
                false
            }
            UserAction::PageWheel(input) => {
                let actor_default = !input.frontend_default;
                if self.send_user(crate::js::PageCmd::Wheel(input)) && actor_default {
                    self.wheel_defaults_in_flight += 1;
                }
                false
            }
            UserAction::PagePointerButton {
                actor,
                position,
                pressed,
                button,
                metadata,
            } => {
                self.send_user(crate::js::PageCmd::PointerButton {
                    node: actor,
                    pressed,
                    x: f64::from(position.x),
                    y: f64::from(position.y),
                    button,
                    metadata,
                });
                false
            }
            UserAction::PointerButton { position, .. } => {
                let changed = self.interaction.pointer != Some(position);
                self.interaction.pointer = Some(position);
                changed
            }
            UserAction::Scroll(delta) => {
                let multiplier = match delta.unit {
                    ScrollUnit::CssPixel => 1.0,
                    ScrollUnit::Line => 40.0,
                    ScrollUnit::Page => self.viewport.height.max(1.0) * 0.9,
                };
                self.interaction.scroll.x =
                    (self.interaction.scroll.x + delta.dx * multiplier).max(0.0);
                self.interaction.scroll.y =
                    (self.interaction.scroll.y + delta.dy * multiplier).max(0.0);
                self.send_user(crate::js::PageCmd::Scroll {
                    x: f64::from(self.interaction.scroll.x),
                    y: f64::from(self.interaction.scroll.y),
                });
                true
            }
            UserAction::SetViewportScroll(point) => {
                self.interaction.scroll = CssPoint::new(point.x.max(0.0), point.y.max(0.0));
                self.send_user(crate::js::PageCmd::Scroll {
                    x: f64::from(self.interaction.scroll.x),
                    y: f64::from(self.interaction.scroll.y),
                });
                true
            }
            UserAction::Ime(ime) => {
                self.interaction.ime = Some(ime);
                true
            }
            // Interaction stays renderer/window-system neutral: a desktop hit
            // resolves to a semantic link or actor before crossing this API.
            UserAction::Activate(link) => self.activate(link),
            UserAction::PageHover {
                actor,
                position,
                metadata,
            } => {
                if let Some(handle) = &self.live_page {
                    handle.send_hover_with_metadata(
                        actor,
                        f64::from(position.x),
                        f64::from(position.y),
                        metadata,
                    );
                }
                false
            }
            UserAction::PageFocus { actor } => {
                self.send_user(crate::js::PageCmd::Focus(actor));
                false
            }
            UserAction::KeyboardFocus { actor } => {
                self.send_user(crate::js::PageCmd::KeyboardFocus(actor));
                false
            }
            UserAction::SetFormValue {
                actor,
                value,
                checked,
            } => {
                if let Some(node) = actor
                    && self.send_user(crate::js::PageCmd::SetValue {
                        node,
                        value,
                        checked,
                        commit: false,
                    })
                {
                    *self.pending_form_values.entry(node).or_default() += 1;
                }
                true
            }
            UserAction::PickerOpen { node, open } => {
                self.send_user(crate::js::PageCmd::PickerOpen { node, open });
                false
            }
            UserAction::PickValue { node, choice } => {
                if self.send_user(crate::js::PageCmd::PickerChoice { node, choice }) {
                    *self.pending_form_values.entry(node).or_default() += 1;
                }
                true
            }
            UserAction::PickSelectOption {
                select,
                option,
                toggle,
            } => {
                if self.send_user(crate::js::PageCmd::SelectPick {
                    select,
                    option,
                    toggle,
                }) {
                    *self.pending_form_values.entry(select).or_default() += 1;
                }
                true
            }
            UserAction::EditFormText { node, value, edit } => {
                if self.send_user(crate::js::PageCmd::EditText { node, value, edit }) {
                    *self.pending_form_values.entry(node).or_default() += 1;
                }
                true
            }
            UserAction::PageKey { node, input } => {
                self.send_user(crate::js::PageCmd::Key {
                    node: Some(node),
                    input,
                });
                false
            }
            UserAction::PageEditKey { node, input, text } => {
                // The actor acknowledges canonical value/selection with the
                // key result, independently of full-page rendering.
                self.send_user(crate::js::PageCmd::EditKey { node, input, text });
                false
            }
            UserAction::PagePasteKey(input) => {
                self.send_user(crate::js::PageCmd::PasteKey(input));
                false
            }
            UserAction::PageCopyKey(input) => {
                self.send_user(crate::js::PageCmd::CopyKey(input));
                false
            }
            UserAction::StepNumber {
                node,
                direction,
                click,
            } => {
                self.send_user(crate::js::PageCmd::StepNumber {
                    node,
                    direction,
                    click,
                });
                false
            }
            UserAction::EditRange { node, edit } => {
                self.send_user(crate::js::PageCmd::EditRange { node, edit });
                false
            }
            UserAction::SubmitForm { form, submitter } => {
                let form_node = form.live_node;
                let submitter_node = submitter
                    .and_then(|index| form.fields.get(index))
                    .and_then(|field| field.live_node);
                if let Some(form_node) = form_node
                    && self.live_page.is_some()
                {
                    self.pending_live_submit = Some((form, submitter));
                    self.send_user(crate::js::PageCmd::Submit {
                        form: form_node,
                        submitter: submitter_node,
                    });
                } else {
                    self.submit_static(form, submitter);
                }
                true
            }
            UserAction::SetNestedScroll { actor, top, left } => {
                if let Some(actor) = actor {
                    // The retained scroll container clamps to its signed
                    // geometry range. The controller must not erase valid
                    // leftward/upward positions on the way to the actor.
                    let top = if top.is_finite() { top } else { 0. };
                    let left = if left.is_finite() { left } else { 0. };
                    self.interaction
                        .nested_scroll
                        .insert(actor, CssPoint::new(left, top));
                    self.send_user(crate::js::PageCmd::SetScroll {
                        node: actor,
                        top: f64::from(top),
                        left: f64::from(left),
                    });
                }
                true
            }
            UserAction::Key(input) => {
                // The live actor resolves focus at dispatch time, including shadow trees and
                // child browsing contexts; presentation hit-test state is not DOM focus.
                self.send_user(crate::js::PageCmd::Key { node: None, input });
                false
            }
            UserAction::TextInput(_) => false,
        };
        self.sync_traversable();
        ActionOutcome {
            invalidated: invalidated || self.generation != generation_before,
            loading_retired: self.generation != generation_before,
        }
    }

    /// Service a bounded batch, then yield to native input. HTML's event loop
    /// permits prioritizing user interaction over other task sources; a page
    /// which continuously publishes updates must not monopolize the window.
    pub fn process_async_events(&mut self) -> ActionOutcome {
        if let Some(error) = crate::site_storage::take_notice() {
            self.set_status(error);
        }
        let generation_before = self.generation;
        let mut changed = false;
        let started = std::time::Instant::now();
        let mut animation_frames = None;
        for _ in 0..16 {
            let Some(event) = self.rx.pop() else { break };
            if matches!(&event, CoreEvent::Page { generation, epoch, .. }
                if *generation != self.document_generation
                    || *epoch != self.live_page_epoch
                    || self.live_page.is_none())
            {
                continue;
            }
            let animation_frame = matches!(
                &event,
                CoreEvent::Page {
                    event: crate::js::PageEvt::Updated { outcome, .. },
                    ..
                } if outcome.animation_frame
            );
            animation_frames = Some(animation_frames.unwrap_or(true) && animation_frame);
            match event {
                CoreEvent::ServiceWindow(action) => {
                    self.service_window_action(action);
                    changed = true;
                }
                CoreEvent::UserInputReady {
                    generation,
                    epoch,
                    permit,
                } => {
                    if generation == self.document_generation && epoch == self.live_page_epoch {
                        self.user_input_retry = None;
                        if let (Some(page), Some(permit)) = (&self.live_page, permit) {
                            if let Some(command) = self.pending_user_input.pop_front() {
                                page.send_reserved_user(permit, command);
                            }
                            self.flush_user_input();
                        } else {
                            self.pending_user_input.clear();
                        }
                    }
                }
                CoreEvent::LiveCommandReady { epoch, permit } => {
                    if epoch == self.live_page_epoch {
                        self.live_command_retry = None;
                        if let (Some(_), Some(permit)) = (&self.live_page, permit) {
                            if let Some(command) = self.pending_live_commands.pop_front() {
                                permit.send(command);
                            }
                            self.flush_live_commands();
                        } else {
                            self.pending_live_commands.clear();
                        }
                    }
                }
                CoreEvent::GeminiImage {
                    generation,
                    url,
                    response,
                    status,
                } => {
                    if let Some(pending) = &mut self.pending
                        && pending.generation == generation
                    {
                        pending.target = Link::Gemini(url);
                    }
                    if self.finish_fetch(generation, Ok(FetchedDocument::Http(response))) {
                        if let Some(page) = &mut self.current {
                            page.status = status.clone();
                        }
                        self.status = status;
                        changed = true;
                    }
                }
                CoreEvent::Gemini {
                    generation,
                    response,
                } => {
                    changed |= self.update_gemini(generation, *response);
                }
                CoreEvent::Gopher { generation, reply } => {
                    changed |= self.update_gopher(generation, reply);
                }
                CoreEvent::Dict { generation, reply } => {
                    changed |= self.update_dict(generation, reply);
                }
                CoreEvent::Whois { generation, reply } => {
                    changed |= self.update_whois(generation, reply);
                }
                CoreEvent::Finger { generation, reply } => {
                    changed |= self.update_finger(generation, reply);
                }
                CoreEvent::Icon { generation, icon } => {
                    // Superseded navigations cannot install their icons
                    // into the new tab or advance its layout revision.
                    if self.document_generation == generation
                        && self.icon_task.take().is_some()
                        && let Some(page) = &mut self.current
                        && let FetchedDocument::Http(response) = &mut page.document
                        && let Some(rendered) = &mut response.rendered
                        && rendered.icon != icon
                    {
                        rendered.icon = icon;
                        page.revision = page.revision.wrapping_add(1);
                        changed = true;
                    }
                }
                CoreEvent::FilteredWindow { generation } => {
                    changed |= self.finish_filtered_window(generation);
                }
                CoreEvent::FetchFinished { generation, result } => {
                    changed |= self.finish_fetch(generation, result);
                }
                CoreEvent::Download {
                    generation,
                    response,
                } => {
                    changed |= self.finish_download(generation, *response);
                }
                CoreEvent::GopherDownload { generation, offer } => {
                    changed |= self.finish_gopher_download(generation, *offer);
                }
                CoreEvent::Page { event, .. } => {
                    changed |= self.handle_page_event(event);
                }
                CoreEvent::PageEventsClosed { generation, epoch } => {
                    if generation == self.document_generation && epoch == self.live_page_epoch {
                        self.end_live_page(PageEnd::Retire);
                        self.render_is_final = self.pending.is_none();
                        changed = true;
                    }
                }
                CoreEvent::DeclarativeRefresh { generation, url } => {
                    if generation == self.document_generation
                        && !self.declarative_refresh_canceled
                        && self.pending.is_none()
                    {
                        self.declarative_refresh_task = None;
                        if self.page_beforeunload && self.live_page.is_some() {
                            self.begin_unload_check(AfterUnloadCheck::Refresh(url));
                        } else {
                            self.follow_refresh(url);
                        }
                        changed = true;
                    }
                }
                CoreEvent::UnloadCheckTimeout { request } => {
                    if self
                        .unload_check
                        .as_ref()
                        .is_some_and(|check| check.request == request && !check.prompted)
                    {
                        changed |= self.finish_unload_check(request, true);
                    }
                }
            }
            if started.elapsed() >= std::time::Duration::from_millis(2) {
                break;
            }
        }
        self.sync_session_history();
        self.sync_traversable();
        self.rx.wake_if_pending();
        self.animation_frames_only =
            animation_frames == Some(true) && self.generation == generation_before;
        ActionOutcome {
            invalidated: changed || self.generation != generation_before,
            loading_retired: self.generation != generation_before,
        }
    }

    /// Whether the last [`Self::process_async_events`] round only advanced
    /// CSS animations on the live page. Consumers waiting for a document to
    /// stop changing (headless capture) disregard such rounds.
    pub fn animation_frames_only(&self) -> bool {
        self.animation_frames_only
    }

    /// HTML #attempt-to-create-a-non-fetch-scheme-document. Keep the
    /// current document, including its history and unload hooks, until
    /// consent. A pending choice cannot be replaced by a scripted request.
    fn offer_protocol_handler(&mut self, address: &str) {
        if self.prompt.is_some() {
            return;
        }
        if let Some(prompt) = crate::prompt::Prompt::protocol_handler(address) {
            self.status = prompt.label();
            self.prompt = Some(prompt);
        } else {
            self.status = format!("External target: {address}");
        }
        if self.current.is_none() && self.pending.is_none() {
            self.render_is_final = true;
        }
        self.invalidation.request_redraw();
    }

    fn begin_address(&mut self, address: &str, intent: NavigationIntent) -> bool {
        match parse_navigation_target(address) {
            Ok((target, fallback_http)) => {
                self.begin_fetch(target, fallback_http, intent);
            }
            // Nothing was fetched, so nothing will ever render this address.
            Err(error) => {
                self.render_is_final = true;
                self.status = error;
            }
        }
        true
    }

    fn begin_page_address(
        &mut self,
        address: &str,
        intent: NavigationIntent,
        initiator: Option<Box<http::NavigationInitiator>>,
    ) -> bool {
        match parse_navigation_target(address) {
            Ok((target, fallback)) => self.begin_page_fetch(
                target,
                fallback,
                intent,
                initiator.map(|initiator| *initiator),
            ),
            Err(error) => self.status = error,
        }
        true
    }

    /// The current Document as a navigation's source (HTML #navigate's
    /// sourceDocument), under its policy container's referrer policy.
    fn document_initiator(&self) -> Option<http::NavigationInitiator> {
        let page = self.current.as_ref()?;
        let Link::Http(url) = &page.target else {
            return None;
        };
        let policy = match &page.document {
            FetchedDocument::Http(response) => http::response_referrer_policy(response),
            _ => Default::default(),
        };
        Some(http::NavigationInitiator::document(url, policy))
    }

    /// A document-directed navigation is not an address-bar filesystem grant.
    /// Keep this check before retiring the current page or starting any I/O.
    /// `initiator` is the source Document's request context, by default the
    /// current Document's.
    fn begin_page_fetch(
        &mut self,
        target: Link,
        fallback: bool,
        intent: NavigationIntent,
        initiator: Option<http::NavigationInitiator>,
    ) {
        if let Link::Http(url) = &target
            && url.scheme() == "file"
            && !self.current.as_ref().is_some_and(|page| {
                (matches!(&page.document, FetchedDocument::Internal(_))
                    && matches!(&page.target, Link::External(address) if address == "about:bookmarks"))
                    || matches!(&page.target, Link::Http(client) if crate::file::allowed_from(client, url))
            })
        {
            self.status = String::from("Local file navigation blocked for this document.");
            return;
        }
        let mut initiator = initiator.or_else(|| self.document_initiator());
        // HTML #window-open-steps. A script can create an auxiliary window
        // and assign its first URL later through the initial WindowProxy.
        // Address-bar navigations never enter this page-directed path.
        if self.navigation.initial_blank
            && matches!(intent, NavigationIntent::New | NavigationIntent::Replace)
            && let Some(source) = &mut initiator
        {
            source.new_window = true;
        }
        self.begin_fetch_from(target, fallback, intent, initiator);
    }

    /// Small-net Back/Forward is local while its bounded source is retained.
    /// This is session RAM, with no persistent response cache.
    fn trim_gopher_history(&mut self) {
        let mut bytes = 0usize;
        let mut count = 0;
        for stack in [&mut self.back, &mut self.forward] {
            for entry in stack.iter_mut().rev() {
                if let Some(response) = &entry.gemini_page {
                    let size = response.body.capacity() + std::mem::size_of::<gemini::Response>();
                    if count >= 32 || size > (8 * 1024 * 1024usize).saturating_sub(bytes) {
                        entry.gemini_page = None;
                    } else {
                        bytes += size;
                        count += 1;
                    }
                }
                if let Some(page) = &entry.gopher_page {
                    let size = page.reply.body.capacity() + std::mem::size_of::<gopher::Page>();
                    if count >= 32 || size > (8 * 1024 * 1024usize).saturating_sub(bytes) {
                        entry.gopher_page = None;
                    } else {
                        bytes += size;
                        count += 1;
                    }
                }
            }
        }
    }

    fn begin_history(&mut self, forward: bool) -> bool {
        self.begin_history_delta(if forward { 1 } else { -1 })
    }

    fn begin_history_delta(&mut self, delta: i32) -> bool {
        self.move_history(delta, false)
    }

    fn move_history(&mut self, delta: i32, applied_in_page: bool) -> bool {
        if applied_in_page
            && crate::history::entry(&self.back, &self.forward, delta).is_none_or(|entry| {
                entry.same_document_generation != Some(self.document_generation)
            })
        {
            return false;
        }
        let forward = delta > 0;
        let entry = crate::history::entry(&self.back, &self.forward, delta);
        self.prompt = None;
        let Some(entry) = entry.cloned() else {
            self.status = if forward {
                String::from("Nothing forward in history.")
            } else {
                String::from("History is empty.")
            };
            return true;
        };
        if entry.same_document_generation == Some(self.document_generation) {
            let previous = self.same_document_history_entry();
            crate::history::traverse(&mut self.back, &mut self.forward, previous, delta);
            self.navigation.current = entry.navigation;
            self.session_history_unsent = true;
            let address = entry.target.to_string();
            self.apply_same_document_history_update(&address, true);
            self.pending_fragment = None;
            // The actor handles automatic, deferred and manual restoration.
            if applied_in_page {
                return true;
            }
            if self.live_page.is_none() {
                self.interaction.scroll = entry.scroll;
                return true;
            }
            // HTML #restore-persisted-user-state. A separate Scroll
            // command would jump before popstate or override a canceled,
            // deferred or manual restoration. The actor reports any move.
            self.send_user(crate::js::PageCmd::TraverseHistory {
                url: address,
                delta,
                index: self.back.len(),
                length: self.back.len() + 1 + self.forward.len(),
                applied: self.history_updates_applied,
                fallback_scroll: (f64::from(entry.scroll.x), f64::from(entry.scroll.y)),
            });
            return true;
        }
        if let Some(document) = entry
            .gemini_page
            .map(FetchedDocument::Gemini)
            .or_else(|| entry.gopher_page.map(FetchedDocument::Gopher))
        {
            if let Some(task) = self.task.take() {
                task.abort();
            }
            self.retire_query("Incomplete reply: left this page");
            self.abort_declarative_refresh();
            self.drop_live_page();
            self.external_address = None;
            self.download_offer = None;
            self.generation = self.generation.wrapping_add(1);
            let generation = self.generation;
            self.pending = Some(PendingNavigation {
                generation,
                target: entry.target,
                fallback_http: false,
                intent: NavigationIntent::Traverse(delta),
            });
            self.finish_fetch(generation, Ok(document));
            self.interaction.scroll = entry.scroll;
            return true;
        }
        if let Some(source) = entry.internal_source {
            self.begin_internal_gemtext(entry.target, source, NavigationIntent::Traverse(delta));
            return true;
        }
        self.begin_fetch(
            entry.target,
            entry.fallback_http,
            NavigationIntent::Traverse(delta),
        );
        true
    }

    fn begin_fetch(&mut self, target: Link, fallback_http: bool, intent: NavigationIntent) {
        self.begin_fetch_from(target, fallback_http, intent, None);
    }

    /// The page's blob URL store, for a `blob:` URL the user entered or a
    /// navigation whose URL parse did not reach the page actor.
    fn current_blobs(&self) -> Option<crate::js::BlobMap> {
        match &self.current.as_ref()?.document {
            FetchedDocument::Http(response) => response.blobs.clone(),
            _ => None,
        }
    }

    /// Navigate the top-level traversable to `target` from `initiator`'s
    /// Document (`None`: a browser-initiated navigation, with no referrer).
    fn begin_fetch_from(
        &mut self,
        target: Link,
        fallback_http: bool,
        intent: NavigationIntent,
        initiator: Option<http::NavigationInitiator>,
    ) {
        if let Link::External(address) = &target
            && crate::protocol_handler::is_candidate(address)
        {
            self.offer_protocol_handler(address);
            return;
        }
        let initiator = match &target {
            Link::Http(url) => {
                http::with_blob_entry(url, initiator, self.current_blobs().as_deref())
            }
            _ => initiator,
        };
        if matches!(intent, NavigationIntent::New | NavigationIntent::Replace)
            && !initiator.as_ref().is_some_and(|i|i.script_document.is_some())
            && let Link::Http(url) = &target
            && url.fragment().is_some()
            && self.current.as_ref().is_some_and(|page|
                matches!(&page.target, Link::Http(current) if crate::fragment::same_document(current, url)))
        {
            let replace = intent == NavigationIntent::Replace
                || self.current.as_ref().is_some_and(|page| page.target == target);
            if self.live_page.is_some() {
                self.send_user(crate::js::PageCmd::NavigateFragment { url: url.to_string(), replace });
            } else {
                self.apply_same_document_history_update(url.as_str(), replace);
                self.pending_fragment = url.fragment().map(str::to_owned);
            }
            return;
        }
        self.pending_fragment = None;
        self.prompt = None;
        // The certificate manager is regenerated, so it always shows the
        // current identities and pins (also on reload).
        if let Link::External(address) = &target
            && (address == gemini::security::MANAGER
                || address.starts_with(&format!("{}?", gemini::security::MANAGER)))
        {
            let source = gemini::security::manager(address).into_bytes();
            self.begin_internal_gemtext(target, source, intent);
            return;
        }
        // RFC 2229 §5: ask for a named AUTH user's secret before the lookup.
        if let Link::Dict(dict) = &target
            && let Some(user) = &dict.user
            && crate::dict::credentials::needs_secret(dict)
        {
            let prompt = crate::prompt::Prompt::dict_secret(&dict.server(), user);
            self.status = prompt.label();
            self.prompt = Some(prompt);
            self.pending_dict = Some(dict.clone());
            self.invalidation.request_redraw();
            return;
        }
        let target = if intent == NavigationIntent::Reload
            && let Some(page) = &self.current
            && let FetchedDocument::Rdap(rdap) = &page.document
            && target == page.target
        {
            crate::rdap::direct_action(&rdap.url)
        } else {
            target
        };
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.prompt = None;
        self.retire_query("Incomplete reply: request replaced");
        self.abort_declarative_refresh();
        if matches!(target, Link::Http(_)) {
            // HTML #navigate aborts the active Document's fetches after the
            // beforeunload check, but unloads it only when a replacement
            // Document commits. A 204/205 or download keeps this actor alive.
            if !initiator
                .as_ref()
                .is_some_and(|source| source.document_aborted)
                && let Some(page) = &self.live_page
            {
                page.stop_loading();
            }
        } else {
            self.drop_live_page();
        }
        self.external_address = None;
        self.download_offer = None;
        // Only the document that replaces a discarded one was discarded.
        let was_discarded = std::mem::take(&mut self.restore_discarded);
        self.window_environment
            .send_modify(|env| env.traversable.was_discarded = was_discarded);
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.render_is_final = false;
        self.status = format!("Fetching {target} …");
        self.pending = Some(PendingNavigation {
            generation,
            target: target.clone(),
            fallback_http,
            intent,
        });
        let tx = self.tx.clone();
        let window_environment = self.window_environment.subscribe();
        let storage = self.storage.clone();
        let group = self
            .live_page
            .as_ref()
            .filter(|page| page.link().shared())
            .map(|page| page.link().clone())
            .or_else(|| self.group_link.clone());
        let mode = match intent {
            NavigationIntent::New => crate::history::Mode::Push,
            NavigationIntent::Replace
                if self.current.is_none() && self.navigation.current.is_some() =>
            {
                crate::history::Mode::Restore
            }
            NavigationIntent::Replace => crate::history::Mode::Replace,
            NavigationIntent::Reload => crate::history::Mode::Reload,
            NavigationIntent::Traverse(delta) => crate::history::Mode::Traverse(delta),
        };
        let history = self.navigation.prepare(
            mode,
            crate::history::http_url(&target),
            &self.back,
            &self.forward,
            |entry| &entry.navigation,
            initiator.as_ref(),
        );
        let stream_new_document = self.current.is_none()
            && self.navigation.current.is_none() && self.back.is_empty()
            && intent == NavigationIntent::New
            // Admit the first network Document on a new traversable. The
            // response still decides MIME, encoding, and complete-body eligibility.
            && std::env::var_os("TRUST_DIAG_STREAMED_HTML_PARSER")
                .as_deref()
                .is_none_or(|value| value == "1");
        let replaces_client_id = self.current_service_client_id();
        self.task = Some(self.runtime.spawn(async move {
            if let Link::Gemini(url) = &target {
                let result = gemini::fetch_updates(url, |response| {
                    let tx = tx.clone();
                    async move {
                        tx.send(CoreEvent::Gemini {
                            generation,
                            response: Box::new(response),
                        })
                        .await
                        .is_ok()
                    }
                })
                .await;
                let event = match result {
                    Ok(response)
                        if response.download.is_none()
                            && (20..30).contains(&response.status)
                            && response.media_type().is_ok_and(|m| m.is_image()) =>
                    {
                        let status = response.status_text();
                        let final_url = response.url.public_url();
                        match gemini::image_response(response) {
                            Ok(response) => {
                                let WindowEnvironment {
                                    viewport,
                                    device_pixel_ratio,
                                    screen_position,
                                    fullscreen_supported,
                                    traversable,
                                    ..
                                } = *window_environment.borrow();
                                let size = (
                                    viewport.width.round().clamp(1.0, u16::MAX as f32) as u16,
                                    viewport.height.round().clamp(1.0, u16::MAX as f32) as u16,
                                );
                                let response = http::execute_js_for_window(
                                    response,
                                    size,
                                    (1, 1),
                                    device_pixel_ratio,
                                    screen_position,
                                    storage,
                                    fullscreen_supported,
                                    traversable,
                                    None,
                                    Some(window_environment),
                                    None,
                                )
                                .await;
                                CoreEvent::GeminiImage {
                                    generation,
                                    url: final_url,
                                    response: Box::new(response),
                                    status,
                                }
                            }
                            Err(error) => CoreEvent::FetchFinished {
                                generation,
                                result: Err(error),
                            },
                        }
                    }
                    Ok(response) => CoreEvent::Gemini {
                        generation,
                        response: Box::new(response),
                    },
                    Err(error) => CoreEvent::FetchFinished {
                        generation,
                        result: Err(error),
                    },
                };
                let _ = tx.send(event).await;
                return;
            }
            if let Link::Gopher(url) = &target
                && url.is_text()
                && !url.is_html()
            {
                let result = gopher::fetch_updates(url, |reply| {
                    let tx = tx.clone();
                    async move {
                        tx.send(CoreEvent::Gopher { generation, reply })
                            .await
                            .is_ok()
                    }
                })
                .await;
                let event = match result {
                    Ok(reply) => CoreEvent::Gopher { generation, reply },
                    Err(error) => CoreEvent::FetchFinished {
                        generation,
                        result: Err(error),
                    },
                };
                let _ = tx.send(event).await;
                return;
            }
            if let Link::Dict(url) = &target {
                let result = crate::dict::fetch_updates(url, |reply| {
                    let tx = tx.clone();
                    async move { tx.send(CoreEvent::Dict { generation, reply }).await.is_ok() }
                })
                .await;
                let event = match result {
                    Ok(reply) => CoreEvent::Dict { generation, reply },
                    Err(error) => CoreEvent::FetchFinished {
                        generation,
                        result: Err(error),
                    },
                };
                let _ = tx.send(event).await;
                return;
            }
            if let Link::OneShot(url) = &target
                && url.scheme == oneshot::Scheme::Finger
            {
                let result = crate::finger::fetch_updates(url, |reply| {
                    let tx = tx.clone();
                    async move {
                        tx.send(CoreEvent::Finger { generation, reply })
                            .await
                            .is_ok()
                    }
                })
                .await;
                let event = match result {
                    Ok(reply) => CoreEvent::Finger { generation, reply },
                    Err(error) => CoreEvent::FetchFinished {
                        generation,
                        result: Err(error),
                    },
                };
                let _ = tx.send(event).await;
                return;
            }
            if let Link::OneShot(url) = &target
                && url.scheme == oneshot::Scheme::Whois
            {
                let result = crate::whois::fetch_updates(url, |reply| {
                    let tx = tx.clone();
                    async move {
                        tx.send(CoreEvent::Whois { generation, reply })
                            .await
                            .is_ok()
                    }
                })
                .await;
                let event = match result {
                    Ok(reply) => CoreEvent::Whois { generation, reply },
                    Err(error) => CoreEvent::FetchFinished {
                        generation,
                        result: Err(error),
                    },
                };
                let _ = tx.send(event).await;
                return;
            }
            let result = fetch_protocol_interactive(
                &target,
                fallback_http,
                initiator.as_ref(),
                window_environment,
                storage,
                None,
                intent,
                group,
                &replaces_client_id,
                stream_new_document,
                history,
            )
            .await;
            let event = interactive_fetch_event(generation, result);
            let _ = tx.send(event).await;
        }));
    }

    /// Play `url` in the external media player (mpv) at the user's
    /// request, as a media element's context menu offers it; the frontend
    /// launches what `take_external_media` returns.
    pub fn open_in_external_player(&mut self, url: url::Url) {
        self.queue_external_media(url);
    }

    fn queue_external_media(&mut self, url: url::Url) {
        // RFC 9110 §10.1.3: the referrer identifies the resource from which
        // the target URI was obtained. Capture the source with the media
        // request before the frontend drains it and launches the player.
        let referrer = self.current.as_ref().and_then(|page| match &page.target {
            Link::Http(url) => Some(url.clone()),
            _ => None,
        });
        self.queue_external_media_with_referrer(url, referrer);
    }

    fn queue_external_media_with_referrer(&mut self, url: url::Url, referrer: Option<url::Url>) {
        self.status = format!("Opening in mpv: {url}");
        self.external_media.push_back((url, referrer));
        self.invalidation.request_redraw();
    }

    fn finish_download(
        &mut self,
        generation: u64,
        mut download: crate::download::NavigationDownload,
    ) -> bool {
        let Some(_pending) = self
            .pending
            .take_if(|pending| pending.generation == generation)
        else {
            return false;
        };
        self.task = None;
        let current = self
            .current
            .as_ref()
            .and_then(|page| match &page.document {
                FetchedDocument::Http(response) => response.service_client.as_ref(),
                _ => None,
            })
            .map(|document| document.client());
        http::settle_aborted_navigation(&mut download.response, current.as_ref());
        if download.blocked(self.popup_sandbox) {
            self.status = String::from("Download blocked by document sandbox.");
            self.render_is_final = self.live_page.is_none();
            return true;
        }
        let response = download.response;
        let referrer = self.current.as_ref().and_then(|page| match &page.target {
            Link::Http(url) => Some(url.clone()),
            _ => None,
        });
        let offer = crate::download::DownloadOffer::from_response(response, referrer);
        self.status = format!("Cannot display {}.", offer.content_type);
        self.download_offer = Some(offer);
        self.render_is_final = self.live_page.is_none();
        true
    }

    fn finish_gopher_download(
        &mut self,
        generation: u64,
        offer: crate::download::DownloadOffer,
    ) -> bool {
        if self
            .pending
            .take_if(|p| p.generation == generation)
            .is_none()
        {
            return false;
        }
        self.task = None;
        self.status = format!("Gopher file · {}", offer.summary());
        self.download_offer = Some(offer);
        self.render_is_final = self.live_page.is_none();
        true
    }

    fn retire_query(&mut self, reason: &str) {
        if let Some(page) = &mut self.current {
            match &mut page.document {
                FetchedDocument::Gemini(response) if !response.finished => {
                    response.finished = true;
                    response.notice = Some(reason.into());
                }
                FetchedDocument::Gopher(gopher) if !gopher.reply.finished => {
                    gopher.reply.finished = true;
                    gopher.reply.notice = Some(reason.to_string());
                }
                FetchedDocument::Finger(finger) if !finger.reply.finished => {
                    finger.reply.finished = true;
                    finger.reply.notice = Some(reason.to_string());
                }
                FetchedDocument::Whois(whois) if !whois.reply.finished => whois.stop(reason),
                FetchedDocument::Dict(dict) if !dict.reply.finished => dict.stop(reason),
                _ => return,
            }
            page.revision = page.revision.wrapping_add(1);
        }
    }

    pub fn gemini_width(&mut self, columns: usize) -> bool {
        if !(20..=240).contains(&columns) {
            self.status = "usage: gemini-width 20..240".into();
            return true;
        }
        let Some(page) = &mut self.current else {
            return false;
        };
        let FetchedDocument::Gemini(response) = &mut page.document else {
            return false;
        };
        response.view.reading_columns = columns;
        page.revision = page.revision.wrapping_add(1);
        self.interaction.scroll.x = 0.0;
        self.status = format!("Gemini reading width: {columns} columns.");
        self.invalidation.request_redraw();
        true
    }

    pub fn gopher_encoding(&mut self) -> bool {
        let Some(page) = &mut self.current else {
            return false;
        };
        let FetchedDocument::Gopher(gopher) = &mut page.document else {
            return false;
        };
        gopher.view.encoding = gopher.view.encoding.next();
        page.revision = page.revision.wrapping_add(1);
        self.status = format!("Gopher encoding: {}", gopher.view.encoding.label());
        self.invalidation.request_redraw();
        true
    }

    pub fn offer_gopher_download(&mut self, url: &gopher::GopherUrl) {
        self.stop();
        match crate::download::DownloadOffer::from_gopher(url.clone()) {
            Ok(offer) => {
                self.status = format!("Gopher file · {}", offer.suggested_filename);
                self.download_offer = Some(offer);
            }
            Err(error) => self.status = error,
        }
        self.invalidation.request_redraw();
    }

    pub fn reply_view_action(&mut self, action: &str, enabled: Option<bool>) -> bool {
        let Some(page) = &mut self.current else {
            return false;
        };
        let (result, wrap) = match &mut page.document {
            FetchedDocument::Gemini(response) => (
                gemini::view_action(&mut response.view, action, enabled),
                response.view.controls.wrap,
            ),
            FetchedDocument::Gopher(gopher) => (
                crate::text_reply::view_action(&mut gopher.view.controls, action, enabled, false),
                gopher.view.controls.wrap,
            ),
            FetchedDocument::Finger(finger) => (
                crate::finger::view_action(&mut finger.view, action, enabled),
                finger.view.wrap,
            ),
            FetchedDocument::Whois(whois) => (whois.view_action(action, enabled), whois.view.wrap),
            FetchedDocument::Rdap(rdap) => (rdap.view_action(action, enabled), rdap.view.wrap),
            FetchedDocument::Dict(dict) => (dict.view_action(action, enabled), dict.view.wrap),
            _ => return false,
        };
        match result {
            Ok(status) => {
                page.revision = page.revision.wrapping_add(1);
                self.status = status.to_string();
                if wrap {
                    self.interaction.scroll.x = 0.0;
                }
            }
            Err(status) => self.status = status.to_string(),
        }
        self.invalidation.request_redraw();
        true
    }

    pub fn offer_whois_export(&mut self, server: Option<usize>) -> bool {
        let Some(page) = &self.current else {
            return false;
        };
        if let FetchedDocument::Http(response) = &page.document
            && gemini::MediaType::parse(&response.content_type)
                .is_ok_and(|m| m.essence == "text/gemini")
            && server.is_none()
        {
            self.download_offer = Some(crate::download::DownloadOffer::from_bytes(
                response.url.clone(),
                "gemini-source.gmi".into(),
                response.body.clone(),
            ));
            self.status = "Save received Gemtext source".into();
            self.invalidation.request_redraw();
            return true;
        }
        if let FetchedDocument::Gemini(response) = &page.document {
            if server.is_none() {
                match gemini::source_offer(&response.document(80)) {
                    Ok(offer) => {
                        self.download_offer = Some(offer);
                        self.status = "Save received Gemini source".into();
                    }
                    Err(error) => self.status = error,
                }
            }
            self.invalidation.request_redraw();
            return true;
        }
        if let (FetchedDocument::Gopher(gopher), Link::Gopher(url)) = (&page.document, &page.target)
        {
            if server.is_none() {
                self.download_offer = Some(crate::download::DownloadOffer::from_bytes(
                    url::Url::parse(&url.to_string()).unwrap(),
                    "gopher-source.txt".into(),
                    gopher.reply.body.clone(),
                ));
                self.status = "Save received Gopher source".into();
            }
            return true;
        }
        if let FetchedDocument::Dict(dict) = &page.document {
            if server.is_some() {
                self.status = "DICT has one reply; use save without a server number.".into();
            } else {
                self.download_offer = Some(dict.export());
                self.status = "Save original DICT text.".into();
            }
            self.invalidation.request_redraw();
            return true;
        }
        if let FetchedDocument::Rdap(rdap) = &page.document {
            if server.is_some() {
                self.status = "RDAP has one JSON reply; use save without a server number.".into();
            } else {
                self.download_offer = Some(rdap.export());
                self.status = "Save original RDAP JSON.".into();
            }
            self.invalidation.request_redraw();
            return true;
        }
        let (FetchedDocument::Whois(whois), Link::OneShot(url)) = (&page.document, &page.target)
        else {
            return false;
        };
        match whois.export(url, server) {
            Ok(offer) => {
                self.download_offer = Some(offer);
                self.status = "Save received WHOIS reply.".into();
            }
            Err(error) => self.status = error,
        }
        self.invalidation.request_redraw();
        true
    }

    pub fn whois_encoding(&mut self, encoding: Option<crate::whois::Encoding>) -> bool {
        let Some(page) = &mut self.current else {
            return false;
        };
        let FetchedDocument::Whois(whois) = &mut page.document else {
            return false;
        };
        whois.encoding = encoding.unwrap_or(match whois.encoding {
            crate::whois::Encoding::Auto => crate::whois::Encoding::Utf8,
            crate::whois::Encoding::Utf8 => crate::whois::Encoding::Latin1,
            crate::whois::Encoding::Latin1 => crate::whois::Encoding::Auto,
        });
        page.revision = page.revision.wrapping_add(1);
        self.status = format!("WHOIS encoding: {}", whois.encoding.label());
        self.invalidation.request_redraw();
        true
    }

    fn update_dict(&mut self, generation: u64, reply: crate::dict::Reply) -> bool {
        let Some(pending) = self
            .pending
            .as_ref()
            .filter(|p| p.generation == generation)
            .cloned()
        else {
            return false;
        };
        let finished = reply.finished;
        if self.document_generation == generation
            && let Some(page) = &mut self.current
            && let FetchedDocument::Dict(dict) = &mut page.document
        {
            dict.update(reply);
            page.status = fetched_status(&page.target, &page.document);
            self.status = page.status.clone();
            page.revision = page.revision.wrapping_add(1);
        } else {
            let Link::Dict(target) = &pending.target else {
                return false;
            };
            let mut dict = crate::dict::Page::new(target.clone(), reply);
            if pending.intent == NavigationIntent::Reload
                && let Some(old) = &self.current
                && old.target == pending.target
                && let FetchedDocument::Dict(old) = &old.document
            {
                dict = crate::dict::Page::refreshed(dict.reply, old);
            }
            let task = self.task.take();
            let scroll = self.interaction.scroll;
            self.finish_fetch(generation, Ok(FetchedDocument::Dict(Box::new(dict))));
            if pending.intent == NavigationIntent::Reload {
                self.interaction.scroll = scroll;
            }
            self.task = task;
            self.pending = Some(pending);
        }
        self.render_is_final = finished;
        if finished {
            self.pending = None;
            self.task = None;
        }
        true
    }

    fn update_whois(&mut self, generation: u64, reply: crate::whois::Reply) -> bool {
        let Some(pending) = self
            .pending
            .as_ref()
            .filter(|p| p.generation == generation)
            .cloned()
        else {
            return false;
        };
        let finished = reply.finished;
        if self.document_generation == generation
            && let Some(page) = &mut self.current
            && let FetchedDocument::Whois(whois) = &mut page.document
        {
            whois.update(reply);
            page.status = fetched_status(&page.target, &page.document);
            self.status = page.status.clone();
            page.revision = page.revision.wrapping_add(1);
        } else {
            let mut whois = crate::whois::Page::new(reply);
            if pending.intent == NavigationIntent::Reload
                && let Some(old) = &self.current
                && old.target == pending.target
                && let FetchedDocument::Whois(old) = &old.document
            {
                whois = crate::whois::Page::refreshed(whois.reply, old);
            }
            let task = self.task.take();
            let scroll = self.interaction.scroll;
            self.finish_fetch(generation, Ok(FetchedDocument::Whois(whois)));
            if pending.intent == NavigationIntent::Reload {
                self.interaction.scroll = scroll;
            }
            self.task = task;
            self.pending = Some(pending);
        }
        self.render_is_final = finished;
        if finished {
            self.pending = None;
            self.task = None;
        }
        true
    }

    fn update_gemini(&mut self, generation: u64, mut response: gemini::Response) -> bool {
        let Some(mut pending) = self
            .pending
            .as_ref()
            .filter(|p| p.generation == generation)
            .cloned()
        else {
            return false;
        };
        if let Some(offer) = response.download.take() {
            self.pending = None;
            self.task = None;
            self.render_is_final = true;
            self.status = format!(
                "Gemini file · {}{}",
                offer.summary(),
                response
                    .notice
                    .as_ref()
                    .map_or(String::new(), |note| format!(" · {note}"))
            );
            self.download_offer = Some(offer);
            return true;
        }
        if let Some(prompt) = crate::prompt::Prompt::gemini_input(&response) {
            self.pending = None;
            self.task = None;
            self.render_is_final = true;
            self.status = prompt.label();
            self.prompt = Some(prompt);
            return true;
        }
        pending.target = Link::Gemini(response.url.public_url());
        let finished = response.finished;
        if self.document_generation == generation
            && let Some(page) = &mut self.current
            && let FetchedDocument::Gemini(old) = &page.document
        {
            let security = response.view.security.take();
            response.view = old.view.clone();
            response.view.security = security;
            page.document = FetchedDocument::Gemini(Box::new(response));
            page.status = fetched_status(&page.target, &page.document);
            self.status = page.status.clone();
            page.revision = page.revision.wrapping_add(1);
        } else {
            if pending.intent == NavigationIntent::Reload
                && let Some(page) = &self.current
                && page.target == pending.target
                && let FetchedDocument::Gemini(old) = &page.document
            {
                let security = response.view.security.take();
                response.view = old.view.clone();
                response.view.security = security;
            }
            let task = self.task.take();
            let scroll = self.interaction.scroll;
            self.finish_fetch(generation, Ok(FetchedDocument::Gemini(Box::new(response))));
            if pending.intent == NavigationIntent::Reload {
                self.interaction.scroll = scroll;
            }
            self.task = task;
            self.pending = Some(pending);
        }
        self.render_is_final = finished;
        if finished {
            self.pending = None;
            self.task = None;
        }
        true
    }

    fn update_gopher(&mut self, generation: u64, reply: crate::text_reply::Reply) -> bool {
        let Some(pending) = self
            .pending
            .as_ref()
            .filter(|p| p.generation == generation)
            .cloned()
        else {
            return false;
        };
        let finished = reply.finished;
        if self.document_generation == generation
            && let Some(page) = &mut self.current
            && let FetchedDocument::Gopher(finger) = &mut page.document
        {
            finger.reply = reply;
            if let Link::Gopher(url) = &page.target {
                gopher::prepare_form(url, finger);
            }
            page.status = fetched_status(&page.target, &page.document);
            self.status = page.status.clone();
            page.revision = page.revision.wrapping_add(1);
        } else {
            let mut finger = match &pending.target {
                Link::Gopher(url) => crate::gopher::Page::for_url(url, reply),
                _ => crate::gopher::Page::new(reply),
            };
            if pending.intent == NavigationIntent::Reload
                && let Some(old) = &self.current
                && old.target == pending.target
                && let FetchedDocument::Gopher(old) = &old.document
            {
                let form_reply = finger.view.form_reply;
                finger.view = old.view.clone();
                // Reloading a form's reply fetches the form again.
                finger.view.form_reply = form_reply;
            }
            // Commit history once, at the first published chunk. Later chunks
            // update that document while the same cancellable task stays live.
            let task = self.task.take();
            let scroll = self.interaction.scroll;
            self.finish_fetch(generation, Ok(FetchedDocument::Gopher(finger)));
            if pending.intent == NavigationIntent::Reload {
                self.interaction.scroll = scroll;
            }
            self.task = task;
            self.pending = Some(pending);
        }
        self.render_is_final = finished;
        if finished {
            self.pending = None;
            self.task = None;
        }
        true
    }

    fn update_finger(&mut self, generation: u64, reply: crate::finger::Reply) -> bool {
        let Some(pending) = self
            .pending
            .as_ref()
            .filter(|p| p.generation == generation)
            .cloned()
        else {
            return false;
        };
        let finished = reply.finished;
        if self.document_generation == generation
            && let Some(page) = &mut self.current
            && let FetchedDocument::Finger(finger) = &mut page.document
        {
            finger.reply = reply;
            page.status = fetched_status(&page.target, &page.document);
            self.status = page.status.clone();
            page.revision = page.revision.wrapping_add(1);
        } else {
            let mut finger = crate::finger::Page::new(reply);
            if pending.intent == NavigationIntent::Reload
                && let Some(old) = &self.current
                && old.target == pending.target
                && let FetchedDocument::Finger(old) = &old.document
            {
                finger.view = old.view.clone();
                if old.reply.finished && old.reply.notice.is_none() {
                    finger.view.previous = Some(Arc::from(old.reply.body.as_slice()));
                }
                if finger.view.previous.is_none() {
                    finger.view.changes = false;
                }
            }
            // Commit history once, at the first published chunk. Later chunks
            // update that document while the same cancellable task stays live.
            let task = self.task.take();
            let scroll = self.interaction.scroll;
            self.finish_fetch(generation, Ok(FetchedDocument::Finger(finger)));
            if pending.intent == NavigationIntent::Reload {
                self.interaction.scroll = scroll;
            }
            self.task = task;
            self.pending = Some(pending);
        }
        self.render_is_final = finished;
        if finished {
            self.pending = None;
            self.task = None;
        }
        true
    }

    // HTML #close-a-top-level-traversable. Ask the frontend to dismiss
    // only an empty, page-created window. A late redirect from an obsolete
    // fetch cannot close a tab whose user or opener has moved on.
    fn finish_filtered_window(&mut self, generation: u64) -> bool {
        let empty = self.current.is_none() || self.navigation.initial_blank;
        if !self.finish_fetch(
            generation,
            Err(String::from("New window blocked by ad filter")),
        ) {
            return false;
        }
        if empty {
            self.close_requested = true;
        }
        true
    }

    fn finish_fetch(&mut self, generation: u64, result: Result<FetchedDocument, String>) -> bool {
        let Some(mut pending) = self.pending.take_if(|p| p.generation == generation) else {
            return false;
        };
        self.task = None;
        match result {
            Ok(mut document) => {
                let current = self
                    .current
                    .as_ref()
                    .and_then(|page| match &page.document {
                        FetchedDocument::Http(response) => response.service_client.as_ref(),
                        _ => None,
                    })
                    .map(|document| document.client());
                if let FetchedDocument::Http(response) = &mut document
                    && http::settle_no_content_navigation(response, current.as_ref())
                {
                    self.render_is_final = self.live_page.is_none();
                    self.restore_scroll
                        .take_if(|(restored, _)| *restored == generation);
                    self.status = self.current.as_ref().map_or_else(
                        || format!("HTTP {} — no document", response.status),
                        |page| page.status.clone(),
                    );
                    return true;
                }
                if matches!(pending.target, Link::Http(_))
                    && let FetchedDocument::Http(response) = &document
                {
                    pending.target = Link::Http(response.url.clone());
                    self.pending_fragment = response.url.fragment().map(str::to_owned);
                }
                if let FetchedDocument::Gemini(response) = &document {
                    pending.target = Link::Gemini(response.url.public_url());
                }
                // UMN Gopher+ §2.8: history and the address keep a form's
                // reply at the form, never with its answers.
                if let Link::Gopher(url) = &pending.target {
                    if let FetchedDocument::Gopher(page) = &mut document {
                        gopher::prepare_form(url, page);
                    }
                    pending.target = Link::Gopher(url.public());
                }
                if let FetchedDocument::Dict(dict) = &mut document {
                    let entry = match pending.intent {
                        NavigationIntent::Traverse(delta) => {
                            crate::history::entry(&self.back, &self.forward, delta)
                        }
                        _ => None,
                    };
                    if let Some(view) = entry.and_then(|entry| entry.dict_view.as_ref()) {
                        dict.restore_view(view);
                    }
                }
                if let FetchedDocument::Rdap(rdap) = &mut document {
                    pending.target = Link::Http(rdap.url.clone());
                    if pending.intent == NavigationIntent::Reload
                        && let Some(old) = &self.current
                        && let FetchedDocument::Rdap(old) = &old.document
                        && old.url == rdap.url
                    {
                        rdap.section = old.section;
                        rdap.view = old.view.clone();
                    }
                }
                if matches!(&pending.target, Link::External(address) if crate::rdap::is_action(address))
                    && let FetchedDocument::Http(response) = &document
                {
                    pending.target = Link::Http(response.url.clone());
                }
                let (live, declarative_refresh) = match &mut document {
                    FetchedDocument::Http(response) => {
                        (response.live.take(), response.declarative_refresh.take())
                    }
                    _ => (None, None),
                };
                let (initial_rendered, before_dom_content_loaded) = match &document {
                    FetchedDocument::Http(response) => (
                        response.rendered.is_some(),
                        response
                            .js
                            .as_ref()
                            .is_some_and(|outcome| outcome.before_dom_content_loaded),
                    ),
                    _ => (false, false),
                };
                let url = crate::history::http_url(&pending.target);
                let crossed = matches!(&document,FetchedDocument::Http(response)
                    if response.timing.as_ref().is_some_and(|t| t.navigation_cross_origin_redirect)
                        || response.service_client.as_ref().is_some_and(|client|client.client().origin()!=response.url.origin()));
                let destination = self
                    .navigation
                    .pending
                    .as_deref()
                    .and_then(|snapshot| url.and_then(|url| snapshot.swap(url, crossed)));
                let error_document =
                    matches!(&document, FetchedDocument::Http(response) if response.status == 0);
                let previous_navigation = if error_document {
                    self.navigation.complete_error()
                } else {
                    self.navigation.complete(url, crossed)
                };
                self.end_live_page(
                    if !error_document && url.is_some() && previous_navigation.is_some() {
                        PageEnd::Swap(destination)
                    } else {
                        PageEnd::Unload
                    },
                );
                self.awaiting_dom_content_loaded = live.is_some() && before_dom_content_loaded;
                let page = BrowserPage {
                    status: fetched_status(&pending.target, &document),
                    target: pending.target.clone(),
                    fallback_http: pending.fallback_http,
                    document,
                    rendered: None,
                    rendered_revision: u64::from(initial_rendered),
                    static_render_invalidated: false,
                    revision: 1,
                };
                self.live_regions.clear();
                self.live_boundaries.clear();
                self.status = page.status.clone();
                let old = self.current.replace(page);
                self.document_generation = generation;
                self.declarative_refresh_canceled = false;
                self.sync_traversable();
                match pending.intent {
                    NavigationIntent::New => {
                        if let Some(old) = old {
                            self.back.push(HistoryEntry::from_page(
                                old,
                                self.interaction.scroll,
                                previous_navigation,
                            ));
                        }
                        self.forward.clear();
                    }
                    NavigationIntent::Replace | NavigationIntent::Reload => {}
                    NavigationIntent::Traverse(delta) => {
                        let previous = old.map(|old| {
                            HistoryEntry::from_page(
                                old,
                                self.interaction.scroll,
                                previous_navigation,
                            )
                        });
                        crate::history::traverse(
                            &mut self.back,
                            &mut self.forward,
                            previous,
                            delta,
                        );
                    }
                }
                self.trim_gopher_history();
                // Reload populates a shared Document state. Entries for
                // this Document are local to the new actor again.
                if self.navigation.current.is_some()
                    && matches!(
                        pending.intent,
                        NavigationIntent::Reload
                            | NavigationIntent::Traverse(_)
                            | NavigationIntent::Replace
                    )
                {
                    for entry in self
                        .back
                        .iter_mut()
                        .rev()
                        .chain(self.forward.iter_mut().rev())
                    {
                        if entry
                            .navigation
                            .as_ref()
                            .is_some_and(|e| e.belongs_to(&self.navigation.current))
                        {
                            entry.same_document_generation = Some(self.document_generation);
                        }
                    }
                }
                self.interaction.scroll = CssPoint::default();
                self.interaction.nested_scroll.clear();
                let restore_scroll = self
                    .restore_scroll
                    .take()
                    .filter(|&(restored, _)| restored == generation)
                    .map(|(_, scroll)| scroll);
                if let Some(scroll) = restore_scroll {
                    self.interaction.scroll = scroll;
                }
                // A document that gets no resident actor is final the moment it
                // commits; one that does becomes final only when the actor says
                // so with `PageEvt::Static`. A group's Document holds its own
                // link; one without an actor has left the group.
                self.render_is_final = live.is_none();
                self.group_link = None;
                if let Some(live) = live {
                    self.attach_live_page(generation, live);
                    self.send_native_viewport();
                    self.send_live(crate::js::PageCmd::DevicePixelRatio(
                        self.device_pixel_ratio,
                    ));
                    self.send_live(crate::js::PageCmd::ScreenPosition(
                        self.screen_position.0,
                        self.screen_position.1,
                    ));
                    // The page began with the presentation of its fetch's
                    // start; tell it what changed since.
                    self.sync_traversable();
                    if let Some(scroll) = restore_scroll {
                        self.send_user(crate::js::PageCmd::Scroll {
                            x: f64::from(scroll.x),
                            y: f64::from(scroll.y),
                        });
                    }
                }
                if self.live_page.is_none() {
                    self.load_static_icon(generation);
                }
                if let Some(refresh) = declarative_refresh {
                    self.schedule_declarative_refresh(generation, refresh);
                }
            }
            Err(error) => {
                self.render_is_final = self.live_page.is_none();
                if self.live_page.is_none() {
                    self.group_link = None;
                }
                self.status = format!("{} — {error}", pending.target);
            }
        }
        true
    }

    /// HTML #rel-icon: the script-free loader provides a sorted plan
    /// with its first layout. Icon I/O must never block page presentation.
    fn load_static_icon(&mut self, generation: u64) {
        let Some(page) = &mut self.current else {
            return;
        };
        let FetchedDocument::Http(response) = &mut page.document else {
            return;
        };
        let Some(rendered) = response.rendered.as_mut() else {
            return;
        };
        let Some(plan) = rendered.icon_plan.take() else {
            return;
        };
        let origin = response.url.origin();
        let client = crate::dom::icons::Client {
            url: response.url.clone(),
            origin: origin.clone(),
            referrer: Some(response.url.clone()),
            policy: response.referrer_policy.unwrap_or_default(),
            policies: rendered
                .image_policy
                .as_deref()
                .unwrap_or_default()
                .to_vec(),
            reporter: None,
            service_worker: response
                .service_client
                .as_ref()
                .and_then(crate::trust_js_backend::service_worker_fetch::for_document),
            blobs: response
                .blobs
                .clone()
                .map(|blobs| (blobs, crate::blob_url_store::Access::new(&origin, None))),
        };
        let tx = self.tx.clone();
        self.icon_task = Some(IconTask(self.runtime.spawn(async move {
            let icon = client.load(&plan).await.icon;
            let _ = tx.send(CoreEvent::Icon { generation, icon }).await;
        })));
    }

    fn stop(&mut self) -> bool {
        if self.prompt.take().is_some() {
            self.status = "Gemini input cancelled".into();
            return true;
        }
        let pending = self.pending.take();
        let had_live_page = self.live_page.is_some() || self.live_task.is_some();
        let had_refresh = self.declarative_refresh_task.is_some();
        if pending.is_none() && !had_live_page && !had_refresh && self.icon_task.is_none() {
            return false;
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.retire_query("Incomplete reply: stopped");
        // Killing a page ends it at once, without its unload handlers.
        self.end_live_page(PageEnd::Retire);
        self.abort_declarative_refresh();
        self.generation = self.generation.wrapping_add(1);
        // Nothing is left to render: the fetch task, the actor, and any
        // scheduled refresh are all gone, so waiting on this document is
        // pointless even though a partial render may well exist.
        self.render_is_final = true;
        self.status = pending.map_or_else(
            || String::from("Stopped — page scripts killed."),
            |pending| format!("Stopped loading {} — page scripts killed.", pending.target),
        );
        true
    }

    /// The user agent's "stop loading" (HTML #nav-stop): cancel the ongoing
    /// navigation and abort the current document's in-flight fetches. Unlike
    /// [`Self::stop`], a resident page and its scripts keep running. This is
    /// also the alternative processing of an unconsumed close request.
    fn stop_loading(&mut self) -> bool {
        if self.prompt.take().is_some() {
            self.status = "Gemini input cancelled".into();
            return true;
        }
        let pending = self.pending.take();
        let had_refresh = self.declarative_refresh_task.is_some();
        let page_fetches = self
            .live_page
            .as_ref()
            .is_some_and(crate::js::PageHandle::stop_loading);
        let icon = self.icon_task.take().is_some();
        if pending.is_none() && !had_refresh && !page_fetches && !icon {
            return false;
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.abort_declarative_refresh();
        if let Some(pending) = pending {
            // Cancel the pending replacement while the current Document and
            // its scripts remain active until a later navigation commits.
            self.retire_query("Incomplete reply: stopped");
            self.generation = self.generation.wrapping_add(1);
            self.render_is_final = self.live_page.is_none();
            self.status = format!("Stopped loading {}.", pending.target);
        } else {
            self.status = String::from("Stopped loading.");
        }
        true
    }

    fn abort_declarative_refresh(&mut self) {
        self.declarative_refresh_canceled = true;
        if let Some(task) = self.declarative_refresh_task.take() {
            task.abort();
        }
    }

    /// Legacy buffered Documents pass the parsed directive at commit.
    fn schedule_declarative_refresh(&mut self, generation: u64, refresh: http::DeclarativeRefresh) {
        if let Some(due) = std::time::Instant::now().checked_add(refresh.delay) {
            self.schedule_declarative_refresh_at(generation, due, refresh.url);
        }
    }

    /// HTML #shared-declarative-refresh-steps. The live parser determines a
    /// due time after complete load. The generation rejects a retired timer.
    fn schedule_declarative_refresh_at(
        &mut self,
        generation: u64,
        due: std::time::Instant,
        url: url::Url,
    ) {
        if let Some(task) = self.declarative_refresh_task.take() {
            task.abort();
        }
        let tx = self.tx.clone();
        self.declarative_refresh_task = Some(self.runtime.spawn(async move {
            tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
            let _ = tx
                .send(CoreEvent::DeclarativeRefresh { generation, url })
                .await;
        }));
    }

    fn send_native_viewport(&mut self) {
        let environment = *self.window_environment.borrow();
        self.send_live(crate::js::PageCmd::NativeViewport {
            viewport: layout_viewport(environment.viewport),
            revision: environment.viewport_revision,
        });
    }

    /// Enqueue in actor-lane order without blocking the native thread. The
    /// return value acknowledges acceptance into this bounded queue, not that
    /// the actor has processed the command. HTML #page-visibility requires
    /// each system-visibility transition; do not collapse these transitions.
    fn send_live(&mut self, command: crate::js::PageCmd) -> bool {
        if self
            .live_page
            .as_ref()
            .is_none_or(|page| page.cmds.is_closed())
        {
            return false;
        }
        // Consecutive viewport sizes not yet seen by the actor share the next
        // CSSOM View #resizing-viewports rendering opportunity. The actor's
        // ImageSizes command updates individual URLs rather than replacing its
        // map; merge successive batches with latest dimensions for each URL.
        // Intervening commands, especially fullscreen results and resyncs,
        // are FIFO barriers.
        use crate::js::PageCmd;
        let command = match (self.pending_live_commands.back_mut(), command) {
            (Some(PageCmd::Viewport(previous)), PageCmd::Viewport(next)) => {
                *previous = next;
                return true;
            }
            (
                Some(previous @ PageCmd::NativeViewport { .. }),
                next @ PageCmd::NativeViewport { .. },
            ) => {
                *previous = next;
                return true;
            }
            (Some(PageCmd::ImageSizes(previous)), PageCmd::ImageSizes(next)) => {
                let newer: std::collections::HashSet<_> =
                    next.iter().map(|(source, _)| source.as_str()).collect();
                previous.retain(|(source, _)| !newer.contains(source.as_str()));
                drop(newer);
                previous.extend(next);
                return true;
            }
            (_, command) => command,
        };
        const MAX_PENDING_COMMANDS: usize = 4096;
        if self.pending_live_commands.len() == MAX_PENDING_COMMANDS {
            // Stop may first dismiss an unrelated input prompt.
            self.stop();
            if self.live_page.is_some() {
                self.stop();
            }
            self.status = String::from("Stopped — page command backlog exceeded its limit.");
            return false;
        }
        self.pending_live_commands.push_back(command);
        self.flush_live_commands()
    }

    fn flush_live_commands(&mut self) -> bool {
        use tokio::sync::mpsc::error::TrySendError;
        if self.live_command_retry.is_some() {
            return true;
        }
        while let Some(command) = self.pending_live_commands.pop_front() {
            let Some(page) = &self.live_page else {
                return false;
            };
            match page.cmds.try_send(command) {
                Ok(()) => {}
                Err(TrySendError::Closed(_)) => {
                    self.pending_live_commands.clear();
                    return false;
                }
                Err(TrySendError::Full(command)) => {
                    self.pending_live_commands.push_front(command);
                    let sender = page.cmds.clone();
                    let tx = self.tx.clone();
                    let epoch = self.live_page_epoch;
                    // Wait for real capacity; carry the reservation back to
                    // prevent another producer stealing the FIFO's next slot.
                    self.live_command_retry = Some(self.runtime.spawn(async move {
                        let permit = sender.reserve_owned().await.ok();
                        let _ = tx.send(CoreEvent::LiveCommandReady { epoch, permit }).await;
                    }));
                    return true;
                }
            }
        }
        true
    }

    /// Report the session history (the current entry's index among the back
    /// and forward entries, and their number) to the live page when it
    /// changed: `history.length` and `window.close()` read it (HTML
    /// #dom-history-length, #script-closable). A full actor channel retains
    /// the report in the controller's bounded command queue.
    fn sync_session_history(&mut self) {
        let command = crate::js::PageCmd::SessionHistory {
            index: self.back.len(),
            length: self.back.len() + 1 + self.forward.len(),
            applied: self.history_updates_applied,
        };
        if self.session_history_unsent && self.send_live(command) {
            self.session_history_unsent = false;
        }
    }

    /// Reveal the selected Find result through the page's user interaction
    /// queue. The user's query remains local to the frontend.
    pub fn reveal_find_match(&mut self, node: usize) -> bool {
        self.send_user(crate::js::PageCmd::RevealFindMatch(node))
    }

    fn send_navigation_click(&mut self, node: usize) -> bool {
        self.send_user(crate::js::PageCmd::Click(node))
    }

    fn send_user(&mut self, command: crate::js::PageCmd) -> bool {
        if self.live_page.is_none() {
            return false;
        }
        debug_assert!(command.is_user_interaction());
        // CSSOM View scroll notifications coalesce per box. A full actor
        // channel must retain the latest position, not a history of touchpad
        // samples. Keys, buttons and different scroll boxes are FIFO barriers.
        // Pointer Events #coalesced-events requires every merged touch sample
        // in getCoalescedEvents(). Keep native touch samples as separate FIFO
        // entries; each dispatched move then carries its one observed sample.
        if let Some(previous) = self.pending_user_input.back_mut() {
            use crate::js::PageCmd;
            let same_scroll = match (&*previous, &command) {
                (PageCmd::Scroll { .. }, PageCmd::Scroll { .. }) => true,
                (PageCmd::SetScroll { node: a, .. }, PageCmd::SetScroll { node: b, .. }) => a == b,
                _ => false,
            };
            if same_scroll {
                *previous = command;
                return self.flush_user_input();
            }
        }
        // UI Events keydown/keyup MUST be delivered; HTML #task-queue and
        // #user-interaction-task-source preserve ordering within the source.
        // A full transport must not silently drop releases or reorder focus/click
        // relative to keys. Keep a bounded native backlog; pathological overload
        // explicitly stops the page, rather than leaking memory or losing input.
        const MAX_PENDING_INPUT: usize = 4096;
        if self.pending_user_input.len() == MAX_PENDING_INPUT {
            self.stop();
            self.status = String::from("Stopped — page input backlog exceeded its limit.");
            return false;
        }
        self.pending_user_input.push_back(command);
        self.flush_user_input()
    }

    fn flush_user_input(&mut self) -> bool {
        use tokio::sync::mpsc::error::TrySendError;
        if self.user_input_retry.is_some() {
            return true;
        }
        // Keep each command in the FIFO until the actor has capacity, so a
        // failed reservation carries only the channel status.
        while !self.pending_user_input.is_empty() {
            let Some(page) = &self.live_page else {
                return false;
            };
            let sender = page.user_input_sender();
            match sender.try_reserve() {
                Ok(permit) => {
                    permit.send(
                        self.pending_user_input
                            .pop_front()
                            .expect("queued user input"),
                    );
                }
                Err(TrySendError::Closed(())) => {
                    self.pending_user_input.clear();
                    return false;
                }
                Err(TrySendError::Full(())) => {
                    let sender = sender.clone();
                    let tx = self.tx.clone();
                    let generation = self.document_generation;
                    let epoch = self.live_page_epoch;
                    // Sleep on real channel capacity, not a timer/poll loop. The
                    // reserved slot crosses back with the wake so it cannot be
                    // stolen by a later input. Only one retry task exists per page.
                    self.user_input_retry = Some(self.runtime.spawn(async move {
                        let permit = sender.reserve_owned().await.ok();
                        let _ = tx
                            .send(CoreEvent::UserInputReady {
                                generation,
                                epoch,
                                permit,
                            })
                            .await;
                    }));
                    return true;
                }
            }
        }
        true
    }

    fn drop_live_page(&mut self) {
        self.end_live_page(PageEnd::Unload);
    }

    fn end_live_page(&mut self, end: PageEnd) {
        self.icon_task = None;
        self.awaiting_dom_content_loaded = false;
        // A traversable that shares its browsing context group keeps its
        // place in it for the Document that replaces this one.
        if let Some(page) = &self.live_page
            && page.link().shared()
        {
            self.group_link = Some(page.link().clone());
        }
        // The page that was asked is gone: the frontend may leave, and a
        // navigation waiting on it gives way to what replaced the page.
        if let Some(check) = self.unload_check.take()
            && matches!(check.after, AfterUnloadCheck::Frontend)
        {
            self.unload_answers.push_back((check.request, true));
        }
        self.page_beforeunload = false;
        self.unload_check_passed = false;
        while let Some(prompt) = self.pending_unload_prompts.pop_front() {
            prompt.answer(true);
        }
        self.live_traversable = None;
        self.page_title = None;
        self.page_audible = false;
        self.page_user_edits = false;
        self.pending_pointer_lock.clear();
        self.pending_clipboard_writes.clear();
        self.context_menu_results.clear();
        self.drag_feedback = None;
        if self.page_selection.take().is_some() {
            self.page_selection_generation = self.page_selection_generation.wrapping_add(1);
        }
        // A retired page leaves fullscreen (Fullscreen API #unloading-document-
        // cleanup-steps fully exits it); unanswered close requests end too.
        self.pending_fullscreen.clear();
        self.fullscreen_requests.clear();
        if std::mem::take(&mut self.page_fullscreen) {
            self.pending_fullscreen
                .push_back(FullscreenChange::Exit(None));
        }
        for _ in 0..std::mem::take(&mut self.close_requests_in_flight) {
            self.close_request_results.push_back(true);
        }
        self.pending_file_pickers.clear();
        self.input_picker = None;
        if let Some(retry) = self.user_input_retry.take() {
            retry.abort();
        }
        self.pending_user_input.clear();
        self.wheel_defaults_in_flight = 0;
        self.live_page_epoch = self.live_page_epoch.wrapping_add(1);
        if let Some(retry) = self.live_command_retry.take() {
            retry.abort();
        }
        self.pending_live_commands.clear();
        let mut event_forwarder = self.live_task.take();
        if let Some(page) = self.live_page.take() {
            match end {
                PageEnd::Swap(destination) => page.end_with(
                    crate::js::PageCmd::SwapAndUnload(destination),
                    &self.runtime,
                    event_forwarder.take().map(PageEventForwarder::drain),
                ),
                PageEnd::Unload => page.end_with(
                    crate::js::PageCmd::Unload,
                    &self.runtime,
                    event_forwarder.take().map(PageEventForwarder::drain),
                ),
                PageEnd::Discard => page.end_with(
                    crate::js::PageCmd::Discard,
                    &self.runtime,
                    event_forwarder.take().map(PageEventForwarder::drain),
                ),
                PageEnd::Retire => page.retire(),
            }
        }
        http::prune_idle_connections();
        self.pending_live_submit = None;
        self.page_key_defaults.clear();
        self.page_text_control_state = None;
        self.pending_page_focus = None;
        self.page_editable_state = None;
        self.pending_form_values.clear();
        if let Some(forwarder) = event_forwarder {
            forwarder.task.abort();
        }
    }

    fn attach_live_page(&mut self, generation: u64, mut live: http::LivePage) {
        let navigation_commit = live.navigation_commit.take();
        self.live_page = Some(live.handle);
        self.live_traversable = Some(live.traversable);
        self.session_history_unsent = true;
        self.history_updates_applied = 0;
        let tx = self.tx.clone();
        let epoch = self.live_page_epoch;
        let (detach, detached) = tokio::sync::oneshot::channel();
        let task = self.runtime.spawn(async move {
            let forward = async {
                while let Some(event) = live.events.recv().await {
                    if tx
                        .send(CoreEvent::Page {
                            generation,
                            epoch,
                            event,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                // The command receivers can close while the final Updated or
                // Static frame is still queued. Preserve those frames before
                // retiring the frontend (HTML #update-the-rendering).
                let _ = tx
                    .send(CoreEvent::PageEventsClosed { generation, epoch })
                    .await;
            };
            let drain = tokio::select! {
                biased;
                graceful = detached => graceful.is_ok(),
                _ = forward => false,
            };
            // On a graceful end, stop submitting to the bounded native
            // queue, including any send already waiting for space. Keep
            // draining the outgoing actor so it can take the lifecycle task
            // even while a replacement fills the queue or the window is gone.
            if drain {
                while live.events.recv().await.is_some() {}
            }
        });
        self.live_task = Some(PageEventForwarder { task, detach });
        if let Some(committed) = navigation_commit {
            let _ = committed.send(());
        }
    }

    pub fn dict_filter(&mut self, filter: &str) -> bool {
        let Some(page) = &mut self.current else {
            return false;
        };
        let FetchedDocument::Dict(dict) = &mut page.document else {
            return false;
        };
        match dict.set_filter(filter) {
            Ok(()) => {
                page.revision = page.revision.wrapping_add(1);
                self.interaction.scroll = CssPoint::default();
            }
            Err(error) => self.status = error,
        }
        self.invalidation.request_redraw();
        true
    }

    fn activate(&mut self, link: Link) -> bool {
        if let Some(action) = gopher::AskAction::from_link(&link)
            && self.ask_action(action)
        {
            return true;
        }
        if let Some(action) = gemini::security::Action::from_link(&link) {
            return self.security_action(action);
        }
        if matches!(&link, Link::External(address) if address == gemini::security::MANAGER) {
            self.open_certificates(gemini::security::MANAGER);
            return true;
        }
        if let Some(action) = crate::dict::Action::from_link(&link) {
            if action == crate::dict::Action::Save {
                return self.offer_whois_export(None);
            }
            if let Some(FetchedDocument::Dict(dict)) = self.current.as_ref().map(|p| &p.document) {
                if action == crate::dict::Action::SignIn {
                    let prompt = dict.sign_in_prompt();
                    self.status = prompt.label();
                    self.prompt = Some(prompt);
                    self.invalidation.request_redraw();
                    return true;
                }
                if let crate::dict::Action::Attachment(index) = action {
                    match dict.attachment_offer(index) {
                        Some(offer) => {
                            self.status = format!("DICT attachment · {}", offer.summary());
                            self.download_offer = Some(offer);
                        }
                        None => self.status = String::from("That attachment is not on this page."),
                    }
                    self.invalidation.request_redraw();
                    return true;
                }
            }
            let Some(page) = &mut self.current else {
                return false;
            };
            let FetchedDocument::Dict(dict) = &mut page.document else {
                return false;
            };
            match dict.apply(&action) {
                Ok(()) => {
                    page.revision = page.revision.wrapping_add(1);
                    self.interaction.scroll = CssPoint::default();
                }
                Err(error) => self.status = error,
            }
            self.invalidation.request_redraw();
            return true;
        }
        if let Some(section) = crate::registration::Section::from_link(&link) {
            let Some(page) = &mut self.current else {
                return false;
            };
            match &mut page.document {
                FetchedDocument::Whois(whois) => {
                    whois.section = section;
                    whois.view.changes = false;
                }
                FetchedDocument::Rdap(rdap) => rdap.section = section,
                _ => return false,
            }
            page.revision = page.revision.wrapping_add(1);
            self.interaction.scroll = CssPoint::default();
            self.invalidation.request_redraw();
            return true;
        }
        match link {
            Link::JsClick { node, href } => {
                if href.is_empty() {
                    self.send_user(crate::js::PageCmd::Click(node));
                } else {
                    self.send_navigation_click(node);
                }
                self.status = String::from("Page action …");
            }
            Link::Form { .. } => return false,
            Link::Media(url) => self.queue_external_media(url),
            Link::External(url) if crate::rdap::is_action(&url) => {
                self.begin_fetch(Link::External(url), false, NavigationIntent::New)
            }
            Link::External(url) => self.offer_protocol_handler(&url),
            target => self.begin_page_fetch(target, false, NavigationIntent::New, None),
        }
        true
    }

    fn handle_page_event(&mut self, event: crate::js::PageEvt) -> bool {
        if std::env::var_os("TRUST_TRACE_PAGE_EVENTS").is_some() {
            eprintln!("[trace-event] {}", event_variant_name(&event));
        }
        use crate::js::PageEvt;
        match event {
            PageEvt::Updated { html, mut outcome } => {
                self.page_text_control_state = None;
                // The page owns the authoritative rendering; diagnostics do
                // not need a second copy of its forms, semantics and maps.
                let rendered = outcome.rendered.take();
                // The native frontends do not pass through `App`, so mirror its
                // gated live-render diagnostic here. Keeping this at the shared
                // controller boundary captures the exact authoritative HTML
                // that every graphical frontend is about to lay out.
                if let Some(dir) = std::env::var_os("TRUST_DUMP_RAW") {
                    static DUMP_SEQUENCE: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let sequence = DUMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let _ = std::fs::write(
                        std::path::Path::new(&dir).join(format!("render_{sequence:06}.html")),
                        &html,
                    );
                }
                if let Some(page) = &mut self.current {
                    page.update_referrer_policy(outcome.referrer_policy);
                    if let Some(rendered) = rendered {
                        page.adopt_rendered_page(rendered);
                    }
                    page.revision = page.revision.wrapping_add(1);
                    page.rendered_revision = page.revision;
                }
                self.render_is_final = false;
                self.awaiting_dom_content_loaded = outcome.before_dom_content_loaded;
                self.status = if outcome.errors.is_empty() {
                    String::from("Page updated · JS")
                } else {
                    format!("Page updated · JS:{}", outcome.errors.len())
                };
                self.last_js_outcome = Some(outcome);
                true
            }
            PageEvt::Static { html, mut outcome } => {
                self.page_text_control_state = None;
                let rendered = outcome.rendered.take();
                if let Some(page) = &mut self.current {
                    page.update_referrer_policy(outcome.referrer_policy);
                    // The actor has classified this document as inert and is
                    // about to exit.  Preserve its settled serialization as
                    // the static document source: later viewport/image
                    // reflows must not resurrect the server's pre-script DOM.
                    // This remains a presentation snapshot, never a second
                    // mutable DOM authority.
                    if let FetchedDocument::Http(response) = &mut page.document
                        && !html.is_empty()
                    {
                        response.body = html.into_bytes();
                        page.static_render_invalidated = true;
                    }
                    if let Some(rendered) = rendered {
                        page.adopt_rendered_page(rendered);
                    }
                    page.revision = page.revision.wrapping_add(1);
                    page.rendered_revision = page.revision;
                }
                // The actor has ended by itself, but the same Document's
                // completed key defaults still belong to the frontend.
                let key_defaults = std::mem::take(&mut self.page_key_defaults);
                // Selection API §2: the Document's existing selection
                // remains associated with its final rendered presentation.
                let selection = self.page_selection.take();
                self.end_live_page(PageEnd::Retire);
                self.page_key_defaults = key_defaults;
                self.page_selection = selection;
                // The retired actor's final frame belongs to the current Document.
                // A replacement navigation already in progress still has to settle.
                self.render_is_final = self.pending.is_none();
                self.status = if outcome.errors.is_empty() {
                    String::from("Page updated · JS")
                } else {
                    format!("Page updated · JS:{}", outcome.errors.len())
                };
                self.last_js_outcome = Some(outcome);
                true
            }
            PageEvt::Patched {
                patches,
                mut outcome,
            } => {
                if outcome.rendered.is_some() {
                    self.page_text_control_state = None;
                }
                let rendered = outcome.rendered.take();
                let _ = patches;
                if let Some(page) = &mut self.current {
                    page.update_referrer_policy(outcome.referrer_policy);
                    if let Some(rendered) = rendered {
                        page.adopt_rendered_page(rendered);
                        page.revision = page.revision.wrapping_add(1);
                        page.rendered_revision = page.revision;
                    } else {
                        page.revision = page.revision.wrapping_add(1);
                    }
                }
                if !outcome.errors.is_empty() {
                    self.status = format!("Page JS:{}", outcome.errors.len());
                }
                self.last_js_outcome = Some(outcome);
                true
            }
            PageEvt::Navigate(address, initiator) => {
                self.begin_page_address(&address, NavigationIntent::New, initiator)
            }
            PageEvt::Reload(address) => {
                let initiator = self.document_initiator().map(|mut source| {
                    source.document_aborted = true;
                    Box::new(source)
                });
                self.begin_page_address(&address, NavigationIntent::Reload, initiator)
            }
            PageEvt::Replace(address, initiator) => {
                self.begin_page_address(&address, NavigationIntent::Replace, initiator)
            }
            PageEvt::DeclarativeRefresh { due, url } => {
                if self.declarative_refresh_canceled || self.pending.is_some() {
                    return false;
                }
                self.schedule_declarative_refresh_at(self.document_generation, due, url);
                true
            }
            PageEvt::HistoryTraverse { delta } => {
                // An absent target is a silent no-op for the History API.
                if crate::history::entry(&self.back, &self.forward, delta).is_some() {
                    self.begin_history_delta(delta)
                } else {
                    false
                }
            }
            PageEvt::HistoryMetadata(metadata) => {
                self.navigation.observe(
                    *metadata,
                    self.current
                        .as_ref()
                        .and_then(|p| crate::history::http_url(&p.target)),
                );
                false
            }
            PageEvt::HistoryMove { delta } => {
                self.history_updates_applied += 1;
                self.session_history_unsent = true;
                self.move_history(delta, true)
            }
            PageEvt::HistoryPrune(offsets) => {
                self.history_updates_applied += 1;
                self.session_history_unsent = true;
                let generation = Some(self.document_generation);
                crate::history::prune(&mut self.back, &mut self.forward, &offsets, |entry| {
                    entry.same_document_generation == generation
                });
                true
            }
            PageEvt::HistoryUpdate { url, replace } => {
                self.history_updates_applied += 1;
                self.session_history_unsent = true;
                self.apply_same_document_history_update(&url, replace)
            }
            PageEvt::ScrollToFragment(fragment) => {
                self.pending_fragment = Some(fragment);
                true
            }
            PageEvt::ViewportScrolled { x, y } => {
                let next = CssPoint::new(x as f32, y as f32);
                let changed = self.interaction.scroll != next;
                self.interaction.scroll = next;
                changed
            }
            PageEvt::PointerLock {
                request,
                node,
                unadjusted,
            } => {
                self.pending_pointer_lock
                    .push_back((request, node, unadjusted));
                true
            }
            PageEvt::CloseRequestHandled { consumed } => {
                self.close_requests_in_flight = self.close_requests_in_flight.saturating_sub(1);
                // HTML #close-requests "alternative processing": nothing on
                // the page watched for the request, so stop loading.
                if !consumed {
                    self.stop_loading();
                }
                self.close_request_results.push_back(consumed);
                true
            }
            PageEvt::FullscreenRequest { request } => {
                if self.fullscreen_available {
                    self.fullscreen_requests.insert(request, true);
                    self.pending_fullscreen
                        .push_back(FullscreenChange::Enter(request));
                    true
                } else {
                    self.send_user(crate::js::PageCmd::FullscreenResult { request, ok: false });
                    false
                }
            }
            PageEvt::FullscreenExit { request } => {
                let entering = self
                    .pending_fullscreen
                    .iter()
                    .any(|change| matches!(change, FullscreenChange::Enter(_)));
                if std::mem::take(&mut self.page_fullscreen) || entering {
                    self.fullscreen_requests.insert(request, false);
                    self.pending_fullscreen
                        .push_back(FullscreenChange::Exit(Some(request)));
                    true
                } else {
                    // Nothing to restore: the viewport is already normal.
                    self.send_live(crate::js::PageCmd::FullscreenResult { request, ok: true });
                    false
                }
            }
            PageEvt::Download(offer) => {
                if self.download_offer.is_some() {
                    return false;
                }
                self.status = format!("Download · {}", offer.summary());
                self.download_offer = Some(*offer);
                true
            }
            PageEvt::ProtocolLink(url) => {
                self.offer_protocol_handler(&url);
                true
            }
            PageEvt::ShowPicker(request) => {
                self.input_picker = Some(request);
                true
            }
            PageEvt::FilePicker(request) => {
                if self.file_picker_available {
                    self.pending_file_pickers.push_back(request);
                    true
                } else {
                    self.send_user(crate::js::PageCmd::FilePickerResult {
                        request: request.request,
                        files: None,
                    });
                    false
                }
            }
            PageEvt::DragFeedback(feedback) => {
                self.drag_feedback = feedback;
                true
            }
            PageEvt::ContextMenu { show } => {
                self.context_menu_results.push_back(show);
                true
            }
            PageEvt::Selection(report) => {
                self.page_selection = Some(report);
                self.page_selection_generation = self.page_selection_generation.wrapping_add(1);
                true
            }
            PageEvt::ClipboardWrite { request, text } => self.receive_clipboard_write(
                request,
                crate::js::ClipboardContents {
                    text: Some(text),
                    html: None,
                },
            ),
            PageEvt::ClipboardWriteFormats { request, contents } => {
                self.receive_clipboard_write(request, contents)
            }
            PageEvt::Trouble(errors) => {
                if let Some(error) = errors.first() {
                    self.status = format!("Page JS: {error}");
                }
                true
            }
            PageEvt::Title(title) => {
                // The frontend's tab and window titles follow it.
                let changed = self.page_title.as_ref() != Some(&title);
                self.page_title = Some(title);
                changed
            }
            PageEvt::Audible(audible) => {
                let changed = self.page_audible != audible;
                self.page_audible = audible;
                changed
            }
            PageEvt::UserEdits(edits) => {
                self.page_user_edits = edits;
                false
            }
            PageEvt::WheelDefaultSettled => {
                self.wheel_defaults_in_flight = self.wheel_defaults_in_flight.saturating_sub(1);
                false
            }
            PageEvt::Settled => {
                // A quiescent dispatch acknowledges completion but changes no
                // page pixels. The terminal frontend treats repeated Settled
                // events as redraw-neutral; native frontends must do the same
                // or a page with a mutationless timer/rAF loop turns each actor
                // wake into a full Vello frame.
                let changed = self.status != "Ready";
                self.status = String::from("Ready");
                changed
            }
            PageEvt::KeyDefault { prevented, state } => {
                if let Some(state) = &state {
                    self.page_text_control_state = Some(state.clone());
                }
                self.page_key_defaults.push_back((prevented, state));
                false
            }
            PageEvt::Focused { node } => {
                self.pending_page_focus = Some(node);
                true
            }
            PageEvt::EditableState(state) => {
                let changed = self.page_editable_state != state;
                self.page_editable_state = state;
                changed
            }
            PageEvt::FormValueApplied { node } => {
                let Some(pending) = self.pending_form_values.get_mut(&node) else {
                    return false;
                };
                *pending -= 1;
                if *pending == 0 {
                    self.pending_form_values.remove(&node);
                    return true;
                }
                false
            }
            PageEvt::Scrolled { node, top, left } => {
                let position = CssPoint::new(left as f32, top as f32);
                let changed = self.interaction.nested_scroll.get(&node) != Some(&position);
                self.interaction.nested_scroll.insert(node, position);
                // Programmatic CSSOM scrolling arrives without an HTML
                // mutation. Native graphical frontends cache the display list,
                // whose nested-scroll transform is baked at extraction time,
                // so advance the render revision exactly when the offset moves.
                // (Wheel input updates its retained display list directly and
                // does not travel through this page-originated event.)
                if changed && let Some(page) = &mut self.current {
                    page.revision = page.revision.wrapping_add(1);
                }
                changed
            }
            PageEvt::SubmitDefault => {
                if let Some((form, submitter)) = self.pending_live_submit.take() {
                    self.submit_static(form, submitter);
                }
                true
            }
            PageEvt::SubmitForm { submission, .. } => {
                if let Some(submission) = submission {
                    self.submit_page_form(submission);
                }
                true
            }
            PageEvt::OpenTraversable(request) => {
                self.request_new_traversable(*request);
                true
            }
            PageEvt::OpenAuxiliary(auxiliary) => {
                self.pending_new_traversables
                    .push_back(NewTraversableRequest::Auxiliary(*auxiliary));
                true
            }
            PageEvt::CloseTraversable => {
                self.close_requested = true;
                true
            }
            PageEvt::FocusTraversable => {
                self.focus_requested = true;
                true
            }
            PageEvt::BeforeUnloadListeners(listening) => {
                self.page_beforeunload = listening;
                false
            }
            PageEvt::UnloadPrompt(prompt) => {
                if let Some(check) = &mut self.unload_check {
                    check.prompted = true;
                }
                if self.unload_prompts_available {
                    self.pending_unload_prompts.push_back(prompt);
                } else {
                    prompt.answer(true);
                }
                true
            }
            PageEvt::UnloadChecked { request, proceed } => {
                self.finish_unload_check(request, proceed)
            }
        }
    }

    /// HTML #navigate for a navigation the user starts from the browser's
    /// interface: one that leaves a live page listening for beforeunload
    /// first checks if unloading is canceled, and runs once the page has
    /// answered. `None` while it waits.
    fn check_unload_before(&mut self, action: UserAction) -> Option<UserAction> {
        if std::mem::take(&mut self.unload_check_passed)
            || !self.unload_needs_check()
            || !self.leaves_document(&action)
        {
            return Some(action);
        }
        // The newest navigation replaces one still waiting (HTML #navigate:
        // its ongoing navigation changed).
        if let Some(check) = &mut self.unload_check
            && matches!(check.after, AfterUnloadCheck::Action(_))
        {
            check.after = AfterUnloadCheck::Action(action);
            return None;
        }
        self.begin_unload_check(AfterUnloadCheck::Action(action));
        None
    }

    /// Whether `action` navigates the traversable away from its current
    /// Document (a fragment navigation or a same-document history step
    /// keeps it).
    fn leaves_document(&self, action: &UserAction) -> bool {
        match action {
            UserAction::Navigate(address) => match parse_navigation_target(address) {
                Ok((Link::Http(url), _)) => {
                    !(url.fragment().is_some()
                        && self.current.as_ref().is_some_and(|page| {
                            matches!(&page.target, Link::Http(current)
                            if crate::fragment::same_document(current, &url))
                        }))
                }
                Ok((Link::External(address), _))
                    if crate::protocol_handler::is_candidate(&address) =>
                {
                    false
                }
                Ok(_) => true,
                Err(_) => false,
            },
            UserAction::Back | UserAction::Forward => {
                let delta = if matches!(action, UserAction::Back) {
                    -1
                } else {
                    1
                };
                crate::history::entry(&self.back, &self.forward, delta).is_some_and(|entry| {
                    entry.same_document_generation != Some(self.document_generation)
                })
            }
            UserAction::Reload => self.current.is_some(),
            _ => false,
        }
    }

    /// Ask the live page whether unloading is canceled
    /// (`PageCmd::CheckUnload`), running `after` with its answer. A check
    /// still waiting gives way to this one.
    fn begin_unload_check(&mut self, after: AfterUnloadCheck) -> u64 {
        if let Some(check) = self.unload_check.take()
            && matches!(check.after, AfterUnloadCheck::Frontend)
        {
            self.unload_answers.push_back((check.request, false));
        }
        self.next_unload_check += 1;
        let request = self.next_unload_check;
        self.unload_check = Some(UnloadCheck {
            request,
            after,
            prompted: false,
        });
        self.send_user(crate::js::PageCmd::CheckUnload { request });
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            tokio::time::sleep(UNLOAD_CHECK_TIMEOUT).await;
            let _ = tx.send(CoreEvent::UnloadCheckTimeout { request }).await;
        });
        request
    }

    /// The live page answered check `request`: run what waited on it.
    fn finish_unload_check(&mut self, request: u64, proceed: bool) -> bool {
        let Some(check) = self.unload_check.take_if(|check| check.request == request) else {
            return false;
        };
        match check.after {
            AfterUnloadCheck::Action(action) if proceed => {
                self.unload_check_passed = true;
                self.handle_action(action);
            }
            AfterUnloadCheck::Refresh(url) if proceed => self.follow_refresh(url),
            AfterUnloadCheck::ServiceNavigation(action) => {
                if proceed {
                    self.service_window_action_after_unload(action, true);
                } else {
                    // HTML #navigate returned before creating a replacement;
                    // SW #client-navigate reads the still-active Window.
                    action.reply.client(&action.client);
                }
            }
            AfterUnloadCheck::Frontend => self.unload_answers.push_back((request, proceed)),
            AfterUnloadCheck::Action(_) | AfterUnloadCheck::Refresh(_) => {}
        }
        true
    }

    /// HTML #shared-declarative-refresh-steps: navigate to the refresh URL,
    /// replacing the current entry.
    fn follow_refresh(&mut self, url: url::Url) {
        if !self.declarative_refresh_canceled && self.pending.is_none() {
            self.begin_page_fetch(Link::Http(url), false, NavigationIntent::Replace, None);
        }
    }

    /// HTML #the-rules-for-choosing-a-navigable: the page asked for a new
    /// top-level traversable. A frontend with tabs creates one
    /// (`take_new_traversable`); one without is configured to choose this
    /// traversable instead. The current Document is the navigation's source
    /// either way, so its document-directed checks apply here.
    fn request_new_traversable(&mut self, request: crate::js::NewTraversable) {
        if !self.new_traversables_available {
            match request.submission {
                Some(submission) => self.submit_page_form(submission),
                None => {
                    self.begin_page_address(&request.url, NavigationIntent::New, request.initiator);
                }
            }
            return;
        }
        match parse_navigation_target(&request.url) {
            Ok((target, _)) if !self.may_open_link(&target) => {
                self.status = String::from("Local file navigation blocked for this document.");
            }
            Ok(_) => self
                .pending_new_traversables
                .push_back(NewTraversableRequest::Navigate(request)),
            Err(error) => self.status = error,
        }
    }

    /// Present a top-level traversable that another traversable's page
    /// created in its browsing context group (HTML
    /// #creating-a-new-auxiliary-browsing-context): its initial `about:blank`
    /// Document already runs in the opener's engine. It commits like a
    /// navigation's Document once its first rendering arrives, with the
    /// sessionStorage its opener's copy gave it.
    pub fn adopt_auxiliary(&mut self, auxiliary: crate::js::AuxiliaryTraversable) {
        let crate::js::AuxiliaryTraversable {
            popup,
            features,
            opener_policy,
            agent_group,
            handle,
            mut events,
            storage_shed,
            popup_sandbox,
            ..
        } = auxiliary;
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.abort_declarative_refresh();
        self.drop_live_page();
        crate::js::forget_storage_shed_in(&self.storage, self.storage_shed);
        self.storage_shed = storage_shed;
        self.navigation.agent_group = agent_group;
        self.navigation.opener = opener_policy;
        self.navigation.initial_blank = true;
        self.apply_window_features(popup, features);
        self.popup_sandbox = popup_sandbox;
        self.window_environment.send_modify(|env| {
            env.traversable.storage_shed = storage_shed;
            env.traversable.popup_sandbox = popup_sandbox;
            env.traversable.is_popup = popup;
        });
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let url = url::Url::parse("about:blank").expect("about:blank parses");
        self.render_is_final = false;
        self.pending = Some(PendingNavigation {
            generation,
            target: Link::Http(url.clone()),
            fallback_http: false,
            intent: NavigationIntent::New,
        });
        let traversable = self.traversable_state();
        let tx = self.tx.clone();
        self.task = Some(self.runtime.spawn(async move {
            let link = handle.link().clone();
            let result = match events.recv().await {
                Some(crate::js::PageEvt::Updated { html, mut outcome }) => {
                    let rendered = outcome.rendered.take();
                    Ok(FetchedDocument::Http(Box::new(http::Response {
                        internal: None,
                        service_client: None,
                        url,
                        status: 200,
                        status_text: String::new(),
                        content_type: String::from("text/html; charset=utf-8"),
                        headers: Vec::new(),
                        body: html.into_bytes(),
                        rendered,
                        js: Some(outcome),
                        blobs: Some(link.blobs()),
                        live: Some(http::LivePage {
                            navigation_commit: None,
                            handle,
                            events,
                            traversable,
                        }),
                        images: Some(link.cache().images()),
                        declarative_refresh: None,
                        challenge: None,
                        from_post: false,
                        timing: None,
                        referrer: String::new(),
                        referrer_policy: None,
                    })))
                }
                _ => Err(String::from("its opener's page has closed")),
            };
            let _ = tx
                .send(CoreEvent::FetchFinished { generation, result })
                .await;
        }));
    }

    /// Start this new top-level traversable's first navigation, which
    /// another traversable's page asked for (`take_new_traversable`): a GET
    /// of the request's URL or its form's submission, from the source
    /// Document. The source's controller applied the document-directed
    /// checks.
    pub fn open_new_traversable(&mut self, request: crate::js::NewTraversable) {
        let crate::js::NewTraversable {
            popup,
            features,
            popup_sandbox,
            url,
            initiator,
            submission,
            ..
        } = request;
        self.apply_window_features(popup, features);
        self.popup_sandbox = popup_sandbox;
        self.window_environment.send_modify(|env| {
            env.traversable.popup_sandbox = popup_sandbox;
            env.traversable.is_popup = popup;
        });
        let initiator = initiator.map(|initiator| *initiator);
        match submission {
            Some(submission) => self.begin_form_navigation(submission, initiator),
            None => match parse_navigation_target(&url) {
                Ok((target, fallback)) => {
                    self.begin_fetch_from(target, fallback, NavigationIntent::New, initiator)
                }
                Err(error) => self.status = error,
            },
        }
    }

    /// Apply HTML's URL and history update steps without starting a fetch or
    /// replacing the resident Document. The JS realm owns classic-history
    /// state; this controller owns browser chrome and product-level navigation
    /// policy.
    fn same_document_history_entry(&self) -> Option<HistoryEntry> {
        let page = self.current.as_ref()?;
        Some(HistoryEntry {
            navigation: self.navigation.current.clone(),
            same_document_generation: Some(self.document_generation),
            target: page.target.clone(),
            fallback_http: page.fallback_http,
            internal_source: None,
            dict_view: None,
            gopher_page: None,
            gemini_page: None,
            scroll: self.interaction.scroll,
        })
    }

    fn apply_same_document_history_update(&mut self, address: &str, replace: bool) -> bool {
        let Ok(url) = url::Url::parse(address) else {
            self.status = String::from("Page supplied an invalid same-document URL.");
            return true;
        };
        if !replace {
            self.back.extend(self.same_document_history_entry());
            self.forward.clear();
        }
        let live = self.live_page.is_some();
        let Some(page) = self.current.as_mut() else {
            return false;
        };
        let old_url = match &page.target {
            Link::Http(url) => Some(url.clone()),
            _ => None,
        };
        let address_changed = old_url.as_ref() != Some(&url);
        if address_changed && !live {
            page.revision = page.revision.wrapping_add(1);
            page.rendered_revision = page.revision;
            page.static_render_invalidated = true;
        }
        page.target = Link::Http(url.clone());
        if let FetchedDocument::Http(response) = &mut page.document {
            // `Response::url` is also the base used by any later static
            // presentation rebuild. After pushState/replaceState, HTML's
            // active Document URL—not the original request URL—is the base.
            response.url = url.clone();
        }
        address_changed
    }

    /// HTML #form-submission-algorithm for a static form: the submitter's
    /// method, action and enctype (a submit button's formmethod,
    /// formaction and formenctype override the form's); an action that
    /// fails to parse submits nothing. Its target (formtarget, else the
    /// form's or the base element's) chooses the one top-level traversable
    /// TRust presents: a static page has no child navigables, and `_blank`
    /// or an unknown name, which would create a new top-level traversable,
    /// degrades to it as hyperlinks do. The presentation runs interactive
    /// constraint validation first (`form_validation`, unless the
    /// no-validate state is true) and handles the dialog method, which
    /// closes the dialog and never navigates.
    fn submit_static(&mut self, form: crate::doc::Form, submitter: Option<usize>) {
        use crate::doc::FormMethod;
        let Some(submission) = form.submission(submitter) else {
            return;
        };
        match submission.method {
            FormMethod::Get => {
                // HTML #submit-mutate-action: the query becomes the
                // urlencoded entry list, even when that is empty.
                let body = form.encode(submitter);
                let mut target = submission.action;
                target.set_query(Some(body.as_str()));
                self.begin_page_fetch(Link::Http(target), false, NavigationIntent::New, None);
            }
            // HTML #submit-body: the enctype's entity body.
            FormMethod::Post => match form.entity_body(submitter) {
                Ok((content_type, body)) => {
                    let initiator = self.document_initiator();
                    self.begin_post_body(submission.action, content_type, body, initiator)
                }
                Err(error) => self.status = format!("Form submission failed: {error}"),
            },
            FormMethod::Dialog => {}
        }
    }

    fn submit_page_form(&mut self, mut submission: crate::js::FormSubmission) {
        // HTML #plan-to-navigate / #process-a-navigate-fetch retain the form
        // document as the fetch client (local snapshot e5071a20, 2026-09-06).
        // Capture it before retiring the actor so Fetch can derive Origin,
        // Referer, Fetch Metadata and SameSite cookies from the real source.
        // https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#plan-to-navigate
        // https://fetch.spec.whatwg.org/#append-a-request-origin-header
        let initiator = submission
            .initiator
            .take()
            .map(|initiator| *initiator)
            .or_else(|| self.document_initiator());
        if submission.method.eq_ignore_ascii_case("get")
            && let Ok(action) = url::Url::parse(&submission.action)
            && !self.may_open_link(&Link::Http(action))
        {
            self.status = String::from("Local file navigation blocked for this document.");
            return;
        }
        self.begin_form_navigation(submission, initiator);
    }

    /// Navigate to a form's submission from its Document's request context
    /// (`fallback` when the submission does not carry one).
    fn begin_form_navigation(
        &mut self,
        mut submission: crate::js::FormSubmission,
        fallback: Option<http::NavigationInitiator>,
    ) {
        let Ok(mut action) = url::Url::parse(&submission.action) else {
            self.status = String::from("Invalid form action.");
            return;
        };
        let mut initiator = submission
            .initiator
            .take()
            .map(|initiator| *initiator)
            .or(fallback);
        if self.navigation.initial_blank
            && let Some(source) = &mut initiator
        {
            source.new_window = true;
        }
        if submission.method.eq_ignore_ascii_case("post") {
            self.begin_post_body(action, submission.content_type, submission.body, initiator);
        } else if !submission.method.eq_ignore_ascii_case("dialog") {
            action.set_query(submission.query());
            let intent = NavigationIntent::submission(initiator.as_ref());
            self.begin_fetch_from(Link::Http(action), false, intent, initiator);
        }
    }

    fn begin_post(
        &mut self,
        url: url::Url,
        body: String,
        source: Option<http::NavigationInitiator>,
    ) {
        self.begin_post_body(
            url,
            crate::js::FORM_URLENCODED.to_string(),
            body.into_bytes(),
            source,
        );
    }

    fn begin_post_body(
        &mut self,
        url: url::Url,
        content_type: String,
        body: Vec<u8>,
        source: Option<http::NavigationInitiator>,
    ) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.abort_declarative_refresh();
        if !source
            .as_ref()
            .is_some_and(|source| source.document_aborted)
            && let Some(page) = &self.live_page
        {
            page.stop_loading();
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let target = Link::Http(url.clone());
        let intent = NavigationIntent::submission(source.as_ref());
        self.status = format!("POSTing to {url} …");
        self.pending = Some(PendingNavigation {
            generation,
            target: target.clone(),
            fallback_http: false,
            intent,
        });
        let tx = self.tx.clone();
        let window_environment = self.window_environment.subscribe();
        let storage = self.storage.clone();
        let group = self
            .live_page
            .as_ref()
            .filter(|page| page.link().shared())
            .map(|page| page.link().clone())
            .or_else(|| self.group_link.clone());
        let history = self.navigation.prepare(
            if intent == NavigationIntent::Replace {
                crate::history::Mode::Replace
            } else {
                crate::history::Mode::Push
            },
            crate::history::http_url(&target),
            &self.back,
            &self.forward,
            |entry| &entry.navigation,
            source.as_ref(),
        );
        let replaces_client_id = self.current_service_client_id();
        self.task = Some(self.runtime.spawn(async move {
            let result = fetch_protocol_interactive(
                &target,
                false,
                source.as_ref(),
                window_environment,
                storage,
                Some((content_type, body)),
                intent,
                group,
                &replaces_client_id,
                false,
                history,
            )
            .await;
            let event = interactive_fetch_event(generation, result);
            let _ = tx.send(event).await;
        }));
    }
}

/// Fetch a browser document through TRust's production protocol stack.
///
/// Both native frontends call this single protocol dispatch. Page-specific
/// DOM/layout processing remains separate from protocol transport so either
/// frontend can choose its presentation adapter.
pub async fn fetch_protocol(
    target: &Link,
    fallback_http: bool,
    initiator: Option<&http::NavigationInitiator>,
) -> Result<FetchedDocument, String> {
    fetch_protocol_in_profile(target, fallback_http, initiator, None).await
}

pub(crate) async fn fetch_protocol_in_profile(
    target: &Link,
    fallback_http: bool,
    initiator: Option<&http::NavigationInitiator>,
    storage: Option<&crate::js::WebStorage>,
) -> Result<FetchedDocument, String> {
    match target {
        Link::Gopher(url) if url.is_binary_file() => match gopher::fetch_file(url).await? {
            gopher::FileResponse::Document(response) => {
                if gopher::file_is_text(&response.content_type) {
                    Ok(FetchedDocument::Gopher(response.body.into()))
                } else {
                    Ok(FetchedDocument::Http(response))
                }
            }
            gopher::FileResponse::Download(offer) => Err(format!(
                "Gopher file requires a download: {}",
                offer.summary()
            )),
        },
        Link::Gopher(url) if url.is_html() => {
            gopher::representation(url, gopher::fetch(url).await?)
                .map(|r| FetchedDocument::Http(Box::new(r)))
        }
        Link::Gopher(url) => gopher::fetch(url).await.map(FetchedDocument::Gopher),
        Link::Gemini(url) => gemini::fetch(url)
            .await
            .map(|response| FetchedDocument::Gemini(Box::new(response))),
        Link::Dict(url) => crate::dict::fetch(url).await.map(|reply| {
            FetchedDocument::Dict(Box::new(crate::dict::Page::new(url.clone(), reply)))
        }),
        Link::Http(url) if initiator.is_some_and(|source| source.script_document.is_some()) => {
            let source = initiator.expect("checked initiator");
            let document = source.script_document.as_ref().expect("checked response");
            Ok(FetchedDocument::Http(Box::new(
                document.response(url, source.policy_container),
            )))
        }
        Link::Http(url) if http::about_blank(url) => {
            Ok(FetchedDocument::Http(Box::new(http::blank_response(url))))
        }
        Link::Http(url) if url.scheme() == "blob" => http::blob_navigation_response(url, initiator)
            .map(|response| FetchedDocument::Http(Box::new(response))),
        Link::Http(url) => {
            let response = if let Some(storage) = storage {
                http::fetch_navigation(url, None, initiator, storage, fallback_http).await
            } else if fallback_http {
                http::fetch_web_default_with_referrer(url, initiator).await
            } else {
                http::fetch(&http::navigation_request(url.clone(), None, initiator)).await
            }?;
            if crate::rdap::is_response(&response) {
                Ok(FetchedDocument::Rdap(crate::rdap::Page::from_response(
                    response,
                )))
            } else {
                Ok(FetchedDocument::Http(Box::new(response)))
            }
        }
        Link::OneShot(url) if url.scheme == oneshot::Scheme::Finger => crate::finger::fetch(url)
            .await
            .map(|reply| FetchedDocument::Finger(crate::finger::Page::new(reply))),
        Link::OneShot(url) if url.scheme == oneshot::Scheme::Whois => crate::whois::fetch(url)
            .await
            .map(|reply| FetchedDocument::Whois(crate::whois::Page::new(reply))),
        Link::OneShot(url) => oneshot::fetch(url).await.map(FetchedDocument::OneShot),
        Link::Telnet { .. } => Err(String::from("terminal target requires a frontend VT view")),
        Link::External(url) if crate::rdap::is_action(url) => crate::rdap::fetch_action(url)
            .await
            .map(|response| FetchedDocument::Rdap(crate::rdap::Page::from_response(response))),
        Link::External(url) => Err(format!("unsupported URL scheme: {url}")),
        Link::Form { .. } | Link::JsClick { .. } | Link::Media(_) => {
            Err(String::from("target is not directly fetchable"))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_protocol_interactive(
    target: &Link,
    fallback_http: bool,
    initiator: Option<&http::NavigationInitiator>,
    window_environment: tokio::sync::watch::Receiver<WindowEnvironment>,
    storage: crate::js::WebStorage,
    post_body: Option<(String, Vec<u8>)>,
    intent: NavigationIntent,
    group: Option<crate::js::TraversableLink>,
    replaces_client_id: &str,
    stream_new_document: bool,
    history: crate::history::Load,
) -> Result<InteractiveFetch, String> {
    if let Link::Gopher(url) = target
        && (url.is_image() || url.is_html() || url.is_binary_file())
    {
        let response = if url.is_binary_file() {
            match gopher::fetch_file(url).await? {
                gopher::FileResponse::Download(offer) => {
                    return Ok(InteractiveFetch::GopherDownload(offer));
                }
                gopher::FileResponse::Document(response) => {
                    let mime = response.content_type.clone();
                    if gopher::file_is_text(&mime) {
                        return Ok(InteractiveFetch::Document(FetchedDocument::Gopher(
                            response.body.into(),
                        )));
                    }
                    if mime.starts_with("image/") {
                        http::image_navigation_response(*response, &mime)
                    } else {
                        *response
                    }
                }
            }
        } else {
            gopher::representation(url, gopher::fetch(url).await?)?
        };
        let WindowEnvironment {
            viewport,
            device_pixel_ratio,
            screen_position,
            fullscreen_supported,
            traversable,
            ..
        } = *window_environment.borrow();
        let size = (
            viewport.width.round().clamp(1.0, u16::MAX as f32) as u16,
            viewport.height.round().clamp(1.0, u16::MAX as f32) as u16,
        );
        let response = http::execute_js_for_window(
            response,
            size,
            (1, 1),
            device_pixel_ratio,
            screen_position,
            storage,
            fullscreen_supported,
            traversable,
            group.clone(),
            Some(window_environment),
            None,
        )
        .await;
        return Ok(InteractiveFetch::Document(FetchedDocument::Http(Box::new(
            response,
        ))));
    }
    if let Link::Http(url) = target {
        let popup_sandbox = window_environment.borrow().traversable.popup_sandbox;
        let (mut response, body) = if let Some(source) = initiator
            && let Some(script) = source.script_document.as_ref()
        {
            (script.response(url, source.policy_container), None)
        } else if http::about_blank(url) {
            (http::blank_response(url), None)
        } else if url.scheme() == "blob" {
            // Fetch #scheme-fetch: the GET method restriction applies to a
            // blob: form submission too.
            if post_body.is_some() {
                return Err(String::from("blob URLs accept only GET navigations"));
            }
            (http::blob_navigation_response(url, initiator)?, None)
        } else {
            let Some(response) = http::fetch_navigation_response(
                url,
                post_body,
                initiator,
                &storage,
                fallback_http,
                intent.timing_type(),
                replaces_client_id,
                stream_new_document && group.is_none() && matches!(url.scheme(), "http" | "https"),
                popup_sandbox,
            )
            .await?
            else {
                return Ok(InteractiveFetch::FilteredWindow);
            };
            response
        };
        // Network responses were checked before each redirect. Check
        // locally generated responses too, before admitting any scripts.
        if response.status == 0
            || popup_sandbox.bits() != 0
                && http::opener::Policy::for_response(&response).value
                    != http::opener::Value::UnsafeNone
        {
            if response.status != 0 {
                response = http::blocked_navigation_response(&response.url);
            }
            return Ok(InteractiveFetch::Document(FetchedDocument::Http(Box::new(
                response,
            ))));
        }
        if let Some(timing) = response.timing.as_mut() {
            timing.navigation_type = intent.timing_type();
        }
        if let Some(body) = body {
            // MIME Sniffing #determining-the-computed-mime-type preserves an
            // explicitly supplied HTML type. Leave other admission/encoding
            // cases on their whole-body path without replaying the request.
            let content_type = response.content_type.split(';').next().unwrap_or("").trim();
            if content_type.eq_ignore_ascii_case("text/html")
                && !crate::download::response_is_attachment(&response)
                && !matches!(response.status, 204 | 205)
                && response
                    .service_client
                    .as_ref()
                    .is_none_or(|client| client.client().controller().is_none())
                && let Some(transport) =
                    crate::document_encoding::transport_encoding(&response.content_type)
            {
                let body = http::navigation_stream::BodyPrefix::read(body).await?;
                let current_window = *window_environment.borrow();
                let response = if let Some(plan) = body.complete().and_then(|bytes| {
                    http::CompleteNavigationPlan::prepare(&response, bytes, current_window)
                }) {
                    body.install_complete(&mut response);
                    plan.present(response, storage, window_environment, history)
                        .await
                } else {
                    http::navigation_stream::start_page(
                        response,
                        body,
                        transport,
                        storage,
                        window_environment,
                        history,
                    )
                };
                return Ok(InteractiveFetch::Document(FetchedDocument::Http(Box::new(
                    response,
                ))));
            }
            http::navigation_stream::buffer(&mut response, body).await?;
        }
        // HTML #navigation-as-a-download precedes the no-Document status
        // gate; a 204/205 attachment can still offer its empty response.
        if crate::download::response_is_attachment(&response) {
            return Ok(InteractiveFetch::Download(Box::new(
                crate::download::NavigationDownload::new(response, initiator),
            )));
        }
        if matches!(response.status, 204 | 205) {
            return Ok(InteractiveFetch::Document(FetchedDocument::Http(Box::new(
                response,
            ))));
        }
        let computed_type = crate::download::computed_mime_type(&response);
        // Media plays inline in graphical frontends: a media document
        // rather than the Save/Open offer.
        let media_document = crate::http::plays_as_media_document(&response, &computed_type);
        if !media_document && crate::download::response_needs_download(&response, true) {
            return Ok(InteractiveFetch::Download(Box::new(
                crate::download::NavigationDownload::new(response, initiator),
            )));
        }
        if crate::rdap::is_response(&response) {
            return Ok(InteractiveFetch::Document(FetchedDocument::Rdap(
                crate::rdap::Page::from_response(response),
            )));
        }
        // Preserve the computed type for the Document. HTML #read-media
        // constructs a host element during document creation.
        response.content_type = computed_type;
        // The legacy API accepts a terminal viewport and cell size. A one-pixel
        // cell is the explicit desktop adapter, so the actor's CSSOM viewport
        // is exactly the desktop's CSS-pixel viewport and never device pixels.
        // CSSOM View #dom-window-innerwidth: a fetch can outlive any number of
        // native resizes. Seed the new realm with the current environment,
        // rather than the dimensions captured when navigation was requested.
        let WindowEnvironment {
            viewport,
            device_pixel_ratio,
            screen_position,
            fullscreen_supported,
            traversable,
            ..
        } = *window_environment.borrow();
        let css_viewport = (
            viewport.width.round().clamp(1.0, f32::from(u16::MAX)) as u16,
            viewport.height.round().clamp(1.0, f32::from(u16::MAX)) as u16,
        );
        response = http::execute_js_for_window(
            response,
            css_viewport,
            (1, 1),
            device_pixel_ratio,
            screen_position,
            storage,
            fullscreen_supported,
            traversable,
            group.clone(),
            Some(window_environment),
            history,
        )
        .await;
        Ok(InteractiveFetch::Document(FetchedDocument::Http(Box::new(
            response,
        ))))
    } else {
        fetch_protocol(target, fallback_http, initiator)
            .await
            .map(InteractiveFetch::Document)
    }
}

fn interactive_fetch_event(generation: u64, result: Result<InteractiveFetch, String>) -> CoreEvent {
    match result {
        Ok(InteractiveFetch::FilteredWindow) => CoreEvent::FilteredWindow { generation },
        Ok(InteractiveFetch::Document(document)) => CoreEvent::FetchFinished {
            generation,
            result: Ok(document),
        },
        Ok(InteractiveFetch::Download(response)) => CoreEvent::Download {
            generation,
            response,
        },
        Ok(InteractiveFetch::GopherDownload(offer)) => {
            CoreEvent::GopherDownload { generation, offer }
        }
        Err(error) => CoreEvent::FetchFinished {
            generation,
            result: Err(error),
        },
    }
}

fn layout_viewport(size: CssSize) -> crate::layout2::Viewport {
    crate::layout2::Viewport::new(size.width, size.height)
}

fn fetched_status(target: &Link, document: &FetchedDocument) -> String {
    match document {
        FetchedDocument::Http(_) if matches!(target, Link::Gopher(_)) => {
            format!("{target} · Gopher document")
        }
        FetchedDocument::Http(response) if response.status == 0 => {
            format!("{} — navigation blocked", response.url)
        }
        FetchedDocument::Http(response) => {
            let media = response.content_type.split(';').next().unwrap_or("").trim();
            if response.url.scheme() == "file" {
                format!("{} — local file ({media})", response.url)
            } else {
                format!("{} — HTTP {} ({media})", response.url, response.status)
            }
        }
        FetchedDocument::Gemini(response) => response.status_text(),
        FetchedDocument::Gopher(page) => match target {
            Link::Gopher(url) => gopher::status(url, &page.reply),
            _ => format!("{target} — {} bytes", page.reply.body.len()),
        },
        FetchedDocument::OneShot(bytes) => format!("{target} — {} bytes", bytes.len()),
        FetchedDocument::Whois(page) => match target {
            Link::OneShot(url) => crate::whois::status(url, &page.reply),
            _ => format!("WHOIS — {} bytes", page.reply.bytes()),
        },
        FetchedDocument::Dict(page) => page.status(),
        FetchedDocument::Rdap(page) => {
            format!("RDAP · {} · HTTP {}", page.record.title, page.status)
        }
        FetchedDocument::Finger(page) => format!(
            "{target} — {} bytes{} · W wrap · D changes",
            page.reply.body.len(),
            if page.reply.finished {
                ""
            } else {
                " received …"
            }
        ),
        FetchedDocument::Internal(_) => target.to_string(),
    }
}

/// Parse a typed navigation target into a fetchable protocol target. A bare host is
/// HTTPS with HTTP fallback, matching the existing terminal address behavior.
pub fn parse_navigation_target(address: &str) -> Result<(Link, bool), String> {
    if let Some(url) = http::parse_about_blank(address) {
        return Ok((Link::Http(url), false));
    }
    if crate::protocol_handler::is_candidate(address.trim()) {
        return Ok((Link::External(address.trim().to_owned()), false));
    }
    if let Some(url) = crate::file::url_from_input(address)? {
        return Ok((Link::Http(url), false));
    }
    // File API #url-model: a blob URL names a Document's resource in the
    // page's blob URL store.
    if let Some(url) = http::parse_blob_url(address) {
        return Ok((Link::Http(url), false));
    }
    if let Some((host, port, tls)) = crate::command::telnet_target(address) {
        return Ok((Link::Telnet { host, port, tls }, false));
    }
    if address
        .split_once(':')
        .is_some_and(|(scheme, _)| gopher::is_scheme(scheme))
    {
        return gopher::GopherUrl::parse(address)
            .map(|url| (Link::Gopher(url), false))
            .ok_or_else(|| "Invalid Gopher address".into());
    }
    let address = address.trim();
    if address.is_empty() {
        return Err(String::from("Enter an address."));
    }
    if crate::dict::is_address(address) {
        return crate::dict::Target::parse(address).map(|url| (Link::Dict(url), false));
    }
    if crate::rdap::is_action(address) {
        return Ok((Link::External(address.to_string()), false));
    }
    if address
        .split_once(':')
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("finger"))
    {
        return crate::finger::parse_url(address)
            .map(|url| (Link::OneShot(url), false))
            .ok_or_else(|| String::from("Invalid Finger address."));
    }
    if address
        .split_once(':')
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("whois"))
    {
        return crate::whois::parse_url(address)
            .map(|url| (Link::OneShot(url), false))
            .ok_or_else(|| String::from("Invalid WHOIS address."));
    }
    if let Some(url) = gopher::GopherUrl::parse(address) {
        return Ok((Link::Gopher(url), false));
    }
    if let Some(url) = gemini::GeminiUrl::parse(address) {
        return Ok((Link::Gemini(url), false));
    }
    if let Some(url) = http::parse_url(address) {
        return Ok((Link::Http(url), false));
    }
    if let Some(url) = oneshot::OneShotUrl::parse(address) {
        return Ok((Link::OneShot(url), false));
    }
    if address.starts_with("telnet://") || address.starts_with("telnets://") {
        return Err(String::from("Invalid Telnet address."));
    }
    let (host, port) = split_host_port(address);
    match port {
        Some(70) => Ok((
            Link::Gopher(gopher::GopherUrl {
                host: host.to_string(),
                port: 70,
                tls: false,
                item_type: '1',
                query: None,
                gopher_plus: None,
                ask: None,
                selector: Vec::new(),
            }),
            false,
        )),
        Some(1965) => Ok((
            Link::Gemini(crate::gemini::GeminiUrl::new(host, 1965, "/")),
            false,
        )),
        Some(79) => Ok((
            Link::OneShot(oneshot::OneShotUrl {
                scheme: oneshot::Scheme::Finger,
                host: host.to_string(),
                port: 79,
                query: String::new(),
            }),
            false,
        )),
        Some(80) => http::parse_url(&format!("http://{host}/"))
            .map(|url| (Link::Http(url), false))
            .ok_or_else(|| format!("Invalid address: {address}")),
        Some(443) => http::parse_url(&format!("https://{host}/"))
            .map(|url| (Link::Http(url), false))
            .ok_or_else(|| format!("Invalid address: {address}")),
        Some(port) => Err(format!(
            "Port {port} is a terminal session; open it with the terminal frontend."
        )),
        // A bare host gets the root path; an address with its own path,
        // query or fragment keeps them as typed.
        None if host.contains(['/', '?', '#']) => http::parse_url(&format!("https://{host}"))
            .map(|url| (Link::Http(url), true))
            .ok_or_else(|| format!("Invalid address: {address}")),
        None => http::parse_url(&format!("https://{host}/"))
            .map(|url| (Link::Http(url), true))
            .ok_or_else(|| format!("Invalid address: {address}")),
    }
}

fn split_host_port(address: &str) -> (&str, Option<u16>) {
    if let Some((host, port)) = address.rsplit_once(':')
        && !host.is_empty()
        && !host.contains(':')
        && let Ok(port) = port.parse()
    {
        return (host, Some(port));
    }
    (address, None)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn form_post_preserves_source_context_through_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // HTML #concept-form-submit / #process-a-navigate-fetch and
        // Fetch #append-a-request-origin-header: a form keeps its document
        // client, including when the resident actor has already serialized it.
        for path in ["static", "live", "command"] {
            for source_kind in ["same-origin", "cross-site", "opaque"] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let cookie_path = format!("/form-context-{}/", address.port());
                let action =
                    url::Url::parse(&format!("http://{address}{cookie_path}session")).unwrap();
                let source = match source_kind {
                    "same-origin" => action.join("login?return_to=%2F#credentials").unwrap(),
                    "cross-site" => {
                        url::Url::parse("http://source.example.test/login?private=1#form").unwrap()
                    }
                    _ => url::Url::parse("file:///tmp/login.html").unwrap(),
                };
                for same_site in ["Strict", "Lax"] {
                    http::set_cookie_from_js(
                        &action,
                        &format!(
                            "form_{same_site}=present; Path={cookie_path}; SameSite={same_site}"
                        ),
                    );
                }
                let server = tokio::spawn(async move {
                    let mut requests = Vec::new();
                    for hop in 0..2 {
                        let (mut stream, _) = listener.accept().await.unwrap();
                        let mut head = Vec::new();
                        while !head.ends_with(b"\r\n\r\n") {
                            head.push(stream.read_u8().await.unwrap());
                            assert!(head.len() < 16384);
                        }
                        let head = String::from_utf8(head).unwrap();
                        let length = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("Content-Length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        let mut body = vec![0; length];
                        stream.read_exact(&mut body).await.unwrap();
                        requests.push((head, body));
                        let response = if hop == 0 {
                            format!(
                                "HTTP/1.1 303 See Other\r\nLocation: {cookie_path}accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            )
                        } else {
                            String::from(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 8\r\nConnection: close\r\n\r\naccepted",
                            )
                        };
                        stream.write_all(response.as_bytes()).await.unwrap();
                    }
                    requests
                });
                let mut browser =
                    BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
                browser.current = Some(BrowserPage {
                    target: Link::Http(source.clone()),
                    fallback_http: false,
                    document: FetchedDocument::Internal(Vec::new()),
                    status: String::from("Ready"),
                    rendered: None,
                    rendered_revision: 1,
                    static_render_invalidated: false,
                    revision: 1,
                });
                let dom = crate::dom::Dom::parse_document(
                    r#"<form method="post"><input type="hidden" name="token" value="a+b/=&amp;"><input name="login" value="someone"><button name="commit" value="Sign in">Sign in</button></form>"#,
                );
                let mut form = http::extract_forms_arena(&dom, &action, None).0.remove(0);
                form.action = action.clone();
                let body = "token=a%2Bb%2F%3D%26&login=someone&commit=Sign+in";
                match path {
                    "static" => {
                        browser.handle_action(UserAction::SubmitForm {
                            form,
                            submitter: Some(2),
                        });
                    }
                    "live" => {
                        browser.handle_page_event(crate::js::PageEvt::SubmitForm {
                            form: 1,
                            submitter: Some(4),
                            submission: Some(crate::js::FormSubmission {
                                action: action.to_string(),
                                method: "post".into(),
                                content_type: crate::js::FORM_URLENCODED.into(),
                                body: body.as_bytes().to_vec(),
                                initiator: None,
                            }),
                        });
                    }
                    _ => {
                        browser.post(action.clone(), body.into());
                    }
                }
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    browser.task.take().unwrap(),
                )
                .await
                .unwrap()
                .unwrap();
                browser.process_async_events();
                assert_eq!(
                    browser.current_page().unwrap().address(),
                    action.join("accepted").unwrap().as_str()
                );
                let requests = server.await.unwrap();
                let command = path == "command";
                let origin = if command || source_kind == "opaque" {
                    String::from("null")
                } else {
                    source.origin().ascii_serialization()
                };
                let site = if command {
                    "none"
                } else if source_kind == "opaque" {
                    "cross-site"
                } else {
                    source_kind
                };
                let referer = if command || source_kind == "opaque" {
                    None
                } else if source_kind == "same-origin" {
                    Some(source.as_str().split('#').next().unwrap().to_string())
                } else {
                    Some(String::from("http://source.example.test/"))
                };
                for (hop, (head, payload)) in requests.iter().enumerate() {
                    let header = |name: &str| {
                        head.lines().find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case(name).then(|| value.trim())
                        })
                    };
                    assert_eq!(
                        header("Origin"),
                        (hop == 0).then_some(origin.as_str()),
                        "{path} {source_kind}: {head}"
                    );
                    assert_eq!(header("Referer"), referer.as_deref());
                    assert_eq!(header("Sec-Fetch-Site"), Some(site));
                    assert_eq!(header("Sec-Fetch-Mode"), Some("navigate"));
                    assert_eq!(header("Sec-Fetch-Dest"), Some("document"));
                    let cookies = header("Cookie").unwrap_or_default();
                    let same_site = command || source_kind == "same-origin";
                    assert_eq!(cookies.contains("form_Strict=present"), same_site);
                    assert_eq!(cookies.contains("form_Lax=present"), same_site || hop == 1);
                    if hop == 0 {
                        assert!(head.starts_with(&format!("POST {} HTTP/1.1\r\n", action.path())));
                        assert_eq!(
                            header("Content-Type"),
                            Some("application/x-www-form-urlencoded")
                        );
                        assert_eq!(payload, body.as_bytes());
                    } else {
                        assert!(head.starts_with("GET "));
                        assert!(payload.is_empty());
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn document_scripts_use_the_window_size_after_fetch_completes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = url::Url::parse(&format!(
            "http://{}/viewport",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let (environment, receiver) = tokio::sync::watch::channel(WindowEnvironment {
            viewport: CssSize::new(960., 640.),
            viewport_revision: 0,
            device_pixel_ratio: 1.,
            screen_position: (0, 0),
            fullscreen_supported: false,
            traversable: crate::js::TraversableState::SHOWN,
        });
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
                assert!(request.len() < 16384);
            }
            environment.send_replace(WindowEnvironment {
                viewport: CssSize::new(1440., 900.),
                viewport_revision: 1,
                device_pixel_ratio: 2.,
                screen_position: (25, 30),
                fullscreen_supported: false,
                traversable: crate::js::TraversableState::SHOWN,
            });
            let body = "<!doctype html><script>console.log('GEOMETRY '+innerWidth+' '+innerHeight+' '+devicePixelRatio+' '+screenX+' '+screenY)</script>";
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
        });
        let result = fetch_protocol_interactive(
            &Link::Http(url),
            false,
            None,
            receiver,
            Default::default(),
            None,
            NavigationIntent::New,
            None,
            "",
            false,
            None,
        )
        .await
        .unwrap();
        let InteractiveFetch::Document(FetchedDocument::Http(response)) = result else {
            panic!("HTML document")
        };
        assert!(
            response
                .js
                .as_ref()
                .unwrap()
                .console
                .iter()
                .any(|line| line.contains("GEOMETRY 1440 900 2 25 30")),
            "{:?}",
            response.js
        );
        server.await.unwrap();
    }

    /// HTML #read-media: a playable video navigation becomes a media
    /// document instead of a Save/Open offer; an attachment stays a download.
    #[tokio::test]
    async fn playable_media_navigations_become_media_documents() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (disposition, document) in [("", true), ("Content-Disposition: attachment\r\n", false)]
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = url::Url::parse(&format!(
                "http://{}/clip.webm?a=1&b=2",
                listener.local_addr().unwrap()
            ))
            .unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                let body = [0x1Au8, 0x45, 0xDF, 0xA3];
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: video/webm\r\n{disposition}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
            let (_environment, receiver) = tokio::sync::watch::channel(WindowEnvironment {
                viewport: CssSize::new(800., 600.),
                viewport_revision: 0,
                device_pixel_ratio: 1.,
                screen_position: (0, 0),
                fullscreen_supported: false,
                traversable: crate::js::TraversableState::SHOWN,
            });
            let result = fetch_protocol_interactive(
                &Link::Http(url.clone()),
                false,
                None,
                receiver,
                Default::default(),
                None,
                NavigationIntent::New,
                None,
                "",
                false,
                None,
            )
            .await
            .unwrap();
            match result {
                InteractiveFetch::Document(FetchedDocument::Http(response)) => {
                    assert!(document, "an attachment must stay a download");
                    assert_eq!(response.url, url);
                    let html = String::from_utf8_lossy(&response.body);
                    assert!(
                        html.contains("<video controls=\"\" autoplay=\"\" src=\"http://")
                            || html.contains("<video controls autoplay src=\"http://"),
                        "{html}"
                    );
                    assert!(html.contains("/clip.webm?a=1&amp;b=2\""), "{html}");
                }
                InteractiveFetch::Download(_) => {
                    assert!(!document, "a playable video must not be a download")
                }
                _ => panic!("unexpected navigation result"),
            }
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn gopher_plus_desktop_routes_views_and_information_by_representation() {
        for (tls, (kind, command, bytes, expected)) in [
            (
                '0',
                b"+text/html".as_slice(),
                b"<p>A page</p>\r\n.\r\n<p>Still here</p>".to_vec(),
                "html",
            ),
            (
                '0',
                b"+image/webp",
                crate::gopher::file_tests::webp(),
                "image",
            ),
            (
                '1',
                b"+text/plain",
                b"Text view\r\n.\r\nAfter dot".to_vec(),
                "text",
            ),
            (
                '9',
                b"!",
                b"+INFO: 9A file\t/item\te\t70\t+\r\n+VIEWS:\r\n image/webp: <1k>\r\n".to_vec(),
                "info",
            ),
        ]
        .into_iter()
        .flat_map(|case| [(false, case.clone()), (true, case)])
        {
            let response = [format!("+{}\r\n", bytes.len()).as_bytes(), &bytes].concat();
            let (mut url, server) =
                crate::gopher::file_tests::serve_transport(response, b"/item", tls).await;
            url.item_type = kind;
            let url = url.with_plus(command);
            let mut browser = BrowserController::new(
                tokio::runtime::Handle::current(),
                || {},
                CssSize::new(800.0, 600.0),
            );
            browser.open_internal_gemtext("about:plus-test", b"Previous page".to_vec());
            let previous = browser.current_page().unwrap().target().clone();
            browser.handle_action(UserAction::Activate(Link::Gopher(url.clone())));
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                browser.task.take().unwrap(),
            )
            .await
            .unwrap()
            .unwrap();
            browser.process_async_events();
            assert!(browser.download_offer().is_none());
            let page = browser.current_page().unwrap();
            assert_eq!(page.target(), &Link::Gopher(url.clone()));
            match (&page.document, expected) {
                (FetchedDocument::Http(response), "html") => {
                    // The page actor serializes the parsed HTML document.
                    assert_eq!(response.content_type.split(';').next(), Some("text/html"));
                    let html = String::from_utf8_lossy(&response.body);
                    assert!(html.contains("A page") && html.contains("Still here"));
                }
                (FetchedDocument::Http(response), "image") => assert!(
                    String::from_utf8_lossy(&response.body).contains("data:image/webp;base64,")
                ),
                (FetchedDocument::Gopher(page), "text") => {
                    let doc = crate::gopher::render(&url, page.clone(), 80);
                    assert_eq!(
                        doc.lines
                            .iter()
                            .map(|l| l.text.as_str())
                            .collect::<Vec<_>>(),
                        ["Text view", ".", "After dot"]
                    );
                }
                (FetchedDocument::Gopher(page), "info") => {
                    let doc = crate::gopher::render(&url, page.clone(), 80);
                    assert!(
                        doc.lines
                            .iter()
                            .any(|l| matches!(&l.link, Some(Link::Gopher(u)) if u.is_image()))
                    );
                }
                _ => panic!("Wrong presentation for {expected}"),
            }
            assert_eq!(server.await.unwrap(), url.request().unwrap());
            browser.handle_action(UserAction::Back);
            assert_eq!(browser.current_page().unwrap().target(), &previous);
            assert!(browser.task.is_none());
        }
    }

    #[tokio::test]
    async fn gopher_generic_menu_files_open_in_the_desktop_and_restore_the_menu() {
        for (tls, (bytes, selector, image)) in [
            (
                crate::gopher::file_tests::webp(),
                b"/comic panel 1.webp".as_slice(),
                true,
            ),
            (
                b"PK\x03\x04\0archive".to_vec(),
                b"/archive.zip".as_slice(),
                false,
            ),
        ]
        .into_iter()
        .flat_map(|case| [(false, case.clone()), (true, case)])
        {
            let (url, server) =
                crate::gopher::file_tests::serve_transport(bytes, selector, tls).await;
            let mut parent = url.clone();
            parent.item_type = '1';
            parent.selector = b"/menu".to_vec();
            let menu = format!(
                "9File\t{}\t{}\t{}\r\n.\r\n",
                String::from_utf8_lossy(selector),
                url.host,
                url.port
            );
            let mut browser = BrowserController::new(
                tokio::runtime::Handle::current(),
                || {},
                CssSize::new(800.0, 600.0),
            );
            browser.pending = Some(PendingNavigation {
                generation: 0,
                target: Link::Gopher(parent.clone()),
                fallback_http: false,
                intent: NavigationIntent::New,
            });
            assert!(browser.finish_fetch(0, Ok(FetchedDocument::Gopher(menu.into_bytes().into()))));
            let target = Link::Gopher(url.clone());
            browser.handle_action(UserAction::Activate(target.clone()));
            assert!(browser.download_offer().is_none());
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                browser.task.take().expect("file fetch started"),
            )
            .await
            .unwrap()
            .unwrap();
            browser.process_async_events();
            assert_eq!(server.await.unwrap(), url.request().unwrap());
            assert!(browser.pending.is_none());
            if image {
                assert!(browser.download_offer().is_none());
                let page = browser.current_page().unwrap();
                assert_eq!(page.target(), &target);
                let FetchedDocument::Http(response) = &page.document else {
                    panic!("WebP needs a native image document");
                };
                assert_eq!(response.content_type, "text/html; charset=utf-8");
                assert!(
                    String::from_utf8_lossy(&response.body).contains("data:image/webp;base64,")
                );
                browser.handle_action(UserAction::Back);
            } else {
                assert_eq!(
                    browser.download_offer().unwrap().content_type,
                    "application/zip"
                );
                browser.dismiss_download_offer();
            }
            assert_eq!(
                browser.current_page().unwrap().target(),
                &Link::Gopher(parent)
            );
            assert!(
                browser.task.is_none(),
                "returning to the menu must not refetch it"
            );
        }
    }

    #[tokio::test]
    async fn gopher_plus_forms_are_answered_with_prompts_and_submitted_once() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n.\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            stream
                .write_all(b"+-1\r\niThanks for voting\tx\tx\t0\r\n.\r\n")
                .await
                .unwrap();
            request
        });
        let item = gopher::GopherUrl::new("127.0.0.1".into(), port, '1', b"/vote".to_vec())
            .with_plus(b"?");
        let mut browser = BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            CssSize::new(800.0, 600.0),
        );
        browser.pending = Some(PendingNavigation {
            generation: 0,
            target: Link::Gopher(item.clone()),
            fallback_http: false,
            intent: NavigationIntent::New,
        });
        let body = b"+INFO: 1Vote\t/vote\t127.0.0.1\t70\t?\r\n+ASK:\r\n Ask: Name\r\n AskP: PIN\r\n Choose: Colour\tred\tblue\r\n";
        assert!(browser.finish_fetch(0, Ok(FetchedDocument::Gopher(body.to_vec().into()))));
        let rendered = crate::render::documents::document(browser.current_page().unwrap()).unwrap();
        assert!(rendered.lines.iter().any(|l| l.text == "Name: []"));
        // Text answers go through the shared prompt; the PIN is masked and
        // never prefilled.
        browser.handle_action(UserAction::Activate(gopher::AskAction::Edit(0).link()));
        assert_eq!(browser.prompt().unwrap().tag(), "GOPHER:FORM");
        browser.submit_prompt("Ruby");
        browser.handle_action(UserAction::Activate(gopher::AskAction::Edit(1).link()));
        assert!(browser.prompt().unwrap().sensitive);
        browser.submit_prompt("1234");
        browser.handle_action(UserAction::Activate(gopher::AskAction::Choose(2, 1).link()));
        let rendered = crate::render::documents::document(browser.current_page().unwrap()).unwrap();
        assert!(rendered.lines.iter().any(|l| l.text == "Name: [Ruby]"));
        assert!(rendered.lines.iter().any(|l| l.text == "PIN: [••••]"));
        browser.handle_action(UserAction::Activate(gopher::AskAction::Submit.link()));
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            browser.task.take().expect("submission started"),
        )
        .await
        .unwrap()
        .unwrap();
        browser.process_async_events();
        assert_eq!(
            server.await.unwrap(),
            b"/vote\t+\t1\r\n+-1\r\nRuby\r\n1234\r\nblue\r\n.\r\n"
        );
        // The reply is shown at the form's address; the answers never enter
        // the address, history or a debug dump.
        let page = browser.current_page().unwrap();
        assert_eq!(page.target(), &Link::Gopher(item.clone()));
        let rendered = crate::render::documents::document(page).unwrap();
        assert_eq!(rendered.lines[0].text, "Thanks for voting");
        assert!(!format!("{:?}", browser.back).contains("1234"));
        // Back restores the form with its answers, but not the PIN.
        browser.handle_action(UserAction::Back);
        let page = browser.current_page().unwrap();
        let FetchedDocument::Gopher(form_page) = &page.document else {
            panic!()
        };
        let form = form_page.view.ask.as_ref().unwrap();
        let resubmission = form.submission(gopher::Encoding::Auto).unwrap();
        let request = resubmission.url.request().unwrap();
        assert!(request.windows(4).any(|w| w == b"Ruby"));
        assert!(!request.windows(4).any(|w| w == b"1234"));
    }

    #[tokio::test]
    async fn gopher_history_restores_source_and_view_without_network() {
        let mut browser = super::BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            super::CssSize::new(800.0, 600.0),
        );
        for i in 0..3 {
            let url =
                crate::gopher::GopherUrl::parse(&format!("gopher://nonexistent.invalid/0/{i}"))
                    .unwrap();
            browser.generation += 1;
            let generation = browser.generation;
            browser.pending = Some(super::PendingNavigation {
                generation,
                target: crate::doc::Link::Gopher(url),
                fallback_http: false,
                intent: super::NavigationIntent::New,
            });
            let mut page = crate::gopher::Page::from(format!("Page {i}\r\n.\r\n").into_bytes());
            page.view.controls.wrap = false;
            assert!(browser.finish_fetch(generation, Ok(super::FetchedDocument::Gopher(page))));
            browser.interaction.scroll.y = 100.0 + i as f32;
        }
        browser.begin_history(false);
        browser.begin_history(false);
        assert!(browser.pending.is_none() && browser.task.is_none());
        let page = browser.current.as_ref().unwrap();
        assert!(page.target.to_string().ends_with("/0/0"));
        assert_eq!(browser.interaction.scroll.y, 100.0);
        assert!(
            matches!(&page.document, super::FetchedDocument::Gopher(p) if !p.view.controls.wrap && p.reply.body.starts_with(b"Page 0"))
        );
        browser.begin_history(true);
        assert!(
            browser
                .current
                .as_ref()
                .unwrap()
                .target
                .to_string()
                .ends_with("/0/1")
        );
    }

    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn parked_parser_fixture(
        document: &'static str,
        deferred_script: &'static str,
    ) -> (
        crate::http::referer_server::Server,
        tokio::sync::watch::Sender<bool>,
    ) {
        let (release, ready) = tokio::sync::watch::channel(false);
        let server = crate::http::referer_server::Server::start_async(move |path| {
            let mut ready = ready.clone();
            async move {
                let (mime, body) = match path.as_str() {
                    "/page" => ("text/html", document),
                    "/next" => ("text/html", "<!doctype html><p>Replacement document</p>"),
                    "/later.js" => {
                        ready.wait_for(|released| *released).await.unwrap();
                        ("text/javascript", deferred_script)
                    }
                    _ => ("text/plain", "ok"),
                };
                (mime.into(), String::new(), body.as_bytes().to_vec())
            }
        })
        .await;
        (server, release)
    }

    async fn observe_browser<T>(
        browser: &mut BrowserController,
        expected: &str,
        mut observe: impl FnMut(&mut BrowserController) -> Option<T>,
    ) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                browser.process_async_events();
                if let Some(found) = observe(browser) {
                    return found;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected {expected}, got {}", browser.status))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn page_form_history_uses_the_state_at_submission_for_get_and_post() {
        // HTML #form-submission-algorithm and #completely-finish-loading.
        // pageshow comes before the completely loaded time, even in a
        // microtask queued by the listener. A later timer gets a new entry.
        for (method, during_load, observe) in [
            ("get", true, false),
            ("post", true, true),
            ("get", false, true),
            ("post", false, false),
        ] {
            let server=crate::http::referer_server::Server::start(move |path| {
                let body=match path {
                    "/form"=>format!(r#"<!doctype html>
                      <form action="/answer" method="{method}"><input name=k value=v></form>
                      <script>
                      const submit=()=>document.querySelector("form").requestSubmit();
                      if ({observe}) navigation.onnavigate=e=>sessionStorage.kind=e.navigationType;
                      onpageshow=()=>{{
                        if ({during_load}) queueMicrotask(submit);
                        else setTimeout(submit,0);
                      }};
                      </script>"#),
                    "/answer?k=v"|"/answer"=>String::from(r#"<!doctype html><script>
                      onload=()=>fetch('/seen/'+[history.length,navigation.currentEntry.index,
                        navigation.activation.navigationType,sessionStorage.kind||'none'].join('/'));
                    </script>"#),
                    _=>String::from("<!doctype html><title>earlier</title>"),
                };
                ("text/html".into(), String::new(), body.into_bytes())
            }).await;
            let mut browser =
                BrowserController::new(Handle::current(), || {}, CssSize::new(640., 480.));
            let start = format!("{}/start", server.base);
            browser.handle_action(UserAction::Navigate(start.clone()));
            observe_browser(&mut browser, "previous committed page", |browser| {
                (browser.snapshot().address == start && browser.pending.is_none()).then_some(())
            })
            .await;
            browser.handle_action(UserAction::Navigate(format!("{}/form", server.base)));
            let answer = if method == "get" {
                "/answer?k=v"
            } else {
                "/answer"
            };
            let expected = format!("{}{answer}", server.base);
            let seen = observe_browser(&mut browser, "submitted page and history", |browser| {
                if browser.snapshot().address != expected || browser.pending.is_some() {
                    return None;
                }
                server
                    .log
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(s, _)| s.starts_with("/seen/"))
                    .map(|(s, _)| s.clone())
            })
            .await;
            let before = if during_load { 1 } else { 2 };
            let mode = if during_load { "replace" } else { "push" };
            let kind = if observe { mode } else { "none" };
            assert_eq!(
                seen,
                format!("/seen/{}/{before}/{mode}/{kind}", before + 1),
                "{method} {during_load}"
            );
            assert_eq!((browser.back.len(), browser.forward.len()), (before, 0));
            assert!(
                server
                    .heads
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|h| h.starts_with(&format!("{} {answer} ", method.to_ascii_uppercase())))
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn page_icon_static_navigation_stop_and_discard_cancel_pending_chrome_work() {
        let (release, ready) = tokio::sync::watch::channel(false);
        let server = crate::http::referer_server::Server::start_async(move |path| {
            let mut ready = ready.clone();
            async move {
                if path == "/start" {
                    return (
                        "text/html".into(),
                        String::new(),
                        br#"<!doctype html><link rel="icon" href="/wait.png"><p>ready</p>"#
                            .to_vec(),
                    );
                }
                if path == "/wait.png" {
                    let _ = ready.wait_for(|v| *v).await;
                    return ("image/png".into(), String::new(), crate::img::red_png());
                }
                (
                    "text/html".into(),
                    String::new(),
                    b"<!doctype html><p>next page</p>".to_vec(),
                )
            }
        })
        .await;
        for action in ["stop", "discard", "navigate", "close"] {
            let mut browser =
                BrowserController::new(Handle::current(), || {}, CssSize::new(800., 600.));
            browser.handle_action(UserAction::Navigate(format!("{}/start", server.base)));
            let pending = observe_browser(&mut browser, "first layout before the icon", |b| {
                b.current_page()?.rendered_page()?;
                b.icon_task.as_ref().map(|task| task.0.abort_handle())
            })
            .await;
            assert!(!pending.is_finished());
            let generation = browser.document_generation;
            match action {
                "stop" => assert!(browser.stop_loading()),
                "discard" => browser.discard(),
                "navigate" => {
                    browser.handle_action(UserAction::Navigate(format!("{}/next", server.base)));
                    observe_browser(&mut browser, "next navigation", |b| {
                        (b.document_generation != generation).then_some(())
                    })
                    .await;
                }
                _ => {}
            }
            if action != "close" {
                assert!(browser.icon_task.is_none());
                // The previous response may already have crossed the
                // channel when cancellation was requested.
                browser
                    .tx
                    .send(CoreEvent::Icon {
                        generation,
                        icon: crate::img::decode_tab_icon("image/png", &crate::img::red_png(), 16),
                    })
                    .await
                    .unwrap();
                browser.process_async_events();
                assert!(
                    browser
                        .current_page()
                        .and_then(BrowserPage::rendered_page)
                        .is_none_or(|p| p.icon.is_none())
                );
            }
            drop(browser);
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while !pending.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("icon task did not stop");
        }
        let _ = release.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn page_icon_loading_retries_bad_bytes_and_tracks_the_top_document() {
        let server = crate::http::referer_server::Server::start(|path| match path {
            "/live" | "/static" => {
                let source = if path == "/live" {
                    r#"<script>document.addEventListener('DOMContentLoaded',()=>{
                            const l=document.createElement('link');
                            l.rel='icon';l.sizes='16x16';l.href='/bad';document.head.append(l);
                        });</script>"#
                } else {
                    r#"<link rel=icon sizes="16x16" href="/bad">"#
                };
                (
                    "text/html".into(),
                    String::new(),
                    format!(
                        r#"<!doctype html>
                    <link rel="shortcut icon" sizes="16x16" href="/good">{source}<p>with icon</p>"#
                    )
                    .into_bytes(),
                )
            }
            "/good" => ("image/png".into(), String::new(), crate::img::red_png()),
            "/bad" => ("image/png".into(), String::new(), b"not an image".to_vec()),
            _ => (
                "text/html".into(),
                String::new(),
                b"<!doctype html><title>without icon</title>".to_vec(),
            ),
        })
        .await;
        for path in ["/static", "/live"] {
            let mut browser =
                BrowserController::new(Handle::current(), || {}, CssSize::new(800., 600.));
            let start = server.log.lock().unwrap().len();
            browser.handle_action(UserAction::Navigate(format!("{}{path}", server.base)));
            observe_browser(&mut browser, "an icon from the next candidate", |b| {
                b.current_page()?.rendered_page()?.icon.clone()
            })
            .await;
            observe_browser(&mut browser, "failed preferred icon attempted", |_| {
                server.log.lock().unwrap()[start..]
                    .iter()
                    .any(|(url, _)| url == "/bad")
                    .then_some(())
            })
            .await;
            let log = server.log.lock().unwrap().clone();
            assert!(
                log[start..].iter().any(|(url, _)| url == "/good"),
                "{path} {log:?}"
            );
            if path == "/static" {
                assert_eq!(
                    log[start..]
                        .iter()
                        .map(|(path, _)| path.as_str())
                        .collect::<Vec<_>>(),
                    ["/static", "/bad", "/good"]
                );
            }
            browser.handle_action(UserAction::Navigate(format!("{}/blank", server.base)));
            observe_browser(&mut browser, "a fresh page", |b| {
                b.current_page()?
                    .address()
                    .ends_with("/blank")
                    .then_some(())
            })
            .await;
            assert!(
                browser
                    .current_page()
                    .unwrap()
                    .rendered_page()
                    .is_none_or(|p| p.icon.is_none())
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protocol_handler_link_needs_per_use_consent_in_browser_chrome() {
        // HTML #custom-handlers. Exercise the page actor's real click,
        // cancellation, second click, and the resulting navigation.
        const PATH: &str = "/handler?url=web%2Bpostal%3Aprivate%3Fx%3D%2523%23top";
        let server = crate::http::referer_server::Server::start(|path| {
            let body = if path == "/start" {
                r#"<!doctype html>
                <script>
                navigator.registerProtocolHandler('WEB+postal','/handler?url=%s');
                let leaves=0;
                window.onbeforeunload=()=>{leaves++};
                </script>
                <a href="web+postal:private?x=%23#top"
                   onclick="setTimeout(()=>document.title='active-'+leaves,0)">Send link</a>"#
            } else {
                "<!doctype html><p>Handler received a link</p>"
            };
            ("text/html".into(), String::new(), body.as_bytes().to_vec())
        })
        .await;
        let viewport = CssSize::new(800., 600.);
        let mut browser = BrowserController::new(Handle::current(), || {}, viewport);
        let source = format!("{}/start", server.base);
        browser.handle_action(UserAction::Navigate(source.clone()));
        let (node, point) = observe_browser(&mut browser, "handler link", |b| {
            let page = b.current_page()?.rendered_page()?;
            let &node = page.focus_order.first()?;
            let rect = page.layout.boxes.get(&node)?;
            Some((
                node,
                CssPoint::new(rect.left as f32 + 3., rect.top as f32 + 3.),
            ))
        })
        .await;
        assert!(browser.prompt().is_none());
        native_page_click(&mut browser, viewport, node, point);
        let first = observe_browser(&mut browser, "handler confirmation", |b| {
            b.prompt().cloned()
        })
        .await;
        assert!(first.is_protocol_handler() && first.label.contains(&server.base));
        assert!(!first.label.contains("private"));
        assert_eq!(browser.snapshot().address, source);
        let title = observe_browser(&mut browser, "the click's timer while choosing", |b| {
            b.title().filter(|title| title.starts_with("active-"))
        })
        .await;
        assert_eq!(title, "active-0", "an offer must not start unloading");
        browser.cancel_prompt();
        assert!(browser.prompt().is_none());
        assert!(browser.page_is_live());
        native_page_click(&mut browser, viewport, node, point);
        let second =
            observe_browser(&mut browser, "second confirmation", |b| b.prompt().cloned()).await;
        assert_eq!(server.referer(PATH), None);
        assert!(
            browser.submit_prompt(
                second
                    .label
                    .split_once("Type ")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .next()
                    .unwrap()
            )
        );
        let destination = format!("{}{PATH}", server.base);
        observe_browser(&mut browser, "consented page", |b| {
            (b.current_page()?.address() == destination).then_some(())
        })
        .await;
        assert_eq!(server.referer(PATH), Some(None));
        assert_eq!(
            server
                .log
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p == PATH)
                .count(),
            1
        );
        let base = url::Url::parse(&server.base).unwrap();
        crate::protocol_handler::Handler::normalize(
            "web+postal",
            "/handler?url=%s",
            &base,
            &base.origin(),
            encoding_rs::UTF_8,
        )
        .unwrap()
        .update(false);
        for input in [
            "web+postal:1234",
            "mailto:person@example.org",
            "tel:55512",
            "ssh://test.example:22/",
        ] {
            assert!(matches!(
                parse_navigation_target(input),
                Ok((Link::External(_), false))
            ));
            browser.handle_action(UserAction::Navigate(input.to_owned()));
            assert!(browser.prompt().is_none() && browser.pending.is_none());
            assert_eq!(browser.current_page().unwrap().address(), destination);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn javascript_url_navigation_string_creates_a_new_document_without_refetch_or_beforeunload()
     {
        let server=crate::http::referer_server::Server::start(|_|{
            let body=r##"<!doctype html><meta charset=utf-8>
                <script>
                window.oldRealm=1;
                onbeforeunload=()=>sessionStorage.unloaded="bad";
                onload=()=>setTimeout(()=>{
                    const markup=`<!doctype html><body><p>€</p><scr`+
                    `ipt>const n=navigation;
                    fetch('/check/'+[location.pathname.slice(1),location.hash.slice(1),
                        history.length,n.activation.navigationType,typeof window.oldRealm,
                        sessionStorage.unloaded||'ok',document.characterSet,
                        document.querySelector('p').textContent.codePointAt(0)].join('-'))</scr`+'ipt>';
                    location.assign('javascript:'+encodeURIComponent(JSON.stringify(markup)));
                },0);
                </script>"##;
            ("text/html".into(),String::new(),body.as_bytes().to_vec())
        }).await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800., 600.));
        browser.handle_action(UserAction::Navigate(format!("{}/start#place", server.base)));
        let path = observe_browser(&mut browser, "a script URL HTML response", |_| {
            server
                .log
                .lock()
                .unwrap()
                .iter()
                .find(|(p, _)| p.starts_with("/check/"))
                .map(|(p, _)| p.clone())
        })
        .await;
        assert_eq!(path, "/check/start-place-1-replace-undefined-ok-UTF-8-8364");
        assert_eq!(
            server
                .log
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p == "/start")
                .count(),
            1
        );
        assert_eq!(
            browser.snapshot().address,
            format!("{}/start#place", server.base)
        );
    }

    #[test]
    fn window_open_clamps_only_requested_dimensions_to_the_virtual_screen() {
        use crate::js::WindowFeatures;
        let tiny = WindowFeatures {
            left: i32::MAX,
            top: -1,
            width: -1,
            height: 1,
        };
        assert!(tiny.on_screen(None).is_none());
        let (viewport, point) = tiny.on_screen(Some((800, 80))).unwrap();
        assert_eq!(viewport, crate::layout2::Viewport::new(100., 80.));
        assert_eq!(point, (700, 0));
        let large = WindowFeatures {
            width: i32::MAX,
            height: 0,
            ..tiny
        };
        let (viewport, point) = large.on_screen(Some((1024, 700))).unwrap();
        assert_eq!(viewport, crate::layout2::Viewport::new(1024., 700.));
        assert_eq!(point, (0, 0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn window_open_features_size_the_initial_and_navigated_viewports_together() {
        use crate::http::referer_server::Server;
        for (headless, isolated) in [(true, false), (true, true), (false, false)] {
            let flags = if isolated { "noopener," } else { "" };
            let server=Server::start(move|path|{
                let script=match path {
                    "/opener"=>r#"
                        const w=open("/opened","aux","FLAGSwidth=270,screenX=+123.4,innerWIDTH=405px,innerheight=201e2,top=-10");
                        if(w) fetch("/initial/"+[w.innerWidth,w.innerHeight,w.screenX,w.screenY,w.screen.width,w.locationbar.visible].join("-"));
                        else fetch("/initial/null");
                    "#.replace("FLAGS",flags),
                    "/opened"=>r#"
                        const info=[innerWidth,innerHeight,screenLeft,screenTop,screen.width,screen.height,
                            matchMedia("(width:405px)").matches,locationbar.visible,!!opener];
                        fetch("/observed/"+info.join("-"));
                    "#.to_string(),
                    _=>String::new()
                };
                ("text/html".into(),String::new(),format!("<!doctype html><script>{script}</script>").into_bytes())
            }).await;
            let screen = CssSize::new(800., 600.);
            let mut main = BrowserController::new(Handle::current(), || {}, screen);
            main.set_new_traversables_available(true);
            main.set_popup_allowance(1);
            if headless {
                main.set_virtual_screen(screen);
            }
            main.handle_action(UserAction::Navigate(format!("{}/opener", server.base)));
            let request = observe_browser(&mut main, "window.open request", |b| {
                b.take_new_traversable()
            })
            .await;
            let mut popup = main.new_in_same_profile(|| {}, screen);
            if headless {
                popup.set_virtual_screen(screen);
            }
            match request {
                NewTraversableRequest::Auxiliary(page) => {
                    assert!(!isolated);
                    popup.adopt_auxiliary(page);
                }
                NewTraversableRequest::Navigate(request) => {
                    assert!(isolated);
                    popup.open_new_traversable(request);
                }
            }
            let (initial, loaded) = observe_browser(&mut main, "both popup geometries", |_| {
                popup.process_async_events();
                let records = server.log.lock().unwrap();
                let find = |prefix: &str| {
                    records
                        .iter()
                        .find_map(|(path, _)| path.strip_prefix(prefix).map(String::from))
                };
                Some((find("/initial/")?, find("/observed/")?))
            })
            .await;
            popup.close();
            main.close();
            let geometry = if headless {
                "405-201-123-0-800"
            } else {
                "800-600-0-0-800"
            };
            assert_eq!(
                loaded,
                format!("{geometry}-600-{headless}-false-{}", !isolated),
                "initial {initial}, headless={headless},isolated={isolated}"
            );
            assert_eq!(
                initial,
                if isolated {
                    "null".to_owned()
                } else {
                    format!("{geometry}-false")
                }
            );
        }
    }

    async fn observe_popup_result(
        server: &crate::http::referer_server::Server,
        expected: &str,
    ) -> (String, String) {
        let viewport = CssSize::new(800., 600.);
        let mut main = BrowserController::new(Handle::current(), || {}, viewport);
        main.set_new_traversables_available(true);
        main.set_popup_allowance(1);
        main.handle_action(UserAction::Navigate(format!("{}/opener", server.base)));
        let NewTraversableRequest::Auxiliary(aux) =
            observe_browser(&mut main, "popup", |browser| browser.take_new_traversable()).await
        else {
            panic!("missing auxiliary");
        };
        let mut popup = main.new_in_same_profile(|| {}, viewport);
        popup.adopt_auxiliary(aux);
        let result = observe_browser(&mut main, expected, |_| {
            popup.process_async_events();
            server
                .log
                .lock()
                .unwrap()
                .iter()
                .find(|(path, _)| path.starts_with("/observed/"))
                .map(|(path, _)| path.clone())
        })
        .await;
        let address = popup.snapshot().address;
        popup.close();
        main.close();
        (result, address)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parked_opener_navigates_the_popups_frame_with_its_own_referrer_policy() {
        // HTML #snapshotting-source-snapshot-params. The navigating
        // Window may be the default Realm, its own request policy still
        // applies when the popup owns and schedules the frame.
        for private in [false, true] {
            let server=crate::http::referer_server::Server::start(move |path|{
                let (policy,body)=match path {
                    "/opener" => (private,r#"<!doctype html><script>
                       const w=open("/popup");
                       onmessage=e=>{
                         const f=w.document.querySelector("iframe");
                         if(e.source!==f.contentWindow) return;
                         if(e.data==="inline") f.contentWindow.location.href="/target";
                         if(e.data==="done") fetch("/observed/"+f.contentWindow.location.pathname.slice(1));
                       };
                    </script>"#),
                    "/popup"=>(!private,r#"<!doctype html>
                        <iframe srcdoc="<script>onload=()=>top.opener.postMessage('inline','*');</script>"></iframe>"#),
                    "/target"=>(false,r#"<!doctype html>
                        <script>onload=()=>top.opener.postMessage('done','*');</script>"#),
                    _=>(false,""),
                };
                let fields=if policy {"Referrer-Policy: no-referrer\r\n"} else {""};
                ("text/html".into(),fields.into(),body.as_bytes().to_vec())
            }).await;
            let (result, address) =
                observe_popup_result(&server, "frame navigation requested by the opener").await;
            assert_eq!(result, "/observed/target");
            assert_eq!(address, format!("{}/popup", server.base));
            assert_eq!(
                server.referer("/target"),
                Some((!private).then(|| format!("{}/opener", server.base)))
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn partial_image_progress_precedes_completion_and_follows_shared_request_ownership() {
        // HTML #img-inc and #dom-img-naturalwidth. The server cannot
        // finish the response until both element consumers have seen
        // the header. One is then replaced before this load finishes.
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let image = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/slow.png", image.local_addr().unwrap());
        let (finish, release) = tokio::sync::oneshot::channel();
        let transfer = tokio::spawn(async move {
            let (mut stream, _) = image.accept().await.unwrap();
            drop(image);
            let mut buffer = [0u8; 4096];
            let mut n = 0;
            while !buffer[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                let read = stream.read(&mut buffer[n..]).await.unwrap();
                assert_ne!(read, 0);
                n += read;
            }
            let bytes = crate::img::red_png();
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: image/png\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            stream.write_all(headers.as_bytes()).await.unwrap();
            let (prefix, end) = bytes.split_at(33); // signature and complete IHDR, no IDAT
            stream.write_all(prefix).await.unwrap();
            if release.await.is_ok() {
                stream.write_all(end).await.unwrap();
            }
        });
        let server=crate::http::referer_server::Server::start(move |path|{
            let html=if path=="/root" {
                r#"<!doctype html><script>
                const first = new Image(), second = new Image();
                first.crossOrigin = second.crossOrigin = "anonymous";
                first.src = "SOURCE";
                second.srcset = "SOURCE 2x";
                let decoded=false, loaded=0;
                const done=first.decode().then(()=>decoded=true);
                const firstLoad=new Promise(resolve=>first.onload=()=>{++loaded;resolve()});
                const timer=setInterval(()=>{
                    if (!first.naturalWidth || !second.naturalWidth) return;
                    clearInterval(timer);
                    const initial=[first.naturalWidth,first.naturalHeight,second.naturalWidth,second.naturalHeight,
                        first.complete,second.complete,decoded,loaded].join("-");
                    const next=new Promise(resolve=>second.onload=resolve);
                    second.srcset="";
                    second.src="data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==";
                    next.then(()=>fetch("/partial/"+initial));
                    Promise.all([firstLoad,done,next]).then(()=>fetch("/complete/"+
                        [first.complete,first.naturalWidth,second.complete,second.naturalWidth,decoded,loaded].join("-")));
                },25);
                </script>"#.replace("SOURCE",&url)
            } else {String::new()};
            ("text/html;charset=utf-8".to_string(),String::new(),html.into_bytes())
        }).await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(640., 400.));
        browser.handle_action(UserAction::Navigate(format!("{}/root", server.base)));
        let observed = |prefix: &str| {
            server
                .log
                .lock()
                .unwrap()
                .iter()
                .find(|(p, _)| p.starts_with(prefix))
                .map(|(p, _)| p.clone())
        };
        let partial = observe_browser(&mut browser, "partial image size", |_| {
            observed("/partial/")
        })
        .await;
        assert_eq!(partial, "/partial/4-4-2-2-false-false-false-0");
        finish.send(()).unwrap();
        let complete =
            observe_browser(&mut browser, "finished image", |_| observed("/complete/")).await;
        assert_eq!(complete, "/complete/true-4-true-1-true-1");
        transfer.await.unwrap();
        browser.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn image_document_uses_the_original_url_and_response_only_for_its_own_request() {
        // HTML #read-media. The supplied bytes do not authorize a
        // different request under the newly installed CSP.
        let server = crate::http::referer_server::Server::start(|path| {
            match path {
                "/opener" => (
                    "text/html;charset=utf-8".into(),
                    String::new(),
                    br#"<!doctype html><script>
                        const w = open("/raster?a=1&copy;=2#target", "image");
                        w.onload = () => {
                            const d = w.document;
                            const img = d.images[0];
                            const result = [d.contentType, d.compatMode, img.src === w.location.href,
                                img.currentSrc === w.location.href, img.complete, img.naturalWidth,
                                d.createElement("IMG").localName];
                            const next = d.createElement("img");
                            next.onload = () => fetch("/observed/unexpected");
                            next.onerror = () => {
                                img.onerror = () => fetch("/observed/" + result.join("-"));
                                img.src = "/second";
                            };
                            next.src = "/other";
                            d.body.append(next);
                        };
                    </script>"#.to_vec(),
                ),
                "/raster?a=1&copy;=2" => (
                    "image/png".into(),
                    "Content-Security-Policy: img-src 'none'\r\n".into(),
                    crate::img::red_png(),
                ),
                _ => ("text/plain".into(), String::new(), Vec::new()),
            }
        }).await;
        let (result, url) = observe_popup_result(&server, "image document").await;
        assert_eq!(url, format!("{}/raster?a=1&copy;=2#target", server.base));
        assert_eq!(
            result,
            "/observed/image/png-CSS1Compat-true-true-true-4-img"
        );
        let log = server.log.lock().unwrap();
        assert_eq!(
            log.iter()
                .filter(|(url, _)| url.starts_with("/raster"))
                .count(),
            1,
            "{log:?}"
        );
        assert!(
            !log.iter()
                .any(|(url, _)| matches!(url.as_str(), "/other" | "/second"))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn popup_text_documents_remain_reachable_and_never_interpret_markup() {
        // HTML #read-text, DOM #concept-document-type. Text that looks
        // like markup must not even start speculative resource requests.
        for mime in [
            "text/plain",
            "text/javascript",
            "application/demo+json",
            "text/css",
            "text/vtt",
        ] {
            let server = crate::http::referer_server::Server::start(move |path| {
                let (content_type, body) = match path {
                    "/opener" => ("text/html", r#"<!doctype html><script>
                        const w = open("/text", "source");
                        w.onload = () => {
                            const d = w.document;
                            let cdata;
                            try { d.createCDATASection("a") } catch(e) { cdata = e.name; }
                            fetch("/observed/" + [
                                w.name, w.closed, d.contentType, d.compatMode, d.doctype === null,
                                d.body.children.length, d.body.firstChild.localName,
                                d.body.textContent.startsWith("\nA\n\uFFFD&copy;</pre>"),
                                d.body.textContent.endsWith("</script" + ">"),
                                d.baseURI === w.location.href,
                                d.createElement("DIV").localName, d.createAttribute("Aa").name, cdata
                            ].join("-"));
                        };
                    </script>"#),
                    "/text" => (mime, concat!("\nA\r\n\0&copy;</pre><base href=/trap/>",
                        "<meta http-equiv=refresh content='0;url=next'>",
                        "<link rel=stylesheet href=sheet><img src=photo><script src=script></script>")),
                    _ => ("text/plain", ""),
                };
                (
                    format!("{content_type};charset=utf-8"),
                    "Cross-Origin-Opener-Policy: same-origin\r\n".into(),
                    body.as_bytes().to_vec(),
                )
            }).await;
            let (result, url) = observe_popup_result(&server, mime).await;
            assert_eq!(
                result,
                format!(
                    "/observed/source-false-{mime}-CSS1Compat-true-1-pre-true-true-true-div-aa-NotSupportedError"
                )
            );
            assert_eq!(url, format!("{}/text", server.base));
            let log = server.log.lock().unwrap();
            assert!(
                log.iter()
                    .all(|(path, _)| matches!(path.as_str(), "/opener" | "/text")
                        || path.starts_with("/observed/")),
                "{log:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_origin_opener_policy_blocked_popup_disconnects_without_running_response() {
        let server = crate::http::referer_server::Server::start(|path| {
            let (html, fields) = match path {
                "/opener" => (r#"<!doctype html><iframe src="/frame" sandbox="allow-popups allow-scripts allow-same-origin"></iframe>"#, ""),
                "/frame" => (r#"<!doctype html><script>
                    const w=open("/blocked");
                    const timer=setInterval(()=>{
                        if(w && w.closed){
                            clearInterval(timer);
                            fetch("/observed/closed");
                        }
                    },25);
                </script>"#, ""),
                "/blocked" => (r#"<!doctype html><script>fetch("/observed/executed")</script>"#, "Cross-Origin-Opener-Policy: same-origin\r\n"),
                _ => ("", ""),
            };
            ("text/html;charset=utf-8".into(), fields.into(), html.as_bytes().to_vec())
        }).await;
        let (result, url) = observe_popup_result(&server, "blocked popup").await;
        assert_eq!(result, "/observed/closed");
        assert!(server.referer("/blocked").is_some());
        assert_eq!(url, format!("{}/blocked", server.base));
        assert!(server.referer("/observed/executed").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_origin_opener_policy_disowns_new_targets_in_an_embedded_origin() {
        // HTML #the-rules-for-choosing-a-navigable. For each API a
        // cross-origin child under COOP same-origin gets _blank and
        // noopener, even with a non-keyword name and explicit rel=opener.
        let child = crate::http::referer_server::Server::start(|path| {
            let html = match path {
                "/link" => {
                    r#"<!doctype html><a id=a href="/result" target="child" rel="opener"></a>
                    <script>document.getElementById("a").click()</script>"#
                }
                "/form" => {
                    r#"<!doctype html><form action="/result" target="child" rel="opener"></form>
                    <script>document.forms[0].requestSubmit()</script>"#
                }
                _ => {
                    r#"<!doctype html><script>
                    const target = open("/result","child");
                    fetch("/observed/" + (target === null));
                </script>"#
                }
            };
            (
                "text/html;charset=utf-8".into(),
                String::new(),
                html.as_bytes().to_vec(),
            )
        })
        .await;
        let origin = child.base.clone();
        let main = crate::http::referer_server::Server::start(move |path| {
            let html = format!(r#"<!doctype html><iframe src="{origin}{path}"></iframe>"#);
            (
                "text/html;charset=utf-8".into(),
                "Cross-Origin-Opener-Policy: same-origin\r\n".into(),
                html.into_bytes(),
            )
        })
        .await;
        for path in ["open", "link", "form"] {
            let mut browser =
                BrowserController::new(Handle::current(), || {}, CssSize::new(800., 600.));
            browser.set_new_traversables_available(true);
            browser.set_popup_allowance(1);
            browser.handle_action(UserAction::Navigate(format!("{}/{path}", main.base)));
            let NewTraversableRequest::Navigate(request) =
                observe_browser(&mut browser, path, |b| b.take_new_traversable()).await
            else {
                panic!("unexpected opener via {path}");
            };
            assert!(request.noopener && request.name.is_empty(), "{path}");
            assert!(
                request.url.starts_with(&format!("{}/result", child.base)),
                "{path}"
            );
            if path == "open" {
                observe_browser(&mut browser, "null return", |_| {
                    child
                        .log
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|(value, _)| value == "/observed/true")
                        .then_some(())
                })
                .await;
            }
            browser.close();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn coop_access_reports_property_direction_and_protects_nested_frames() {
        use crate::http::{referer_server::Server, reporting::receive_test_report};
        use tokio::net::TcpListener;
        for cross in [false, true] {
            let collector = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target = format!("http://{}/reports", collector.local_addr().unwrap());
            let collect = tokio::spawn(async move {
                let mut reports = Vec::new();
                loop {
                    let wait = if reports.is_empty() { 6_000 } else { 350 };
                    let Ok((head, body)) = tokio::time::timeout(
                        std::time::Duration::from_millis(wait),
                        receive_test_report(&collector, "204 No Content"),
                    )
                    .await
                    else {
                        break;
                    };
                    if head.starts_with("post ") {
                        let batch: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
                        reports.extend(batch);
                    }
                }
                reports
            });
            let other = Server::start(|_| {
                (
                    "text/html".to_owned(),
                    String::new(),
                    br#"<!doctype html><script>opener?.postMessage("ready","*")</script>"#.to_vec(),
                )
            })
            .await;
            let other_url = other.base.clone();
            let popup = if cross {
                format!("{other_url}/private#hidden")
            } else {
                "/first#private".to_owned()
            };
            let server=Server::start(move|path|{
                let(fields,markup)=match path{
                  "/opener"=>(format!("Cross-Origin-Opener-Policy-Report-Only: same-origin;report-to=\"sink\"\r\nReporting-Endpoints: sink=\"{target}\"\r\n"),
                     r#"<!doctype html><script>
                         const peer=open("POPUP","aux");
                         let count=0;
                         const watch=new ReportingObserver(batch=>count+=batch.length,{types:["coop"]});
                         watch.observe();
                         onmessage=e=>{
                             if(e.data!=="ready")return;
                             try{
                                 Object.getOwnPropertyDescriptor(peer, "closed");
                                 peer.blur();
                                 if(!CROSS){
                                    peer.metadata=22;
                                    void peer.frames[0].closed;
                                    if(peer.metadata!==22)throw Error("ordinary forwarding");
                                 }
                                 setTimeout(()=>fetch("/observed/"+(count+watch.takeRecords().length)),50);
                             }catch(err){fetch("/observed/"+err.name);}
                         };
                     </script>"#.replace("POPUP",&popup).replace("CROSS",if cross{"true"}else{"false"})),
                  "/first"=>(String::new(),format!(r#"<!doctype html><iframe src="{other_url}/embedded"></iframe><script>onload=()=>opener.postMessage("ready","*")</script>"#)),
                  _=>(String::new(),String::new()),
                };
                ("text/html".into(),fields,markup.into_bytes())
            }).await;
            let (result, _) = observe_popup_result(&server, "COOP access").await;
            assert_eq!(result, "/observed/0", "cross={cross}");
            let reports = collect.await.unwrap();
            let report = |property: &str| {
                reports
                    .iter()
                    .find(|r| r["body"]["property"] == property)
                    .unwrap_or_else(|| panic!("cross={cross} missing {property}, got {reports:?}"))
            };
            let blur = report("blur");
            assert_eq!(blur["url"], format!("{}/opener", server.base));
            assert_eq!(
                blur["body"]["sourceFile"],
                format!("{}/opener", server.base),
                "{blur}"
            );
            assert!(
                blur["body"]["lineNumber"].as_u64().is_some_and(|n| n > 0),
                "{blur}"
            );
            assert_eq!(blur["body"]["effectivePolicy"], "same-origin");
            let address = if cross {
                format!("{}/private", other.base)
            } else {
                format!("{}/first", server.base)
            };
            assert_eq!(blur["body"]["openedWindowInitialURL"], address);
            if cross {
                assert!(blur["body"]["openedWindowURL"].is_null());
            } else {
                assert_eq!(blur["body"]["openedWindowURL"], address);
                report("frames");
                report("0");
            }
            let incoming = report("postMessage");
            assert!(incoming["body"].get("sourceFile").is_none());
            assert!(
                reports
                    .iter()
                    .all(|r| r["body"]["property"] != "closed"
                        && r["body"]["property"] != "metadata"),
                "{reports:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn coop_report_only_popup_keeps_its_opener_and_uploads_the_switch_report() {
        let server=crate::http::referer_server::Server::start(|path|{
            let(fields,html)=match path{
                "/opener"=>("",r#"<!doctype html><script>open("/first","child")</script>"#),
                "/first"=>("Cross-Origin-Opener-Policy-Report-Only: same-origin; report-to=\"test\"\r\nReporting-Endpoints: test=\"/sink\"\r\n",
                    r#"<!doctype html><script>fetch("/observed/"+!!opener+"-"+crossOriginIsolated)</script>"#),
                _=>("",""),
            };
            ("text/html;charset=utf-8".into(),fields.into(),html.as_bytes().to_vec())
        }).await;
        let (result, _) = observe_popup_result(&server, "COOP report-only").await;
        assert_eq!(result, "/observed/true-false");
        server.wait_for(&["/sink"]).await;
        assert_eq!(
            server
                .log
                .lock()
                .unwrap()
                .iter()
                .filter(|(path, _)| path == "/sink")
                .count(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_origin_opener_policy_selects_the_popup_group_before_running_script() {
        // HTML #check-if-popup-coop-values-require-a-browsing-context-group-switch.
        // A group switch must take place before even the first parser
        // script. Origin isolation here is logical, without the capability.
        for (active, response, expected) in [
            ("", "same-origin", "true-undefined-false-false-undefined"),
            (
                "same-origin",
                "same-origin",
                "false-number-false-false-undefined",
            ),
            (
                "same-origin-allow-popups",
                "",
                "false-number-false-false-undefined",
            ),
            (
                "noopener-allow-popups",
                "noopener-allow-popups",
                "true-undefined-false-false-undefined",
            ),
            ("", "isolated", "true-undefined-true-false-undefined"),
        ] {
            let server = crate::http::referer_server::Server::start(move |path| {
                let (policy,html)=match path {
                    "/opener" => (active, r#"<!doctype html><script>
                        const w=open("/first","child");
                        w.marker=1;
                    </script>"#),
                    "/first" => (response,r#"<!doctype html><script>
                        fetch("/observed/"+[opener===null,typeof marker,originAgentCluster,
                            crossOriginIsolated,typeof SharedArrayBuffer].join("-"));
                    </script>"#),
                    _ => ("",""),
                };
                let fields=match policy {
                    ""=>String::new(),
                    "isolated"=>"Cross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Embedder-Policy: require-corp\r\n".into(),
                    _=>format!("Cross-Origin-Opener-Policy: {policy}\r\n"),
                };
                ("text/html;charset=utf-8".into(),fields,html.as_bytes().to_vec())
            }).await;
            let (result, _) = observe_popup_result(&server, "opener policy").await;
            assert_eq!(
                result,
                format!("/observed/{expected}"),
                "from {active} to {response}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn initial_popup_window_survives_only_the_first_same_origin_response() {
        // HTML #initialise-the-document-object and #destroy-a-document.
        // Both the Window listener and a global property survive once.
        // The initial Document and its descendants can still be inspected.
        let server = crate::http::referer_server::Server::start(|path| {
            let html = match path {
                "/opener" => r#"<!doctype html><body><script>
                    const w = open("/first");
                    const initial = w.document, h = w.history, l = w.location;
                    const registry = w.customElements;
                    const input = initial.createElement("input");
                    input.value = "old";
                    initial.body.append(input);
                    w.marker = 42;
                    const trace = [];
                    w.addEventListener("load", () => {
                        try {
                            trace.push(w.marker, w.document !== initial, initial.defaultView === null,
                                initial.body.firstChild === input, input.ownerDocument === initial,
                                input.value, w.history !== h, w.location === l, w.customElements !== registry,
                                w.document.URL.endsWith("/first"), w.history.length, w.document.readyState);
                            w.location = "/second";
                        } catch (e) { fetch("/observed/error-" + e.name); }
                    });
                    window.next = value => {
                        trace.push(value);
                        fetch("/observed/" + trace.join("-"));
                    };
                </script>"#,
                "/first" => "<!doctype html><body>first",
                "/second" => "<!doctype html><script>opener.next(typeof marker)</script>",
                _ => "",
            };
            ("text/html;charset=utf-8".into(), String::new(), html.as_bytes().to_vec())
        }).await;
        let (result, _) = observe_popup_result(&server, "second popup document").await;
        assert_eq!(
            result,
            "/observed/42-true-true-true-true-old-true-true-true-true-1-complete-undefined"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn initial_popup_window_sandbox_response_uses_a_new_global() {
        // HTML #initialise-the-document-object. Matching URLs are
        // insufficient when the active origin is made opaque by CSP.
        let server = crate::http::referer_server::Server::start(|path| {
            let (options, html) = match path {
                "/opener" => (
                    "",
                    r#"<!doctype html><script>
                    const w = open("/other");
                    w.marker = true;
                    let loaded = false;
                    w.addEventListener("load", () => loaded = true);
                    onmessage = e => fetch("/observed/" +
                        [loaded, e.source === w, e.origin, e.data].join("-"));
                </script>"#,
                ),
                "/other" => (
                    "Content-Security-Policy: sandbox allow-scripts\r\n",
                    r#"<!doctype html><script>
                       onload = () => opener.postMessage(typeof marker, "*");
                    </script>"#,
                ),
                _ => ("", ""),
            };
            (
                "text/html;charset=utf-8".into(),
                options.into(),
                html.as_bytes().to_vec(),
            )
        })
        .await;
        let (result, _) = observe_popup_result(&server, "opaque origin").await;
        assert_eq!(result, "/observed/false-true-null-undefined");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn about_blank_popup_navigation_inherits_the_initiators_base_and_origin() {
        // HTML #navigate, #determining-the-origin, #document-base-url.
        // The popup's opener and the Window initiating the subsequent
        // navigation are distinct. This crosses the frontend boundary.
        let server = crate::http::referer_server::Server::start(|path| {
            let html = match path {
                "/opener" => {
                    r#"<!doctype html><body><script>
                    window.popup = window.open();
                    const old = popup.document;
                    let unloaded = false;
                    popup.onunload = () => { unloaded = true; };
                    const frame = document.createElement("iframe");
                    frame.srcdoc = '<base href="/initiator/"><script>' +
                        'top.popup.location.href="about:blank?next#part"<\/script>';
                    document.body.append(frame);
                    const check = setInterval(() => {
                        if (!unloaded || popup.document === old) return;
                        clearInterval(check);
                        const d = popup.document;
                        fetch("/observed/" + [d.URL === "about:blank?next#part",
                            d.baseURI === location.origin + "/initiator/",
                            popup.origin === origin,
                            popup.opener === window,
                            d.defaultView === popup,
                            popup.history.length].join("-"));
                    }, 25);
                </script>"#
                }
                _ => "",
            };
            (
                "text/html;charset=utf-8".into(),
                String::new(),
                html.as_bytes().to_vec(),
            )
        })
        .await;
        let (result, address) = observe_popup_result(&server, "about:blank navigation").await;
        assert_eq!(result, "/observed/true-true-true-true-true-1");
        assert_eq!(address, "about:blank?next#part");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn iframe_removal_via_creator_releases_only_the_adopting_documents_delay() {
        // HTML #potentially-delays-the-load-event and #destroy-a-child-navigable.
        let server = crate::http::referer_server::Server::start(|path| {
            let body = match path {
                "/opener" => {
                    r#"<!doctype html><body><script>
                    const other = open();
                    const removed = other.document.createElement("iframe");
                    removed.src = "/removed";
                    document.body.append(removed);
                    const kept = document.createElement("iframe");
                    kept.src = "/kept";
                    let loaded = false;
                    kept.onload = () => loaded = true;
                    document.body.append(kept);
                    onload = () => fetch("/observed/" + loaded);
                    removed.remove();
                </script>"#
                }
                _ => "<!doctype html><p>child</p>",
            };
            (
                "text/html;charset=utf-8".into(),
                String::new(),
                body.as_bytes().to_vec(),
            )
        })
        .await;
        let (result, _) =
            observe_popup_result(&server, "load after removing a foreign iframe").await;
        assert_eq!(result, "/observed/true");
        let log = server.log.lock().unwrap();
        assert!(log.iter().any(|(path, _)| path == "/kept"));
        assert!(!log.iter().any(|(path, _)| path == "/removed"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn popup_document_write_defers_execution_until_the_stream_closes() {
        // HTML #document-open-steps, #execute-the-script-element, #the-end.
        // The auxiliary is opened and written before its frontend exists.
        let server = crate::http::referer_server::Server::start_async(|path| async move {
            let body = match path.as_str() {
                "/opener" => r#"<!doctype html><script>
                    const log=[];
                    window.report=(kind,stage,script)=>{
                        log.push(kind,stage,script.id);
                        if(kind==="blocking") setTimeout(()=>{
                            log.push("close");
                            w.document.close();
                        },0);
                        else fetch("/observed/"+log.join("-"));
                    };
                    const w=window.open("/superseded");
                    w.document.open();
                    w.document.write('<!doctype html><script id="d" defer src="/defer.js"><\/script>'+
                        '<script id="b" src="/blocking.js"><\/script>');
                </script>"#,
                "/defer.js" => r#"opener.report("deferred",document.readyState,document.currentScript)"#,
                "/blocking.js" => {
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    r#"opener.report("blocking",document.readyState,document.currentScript)"#
                }
                _ => "",
            };
            let mime = if path.ends_with(".js") {
                "text/javascript"
            } else {
                "text/html;charset=utf-8"
            };
            (mime.into(), String::new(), body.as_bytes().to_vec())
        }).await;
        let (observed, _) = observe_popup_result(&server, "deferred script after close").await;
        assert_eq!(
            observed,
            "/observed/blocking-loading-b-close-deferred-interactive-d"
        );
        assert!(
            !server
                .log
                .lock()
                .unwrap()
                .iter()
                .any(|(path, _)| path == "/superseded")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn noopener_windows_share_the_profile_but_not_session_storage_or_agent_keys() {
        // HTML #broadcasting-to-other-browsing-contexts and Storage
        // #storage-sheds. The default headless profile is memory-only.
        let server = crate::http::referer_server::Server::start(|path| {
            let (header, body) = match path {
                "/send" => (
                    "?0",
                    r#"<!doctype html><script>
                    localStorage.shared="shared";
                    sessionStorage.private="private";
                    const channel=new BroadcastChannel("profile");
                    channel.onmessage=e=>fetch("/observed/"+e.data.join("-"));
                    open("/reply","_blank","noopener");
                </script>"#,
                ),
                "/reply" => (
                    "?1",
                    r#"<!doctype html><script>
                    new BroadcastChannel("profile").postMessage([
                        opener===null,originAgentCluster,localStorage.shared,
                        sessionStorage.getItem("private")===null
                    ]);
                </script>"#,
                ),
                _ => ("?0", "<!doctype html>"),
            };
            (
                "text/html".into(),
                format!("Origin-Agent-Cluster: {header}\r\n"),
                body.as_bytes().to_vec(),
            )
        })
        .await;
        let viewport = CssSize::new(800., 600.);
        let mut main = BrowserController::new(Handle::current(), || {}, viewport);
        main.set_new_traversables_available(true);
        main.set_popup_allowance(1);
        main.handle_action(UserAction::Navigate(format!("{}/send", server.base)));
        let NewTraversableRequest::Navigate(request) =
            observe_browser(&mut main, "noopener popup", |browser| {
                browser.take_new_traversable()
            })
            .await
        else {
            panic!("unexpected auxiliary window");
        };
        let mut popup = main.new_in_same_profile(|| {}, viewport);
        assert_ne!(popup.storage_shed, main.storage_shed);
        popup.open_new_traversable(request);
        let observed = observe_browser(&mut main, "profile message", |_| {
            popup.process_async_events();
            server
                .log
                .lock()
                .unwrap()
                .iter()
                .find(|(path, _)| path.starts_with("/observed/"))
                .map(|(path, _)| path.clone())
        })
        .await;
        assert_eq!(observed, "/observed/true-true-shared-true");
        popup.close();
        main.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn origin_agent_cluster_persists_across_inert_streamed_and_live_navigations() {
        // HTML #historical-agent-cluster-key-map. Even a first document
        // that never creates a JS Realm selects the key for this origin.
        let server = crate::http::referer_server::Server::start(|path| {
            let header = match path {
                "/plain" | "/on" => "?1;tag=\"first\"",
                _ => "?0",
            };
            let body = if path == "/plain" {
                "<!doctype html><p>first</p>"
            } else {
                r#"<!doctype html><script>
                    fetch('/seen/'+location.pathname.slice(1)+'/'+originAgentCluster);
                </script>"#
            };
            (
                "text/html; charset=utf-8".into(),
                format!("Origin-Agent-Cluster: {header}\r\n"),
                body.as_bytes().to_vec(),
            )
        })
        .await;
        for (first, second, expected) in [
            ("plain", "off", true),
            ("on", "off", true),
            ("off", "on", false),
        ] {
            let mut browser =
                BrowserController::new(Handle::current(), || {}, CssSize::new(800., 600.));
            for page in [first, second] {
                let address = format!("{}/{page}", server.base);
                server.log.lock().unwrap().clear();
                browser.handle_action(UserAction::Navigate(address.clone()));
                let seen = observe_browser(
                    &mut browser,
                    "origin agent cluster after commit",
                    |browser| {
                        if browser.is_loading() || browser.snapshot().address != address {
                            return None;
                        }
                        if page == "plain" {
                            return Some(None);
                        }
                        server
                            .log
                            .lock()
                            .unwrap()
                            .iter()
                            .find(|(path, _)| path.starts_with("/seen/"))
                            .map(|(path, _)| Some(path.clone()))
                    },
                )
                .await;
                if page != "plain" {
                    assert_eq!(
                        seen.unwrap(),
                        format!("/seen/{page}/{expected}"),
                        "{first} then {second}"
                    );
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn navigation_timing_unload_reasons_include_late_handlers_and_discarded_fetch_delivery() {
        let server = crate::http::referer_server::Server::start(|path| {
            let body = match path {
                "/first" => {
                    r#"<!doctype html><iframe src="/child" id="child"></iframe>
                    <script>
                    onload=()=>setTimeout(()=>{
                        const n=performance.getEntriesByType('navigation')[0];
                        if(n.type!=='back_forward'){
                            onpagehide=()=>{
                                fetch('/keepalive',{keepalive:true});
                                addEventListener('unload',()=>{},{once:true});
                            };
                            location.href='/away';
                            return;
                        }
                        const report=n.notRestoredReasons;
                        const top=report.reasons.map(x=>x.reason).sort().join(',');
                        const child=report.children[0];
                        const nested=child.reasons.map(x=>x.reason).join(',');
                        fetch('/report/'+top+'/'+child.id+'/'+nested);
                    },0);
                    </script>"#
                }
                "/child" => {
                    r#"<!doctype html><script>
                    onpagehide=()=>addEventListener('unload',()=>{},{once:true});
                    </script>"#
                }
                "/away" => {
                    r#"<!doctype html><script>onload=()=>setTimeout(()=>history.back(),0)</script>"#
                }
                _ => "ok",
            };
            ("text/html".into(), String::new(), body.as_bytes().to_vec())
        })
        .await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800., 600.));
        browser.handle_action(UserAction::Navigate(format!("{}/first", server.base)));
        let report = observe_browser(&mut browser, "final not restored reasons", |_| {
            let log = server.log.lock().unwrap();
            if !log.iter().any(|(path, _)| path == "/keepalive") {
                return None;
            }
            log.iter()
                .find(|(path, _)| path.starts_with("/report/"))
                .map(|(path, _)| path.clone())
        })
        .await;
        assert_eq!(
            report,
            "/report/fetch,unload-listener/child/unload-listener"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn navigation_api_cross_document_round_trip_restores_identity_and_serialized_state() {
        let server=crate::http::referer_server::Server::start(|path|{
            let body=match path {
                "/first"=>r##"<!doctype html><iframe src="/same" name="visible"></iframe>
                    <iframe sandbox="allow-scripts" src="/opaque" id="hidden"></iframe>
                    <script>
                    const check=(ok,m)=>{if(!ok)throw Error(m)};
                    const send=s=>fetch('/observed/'+s,{keepalive:true});
                    onload=()=>setTimeout(async()=>{
                        try {
                            const nav=navigation,entry=nav.currentEntry;
                            if(!location.hash){
                                history.replaceState({n:12},'','/first');
                                nav.updateCurrentEntry({state:'initial'});
                                history.pushState({n:21},'','#fragment');
                                history.state.n=999;
                                nav.updateCurrentEntry({state:'fragment'});
                                sessionStorage.firstKey=nav.currentEntry.key;
                                sessionStorage.firstId=nav.currentEntry.id;
                                onpageswap=e=>{
                                    const a=e.activation;
                                    send(a && e.isTrusted && a.navigationType==='push' &&
                                        a.from===nav.currentEntry && a.entry.getState()==='second' ?
                                        'swap':'error-swap');
                                };
                                nav.navigate('/second',{state:'second'});
                                return;
                            }
                            check(history.state.n===21 && entry.getState()==='fragment','fragment-state');
                            check(entry.key===sessionStorage.firstKey && entry.id===sessionStorage.firstId,'fragment-identity');
                            check(nav.entries().length===3 && nav.activation.navigationType==='traverse','activation');
                            check(nav.activation.from===nav.entries()[2],'from');
                            const timing=performance.getEntriesByType('navigation')[0];
                            const reasons=timing.notRestoredReasons;
                            check(timing.type==='back_forward' && reasons instanceof NotRestoredReasons,'timing');
                            check(reasons.children.length===2 && Object.isFrozen(reasons.children) &&
                                reasons.reasons.some(r=>r instanceof NotRestoredReasonDetails && r.reason==='masked'),
                                'details');
                            check(reasons.children[0].name==='visible' && reasons.children[0].url.endsWith('/same'),'child');
                            const redacted=reasons.children[1].toJSON();
                            check(redacted.id==='hidden' && redacted.url===null && redacted.reasons===null &&
                                redacted.children===null,'redaction');
                            const initial=await nav.back().finished;
                            check(initial.index===0 && initial.getState()==='initial' && history.state.n===12,'same-document-back');
                            check((await nav.forward().finished)===entry && history.state.n===21,'same-document-forward');
                            await send('pass');
                        } catch(e){await send('error-'+encodeURIComponent(e.message));}
                    },0);
                    </script>"##,
                "/opaque"=>r#"<!doctype html><script>
                    addEventListener('unload',()=>{},{once:true});
                    </script>"#,
                "/second"=>r#"<!doctype html><script>
                    const nav=navigation,entry=nav.currentEntry,from=nav.activation.from;
                    const reloading=nav.activation.navigationType==='reload';
                    onload=()=>setTimeout(()=>{
                        try{
                            if(entry.index!==2||history.length!==3||!nav.canGoBack)throw Error('length');
                            if(!reloading){
                                if(entry.getState()!=='second'||from!==nav.entries()[1]||from.sameDocument||
                                    from.getState()!=='fragment')throw Error('push');
                                sessionStorage.secondKey=entry.key;
                                sessionStorage.secondId=entry.id;
                                nav.reload({state:'reloaded'});
                            }else{
                                if(entry.getState()!=='reloaded'||entry!==from||entry.key!==sessionStorage.secondKey||
                                    entry.id!==sessionStorage.secondId)throw Error('reload');
                                nav.back();
                            }
                        }catch(e){fetch('/observed/error-'+encodeURIComponent(e.message));}
                    },0);</script>"#,
                _=>"<!doctype html><body></body>",
            };
            ("text/html".into(),String::new(),body.as_bytes().to_vec())
        }).await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800., 600.));
        browser.handle_action(UserAction::Navigate(format!("{}/first", server.base)));
        let expected = format!("{}/first#fragment", server.base);
        let result = observe_browser(&mut browser, "navigation API round trip", |browser| {
            let log = server.log.lock().unwrap();
            let seen = |name: &str| log.iter().any(|(s, _)| s == name);
            if let Some((error, _)) = log.iter().find(|(s, _)| s.starts_with("/observed/error-")) {
                return Some(error.clone());
            }
            // The page's fetch and its frontend update travel on different
            // queues. Observe both sides of the round trip before inspecting
            // the joint history, regardless of which queue wakes us first.
            (seen("/observed/swap")
                && seen("/observed/pass")
                && browser.snapshot().address == expected)
                .then(|| String::from("ok"))
        })
        .await;
        assert_eq!(result, "ok", "{:?}", server.log.lock().unwrap());
        assert_eq!(
            browser.snapshot().address,
            format!("{}/first#fragment", server.base)
        );
        assert_eq!((browser.back.len(), browser.forward.len()), (1, 1));
    }

    #[tokio::test]
    async fn initial_script_uses_latest_native_viewport_and_later_resize_still_fires() {
        // CSSOM View #dom-window-innerwidth and #resizing-viewports. The
        // Document gets its initial geometry at setup, not when navigation
        // first started fetching. A subsequent real resize stays observable.
        let (release_style, style_ready) = tokio::sync::watch::channel(false);
        let (release_script, script_ready) = tokio::sync::watch::channel(false);
        let server = crate::http::referer_server::Server::start_async(move |path| {
            let mut style_ready = style_ready.clone();
            let mut script_ready = script_ready.clone();
            async move {
                let (mime, body) = match path.as_str() {
                    "/page" => (
                        "text/html",
                        r#"<!doctype html><link rel=stylesheet href="/style.css">
                        <div id=box></div><script>
                          const trace = [];
                          const box = document.getElementById('box');
                          const query = matchMedia('(min-width: 1100px)');
                          function report(stage) {
                            const r = box.getBoundingClientRect();
                            trace.push([stage, innerWidth, innerHeight, devicePixelRatio,
                                        query.matches, r.width, r.height].join(':'));
                            fetch('/observed/' + trace.join('~'));
                          }
                          report('initial');
                          addEventListener('resize', () => report('resize'));
                          addEventListener('DOMContentLoaded', () => report('ready'));
                          const channel = new MessageChannel();
                          channel.port1.onmessage = () => report('message');
                          channel.port2.postMessage(null);
                        </script><script defer src="/later.js"></script>"#,
                    ),
                    "/style.css" => {
                        style_ready.wait_for(|ready| *ready).await.unwrap();
                        (
                            "text/css",
                            "#box{width:19px;height:13px}
                             @media (min-width:1100px) {#box{width:73px}}
                             @media (min-resolution:2dppx) {#box{height:37px}}",
                        )
                    }
                    "/later.js" => {
                        script_ready.wait_for(|ready| *ready).await.unwrap();
                        ("text/javascript", "")
                    }
                    _ => ("text/plain", ""),
                };
                (mime.into(), String::new(), body.as_bytes().to_vec())
            }
        })
        .await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(960., 614.));
        browser.handle_action(UserAction::Navigate(format!("{}/page", server.base)));
        server.wait_for(&["/style.css"]).await;
        browser.handle_action(UserAction::Resize(CssSize::new(1280., 800.)));
        browser.handle_action(UserAction::DevicePixelRatio(2.0));
        release_style.send(true).unwrap();

        let observation = |stage: &str| {
            server
                .log
                .lock()
                .unwrap()
                .iter()
                .filter_map(|(path, _)| path.strip_prefix("/observed/"))
                .find(|trace| trace.rsplit('~').next().unwrap_or("").starts_with(stage))
                .map(str::to_owned)
        };
        let first = observe_browser(&mut browser, "the first posted-message task", |b| {
            b.current_page()?.rendered_page()?;
            observation("message:")
        })
        .await;
        assert_eq!(
            first,
            "initial:1280:800:2:true:73:37~message:1280:800:2:true:73:37"
        );
        assert!(browser.page_awaiting_dom_content_loaded());
        // Another native configure while the actor is still waiting on a
        // real deferred script must reach that existing Window as a resize.
        browser.handle_action(UserAction::Resize(CssSize::new(720., 500.)));
        let resized =
            observe_browser(&mut browser, "the later resize", |_| observation("resize:")).await;
        assert_eq!(resized, format!("{first}~resize:720:500:2:false:19:37"));
        assert!(browser.page_awaiting_dom_content_loaded());
        release_script.send(true).unwrap();
        let ready =
            observe_browser(&mut browser, "DOMContentLoaded", |_| observation("ready:")).await;
        assert_eq!(ready, format!("{resized}~ready:720:500:2:false:19:37"));
    }

    #[tokio::test]
    async fn late_presenter_keeps_last_actor_paint_and_static_resize_source() {
        // Reproduce a navigation that starts before the desktop finishes
        // constructing its renderer. The actor retires while its final
        // frames are still waiting for the frontend to accept the fetch.
        let server = crate::http::referer_server::Server::start_async(|_| async {
            let document = r#"<!doctype html><style>pre{font:inherit}</style>
                <pre id=parser>Parser original</pre><pre id=timer>Timer original</pre>
                <div id=text>Text original</div>
                <script>
                  document.getElementById('parser').textContent = 'Parser replacement';
                  setTimeout(() => {
                    document.getElementById('timer').textContent = 'Timer replacement';
                    document.getElementById('text').firstChild.data = 'Text data replacement';
                  }, 25);
                </script>"#;
            (
                "text/html".into(),
                String::new(),
                document.as_bytes().to_vec(),
            )
        })
        .await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(720.0, 560.0));
        browser.handle_action(UserAction::Navigate(format!("{}/page", server.base)));
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(event) = browser.rx.pop() {
                    break event;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the navigation produced its initial rendering");
        let CoreEvent::FetchFinished {
            generation,
            result: Ok(FetchedDocument::Http(response)),
        } = event
        else {
            panic!("expected the initial HTTP rendering");
        };
        let commands = &response
            .live
            .as_ref()
            .expect("the initial frame has a live timer")
            .handle
            .cmds;
        tokio::time::timeout(std::time::Duration::from_secs(10), commands.closed())
            .await
            .expect("the actor finished before the frontend attached");

        let viewport = CssSize::new(960.0, 600.0);
        browser.handle_action(UserAction::Resize(viewport));
        assert!(browser.finish_fetch(generation, Ok(FetchedDocument::Http(response))));
        observe_browser(&mut browser, "the actor's final presentation", |browser| {
            (!browser.page_is_live() && browser.page_render_is_final()).then_some(())
        })
        .await;

        let assert_painted = |rendered: &crate::http::RenderedPage| {
            let scene = crate::render::chromeless_scene(
                &rendered.layout.paint,
                viewport,
                CssPoint::default(),
            );
            let text: String = scene
                .primitives
                .iter()
                .filter_map(|primitive| match primitive {
                    crate::render::DisplayCommand::GlyphRun { shaped, .. } => {
                        Some(shaped.text.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                text,
                "Parser replacementTimer replacementText data replacement"
            );
        };
        let page = browser.current_page().unwrap();
        assert_painted(page.rendered_page().unwrap());
        let FetchedDocument::Http(response) = &page.document else {
            unreachable!("the fixture committed an HTTP document");
        };
        // Desktop static resize uses the settled source the actor sent with
        // its final frame, so the original server text cannot reappear.
        let resized = http::render_html_for_environment(
            response,
            crate::layout2::Viewport::new(viewport.width, viewport.height),
            1.0,
            None,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(resized.viewport.width, viewport.width);
        assert_painted(&resized);
    }

    fn native_page_click(
        browser: &mut BrowserController,
        viewport: CssSize,
        node: usize,
        position: CssPoint,
    ) {
        let render = browser.current_page().unwrap().rendered_page().unwrap();
        let scene = crate::render::chromeless_scene(
            &render.layout.paint,
            viewport,
            browser.interaction().scroll,
        );
        assert_eq!(scene.page_hit_at(position).unwrap().actor, Some(node));
        browser.handle_action(UserAction::PageHover {
            actor: Some(node),
            position,
            metadata: Default::default(),
        });
        for pressed in [true, false] {
            browser.handle_action(UserAction::PagePointerButton {
                actor: Some(node),
                position,
                pressed,
                button: 0,
                metadata: Default::default(),
            });
        }
        browser.handle_action(UserAction::PageFocus { actor: Some(node) });
    }

    #[tokio::test]
    async fn parked_parser_dispatches_focus_and_edit_keys_before_later_defer() {
        // HTML #execute-the-deferred-scripts and #user-interaction-task-source.
        // The textarea is fully available while a script is still fetching.
        let (server, release) = parked_parser_fixture(
            r#"<!doctype html><title>Shell</title>
            <style>textarea{box-sizing:border-box;width:220px;height:54px}</style>
            <script defer src="/later.js"></script><textarea id="editor"></textarea>
            <script>
              const editor = document.getElementById('editor'), steps = [];
              function record(step) {
                steps.push(step + ':' + document.readyState);
                document.title = steps.join('|');
              }
              editor.addEventListener('focus', () => record('focus'));
              editor.addEventListener('click', () => record('click'));
              editor.addEventListener('keydown', event => record('key-' + event.key));
              editor.addEventListener('beforeinput', event => {
                record('before-' + event.data);
                if (event.data === 'Y') event.preventDefault();
              });
              editor.addEventListener('input', () => {
                editor.style.width = '260px';
                record('input');
              });
              document.addEventListener('DOMContentLoaded', () => record('DOMContentLoaded'));
              window.addEventListener('load', () => record('load'));
            </script>"#,
            "record('defer');",
        )
        .await;
        let viewport = CssSize::new(800.0, 600.0);
        let mut browser = BrowserController::new(Handle::current(), || {}, viewport);
        browser.handle_action(UserAction::Navigate(format!("{}/page", server.base)));
        let (node, position) = observe_browser(&mut browser, "the interactive textarea", |b| {
            let render = b.current_page()?.rendered_page()?;
            let (&node, _) = render.rich_editors.iter().next()?;
            let area = render.layout.boxes.get(&node)?;
            assert_eq!(area.width, 220.0);
            Some((
                node,
                CssPoint::new(area.left as f32 + 8.0, area.top as f32 + 8.0),
            ))
        })
        .await;
        assert!(browser.page_awaiting_dom_content_loaded());
        native_page_click(&mut browser, viewport, node, position);
        for (character, expected) in [("X", "X"), ("Y", "X")] {
            browser.handle_action(UserAction::PageEditKey {
                node: Some(node),
                input: KeyInput {
                    key: Key::Character(character.into()),
                    code: format!("Key{character}"),
                    location: 0,
                    state: KeyState::Pressed,
                    modifiers: Default::default(),
                    repeat: false,
                    composing: false,
                },
                text: Some(character.into()),
            });
            let (prevented, state) =
                observe_browser(&mut browser, "the canonical edit reply", |b| {
                    b.take_page_key_result()
                })
                .await;
            assert!(prevented, "the actor owns or cancels the editing default");
            let state = state.expect("the editing host is still focused");
            assert_eq!((state.node, state.text.as_str()), (node, expected));
        }
        assert_eq!(browser.take_page_focus(), Some(Some(node)));
        observe_browser(&mut browser, "the input listener's updated width", |b| {
            let render = b.current_page()?.rendered_page()?;
            (render.layout.boxes.get(&node)?.width == 260.0).then_some(())
        })
        .await;
        assert!(browser.page_awaiting_dom_content_loaded());

        release.send(true).unwrap();
        let title = observe_browser(&mut browser, "the document load event", |b| {
            b.page_title()
                .filter(|title| title.ends_with("load:complete"))
                .map(str::to_owned)
        })
        .await;
        assert!(!browser.page_awaiting_dom_content_loaded());
        assert_eq!(
            title,
            concat!(
                "focus:interactive|click:interactive|key-X:interactive|",
                "before-X:interactive|input:interactive|key-Y:interactive|before-Y:interactive|",
                "defer:interactive|DOMContentLoaded:interactive|load:complete",
            )
        );

        // The native editor's IME commit uses EditFormText with the
        // committed value and its UTF-16 selection. After the parser has
        // finished, both applied and canceled edits still reconcile it.
        for (data, value) in [("你", "X你"), ("Y", "X你Y")] {
            let caret = value.encode_utf16().count() as u32;
            browser.handle_action(UserAction::EditFormText {
                node,
                value: value.into(),
                edit: crate::js::TextEdit {
                    input_type: "insertText".into(),
                    data: Some(data.into()),
                    selection: Some(crate::doc::ControlSelection {
                        start: caret,
                        end: caret,
                        direction: 0,
                    }),
                    composing: false,
                },
            });
            assert!(browser.form_value_pending(node));
            let (painted, selection) =
                observe_browser(&mut browser, "the IME edit acknowledgement", |b| {
                    if b.form_value_pending(node) {
                        return None;
                    }
                    let render = b.current_page()?.rendered_page()?;
                    let &(form, field) = render.controls.get(&node)?;
                    let control = &render.forms[form].fields[field];
                    Some((control.editing_value().to_owned(), control.selection?))
                })
                .await;
            assert_eq!(painted, "X你");
            assert_eq!((selection.start, selection.end), (2, 2));
        }
    }

    #[tokio::test]
    async fn parked_parser_delivers_link_navigation_and_honors_unload_cancellation() {
        const DOCUMENT: &str = r#"<!doctype html><script defer src="/later.js"></script>
            <a href="/next">Leave current page</a>
            <script>
              addEventListener('beforeunload', e => e.preventDefault());
              addEventListener('unload', () => navigator.sendBeacon('/unloaded', 'done'));
              let clicks = 0;
              document.querySelector('a').addEventListener('click', () => {
                if (++clicks !== 2) return;
                setTimeout(() => {
                  const request = new XMLHttpRequest();
                  request.open('GET', '/hold-actor', false);
                  request.send();
                }, 0);
              });
            </script>"#;
        let (release, later) = tokio::sync::watch::channel(false);
        let (actor_held, holding_actor) = tokio::sync::watch::channel(false);
        let (release_actor, actor_release) = tokio::sync::watch::channel(false);
        let server = crate::http::referer_server::Server::start_async(move |path| {
            let mut later = later.clone();
            let actor_held = actor_held.clone();
            let mut holding_actor = holding_actor.clone();
            let mut actor_release = actor_release.clone();
            async move {
                let (mime, body) = match path.as_str() {
                    "/page" => ("text/html", DOCUMENT),
                    "/later.js" => {
                        later.wait_for(|released| *released).await.unwrap();
                        ("text/javascript", "fetch('/late-script-ran');")
                    }
                    "/next" => {
                        // Commit the replacement while the previous actor is
                        // running a task. It can service unload only afterwards.
                        holding_actor.wait_for(|held| *held).await.unwrap();
                        ("text/html", "<!doctype html><p>Replacement document</p>")
                    }
                    "/hold-actor" => {
                        actor_held.send_replace(true);
                        actor_release.wait_for(|released| *released).await.unwrap();
                        ("text/plain", "ok")
                    }
                    _ => ("text/plain", "ok"),
                };
                (mime.into(), String::new(), body.as_bytes().to_vec())
            }
        })
        .await;
        let viewport = CssSize::new(800.0, 600.0);
        let mut browser = BrowserController::new(Handle::current(), || {}, viewport);
        browser.set_unload_prompts_available(true);
        browser.handle_action(UserAction::Navigate(format!("{}/page", server.base)));
        let (node, position) = observe_browser(&mut browser, "the link in the early frame", |b| {
            let render = b.current_page()?.rendered_page()?;
            let &node = render.focus_order.first()?;
            let area = render.layout.boxes.get(&node)?;
            Some((
                node,
                CssPoint::new(area.left as f32 + 3.0, area.top as f32 + 3.0),
            ))
        })
        .await;
        assert!(browser.page_awaiting_dom_content_loaded());
        let previous_commands = browser.live_page.as_ref().unwrap().cmds.clone();
        native_page_click(&mut browser, viewport, node, position);
        observe_browser(&mut browser, "the first unload prompt", |b| {
            b.take_unload_prompt()
        })
        .await
        .answer(false);
        assert!(browser.current_page().unwrap().address().ends_with("/page"));
        assert!(server.referer("/next").is_none());

        native_page_click(&mut browser, viewport, node, position);
        observe_browser(&mut browser, "a second use of the same live link", |b| {
            b.take_unload_prompt()
        })
        .await
        .answer(true);
        observe_browser(&mut browser, "the replacement document", |b| {
            let page = b.current_page()?;
            (page.address().ends_with("/next") && page.rendered_page().is_some()).then_some(())
        })
        .await;
        assert!(!browser.page_awaiting_dom_content_loaded());
        // Let native relay work run before the old page can service commands.
        // Its output receiver must stay attached through the pending unload.
        tokio::task::yield_now().await;
        release_actor.send(true).unwrap();
        server.wait_for(&["/unloaded"]).await;
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            previous_commands.closed(),
        )
        .await
        .expect("the old actor must stop while its script response is still held");
        release.send(true).unwrap();
        assert!(server.referer("/late-script-ran").is_none());
    }

    #[tokio::test]
    async fn graceful_page_end_drains_actor_when_native_queue_is_full() {
        use crate::js::{PageCmd, PageEvt, PageHandle};
        use tokio::sync::{mpsc, oneshot};

        let viewport = CssSize::new(800.0, 600.0);
        let mut browser = BrowserController::new(Handle::current(), || {}, viewport);
        let (commands, mut actor_commands) = mpsc::channel(16);
        let (actor_events, events) = mpsc::channel(16);
        let generation = browser.document_generation;
        let epoch = browser.live_page_epoch;
        browser.attach_live_page(
            generation,
            http::LivePage {
                navigation_commit: None,
                handle: PageHandle::from_test_sender(commands),
                events,
                traversable: browser.traversable_state(),
            },
        );
        let native_event = || CoreEvent::Page {
            generation,
            epoch,
            event: PageEvt::Settled,
        };
        for _ in 0..16 {
            browser.tx.try_send(&mut Some(native_event())).unwrap();
        }
        assert!(matches!(
            browser.tx.try_send(&mut Some(native_event())),
            Err(mpsc::error::TrySendError::Full(()))
        ));

        let (saturated, waiting) = oneshot::channel();
        let actor = tokio::spawn(async move {
            // The relay has taken one frame and is waiting to forward it
            // into the full native queue. Another 16 frames fill its input.
            for _ in 0..17 {
                actor_events.send(PageEvt::Settled).await.unwrap();
            }
            saturated.send(()).unwrap();
            actor_events
                .send(PageEvt::Settled)
                .await
                .expect("outgoing actor must be able to finish its task");
            assert!(matches!(actor_commands.recv().await, Some(PageCmd::Unload)));
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("the relay must first reach the saturated native queue")
            .unwrap();
        browser.end_live_page(PageEnd::Unload);
        // The controller does not consume the full queue while the actor
        // finishes and takes Unload.
        tokio::time::timeout(std::time::Duration::from_secs(5), actor)
            .await
            .expect("unload must not wait on the native queue")
            .unwrap();
        assert!(matches!(
            browser.tx.try_send(&mut Some(native_event())),
            Err(mpsc::error::TrySendError::Full(()))
        ));
    }

    #[test]
    fn css_and_physical_coordinates_remain_separate() {
        let metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(1500, 900), ScaleFactor::new(1.5));
        assert_eq!(metrics.css, CssSize::new(1000.0, 600.0));
        assert_eq!(
            metrics.physical_to_css(300.0, 150.0),
            CssPoint::new(200.0, 100.0)
        );
        assert_eq!(ScaleFactor::new(0.0), ScaleFactor::default());
    }

    #[test]
    fn action_boundary_tracks_native_input_without_native_types() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wake_count = Arc::clone(&wakes);
        let mut browser = BrowserController::new(
            runtime.handle().clone(),
            move || {
                wake_count.fetch_add(1, Ordering::Relaxed);
            },
            CssSize::new(800.0, 600.0),
        );

        assert!(browser.handle_action(UserAction::Focus(true)).invalidated);
        assert!(
            !browser
                .handle_action(UserAction::PointerMove(CssPoint::new(12.5, 44.0)))
                .invalidated
        );
        assert_eq!(
            browser.interaction().pointer,
            Some(CssPoint::new(12.5, 44.0))
        );
        assert!(
            browser
                .handle_action(UserAction::Scroll(ScrollDelta {
                    dx: 2.0,
                    dy: 18.0,
                    unit: ScrollUnit::CssPixel,
                }))
                .invalidated
        );
        assert!(
            browser
                .handle_action(UserAction::Ime(ImeAction::Preedit {
                    text: String::from("é"),
                    cursor: Some((0, 2)),
                }))
                .invalidated
        );
        assert_eq!(
            browser.interaction().pointer,
            Some(CssPoint::new(12.5, 44.0))
        );
        assert_eq!(browser.interaction().scroll, CssPoint::new(2.0, 18.0));
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn pixel_scroll_actions_clamp_and_retain_nested_container_state() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));

        browser.handle_action(UserAction::SetViewportScroll(CssPoint::new(-8.0, 125.5)));
        browser.handle_action(UserAction::SetNestedScroll {
            actor: Some(17),
            top: 44.25,
            left: -3.0,
        });

        assert_eq!(browser.interaction().scroll, CssPoint::new(0.0, 125.5));
        assert_eq!(
            browser.interaction().nested_scroll.get(&17),
            Some(&CssPoint::new(-3.0, 44.25))
        );
    }

    #[test]
    fn repeated_page_settlement_is_redraw_neutral() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        browser.status = String::from("Page action …");

        assert!(browser.handle_page_event(crate::js::PageEvt::Settled));
        assert_eq!(browser.snapshot().status, "Ready");
        assert!(!browser.handle_page_event(crate::js::PageEvt::Settled));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn declarative_refresh_replaces_the_committed_history_entry() {
        let mut browser = BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            CssSize::new(640.0, 480.0),
        );
        let source = url::Url::parse("https://source.example/").unwrap();
        let destination = url::Url::parse("https://destination.example/").unwrap();
        browser.generation = 1;
        browser.pending = Some(PendingNavigation {
            generation: 1,
            target: Link::Http(source.clone()),
            fallback_http: false,
            intent: NavigationIntent::New,
        });
        assert!(browser.finish_fetch(
            1,
            Ok(FetchedDocument::Http(Box::new(crate::http::Response {
                internal: None,
                service_client: None,
                url: source,
                status: 200,
                status_text: String::new(),
                content_type: String::from("text/html"),
                headers: Vec::new(),
                body: b"<p>redirecting</p>".to_vec(),
                rendered: None,
                js: None,
                blobs: None,
                live: None,
                images: None,
                declarative_refresh: Some(crate::http::DeclarativeRefresh {
                    delay: std::time::Duration::ZERO,
                    url: destination.clone(),
                }),
                challenge: None,
                from_post: false,
                timing: None,
                referrer: String::new(),
                referrer_policy: None,
            })))
        ));

        browser
            .declarative_refresh_task
            .take()
            .expect("refresh timer installed")
            .await
            .unwrap();
        assert!(browser.process_async_events().invalidated);
        let pending = browser.pending.as_ref().expect("refresh starts navigation");
        assert_eq!(pending.target, Link::Http(destination));
        assert_eq!(pending.intent, NavigationIntent::Replace);
        assert!(browser.back.is_empty(), "the source is not added twice");
        browser.task.take().unwrap().abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stopped_document_ignores_queued_refresh_readiness_and_deadline() {
        let mut browser = BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            CssSize::new(640.0, 480.0),
        );
        browser.document_generation = 1;
        let destination = url::Url::parse("http://127.0.0.1:9/unexpected").unwrap();
        let ready = || crate::js::PageEvt::DeclarativeRefresh {
            due: std::time::Instant::now(),
            url: destination.clone(),
        };
        assert!(browser.handle_page_event(ready()));
        browser.stop_loading();
        assert!(!browser.handle_page_event(ready()));
        browser
            .tx
            .send(CoreEvent::DeclarativeRefresh {
                generation: 1,
                url: destination.clone(),
            })
            .await
            .unwrap();
        browser.process_async_events();
        assert!(browser.pending.is_none());
        assert!(browser.declarative_refresh_task.is_none());
    }

    fn desktop_page(
        target: &url::Url,
        policy: Option<crate::referrer_policy::ReferrerPolicy>,
    ) -> BrowserPage {
        BrowserPage {
            target: Link::Http(target.clone()),
            fallback_http: false,
            document: FetchedDocument::Http(Box::new(crate::http::Response {
                internal: None,
                service_client: None,
                url: target.clone(),
                status: 200,
                status_text: String::new(),
                content_type: String::from("text/html"),
                headers: Vec::new(),
                body: b"<p>source</p>".to_vec(),
                rendered: None,
                js: None,
                blobs: None,
                live: None,
                images: None,
                declarative_refresh: None,
                challenge: None,
                from_post: false,
                timing: None,
                referrer: String::new(),
                referrer_policy: policy,
            })),
            status: String::from("Ready"),
            rendered: None,
            rendered_revision: 1,
            static_render_invalidated: false,
            revision: 1,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blob_navigation_in_a_foreign_frame_survives_immediate_revocation() {
        // File API #blob-url-resolve, #blob-url-obtain-object and
        // Fetch #scheme-fetch. The parent is not the URL's creator.
        let child = crate::http::referer_server::Server::start(|_| {
            let html = r##"<!doctype html><script>
                const markup = '<script>parent.postMessage([origin,isSecureContext,location.hash],"*")<\/script>';
                const u = URL.createObjectURL(new Blob([markup],{type:"text/html"}));
                location.href = u+"#selected";
                URL.revokeObjectURL(u);
            </script>"##;
            ("text/html;charset=utf-8".into(), String::new(), html.as_bytes().to_vec())
        }).await;
        let origin = child.base.clone();
        let parent = crate::http::referer_server::Server::start(move |path| {
            let html = if path == "/main" {
                format!(
                    r##"<!doctype html><body><script>
                    const f = document.createElement("iframe");
                    window.onmessage = e => fetch("/observed/" +
                        [e.source === f.contentWindow, e.origin === "{origin}",
                         e.data[0] === e.origin, e.data[1], e.data[2] === "#selected",
                         f.contentDocument === null].join("-"));
                    f.src = "{origin}/creator";
                    document.body.append(f);
                </script>"##
                )
            } else {
                String::new()
            };
            (
                "text/html;charset=utf-8".into(),
                String::new(),
                html.into_bytes(),
            )
        })
        .await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800., 600.));
        browser.handle_action(UserAction::Navigate(format!("{}/main", parent.base)));
        let result = observe_browser(&mut browser, "frame's blob document", |_| {
            parent
                .log
                .lock()
                .unwrap()
                .iter()
                .find(|(path, _)| path.starts_with("/observed/"))
                .map(|(path, _)| path.clone())
        })
        .await;
        assert_eq!(result, "/observed/true-true-true-true-true-true");
        browser.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reporting_observer_worker_inheritance_reports_to_the_owner() {
        // HTML #check-a-global-object's-embedder-policy. Enforcing
        // and report-only dispositions are independent.
        for enforce in [false, true] {
            let page=crate::http::referer_server::Server::start(move |path| {
                let (mime, headers, body)=match path {
                    "/root" => ("text/html", if enforce {
                        "Cross-Origin-Embedder-Policy: require-corp\r\n"
                    } else {
                        "Cross-Origin-Embedder-Policy-Report-Only: require-corp\r\n"
                    },r#"<!doctype html><script>
                        let report, outcome;
                        function publish() {
                            if(report && outcome) fetch("/observed/"+[report.type, report.body.type.replace(" ","-"),
                                report.body.blockedURL===location.origin+"/child.js",report.body.disposition,outcome].join("-"));
                        }
                        new ReportingObserver(([first])=>{report=first;publish()}).observe();
                        const worker=new Worker("/child.js#fragment");
                        worker.onmessage=()=>{outcome="started";publish()};
                        worker.onerror=e=>{e.preventDefault();outcome="blocked";publish()};
                    </script>"#),
                    "/child.js" => ("text/javascript","","postMessage(1)"),
                    _ => ("text/plain","",""),
                };
                (format!("{mime};charset=utf-8"),headers.to_string(),body.as_bytes().to_vec())
            }).await;
            let mut browser =
                BrowserController::new(Handle::current(), || {}, CssSize::new(640., 400.));
            browser.handle_action(UserAction::Navigate(format!("{}/root", page.base)));
            let result = observe_browser(&mut browser, "worker COEP report", |_| {
                page.log
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(p, _)| p.starts_with("/observed/"))
                    .map(|(p, _)| p.clone())
            })
            .await;
            let expected = if enforce {
                "enforce-blocked"
            } else {
                "reporting-started"
            };
            assert_eq!(
                result,
                format!("/observed/coep-worker-initialization-true-{expected}")
            );
            browser.close();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reporting_observer_reports_missing_corp_but_not_explicit_denials() {
        // Fetch #cross-origin-resource-policy-check. A missing header
        // yields report-only first, enforcement second. An explicit CORP
        // denial is independent of the embedding policy.
        let child = crate::http::referer_server::Server::start(|path| {
            let policy = if path == "/deny" {
                "Cross-Origin-Resource-Policy: same-origin\r\n"
            } else {
                ""
            };
            ("text/plain".to_string(), policy.to_string(), b"ok".to_vec())
        })
        .await;
        let remote = child.base.clone();
        let page=crate::http::referer_server::Server::start(move |path| {
            let html=if path == "/root" {
                r#"<!doctype html><script>
                const seen=[];
                let finished=false;
                new ReportingObserver(records=>{
                    for (const r of records) seen.push([r.url===location.origin+"/root",r.type,
                        r.body.type,r.body.disposition,r.body.destination==="",
                        r.body.blockedURL==="REMOTE/allow"].join("-"));
                    check();
                },{types:["coep"]}).observe();
                function check(){
                    if (finished && seen.length>=2) fetch("/observed/"+seen.join("_"));
                }
                (async()=>{
                    for(const path of ["/deny", "/allow#secret"]){
                        try {
                            await fetch("REMOTE"+path,{mode:"no-cors"});
                            fetch("/observed/unexpected");
                        } catch(e){}
                    }
                    finished=true;
                    check();
                })();
                </script>"#.replace("REMOTE",&remote)
            } else {String::new()};
            ("text/html;charset=utf-8".into(),
             "Cross-Origin-Embedder-Policy: require-corp\r\nCross-Origin-Embedder-Policy-Report-Only: require-corp\r\n".into(),
             html.into_bytes())
        }).await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(640., 400.));
        browser.handle_action(UserAction::Navigate(format!("{}/root#here", page.base)));
        let result = observe_browser(&mut browser, "COEP reports", |_| {
            page.log
                .lock()
                .unwrap()
                .iter()
                .find(|(p, _)| p.starts_with("/observed/"))
                .map(|(p, _)| p.clone())
        })
        .await;
        assert_eq!(
            result,
            "/observed/true-coep-corp-reporting-true-true_true-coep-corp-enforce-true-true"
        );
        browser.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_origin_embedder_policy_follows_worker_sources_and_local_documents() {
        // HTML #initialize-worker-policy-container, #run-a-worker.
        // Constructor URL resolution precedes revocation of a creator's
        // Blob URLs. A module and a classic script both use their response.
        let remote = crate::http::referer_server::Server::start(|_| {
            ("text/plain".into(), String::new(), b"ok".to_vec())
        })
        .await;
        let worker = format!(
            r#"fetch("{}/request",{{mode:"no-cors"}})
            .then(()=>postMessage("allowed"),()=>postMessage("blocked"));"#,
            remote.base
        );
        let server = crate::http::referer_server::Server::start(move |path| {
            const POLICY:&str = "Cross-Origin-Embedder-Policy: require-corp\r\n";
            let (mime, fields, body) = match path {
                "/none" | "/require" => ("text/html",
                    if path == "/none" { "" } else { POLICY },
                    r#"<!doctype html><body><script>
                        const workers = [];
                        function run(src, type = "classic") {
                            return new Promise(resolve => {
                                const w = new Worker(src,{type});
                                workers.push(w);
                                w.onerror = e => { e.preventDefault(); resolve("error"); };
                                w.onmessage = e => resolve(e.data);
                            });
                        }
                        const fromFrame = new Promise(resolve => {
                            const frame = document.createElement("iframe");
                            addEventListener("message", e => {
                                if (e.source !== frame.contentWindow) return;
                                resolve(run(e.data));
                                frame.remove();
                            });
                            frame.src = "/creator";
                            document.body.append(frame);
                        });
                        Promise.all([run("/plain.js"),run("/enforced.js"),
                            run("/enforced.js","module"),fromFrame]).then(values=>{
                            for(const w of workers) w.terminate();
                            fetch("/result"+location.pathname+"/"+values.join("-"));
                        });
                    </script>"#.to_string()),
                "/creator" => ("text/html", POLICY, format!(r#"<!doctype html><script>
                    parent.postMessage(URL.createObjectURL(new Blob([{}],{{type:"text/javascript"}})),"*");
                </script>"#, serde_json::to_string(&worker).unwrap())),
                "/plain.js" => ("text/javascript", "", worker.clone()),
                "/enforced.js" => ("text/javascript", POLICY, worker.clone()),
                _ => ("text/plain","",String::new()),
            };
            (mime.into(),fields.into(),body.into_bytes())
        }).await;
        for (page, plain) in [("none", "allowed"), ("require", "error")] {
            let viewport = CssSize::new(800., 600.);
            let mut browser = BrowserController::new(Handle::current(), || {}, viewport);
            browser.handle_action(UserAction::Navigate(format!("{}/{page}", server.base)));
            let prefix = format!("/result/{page}/");
            let result = observe_browser(&mut browser, "worker policy results", |_| {
                server
                    .log
                    .lock()
                    .unwrap()
                    .iter()
                    .find_map(|(url, _)| url.strip_prefix(&prefix).map(str::to_owned))
            })
            .await;
            assert_eq!(result, format!("{plain}-blocked-blocked-blocked"), "{page}");
            browser.close();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn service_worker_forwarded_navigation_keeps_url_and_commits_response_origin() {
        // HTML #initialise-the-document-object / #determining-the-origin:
        // creation URL comes from the request, origin from the response.
        let remote_base = Arc::new(std::sync::Mutex::new(String::new()));
        let remote_for_document = remote_base.clone();
        let remote=crate::http::referer_server::Server::start(move |path| {
            let base=remote_for_document.lock().unwrap().clone();
            let body=if path=="/document" {format!(r#"<!doctype html><body>forwarded<script>
                (async()=>{{
                    const result={{origin:globalThis.origin,locationOrigin:location.origin,url:location.href,
                        storage:localStorage.getItem('servo-origin-key'),controlled:!!navigator.serviceWorker.controller}};
                    if(self!==top){{parent.postMessage(result,'*');return;}}
                    localStorage.setItem('servo-origin-key','new');
                    result.after=localStorage.getItem('servo-origin-key');
                    try{{result.same=await(await fetch('{base}/echo',{{method:'POST',mode:'same-origin',body:'probe'}})).text();}}
                    catch(error){{result.same=error.name;}}
                    const workerURL=URL.createObjectURL(new Blob([
                        "fetch('{base}/echo',{{mode:'same-origin'}}).then(r=>r.text()).then(v=>postMessage(v),e=>postMessage(e.name))"
                    ],{{type:'text/javascript'}}));
                    const worker=new Worker(workerURL);
                    result.worker=await new Promise(resolve=>{{worker.onmessage=e=>resolve(e.data);worker.onerror=e=>resolve(e.message);}});
                    worker.terminate();URL.revokeObjectURL(workerURL);
                    try{{await fetch('/wrong-origin',{{mode:'same-origin'}});result.cross='BAD';}}
                    catch(error){{result.cross=error.name;}}
                    await fetch('/origin-report?'+encodeURIComponent(JSON.stringify(result)),{{mode:'no-cors'}});
                }})().catch(error=>fetch('/origin-failed?'+encodeURIComponent(error.message),{{mode:'no-cors'}}));
            </script>"#)}else{"echo".into()};
            (if path=="/document"{"text/html"}else{"text/plain"}.into(),"Access-Control-Allow-Origin: *\r\n".into(),body.into_bytes())
        }).await;
        // Distinct ports give distinct origins while respecting the browser's
        // existing local-network subresource policy. Cross-site cookie context
        // is covered separately by the native effective-origin regression.
        let remote_url = remote.base.clone();
        *remote_base.lock().unwrap() = remote_url.clone();
        let remote_for_worker = remote_url.clone();
        let server=crate::http::referer_server::Server::start(move |path| {
            let (mime,body)=match path {
                "/sw.js"=>("text/javascript",format!(r#"
                    addEventListener('activate',event=>event.waitUntil(clients.claim()));
                    addEventListener('fetch',event=>{{
                        if(['/frame','/forward'].includes(new URL(event.request.url).pathname))
                            event.respondWith(fetch('{remote_for_worker}/document').catch(error=>{{
                                fetch('/origin-failed?'+encodeURIComponent('worker '+error.message));throw error;
                            }}));
                    }});
                "#)),
                "/start"=>("text/html",r#"<!doctype html><body>original<script>
                    (async()=>{
                        localStorage.setItem('servo-origin-key','old');
                        await navigator.serviceWorker.register('/sw.js');await navigator.serviceWorker.ready;
                        if(!navigator.serviceWorker.controller)await new Promise(r=>navigator.serviceWorker.oncontrollerchange=r);
                        const frame=document.createElement('iframe');
                        const message=new Promise(resolve=>addEventListener('message',event=>{
                            if(event.source===frame.contentWindow)resolve(event);
                        }));
                        frame.src='/frame';document.body.append(frame);
                        const event=await message;
                        await fetch('/frame-report?'+encodeURIComponent(JSON.stringify({data:event.data,origin:event.origin,hidden:frame.contentDocument===null})));
                        location.assign('/forward');
                    })().catch(error=>fetch('/origin-failed?'+encodeURIComponent(error.message)));
                </script>"#.into()),
                _=>("text/plain","ok".into()),
            };
            (mime.into(),"Access-Control-Allow-Origin: *\r\n".into(),body.into_bytes())
        }).await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800., 600.));
        browser.handle_action(UserAction::Navigate(format!("{}/start", server.base)));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let report = loop {
            browser.process_async_events();
            if let Some((path, _)) = server
                .log
                .lock()
                .unwrap()
                .iter()
                .find(|(path, _)| path.starts_with("/origin-report?"))
                .cloned()
            {
                break path;
            }
            assert!(
                !server
                    .log
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(path, _)| path.starts_with("/origin-failed?")),
                "forwarded navigation script failed: {:?}",
                server.log.lock().unwrap()
            );
            assert!(
                tokio::time::Instant::now() < deadline,
                "forwarded navigation did not finish: {:?}, remote {:?}, {}",
                server.log.lock().unwrap(),
                remote.log.lock().unwrap(),
                browser.status
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        let decode = |path: &str| -> serde_json::Value {
            let query = format!("value={}", path.split_once('?').unwrap().1);
            let value = url::form_urlencoded::parse(query.as_bytes())
                .next()
                .unwrap()
                .1;
            serde_json::from_str(&value).unwrap()
        };
        let result = decode(&report);
        let frame_path = server
            .log
            .lock()
            .unwrap()
            .iter()
            .find(|(path, _)| path.starts_with("/frame-report?"))
            .unwrap()
            .0
            .clone();
        let frame = decode(&frame_path);
        assert_eq!(result["origin"], remote_url);
        assert_eq!(result["locationOrigin"], server.base);
        assert_eq!(result["url"], format!("{}/forward", server.base));
        assert_eq!(result["storage"], serde_json::Value::Null);
        assert_eq!(result["after"], "new");
        assert_eq!(result["same"], "echo");
        assert_eq!(result["worker"], "echo");
        assert_eq!(result["cross"], "TypeError");
        assert_eq!(result["controlled"], true);
        assert_eq!(frame["origin"], remote_url);
        assert_eq!(frame["hidden"], true);
        assert_eq!(frame["data"]["origin"], remote_url);
        assert_eq!(frame["data"]["locationOrigin"], server.base);
        assert_eq!(frame["data"]["storage"], serde_json::Value::Null);
        assert!(
            !server
                .log
                .lock()
                .unwrap()
                .iter()
                .any(|(path, _)| path == "/wrong-origin")
        );
        let remote_heads = remote.heads.lock().unwrap();
        let head = remote_heads
            .iter()
            .find(|head| head.starts_with("POST /echo "))
            .unwrap();
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("origin: {remote_url}\r\n")),
            "{head}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn service_worker_focus_and_open_window_use_native_frontend_actions() {
        let server=crate::http::referer_server::Server::start(|path|{
            let(mime,body)=match path {
                "/sw.js"=>("text/javascript",r#"
                    addEventListener('activate',e=>e.waitUntil(clients.claim()));
                    addEventListener('message',e=>e.waitUntil((async()=>{
                        try {
                            const focused=await e.source.focus();
                            const opened=await clients.openWindow('/opened');
                            e.source.postMessage(focused.focused+'|'+(opened.id!==focused.id)+'|'+new URL(opened.url).pathname);
                        } catch(error) {e.source.postMessage('ERROR:'+error.name+':'+error.message);}
                    })()));
                "#),
                "/start"=>("text/html",r#"<body>start<script>
                    (async()=>{
                        await navigator.serviceWorker.register('/sw.js');await navigator.serviceWorker.ready;
                        if(!navigator.serviceWorker.controller)await new Promise(r=>navigator.serviceWorker.oncontrollerchange=r);
                        navigator.serviceWorker.onmessage=e=>fetch('/report?'+encodeURIComponent(e.data));
                        addEventListener('keydown',()=>navigator.serviceWorker.controller.postMessage('open'),{once:true});
                        await fetch('/ready');
                    })();
                </script>"#),
                "/opened"=>("text/html","<body>opened"),
                _=>("text/plain","ok"),
            };
            (mime.into(),String::new(),body.as_bytes().to_vec())
        }).await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800., 600.));
        browser.set_new_traversables_available(true);
        let mut opened = BrowserController::new(Handle::current(), || {}, CssSize::new(800., 600.));
        opened.storage = browser.storage.clone();
        browser.handle_action(UserAction::Navigate(format!("{}/start", server.base)));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut activated = false;
        let mut focused = false;
        let mut created = false;
        let report = loop {
            browser.process_async_events();
            opened.process_async_events();
            if !activated
                && browser.live_page.is_some()
                && server
                    .log
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(path, _)| path == "/ready")
            {
                activated = true;
                browser.handle_action(UserAction::Key(KeyInput {
                    key: Key::Character("a".into()),
                    code: "KeyA".into(),
                    location: 0,
                    state: KeyState::Pressed,
                    modifiers: Modifiers::default(),
                    repeat: false,
                    composing: false,
                }));
            }
            if browser.take_focus_request() {
                focused = true;
                browser.handle_action(UserAction::Focus(true));
            }
            if let Some(NewTraversableRequest::Navigate(request)) = browser.take_new_traversable() {
                created = true;
                opened.open_new_traversable(request);
            }
            if let Some((path, _)) = server
                .log
                .lock()
                .unwrap()
                .iter()
                .find(|(path, _)| path.starts_with("/report?"))
                .cloned()
            {
                break path;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "window action did not finish: {:?}, {}",
                server.log.lock().unwrap(),
                browser.status
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(report, "/report?true%7Ctrue%7C%2Fopened");
        assert!(activated && focused && created);
        assert!(opened.address().ends_with("/opened"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn service_worker_navigate_commits_a_real_document_and_returns_its_client() {
        // SW #client-navigate / #client-focus / #clients-openwindow. The
        // promise resolves after a real frontend navigation commits.
        let server=crate::http::referer_server::Server::start(|path|{
            let(mime,body)=match path {
                "/sw.js"=>("text/javascript",r#"
                    let navigation;
                    addEventListener('activate',e=>e.waitUntil(clients.claim()));
                    addEventListener('fetch',e=>{if(new URL(e.request.url).pathname==='/next'){navigation=e;e.respondWith(fetch('/template'));}});
                    addEventListener('message',e=>e.waitUntil((async()=>{
                        const log=[];
                        for(const f of [()=>e.source.focus(),()=>clients.openWindow('/opened'),()=>e.source.navigate('about:blank')]){
                            try{await f();log.push('BAD');}catch(error){log.push(error.name);}
                        }
                        const next=await e.source.navigate('/next');
                        next.postMessage(log.join('|')+'|'+(next.id!==e.source.id)+'|'+new URL(next.url).pathname+'|'+
                            (navigation.replacesClientId===e.source.id)+'|'+(navigation.resultingClientId===next.id));
                    })()));
                "#),
                "/start"=>("text/html",r#"<body>start<script>
                    (async()=>{
                        await navigator.serviceWorker.register('/sw.js');await navigator.serviceWorker.ready;
                        if(!navigator.serviceWorker.controller)await new Promise(r=>navigator.serviceWorker.oncontrollerchange=r);
                        navigator.serviceWorker.controller.postMessage('navigate');
                    })().catch(e=>fetch('/failure?'+encodeURIComponent(e.message)));
                </script>"#),
                "/template"=>("text/html",r#"<body>next<script>
                    navigator.serviceWorker.onmessage=e=>fetch('/report?'+encodeURIComponent(e.data));
                </script>"#),
                _=>("text/plain","ok"),
            };
            (mime.into(),String::new(),body.as_bytes().to_vec())
        }).await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800., 600.));
        browser.handle_action(UserAction::Navigate(format!("{}/start", server.base)));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let report = loop {
            browser.process_async_events();
            if let Some((path, _)) = server
                .log
                .lock()
                .unwrap()
                .iter()
                .find(|(path, _)| path.starts_with("/report?"))
                .cloned()
            {
                break path;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "window action did not finish: {:?}, {}",
                server.log.lock().unwrap(),
                browser.status
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(
            report,
            "/report?InvalidAccessError%7CInvalidAccessError%7CTypeError%7Ctrue%7C%2Fnext%7Ctrue%7Ctrue"
        );
        assert!(browser.address().ends_with("/next"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn desktop_navigations_use_the_source_referrer_policy_and_load_blob_documents() {
        // HTML #navigate and Fetch #main-fetch steps 7-8: a page-directed navigation's
        // referrer is its source Document's URL under the navigation's referrerPolicy, else
        // the Document's policy container's; a blob: target loads the entry's bytes with its
        // type (Fetch #scheme-fetch) and never touches the network.
        use crate::referrer_policy::ReferrerPolicy;
        let server = crate::http::referer_server::Server::start(|_| {
            (String::from("text/plain"), String::new(), b"ok".to_vec())
        })
        .await;
        let base = server.base.clone();
        let page = url::Url::parse(&format!("{base}/doc/page?q=1")).unwrap();
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        async fn finish(browser: &mut BrowserController) {
            browser.task.take().unwrap().await.unwrap();
            browser.process_async_events();
        }
        browser.current = Some(desktop_page(&page, Some(ReferrerPolicy::Origin)));
        browser.handle_page_event(crate::js::PageEvt::Navigate(format!("{base}/linked"), None));
        finish(&mut browser).await;
        browser.current = Some(desktop_page(&page, Some(ReferrerPolicy::Origin)));
        let mut initiator = http::NavigationInitiator::document(&page, ReferrerPolicy::Origin);
        initiator.referrer_policy = ReferrerPolicy::UnsafeUrl;
        browser.handle_page_event(crate::js::PageEvt::Replace(
            format!("{base}/replaced"),
            Some(Box::new(initiator)),
        ));
        finish(&mut browser).await;
        server.wait_for(&["/linked", "/replaced"]).await;
        assert_eq!(server.referer("/linked"), Some(Some(format!("{base}/"))));
        assert_eq!(server.referer("/replaced"), Some(Some(page.to_string())));

        let store = crate::js::BlobMap::default();
        store.add_bytes(
            "blob:https://maker.test/5d7a",
            b"<p>made here</p>".to_vec(),
            "text/html",
        );
        let mut maker = desktop_page(&url::Url::parse("https://maker.test/app").unwrap(), None);
        if let FetchedDocument::Http(response) = &mut maker.document {
            response.blobs = Some(store);
        }
        browser.current = Some(maker);
        browser.handle_action(UserAction::Navigate(String::from(
            "blob:https://maker.test/5d7a",
        )));
        finish(&mut browser).await;
        let current = browser.current_page().unwrap();
        assert_eq!(current.address(), "blob:https://maker.test/5d7a");
        let FetchedDocument::Http(response) = &current.document else {
            panic!("blob document");
        };
        assert!(String::from_utf8_lossy(&response.body).contains("made here"));
        assert_eq!(server.log.lock().unwrap().len(), 2, "no network request");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn new_traversable_requests_open_from_their_source_or_choose_the_current_one() {
        // HTML #the-rules-for-choosing-a-navigable: a frontend that can create
        // new top-level traversables receives the page's request, and the new
        // traversable navigates from the source Document (its URL and
        // policy), GET or form submission alike; a frontend without them is
        // configured to choose the current navigable. Document-directed
        // checks run where the source Document is current.
        use crate::referrer_policy::ReferrerPolicy;
        let server = crate::http::referer_server::Server::start(|_| {
            (String::from("text/plain"), String::new(), b"ok".to_vec())
        })
        .await;
        let base = server.base.clone();
        let page = url::Url::parse(&format!("{base}/doc/page")).unwrap();
        async fn finish(browser: &mut BrowserController) {
            browser.task.take().unwrap().await.unwrap();
            browser.process_async_events();
        }
        let request = |url: String, submission: Option<crate::js::FormSubmission>| {
            Box::new(crate::js::NewTraversable {
                popup: false,
                features: Default::default(),
                popup_sandbox: Default::default(),
                url,
                initiator: Some(Box::new(http::NavigationInitiator::document(
                    &page,
                    ReferrerPolicy::Origin,
                ))),
                name: String::from("popup"),
                noopener: false,
                foreground: true,
                submission,
            })
        };

        let mut source =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        source.set_new_traversables_available(true);
        assert!(
            source
                .window_environment
                .borrow()
                .traversable
                .new_traversables
        );
        source.current = Some(desktop_page(&page, None));
        source.handle_page_event(crate::js::PageEvt::OpenTraversable(request(
            format!("{base}/opened"),
            None,
        )));
        let submission = crate::js::FormSubmission {
            action: format!("{base}/searched"),
            method: String::from("get"),
            content_type: String::new(),
            body: b"q=tabs".to_vec(),
            initiator: None,
        };
        source.handle_page_event(crate::js::PageEvt::OpenTraversable(request(
            format!("{base}/searched"),
            Some(submission),
        )));
        source.handle_page_event(crate::js::PageEvt::OpenTraversable(request(
            String::from("file:///etc/hostname"),
            None,
        )));
        assert!(source.pending.is_none(), "the source traversable stays");
        let navigation = |request: Option<NewTraversableRequest>| match request {
            Some(NewTraversableRequest::Navigate(request)) => request,
            other => panic!("not a navigation request: {other:?}"),
        };
        let opened = navigation(source.take_new_traversable());
        assert_eq!((opened.name.as_str(), opened.noopener), ("popup", false));
        let searched = navigation(source.take_new_traversable());
        assert!(
            source.take_new_traversable().is_none(),
            "a web page cannot open a local file"
        );
        let mut tab = BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        tab.open_new_traversable(opened);
        finish(&mut tab).await;
        assert_eq!(
            tab.current_page().unwrap().address(),
            format!("{base}/opened")
        );
        assert!(tab.back.is_empty(), "the first document has no history");
        let mut tab = BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        tab.open_new_traversable(searched);
        finish(&mut tab).await;
        assert_eq!(
            tab.current_page().unwrap().address(),
            format!("{base}/searched?q=tabs")
        );

        let mut single =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        single.current = Some(desktop_page(&page, None));
        single.handle_page_event(crate::js::PageEvt::OpenTraversable(request(
            format!("{base}/here"),
            None,
        )));
        finish(&mut single).await;
        assert_eq!(
            single.current_page().unwrap().address(),
            format!("{base}/here")
        );
        assert_eq!(single.back.len(), 1, "the source stays in session history");

        server
            .wait_for(&["/opened", "/searched?q=tabs", "/here"])
            .await;
        let origin = Some(Some(format!("{base}/")));
        assert_eq!(server.referer("/opened"), origin);
        assert_eq!(server.referer("/searched?q=tabs"), origin);
        assert_eq!(server.referer("/here"), origin);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn activated_download_popups_check_source_target_and_response_sandboxes() {
        // HTML #navigation-as-a-download. A real frontend input supplies
        // activation. Exercise the separate-group and auxiliary tab paths
        // without accepting, writing or launching a download.
        let server = crate::http::referer_server::Server::start(|path| {
            if path.ends_with(".bin") {
                let policy = if path == "/restricted.bin" { "Content-Security-Policy: sandbox\r\n" } else { "" };
                return ("application/octet-stream".into(),
                    format!("Content-Disposition: attachment; filename=test.bin\r\n{policy}"), b"bytes".to_vec());
            }
            let target = if path.starts_with("/response") { "restricted" } else { "permitted" };
            let flags = if path.starts_with("/source") { "allow-popups-to-escape-sandbox" } else { "allow-downloads" };
            let open = if path.ends_with("/link") {
                "document.querySelector('a').click()"
            } else if path.ends_with("/aux") {
                "open(document.querySelector('a').href, 'other')"
            } else {
                "open(document.querySelector('a').href, '_blank', 'noopener')"
            };
            ("text/html; charset=utf-8".into(),
                format!("Content-Security-Policy: sandbox allow-popups allow-scripts allow-same-origin {flags}\r\n"),
                format!("<!doctype html><a target=_blank href='/{target}.bin'>test</a><script>
                    addEventListener('keydown', () => {{ {open} }}, {{ once:true }});
                    document.title='ready';
                </script>").into_bytes())
        }).await;
        for path in [
            "/ok/link",
            "/ok/aux",
            "/ok/noopener",
            "/source/link",
            "/source/aux",
            "/response/noopener",
        ] {
            let new_tab =
                || BrowserController::new(Handle::current(), || {}, CssSize::new(640., 480.));
            let mut opener = new_tab();
            opener.set_new_traversables_available(true);
            let mut tab = new_tab();
            tab.storage = opener.storage.clone();
            opener.handle_action(UserAction::Navigate(format!("{}{path}", server.base)));
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            let mut activated = false;
            let mut opened = false;
            loop {
                opener.process_async_events();
                tab.process_async_events();
                if !activated
                    && opener.live_page.is_some()
                    && opener.title().as_deref() == Some("ready")
                {
                    activated = true;
                    opener.handle_action(UserAction::Key(KeyInput {
                        key: Key::Character("d".into()),
                        code: "KeyD".into(),
                        location: 0,
                        state: KeyState::Pressed,
                        modifiers: Modifiers::default(),
                        repeat: false,
                        composing: false,
                    }));
                }
                if let Some(request) = opener.take_new_traversable() {
                    assert!(!opened);
                    opened = true;
                    match request {
                        NewTraversableRequest::Auxiliary(aux) => {
                            assert!(path.ends_with("/aux"), "{path}");
                            tab.adopt_auxiliary(aux);
                        }
                        NewTraversableRequest::Navigate(request) => {
                            assert!(!path.ends_with("/aux"), "{path}");
                            tab.open_new_traversable(request);
                        }
                    }
                }
                if tab.download_offer().is_some()
                    || tab.status == "Download blocked by document sandbox."
                {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{path} activated={activated}, opened={opened}, opener={}, tab={}, requests={:?}",
                    opener.status,
                    tab.status,
                    server.log.lock().unwrap()
                );
                tokio::time::sleep(std::time::Duration::from_millis(4)).await;
            }
            assert_eq!(
                tab.download_offer().is_some(),
                path.starts_with("/ok/"),
                "{path}"
            );
            assert!(opener.download_offer().is_none());
        }
    }

    #[test]
    fn unsupported_download_offer_leaves_the_desktop_document_committed() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        let current = Link::External(String::from("about:help"));
        browser.current = Some(BrowserPage {
            target: current.clone(),
            fallback_http: false,
            document: FetchedDocument::Internal(b"current page".to_vec()),
            status: String::from("Ready"),
            rendered: None,
            rendered_revision: 1,
            static_render_invalidated: false,
            revision: 1,
        });
        browser.generation = 7;
        browser.pending = Some(PendingNavigation {
            generation: 7,
            target: Link::Http(url::Url::parse("https://example.test/report.pdf").unwrap()),
            fallback_http: false,
            intent: NavigationIntent::New,
        });

        let response = || crate::http::Response {
            internal: None,
            service_client: None,
            url: url::Url::parse("https://example.test/report.pdf").unwrap(),
            status: 200,
            status_text: String::new(),
            content_type: String::from("application/pdf"),
            headers: vec![("content-length".into(), "9".into())],
            body: b"%PDF-1.7".to_vec(),
            rendered: None,
            js: None,
            blobs: None,
            live: None,
            images: None,
            declarative_refresh: None,
            challenge: None,
            from_post: false,
            timing: None,
            referrer: String::new(),
            referrer_policy: None,
        };
        let source = url::Url::parse("https://example.test/").unwrap();
        let mut initiator = http::NavigationInitiator::document(&source, Default::default());
        initiator.sandbox = crate::js::Sandbox::attribute(Some("allow-scripts"));
        assert!(browser.finish_download(
            7,
            crate::download::NavigationDownload::new(response(), Some(&initiator))
        ));
        assert_eq!(browser.current.as_ref().unwrap().target, current);
        assert!(browser.download_offer().is_none());
        assert!(browser.pending.is_none());
        browser.pending = Some(PendingNavigation {
            generation: 8,
            target: Link::Http(response().url),
            fallback_http: false,
            intent: NavigationIntent::New,
        });
        assert!(browser.finish_download(
            8,
            crate::download::NavigationDownload::new(response(), None)
        ));

        assert_eq!(browser.current.as_ref().unwrap().target, current);
        assert_eq!(
            browser.download_offer().unwrap().suggested_filename,
            "report.pdf"
        );
        assert!(browser.pending.is_none());
    }

    #[test]
    fn a_tabs_mute_reaches_its_live_page_once_and_its_next_documents() {
        // HTML #effective-media-volume: the user overrides the volume of the
        // traversable's media. The live page hears of each change once; new
        // Documents start from the window environment.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640., 480.));
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        browser.live_traversable = Some(browser.traversable_state());
        assert!(!browser.is_audio_muted());
        browser.set_audio_muted(true);
        assert!(browser.is_audio_muted());
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::AudioMuted(true))
        ));
        assert!(browser.window_environment.borrow().traversable.audio_muted);
        browser.set_audio_muted(true);
        browser.sync_traversable();
        assert!(
            rx.try_recv().is_err(),
            "an unchanged mute is not sent again"
        );
        browser.set_audio_muted(false);
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::AudioMuted(false))
        ));
        assert!(!browser.window_environment.borrow().traversable.audio_muted);
    }

    #[test]
    fn leaving_a_page_that_listens_for_beforeunload_waits_for_its_answer() {
        // HTML #navigate with userInvolvement "browser UI" and
        // #definitely-close-a-top-level-traversable: check if unloading is
        // canceled first, and only for a page that listens for beforeunload.
        // Fragment navigations keep the Document and ask nothing; a page that
        // never answers cannot hold the user; leaving unloads the page.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let page_url = url::Url::parse("https://leave.test/page").unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640., 480.));
        browser.current = Some(desktop_page(&page_url, None));
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        // The commands the page gets, without the traversable's presentation.
        fn next(
            rx: &mut tokio::sync::mpsc::Receiver<crate::js::PageCmd>,
        ) -> Result<crate::js::PageCmd, tokio::sync::mpsc::error::TryRecvError> {
            loop {
                match rx.try_recv() {
                    Ok(
                        crate::js::PageCmd::SystemVisibility(_)
                        | crate::js::PageCmd::SystemFocus(_),
                    ) => {}
                    other => return other,
                }
            }
        }
        let check = |rx: &mut tokio::sync::mpsc::Receiver<crate::js::PageCmd>| match next(rx) {
            Ok(crate::js::PageCmd::CheckUnload { request }) => request,
            other => panic!("expected a check, got {other:?}"),
        };

        // Without listeners the navigation starts at once.
        assert!(!browser.unload_needs_check());
        browser.handle_page_event(crate::js::PageEvt::BeforeUnloadListeners(true));
        assert!(browser.unload_needs_check());

        browser.handle_action(UserAction::Navigate(String::from(
            "https://leave.test/page#part",
        )));
        assert!(
            matches!(
                next(&mut rx),
                Ok(crate::js::PageCmd::NavigateFragment { .. })
            ),
            "a fragment navigation asks nothing"
        );

        browser.handle_action(UserAction::Navigate(String::from(
            "https://leave.test/other",
        )));
        let first = check(&mut rx);
        assert!(browser.pending.is_none(), "the navigation waits");
        // A newer navigation replaces the waiting one without asking twice.
        browser.handle_action(UserAction::Navigate(String::from(
            "https://leave.test/newer",
        )));
        assert!(next(&mut rx).is_err());
        // The user stayed.
        browser.handle_page_event(crate::js::PageEvt::UnloadChecked {
            request: first,
            proceed: false,
        });
        assert!(browser.pending.is_none());
        assert!(browser.live_page.is_some());

        // The frontend's own leave (closing a tab) gets the answer.
        let close = browser.ask_unload();
        assert_eq!(check(&mut rx), close);
        assert!(browser.take_unload_answer().is_none());
        browser.handle_page_event(crate::js::PageEvt::UnloadChecked {
            request: close,
            proceed: false,
        });
        assert_eq!(browser.take_unload_answer(), Some((close, false)));

        // A page that never answers is left after the timeout; one that
        // asked the user waits for them.
        browser.handle_action(UserAction::Reload);
        let reload = check(&mut rx);
        browser.set_unload_prompts_available(true);
        let (answer, _reply) = tokio::sync::oneshot::channel();
        browser.handle_page_event(crate::js::PageEvt::UnloadPrompt(
            crate::js::UnloadPrompt::new(answer),
        ));
        assert!(browser.take_unload_prompt().is_some());
        runtime.block_on(tokio::time::sleep(UNLOAD_CHECK_TIMEOUT * 2));
        browser.process_async_events();
        assert!(browser.pending.is_none(), "the user is still deciding");
        browser.handle_page_event(crate::js::PageEvt::UnloadChecked {
            request: reload,
            proceed: true,
        });
        assert_eq!(
            browser.pending.as_ref().map(|pending| pending.intent),
            Some(NavigationIntent::Reload)
        );
        // HTML #navigate aborts fetches now; an eventual 204/205 must
        // preserve the old Document and its actor until a real commit.
        assert!(matches!(next(&mut rx), Ok(crate::js::PageCmd::StopLoading)));
        assert!(browser.live_page.is_some());
        assert!(next(&mut rx).is_err(), "the old Document has not unloaded");
        let generation = browser.pending.as_ref().unwrap().generation;
        browser.task.take().unwrap().abort();
        assert!(browser.finish_fetch(generation, Ok(desktop_page(&page_url, None).document)));
        assert!(matches!(next(&mut rx), Ok(crate::js::PageCmd::Unload)));
        assert!(
            browser.live_page.is_none(),
            "the replacement committed before unloading"
        );

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        browser.current = Some(desktop_page(&page_url, None));
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        browser.handle_page_event(crate::js::PageEvt::BeforeUnloadListeners(true));
        browser.handle_action(UserAction::Navigate(String::from(
            "https://leave.test/late",
        )));
        let _late = check(&mut rx);
        runtime.block_on(tokio::time::sleep(UNLOAD_CHECK_TIMEOUT * 2));
        browser.process_async_events();
        assert_eq!(
            browser
                .pending
                .as_ref()
                .map(|pending| pending.target.to_string()),
            Some(String::from("https://leave.test/late"))
        );
        assert!(matches!(next(&mut rx), Ok(crate::js::PageCmd::StopLoading)));
        assert!(browser.live_page.is_some());
        browser.task.take().unwrap().abort();

        // Killing a page retires it without unloading; a frontend without
        // prompts lets the page go without asking the user.
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        browser.set_unload_prompts_available(false);
        let (answer, mut reply) = tokio::sync::oneshot::channel();
        browser.handle_page_event(crate::js::PageEvt::UnloadPrompt(
            crate::js::UnloadPrompt::new(answer),
        ));
        assert_eq!(reply.try_recv(), Ok(true));
        browser.handle_action(UserAction::Kill);
        assert!(next(&mut rx).is_err(), "a killed page gets no unload task");
    }

    #[test]
    fn page_clipboard_writes_need_a_frontend_clipboard() {
        // Clipboard API #dom-clipboard-writetext: a frontend without a system
        // clipboard refuses the write; one with a clipboard receives it.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640., 480.));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        browser.handle_page_event(crate::js::PageEvt::ClipboardWrite {
            request: 7,
            text: "copied".into(),
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::ClipboardResult {
                request: 7,
                ok: false
            })
        ));
        assert!(browser.take_clipboard_write().is_none());
        browser.set_clipboard_available(true);
        browser.handle_page_event(crate::js::PageEvt::ClipboardWrite {
            request: 8,
            text: "copied".into(),
        });
        assert_eq!(browser.take_clipboard_write(), Some((8, "copied".into())));
        assert!(rx.try_recv().is_err());
        browser.handle_action(UserAction::ClipboardResult {
            request: 8,
            ok: true,
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::ClipboardResult {
                request: 8,
                ok: true
            })
        ));
    }

    #[test]
    fn page_clipboard_writes_keep_offer_formats_or_use_the_plain_projection() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640., 480.));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        browser.set_clipboard_available(true);
        for (request, text, html) in [
            (1, None, Some("<p>HTML only</p>")),
            (2, None, None),
            (3, Some("plain alternate"), Some("<p>HTML alternate</p>")),
            (4, Some("retained plain"), Some("<p>retained HTML</p>")),
        ] {
            browser.handle_page_event(crate::js::PageEvt::ClipboardWriteFormats {
                request,
                contents: crate::js::ClipboardContents {
                    text: text.map(str::to_owned),
                    html: html.map(str::to_owned),
                },
            });
        }
        assert_eq!(
            browser.take_clipboard_write(),
            Some((3, "plain alternate".into()))
        );
        for request in [1, 2] {
            assert!(matches!(
                rx.try_recv(),
                Ok(crate::js::PageCmd::ClipboardResult { request: reply, ok: false })
                    if request == reply
            ));
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(
            browser.take_clipboard_write_formats(),
            Some((
                4,
                crate::js::ClipboardContents {
                    text: Some("retained plain".into()),
                    html: Some("<p>retained HTML</p>".into()),
                }
            ))
        );
        assert!(browser.take_clipboard_write_formats().is_none());
    }

    #[test]
    fn close_requests_reach_the_page_and_unconsumed_ones_only_stop_loading() {
        // HTML #close-requests (local WHATWG HTML e5071a20c856): with a live
        // page the Escape close request goes to the page actor, which runs the
        // close request steps. When nothing there consumes it the controller
        // performs the alternative processing: stop loading (HTML #nav-stop),
        // keeping the page and its scripts. `Kill` drops the page instead.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640., 480.));
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        let shifted = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        browser.handle_action(UserAction::CloseRequest(shifted));
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::CloseRequest { modifiers }) if modifiers.shift
        ));
        assert!(browser.close_request_pending());
        browser.handle_page_event(crate::js::PageEvt::CloseRequestHandled { consumed: true });
        assert!(!browser.close_request_pending());
        assert_eq!(browser.take_close_request_result(), Some(true));
        browser.declarative_refresh_task = Some(runtime.spawn(std::future::pending::<()>()));
        browser.handle_action(UserAction::CloseRequest(Modifiers::default()));
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::CloseRequest { .. })
        ));
        browser.handle_page_event(crate::js::PageEvt::CloseRequestHandled { consumed: false });
        assert_eq!(browser.take_close_request_result(), Some(false));
        assert!(
            browser.page_is_live(),
            "alternative processing keeps the page"
        );
        assert!(browser.declarative_refresh_task.is_none());
        assert_eq!(browser.snapshot().status, "Stopped loading.");
        // The page actor aborts the document as a task (HTML #nav-stop).
        assert!(matches!(rx.try_recv(), Ok(crate::js::PageCmd::StopLoading)));
        browser.handle_action(UserAction::Kill);
        assert!(
            !browser.page_is_live(),
            "kill drops the page and its scripts"
        );
        // No page can watch for the request: alternative processing at once.
        browser.handle_action(UserAction::CloseRequest(Modifiers::default()));
        assert_eq!(browser.take_close_request_result(), Some(false));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn fullscreen_changes_need_a_frontend_and_end_with_the_page() {
        // Fullscreen API #dom-element-requestfullscreen (local WHATWG
        // 7c38d773): the frontend's viewport resize answers the request on the
        // channel that carried the resized Viewport; exits restore it, and a
        // retired page leaves fullscreen (#unloading-document-cleanup-steps).
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640., 480.));
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        browser.handle_page_event(crate::js::PageEvt::FullscreenRequest { request: 3 });
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::FullscreenResult {
                request: 3,
                ok: false
            })
        ));
        assert_eq!(browser.take_fullscreen_change(), None);
        browser.set_fullscreen_available(true);
        browser.handle_page_event(crate::js::PageEvt::FullscreenRequest { request: 4 });
        assert_eq!(
            browser.take_fullscreen_change(),
            Some(FullscreenChange::Enter(4))
        );
        browser.handle_action(UserAction::FullscreenResult {
            request: 4,
            ok: true,
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::FullscreenResult {
                request: 4,
                ok: true
            })
        ));
        assert!(browser.page_fullscreen());
        browser.handle_page_event(crate::js::PageEvt::FullscreenExit { request: 7 });
        assert_eq!(
            browser.take_fullscreen_change(),
            Some(FullscreenChange::Exit(Some(7)))
        );
        assert!(!browser.page_fullscreen());
        browser.handle_action(UserAction::FullscreenResult {
            request: 7,
            ok: true,
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::FullscreenResult {
                request: 7,
                ok: true
            })
        ));
        assert!(!browser.page_fullscreen(), "an answered exit stays exited");
        // The window left fullscreen on its own: the page fully exits.
        browser.handle_page_event(crate::js::PageEvt::FullscreenRequest { request: 5 });
        assert_eq!(
            browser.take_fullscreen_change(),
            Some(FullscreenChange::Enter(5))
        );
        browser.handle_action(UserAction::FullscreenResult {
            request: 5,
            ok: true,
        });
        let _ = rx.try_recv();
        browser.handle_action(UserAction::ExitFullscreen);
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::ExitFullscreen)
        ));
        browser.handle_page_event(crate::js::PageEvt::FullscreenRequest { request: 6 });
        let _ = browser.take_fullscreen_change();
        browser.handle_action(UserAction::FullscreenResult {
            request: 6,
            ok: true,
        });
        browser.handle_action(UserAction::Kill);
        assert_eq!(
            browser.take_fullscreen_change(),
            Some(FullscreenChange::Exit(None))
        );
        assert!(!browser.page_fullscreen());
    }

    #[test]
    fn page_file_prompts_need_a_frontend_picker_and_drags_reach_the_page() {
        // HTML #show-the-picker,-if-applicable: a frontend without a picker
        // dismisses the prompt; one with a picker receives prompts in order
        // and answers them. Native file drags pass to the live page.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640., 480.));
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        let prompt = |request| crate::js::FilePickerRequest {
            request,
            accept: String::from("image/*"),
            multiple: true,
            directory: false,
        };
        browser.handle_page_event(crate::js::PageEvt::FilePicker(prompt(3)));
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::FilePickerResult {
                request: 3,
                files: None
            })
        ));
        assert!(browser.take_file_picker().is_none());
        browser.set_file_picker_available(true);
        browser.handle_page_event(crate::js::PageEvt::FilePicker(prompt(4)));
        browser.handle_page_event(crate::js::PageEvt::FilePicker(prompt(5)));
        assert!(rx.try_recv().is_err());
        assert_eq!(browser.take_file_picker(), Some(prompt(4)));
        let chosen = vec![std::path::PathBuf::from("/tmp/x.png")];
        browser.handle_action(UserAction::FilePickerResult {
            request: 4,
            files: Some(chosen.clone()),
        });
        match rx.try_recv() {
            Ok(crate::js::PageCmd::FilePickerResult {
                request: 4,
                files: Some(files),
            }) => assert_eq!(files, chosen),
            other => panic!("unexpected {other:?}"),
        }
        browser.handle_action(UserAction::FileDrag(crate::js::FileDrag::Leave));
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::FileDrag(crate::js::FileDrag::Leave))
        ));
        browser.drop_live_page();
        assert!(
            browser.take_file_picker().is_none(),
            "prompts end with their page"
        );
    }

    #[test]
    fn form_value_acknowledgements_do_not_release_newer_edits() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640., 480.));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        for value in ["a", "ab"] {
            browser.handle_action(UserAction::SetFormValue {
                actor: Some(42),
                value: value.into(),
                checked: None,
            });
        }
        for _ in 0..2 {
            assert!(matches!(
                rx.try_recv(),
                Ok(crate::js::PageCmd::SetValue { node: 42, .. })
            ));
        }
        assert!(browser.form_value_pending(42));
        assert!(!browser.handle_page_event(crate::js::PageEvt::FormValueApplied { node: 42 }));
        assert!(browser.form_value_pending(42));
        assert!(browser.handle_page_event(crate::js::PageEvt::FormValueApplied { node: 42 }));
        assert!(!browser.form_value_pending(42));
        assert!(!browser.handle_page_event(crate::js::PageEvt::FormValueApplied { node: 42 }));
    }

    #[test]
    fn page_keyboard_actions_preserve_focus_routing_and_release_state() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        for state in [KeyState::Pressed, KeyState::Released] {
            let input = KeyInput {
                key: Key::Character(String::from("z")),
                code: String::from("KeyY"),
                location: 0,
                state,
                modifiers: Modifiers::default(),
                repeat: false,
                composing: false,
            };
            browser.handle_action(UserAction::Key(input.clone()));
            assert!(
                matches!(rx.try_recv(), Ok(crate::js::PageCmd::Key { node: None, input: actual }) if actual == input)
            );
            browser.handle_action(UserAction::PageKey {
                node: 42,
                input: input.clone(),
            });
            assert!(
                matches!(rx.try_recv(), Ok(crate::js::PageCmd::Key { node: Some(42), input: actual }) if actual == input)
            );
            let text = (state == KeyState::Pressed).then(|| String::from("z"));
            browser.handle_action(UserAction::PageEditKey {
                node: Some(42),
                input: input.clone(),
                text: text.clone(),
            });
            assert!(
                matches!(rx.try_recv(), Ok(crate::js::PageCmd::EditKey { node: Some(42), input: actual, text: inserted }) if actual == input && inserted == text)
            );
            assert!(!browser.form_value_pending(42));
        }
        browser.handle_page_event(crate::js::PageEvt::KeyDefault {
            prevented: true,
            state: None,
        });
        browser.handle_page_event(crate::js::PageEvt::KeyDefault {
            prevented: false,
            state: None,
        });
        assert_eq!(browser.take_page_key_default(), Some(true));
        assert_eq!(browser.take_page_key_default(), Some(false));
        assert_eq!(browser.take_page_key_default(), None);
    }

    #[test]
    fn terminal_presentation_delivers_completed_key_defaults_until_navigation() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        browser.open_internal_gemtext("about:original", b"Original document".to_vec());
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        for prevented in [true, false] {
            browser.handle_page_event(crate::js::PageEvt::KeyDefault {
                prevented,
                state: None,
            });
        }
        browser.handle_page_event(crate::js::PageEvt::Static {
            html: String::new(),
            outcome: crate::js::Outcome::default(),
        });
        assert!(!browser.page_is_live());
        assert_eq!(browser.take_page_key_default(), Some(true));
        browser.open_internal_gemtext("about:next", b"New document".to_vec());
        assert_eq!(browser.address(), "about:next");
        assert_eq!(browser.take_page_key_default(), None);
    }

    #[test]
    fn terminal_presentation_retains_selection_until_clear_or_navigation() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        browser.open_internal_gemtext("about:selected", b"Selected document".to_vec());
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let report = crate::js::SelectionReport {
            segments: Arc::new(crate::render::SelectionSegments {
                text: std::collections::HashMap::from([(3, vec![(0, 3)])]),
                ..Default::default()
            }),
            ..Default::default()
        };
        for clear_on_same_document in [true, false] {
            browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx.clone()));
            browser.handle_page_event(crate::js::PageEvt::Selection(report.clone()));
            let generation = browser.page_selection().0;
            browser.clear_static_page_selection();
            assert_eq!(browser.page_selection(), (generation, Some(&report)));
            browser.handle_page_event(crate::js::PageEvt::Static {
                html: String::new(),
                outcome: crate::js::Outcome::default(),
            });
            assert!(!browser.page_is_live());
            assert_eq!(browser.page_selection(), (generation, Some(&report)));
            if clear_on_same_document {
                browser.clear_static_page_selection();
            } else {
                browser.open_internal_gemtext("about:next", b"New document".to_vec());
            }
            assert_eq!(browser.page_selection(), (generation + 1, None));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn focused_page_event_preserves_blur_distinct_from_no_change() {
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(640.0, 480.0));
        assert_eq!(browser.take_page_focus(), None);
        browser.handle_page_event(crate::js::PageEvt::Focused { node: Some(42) });
        assert_eq!(browser.take_page_focus(), Some(Some(42)));
        assert_eq!(browser.take_page_focus(), None);
        browser.handle_page_event(crate::js::PageEvt::Focused { node: None });
        assert_eq!(browser.take_page_focus(), Some(None));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_input_backpressure_preserves_bursts_focus_clicks_and_releases() {
        for capacity in [1, 16] {
            let wakes = Arc::new(AtomicUsize::new(0));
            let wake_count = wakes.clone();
            let mut browser = BrowserController::new(
                Handle::current(),
                move || {
                    wake_count.fetch_add(1, Ordering::Relaxed);
                },
                CssSize::new(640.0, 480.0),
            );
            let (tx, mut rx) = tokio::sync::mpsc::channel(capacity);
            browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
            browser.send_user(crate::js::PageCmd::Focus(Some(42)));
            for index in 0..100 {
                for state in [KeyState::Pressed, KeyState::Released] {
                    browser.handle_action(UserAction::Key(KeyInput {
                        key: Key::Character(index.to_string()),
                        code: "KeyA".into(),
                        location: 0,
                        state,
                        modifiers: Default::default(),
                        repeat: false,
                        composing: false,
                    }));
                }
            }
            browser.send_user(crate::js::PageCmd::Focus(None));
            browser.send_navigation_click(99);
            assert!(!browser.pending_user_input.is_empty());
            assert!(browser.user_input_retry.is_some());
            // No page acknowledgements are sent. Capacity itself must wake the
            // controller, including when the lane contains only focus/click tasks.
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                for ordinal in 0..203 {
                    let command = loop {
                        browser.process_async_events();
                        if let Ok(command) = rx.try_recv() {
                            break command;
                        }
                        tokio::task::yield_now().await;
                    };
                    match (ordinal, command) {
                        (0, crate::js::PageCmd::Focus(Some(42))) => {}
                        (201, crate::js::PageCmd::Focus(None)) => {}
                        (202, crate::js::PageCmd::Click(99)) => {}
                        (ordinal, crate::js::PageCmd::Key { node: None, input })
                            if (1..201).contains(&ordinal) =>
                        {
                            assert_eq!(input.key, Key::Character(((ordinal - 1) / 2).to_string()));
                            assert_eq!(
                                input.state,
                                if ordinal % 2 == 1 {
                                    KeyState::Pressed
                                } else {
                                    KeyState::Released
                                }
                            );
                        }
                        (ordinal, command) => panic!("input {ordinal} out of order: {command:?}"),
                    }
                }
            })
            .await
            .expect("input queue did not wake on capacity");
            assert!(browser.pending_user_input.is_empty());
            assert!(browser.user_input_retry.is_none());
            assert!(wakes.load(Ordering::Relaxed) > 0);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_input_backpressure_retires_stale_capacity_and_bounds_overload() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let wake_count = wakes.clone();
        let mut browser = BrowserController::new(
            Handle::current(),
            move || {
                wake_count.fetch_add(1, Ordering::Relaxed);
            },
            CssSize::new(640.0, 480.0),
        );
        let (old_tx, mut old_rx) = tokio::sync::mpsc::channel(1);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(old_tx));
        browser.send_user(crate::js::PageCmd::Focus(Some(1)));
        browser.send_user(crate::js::PageCmd::Focus(Some(2)));
        assert!(old_rx.try_recv().is_ok());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while wakes.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("old actor input capacity did not wake the controller");
        let generation = browser.document_generation;
        browser.stop();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        assert_eq!(browser.document_generation, generation);
        browser.send_user(crate::js::PageCmd::Focus(Some(3)));
        browser.send_user(crate::js::PageCmd::Focus(Some(4)));
        browser.process_async_events();
        assert!(
            browser.user_input_retry.is_some(),
            "old wake cleared new waiter"
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::Focus(Some(3)))
        ));
        let command = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                tokio::task::yield_now().await;
                browser.process_async_events();
                if let Ok(command) = rx.try_recv() {
                    break command;
                }
            }
        })
        .await
        .expect("replacement actor did not receive input");
        assert!(matches!(command, crate::js::PageCmd::Focus(Some(4))));
        assert!(
            old_rx.try_recv().is_err(),
            "retired input must not be delivered"
        );
        for _ in 0..4097 {
            browser.send_user(crate::js::PageCmd::Focus(None));
        }
        let overflow = browser.handle_action(UserAction::PageFocus { actor: None });
        assert!(overflow.invalidated && overflow.loading_retired);
        assert!(!browser.page_is_live());
        assert!(browser.pending_user_input.is_empty() && browser.user_input_retry.is_none());
        assert!(browser.status.contains("input backlog"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_input_backpressure_releases_closed_actor_and_waiter() {
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(640.0, 480.0));
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let events = attach_test_page_transport(&mut browser, tx);
        browser.send_user(crate::js::PageCmd::Focus(None));
        browser.send_user(crate::js::PageCmd::Focus(None));
        drop(rx);
        drop(events);
        observe_browser(&mut browser, "the closed event stream", |browser| {
            (!browser.page_is_live()).then_some(())
        })
        .await;
        assert!(!browser.page_is_live());
        assert!(browser.pending_user_input.is_empty() && browser.user_input_retry.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_scroll_backpressure_preserves_latest_positions_and_click_barriers() {
        use crate::js::PageCmd;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(640., 480.));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        browser.send_user(PageCmd::Focus(None)); // Hold the actor lane full.
        for y in 0..500 {
            browser.send_user(PageCmd::Scroll {
                x: 0.,
                y: f64::from(y),
            });
        }
        browser.send_user(PageCmd::Click(9));
        for top in 0..500 {
            browser.send_user(PageCmd::SetScroll {
                node: 7,
                top: f64::from(top),
                left: 0.,
            });
        }
        browser.send_user(PageCmd::SetScroll {
            node: 8,
            top: 3.,
            left: 0.,
        });
        browser.send_user(PageCmd::SetScroll {
            node: 7,
            top: 4.,
            left: 0.,
        });
        assert_eq!(browser.pending_user_input.len(), 5);
        let mut received = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while received.len() < 6 {
                browser.process_async_events();
                if let Ok(command) = rx.try_recv() {
                    received.push(command);
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(received[0], PageCmd::Focus(None)));
        assert!(matches!(received[1], PageCmd::Scroll { y: 499., .. }));
        assert!(matches!(received[2], PageCmd::Click(9)));
        assert!(matches!(
            received[3],
            PageCmd::SetScroll {
                node: 7,
                top: 499.,
                ..
            }
        ));
        assert!(matches!(
            received[4],
            PageCmd::SetScroll {
                node: 8,
                top: 3.,
                ..
            }
        ));
        assert!(matches!(
            received[5],
            PageCmd::SetScroll {
                node: 7,
                top: 4.,
                ..
            }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn live_commands_wait_for_capacity_preserving_rendering_and_visibility_order() {
        use crate::js::PageCmd;
        let wakes = Arc::new(AtomicUsize::new(0));
        let wake_count = wakes.clone();
        let mut browser = BrowserController::new(
            Handle::current(),
            move || {
                wake_count.fetch_add(1, Ordering::Relaxed);
            },
            CssSize::new(640.0, 480.0),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(PageCmd::Click(0)).unwrap();
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        browser.live_traversable = Some(browser.traversable_state());
        browser.handle_action(UserAction::Resize(CssSize::new(800.0, 600.0)));
        browser.handle_action(UserAction::Resize(CssSize::new(1024.0, 768.0)));
        browser.handle_action(UserAction::FullscreenResult {
            request: 17,
            ok: true,
        });
        browser.handle_action(UserAction::Resize(CssSize::new(1111.0, 777.0)));
        browser.handle_action(UserAction::Visible(false));
        browser.handle_action(UserAction::Visible(true));
        browser.handle_action(UserAction::Focus(true));
        browser.handle_action(UserAction::DevicePixelRatio(2.0));
        browser.handle_action(UserAction::ScreenPosition(5, 7));
        browser.session_history_unsent = true;
        browser.process_async_events();
        let sizes = crate::layout2::ImageSizes::from([
            (String::from("https://example.test/hero.jpg"), (640, 360)),
            (String::from("https://example.test/icon.png"), (10, 10)),
        ]);
        assert!(browser.send_image_sizes(&sizes));
        assert!(
            browser.send_image_sizes(&crate::layout2::ImageSizes::from([(
                String::from("https://example.test/hero.jpg"),
                (800, 450),
            )]))
        );
        browser.request_live_resync();
        assert!(
            browser.send_image_sizes(&crate::layout2::ImageSizes::from([(
                String::from("https://example.test/icon.png"),
                (20, 20),
            )]))
        );
        assert!(browser.live_command_retry.is_some());

        // No actor capacity and no page events: repeated native turns must not
        // request their own wake or lose transitions.
        for _ in 0..10 {
            tokio::task::yield_now().await;
            browser.process_async_events();
        }
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        assert!(matches!(rx.try_recv(), Ok(PageCmd::Click(0))));

        let received = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut received = Vec::new();
            while received.len() < 12 {
                tokio::task::yield_now().await;
                browser.process_async_events();
                if let Ok(command) = rx.try_recv() {
                    received.push(command);
                }
            }
            received
        })
        .await
        .expect("command queue failed to wake on actor capacity");

        assert!(
            matches!(received[0], PageCmd::NativeViewport { viewport, revision: 2 }
                if viewport.width == 1024.0 && viewport.height == 768.0)
        );
        assert!(matches!(
            received[1],
            PageCmd::FullscreenResult {
                request: 17,
                ok: true
            }
        ));
        assert!(
            matches!(received[2], PageCmd::NativeViewport { viewport, revision: 3 }
                if viewport.width == 1111.0 && viewport.height == 777.0)
        );
        assert!(matches!(received[3], PageCmd::SystemVisibility(true)));
        assert!(matches!(received[4], PageCmd::SystemVisibility(false)));
        assert!(matches!(received[5], PageCmd::SystemFocus(true)));
        assert!(matches!(received[6], PageCmd::DevicePixelRatio(2.0)));
        assert!(matches!(received[7], PageCmd::ScreenPosition(5, 7)));
        assert!(matches!(
            received[8],
            PageCmd::SessionHistory {
                index: 0,
                length: 1,
                applied: 0
            }
        ));
        assert!(matches!(&received[9], PageCmd::ImageSizes(values)
            if values.len() == 2
                && values.iter().any(|(source, size)| source.ends_with("hero.jpg") && *size == (800, 450))
                && values.iter().any(|(source, size)| source.ends_with("icon.png") && *size == (10, 10))));
        assert!(matches!(received[10], PageCmd::Resync));
        assert!(matches!(&received[11], PageCmd::ImageSizes(values)
            if values.len() == 1 && values[0].1 == (20, 20)));
        assert!(browser.pending_live_commands.is_empty());
        assert!(browser.live_command_retry.is_none());
        assert!(wakes.load(Ordering::Relaxed) > 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_live_command_permit_cannot_disturb_replacement_actor() {
        use crate::js::PageCmd;
        let wakes = Arc::new(AtomicUsize::new(0));
        let wake_count = wakes.clone();
        let mut browser = BrowserController::new(
            Handle::current(),
            move || {
                wake_count.fetch_add(1, Ordering::Relaxed);
            },
            CssSize::new(640.0, 480.0),
        );
        let (old_tx, mut old_rx) = tokio::sync::mpsc::channel(1);
        old_tx.try_send(PageCmd::Click(0)).unwrap();
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(old_tx));
        assert!(
            browser.send_live(PageCmd::Viewport(crate::layout2::Viewport::new(
                800.0, 600.0
            )))
        );
        assert!(matches!(old_rx.try_recv(), Ok(PageCmd::Click(0))));
        // The old actor's reserved slot and wake have crossed to the queue.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while wakes.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("old actor capacity did not wake the controller");
        assert!(browser.live_command_retry.is_some());
        let generation = browser.document_generation;
        browser.end_live_page(PageEnd::Retire);
        let (new_tx, mut new_rx) = tokio::sync::mpsc::channel(1);
        new_tx.try_send(PageCmd::Click(1)).unwrap();
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(new_tx));
        assert_eq!(browser.document_generation, generation);
        assert!(
            browser.send_live(PageCmd::Viewport(crate::layout2::Viewport::new(
                1024.0, 768.0
            )))
        );
        browser.process_async_events();
        assert!(
            browser.live_command_retry.is_some(),
            "old wake cleared new waiter"
        );
        assert!(matches!(new_rx.try_recv(), Ok(PageCmd::Click(1))));

        let command = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                tokio::task::yield_now().await;
                browser.process_async_events();
                if let Ok(command) = new_rx.try_recv() {
                    break command;
                }
            }
        })
        .await
        .expect("replacement actor did not receive command");
        assert!(matches!(command, PageCmd::Viewport(v) if v.width == 1024.0));
        assert!(
            old_rx.try_recv().is_err(),
            "retired command reached old actor"
        );
        assert!(browser.live_command_retry.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn live_command_backlog_is_bounded_and_closed_actor_is_retired() {
        use crate::js::PageCmd;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(640.0, 480.0));
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(PageCmd::Click(0)).unwrap();
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        for _ in 0..4096 {
            assert!(browser.send_live(PageCmd::Resync));
        }
        assert!(!browser.send_live(PageCmd::Resync));
        assert!(!browser.page_is_live());
        assert!(browser.pending_live_commands.is_empty());
        assert!(browser.live_command_retry.is_none());
        assert!(browser.status.contains("command backlog"));

        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(PageCmd::Click(0)).unwrap();
        let events = attach_test_page_transport(&mut browser, tx);
        assert!(browser.send_live(PageCmd::Resync));
        drop(rx);
        drop(events);
        observe_browser(&mut browser, "the closed event stream", |browser| {
            (!browser.page_is_live()).then_some(())
        })
        .await;
        assert!(!browser.page_is_live());
        assert!(browser.live_command_retry.is_none());
    }

    fn attach_test_page_transport(
        browser: &mut BrowserController,
        commands: tokio::sync::mpsc::Sender<crate::js::PageCmd>,
    ) -> tokio::sync::mpsc::Sender<crate::js::PageEvt> {
        let (sender, events) = tokio::sync::mpsc::channel(1);
        browser.attach_live_page(
            browser.document_generation,
            http::LivePage {
                navigation_commit: None,
                handle: crate::js::PageHandle::from_test_sender(commands),
                events,
                traversable: browser.traversable_state(),
            },
        );
        sender
    }

    #[test]
    fn static_actor_event_retains_the_settled_document_source() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        browser.current = Some(BrowserPage {
            target: Link::Http(url::Url::parse("https://example.com/").unwrap()),
            fallback_http: false,
            document: FetchedDocument::Http(Box::new(crate::http::Response {
                internal: None,
                service_client: None,
                url: url::Url::parse("https://example.com/").unwrap(),
                status: 200,
                status_text: String::new(),
                content_type: String::from("text/html"),
                headers: Vec::new(),
                body: b"<p>server source</p>".to_vec(),
                rendered: None,
                js: None,
                blobs: None,
                live: None,
                images: None,
                declarative_refresh: None,
                challenge: None,
                from_post: false,
                timing: None,
                referrer: String::new(),
                referrer_policy: None,
            })),
            status: String::from("Ready"),
            rendered: None,
            rendered_revision: 1,
            static_render_invalidated: false,
            revision: 1,
        });

        assert!(browser.handle_page_event(crate::js::PageEvt::Static {
            html: String::from("<html><body><p>settled DOM</p></body></html>"),
            outcome: Default::default(),
        }));
        assert!(browser.current_page().unwrap().static_render_invalidated());
        let FetchedDocument::Http(response) = &browser.current.as_ref().unwrap().document else {
            panic!("expected HTTP document");
        };
        assert_eq!(
            response.body,
            b"<html><body><p>settled DOM</p></body></html>"
        );

        // A retirement without a serialization keeps the last known source
        // rather than leaving later static reflows an empty document.
        assert!(browser.handle_page_event(crate::js::PageEvt::Static {
            html: String::new(),
            outcome: Default::default(),
        }));
        let FetchedDocument::Http(response) = &browser.current.as_ref().unwrap().document else {
            panic!("expected HTTP document");
        };
        assert_eq!(
            response.body,
            b"<html><body><p>settled DOM</p></body></html>"
        );
    }

    #[test]
    fn render_events_keep_one_current_presentation_and_all_diagnostics() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        let url = url::Url::parse("https://example.com/").unwrap();
        browser.current = Some(desktop_page(&url, None));

        for kind in 0..3 {
            let dom = crate::dom::Dom::parse_document(
                "<p id=message>current frame</p><form><input name=query value=hello></form>",
            );
            let rendered = http::render_arena(
                &dom,
                &url,
                crate::layout2::Viewport {
                    width: 640.0,
                    height: 480.0,
                },
                1.0,
                None,
                &Default::default(),
            );
            let form_count = rendered.forms.len();
            let semantic_count = rendered.semantics.nodes.len();
            assert!(form_count > 0 && semantic_count > 0);
            let expected_layout = Arc::downgrade(&rendered.layout);
            let outcome = crate::js::Outcome {
                errors: vec!["script error".into()],
                elapsed: std::time::Duration::from_millis(12),
                modules_skipped: 2,
                panicked: true,
                fetches: 3,
                console: vec!["console line".into()],
                rendered: Some(Box::new(rendered)),
                animation_frame: true,
                before_dom_content_loaded: false,
                referrer_policy: Some(crate::referrer_policy::ReferrerPolicy::Origin),
            };
            let event = match kind {
                0 => crate::js::PageEvt::Updated {
                    html: "updated".into(),
                    outcome,
                },
                1 => crate::js::PageEvt::Patched {
                    patches: Vec::new(),
                    outcome,
                },
                _ => crate::js::PageEvt::Static {
                    html: "settled".into(),
                    outcome,
                },
            };
            assert!(browser.handle_page_event(event));

            let page = browser.current_page().unwrap();
            assert!(!page.static_render_invalidated(), "kind {kind}");
            let FetchedDocument::Http(response) = &page.document else {
                panic!("expected current HTTP response")
            };
            assert!(std::ptr::eq(
                response.rendered.as_deref().unwrap(),
                page.rendered_page().unwrap()
            ));
            let page = page.rendered_page().unwrap();
            assert!(std::ptr::eq(
                expected_layout.as_ptr(),
                Arc::as_ptr(&page.layout)
            ));
            assert_eq!(page.forms.len(), form_count);
            assert_eq!(page.semantics.nodes.len(), semantic_count);
            assert_eq!(Arc::strong_count(&page.layout), 1, "kind {kind}");
            let diagnostic = browser.last_js_outcome().unwrap();
            assert!(diagnostic.rendered.is_none(), "kind {kind}");
            assert_eq!(diagnostic.errors, ["script error"]);
            assert_eq!(diagnostic.elapsed, std::time::Duration::from_millis(12));
            assert_eq!(diagnostic.modules_skipped, 2);
            assert!(diagnostic.panicked);
            assert_eq!(diagnostic.fetches, 3);
            assert_eq!(diagnostic.console, ["console line"]);
            assert!(diagnostic.animation_frame);
            assert_eq!(
                diagnostic.referrer_policy,
                Some(crate::referrer_policy::ReferrerPolicy::Origin)
            );
        }

        // A genuine static source-input change invalidates the old render.
        // An authoritative render subsequently delivered for that input
        // satisfies the request even if it reuses the same layout data.
        let transferred = browser
            .current_page()
            .unwrap()
            .rendered_page()
            .unwrap()
            .clone();
        assert!(browser.apply_same_document_history_update("https://example.com/changed", true));
        assert!(browser.current_page().unwrap().static_render_invalidated());
        assert!(browser.handle_page_event(crate::js::PageEvt::Static {
            html: "settled at the new address".into(),
            outcome: crate::js::Outcome {
                rendered: Some(Box::new(transferred)),
                ..Default::default()
            },
        }));
        assert!(!browser.current_page().unwrap().static_render_invalidated());

        // An event without a new rendering retains the current presentation.
        let previous = Arc::downgrade(
            &browser
                .current_page()
                .unwrap()
                .rendered_page()
                .unwrap()
                .layout,
        );
        assert!(browser.handle_page_event(crate::js::PageEvt::Patched {
            patches: Vec::new(),
            outcome: Default::default(),
        }));
        assert!(std::ptr::eq(
            previous.as_ptr(),
            Arc::as_ptr(
                &browser
                    .current_page()
                    .unwrap()
                    .rendered_page()
                    .unwrap()
                    .layout
            )
        ));
        assert_eq!(
            browser.link_initiator().unwrap().referrer_policy,
            crate::referrer_policy::ReferrerPolicy::Origin
        );
    }

    #[test]
    fn a_static_actor_event_makes_the_render_final() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        browser.current = Some(BrowserPage {
            target: Link::Http(url::Url::parse("https://example.com/").unwrap()),
            fallback_http: false,
            document: FetchedDocument::Internal(Vec::new()),
            status: String::from("Ready"),
            rendered: None,
            rendered_revision: 1,
            static_render_invalidated: false,
            revision: 1,
        });
        assert!(!browser.page_render_is_final());

        assert!(browser.handle_page_event(crate::js::PageEvt::Static {
            html: String::from("<p>settled</p>"),
            outcome: Default::default(),
        }));
        assert!(
            browser.page_render_is_final(),
            "the actor retired itself, so nothing further can arrive"
        );
    }

    #[test]
    fn a_document_that_gets_no_actor_is_final_as_it_commits() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));

        // Internal gemtext never starts a resident actor, so its first render
        // is its last; a driver must not have to guess that from a clock.
        browser.begin_internal_gemtext(
            Link::Http(url::Url::parse("about:help").unwrap()),
            b"= Help\n".to_vec(),
            NavigationIntent::New,
        );
        assert!(!browser.page_is_live());
        assert!(browser.page_render_is_final());

        // A navigation reopens the question for the new document. This runtime
        // is never driven, so the fetch task is dropped before it can reach the
        // network — a unit test must not probe a live site.
        browser.begin_fetch(
            Link::Http(url::Url::parse("https://example.com/").unwrap()),
            false,
            NavigationIntent::New,
        );
        assert!(!browser.page_render_is_final());
    }

    #[test]
    fn stopping_leaves_nothing_to_wait_for() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        let generation = browser.generation;
        browser.pending = Some(PendingNavigation {
            generation,
            target: Link::Http(url::Url::parse("https://example.com/").unwrap()),
            fallback_http: false,
            intent: NavigationIntent::New,
        });

        assert!(browser.stop());
        assert!(
            browser.page_render_is_final(),
            "a stopped document's fetch, actor, and refresh timer are all gone"
        );
    }

    #[test]
    fn an_unparsable_address_leaves_nothing_to_wait_for() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));

        assert!(browser.begin_address("not a valid address", NavigationIntent::New));
        assert!(
            browser.page_render_is_final(),
            "an address that never became a fetch can never produce a render"
        );
    }

    #[test]
    fn a_failed_fetch_leaves_nothing_to_wait_for() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        let generation = browser.generation;
        browser.pending = Some(PendingNavigation {
            generation,
            target: Link::Http(url::Url::parse("https://example.com/").unwrap()),
            fallback_http: false,
            intent: NavigationIntent::New,
        });

        assert!(browser.finish_fetch(generation, Err(String::from("connection reset"))));
        assert!(
            browser.page_render_is_final(),
            "a document that never committed cannot render again"
        );
    }

    #[test]
    fn animation_frame_rounds_are_distinguished_from_content_changes() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640., 480.));
        let (commands, _receiver) = tokio::sync::mpsc::channel(16);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(commands));
        let generation = browser.generation;
        let epoch = browser.live_page_epoch;
        let update = |animation_frame| CoreEvent::Page {
            generation,
            epoch,
            event: crate::js::PageEvt::Updated {
                html: String::new(),
                outcome: crate::js::Outcome {
                    animation_frame,
                    ..Default::default()
                },
            },
        };
        // Headless capture waits for a document to stop changing; CSS
        // animation frames alone never let it settle otherwise.
        runtime.block_on(browser.tx.send(update(true))).unwrap();
        assert!(browser.process_async_events().invalidated);
        assert!(browser.animation_frames_only());
        runtime.block_on(browser.tx.send(update(false))).unwrap();
        browser.process_async_events();
        assert!(!browser.animation_frames_only());
        browser.process_async_events();
        assert!(!browser.animation_frames_only(), "an empty round");
    }

    #[test]
    fn page_requested_viewport_scroll_updates_presentation_without_navigation() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640., 480.));
        let generation = browser.generation;
        browser.interaction.scroll = CssPoint::new(10., 500.);
        assert!(browser.handle_page_event(crate::js::PageEvt::ViewportScrolled { x: 10., y: 0. }));
        assert_eq!(browser.interaction.scroll, CssPoint::new(10., 0.));
        assert_eq!(browser.generation, generation);
        assert!(!browser.handle_page_event(crate::js::PageEvt::ViewportScrolled { x: 10., y: 0. }));
    }

    #[test]
    fn page_originated_horizontal_scroll_invalidates_the_cached_display_list() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        browser.current = Some(BrowserPage {
            target: Link::Http(url::Url::parse("https://example.com/").unwrap()),
            fallback_http: false,
            document: FetchedDocument::Internal(Vec::new()),
            status: String::from("Ready"),
            rendered: None,
            rendered_revision: 7,
            static_render_invalidated: false,
            revision: 7,
        });

        assert!(browser.handle_page_event(crate::js::PageEvt::Scrolled {
            node: 17,
            top: 0.0,
            left: 100.0,
        }));
        assert_eq!(browser.current.as_ref().unwrap().revision, 8);
        assert_eq!(
            browser.interaction().nested_scroll.get(&17),
            Some(&CssPoint::new(100.0, 0.0))
        );

        // A duplicate notification changes no pixels and must not churn the
        // retained desktop layout cache.
        assert!(!browser.handle_page_event(crate::js::PageEvt::Scrolled {
            node: 17,
            top: 0.0,
            left: 100.0,
        }));
        assert_eq!(browser.current.as_ref().unwrap().revision, 8);
    }

    #[test]
    fn address_parser_preserves_protocol_and_web_fallback_intent() {
        let (web, fallback) = parse_navigation_target("example.com").unwrap();
        assert!(matches!(web, Link::Http(_)));
        assert!(fallback);

        let (gemini, fallback) = parse_navigation_target("gemini://geminiprotocol.net/").unwrap();
        assert!(matches!(gemini, Link::Gemini(_)));
        assert!(!fallback);

        let (gopher, fallback) = parse_navigation_target("example.com:70").unwrap();
        assert!(matches!(gopher, Link::Gopher(_)));
        assert!(!fallback);

        let path = std::env::temp_dir().join("IdleHeart.png");
        let (local, fallback) = parse_navigation_target(path.to_str().unwrap()).unwrap();
        assert!(!fallback);
        assert!(
            matches!(local, Link::Http(url) if url.to_file_path().ok().as_ref() == Some(&path))
        );
        let (file_url, fallback) = parse_navigation_target("file:///tmp/IdleHeart.png").unwrap();
        assert!(!fallback);
        assert!(matches!(file_url, Link::Http(url) if url.scheme() == "file"));

        assert!(matches!(
            parse_navigation_target("telnet://example.com"),
            Ok((
                Link::Telnet {
                    port: 23,
                    tls: false,
                    ..
                },
                false
            ))
        ));
        let (whois, fallback) =
            parse_navigation_target("WHOIS://[::1]:4343/%65xample.com#local").unwrap();
        assert!(!fallback);
        assert!(
            matches!(whois, Link::OneShot(url) if url.host == "::1" && url.query == "example.com")
        );
        assert!(parse_navigation_target("WHOIS://host:bad/query").is_err());
        let action = crate::rdap::action("example.com").unwrap();
        assert_eq!(
            parse_navigation_target(&action.to_string()).unwrap(),
            (action, false)
        );
    }

    #[test]
    fn video_players_load_in_the_browser() {
        // Media plays inline: YouTube watch pages are ordinary pages, and a
        // typed address keeps its query as typed.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        browser.handle_action(UserAction::Navigate(String::from(
            "youtube.com/watch?v=typed123",
        )));
        assert!(browser.snapshot().loading);
        assert!(browser.take_external_media().is_none());
        let (target, fallback) = parse_navigation_target("youtube.com/watch?v=typed123").unwrap();
        assert!(fallback);
        assert_eq!(
            target,
            Link::Http(url::Url::parse("https://youtube.com/watch?v=typed123").unwrap())
        );
        let (target, _) = parse_navigation_target("example.com").unwrap();
        assert_eq!(
            target,
            Link::Http(url::Url::parse("https://example.com/").unwrap())
        );
        browser.handle_action(UserAction::Activate(Link::Http(
            url::Url::parse("https://youtu.be/clicked123?si=share").unwrap(),
        )));
        assert!(browser.snapshot().loading);
        assert!(browser.take_external_media().is_none());
    }

    #[test]
    fn media_activation_carries_the_source_page_referrer_and_keeps_it_live() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        let source = url::Url::parse("https://www.example.test/album/123").unwrap();
        browser.current = Some(BrowserPage {
            target: Link::Http(source.clone()),
            fallback_http: false,
            document: FetchedDocument::Internal(Vec::new()),
            status: String::from("Ready"),
            rendered: None,
            rendered_revision: 1,
            static_render_invalidated: false,
            revision: 1,
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));

        for target in [
            "https://cdn.example.test/video.mp4",
            "https://cdn.example.test/audio.ogg",
        ] {
            let target = url::Url::parse(target).unwrap();
            let outcome = browser.handle_action(UserAction::Activate(Link::Media(target.clone())));
            assert!(outcome.invalidated);
            assert!(!outcome.loading_retired);
            assert_eq!(
                browser.take_external_media(),
                Some((target, Some(source.clone())))
            );
            assert!(browser.page_is_live());
            assert!(!browser.snapshot().loading);
            assert_eq!(
                browser.current_page().unwrap().target(),
                &Link::Http(source.clone())
            );
            assert!(
                rx.try_recv().is_err(),
                "external playback must not click the page player"
            );
            assert!(browser.back.is_empty());
        }

        browser.open_internal_gemtext("about:help", Vec::new());
        let target = url::Url::parse("https://cdn.example.test/video.mp4").unwrap();
        browser.handle_action(UserAction::Activate(Link::Media(target.clone())));
        assert_eq!(browser.take_external_media(), Some((target, None)));
    }

    #[tokio::test]
    async fn native_touch_backlog_keeps_samples_and_release_barriers() {
        use crate::touch::{TouchInput, TouchPhase};
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(640., 480.));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        let samples = [
            (2, TouchPhase::Down, 0.),
            (2, TouchPhase::Move, 1.),
            (2, TouchPhase::Move, 2.),
            (3, TouchPhase::Down, 0.),
            (2, TouchPhase::Move, 3.),
            (2, TouchPhase::Move, 4.),
            (3, TouchPhase::Move, 5.),
            (2, TouchPhase::Up, 4.),
            (3, TouchPhase::Cancel, 5.),
        ];
        for (id, phase, x) in samples {
            browser.handle_action(UserAction::PageTouch(TouchInput {
                id,
                phase,
                node: Some(42),
                position: CssPoint::new(x, 20.),
                metadata: Default::default(),
                pressure: 0.5,
                primary: id == 2,
                mouse: false,
                tap: false,
            }));
        }
        let mut delivered = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while delivered.len() < samples.len() {
                browser.process_async_events();
                if let Ok(crate::js::PageCmd::Touch(input)) = rx.try_recv() {
                    delivered.push((input.id, input.phase, input.position.x));
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(delivered, samples);
    }

    #[tokio::test]
    async fn native_pointer_metadata_survives_controller_delivery() {
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        let metadata = crate::js::PointerMetadata {
            screen: Some((-120.5, 233.25)),
            modifiers: Modifiers {
                shift: true,
                control: true,
                alt: false,
                meta: true,
            },
            ..Default::default()
        };
        browser.handle_action(UserAction::PageHover {
            actor: Some(42),
            position: CssPoint::new(10.5, 20.25),
            metadata,
        });
        assert!(
            matches!(rx.try_recv().unwrap(), crate::js::PageCmd::Hover { node:Some(42), x:10.5, y:20.25, metadata:m } if m==metadata)
        );
        for pressed in [true, false] {
            browser.handle_action(UserAction::PagePointerButton {
                actor: Some(42),
                position: CssPoint::new(10.5, 20.25),
                pressed,
                button: 2,
                metadata,
            });
            assert!(
                matches!(rx.try_recv().unwrap(), crate::js::PageCmd::PointerButton { node:Some(42), x:10.5, y:20.25, pressed:p, button:2, metadata:m } if p==pressed && m==metadata)
            );
        }
        browser.handle_action(UserAction::InputModifiers(metadata.modifiers));
        assert!(
            matches!(rx.try_recv().unwrap(), crate::js::PageCmd::InputModifiers(m) if m==metadata.modifiers)
        );
        assert_eq!(metadata.modifier_bits(), 11);
    }

    #[tokio::test]
    async fn file_desktop_navigation_distinguishes_user_input_from_document_requests() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Idle Heart.PNG");
        std::fs::write(&path, include_bytes!("../assets/IdleHeart30.png")).unwrap();
        let target = url::Url::from_file_path(&path).unwrap();
        let mut browser = BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            CssSize::new(640.0, 480.0),
        );
        let remote = Link::Http(url::Url::parse("https://example.test/").unwrap());
        browser.current = Some(BrowserPage {
            target: remote.clone(),
            fallback_http: false,
            document: FetchedDocument::Internal(Vec::new()),
            status: "Ready".into(),
            rendered: None,
            rendered_revision: 1,
            static_render_invalidated: false,
            revision: 1,
        });
        browser.activate(Link::Http(target.clone()));
        assert!(!browser.snapshot().loading);
        assert!(
            browser
                .snapshot()
                .status
                .contains("Local file navigation blocked")
        );
        for event in [
            crate::js::PageEvt::Navigate(target.to_string(), None),
            crate::js::PageEvt::Replace(target.to_string(), None),
            crate::js::PageEvt::Reload(target.to_string()),
        ] {
            browser.handle_page_event(event);
            assert!(!browser.snapshot().loading);
            assert_eq!(browser.current_page().unwrap().target, remote);
        }
        // The exact desktop CLI path -> Navigate route is a user grant.
        browser.handle_action(UserAction::Navigate(path.display().to_string()));
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                browser.process_async_events();
                if !browser.snapshot().loading {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let page = browser.current_page().unwrap();
        assert_eq!(
            page.target,
            Link::Http(target.clone()),
            "{}",
            browser.snapshot().status
        );
        let FetchedDocument::Http(response) = &page.document else {
            panic!("file image document")
        };
        assert_eq!(response.url, target);
        assert_eq!(response.content_type, "text/html; charset=utf-8");
        assert!(
            page.rendered_page().is_some(),
            "local image has a graphical document"
        );
        browser.open_internal_gemtext("about:bookmarks", Vec::new());
        browser.activate(Link::Http(target));
        assert!(
            browser.snapshot().loading,
            "trusted bookmarks remain a user grant"
        );
        browser.stop();
    }

    #[test]
    fn spa_history_watch_update_preserves_the_page() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        let source =
            url::Url::parse("https://www.youtube.com/results?search_query=squirrels").unwrap();
        browser.current = Some(BrowserPage {
            target: Link::Http(source.clone()),
            fallback_http: false,
            document: FetchedDocument::Internal(Vec::new()),
            status: String::from("Ready"),
            rendered: None,
            rendered_revision: 1,
            static_render_invalidated: false,
            revision: 1,
        });
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));

        assert!(
            browser.handle_page_event(crate::js::PageEvt::HistoryUpdate {
                url: String::from("https://www.youtube.com/watch?v=spa123"),
                replace: false,
            })
        );

        assert!(
            browser.page_is_live(),
            "pushState must retain the Document realm"
        );
        assert!(
            !browser.snapshot().loading,
            "pushState must not start a fetch"
        );
        assert_eq!(
            browser.snapshot().address,
            "https://www.youtube.com/watch?v=spa123"
        );
        assert!(browser.take_external_media().is_none());
        assert_eq!(
            browser.current_page().map(|page| page.target.clone()),
            Some(Link::Http(
                url::Url::parse("https://www.youtube.com/watch?v=spa123").unwrap()
            ))
        );
        let _ = source;
    }

    #[test]
    fn the_live_page_learns_the_session_history_size() {
        // HTML #script-closable: window.close() needs the top-level
        // traversable's session history size, which only the frontend has.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        browser.current = Some(BrowserPage {
            target: Link::Http(url::Url::parse("https://example.test/start").unwrap()),
            fallback_http: false,
            document: FetchedDocument::Internal(Vec::new()),
            status: "Ready".into(),
            rendered: None,
            rendered_revision: 0,
            static_render_invalidated: false,
            revision: 1,
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        // As `attach_live_page` marks a newly attached page.
        browser.session_history_unsent = true;
        browser.process_async_events();
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::SessionHistory {
                index: 0,
                length: 1,
                applied: 0
            })
        ));
        browser.process_async_events();
        assert!(rx.try_recv().is_err(), "an unchanged size is not resent");
        browser.handle_page_event(crate::js::PageEvt::HistoryUpdate {
            url: String::from("https://example.test/pushed"),
            replace: false,
        });
        browser.process_async_events();
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::SessionHistory {
                index: 1,
                length: 2,
                applied: 1
            })
        ));
        // A same-document traversal moves the index, not the length.
        browser.handle_page_event(crate::js::PageEvt::HistoryTraverse { delta: -1 });
        while let Ok(command) = rx.try_recv() {
            assert!(
                matches!(
                    command,
                    crate::js::PageCmd::TraverseHistory { .. } | crate::js::PageCmd::Scroll { .. }
                ),
                "{command:?}"
            );
        }
        browser.process_async_events();
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::SessionHistory {
                index: 0,
                length: 2,
                applied: 1
            })
        ));
    }

    #[test]
    fn script_history_delta_keeps_the_live_document_and_intermediate_entries() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        browser.current = Some(BrowserPage {
            target: Link::Http(url::Url::parse("https://example.test/start").unwrap()),
            fallback_http: false,
            document: FetchedDocument::Internal(Vec::new()),
            status: "Ready".into(),
            rendered: None,
            rendered_revision: 0,
            static_render_invalidated: false,
            revision: 1,
        });
        for n in 1..=3 {
            browser.interaction.scroll.y = n as f32 * 10.0;
            browser.apply_same_document_history_update(&format!("https://example.test/{n}"), false);
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        browser.handle_page_event(crate::js::PageEvt::HistoryTraverse { delta: -2 });
        assert_eq!(browser.snapshot().address, "https://example.test/1");
        assert_eq!(
            browser.interaction.scroll.y, 30.0,
            "the actor decides whether to scroll"
        );
        assert!(browser.page_is_live() && browser.pending.is_none());
        assert_eq!((browser.back.len(), browser.forward.len()), (1, 2));
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::TraverseHistory {
                delta: -2,
                fallback_scroll: (0., 20.),
                ..
            })
        ));
        assert!(rx.try_recv().is_err(), "no unconditional Scroll");
        browser.handle_page_event(crate::js::PageEvt::ViewportScrolled { x: 0., y: 20. });
        assert_eq!(browser.interaction.scroll.y, 20.0);
        browser.handle_page_event(crate::js::PageEvt::HistoryTraverse { delta: i32::MIN });
        assert_eq!(browser.snapshot().address, "https://example.test/1");
        browser.handle_page_event(crate::js::PageEvt::HistoryTraverse { delta: 2 });
        assert_eq!(browser.snapshot().address, "https://example.test/3");
        assert_eq!((browser.back.len(), browser.forward.len()), (3, 0));
        while rx.try_recv().is_ok() {}
        browser.handle_page_event(crate::js::PageEvt::HistoryMove { delta: -2 });
        assert_eq!(browser.snapshot().address, "https://example.test/1");
        assert_eq!((browser.back.len(), browser.forward.len()), (1, 2));
        assert!(
            rx.try_recv().is_err(),
            "a committed move must not echo to the actor"
        );
    }

    #[test]
    fn fragment_navigation_and_history_keep_the_document_and_scroll() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(640.0, 480.0));
        let url = url::Url::parse("https://example.test/page").unwrap();
        browser.current = Some(BrowserPage {
            target: Link::Http(url.clone()),
            fallback_http: false,
            document: FetchedDocument::Internal(Vec::new()),
            status: String::from("Ready"),
            rendered: None,
            rendered_revision: 0,
            static_render_invalidated: false,
            revision: 1,
        });
        browser.interaction.scroll.y = 80.0;
        browser.handle_action(UserAction::Activate(Link::Http(
            url.join("#chapter").unwrap(),
        )));
        assert!(browser.pending.is_none());
        assert_eq!(browser.take_fragment_request().as_deref(), Some("chapter"));
        assert_eq!(
            browser.snapshot().address,
            "https://example.test/page#chapter"
        );
        browser.interaction.scroll.y = 360.0;
        browser.handle_action(UserAction::Activate(Link::Http(
            url.join("#chapter").unwrap(),
        )));
        assert_eq!(
            browser.back.len(),
            1,
            "repeated fragment replaces its entry"
        );
        let generation = browser.document_generation();
        browser.handle_action(UserAction::Back);
        assert_eq!(browser.snapshot().address, url.as_str());
        assert_eq!(browser.interaction.scroll.y, 80.0);
        browser.handle_action(UserAction::Forward);
        assert_eq!(browser.interaction.scroll.y, 360.0);
        assert_eq!(browser.document_generation(), generation);
        assert!(browser.pending.is_none());
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        browser.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        browser.handle_action(UserAction::Activate(Link::Http(
            url.join("#other").unwrap(),
        )));
        assert!(
            matches!(rx.try_recv(), Ok(crate::js::PageCmd::NavigateFragment { url, replace:false }) if url.ends_with("#other"))
        );
        assert!(browser.page_is_live() && browser.pending.is_none());
    }

    #[test]
    fn async_fetch_completion_uses_the_explicit_invalidation_hook() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                )
                .unwrap();
        });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (wake_tx, wake_rx) = mpsc::channel();
        let mut browser = BrowserController::new(
            runtime.handle().clone(),
            move || {
                let _ = wake_tx.send(());
            },
            CssSize::new(800.0, 600.0),
        );
        browser.handle_action(UserAction::Navigate(format!("http://{address}/")));

        wake_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(browser.process_async_events().invalidated);
        assert!(!browser.snapshot().loading);
        assert!(matches!(
            browser.current_page().map(|page| &page.document),
            Some(FetchedDocument::Http(_))
        ));
        server.join().unwrap();
    }

    #[test]
    fn successful_navigation_commits_back_and_forward_only_on_arrival() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(800.0, 600.0));
        let target = |host: &str| {
            Link::Gopher(gopher::GopherUrl {
                host: host.to_string(),
                port: 70,
                tls: false,
                item_type: '1',
                query: None,
                gopher_plus: None,
                ask: None,
                selector: Vec::new(),
            })
        };
        let arrive = |browser: &mut BrowserController,
                      generation: u64,
                      target: Link,
                      intent: NavigationIntent| {
            browser.pending = Some(PendingNavigation {
                generation,
                target,
                fallback_http: false,
                intent,
            });
            assert!(browser.finish_fetch(
                generation,
                Ok(FetchedDocument::Gopher(vec![generation as u8].into()))
            ));
        };

        arrive(
            &mut browser,
            1,
            target("one.example"),
            NavigationIntent::New,
        );
        arrive(
            &mut browser,
            2,
            target("two.example"),
            NavigationIntent::New,
        );
        assert!(browser.snapshot().can_go_back);
        assert!(!browser.snapshot().can_go_forward);

        // Location.replace() commits the destination in the current slot: the
        // replaced intermediary never grows the back trail.
        arrive(
            &mut browser,
            3,
            target("replacement.example"),
            NavigationIntent::Replace,
        );
        assert_eq!(browser.back.len(), 1);
        assert_eq!(
            browser.current_page().unwrap().address(),
            "gopher://replacement.example/1"
        );

        // Merely beginning travel leaves the trail intact; successful arrival
        // is the commit point, matching the terminal browser's failure-safe
        // history behavior.
        browser.pending = Some(PendingNavigation {
            generation: 4,
            target: target("one.example"),
            fallback_http: false,
            intent: NavigationIntent::Traverse(-1),
        });
        assert!(browser.snapshot().can_go_back);
        assert!(browser.finish_fetch(4, Ok(FetchedDocument::Gopher(vec![4].into()))));
        assert!(!browser.snapshot().can_go_back);
        assert!(browser.snapshot().can_go_forward);
        assert_eq!(
            browser.current_page().unwrap().address(),
            "gopher://one.example/1"
        );
    }

    #[tokio::test]
    async fn gemini_image_handoff_keeps_encoded_path_and_completion_notice() {
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        let url = gemini::GeminiUrl::new("127.0.0.8", 1, "/dir/%2e/image.png");
        browser.begin_fetch(Link::Gemini(url.clone()), false, NavigationIntent::New);
        browser.task.take().unwrap().abort();
        let mut response = gemini::Response::new(url.clone(), 20, "image/png".into());
        response.body = include_bytes!("../assets/IdleHeart30.png").to_vec();
        response.notice = Some("Incomplete response".into());
        let status = response.status_text();
        browser
            .tx
            .send(CoreEvent::GeminiImage {
                generation: browser.generation,
                url: url.clone(),
                response: Box::new(gemini::image_response(response).unwrap()),
                status,
            })
            .await
            .unwrap();
        browser.process_async_events();
        assert_eq!(browser.current_page().unwrap().target(), &Link::Gemini(url));
        assert!(browser.snapshot().status.contains("Incomplete"));
        assert!(
            matches!(&browser.current_page().unwrap().document, FetchedDocument::Http(r) if r.body.starts_with(b"<!doctype html>"))
        );
    }

    #[tokio::test]
    async fn gemini_controller_prompts_final_urls_progress_errors_and_history() {
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        let original = gemini::GeminiUrl::new("127.0.0.8", 1, "/original");
        browser.begin_fetch(Link::Gemini(original.clone()), false, NavigationIntent::New);
        browser.task.take().unwrap().abort();
        let final_url = gemini::GeminiUrl::new("127.0.0.8", 1, "/final/page");
        let mut response = gemini::Response::new(final_url.clone(), 20, "text/gemini".into());
        response.body = b"# Heading\n=> sibling Relative link\n".to_vec();
        response.finished = false;
        assert!(browser.update_gemini(browser.generation, response.clone()));
        assert_eq!(
            browser.current_page().unwrap().address(),
            final_url.to_string()
        );
        let doc = crate::render::documents::document(browser.current_page().unwrap()).unwrap();
        assert_eq!(
            doc.lines[1].link,
            Some(Link::Gemini(gemini::GeminiUrl::new(
                "127.0.0.8",
                1,
                "/final/sibling"
            )))
        );
        browser.reply_view_action("alt", Some(true));
        response.finished = true;
        browser.update_gemini(browser.generation, response);
        assert!(browser.back.is_empty());
        browser.begin_fetch(Link::Gemini(original.clone()), false, NavigationIntent::New);
        browser.task.take().unwrap().abort();
        browser.update_gemini(
            browser.generation,
            gemini::Response::new(original.clone(), 11, "Password".into()),
        );
        assert!(browser.prompt().unwrap().sensitive);
        browser.submit_prompt("private value");
        browser.task.take().unwrap().abort();
        assert!(!browser.snapshot().address.contains("private"));
        let secret = original.with_input("private value", true).unwrap();
        browser.update_gemini(
            browser.generation,
            gemini::Response::new(secret, 51, "Not found".into()),
        );
        assert!(browser.prompt().is_none());
        let doc = crate::render::documents::document(browser.current_page().unwrap()).unwrap();
        assert_eq!(doc.lines[0].text, "Not found");
        assert!(!browser.snapshot().address.contains('?'));
        browser.begin_history(false);
        let page = browser.current_page().unwrap();
        assert_eq!(page.address(), final_url.to_string());
        let FetchedDocument::Gemini(response) = &page.document else {
            panic!("Gemini history lost")
        };
        assert!(response.view.show_alt);
        assert!(browser.task.is_none());
    }

    #[test]
    fn internal_documents_use_the_normal_back_and_forward_trail() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(800.0, 600.0));

        browser.open_internal_gemtext("about:help", b"# help".to_vec());
        browser.open_internal_gemtext("about:status", b"# status".to_vec());
        assert!(browser.snapshot().can_go_back);

        browser.handle_action(UserAction::Back);
        let page = browser.current_page().expect("back commits synchronously");
        assert_eq!(page.address(), "about:help");
        assert!(matches!(&page.document, FetchedDocument::Internal(source) if source == b"# help"));

        browser.handle_action(UserAction::Forward);
        let page = browser
            .current_page()
            .expect("forward commits synchronously");
        assert_eq!(page.address(), "about:status");
        assert!(
            matches!(&page.document, FetchedDocument::Internal(source) if source == b"# status")
        );
    }

    #[tokio::test]
    async fn filtered_window_retires_only_the_matching_opening() {
        let mut browser = BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            CssSize::new(800., 600.),
        );
        let pending = |generation| PendingNavigation {
            generation,
            target: Link::Http(url::Url::parse("https://publisher.test/story").unwrap()),
            fallback_http: false,
            intent: NavigationIntent::New,
        };
        browser.generation = 2;
        browser.pending = Some(pending(2));
        assert!(!browser.finish_filtered_window(1));
        assert!(browser.pending.is_some() && !browser.take_close_request());
        assert!(browser.finish_filtered_window(2));
        assert!(browser.pending.is_none() && browser.take_close_request());
        assert!(!browser.finish_filtered_window(2));
        assert!(!browser.take_close_request());

        // A committed document must survive even a matching failure.
        browser.generation = 3;
        browser.pending = Some(pending(3));
        let url = url::Url::parse("about:blank").unwrap();
        assert!(browser.finish_fetch(
            3,
            Ok(FetchedDocument::Http(Box::new(http::blank_response(&url))))
        ));
        browser.generation = 4;
        browser.pending = Some(pending(4));
        assert!(browser.finish_filtered_window(4));
        assert!(!browser.take_close_request());
    }

    #[test]
    fn navigation_retires_loading_without_reidentifying_the_visible_document() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut browser =
            BrowserController::new(runtime.handle().clone(), || {}, CssSize::new(800.0, 600.0));
        let target = |host: &str| {
            Link::Gopher(gopher::GopherUrl {
                host: host.to_string(),
                port: 70,
                tls: false,
                item_type: '1',
                query: None,
                gopher_plus: None,
                ask: None,
                selector: Vec::new(),
            })
        };
        browser.generation = 1;
        browser.pending = Some(PendingNavigation {
            generation: 1,
            target: target("old.example"),
            fallback_http: false,
            intent: NavigationIntent::New,
        });
        assert!(browser.finish_fetch(1, Ok(FetchedDocument::Gopher(vec![1].into()))));
        assert_eq!(browser.document_generation(), 1);

        let outcome = browser.handle_action(UserAction::Activate(target("next.example")));
        assert!(outcome.loading_retired);
        assert_eq!(
            browser.document_generation(),
            1,
            "starting navigation must leave the frozen document's identity intact"
        );
        assert_eq!(
            browser.current_page().unwrap().address(),
            "gopher://old.example/1"
        );

        let generation = browser.pending.as_ref().unwrap().generation;
        assert!(browser.finish_fetch(generation, Err(String::from("offline"))));
        assert_eq!(browser.document_generation(), 1);
        assert_eq!(
            browser.current_page().unwrap().address(),
            "gopher://old.example/1"
        );
    }
}

#[cfg(test)]
mod finger_tests {
    use super::*;
    use crate::finger::Reply;
    fn reply(text: &str, finished: bool) -> Reply {
        Reply {
            body: text.as_bytes().to_vec(),
            finished,
            notice: None,
        }
    }
    fn start(browser: &mut BrowserController, name: &str, intent: NavigationIntent) {
        browser.generation += 1;
        browser.pending = Some(PendingNavigation {
            generation: browser.generation,
            target: Link::OneShot(
                oneshot::OneShotUrl::parse(&format!("finger://example.test/{name}")).unwrap(),
            ),
            fallback_http: false,
            intent,
        });
        browser.task = Some(tokio::spawn(std::future::pending()));
    }
    #[tokio::test]
    async fn finger_stream_history_stop_and_stale_updates() {
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        start(&mut browser, "alice", NavigationIntent::New);
        assert!(browser.update_finger(1, reply("old\r\n", true)));
        start(&mut browser, "bob", NavigationIntent::New);
        assert!(browser.update_finger(2, reply("partial\r\n", false)));
        assert_eq!(browser.back.len(), 1);
        assert!(browser.pending.is_some() && browser.task.is_some());
        assert!(!browser.render_is_final);
        let revision = browser.current.as_ref().unwrap().revision;
        assert!(browser.update_finger(2, reply("partial\r\nmore\r\n", false)));
        assert_eq!(browser.back.len(), 1);
        assert!(browser.current.as_ref().unwrap().revision > revision);
        assert!(browser.stop());
        assert!(!browser.update_finger(2, reply("late", true)));
        let FetchedDocument::Finger(page) = &browser.current.as_ref().unwrap().document else {
            panic!()
        };
        assert_eq!(page.reply.body, b"partial\r\nmore\r\n");
        assert!(page.reply.notice.as_ref().unwrap().contains("stopped"));
    }
    #[tokio::test]
    async fn finger_reload_retains_one_comparison_and_view_preferences() {
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        start(&mut browser, "alice", NavigationIntent::New);
        browser.update_finger(1, reply("old", true));
        assert!(browser.reply_view_action("wrap", Some(true)));
        for (generation, text) in [(2, "new"), (3, "newest")] {
            start(&mut browser, "alice", NavigationIntent::Reload);
            browser.update_finger(generation, reply(text, false));
            browser.update_finger(generation, reply(text, true));
        }
        assert!(browser.back.is_empty());
        let FetchedDocument::Finger(page) = &browser.current.as_ref().unwrap().document else {
            panic!()
        };
        assert!(page.view.wrap);
        assert_eq!(page.view.previous.as_deref(), Some(b"new".as_slice()));
        assert!(browser.reply_view_action("changes", Some(true)));
        let doc = crate::render::documents::document(browser.current.as_ref().unwrap()).unwrap();
        assert!(doc.lines.iter().any(|line| line.text == "+ newest"));
    }
}

#[cfg(test)]
mod whois_tests {
    use super::*;

    fn target(query: &str) -> Link {
        Link::OneShot(crate::whois::server_target("example.test", query).unwrap())
    }
    fn reply(query: &str, bytes: &[u8], finished: bool) -> crate::whois::Reply {
        let Link::OneShot(url) = target(query) else {
            unreachable!()
        };
        let mut reply = crate::whois::Reply::from_bytes(url, bytes.to_vec());
        reply.finished = finished;
        if !finished {
            reply.hops[0].state = crate::whois::HopState::Receiving;
        }
        reply
    }
    fn start(browser: &mut BrowserController, query: &str, intent: NavigationIntent) {
        browser.generation += 1;
        browser.pending = Some(PendingNavigation {
            generation: browser.generation,
            target: target(query),
            fallback_http: false,
            intent,
        });
        browser.task = Some(tokio::spawn(std::future::pending()));
    }

    #[tokio::test]
    async fn whois_local_sections_keep_the_pending_stream_and_history() {
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        start(&mut browser, "example.com", NavigationIntent::New);
        browser.update_whois(
            1,
            reply(
                "example.com",
                b"Domain Name: example.com\nRegistrar: Early\n",
                false,
            ),
        );
        browser.activate(crate::registration::Section::Raw.action());
        assert!(browser.pending.is_some() && browser.task.is_some());
        assert!(browser.back.is_empty());
        browser.update_whois(
            1,
            reply(
                "example.com",
                b"Domain Name: example.com\nRegistrar: Later\n",
                true,
            ),
        );
        let FetchedDocument::Whois(page) = &browser.current.as_ref().unwrap().document else {
            panic!()
        };
        assert_eq!(page.section, crate::registration::Section::Raw);
        assert!(browser.back.is_empty());
    }

    #[tokio::test]
    async fn rdap_http_navigation_and_typed_links_use_the_record_presenter() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url =
            url::Url::parse(&format!("http://{}/record", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for mime in [
                "application/rdap+json",
                "application/json",
                "application/json",
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).await.unwrap();
                    request.push(byte[0]);
                    assert!(request.len() < 16384);
                }
                requests.push(String::from_utf8(request).unwrap());
                let body = r#"{"objectClassName":"domain","ldhName":"example.test"}"#;
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            requests
        });
        let response = fetch_protocol_interactive(
            &Link::Http(url.clone()),
            false,
            None,
            tokio::sync::watch::channel(WindowEnvironment {
                viewport: CssSize::new(800.0, 600.0),
                viewport_revision: 0,
                device_pixel_ratio: 1.0,
                screen_position: (0, 0),
                fullscreen_supported: false,
                traversable: crate::js::TraversableState::SHOWN,
            })
            .1,
            Default::default(),
            None,
            NavigationIntent::New,
            None,
            "",
            false,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(
            response,
            InteractiveFetch::Document(FetchedDocument::Rdap(_))
        ));
        let response = fetch_protocol(&crate::rdap::direct_action(&url), false, None)
            .await
            .unwrap();
        assert!(matches!(response, FetchedDocument::Rdap(_)));
        let response = fetch_protocol(&Link::Http(url), false, None).await.unwrap();
        assert!(
            matches!(response, FetchedDocument::Http(_)),
            "ordinary JSON keeps its normal HTTP presentation"
        );
        let requests = server.await.unwrap();
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("accept: application/rdap+json")
        );
    }

    #[tokio::test]
    async fn rdap_sections_save_and_reload_preserve_the_received_record() {
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        start(&mut browser, "example.test", NavigationIntent::New);
        let page = crate::rdap::Page::from_response(crate::rdap::tests::response(
            serde_json::json!({"objectClassName":"domain", "ldhName":"example.test"}),
        ));
        let raw = page.raw.clone();
        browser.finish_fetch(1, Ok(FetchedDocument::Rdap(page.clone())));
        assert_eq!(
            browser.current.as_ref().unwrap().target,
            Link::Http(page.url.clone())
        );
        browser.activate(crate::registration::Section::Raw.action());
        assert!(browser.back.is_empty() && browser.pending.is_none() && browser.task.is_none());
        assert!(browser.offer_whois_export(None));
        assert_eq!(browser.download_offer.as_ref().unwrap().body, raw.as_ref());
        start(&mut browser, "example.test", NavigationIntent::Reload);
        browser.finish_fetch(2, Ok(FetchedDocument::Rdap(page)));
        let FetchedDocument::Rdap(page) = &browser.current.as_ref().unwrap().document else {
            panic!()
        };
        assert_eq!(page.section, crate::registration::Section::Raw);
        assert!(browser.back.is_empty());
    }

    #[tokio::test]
    async fn whois_stream_history_stop_and_stale_events() {
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        start(&mut browser, "old", NavigationIntent::New);
        assert!(browser.update_whois(1, reply("old", b"old", true)));
        start(&mut browser, "new", NavigationIntent::New);
        assert!(browser.update_whois(2, reply("new", b"first\n", false)));
        assert_eq!(browser.back.len(), 1);
        assert!(!browser.render_is_final);
        browser.interaction.scroll.y = 20.0;
        browser.whois_encoding(Some(crate::whois::Encoding::Latin1));
        browser.reply_view_action("wrap", Some(true));
        assert!(browser.update_whois(2, reply("new", b"first\nsecond\n", false)));
        assert_eq!(browser.back.len(), 1);
        assert_eq!(browser.interaction.scroll.y, 20.0);
        assert!(browser.pending.is_some() && browser.task.is_some());
        assert!(browser.stop());
        assert!(!browser.update_whois(2, reply("new", b"late", true)));
        let FetchedDocument::Whois(page) = &browser.current.as_ref().unwrap().document else {
            panic!()
        };
        assert_eq!(&*page.reply.hops[0].body, b"first\nsecond\n");
        assert!(page.reply.notice.as_ref().unwrap().contains("stopped"));
        assert_eq!(page.encoding, crate::whois::Encoding::Latin1);
        assert!(page.view.wrap && !page.view.loading);
        assert!(browser.offer_whois_export(Some(1)));
        assert_eq!(
            browser.download_offer.as_ref().unwrap().body,
            b"first\nsecond\n"
        );
    }

    #[tokio::test]
    async fn whois_reload_compares_one_success_and_encoding_does_not_fetch() {
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(800.0, 600.0));
        start(&mut browser, "same", NavigationIntent::New);
        browser.update_whois(1, reply("same", b"old", true));
        browser.whois_encoding(Some(crate::whois::Encoding::Latin1));
        browser.reply_view_action("wrap", Some(true));
        for (generation, bytes) in [(2, b"new".as_slice()), (3, b"newest")] {
            start(&mut browser, "same", NavigationIntent::Reload);
            browser.update_whois(generation, reply("same", bytes, false));
            browser.update_whois(generation, reply("same", bytes, true));
        }
        assert!(browser.back.is_empty());
        assert!(browser.pending.is_none());
        let generation = browser.generation;
        browser.whois_encoding(None);
        assert_eq!(browser.generation, generation);
        assert!(browser.task.is_none());
        browser.reply_view_action("changes", Some(true));
        let doc = crate::render::documents::document(browser.current.as_ref().unwrap()).unwrap();
        assert!(doc.lines.iter().any(|line| line.text == "+ newest"));
        let page = doc.whois.unwrap();
        assert_eq!(&*page.previous.unwrap().hops[0].body, b"new");
        assert!(page.view.wrap);
    }
}

#[cfg(test)]
mod dict_tests {
    use super::*;
    fn target() -> Link {
        Link::Dict(crate::dict::Target::parse("dict://example.test/d:word:*").unwrap())
    }
    fn reply(finished: bool) -> crate::dict::Reply {
        let mut reply = crate::dict::Reply {
            raw: std::sync::Arc::new(b"original\r\n".to_vec()),
            finished,
            complete: finished,
            ..Default::default()
        };
        for db in ["gcide", "wn"] {
            reply.definitions.push(crate::dict::Definition {
                word: "word".into(),
                database: db.into(),
                description: db.into(),
                body: std::sync::Arc::new(format!("{db} definition\n")),
                complete: true,
                content_type: None,
                attachments: Vec::new(),
                skipped: Vec::new(),
            });
        }
        reply
    }
    fn start(browser: &mut BrowserController, generation: u64, intent: NavigationIntent) {
        browser.pending = Some(PendingNavigation {
            generation,
            target: target(),
            fallback_http: false,
            intent,
        });
    }
    #[tokio::test]
    async fn dict_local_actions_stream_reload_and_history_preserve_the_reader() {
        let mut browser = BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            CssSize::new(800.0, 600.0),
        );
        start(&mut browser, 1, NavigationIntent::New);
        assert!(browser.update_dict(1, reply(false)));
        browser.activate(crate::dict::Action::Select(1).link());
        browser.reply_view_action("wrap", Some(false));
        assert!(browser.pending.is_some());
        assert!(browser.back.is_empty());
        browser.update_dict(1, reply(true));
        let FetchedDocument::Dict(page) = &browser.current.as_ref().unwrap().document else {
            panic!()
        };
        assert_eq!(page.selected, 1);
        assert!(!page.view.wrap);
        assert!(browser.offer_whois_export(None));
        assert_eq!(browser.download_offer().unwrap().body, b"original\r\n");
        browser.dismiss_download_offer();
        browser.activate(crate::dict::Action::Section(crate::dict::Section::Raw).link());
        start(&mut browser, 2, NavigationIntent::Reload);
        browser.update_dict(2, reply(true));
        let FetchedDocument::Dict(page) = &browser.current.as_ref().unwrap().document else {
            panic!()
        };
        assert_eq!(page.section, crate::dict::Section::Raw);
        assert_eq!(page.selected, 1);
        browser.open_internal_gemtext("about:help", b"# Help".to_vec());
        start(&mut browser, 3, NavigationIntent::Traverse(-1));
        browser.update_dict(3, reply(true));
        let FetchedDocument::Dict(page) = &browser.current.as_ref().unwrap().document else {
            panic!()
        };
        assert_eq!(page.section, crate::dict::Section::Raw);
        assert_eq!(page.selected, 1);
        assert!(!page.view.wrap);
        assert!(
            !browser.update_dict(1, reply(false)),
            "retired generation ignored"
        );
    }
    #[tokio::test]
    async fn dict_filter_and_stop_preserve_partial_results_without_fetching() {
        let mut browser = BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            CssSize::new(800.0, 600.0),
        );
        start(&mut browser, 1, NavigationIntent::New);
        browser.update_dict(1, reply(false));
        assert!(browser.dict_filter("wn"));
        assert!(browser.pending.is_some());
        browser.stop();
        let FetchedDocument::Dict(page) = &browser.current.as_ref().unwrap().document else {
            panic!()
        };
        assert_eq!(page.filter, "wn");
        assert!(page.reply.finished && !page.reply.complete);
        assert_eq!(page.reply.definitions.len(), 2);
        assert!(page.reply.notice.is_some());
    }
}
