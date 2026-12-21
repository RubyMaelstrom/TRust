//! Application state and the main event loop.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use url::Url;

use crate::telnet::op_option;
use crossterm::event::{
    Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use tokio::sync::mpsc;

use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::Protocol;
use ratatui_image::sliced::SlicedProtocol;

use crate::doc::{Doc, Link};
use crate::gemini::{self, GeminiUrl};
use crate::gopher::{self, GopherUrl};
use crate::http;
use crate::img;
use crate::oneshot;
use crate::telnet;
use crate::ui;

#[path = "app/ranges.rs"]
mod ranges;
#[path = "app/service_windows.rs"]
mod service_windows;

const RESIZE_WRAP_DEBOUNCE: Duration = Duration::from_millis(200);

/// How long the pointer (mouse cursor or keyboard selection) must REST on a
/// new target before the hover dispatch commits (`PageCmd::Hover`). The
/// target-change diff is the load-bearing throttle; this dwell just keeps a
/// fast sweep / arrow-key repeat from dispatching every intermediate stop.
const HOVER_DWELL: Duration = Duration::from_millis(100);

/// What the input field feeds, mirroring GNU telnet's two states: lines go
/// to the remote host, or to the `telnet>` command prompt reached with Ctrl-].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Session,
    Command,
    /// Query entry for a gopher type-7 search, a gemini 1x input, or an
    /// HTML form field (the target lives in `search_target`).
    Search,
    /// In-page find (Ctrl-F) over the open browser doc. The query lives in
    /// `input`; matches/highlights live in `find`.
    Find,
}

/// A navigation the user starts from the terminal's own interface, which
/// leaves a live page listening for beforeunload only once the page allowed
/// it (`PageEvt::UnloadChecked`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Leave {
    Open(String, Option<u16>),
    /// A local file path or `file:` URL.
    Local(String),
    Back,
    Forward,
    Reload,
    /// The browser ends.
    Quit,
}

/// How long the terminal waits for a page to answer whether unloading is
/// canceled before going on without it; an unload prompt waits for the user.
const UNLOAD_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

pub use crate::terminal::{Encoding, InputMode};
type Vt = crate::terminal::Terminal;
fn new_vt(rows: u16, cols: u16) -> Vt {
    Vt::new(rows, cols)
}
#[cfg(test)]
use crate::command::HISTORY_CAP;
use crate::command::{HELP_PAGE, History};

/// The gopherus-style browser state (shared by gopher and gemini): a
/// scrolling viewport with a link cursor constrained to it, and in-RAM
/// back/forward history.
pub struct BrowserView {
    pub doc: Doc,
    /// The selected link's line index (gopher/gemini line model). Always
    /// a visible link when one is on screen; None while no link is in the
    /// viewport.
    pub selected: Option<usize>,
    /// The selected item, as `(row, item)`, on an HTTP laid-out doc. The
    /// HTTP path uses this instead of `selected`; the two are never both
    /// active (a doc is either laid out or not).
    pub sel_item: Option<(usize, usize)>,
    /// The selected item in the PINNED fixed layer, as `(fixed, row, item)`
    /// (`doc.fixed[fixed].rows[row].items[item]`). Mutually exclusive with
    /// `sel_item` — a hover/click is on either the scrolling doc or a pinned
    /// rail. `selected_link` reads it; the renderer highlights it.
    pub sel_fixed: Option<(usize, usize, usize)>,
    /// First visible line/row.
    pub scroll: usize,
    history: Vec<HistEntry>,
    /// Pages backed away from, nearest first at the top. Going back parks
    /// the current doc here; a NEW navigation truncates it (the standard
    /// browser model — you can't go forward to a branch you left).
    forward: Vec<HistEntry>,
}

/// One navigation-trail entry. The trail itself (URL + restore position) is
/// unbounded — an entry is a few hundred bytes — but the heavy parsed `doc`
/// is RETAINED only while the entry is adjacent to the shown page (the top
/// of its stack): one instant step in either direction, everything deeper
/// refetches on travel (the bfcache model, her strict-memory call). The one
/// exemption is a POST result, which can't be honestly refetched (a re-POST
/// double-submits), so its doc stays; its images still drop (`doc_image_keep`)
/// and are refetched on restore.
struct HistEntry {
    navigation: crate::history::Slot,
    same_document_generation: Option<u64>,
    /// Where the page came from — the refetch target once `doc` is evicted.
    url: Link,
    pos: ViewPos,
    scroll: usize,
    /// The doc is a direct POST result (no PRG redirect): never evicted,
    /// never refetched — restoring shows the retained doc, and revive-on-back
    /// is skipped (a GET of the action URL would be a different page).
    post: bool,
    /// The parsed page, while this entry is adjacent (or `post`).
    doc: Option<Doc>,
}

/// An open `<select>` dropdown overlay. It anchors to the field's document
/// position and lists the options for ↑↓/click selection — the real-browser
/// dropdown, replacing the old Enter-cycles-one-option behavior.
pub struct SelectMenu {
    /// The `(form, field)` the chosen value is written back to.
    pub form: usize,
    pub field: usize,
    /// `(label, value)` options, in document order.
    pub options: Vec<(String, String)>,
    /// The highlighted option (committed on Enter/click).
    pub highlight: usize,
    /// First option row shown — kept in sync with `highlight` by the
    /// renderer, and read by the mouse hit-test.
    pub scroll: usize,
    /// The field's document row/column, to place the popup beside it.
    pub anchor_row: usize,
    pub anchor_col: u16,
}

/// In-page find state (Ctrl-F). The query text itself lives in `App.input`
/// (reusing the line editor); this holds the located matches and which one
/// is active. Browser-only — telnet sessions never enter find.
#[derive(Default)]
pub struct FindState {
    /// The lowercased query `matches` was computed for, so a keystroke that
    /// doesn't change the query (a cursor move) skips the rescan and keeps
    /// the active match put.
    last_query: String,
    /// Every match, in document order.
    pub matches: Vec<FindMatch>,
    /// Index into `matches` of the active match — the one scrolled to and
    /// drawn reversed. None when there are no matches.
    pub current: Option<usize>,
}

/// Where a find match lives — every text surface the browser draws.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FindLoc {
    /// The selected node is laid out but hidden by a closed disclosure or
    /// hidden=until-found ancestor. Its position is remeasured after reveal.
    Reveal(usize),
    /// A doc line (gopher/gemini/oneshot line model).
    Line(usize),
    /// A laid-out doc row's item (HTTP 2D layout model).
    Item { row: usize, item: usize },
    /// Inside a scroll region's buffer: `(region index, buffer row, buffer
    /// item)`. Revealing it scrolls the region (`voffset`), not just the doc.
    Region {
        region: usize,
        brow: usize,
        bitem: usize,
    },
    /// On a PINNED fixed layer (`doc.fixed[layer].rows[row].items[item]`) —
    /// always on screen, so revealing it never scrolls.
    Fixed {
        layer: usize,
        row: usize,
        item: usize,
    },
}

/// One find match: a char range within the text at `loc`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FindMatch {
    pub loc: FindLoc,
    /// Char offsets of the match within the item/line text.
    pub start: usize,
    pub end: usize,
}

impl FindMatch {
    /// The document row this match orders/scrolls by: region matches sort
    /// with their region's band (buffer order within it); fixed-layer
    /// matches are pinned chrome — they sort after the document (usize::MAX)
    /// and never drive a scroll.
    fn order_row(&self, regions: &[crate::layout2::Region]) -> usize {
        match self.loc {
            FindLoc::Line(l) => l,
            FindLoc::Item { row, .. } => row,
            FindLoc::Region { region, .. } => regions.get(region).map_or(0, |rg| rg.start_row),
            FindLoc::Fixed { .. } | FindLoc::Reveal(_) => usize::MAX,
        }
    }
}

/// A saved selection across history pops — whichever model the doc used.
#[derive(Clone, Copy, Default)]
struct ViewPos {
    selected: Option<usize>,
    sel_item: Option<(usize, usize)>,
    /// The page had a live JS engine when we navigated away. Going back
    /// (or forward) to it revives the page (re-runs JS) instead of
    /// restoring a frozen snapshot whose script links/forms are dead.
    was_live: bool,
}

/// What a background fetch produced, by protocol.
enum Payload {
    Gopher(crate::text_reply::Reply),
    GopherImage(Vec<u8>),
    GopherDownload(Box<crate::download::DownloadOffer>),
    Gemini(Box<gemini::Response>),
    Http(Box<http::Response>),
    /// An attachment or unsupported top-level MIME type. The current document
    /// remains active while the frontend presents Save / Open / Cancel.
    Download(Box<crate::download::NavigationDownload>),
    /// A fetch redirected to a YouTube playback page. The redirect response is
    /// classified before page JavaScript/layout and delegated on the UI thread.
    Media(url::Url),
    OneShot(Vec<u8>),
    Finger(crate::finger::Reply),
    Whois(crate::whois::Reply),
    Rdap(crate::rdap::Page),
    Dict(crate::dict::Reply),
    /// An internal `about:` page's gemtext source, generated locally (no
    /// network). Rides the fetch pipe so history deep-travel refetches of
    /// `about:` entries flow through the same completion path as the rest.
    About(String),
}

async fn prepare_http_payload(
    mut response: http::Response,
    viewport: (u16, u16),
    cell_px: (u16, u16),
    storage: crate::js::WebStorage,
    js_on: bool,
    history: crate::history::Load,
    initiator: Option<&http::NavigationInitiator>,
) -> Payload {
    // HTML #navigation-as-a-download precedes the no-content status gate.
    if crate::download::response_is_attachment(&response) {
        return Payload::Download(Box::new(crate::download::NavigationDownload::new(
            response, initiator,
        )));
    }
    // HTML #populating-a-session-history-entry: these statuses do not
    // create a Document, regardless of MIME or body metadata.
    if matches!(response.status, 204 | 205) {
        return Payload::Http(Box::new(response));
    }
    // Classify the final URL after HTTP redirects, but before either the JS
    // actor or the CSS/layout pipeline sees the playback document.
    if crate::media::is_youtube_video_url(&response.url) {
        return Payload::Media(response.url);
    }
    let computed_type = crate::download::computed_mime_type(&response);
    if crate::download::response_needs_download(&response, true) {
        return Payload::Download(Box::new(crate::download::NavigationDownload::new(
            response, initiator,
        )));
    }
    response.content_type = computed_type;
    if crate::rdap::is_response(&response) {
        return Payload::Rdap(crate::rdap::Page::from_response(response));
    }
    // JS on: full transform. JS off: still bake the page's CSS so it lays out
    // per its own stylesheets.
    Payload::Http(Box::new(if js_on {
        http::execute_js_with_history(response, viewport, cell_px, 1.0, storage, history).await
    } else {
        http::css_only(response, viewport, cell_px).await
    }))
}

/// Result of a background fetch.
struct FetchMsg {
    target: Link,
    result: Result<Payload, String>,
}

pub(crate) struct FileDialog {
    pub(crate) offer: crate::download::DownloadOffer,
    pub(crate) selected: usize,
}

struct DownloadMsg {
    path: std::path::PathBuf,
    result: Result<u64, String>,
    open: bool,
}

/// A fetched image shown full-panel over the browser. The raw bytes
/// stay in RAM (like everything else) so panel resizes and protocol
/// switches can re-encode without refetching; the Arc keeps those
/// re-encode round-trips from copying megabytes.
pub struct ImageView {
    /// Where the image came from (title bar).
    pub url: Link,
    raw: std::sync::Arc<[u8]>,
    /// "W×H mime", for the status bar.
    pub info: String,
    /// Encoded for the panel size in `encoded_for`.
    pub protocol: Protocol,
    /// Panel size the protocol was encoded for; a mismatch with the
    /// current size triggers a background re-encode.
    encoded_for: (u16, u16),
}

/// Result of a background image decode + encode.
struct ImgMsg {
    url: Link,
    raw: std::sync::Arc<[u8]>,
    size: (u16, u16),
    result: Result<(Protocol, String), String>,
}

/// A page image decoded once and kept in RAM. Canonical layout reads the raw
/// intrinsic pixel dimensions; `cell` is retained only for the terminal image
/// protocol adapter and never feeds CSS replaced sizing.
#[derive(Clone)]
struct DecodedImage {
    raw: std::sync::Arc<[u8]>,
    intrinsic: (u32, u32),
    /// Whether the raster has real transparency (mirrored into `image_alpha`
    /// for layout's overlap compositor — layout2 architecture P8). SVG and
    /// opaque rasters are `false`, so they never trigger a composite group.
    has_alpha: bool,
}

/// One layer's owned inputs for a composite encode (P8): its decoded bytes plus
/// the geometry the compositor recorded, moved onto the blocking encode thread.
struct CompositeInput {
    raw: std::sync::Arc<[u8]>,
    box_cells: (u16, u16),
    off_cells: (u16, u16),
    crop: bool,
    pixelated: bool,
    clip: Option<crate::layout2::ImageClip>,
}

/// One page image finished the parallel fetch+decode pipeline.
struct ImgLoadMsg {
    url: String,
    decoded: Option<DecodedImage>,
}

/// Cache/dedup key for an encoded inline image: URL, cell box `(w, h)`, and
/// whether it was `object-fit: cover`-cropped (the same image+box can render
/// Fit or Crop). The key is SCROLL-INDEPENDENT: each box encodes ONCE to a
/// `SlicedProtocol` that the renderer (`ui::render_inline_images`) clips to any
/// vertical slice at draw time, so scrolling a tall image never re-encodes it.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct EncKey {
    pub(crate) url: String,
    pub(crate) w: u16,
    pub(crate) h: u16,
    pub(crate) image_clip: Option<crate::layout2::ImageClip>,
    pub(crate) crop: bool,
    /// `image-rendering: pixelated` on the element: encode upscales with
    /// nearest-neighbor (hard-edged blocks — a scannable QR), not Lanczos.
    pub(crate) pixelated: bool,
    /// Recolor for an SVG box: its role (link accent vs. body text) silhouette.
    /// Ignored when the bytes decode to a raster. Part of the key so a recolor
    /// re-encodes (and the renderer keys identically).
    pub(crate) tint: Option<crate::img::SvgTint>,
}

impl EncKey {
    /// The cache key for an image item's box. Shared by the encode pass and the
    /// renderer so they key (and so find) the same encoded protocol.
    pub(crate) fn for_item(url: &str, item: &crate::layout2::Item) -> Self {
        EncKey {
            url: url.to_string(),
            w: item.width,
            h: item.height,
            image_clip: item.image_clip,
            crop: item.crop,
            pixelated: item.pixelated,
            tint: Some(svg_tint()),
        }
    }
}

/// `canvas:<handle>/<generation>` → (`canvas:<handle>/`, generation): the
/// terminal image key of one canvas presentation (`CanvasImage::terminal_url`).
/// A canvas presents a new frame, under a new key, whenever it is redrawn.
fn canvas_frame_id(url: &str) -> Option<(&str, u64)> {
    let slash = url.strip_prefix("canvas:")?.find('/')? + "canvas:".len();
    let generation = url[slash + 1..].parse().ok()?;
    Some((&url[..=slash], generation))
}

/// Whether two image keys name presentations of the same canvas.
fn same_canvas(a: &str, b: &str) -> bool {
    matches!((canvas_frame_id(a), canvas_frame_id(b)), (Some((a, _)), Some((b, _))) if a == b)
}

impl EncKey {
    /// Whether `other` is this box of another presentation of the same canvas.
    fn same_canvas_box(&self, other: &EncKey) -> bool {
        same_canvas(&self.url, &other.url)
            && (
                self.w,
                self.h,
                self.image_clip,
                self.crop,
                self.pixelated,
                self.tint,
            ) == (
                other.w,
                other.h,
                other.image_clip,
                other.crop,
                other.pixelated,
                other.tint,
            )
    }

    fn canvas_generation(&self) -> Option<u64> {
        canvas_frame_id(&self.url).map(|(_, generation)| generation)
    }
}

/// The encoded image to draw for `key`: its own, or, while a canvas's newer
/// frame is still being encoded, the newest encoded frame of that canvas box,
/// so an animated canvas keeps showing its last frame instead of a gap.
pub(crate) fn protocol_entry<'a>(
    protocols: &'a HashMap<EncKey, SlicedProtocol>,
    key: &EncKey,
) -> Option<(&'a EncKey, &'a SlicedProtocol)> {
    protocols.get_key_value(key).or_else(|| {
        key.canvas_generation()?;
        protocols
            .iter()
            .filter(|(other, _)| other.same_canvas_box(key))
            .max_by_key(|(other, _)| other.canvas_generation())
    })
}

/// The silhouette recolor for every SVG: a single flat WHITE over the UI
/// background. We deliberately do NOT vary by role (link vs. body) — one neutral
/// color keeps inline icons consistent and dodges the context-color mess (her
/// call). The SVG's own colors are dropped too (same as not honoring HTML/CSS
/// color); only the shape's coverage is painted, in white.
pub(crate) fn svg_tint() -> crate::img::SvgTint {
    crate::img::SvgTint {
        fg: [0xff, 0xff, 0xff],
        bg: color_rgb(crate::ui::theme::BG),
    }
}

/// Whether two http(s) URLs address the SAME document — equal but for their
/// fragment. A `#anchor` link between two such URLs scrolls in place rather than
/// re-fetching.
fn same_document(a: &url::Url, b: &url::Url) -> bool {
    let mut a = a.clone();
    let mut b = b.clone();
    a.set_fragment(None);
    b.set_fragment(None);
    a == b
}

fn color_rgb(c: ratatui::style::Color) -> [u8; 3] {
    match c {
        ratatui::style::Color::Rgb(r, g, b) => [r, g, b],
        _ => [0, 0, 0],
    }
}

/// One inline-image box finished encoding to a sliced terminal protocol.
struct EncMsg {
    key: EncKey,
    protocol: Option<SlicedProtocol>,
    /// `App::enc_epoch` at spawn time. `set image <proto>` bumps the epoch,
    /// so an encode still in flight under the OLD protocol is recognized and
    /// dropped on arrival instead of caching a stale-protocol image.
    epoch: u64,
}

/// Cap a decoded image's natural cell box (never upscales; preserves
/// aspect). Layout clamps width further to the content width.
#[cfg(test)]
const IMG_MAX_CELLS: (f32, f32) = (80.0, 24.0);

thread_local! {
    /// Set TRUE on exactly one thread: the `#[tokio::main]` driver thread
    /// that owns the live terminal and polls the run loop (set in `main`,
    /// right after `ratatui::init`). The global panic hook reads it as an
    /// ALLOWLIST: it restores the terminal (`ratatui::restore()`) ONLY for a
    /// panic on the owner thread — a genuine render/run-loop panic, where we
    /// want the alt screen torn down so the backtrace is readable.
    ///
    /// EVERY other thread — tokio workers (the fetch + image-load tasks),
    /// the blocking image decode/encode pool, the `trust-*` JS workers — is
    /// already sandboxed by `catch_unwind`/tokio upstream, so its panic costs
    /// one operation and is swallowed. Restoring the terminal from one of
    /// THOSE threads was the bug: it drops the alt screen and disables raw
    /// mode (via `disable_raw_mode`) out from under the still-running run
    /// loop — the page keeps working, but the render is corrupt and the mouse
    /// SGR stream leaks as text. An allowlist (own-thread-only) makes that
    /// impossible regardless of which background op panics, where a denylist
    /// (skip the threads we happened to think of) leaked any we missed.
    ///
    /// Safe because the `#[tokio::main]` `block_on` root future — our run
    /// loop — never migrates off its thread, even multi-threaded with
    /// spawned tasks (verified). So the owner flag set at run-loop entry
    /// stays valid for every draw.
    pub static TERMINAL_OWNER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Diagnostic (`TRUST_DIAG_FRAME`): redraws this second + their summed draw
    /// time (µs), to size the main-thread render/encode cost.
    static FRAME_DIAG: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    static FRAME_DIAG_LAST: std::cell::Cell<std::time::Instant> = std::cell::Cell::new(std::time::Instant::now());
    /// (on_page_evt µs, #calls, #full-replaces, #event-drains) this second.
    static PAGE_WORK: std::cell::Cell<(u64, u64, u64, u64)> = const { std::cell::Cell::new((0, 0, 0, 0)) };
    /// (image-relayout µs, #relayouts) this second.
    static IMG_RELAYOUT: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    /// (Updated, Patched, Scrolled, Settled, other) page events this second —
    /// to see what wakes the redraw at rest (the sixel-cost trigger).
    static EVT_TALLY: std::cell::Cell<[u64; 5]> = const { std::cell::Cell::new([0; 5]) };
    /// Draws this second whose VISIBLE browser frame was byte-identical to the
    /// prior draw — wasted redraws (the sixel re-render cost with nothing on
    /// screen changing). The `TRUST_DIAG_FRAME` lever for the at-rest peg.
    static REDUNDANT_DRAWS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Diagnostic (`TRUST_DIAG_FRAME`): count of `SlicedImage` widget renders during
/// the current draw — the main-thread sixel cost is ~linear in this. `ui::draw`
/// increments it per image; the run loop reads+resets it after each draw.
pub(crate) static IMG_RENDERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A live scroll region's retained state (incremental-layout contract §14): the
/// last patch fragment HTML (so the region can be re-laid in place — on an image
/// decode, or to refresh it from current content after a full re-render) plus the
/// per-child row cache that makes that re-lay O(changed messages). The region's
/// image-URL set (for decode routing) lives on the layout `Region` itself, not
/// here — it's populated on every full render so routing works before a region
/// ever patches (`Region::image_urls`).
#[derive(Default)]
#[allow(dead_code)]
struct RegionLive {
    html: Vec<u8>,
}

/// `TRUST_DIAG_FRAME` present in the environment, read ONCE. The per-call
/// `env::var_os` (an allocation + platform lookup) sat on the run loop (twice
/// per iteration) and the page-event/decode/patch paths.
static DIAG_FRAME: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var_os("TRUST_DIAG_FRAME").is_some());

/// Bump one `EVT_TALLY` slot (the per-second page-event breakdown printed by
/// `TRUST_DIAG_FRAME`).
fn tally_evt(slot: usize) {
    EVT_TALLY.with(|t| {
        let mut a = t.get();
        a[slot] += 1;
        t.set(a);
    });
}

/// A keyboard-selectable target: a document item `(row, item)`, or an item of
/// a pinned fixed layer `(layer, row, item)`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NavTarget {
    Doc(usize, usize),
    Fixed(usize, usize, usize),
}

impl NavTarget {
    /// `None` for the scrolling document, else the fixed layer's index.
    fn layer(self) -> Option<usize> {
        match self {
            Self::Doc(..) => None,
            Self::Fixed(layer, ..) => Some(layer),
        }
    }
}

/// Everything under the pointer at a screen cell, found by ONE walk of the
/// pinned fixed layer and the visible rows (each row's `visual_columns`
/// computed once). Mouse motion needs all three every event; scanning
/// separately for the selection and the hover target did the whole walk
/// twice per move.
#[derive(Default)]
struct PointerHit {
    /// Interactive item in the pinned fixed layer, `(fixed, row, item)`.
    fixed: Option<(usize, usize, usize)>,
    /// Interactive item in the scrolled doc, `(row, item)` — the selection.
    item: Option<(usize, usize)>,
    /// The live actor node that should hear the pointer (ANY item kind — a
    /// hover-only div is not interactive but is a hover target).
    hover: Option<usize>,
}

pub struct App {
    bookmarks: Option<crate::bookmarks::Worker>,
    bookmark_filter: String,
    bookmark_tx: mpsc::UnboundedSender<crate::bookmarks::Completion>,
    bookmark_rx: mpsc::UnboundedReceiver<crate::bookmarks::Completion>,

    pub mode: Mode,
    /// Shared terminal model; the UI only paints its cells.
    pub vt: Vt,
    /// Inbound byte interpretation (`set encoding cp437` for BBS art).
    pub encoding: Encoding,
    /// Run page JavaScript (budgeted) on the web. ON by default (her
    /// call, 2026-06-12 — the engine only spins up for pages that
    /// actually carry scripts); `set js off` opts out.
    js_enabled: bool,
    /// Origin-keyed web storage; bookmarked localStorage may survive restarts.
    web_storage: crate::js::WebStorage,
    service_windows: service_windows::ServiceWindows,
    /// The living page behind the current browser doc, if its JS left
    /// anything to interact with. ONE live engine, ever.
    live_page: Option<crate::js::PageHandle>,
    /// Fullscreen API: the live page asked for the terminal (its top-level
    /// viewport) to show it fullscreen. TRust's own chrome rows are hidden and
    /// the page fills the terminal until it exits fullscreen.
    pub(crate) page_fullscreen: bool,
    /// A `PageEvt::FullscreenRequest`/`FullscreenExit` answered once the page
    /// has been told the resized viewport (the in-parallel resize step).
    fullscreen_reply: Option<u64>,
    /// The last frame drew no address/status chrome rows (fullscreen).
    pub(crate) chrome_hidden: bool,
    /// The current document's image requests (`page_images`), when its page
    /// actor ran: the image pipeline presents those responses.
    page_images: Option<std::sync::Arc<crate::page_images::PageImages>>,
    page_rx: Option<mpsc::Receiver<crate::js::PageEvt>>,
    /// The document row last pushed to the live page as its scroll position
    /// (`PageCmd::Scroll`). Diffed each run-loop tick so a scroll command is
    /// sent only when the viewport actually moved; `None` = nothing sent yet
    /// (reset on each new live page). Drives infinite scroll / scroll-based
    /// lazy loading: the site's own handler reacts to the threaded position.
    last_scroll_sent: Option<usize>,
    /// How many decoded-image sizes have been pushed to the live page
    /// (`PageCmd::ImageSizes`), diffed against `image_sizes.len()` each tick —
    /// sizes only accrue during a page's life, so the length IS the change
    /// signal. `None` = nothing sent yet (reset with the live page), which
    /// makes the first tick push the whole current map (revive-on-back starts
    /// with a warm cache). Keeps the actor's geometry pass laying images
    /// exactly like the app's render, so the boxes page JS measures match the
    /// page on screen (CSSOM View reports the actual layout).
    image_sizes_sent: Option<usize>,
    /// The terminal browser viewport (cells) last mapped to CSS pixels and
    /// pushed to the live page (`PageCmd::Viewport`), diffed each tick. The
    /// cell pair is only the terminal frontend's invalidation key; the engine
    /// receives a CSS-pixel [`crate::layout2::Viewport`]. Its fetch-time size
    /// comes from whatever view was on screen when the fetch started — at
    /// startup the session layout, a few rows TALLER than the browser view —
    /// so the engine must adopt the true content area once the page displays
    /// (and on resize; it fires `resize` at the Window per CSSOM View §4.1).
    /// `None` = nothing sent yet (reset with the live page).
    viewport_sent: Option<(u16, u16)>,
    /// The session history (current index, length, applied history updates)
    /// last SENT to the live page (`PageCmd::SessionHistory`, HTML
    /// #dom-history-length), diffed each tick. `None` = nothing sent yet
    /// (reset with the live page).
    session_history_sent: Option<(usize, usize, u64)>,
    /// The live page's `PageEvt::HistoryUpdate`s applied so far.
    navigation: crate::history::Cursor,
    page_history_updates: u64,
    /// The hover target last SENT to the live page (`PageCmd::Hover`): the
    /// actor node under the terminal's pointer, or `None` after a clear (or
    /// nothing ever sent — the two are equivalent: a clear is only worth
    /// sending after a `Some`). Reset with the live page.
    hover_sent: Option<usize>,
    /// A pointer-target change awaiting the dwell: `(actor node or None =
    /// clear, viewport CSS px of the hovered cell)`. The run loop arms a
    /// `HOVER_DWELL` one-shot when this changes (the resize-at-rest pattern)
    /// and commits it once the pointer rests — so a fast sweep across many
    /// targets, or arrow-key repeat down a list, dispatches only the target
    /// it settles on. Mouse motion and keyboard selection both feed this:
    /// the selection IS the terminal's pointer (her call).
    hover_want: Option<(Option<usize>, f64, f64)>,
    /// The scroll row the user INTENDS to be at on the HTTP laid-out doc, kept
    /// independent of the rendered `scroll`. A living page re-renders on its own
    /// (a timer, a fetch, an infinite-scroll load), and such a re-layout can
    /// momentarily SHRINK the document — an archive.org collection load blanks
    /// the grid to a "Searching…" placeholder, then refills it. Clamping the
    /// rendered scroll to the shrunken `max_scroll` (and never restoring it when
    /// the doc grows back) is what made scrolling "pop up" then settle higher
    /// than before. `scroll_intent` is the position to RESTORE toward on every
    /// live re-render (clamped only for display), so a transient shrink no longer
    /// destroys the reader's place. Synced to `scroll` after any user-driven
    /// scroll/resize/navigation (run-loop tail + `navigate_to`); a live
    /// re-render's "keep" path reads it but does NOT overwrite it.
    scroll_intent: usize,
    /// Per-region CLIP box last pushed to the live page (`PageCmd::RegionGeom`),
    /// keyed by the actor node id; value is the px `(clientHeight, clientWidth)`
    /// quantized to ints, so a geometry command is sent only when the box changed
    /// (rarely — it's viewport-tied). Cleared with the live page. (Phase 3.)
    region_geom_sent: std::collections::HashMap<usize, (i64, i64)>,
    /// The live select whose drop-down box the page was last told is open
    /// (`PageCmd::PickerOpen`, for `:open`).
    picker_open_sent: Option<usize>,
    keyboard_drag: bool,
    /// Per-region `scrollTop` (rows) last written BACK to the live page on a
    /// wheel/page scroll (`PageCmd::SetScroll`), keyed by the actor node id — so
    /// the same offset isn't re-sent and the page's `scroll` handler fires only
    /// on a real move. Cleared with the live page. (Phase 3 inner scroll.)
    region_scroll_sent: std::collections::HashMap<usize, usize>,
    /// Per-region live state (incremental-layout contract §14 — the inner-scroll
    /// de-lag), keyed by the actor node id so it survives the per-message re-parse
    /// AND a full re-render: the last patch FRAGMENT HTML + the memoized child-row
    /// cache. The cache lets a region patch reuse the laid rows of every unchanged
    /// chat message and lay only the new one (O(one message) instead of O(all)).
    /// The retained HTML lets an IMAGE DECODE inside the region re-lay ONLY that
    /// region (an emote's box is contained by the region's formatting context),
    /// instead of re-laying the whole page — and is the CURRENT content, so it
    /// also keeps a region's chat messages from reverting to the stale `doc.raw`
    /// content on a full re-render. Cleared with the live page.
    region_live: std::collections::HashMap<usize, RegionLive>,
    /// Image URLs that finished decoding since the last run-loop coalesce point,
    /// to drive a SCOPED re-lay (region-only when the image is region-confined;
    /// see `apply_pending_image_decodes`) instead of a blanket full-page relayout.
    pending_decoded_urls: Vec<String>,
    /// The set of live clipped-region actor nodes last sent to the page actor
    /// (`PageCmd::LiveRegions`), so it patches a mutation ONLY when confined to a
    /// real region (incremental-layout contract §4b). Re-sent only when it changes.
    live_regions_sent: std::collections::HashSet<usize>,
    /// The set of cached inline IFC-boundary actor nodes last sent to the page
    /// actor (`PageCmd::LiveBoundaries`, the `Doc.boundaries` node set), so it
    /// proposes a general inline patch ONLY when the app has the box cached
    /// (incremental-layout contract §14). Re-sent only when it changes.
    live_boundaries_sent: std::collections::HashSet<usize>,
    /// A page-script dispatch is in flight (drives the loading heart).
    page_busy: bool,
    /// Static form submit to perform if the live page does not prevent
    /// the submitted form's default action.
    pending_live_submit: Option<(usize, usize)>,
    /// DISTINCT page-JS error messages seen on the live page, for the status
    /// badge. A dedup set, not a running count: one error that recurs every
    /// frame — e.g. a poll whose data is gated behind a bot wall, which the live
    /// engine re-attempts each tick — reads as `JS:1!`, not a climbing `JS:30!`
    /// that would overstate the number of distinct problems.
    page_js_errors: std::collections::HashSet<String>,
    /// The next fetched document replaces the current one instead of
    /// pushing history (`reload`).
    replace_nav: bool,
    /// Due HTML declarative refresh for the committed document. The URL is
    /// followed using replacement-history semantics when its deadline passes.
    declarative_refresh: Option<(tokio::time::Instant, Url)>,
    declarative_refresh_canceled: bool,
    /// A deep back/forward is refetching an evicted trail entry: the next
    /// fetched document completes the travel (pop the entry, park the
    /// current doc on the opposite stack) instead of pushing history.
    /// Signed traversal delta. Cleared by any other navigation intent.
    pending_travel: Option<i32>,
    document_generation: u64,
    /// The document on screen is a direct POST result (`Response.from_post`)
    /// — recorded so its trail entry is marked exempt when navigated away
    /// from. Restored from the entry on travel.
    current_from_post: bool,
    /// `from_post` of the response `navigate_to` is about to show; consumed
    /// there into `current_from_post` (the push needs the OLD value first).
    nav_from_post: bool,
    /// Bell count already forwarded to the real terminal.
    bells_seen: usize,
    /// The local-echo entry field at the bottom of the screen.
    pub input: String,
    terminal_draft: Option<(String, usize, Option<usize>)>,
    terminal_size_sent: Option<(u16, u16)>,
    /// Cursor position in `input`, counted in chars.
    pub cursor: usize,
    /// Selection anchor (char index) while Shift+movement extends a
    /// selection in the input field; None when nothing is selected.
    pub select_anchor: Option<usize>,
    /// Animation frame for the fetch-in-flight pulse, advanced by the
    /// run loop's ticker while a fetch is pending.
    pub spinner: usize,
    /// Last drawn browser/session content rect, in terminal coordinates.
    pub(crate) last_content_area: ratatui::layout::Rect,
    /// Screen row of the bottom status line as of the last draw, so a click
    /// on it (or the top address bar) can open the command console.
    pub(crate) last_status_row: u16,
    pub host: Option<String>,
    pub port: u16,
    /// Whether `host`/`port` name a telnet session `open` started. Before
    /// that, `host` is only the address being opened (a URL, a bare host or a
    /// local path) and has no port to show.
    pub(crate) telnet_opened: bool,
    /// Port explicitly given at startup (CLI), if any. `None` means the
    /// startup target had no port → it opens as web (https, falling back to
    /// http), the way a bare host typed in the command console does.
    pub(crate) start_port: Option<u16>,
    pub connected: bool,
    /// Whether the live connection is wrapped in TLS.
    pub tls: bool,
    terminal_tls: bool,
    /// Connection state / last result, shown in the status bar.
    pub status: String,
    /// Inner size of the session widget as of the last draw (cols, rows).
    pub last_inner: (u16, u16),
    /// Last mouse cell `(col, row)` seen, in absolute terminal coordinates —
    /// so a keyboard PgUp/PgDn can target the scroll region under the cursor
    /// ("scroll the hovered region", CSS Overscroll target). `None` until the
    /// first mouse event.
    last_mouse: Option<(u16, u16)>,
    /// Up/Down recall for lines sent to the remote host.
    session_history: History,
    /// Up/Down recall for `trust>` commands, kept separate so MUD spam
    /// doesn't bury `open`/`mode` invocations.
    command_history: History,
    /// When Some, the browser (gopher/gemini) replaces the terminal panel.
    pub browser: Option<BrowserView>,
    /// When Some, the image viewer sits over the browser (or terminal).
    pub viewer: Option<ImageView>,
    /// Terminal graphics: font size + protocol, queried at startup.
    pub picker: Picker,
    /// What the startup query found, restored by `set image auto`.
    auto_protocol: ProtocolType,
    /// In-flight fetch, if any.
    fetch_rx: Option<mpsc::Receiver<FetchMsg>>,
    /// Handle to the in-flight fetch task, so Esc can abort it.
    fetch_task: Option<tokio::task::JoinHandle<()>>,
    query_fetch_started: bool,
    /// In-flight image decode/encode, if any.
    img_rx: Option<mpsc::Receiver<ImgMsg>>,
    /// A download prompt is presentation state only. Background transfers own
    /// their bytes/tasks independently and survive this being dismissed.
    pub(crate) file_dialog: Option<FileDialog>,
    pub(crate) last_file_actions: [Option<ratatui::layout::Rect>; 3],
    download_tx: mpsc::Sender<DownloadMsg>,
    download_rx: mpsc::Receiver<DownloadMsg>,
    downloads_in_flight: usize,
    /// Decoded page images (inline `<img>`), keyed by absolute URL.
    /// RAM-only, session-lifetime; survives re-layout/resize so a resize
    /// never refetches. Built by the parallel pipeline.
    image_cache: HashMap<String, DecodedImage>,
    /// URL→cell-box mirror of `image_cache` (both are insert-only, synced in
    /// `on_img_load`) — the map every layout pass reads. Persistent so
    /// re-parses and patches borrow it instead of rebuilding it (cloning
    /// every URL string) per call: that clone ran on EVERY live re-render and
    /// even on the O(one message) region-patch path, where a session's
    /// accumulated cache could outweigh the patch itself.
    image_sizes: crate::layout2::ImageSizes,
    /// URL→`has_alpha` mirror of `image_cache` (same insert-only sync), threaded
    /// into layout so the overlap compositor (layout2 architecture P8) groups
    /// only genuinely-transparent overlaps. An absent entry means "opaque / not
    /// yet decoded" — no grouping, the always-correct default.
    image_alpha: std::collections::HashMap<String, bool>,
    /// Persistent channel for finished page-image fetch+decodes. Batches are
    /// ADDITIVE: overlapping batches (the initial page load + a live patch's
    /// new emote) all deliver here. The old model — a per-batch receiver that
    /// each new batch REPLACED — silently discarded the remainder of an
    /// in-flight batch whenever a later one started.
    imgs_tx: mpsc::Sender<ImgLoadMsg>,
    imgs_rx: mpsc::Receiver<ImgLoadMsg>,
    /// Image URLs currently in the fetch+decode pipeline: dedups requests
    /// across overlapping batches, and non-empty drives the loading pulse.
    imgs_in_flight: HashSet<String>,
    /// Image URLs whose fetch/decode FAILED for the current page. Without
    /// this a live page that re-renders (a chat, a timer) refetched every
    /// broken image once per render — `start_image_loads` receives the full
    /// URL list each update. Cleared on navigation, so a reload retries.
    failed_images: HashSet<String>,
    /// Handles to in-flight image batch tasks, so Esc (`stop_loading`) and
    /// navigation ABORT the network work itself — not just the delivery.
    imgs_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Encoded inline-image protocols, keyed by `(url, cell_w, cell_h, crop)`.
    /// Each is a `SlicedProtocol` (encoded once for the whole box; the renderer
    /// clips it to any vertical slice), so scroll never re-encodes. Bounded to
    /// the on-screen set by `sync_image_encodes` (entries scrolled away evict).
    pub(crate) image_protocols: HashMap<EncKey, SlicedProtocol>,
    /// Boxes currently being encoded (one async encode per key in flight).
    /// Non-empty drives the loading pulse (the channel is persistent so it
    /// can't gate the pulse itself).
    image_encoding: HashSet<EncKey>,
    /// Boxes whose encode FAILED (a malformed image, or a sixel/box edge case).
    /// Without this, a failed encode is neither in `image_protocols` nor
    /// `image_encoding`, so `sync_image_encodes` re-requests it EVERY loop tick —
    /// cloning the decoded bytes and re-spawning forever, a CPU spin that pegs a
    /// core on an image-heavy page where one image won't encode. Evicted with the
    /// on-screen set, so scrolling a box back gets exactly one retry.
    failed_encodes: HashSet<EncKey>,
    /// Persistent channel for finished inline-image encodes.
    enc_tx: mpsc::Sender<EncMsg>,
    enc_rx: mpsc::Receiver<EncMsg>,
    /// Generation counter for inline-image encodes, bumped by
    /// `set image <proto>` — see `EncMsg::epoch`.
    enc_epoch: u64,
    /// The gopher type-7 item, gemini 1x URL, or form field awaiting
    /// input (pub so the UI can label the prompt accordingly).
    pub(crate) search_target: Option<Link>,
    /// The pending Search prompt is for a secret (gemini status 11
    /// "sensitive input", an HTML password field): the UI renders bullets
    /// in place of the typed text. Set by EVERY site that enters
    /// `Mode::Search` — it is only read while that mode is active.
    pub(crate) masked_input: bool,
    /// A shared one-line prompt (Gemini identity name, Gopher+ ASK answer,
    /// DICT credentials) while `mode == Mode::Search`.
    pub(crate) prompt: Option<crate::prompt::Prompt>,
    /// The Gopher+ `ChooseF:` question the file chooser is answering:
    /// (document generation, question).
    ask_file: Option<(u64, usize)>,
    /// A DICT lookup waiting for the user to supply its AUTH secret.
    pending_dict: Option<crate::dict::Target>,
    /// An open `<select>` dropdown, modal over the browser: it captures
    /// keys/mouse until the user picks an option or cancels.
    pub(crate) select_menu: Option<SelectMenu>,
    pub(crate) input_picker: Option<crate::input_picker::Picker>,
    pub(crate) input_picker_cells: Vec<(ratatui::layout::Rect, crate::input_picker::Action)>,
    range_adjustment: Option<ranges::RangeAdjustment>,
    range_gesture_serial: u32,
    /// The file prompt a File Upload control asked for (HTML
    /// #show-the-picker,-if-applicable), modal over everything until the
    /// user chooses or dismisses.
    pub(crate) file_picker: Option<crate::file_picker::FilePicker>,
    /// Prompts requested while one is open: shown one at a time.
    pending_file_pickers: std::collections::VecDeque<crate::js::FilePickerRequest>,
    /// The live page listens for beforeunload: a navigation the user starts
    /// from the terminal first asks it (HTML
    /// #checking-if-unloading-is-canceled).
    page_beforeunload: bool,
    /// That navigation, waiting for the page's `PageEvt::UnloadChecked`
    /// until its deadline.
    pending_leave: Option<(u64, Leave, tokio::time::Instant)>,
    next_unload_check: u64,
    /// The page's request that the user confirm leaving it (HTML
    /// #steps-to-fire-beforeunload), modal until answered.
    unload_prompt: Option<crate::js::UnloadPrompt>,
    /// The directory the last file prompt ended in; the next one opens there.
    file_picker_dir: Option<std::path::PathBuf>,
    /// The picker's listing rows as last drawn, for the mouse hit-test.
    pub(crate) last_file_picker_rows: Option<ratatui::layout::Rect>,
    /// The open picker belongs to this painted `(form, field)` of a page
    /// without a live script realm (in this document generation), rather
    /// than to the live page.
    file_picker_static: Option<(usize, usize, u64)>,
    /// In-page find (Ctrl-F) state while `mode == Mode::Find`; None otherwise.
    pub(crate) find: Option<FindState>,
    /// The popup's last drawn screen rect (set by the renderer) so a mouse
    /// click can hit-test against the option rows.
    pub(crate) last_select_rect: Option<ratatui::layout::Rect>,
    /// A fetch just failed (or came back empty): the status bar shows
    /// the message even while a link is selected, until the next key.
    pub(crate) notice: bool,
    /// The vertical scrollbar's track geometry from the last draw, so a mouse
    /// click/drag on the right-border track can seek. `None` when the document
    /// fit the panel and no bar was drawn.
    pub(crate) last_vbar: Option<ScrollTrack>,
    /// Each on-screen carousel's horizontal scrollbar track from the last draw
    /// (carousel index + the drawn track rect), for click/drag seeking.
    pub(crate) last_hbars: Vec<CarouselTrack>,
    /// The scrollbar the pointer grabbed on mouse-down, tracked until button-up
    /// so motion maps to the scroll offset. `None` when not dragging a bar.
    scroll_drag: Option<ScrollDrag>,
    conn: Option<telnet::Handle>,
    events: Option<mpsc::Receiver<telnet::Event>>,
    quit: bool,
}

/// A drawn scrollbar's geometry, recorded each frame so a mouse click/drag can
/// seek it. `rect` is the clickable track (the right-border column for the
/// vertical bar); `content`/`viewport` size the thumb and bound the seek.
/// Absolute terminal cells.
#[derive(Clone, Copy)]
pub(crate) struct ScrollTrack {
    pub(crate) rect: ratatui::layout::Rect,
    /// The vertical bar drives a PRINCIPAL region's voffset, not `g.scroll`.
    pub(crate) principal: bool,
    pub(crate) content: usize,
    pub(crate) viewport: usize,
}

/// A carousel's drawn horizontal scrollbar track (carousel index + rect).
#[derive(Clone, Copy)]
pub(crate) struct CarouselTrack {
    pub(crate) car: usize,
    pub(crate) rect: ratatui::layout::Rect,
}

/// Which scrollbar the pointer grabbed — motion seeks it until button-up.
#[derive(Clone, Copy)]
enum ScrollDrag {
    Vertical,
    Carousel(usize),
}

/// Whether an absolute terminal cell `(col,row)` lies inside `r`.
fn rect_has(r: ratatui::layout::Rect, col: u16, row: u16) -> bool {
    col >= r.x && col < r.right() && row >= r.y && row < r.bottom()
}

/// HTML lazy-loading uses an implementation-defined IntersectionObserver root
/// margin so resources can arrive shortly before they become visible. Retain
/// one viewport on either side: bounded regardless of document length and
/// sufficient for a page-scroll gesture without eagerly draining a catalog.
fn deferred_image_candidates(
    images: &[crate::doc::DeferredImage],
    scroll_y: f32,
    viewport_height: f32,
) -> Vec<String> {
    let near_top = (scroll_y - viewport_height).max(0.0);
    let near_bottom = scroll_y + 2.0 * viewport_height;
    let mut urls = Vec::new();
    for image in images {
        let bottom = image.rect.y + image.rect.height;
        if (image.fixed || (bottom >= near_top && image.rect.y <= near_bottom))
            && !urls.contains(&image.source)
        {
            urls.push(image.source.clone());
        }
    }
    urls
}

/// Map a pointer coordinate on a scrollbar track to a scroll position, with the
/// thumb CENTERED on the cursor (click a spot → the thumb lands there, drag
/// follows). `origin`/`len` are the track's start and length in cells on the
/// scroll axis; `content`/`viewport` size the thumb the same way the renderer
/// does. Returns a position clamped to `[0, content - viewport]`.
fn track_position(origin: u16, len: u16, pointer: u16, content: usize, viewport: usize) -> usize {
    let range = content.saturating_sub(viewport);
    let len = len as usize;
    if range == 0 || len == 0 {
        return 0;
    }
    let thumb = (viewport * len / content.max(1)).clamp(1, len);
    let denom = len.saturating_sub(thumb).max(1);
    let within = (pointer.saturating_sub(origin) as usize).min(len - 1);
    let thumb_top = within.saturating_sub(thumb / 2).min(denom);
    (thumb_top * range + denom / 2) / denom
}

impl App {
    pub fn new(host: Option<String>, port: u16) -> Self {
        // Like GNU telnet: no host argument drops you at the command prompt.
        let mode = match host {
            Some(_) => Mode::Session,
            None => Mode::Command,
        };
        let (enc_tx, enc_rx) = mpsc::channel(64);
        let (imgs_tx, imgs_rx) = mpsc::channel(64);
        let (download_tx, download_rx) = mpsc::channel(16);
        let (bookmark_tx, bookmark_rx) = mpsc::unbounded_channel();
        Self {
            mode,
            // In memory only, like the entry histories.
            vt: new_vt(24, 80),
            encoding: Encoding::Utf8,
            js_enabled: true,
            web_storage: crate::site_storage::web_storage(),
            service_windows: Default::default(),
            live_page: None,
            page_fullscreen: false,
            fullscreen_reply: None,
            chrome_hidden: false,
            page_images: None,
            page_rx: None,
            last_scroll_sent: None,
            image_sizes_sent: None,
            viewport_sent: None,
            session_history_sent: None,
            navigation: Default::default(),
            page_history_updates: 0,
            hover_sent: None,
            hover_want: None,
            scroll_intent: 0,
            region_geom_sent: std::collections::HashMap::new(),
            picker_open_sent: None,
            keyboard_drag: false,
            live_boundaries_sent: std::collections::HashSet::new(),
            region_scroll_sent: std::collections::HashMap::new(),
            region_live: std::collections::HashMap::new(),
            pending_decoded_urls: Vec::new(),
            live_regions_sent: std::collections::HashSet::new(),
            page_busy: false,
            pending_live_submit: None,
            page_js_errors: std::collections::HashSet::new(),
            replace_nav: false,
            declarative_refresh: None,
            declarative_refresh_canceled: false,
            pending_travel: None,
            document_generation: 0,
            current_from_post: false,
            nav_from_post: false,
            bells_seen: 0,
            input: String::new(),
            terminal_draft: None,
            terminal_size_sent: None,
            cursor: 0,
            select_anchor: None,
            spinner: 0,
            last_content_area: ratatui::layout::Rect::new(0, 0, 80, 24),
            last_status_row: 23,
            host,
            port,
            start_port: None,
            telnet_opened: false,
            connected: false,
            tls: false,
            terminal_tls: false,
            status: String::from("No connection. Ctrl-] for commands."),
            last_inner: (80, 24),
            last_mouse: None,
            session_history: History::default(),
            command_history: History::default(),
            browser: None,
            viewer: None,
            // Tests and pre-query startup get the universal fallback;
            // main installs the queried picker via set_picker.
            picker: Picker::halfblocks(),
            auto_protocol: ProtocolType::Halfblocks,
            fetch_rx: None,
            fetch_task: None,
            query_fetch_started: false,
            img_rx: None,
            file_dialog: None,
            last_file_actions: [None; 3],
            download_tx,
            download_rx,
            bookmarks: None,
            bookmark_filter: String::new(),
            bookmark_tx,
            bookmark_rx,
            downloads_in_flight: 0,
            image_cache: HashMap::new(),
            image_sizes: crate::layout2::ImageSizes::new(),
            image_alpha: std::collections::HashMap::new(),
            imgs_tx,
            imgs_rx,
            imgs_in_flight: HashSet::new(),
            failed_images: HashSet::new(),
            imgs_tasks: Vec::new(),
            image_protocols: HashMap::new(),
            image_encoding: HashSet::new(),
            failed_encodes: HashSet::new(),
            enc_tx,
            enc_rx,
            enc_epoch: 0,
            search_target: None,
            masked_input: false,
            prompt: None,
            ask_file: None,
            pending_dict: None,
            select_menu: None,
            input_picker: None,
            input_picker_cells: Vec::new(),
            range_adjustment: None,
            range_gesture_serial: 0,
            file_picker: None,
            page_beforeunload: false,
            pending_leave: None,
            next_unload_check: 0,
            unload_prompt: None,
            pending_file_pickers: std::collections::VecDeque::new(),
            file_picker_dir: None,
            last_file_picker_rows: None,
            file_picker_static: None,
            find: None,
            last_select_rect: None,
            last_vbar: None,
            last_hbars: Vec::new(),
            scroll_drag: None,
            notice: false,
            conn: None,
            events: None,
            quit: false,
        }
    }

    /// Install the terminal-queried graphics picker (once, at startup).
    pub fn set_picker(&mut self, picker: Picker) {
        self.auto_protocol = picker.protocol_type();
        // The picker remains frontend state. Its cell metrics are passed
        // explicitly into each terminal layout/adaptation call; canonical CSS
        // layout and concurrent page actors never read process-global cells.
        self.picker = picker;
    }

    /// Record whether the startup port was explicitly supplied by the CLI.
    pub fn set_start_port(&mut self, port: Option<u16>) {
        self.start_port = port;
    }

    /// A fetch or image encode is in flight (drives the loading pulse).
    pub fn loading(&self) -> bool {
        self.fetch_rx.is_some()
            || self.img_rx.is_some()
            || !self.imgs_in_flight.is_empty()
            || !self.image_encoding.is_empty()
            || self.downloads_in_flight > 0
            || self.page_busy
    }

    pub async fn run(mut self, mut terminal: DefaultTerminal) -> std::io::Result<()> {
        // (Terminal ownership for the panic hook is claimed in `main`, on this
        // same `block_on` thread — see `TERMINAL_OWNER`.)
        // Terminal input runs on its own reader thread feeding an mpsc channel
        // (the same shape as the telnet/fetch/image channels), NOT crossterm's
        // async `EventStream`. The reason is the coalescing drain below: a burst
        // of scroll/key events must be applied with ONE redraw, which means
        // peeking for already-queued events. The async stream can't be peeked
        // safely — its `poll_next` registers a single wake-task keyed on the
        // first waker to poll it and won't re-register while that task is live,
        // so polling it with a throwaway waker (`now_or_never`) strands the real
        // `select!` waker and deadlocks input. A channel drains with `try_recv`
        // with no such hazard. (crossterm's own `EventStream` uses an identical
        // background-reader thread internally; we just own the channel.)
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<TermEvent>();
        let (storage_tx, mut storage_rx) = mpsc::channel(1);
        crate::site_storage::set_wake(move || {
            let _ = storage_tx.try_send(());
        });
        std::thread::Builder::new()
            .name("trust-input".into())
            .spawn(move || {
                // Blocking reads off the (already mouse-captured, query-drained)
                // stdin; a closed receiver (app quit) or a read error ends it.
                while let Ok(event) = crossterm::event::read() {
                    if input_tx.send(event).is_err() {
                        break;
                    }
                }
            })
            .expect("spawn terminal input reader");
        let mut pending_wrap_target: Option<(usize, bool)> = None;
        let mut wrap_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
        // The hover dwell one-shot + the target it was armed for (a further
        // change restarts the timer, so the dwell measures REST, not age).
        let mut hover_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
        let mut pending_hover_target: Option<Option<usize>> = None;
        // Redraw economy: the last drawn visible-frame signature + terminal size,
        // so a wake that paints an identical browser frame skips the draw (and its
        // sixel re-render). `TRUST_NO_FRAME_SKIP` forces the old always-draw path.
        let mut last_frame_sig: Option<u64> = None;
        let mut last_term_size: Option<ratatui::layout::Size> = None;
        let frame_skip_off = std::env::var_os("TRUST_NO_FRAME_SKIP").is_some();
        // Tracks the `<select>` dropdown across frames. A sixel image is one
        // escape sequence anchored at its top-left cell; a popup covering the
        // middle of an image leaves that anchor cell unchanged, so ratatui's
        // cell diff never re-emits the sequence when the popup closes. Force a
        // full repaint on close (only when images are present) so the pixels
        // behind the dropdown come back.
        let mut menu_was_open = false;
        let mut cursor_style_seen = None;
        // The run loop only redraws on events; this ticker animates the
        // loading pulse while a fetch is pending (and is disabled, via
        // the select guard, the rest of the time).
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(120));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Draw once before connecting so the first NAWS negotiation reports
        // the widget's real size instead of the 80x24 default.
        terminal.draw(|frame| ui::draw(frame, &mut self))?;
        self.sync_vt_size().await;
        if let Some(host) = self.host.clone() {
            self.dispatch_open(&host, self.start_port);
        }

        while !self.quit {
            if let Some(error) = crate::site_storage::take_notice() {
                self.status = error;
            }
            let menu_open = self.select_menu.is_some()
                || self.file_picker.is_some()
                || self.input_picker.is_some();
            if menu_was_open && !menu_open && !self.image_protocols.is_empty() {
                terminal.clear()?;
            }
            menu_was_open = menu_open;
            // Redraw economy: skip the draw entirely when it would paint a
            // byte-identical visible browser frame (same signature AND same
            // terminal size). On an immediate-mode TUI every draw re-renders all
            // on-screen images from scratch — cheap for halfblocks, but each sixel
            // image rebuilds its full byte string per draw, so a background timer
            // ticking an off-screen node every second otherwise pegs a core
            // re-emitting unchanged emotes. A `None` signature (image viewer,
            // menus, prompts, loading) always draws. Kill switch:
            // `TRUST_NO_FRAME_SKIP`.
            let term_size = terminal.size().ok();
            let sig = self.browser_frame_sig();
            let skip = !frame_skip_off
                && sig.is_some()
                && sig == last_frame_sig
                && term_size == last_term_size;
            if *DIAG_FRAME && skip {
                REDUNDANT_DRAWS.with(|c| c.set(c.get() + 1));
            }
            last_frame_sig = sig;
            last_term_size = term_size;
            let _t_draw = std::time::Instant::now();
            if !skip {
                terminal.draw(|frame| ui::draw(frame, &mut self))?;
            }
            if *DIAG_FRAME {
                use std::io::Write;
                FRAME_DIAG.with(|d| {
                    let (mut n, mut us) = d.get();
                    if !skip {
                        n += 1;
                        us += _t_draw.elapsed().as_micros() as u64;
                    }
                    let now = std::time::Instant::now();
                    if FRAME_DIAG_LAST.with(|l| now.duration_since(l.get()).as_secs_f64()) >= 1.0 {
                        let (pus, pn, pfull, pdr) = PAGE_WORK.with(|w| w.replace((0, 0, 0, 0)));
                        let (ius, icount) = IMG_RELAYOUT.with(|c| c.replace((0, 0)));
                        let (raw_kb, doc_rows, reg_rows) = self.browser.as_ref().map_or((0, 0, 0), |g| {
                            (
                                g.doc.raw.len() / 1024,
                                g.doc.rows.len(),
                                g.doc.regions.iter().map(|r| r.buffer.len()).sum::<usize>(),
                            )
                        });
                        let imgr = IMG_RENDERS.swap(0, std::sync::atomic::Ordering::Relaxed);
                        // Per-image sixel sequence cache (vendored ratatui-image):
                        // at rest with on-screen sixels, hits≈img_renders and
                        // builds≈0 — that's the per-image-redraw cost being killed.
                        let seq_builds = ratatui_image::sliced::SIXEL_SEQ_BUILDS
                            .swap(0, std::sync::atomic::Ordering::Relaxed);
                        let seq_hits = ratatui_image::sliced::SIXEL_SEQ_HITS
                            .swap(0, std::sync::atomic::Ordering::Relaxed);
                        let seq_prewarms = ratatui_image::sliced::SIXEL_SEQ_PREWARMS
                            .swap(0, std::sync::atomic::Ordering::Relaxed);
                        let ev = EVT_TALLY.with(|t| t.replace([0; 5]));
                        let redun = REDUNDANT_DRAWS.with(|c| c.replace(0));
                        let cur_scroll = self.browser.as_ref().map_or(0, |g| g.scroll);
                        let cur_max = doc_rows.saturating_sub(self.last_inner.1 as usize);
                        let lss = self.last_scroll_sent;
                        let sint = self.scroll_intent;
                        let load_fetch = self.fetch_rx.is_some() || self.img_rx.is_some();
                        let load_images = self.imgs_in_flight.len();
                        let load_encodes = self.image_encoding.len();
                        let load_page = self.page_busy;
                        let _ = writeln!(
                            std::io::stderr(),
                            "DIAGFRAME draws/s={n} (redundant={redun}) draw={}ms | page_evt: {pn} calls {}ms (full_replaces={pfull} drains={pdr}) | img_relayout: {icount}x {}ms | raw={raw_kb}KB doc_rows={doc_rows} reg_rows={reg_rows} | load[fetch={load_fetch} images={load_images} encodes={load_encodes} page={load_page}] | SCROLL[pos={cur_scroll} max={cur_max} intent={sint} last_sent={lss:?}] | img_renders/s={imgr} sixel_seq[build={seq_builds} hit={seq_hits} prewarm={seq_prewarms}] evts[upd={} pat={} scr={} set={}]",
                            us / 1000,
                            pus / 1000,
                            ius / 1000,
                            ev[0], ev[1], ev[2], ev[3],
                        );
                        FRAME_DIAG_LAST.with(|l| l.set(now));
                        n = 0;
                        us = 0;
                    }
                    d.set((n, us));
                });
            }
            self.sync_vt_size().await;
            use vt100::CursorStyle;
            let cursor_style = if self.browser.is_none() && self.mode == Mode::Session {
                self.vt.screen().cursor_style()
            } else {
                CursorStyle::Default
            };
            if cursor_style_seen != Some(cursor_style) {
                use crossterm::cursor::SetCursorStyle;
                let style = match cursor_style {
                    CursorStyle::BlinkBlock => SetCursorStyle::BlinkingBlock,
                    CursorStyle::SteadyBlock => SetCursorStyle::SteadyBlock,
                    CursorStyle::BlinkUnderline => SetCursorStyle::BlinkingUnderScore,
                    CursorStyle::SteadyUnderline => SetCursorStyle::SteadyUnderScore,
                    CursorStyle::BlinkVerticalBar => SetCursorStyle::BlinkingBar,
                    CursorStyle::SteadyVerticalBar => SetCursorStyle::SteadyBar,
                    CursorStyle::Default => SetCursorStyle::DefaultUserShape,
                };
                crossterm::execute!(terminal.backend_mut(), style)?;
                cursor_style_seen = Some(cursor_style);
            }
            match self.pending_browser_wrap_target() {
                Some(target) if pending_wrap_target != Some(target) => {
                    pending_wrap_target = Some(target);
                    wrap_sleep = Some(Box::pin(tokio::time::sleep(RESIZE_WRAP_DEBOUNCE)));
                }
                Some(_) => {}
                None => {
                    pending_wrap_target = None;
                    wrap_sleep = None;
                }
            }
            // The hover dwell (same one-shot pattern as the resize re-wrap): a
            // pending pointer-target change arms it, a FURTHER change restarts
            // it, and it fires only once the pointer rests — so a sweep across
            // many targets dispatches only the one it settles on.
            match self.hover_want.map(|(t, _, _)| t) {
                Some(target) if pending_hover_target != Some(target) => {
                    pending_hover_target = Some(target);
                    hover_sleep = Some(Box::pin(tokio::time::sleep(HOVER_DWELL)));
                }
                Some(_) => {}
                None => {
                    pending_hover_target = None;
                    hover_sleep = None;
                }
            }
            self.sync_viewer_size();
            self.sync_image_encodes();

            // Did THIS iteration come from the live page (a self-driven
            // re-render)? Such a render restores `scroll` toward `scroll_intent`
            // and must NOT then overwrite the intent with the (transiently
            // shrink-clamped) display scroll — that's what the tail-sync below
            // skips, so a placeholder frame can't destroy the reader's place.
            let mut from_page = false;
            let declarative_refresh_deadline = self
                .declarative_refresh
                .as_ref()
                .map(|(deadline, _)| *deadline);
            // A page asking the user to confirm leaving it waits for them.
            let leave_deadline = self
                .pending_leave
                .as_ref()
                .filter(|_| self.unload_prompt.is_none())
                .map(|(_, _, deadline)| *deadline);
            tokio::select! {
                _ = storage_rx.recv() => {
                    if let Some(error) = crate::site_storage::take_notice() { self.status = error; }
                },
                event = input_rx.recv() => match event {
                    Some(event) => self.on_terminal_event(event).await,
                    None => break, // the input reader thread ended
                },
                event = recv_opt(&mut self.events) => match event {
                    Some(event) => self.on_telnet_event(event).await,
                    None => self.events = None,
                },
                msg = recv_opt(&mut self.fetch_rx) => match msg {
                    Some(msg) => self.on_fetch(msg),
                    None => self.fetch_rx = None,
                },
                msg = recv_opt(&mut self.img_rx) => match msg {
                    Some(msg) => self.on_img(msg),
                    None => self.img_rx = None,
                },
                Some(msg) = self.download_rx.recv() => self.on_download(msg),
                Some(msg) = self.bookmark_rx.recv() => self.on_bookmark(msg),
                Some(msg) = self.imgs_rx.recv() => self.on_img_load(msg),
                Some(msg) = self.enc_rx.recv() => self.on_enc(msg),
                Some(action) = self.service_windows.rx.recv() => self.service_window_action(action),
                evt = recv_opt(&mut self.page_rx) => match evt {
                    Some(evt) => {
                        from_page = true;
                        self.on_page_evt(evt);
                    }
                    None => {
                        // The actor is gone; the last render stands, and a
                        // navigation that waited on it goes ahead.
                        let leave = self.pending_leave.take();
                        self.retire_live_page();
                        if let Some((_, leave, _)) = leave {
                            self.run_leave(leave);
                        }
                    }
                },
                _ = async {
                    if let Some(sleep) = wrap_sleep.as_mut() {
                        sleep.as_mut().await;
                    }
                }, if wrap_sleep.is_some() => {
                    pending_wrap_target = None;
                    wrap_sleep = None;
                    self.sync_browser_wrap();
                },
                _ = async {
                    if let Some(sleep) = hover_sleep.as_mut() {
                        sleep.as_mut().await;
                    }
                }, if hover_sleep.is_some() => {
                    pending_hover_target = None;
                    hover_sleep = None;
                    self.commit_page_hover();
                },
                _ = async {
                    if let Some(deadline) = declarative_refresh_deadline {
                        tokio::time::sleep_until(deadline).await;
                    }
                }, if declarative_refresh_deadline.is_some() => {
                    self.follow_declarative_refresh();
                },
                _ = async {
                    if let Some(deadline) = leave_deadline {
                        tokio::time::sleep_until(deadline).await;
                    }
                }, if leave_deadline.is_some() => {
                    // The page did not answer in time: it cannot hold the
                    // user on it.
                    if let Some((_, leave, _)) = self.pending_leave.take() {
                        self.run_leave(leave);
                    }
                },
                _ = tick.tick(), if self.loading() => {
                    self.spinner = self.spinner.wrapping_add(1);
                },
            }

            // Coalesce input bursts into one redraw. A held arrow/wheel or key
            // autorepeat queues many scroll/key events; the `select!` above
            // takes ONE per loop and then redraws, and on an image-heavy HTTP
            // page each redraw emits a large sixel payload — so the backlog
            // drains slower than it fills and the view "slideshows" while input
            // lags behind. Drain every terminal event that is ALREADY queued and
            // apply it now, so the whole burst collapses into the single redraw
            // at the top of the next iteration. Self-adapting: `try_recv` finds
            // nothing when idle (idle stays idle, no busy-poll) and cheap
            // text/vt100 redraws never build a backlog, so only the slow sixel
            // pages actually coalesce. The cap guarantees we return to a draw
            // even under a continuous flood (e.g. mouse-move spam during a drag).
            let mut drained = 0;
            while !self.quit && drained < 512 {
                match input_rx.try_recv() {
                    Ok(ev) => {
                        self.on_terminal_event(ev).await;
                        drained += 1;
                    }
                    Err(_) => break, // Empty (nothing queued) or Disconnected
                }
            }
            let telnet_budget = std::time::Instant::now();
            let mut telnet_bytes = 0;
            for _ in 0..64 {
                if telnet_bytes >= 64 * 1024
                    || telnet_budget.elapsed() >= std::time::Duration::from_millis(4)
                {
                    break;
                }
                let event = self
                    .events
                    .as_mut()
                    .and_then(|events| events.try_recv().ok());
                let Some(event) = event else {
                    break;
                };
                if let telnet::Event::Data(bytes) = &event {
                    telnet_bytes += bytes.len();
                }
                self.on_telnet_event(event).await;
            }
            // Coalesce inline-image decodes the same way: the `select!` took ONE
            // `imgs_rx` message; drain the rest that are already ready, then do a
            // SINGLE relayout. A page load fetches dozens of images that finish in
            // a burst, and a churning live page (Twitch's rotating previews) keeps
            // streaming them — relaying out the whole 396KB doc once PER image
            // pegged a core. Cache them all, relayout once.
            let mut drained_imgs = 0;
            while drained_imgs < 512 {
                match self.imgs_rx.try_recv() {
                    Ok(msg) => {
                        self.on_img_load(msg);
                        drained_imgs += 1;
                    }
                    // Empty (the channel never closes — the app holds a sender).
                    Err(_) => break,
                }
            }
            self.apply_pending_image_decodes();
            // Record the user's intended scroll, the value a self-driven live
            // re-render restores toward (so a transient document shrink can't pop
            // the view permanently — see `scroll_intent`). Sync after any user/
            // resize/fetch-driven iteration, but NOT after a pure live re-render
            // (which manages the intent itself); a re-render that also coincided
            // with drained user input (`drained > 0`) still syncs, so a scroll
            // during a render frame isn't lost.
            if (!from_page || drained > 0)
                && let Some(s) = self.browser.as_ref().map(|g| g.scroll)
            {
                self.scroll_intent = s;
            }
            // After the input burst is coalesced, push the (now settled) scroll
            // position to the live page so its infinite-scroll / lazy-load logic
            // reacts. A no-op when the scroll row didn't move (the common case).
            // The true viewport goes FIRST (the engine's scroll clamp and IO
            // root read innerHeight), then the settled scroll position.
            self.sync_terminal_focus();
            self.sync_page_viewport();
            self.answer_fullscreen_request();
            self.sync_page_scroll();
            self.sync_page_session_history();
            self.start_visible_lazy_image_loads();
            // And any freshly decoded image sizes, so the engine measures
            // images exactly like the app renders them (one geometry truth).
            self.sync_page_image_sizes();
            // Push each inner-scroll region's measured geometry back to the page
            // so its `scrollHeight`/`clientHeight` getters read TRUE values (the
            // conditional chat-pin reads them). Diffed — a no-op when unchanged.
            self.sync_region_state();
            // HTML #selector-open: the select whose drop-down box is shown.
            self.sync_picker_state();
            // Tell the actor which scroll boxes are CURRENTLY clipped regions, so
            // it patches a mutation only when confined to one (and a non-region
            // scroll box takes the full path, never a failed patch). Diffed.
            self.sync_live_regions();
            // Tell the actor which inline IFC boundaries the app has cached, so
            // it proposes a general inline patch only when the box is splice-able
            // (incremental-layout contract §14). Diffed.
            self.sync_live_boundaries();
        }
        // The browser ends: the live page unloads (HTML
        // #unload-a-document-and-its-descendants).
        self.drop_live_page();
        Ok(())
    }

    /// Resize the emulated screen (and renegotiate NAWS) when the widget's
    /// inner area changed during the last draw.
    async fn sync_vt_size(&mut self) {
        let (cols, rows) = crate::terminal::bounded_size(self.last_inner.0, self.last_inner.1);
        self.vt.resize(cols, rows);
        if self.terminal_size_sent != Some((cols, rows))
            && let Some(conn) = &self.conn
            && conn
                .commands
                .try_send(telnet::Command::Resize { cols, rows })
                .is_ok()
        {
            self.terminal_size_sent = Some((cols, rows));
        }
    }

    fn on_mouse_event(&mut self, mouse: MouseEvent) {
        // Remember the cursor cell so a later keyboard PgUp/PgDn can scroll the
        // region under it.
        self.last_mouse = Some((mouse.column, mouse.row));
        if self.input_picker.is_some() && self.unload_prompt.is_none() {
            self.input_picker_mouse(mouse);
            return;
        }
        // A left-click on the chrome opens the command console — a
        // discoverable alternative to Tab/Ctrl-], in EVERY mode and view
        // (handled before the viewer/dropdown/browser grabs below, since the
        // chrome rows never overlap them). The top address bar prefills the
        // console with the current page's address (an editable address bar);
        // the bottom status line opens it as-is.
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) && !self.chrome_hidden {
            let title_row = self.last_content_area.y.saturating_sub(1);
            if mouse.row == title_row {
                if self.finish_form_edit() {
                    self.dispatch_page_focus(None);
                }
                self.open_command_with_address();
                return;
            }
            if mouse.row == self.last_status_row {
                if self.finish_form_edit() {
                    self.dispatch_page_focus(None);
                }
                self.open_command();
                return;
            }
        }
        if self.unload_prompt.is_some() {
            return;
        }
        if self.file_picker.is_some() {
            self.file_picker_mouse(mouse);
            return;
        }
        if self.file_dialog.is_some() {
            if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                && let Some(action) = self.last_file_actions.iter().position(|rect| {
                    rect.is_some_and(|rect| rect.contains((mouse.column, mouse.row).into()))
                })
            {
                self.activate_file_action(action);
            }
            return;
        }
        if self.viewer.is_some() {
            return; // nothing to scroll in the image viewer
        }
        // An open <select> dropdown grabs the mouse: wheel scrolls the
        // options, a click inside picks one, a click outside cancels.
        if self.select_menu.is_some() {
            self.select_menu_mouse(mouse);
            return;
        }
        if self.range_pointer_event(mouse) {
            return;
        }
        if self.connected
            && self.browser.is_none()
            && self.mode == Mode::Session
            && self
                .last_content_area
                .contains((mouse.column, mouse.row).into())
        {
            use crate::terminal::MouseAction;
            let button = |button| match button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
                _ => 3,
            };
            let action = match mouse.kind {
                MouseEventKind::Down(b) => Some(MouseAction::Press(button(b))),
                MouseEventKind::Up(b) => Some(MouseAction::Release(button(b))),
                MouseEventKind::Drag(b) => Some(MouseAction::Motion(Some(button(b)))),
                MouseEventKind::Moved => Some(MouseAction::Motion(None)),
                MouseEventKind::ScrollUp => Some(MouseAction::Wheel(true)),
                MouseEventKind::ScrollDown => Some(MouseAction::Wheel(false)),
                _ => None,
            };
            let modifiers = crate::core::Modifiers {
                shift: mouse.modifiers.contains(KeyModifiers::SHIFT),
                control: mouse.modifiers.contains(KeyModifiers::CONTROL),
                alt: mouse.modifiers.contains(KeyModifiers::ALT),
                meta: false,
            };
            if let Some(bytes) = action.and_then(|action| {
                self.vt.encode_mouse(
                    mouse.row - self.last_content_area.y,
                    mouse.column - self.last_content_area.x,
                    action,
                    modifiers,
                )
            }) {
                if let Some(conn) = &self.conn
                    && let Err(error) = conn.commands.try_send(telnet::Command::Send(bytes))
                {
                    self.status = error.to_string();
                }
                return;
            }
        }
        // Scrollbar drag: a left-press on a drawn scrollbar track grabs it, and
        // subsequent motion (Drag) seeks it until the button is released — the
        // pointer counterpart to keyboard scrolling. Handled before the browser
        // hover/click grab so a drag begun on the bar never also follows a link.
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(d) = self.scrollbar_at(mouse.column, mouse.row) {
                    self.stop_range_adjustment(true);
                    self.scroll_drag = Some(d);
                    self.seek_scroll_drag(mouse.column, mouse.row);
                    return;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.scroll_drag.is_some() => {
                self.seek_scroll_drag(mouse.column, mouse.row);
                return;
            }
            MouseEventKind::Up(MouseButton::Left) => self.scroll_drag = None,
            _ => {}
        }
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && self.mode == Mode::Search
            && matches!(self.search_target, Some(Link::Form { .. }))
            && self.mouse_in_content_area(mouse.column, mouse.row)
        {
            // Hit-test the frame the user actually clicked, before closing
            // the prompt changes viewport height and may rewrap the page.
            let on_link = self.browser_mouse_hover(mouse.column, mouse.row);
            let link = on_link.then(|| self.selected_link()).flatten();
            if link == self.search_target {
                let actor = self.page_focus_actor(link.as_ref(), mouse.column, mouse.row);
                self.dispatch_primary_pointer(actor, true, mouse.column, mouse.row);
                return; // Clicking the same field must not discard its draft.
            }
            let actor = self.page_focus_actor(link.as_ref(), mouse.column, mouse.row);
            self.finish_form_edit();
            self.browser_primary_down(link, actor, mouse);
            return;
        }
        // 3 lines per wheel click, matching terminal convention.
        match (mouse.kind, self.browser.is_some()) {
            (MouseEventKind::ScrollUp, false) => self.scroll_by(3),
            (MouseEventKind::ScrollDown, false) => self.scroll_by(-3),
            (MouseEventKind::ScrollUp, true) => self.browser_wheel(-3, mouse.column, mouse.row),
            (MouseEventKind::ScrollDown, true) => self.browser_wheel(3, mouse.column, mouse.row),
            (MouseEventKind::Down(MouseButton::Mouse4), true) if self.mode == Mode::Session => {
                self.leave_page(Leave::Back);
            }
            (MouseEventKind::Down(MouseButton::Mouse5), true) if self.mode == Mode::Session => {
                self.leave_page(Leave::Forward);
            }
            (MouseEventKind::Drag(MouseButton::Left), true)
                if self.mode == Mode::Session && self.live_page.is_some() =>
            {
                let on_link = self.browser_mouse_hover(mouse.column, mouse.row);
                let link = on_link.then(|| self.selected_link()).flatten();
                let node = self.page_focus_actor(link.as_ref(), mouse.column, mouse.row);
                let (x, y) = self.viewport_px_of(mouse.column, mouse.row);
                if let Some(handle) = &self.live_page {
                    let _ = handle.try_send_user(crate::js::PageCmd::Hover {
                        node,
                        x,
                        y,
                        metadata: Default::default(),
                    });
                }
            }
            (MouseEventKind::Moved, true) if self.mode == Mode::Session => {
                let on_link = self.browser_mouse_hover(mouse.column, mouse.row);
                // Hovering onto a link supersedes a sticky `notice` (the
                // mpv-launch confirmation, a fetch error) so the bar shows the
                // link preview again instead of pinning the old message.
                self.notice = self.notice && !on_link;
            }
            (MouseEventKind::Down(MouseButton::Left), true)
                if self.mode == Mode::Session
                    && self.mouse_in_content_area(mouse.column, mouse.row) =>
            {
                let on_link = self.browser_mouse_hover(mouse.column, mouse.row);
                let link = on_link.then(|| self.selected_link()).flatten();
                let actor = self.page_focus_actor(link.as_ref(), mouse.column, mouse.row);
                self.browser_primary_down(link, actor, mouse);
            }
            (MouseEventKind::Up(MouseButton::Left), true)
                if self.mode == Mode::Session
                    || (self.mode == Mode::Search
                        && matches!(self.search_target, Some(Link::Form { .. }))) =>
            {
                // UI Events #handle-native-mouse-click: the live page's actor
                // decides from its own hit tests whether this release
                // generates a click, and runs it with its activation behavior.
                let on_link = self.browser_mouse_hover(mouse.column, mouse.row);
                let link = on_link.then(|| self.selected_link()).flatten();
                let actor = self.page_focus_actor(link.as_ref(), mouse.column, mouse.row);
                self.dispatch_primary_pointer(actor, false, mouse.column, mouse.row);
            }
            _ => {}
        }
    }

    fn browser_primary_down(
        &mut self,
        link: Option<Link>,
        actor: Option<usize>,
        mouse: MouseEvent,
    ) {
        self.stop_range_adjustment(false);
        if self.begin_range_pointer(link.as_ref(), actor, mouse) {
            return;
        }
        self.dispatch_primary_pointer(actor, true, mouse.column, mouse.row);
        // A live page's script targets activate through the actor's
        // own click of the press and release.
        if let Some(link) = link
            && !(self.live_page.is_some() && matches!(link, Link::JsClick { .. }))
        {
            self.browser_follow_link(link);
        }
    }

    /// Clicking away commits a form draft, not a Gopher/Gemini query or a
    /// command. Never execute a navigation merely because its prompt blurred.
    fn finish_form_edit(&mut self) -> bool {
        if self.mode != Mode::Search || !matches!(self.search_target, Some(Link::Form { .. })) {
            return false;
        }
        let value = std::mem::take(&mut self.input);
        self.cursor = 0;
        self.select_anchor = None;
        self.masked_input = false;
        self.mode = Mode::Session;
        self.run_search(&value);
        true
    }

    fn page_focus_actor(&self, link: Option<&Link>, col: u16, row: u16) -> Option<usize> {
        match link {
            Some(Link::Form { form, field }) => {
                self.browser
                    .as_ref()?
                    .doc
                    .forms
                    .get(*form)?
                    .fields
                    .get(*field)?
                    .live_node
            }
            Some(Link::JsClick { node, .. }) => Some(*node),
            _ => self.pointer_hit(col, row).hover,
        }
    }

    fn dispatch_page_focus(&self, node: Option<usize>) {
        if let Some(handle) = &self.live_page {
            let _ = handle.try_send_user(crate::js::PageCmd::Focus(node));
        }
    }

    fn dispatch_primary_pointer(&self, node: Option<usize>, pressed: bool, col: u16, row: u16) {
        if let Some(handle) = &self.live_page {
            let (x, y) = self.viewport_px_of(col, row);
            let _ = handle.try_send_user(crate::js::PageCmd::PointerButton {
                node,
                pressed,
                x,
                y,
                button: 0,
                metadata: crate::js::PointerMetadata::default(),
            });
        }
    }

    /// Open the command console (the same state Tab/Ctrl-] enters).
    fn clear_gemini_input(&mut self) {
        if self
            .prompt
            .as_ref()
            .is_some_and(crate::prompt::Prompt::is_protocol_handler)
        {
            self.status = String::from("Link canceled.");
        }
        if self.masked_input
            || matches!(self.search_target, Some(Link::Gemini(_)))
            || self.prompt.is_some()
        {
            self.input.clear();
            self.cursor = 0;
            self.select_anchor = None;
            self.search_target = None;
            self.prompt = None;
            self.pending_dict = None;
            self.masked_input = false;
        }
    }

    /// Collect one line for a shared prompt in the Search editor.
    fn open_prompt(&mut self, prompt: crate::prompt::Prompt) {
        self.clear_gemini_input();
        self.input = prompt.initial.clone();
        self.cursor = self.input.chars().count();
        self.select_anchor = None;
        self.masked_input = prompt.sensitive;
        self.status = prompt.label();
        self.notice = true;
        self.prompt = Some(prompt);
        self.mode = Mode::Search;
    }

    fn open_command(&mut self) {
        self.stop_range_adjustment(true);
        if self.mode == Mode::Session
            && self.browser.is_none()
            && self.viewer.is_none()
            && (self.conn.is_some() || self.host.is_some())
        {
            self.terminal_draft = Some((
                std::mem::take(&mut self.input),
                self.cursor,
                self.select_anchor.take(),
            ));
            self.cursor = 0;
            self.select_anchor = None;
        }
        self.clear_gemini_input();
        // UA bottom sheets never stack. Dismissing this view does not touch a
        // transfer already moved into background ownership.
        self.file_dialog = None;
        self.mode = Mode::Command;
        self.prompt = None;
        self.select_menu = None;
    }

    /// Open the command console prefilled with the current page's address,
    /// cursor at the end — an editable address bar. With nothing addressable
    /// on screen it behaves exactly like `open_command`.
    fn open_command_with_address(&mut self) {
        self.open_command();
        if let Some(addr) = self.current_address() {
            self.cursor = addr.chars().count();
            self.input = addr;
            self.select_anchor = None;
        }
    }

    /// The address shown in the top title bar, if any: the image viewer's
    /// URL, else the browser document's URL, else the connected telnet
    /// `host:port`. Mirrors the title logic in `ui::draw` so a top-bar click
    /// prefills the console with exactly what the bar displays.
    fn current_address(&self) -> Option<String> {
        match (&self.viewer, &self.browser) {
            (Some(v), _) => Some(v.url.to_string()),
            (None, Some(g)) => Some(g.doc.url.to_string()),
            (None, None) => self
                .host
                .as_ref()
                .map(|host| format!("{host}:{port}", port = self.port)),
        }
    }

    /// Ctrl-] / Tab: toggle between the command console and the session.
    /// From find it dismisses the find box (clearing its query) on the way
    /// to the console; any pending identity prompt or dropdown is cancelled.
    fn toggle_command_mode(&mut self) {
        self.clear_gemini_input();
        if self.mode == Mode::Find {
            self.input.clear();
            self.cursor = 0;
        }
        self.find = None;
        self.file_dialog = None;
        if self.mode == Mode::Command {
            self.mode = Mode::Session;
            self.restore_terminal_draft();
        } else {
            self.open_command();
        }
        self.prompt = None;
        self.select_menu = None;
    }

    fn restore_terminal_draft(&mut self) {
        if let Some((draft, cursor, select_anchor)) = self.terminal_draft.take()
            && self.browser.is_none()
            && self.viewer.is_none()
        {
            self.input = draft;
            self.cursor = cursor;
            self.select_anchor = select_anchor;
        }
    }

    /// Mouse hover/click target in the browser, dispatching by layout model:
    /// HTTP laid-out docs use the 2D item hit-test (which also feeds the live
    /// hover pipeline — one scan serves both), gopher/gemini the line-based
    /// one. Returns whether an interactive target was hit.
    fn browser_mouse_hover(&mut self, col: u16, row: u16) -> bool {
        match self.browser.as_ref() {
            // A modal/top-layer or fixed-only document can have no scrolling
            // rows at all. Its pinned controls are still painted and must use
            // the HTTP/layout hit-test path; routing such a page through the
            // line-model gopher hit-test made visible consent/dialog buttons
            // inert (UI Events click targeting and HTML activation do not
            // depend on document height).
            Some(g) if g.doc.laid_out() || !g.doc.fixed.is_empty() => {
                self.http_mouse_hover(col, row)
            }
            Some(_) => self.gopher_mouse_hover(col, row),
            None => false,
        }
    }

    /// gopher/gemini hover: select the link line under the cursor (sticky —
    /// hovering off a link leaves the highlight where it is, matching the
    /// gopherus keyboard/scroll model). Returns whether a link was hit.
    fn gopher_mouse_hover(&mut self, col: u16, row: u16) -> bool {
        let Some(idx) = self.gopher_hit_test(col, row) else {
            return false;
        };
        if let Some(g) = &mut self.browser {
            g.selected = Some(idx);
        }
        true
    }

    /// The gopher/gemini document line under the cursor, if it carries a link.
    fn gopher_hit_test(&self, col: u16, row: u16) -> Option<usize> {
        if !self.mouse_in_content_area(col, row) {
            return None;
        }
        let g = self.browser.as_ref()?;
        if g.doc.laid_out() {
            return None;
        }
        let local_row = row.saturating_sub(self.last_content_area.y) as usize;
        let line_idx = g.scroll + local_row;
        g.doc
            .line_link(line_idx)
            .map(|_| g.doc.link_owner(line_idx))
    }

    async fn on_terminal_event(&mut self, event: TermEvent) {
        match &event {
            TermEvent::FocusGained | TermEvent::Key(_) | TermEvent::Paste(_) => {
                self.terminal_focus_changed(true);
            }
            TermEvent::FocusLost => {
                self.stop_range_adjustment(true);
                self.terminal_focus_changed(false);
            }
            _ => {}
        }
        let key = match event {
            TermEvent::Key(key) => key,
            TermEvent::Mouse(mouse) => {
                self.on_mouse_event(mouse);
                return;
            }
            TermEvent::Paste(text) => {
                self.on_paste(text).await;
                return;
            }
            _ => return,
        };
        if key.kind == KeyEventKind::Release {
            self.range_nav(key);
            return;
        }

        // A page's question whether to leave it is modal until answered.
        if self.unload_prompt.is_some() {
            self.unload_prompt_key(key);
            return;
        }
        if self.input_picker.is_some() {
            self.input_picker_key(key);
            return;
        }
        // An open file prompt is modal: it owns every key, Tab included (path
        // completion), until the user chooses files or dismisses it.
        if self.file_picker.is_some() {
            self.file_picker_key(key);
            return;
        }

        if !(self.conn.is_some() && self.browser.is_none() && self.viewer.is_none())
            && matches!(key.code, KeyCode::Char('b' | 'B'))
        {
            if key.modifiers == KeyModifiers::CONTROL {
                self.bookmark_command("bookmark");
                return;
            }
            if key.modifiers == KeyModifiers::ALT {
                self.bookmark_command("bookmarks");
                return;
            }
        }

        // Ctrl-] — GNU telnet's escape character — toggles command mode.
        // Legacy terminal input delivers it as raw byte 0x1D, which
        // crossterm reports as Ctrl-5; the kitty protocol reports Ctrl-].
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char(']') | KeyCode::Char('5'))
        {
            self.toggle_command_mode();
            return;
        }

        // Tab opens the command console — a friendlier alias for Ctrl-].
        // In character-at-a-time sessions Tab is a real keystroke the remote
        // needs (menus/forms), so it's only intercepted when keys aren't
        // already going straight to the remote.
        if key.code == KeyCode::Tab
            && key.modifiers.is_empty()
            && !(self.mode == Mode::Session && self.conn.is_some() && self.file_dialog.is_none())
        {
            self.toggle_command_mode();
            return;
        }

        if self.mode == Mode::Session && self.file_dialog.is_some() {
            match key.code {
                KeyCode::Left | KeyCode::Up => {
                    if let Some(dialog) = &mut self.file_dialog {
                        dialog.selected = (dialog.selected + 2) % 3;
                    }
                }
                KeyCode::Right | KeyCode::Down => {
                    if let Some(dialog) = &mut self.file_dialog {
                        dialog.selected = (dialog.selected + 1) % 3;
                    }
                }
                KeyCode::Enter => {
                    let action = self
                        .file_dialog
                        .as_ref()
                        .map_or(2, |dialog| dialog.selected);
                    self.activate_file_action(action);
                }
                KeyCode::Char('s' | 'S') => self.activate_file_action(0),
                KeyCode::Char('o' | 'O') => self.activate_file_action(1),
                KeyCode::Char('c' | 'C') | KeyCode::Esc => self.activate_file_action(2),
                _ => {}
            }
            return;
        }

        // The image viewer sits over the browser: any of the "back"
        // keys close it, returning to the page (or terminal) beneath.
        if self.mode == Mode::Session && self.viewer.is_some() {
            self.notice = false;
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Left | KeyCode::Backspace | KeyCode::Char('q')
            ) {
                self.viewer = None;
                self.status = String::from("Image closed.");
            }
            return;
        }

        // An open <select> dropdown is modal over the browser: it captures
        // keys until the user picks an option or cancels.
        if self.mode == Mode::Session && self.select_menu.is_some() {
            self.select_menu_nav(key);
            return;
        }
        if self.range_nav(key) {
            return;
        }

        // Ctrl-F opens in-page find over a browser doc. In a telnet session
        // (no browser) it falls through to the remote, so full-screen apps
        // keep their Ctrl-F (the char-mode invariant is untouched).
        if self.mode == Mode::Session
            && self.browser.is_some()
            && key.code == KeyCode::Char('f')
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            self.open_find();
            return;
        }

        // Find mode owns navigation keys (next/prev/close); text-editing keys
        // fall through to the shared line editor below, after which the
        // query is re-scanned (a no-op when it didn't change).
        if self.mode == Mode::Find {
            let shift = key.modifiers.contains(KeyModifiers::SHIFT);
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Esc => {
                    self.close_find();
                    return;
                }
                KeyCode::Enter => {
                    if shift {
                        self.find_prev();
                    } else {
                        self.find_next();
                    }
                    return;
                }
                // Ctrl-F / Ctrl-G cycle matches; Up/Down do too, so prev works
                // even where the terminal can't deliver Shift-Enter.
                KeyCode::Char('f' | 'g') if ctrl => {
                    if shift {
                        self.find_prev();
                    } else {
                        self.find_next();
                    }
                    return;
                }
                KeyCode::Up => {
                    self.find_prev();
                    return;
                }
                KeyCode::Down => {
                    self.find_next();
                    return;
                }
                _ => {}
            }
        }

        // HTML #close-requests: on a live page, Esc is a close request the
        // page handles first (exiting fullscreen, the Escape keydown, then its
        // close watchers: modal dialogs, popovers, CloseWatcher). Only when
        // nothing there consumes it does the reply stop loading — keeping
        // the page and its scripts. `kill` drops the page instead.
        if self.mode == Mode::Session
            && key.code == KeyCode::Esc
            && self.browser.is_some()
            && self.live_page.is_some()
        {
            let modifiers = crate::core::Modifiers {
                shift: key.modifiers.contains(KeyModifiers::SHIFT),
                control: key.modifiers.contains(KeyModifiers::CONTROL),
                alt: key.modifiers.contains(KeyModifiers::ALT),
                meta: key.modifiers.contains(KeyModifiers::SUPER),
            };
            let sent = self.live_page.as_ref().is_some_and(|page| {
                page.try_send_user(crate::js::PageCmd::CloseRequest { modifiers })
                    .is_ok()
            });
            if !sent {
                self.stop_loading_keep_page();
            }
            return;
        }
        // The browser captures session-mode keys while open. HTTP laid-out
        // docs use the 2D item model (Enter follows, Backspace backs, arrows
        // move the selection laterally and vertically); gopher/gemini keep
        // the gopherus line model.
        if self.mode == Mode::Session && self.browser.is_some() {
            if self.browser.as_ref().is_some_and(|g| g.doc.laid_out()) {
                self.http_nav(key);
            } else {
                self.browser_nav(key);
            }
            return;
        }

        // Character-at-a-time mode: every keystroke goes straight to the
        // remote end, which does the echoing.
        if self.mode == Mode::Session && (self.host.is_some() || self.conn.is_some()) {
            if self
                .vt
                .scroll_key(&crate::terminal::from_crossterm(key), self.connected)
            {
                return;
            }
            if !self.connected && !matches!(key.code, KeyCode::Esc) {
                self.status = "Telnet connection is not ready. COMMAND: status / reconnect".into();
                return;
            }
        }
        if self.mode == Mode::Session && self.char_mode() {
            match self.vt.encode_key(&crate::terminal::from_crossterm(key)) {
                Ok(Some(bytes)) => {
                    self.send_input(bytes).await;
                }
                Err(error) => self.status = error,
                Ok(None) => {}
            }
            return;
        }

        if self.mode == Mode::Session
            && self.conn.is_some()
            && !matches!(key.code, KeyCode::Home | KeyCode::End)
            && (key.modifiers.contains(KeyModifiers::CONTROL)
                || key.code == KeyCode::Tab
                || key.code == KeyCode::Backspace)
        {
            let encoded = if key.code == KeyCode::Tab && key.modifiers.is_empty() {
                Ok(Some(vec![9]))
            } else {
                self.vt.encode_key(&crate::terminal::from_crossterm(key))
            };
            if let Ok(Some(bytes)) = encoded {
                use crate::terminal::LineControl;
                match self.vt.line_control(bytes) {
                    LineControl::EraseCharacter => {
                        if self.selection().is_some() {
                            self.delete_selection();
                        } else {
                            let cursor = self.byte_cursor();
                            let start =
                                crate::terminal::Terminal::previous_grapheme(&self.input, cursor);
                            self.input.replace_range(start..cursor, "");
                            self.cursor = self.input[..start].chars().count();
                        }
                    }
                    LineControl::EraseLine => {
                        self.input.clear();
                        self.cursor = 0;
                        self.select_anchor = None;
                    }
                    LineControl::EraseWord => {
                        let prefix = &self.input[..self.byte_cursor()];
                        let start = prefix
                            .trim_end()
                            .rfind(char::is_whitespace)
                            .map_or(0, |byte| byte + 1);
                        self.input.replace_range(start..self.byte_cursor(), "");
                        self.cursor = self.input[..start].chars().count();
                        self.select_anchor = None;
                    }
                    LineControl::Insert(text) => {
                        self.delete_selection();
                        self.input.insert_str(self.byte_cursor(), &text);
                        self.cursor += text.chars().count();
                    }
                    LineControl::Send(bytes) => {
                        self.send_input(bytes).await;
                        return;
                    }
                }
                self.session_history.detach();
            }
            return;
        }

        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Esc if matches!(self.mode, Mode::Command | Mode::Search) => {
                self.clear_gemini_input();
                self.mode = Mode::Session;
                self.select_anchor = None;
                self.restore_terminal_draft();
                self.search_target = None;
                self.prompt = None;
                self.pending_dict = None;
            }
            // Esc in a line-mode session opens command mode, like
            // Ctrl-]. (Char-mode sessions never reach here — their Esc
            // goes to the remote, where full-screen apps need it.)
            KeyCode::Esc => {
                self.open_command();
                self.select_anchor = None;
            }
            KeyCode::Enter if self.mode == Mode::Session => self.send_line().await,
            KeyCode::Enter => {
                let line = std::mem::take(&mut self.input);
                self.cursor = 0;
                self.select_anchor = None;
                if !self.masked_input && self.mode != Mode::Session {
                    self.active_history().push(&line);
                }
                match self.mode {
                    Mode::Session => unreachable!("session Enter is handled above"),
                    Mode::Command => {
                        self.mode = Mode::Session;
                        self.execute_command(&line).await;
                        if self.mode == Mode::Session {
                            self.restore_terminal_draft();
                        }
                    }
                    Mode::Search => {
                        self.mode = Mode::Session;
                        self.run_search(&line);
                    }
                    // Find handles Enter (next/prev) in its own block above.
                    Mode::Find => {}
                }
            }
            // In session mode, control chords bypass the input field and go
            // straight to the remote end (Ctrl-C, Ctrl-D, Ctrl-Z, ...).
            KeyCode::Tab if self.mode == Mode::Session => {
                self.input.insert(self.byte_cursor(), '\t');
                self.cursor += 1;
            }
            KeyCode::Char('u')
                if self.mode == Mode::Session && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.input.clear();
                self.cursor = 0;
                self.select_anchor = None;
            }
            KeyCode::Char('w')
                if self.mode == Mode::Session && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                let prefix = &self.input[..self.byte_cursor()];
                let start = prefix
                    .trim_end()
                    .rfind(char::is_whitespace)
                    .map_or(0, |byte| byte + 1);
                self.input.replace_range(start..self.byte_cursor(), "");
                self.cursor = self.input[..start].chars().count();
                self.select_anchor = None;
            }
            KeyCode::Char(c)
                if self.mode == Mode::Session && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                let upper = c.to_ascii_uppercase();
                if ('@'..='_').contains(&upper) {
                    self.send_input(vec![upper as u8 & 0x1f]).await;
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                // Typing over a selection replaces it.
                self.delete_selection();
                self.input.insert(self.byte_cursor(), c);
                self.cursor += 1;
                self.active_history().detach();
            }
            KeyCode::Backspace | KeyCode::Delete if self.selection().is_some() => {
                self.delete_selection();
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.input.remove(self.byte_cursor());
                self.active_history().detach();
            }
            KeyCode::Delete if self.cursor < self.input.chars().count() => {
                self.input.remove(self.byte_cursor());
                self.active_history().detach();
            }
            KeyCode::Up
                if !self.masked_input && !(self.mode == Mode::Session && self.vt.remote_echo()) =>
            {
                let current = self.input.clone();
                if let Some(text) = self.active_history().up(&current) {
                    self.cursor = text.chars().count();
                    self.input = text;
                    self.select_anchor = None;
                }
            }
            KeyCode::Down
                if !self.masked_input && !(self.mode == Mode::Session && self.vt.remote_echo()) =>
            {
                if let Some(text) = self.active_history().down() {
                    self.cursor = text.chars().count();
                    self.input = text;
                    self.select_anchor = None;
                }
            }
            KeyCode::Left => self.move_cursor(self.cursor.saturating_sub(1), shift),
            KeyCode::Right => {
                self.move_cursor((self.cursor + 1).min(self.input.chars().count()), shift)
            }
            KeyCode::Home => self.move_cursor(0, shift),
            KeyCode::End => self.move_cursor(self.input.chars().count(), shift),
            _ => {}
        }

        // A text edit in the find box re-scans the doc (no-op if the query
        // didn't actually change, e.g. cursor moves).
        if self.mode == Mode::Find {
            self.recompute_find();
        }
    }

    /// Replace the emulator with a fresh one, sized to the current widget.
    /// A dead session can leave a scroll region (DECSTBM), origin mode, or
    /// the alternate screen active; without a reset those confine the next
    /// session's output — e.g. every line overwriting itself on the bottom
    /// row inside a stale one-line scroll region.
    fn reset_screen(&mut self) {
        let (cols, rows) = self.last_inner;
        let mut fresh = new_vt(rows.max(1), cols.max(1));
        fresh.crlf = self.vt.crlf;
        fresh.input_mode = self.vt.input_mode;
        fresh.encoding = self.encoding;
        self.vt = fresh;
        self.bells_seen = 0;
    }

    /// Scroll the session view through vt100's scrollback buffer.
    /// Positive deltas scroll toward older output.
    fn scroll_by(&mut self, delta: i32) {
        let cur = self.vt.screen().scrollback() as i64;
        let new = (cur + i64::from(delta)).max(0) as usize;
        // set_scrollback clamps to the rows actually buffered.
        self.vt.screen_mut().set_scrollback(new);
    }

    /// The history matching what the input field currently feeds.
    fn active_history(&mut self) -> &mut History {
        match self.mode {
            Mode::Session => &mut self.session_history,
            // Find never pushes/recalls history (its Up/Down navigate matches),
            // but the shared editor calls `detach()` while typing — harmless.
            Mode::Command | Mode::Search | Mode::Find => &mut self.command_history,
        }
    }

    /// Open in-page find over the current browser doc (Ctrl-F).
    fn open_find(&mut self) {
        self.stop_range_adjustment(true);
        self.clear_gemini_input();
        self.input.clear();
        self.cursor = 0;
        self.select_anchor = None;
        self.mode = Mode::Find;
        self.find = Some(FindState::default());
        self.status =
            String::from("Find: type to search · Enter/↓ next · Shift-Enter/↑ prev · Esc close");
    }

    /// Close find, dropping matches/highlights and returning to the browser.
    fn close_find(&mut self) {
        self.find = None;
        self.input.clear();
        self.cursor = 0;
        self.select_anchor = None;
        self.mode = Mode::Session;
        self.status = String::from("Find closed.");
    }

    /// Re-scan the doc for the current query. A no-op when the query is
    /// unchanged (so cursor moves keep the active match put); otherwise it
    /// rebuilds matches, picks the nearest one at/after the current scroll,
    /// and scrolls to it.
    fn recompute_find(&mut self) {
        self.recompute_find_for_document(false);
    }

    fn recompute_find_for_document(&mut self, changed: bool) {
        let query = self.input.to_ascii_lowercase();
        if !changed && self.find.as_ref().is_some_and(|f| f.last_query == query) {
            return;
        }
        let active = self
            .find
            .as_ref()
            .and_then(|f| f.current.and_then(|i| f.matches.get(i)))
            .copied();
        let mut matches = Vec::new();
        if let Some(g) = self.browser.as_ref()
            && !query.is_empty()
        {
            // Collected ONCE per rescan; the per-item collection was an
            // allocation for every item in the doc on every keystroke.
            let q: Vec<char> = query.chars().collect();
            if g.doc.laid_out() {
                for (r, row) in g.doc.rows.iter().enumerate() {
                    for (i, item) in row.items.iter().enumerate() {
                        push_text_matches(
                            &item.text,
                            &q,
                            FindLoc::Item { row: r, item: i },
                            &mut matches,
                        );
                    }
                    // A scroll region's WHOLE buffer is searched where its
                    // band starts (document order: content above < region
                    // content < content below), not just the visible window.
                    for (ri, rg) in g.doc.regions.iter().enumerate() {
                        if rg.start_row != r {
                            continue;
                        }
                        for (br, brow) in rg.buffer.iter().enumerate() {
                            for (bi, item) in brow.items.iter().enumerate() {
                                push_text_matches(
                                    &item.text,
                                    &q,
                                    FindLoc::Region {
                                        region: ri,
                                        brow: br,
                                        bitem: bi,
                                    },
                                    &mut matches,
                                );
                            }
                        }
                    }
                }
                // Pinned rails last: they're chrome, always on screen.
                for (fi, f) in g.doc.fixed.iter().enumerate() {
                    for (r, row) in f.rows.iter().enumerate() {
                        for (i, item) in row.items.iter().enumerate() {
                            push_text_matches(
                                &item.text,
                                &q,
                                FindLoc::Fixed {
                                    layer: fi,
                                    row: r,
                                    item: i,
                                },
                                &mut matches,
                            );
                        }
                    }
                }
            } else {
                for (l, line) in g.doc.lines.iter().enumerate() {
                    push_text_matches(&line.text, &q, FindLoc::Line(l), &mut matches);
                }
            }
        }
        if self.live_page.is_some()
            && let Some(g) = self.browser.as_ref()
        {
            let doc = &g.doc;
            doc.find_content.merge(
                &query,
                &mut matches,
                |m| match m.loc {
                    FindLoc::Reveal(node) => node,
                    FindLoc::Item { row, item } => doc.rows[row].items[item].node,
                    FindLoc::Region {
                        region,
                        brow,
                        bitem,
                    } => doc.regions[region].buffer[brow].items[bitem].node,
                    FindLoc::Fixed { layer, row, item } => {
                        doc.fixed[layer].rows[row].items[item].node
                    }
                    FindLoc::Line(_) => usize::MAX,
                },
                |node| FindMatch {
                    loc: FindLoc::Reveal(node),
                    start: 0,
                    end: 0,
                },
            );
        }
        let revealing = changed && active.is_some_and(|m| matches!(m.loc, FindLoc::Reveal(_)));
        // Jump to the first match at or after the current scroll, else the top.
        let scroll = self.browser.as_ref().map_or(0, |g| g.scroll);
        let regions = self
            .browser
            .as_ref()
            .map(|g| g.doc.regions.as_slice())
            .unwrap_or(&[]);
        // The result's location changes from Reveal to a concrete row.
        // Preserve its ordinal across that transition, including groups
        // where choosing one match closes a different section.
        let current = self
            .find
            .as_ref()
            .and_then(|f| f.current)
            .filter(|&i| revealing && i < matches.len())
            .or_else(|| {
                active
                    .filter(|_| changed)
                    .and_then(|old| matches.iter().position(|m| *m == old))
            })
            .or_else(|| {
                (!matches.is_empty()).then(|| {
                    matches
                        .iter()
                        .position(|m| m.order_row(regions) >= scroll)
                        .unwrap_or(0)
                })
            });
        if let Some(f) = self.find.as_mut() {
            f.last_query = query;
            f.matches = matches;
            f.current = current;
        }
        if !changed
            || (revealing
                && current
                    .and_then(|index| self.find.as_ref()?.matches.get(index))
                    .is_some_and(|m| !matches!(m.loc, FindLoc::Reveal(_))))
        {
            self.scroll_to_current_match();
        }
        self.update_find_status();
    }

    /// Advance the active match (wrapping), scrolling it into view.
    fn find_next(&mut self) {
        if let Some(f) = self.find.as_mut()
            && !f.matches.is_empty()
        {
            let n = f.matches.len();
            f.current = Some(f.current.map_or(0, |c| (c + 1) % n));
        }
        self.scroll_to_current_match();
        self.update_find_status();
    }

    /// Retreat the active match (wrapping), scrolling it into view.
    fn find_prev(&mut self) {
        if let Some(f) = self.find.as_mut()
            && !f.matches.is_empty()
        {
            let n = f.matches.len();
            f.current = Some(f.current.map_or(n - 1, |c| (c + n - 1) % n));
        }
        self.scroll_to_current_match();
        self.update_find_status();
    }

    /// Centre the viewport on the active match. A match inside a scroll
    /// region also scrolls the REGION (`voffset`) so the match's buffer row
    /// is in its window; a fixed-layer match is pinned on screen already.
    fn scroll_to_current_match(&mut self) {
        let matched = {
            let Some(f) = self.find.as_ref() else { return };
            let Some(ci) = f.current else { return };
            match f.matches.get(ci) {
                Some(m) => *m,
                None => return,
            }
        };
        let height = self.last_inner.1 as usize;
        let Some(g) = self.browser.as_mut() else {
            return;
        };
        let mut writeback = None;
        let line = match matched.loc {
            FindLoc::Reveal(node) => {
                if let Some(handle) = &self.live_page {
                    let _ = handle.try_send_user(crate::js::PageCmd::RevealFindMatch(node));
                }
                return;
            }
            FindLoc::Line(l) => l,
            FindLoc::Item { row, .. } => row,
            FindLoc::Region { region, brow, .. } => {
                let Some(rg) = g.doc.regions.get_mut(region) else {
                    return;
                };
                // Scroll the region so the match's buffer row sits mid-window
                // (clamped), then aim the doc at the band row it lands on.
                let rh = (rg.height as usize).max(1);
                rg.voffset = brow
                    .saturating_sub(rh / 2)
                    .min(rg.buffer.len().saturating_sub(rh));
                // The user (via find) owns this position now, like a wheel
                // scroll — a page-dictated stale signal must not yank it back,
                // and the live element hears the new scrollTop.
                rg.voffset_from_page = false;
                writeback = Some((rg.live_node, rg.voffset));
                rg.start_row + (brow - rg.voffset)
            }
            FindLoc::Fixed { .. } => return, // pinned: always visible
        };
        let max_scroll = g.doc.extent().saturating_sub(height.max(1));
        g.scroll = line.saturating_sub(height / 2).min(max_scroll);
        if let FindLoc::Line(row) = matched.loc
            && g.doc.text_view().is_some_and(|view| !view.wrap)
            && let Some(line) = g.doc.lines.get(row)
        {
            let prefix: String = line.text.chars().take(matched.start).collect();
            let cells = unicode_width::UnicodeWidthStr::width(prefix.as_str());
            let width = self.last_inner.0.max(1) as usize;
            let max_pan =
                unicode_width::UnicodeWidthStr::width(line.text.as_str()).saturating_sub(width);
            let view = g.doc.text_view_mut().expect("reply view");
            if cells < view.horizontal || cells >= view.horizontal + width / 2 {
                view.horizontal = cells.saturating_sub(width / 2).min(max_pan);
            }
        }
        if let Some((node, voff)) = writeback {
            self.region_writeback(node, voff);
        }
    }

    /// Scroll the browser view so the element with `id`/`<a name>` == `frag` is
    /// at the top of the viewport — HTML's "scroll to the fragment". An empty
    /// (or `top`) fragment scrolls to the document top. Resolves against the
    /// laid-out doc's `anchor_rows`; a fragment that names no element is a no-op
    /// (the browser stays put). Returns whether the anchor was found.
    fn scroll_to_fragment(&mut self, frag: &str) -> bool {
        let height = self.last_inner.1 as usize;
        let Some(g) = self.browser.as_mut() else {
            return false;
        };
        // Only the 2D layout has a row model + anchors; the line-model docs
        // (gopher/gemini) don't do fragment scrolling.
        if !g.doc.laid_out() {
            return false;
        }
        // Ids carry raw text; a URL fragment may arrive percent-encoded (a
        // non-ASCII id — a Japanese section anchor). Try the literal form first,
        // then a decoded one.
        let row = crate::fragment::position(frag, &g.doc.anchor_rows, 0);
        let Some(row) = row else {
            return false;
        };
        let max_scroll = g.doc.extent().saturating_sub(height.max(1));
        g.scroll = row.min(max_scroll);
        true
    }

    /// Refresh the status line with the find query and match counter.
    fn update_find_status(&mut self) {
        let Some(f) = self.find.as_ref() else { return };
        self.status = if self.input.is_empty() {
            String::from("Find: type to search · Esc close")
        } else if f.matches.is_empty() {
            format!("Find \"{}\" · no matches", self.input)
        } else {
            let n = f.current.map_or(0, |c| c + 1);
            format!("Find \"{}\" · {}/{}", self.input, n, f.matches.len())
        };
    }

    /// True when keystrokes should bypass the input field, GNU telnet
    /// style: the server echoes (WILL ECHO), or the user forced it.
    pub fn char_mode(&self) -> bool {
        self.vt.char_mode(self.connected)
    }

    /// Byte offset of the char cursor into `input`.
    fn byte_cursor(&self) -> usize {
        self.byte_at(self.cursor)
    }

    /// Byte offset of a char index into `input`.
    fn byte_at(&self, char_idx: usize) -> usize {
        self.input
            .char_indices()
            .nth(char_idx)
            .map_or(self.input.len(), |(i, _)| i)
    }

    /// The selected char range (lo..hi), if a non-empty selection exists.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let anchor = self.select_anchor?;
        if anchor == self.cursor {
            return None;
        }
        Some((anchor.min(self.cursor), anchor.max(self.cursor)))
    }

    /// Remove the selected text, parking the cursor where it started.
    /// Returns whether anything was deleted.
    fn delete_selection(&mut self) -> bool {
        let Some((lo, hi)) = self.selection() else {
            self.select_anchor = None;
            return false;
        };
        let range = self.byte_at(lo)..self.byte_at(hi);
        self.input.replace_range(range, "");
        self.cursor = lo;
        self.select_anchor = None;
        self.active_history().detach();
        true
    }

    /// Insert a run of text at the cursor as ONE edit (the paste path):
    /// replaces the selection; control characters are dropped (tabs land
    /// as spaces) so they can never act as keystrokes.
    fn insert_text(&mut self, text: &str) {
        let clean: String = text
            .chars()
            .map(|c| if c == '\t' { ' ' } else { c })
            .filter(|c| !c.is_control())
            .collect();
        if clean.is_empty() {
            return;
        }
        self.delete_selection();
        self.input.insert_str(self.byte_cursor(), &clean);
        self.cursor += clean.chars().count();
        self.active_history().detach();
    }

    /// One bracketed paste, applied atomically. Without this, a paste
    /// replays as keystrokes — a Tab in it toggled the console, an Esc
    /// closed the page. Text lands where typed text would; control
    /// characters never act.
    async fn on_paste(&mut self, text: String) {
        if let Some(picker) = &mut self.input_picker {
            picker.key("", text.lines().next(), false);
            return;
        }
        if let Some(picker) = &mut self.file_picker {
            picker.insert(text.lines().next().unwrap_or_default());
            return;
        }
        match self.mode {
            // Browsing / image viewer: keys are navigation — there is no
            // text target, so swallow the paste rather than scatter it.
            Mode::Session if self.browser.is_some() || self.viewer.is_some() => {
                self.status = String::from("Paste ignored — Tab opens the console for a URL.");
                self.notice = true;
            }
            Mode::Session if !self.connected && (self.host.is_some() || self.conn.is_some()) => {
                self.status = "Telnet connection is not ready. COMMAND: status / reconnect".into();
            }
            // Character-at-a-time: the remote owns editing. Newlines go as
            // CR (the terminal paste rule); when the remote app enabled
            // bracketed paste itself (mode 2004, tracked by the emulator),
            // it gets the markers a real terminal would send.
            Mode::Session if self.char_mode() => match self.vt.encode_paste(&text) {
                Ok(bytes) => {
                    self.send_input(bytes).await;
                }
                Err(error) => self.status = error,
            },
            // Session line editor: embedded newlines send the line, so a
            // multi-line paste types like it does into a real terminal.
            Mode::Session => {
                let selection = self
                    .selection()
                    .map(|(lo, hi)| self.byte_at(lo)..self.byte_at(hi))
                    .unwrap_or_else(|| self.byte_cursor()..self.byte_cursor());
                match self.vt.line_paste(&self.input, selection, &text) {
                    Ok(paste) => {
                        if paste.bytes.is_empty() || self.send_input(paste.bytes).await {
                            if !self.vt.remote_echo() {
                                for line in paste.completed.lines() {
                                    self.session_history.push(line);
                                }
                            }
                            self.session_history.detach();
                            self.input = paste.draft;
                            self.cursor = self.input.chars().count();
                            self.select_anchor = None;
                        }
                    }
                    Err(error) => self.status = error,
                }
            }
            // Command console / prompts / find: insert only — a pasted
            // newline must never RUN anything.
            Mode::Command | Mode::Search | Mode::Find => {
                let joined = text.replace("\r\n", " ").replace(['\n', '\r'], " ");
                self.insert_text(joined.trim_end());
                if self.mode == Mode::Find {
                    self.recompute_find();
                }
            }
        }
    }

    /// Move the cursor for an arrow/Home/End press: Shift extends the
    /// selection from the current position, plain movement clears it.
    fn move_cursor(&mut self, to: usize, shift: bool) {
        if shift {
            self.select_anchor.get_or_insert(self.cursor);
        } else {
            self.select_anchor = None;
        }
        self.cursor = to;
    }

    /// Send one entered line and select it for resubmission or replacement.
    async fn send_line(&mut self) {
        let accepted = match self.vt.encode_line(&self.input) {
            Ok(bytes) => self.send_input(bytes).await,
            Err(error) => {
                self.status = error;
                false
            }
        };
        if accepted {
            // RFC 1184 §§2.2, 5.1: retention is local editing policy; ECHO
            // still controls secret input. Never retain a submitted password.
            if self.vt.remote_echo() {
                self.input.clear();
                self.session_history.detach();
            } else {
                self.session_history.push(&self.input);
            }
            self.cursor = self.input.chars().count();
            self.select_anchor = (!self.input.is_empty()).then_some(0);
        }
    }

    async fn send_bytes(&mut self, bytes: Vec<u8>) -> bool {
        let Some(conn) = &self.conn else {
            self.status = "No connection. Use COMMAND: open <host>".into();
            return false;
        };
        match conn.commands.try_send(telnet::Command::Send(bytes)) {
            Ok(()) => {
                self.vt.screen_mut().set_scrollback(0);
                true
            }
            Err(error) => {
                self.status = error.to_string();
                false
            }
        }
    }

    async fn send_input(&mut self, bytes: Vec<u8>) -> bool {
        if let Some(signal) = self.vt.signal(&bytes) {
            if let Some(conn) = &self.conn {
                match conn.commands.try_send(telnet::Command::SendIac(signal)) {
                    Ok(()) => return true,
                    Err(error) => {
                        self.status = error.to_string();
                        return false;
                    }
                }
            }
            return false;
        }
        let echo = (!self.vt.remote_echo()).then(|| bytes.clone());
        let accepted = self.send_bytes(bytes).await;
        if accepted && let Some(bytes) = echo {
            self.vt.echo_input(&bytes);
        }
        accepted
    }

    /// Under active LINEMODE, tell the server about a `mode` change so the
    /// negotiated state stays in sync (RFC 1184 MODE request). A no-op when
    /// LINEMODE isn't active — the kludge ECHO/SGA path needs no MODE; the
    /// server's ACK updates `linemode_edit`, so `mode auto` then follows it.
    async fn request_linemode(&self, edit: bool) {
        if self.vt.linemode_active
            && let Some(conn) = &self.conn
        {
            let _ = conn
                .commands
                .send(telnet::Command::LineModeRequest { edit })
                .await;
        }
    }

    async fn execute_command(&mut self, line: &str) {
        if self.browser.is_none()
            && self.viewer.is_none()
            && (self.host.is_some() || !matches!(line.trim(), "help" | "?"))
        {
            self.vt.report = None;
            if let Some(result) = self.vt.control(line, self.connected) {
                self.encoding = self.vt.encoding;
                match result {
                    Err(error) => self.status = error,
                    Ok(crate::terminal::Control::Message(message)) => self.status = message,
                    Ok(crate::terminal::Control::Send(command, message)) => {
                        self.status = match &self.conn {
                            Some(conn) => conn
                                .commands
                                .try_send(command)
                                .map_or_else(|error| error.to_string(), |_| message),
                            None => "No Telnet connection".into(),
                        };
                    }
                    Ok(crate::terminal::Control::Copy(text)) => {
                        use std::io::Write as _;
                        let mut out = std::io::stdout();
                        self.status = match out
                            .write_all(osc52_copy(&text).as_bytes())
                            .and_then(|()| out.flush())
                        {
                            Ok(()) => "Terminal text sent to the host clipboard".into(),
                            Err(error) => format!("Clipboard: {error}"),
                        };
                    }
                    Ok(crate::terminal::Control::Reconnect) => {
                        if let Some(host) = self.host.clone() {
                            let draft = self.terminal_draft.take();
                            self.open(host, self.port, self.terminal_tls);
                            self.terminal_draft = draft;
                        }
                    }
                    Ok(crate::terminal::Control::Close) => {
                        self.conn = None;
                        self.events = None;
                        self.connected = false;
                        self.vt.reset_negotiation();
                        self.status = "Connection closed. COMMAND: reconnect".into();
                    }
                }
                if self.vt.report.is_some() {
                    self.mode = Mode::Command;
                }
                return;
            }
        }
        let mut parts = line.split_whitespace();
        match parts.next() {
            None => {}
            Some("quit" | "q" | "exit") => self.leave_page(Leave::Quit),
            Some("bookmark" | "bookmarks") => self.bookmark_command(line),
            Some("back") => self.leave_page(Leave::Back),
            Some("forward") => self.leave_page(Leave::Forward),
            Some("reload") => self.leave_page(Leave::Reload),
            // Drop the live page and stop its scripts (what Esc did before it
            // became the page's close request).
            Some("kill") => self.stop_loading(),
            // The user agent's "stop loading": the page keeps running.
            Some("stop") => {
                if !self.stop_loading_keep_page() {
                    self.status = String::from("Nothing is loading.");
                }
            }
            Some("close" | "c") => match self.conn.take() {
                Some(conn) => {
                    let _ = conn.commands.send(telnet::Command::Close).await;
                }
                None => self.status = String::from("No connection to close."),
            },
            Some("open" | "o") => {
                let rest = line
                    .trim_start()
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, rest)| rest.trim_start());
                if self.leave_for_local_input(rest) {
                    return;
                }
                match parts.next() {
                    Some(host) => {
                        let port = match parts.next() {
                            Some(p) => match parse_port(p) {
                                Some(p) => Some(p),
                                None => {
                                    self.status = format!("bad port or service name: {p}");
                                    return;
                                }
                            },
                            None => None,
                        };
                        self.leave_page(Leave::Open(host.to_string(), port));
                    }
                    None => self.status = String::from("usage: open <host> [port]"),
                }
            }
            Some("post") => match parts.next().map(str::to_string) {
                Some(target) => match http::parse_url(&target) {
                    Some(url) => {
                        let body = parts.collect::<Vec<_>>().join(" ");
                        self.start_post(url, body, None);
                    }
                    None => self.status = String::from("post needs an http(s):// URL"),
                },
                None => self.status = String::from("usage: post <url> [body]"),
            },
            Some("mode" | "m") => match parts.next() {
                Some("character" | "char") => {
                    self.vt.input_mode = Some(InputMode::Character);
                    self.request_linemode(false).await;
                    self.status = String::from("Input mode forced to character-at-a-time.");
                }
                Some("line") => {
                    self.vt.input_mode = Some(InputMode::Line);
                    self.request_linemode(true).await;
                    self.status = String::from("Input mode forced to line-by-line.");
                }
                Some("auto") => {
                    self.vt.input_mode = None;
                    self.status = String::from("Input mode follows ECHO negotiation.");
                }
                _ => self.status = String::from("usage: mode character|line|auto"),
            },
            Some("send") => match parts.next() {
                // A literal Ctrl-] (0x1D), otherwise swallowed as our escape.
                Some("escape") => {
                    self.send_bytes(vec![0x1d]).await;
                    self.status = String::from("Sent escape character.");
                }
                Some(name) => match iac_code(name) {
                    Some(code) => {
                        if let Some(conn) = &self.conn {
                            let _ = conn.commands.send(telnet::Command::SendIac(code)).await;
                            self.status = format!("Sent IAC {}.", name.to_uppercase());
                        } else {
                            self.status = String::from("No connection.");
                        }
                    }
                    None => self.status = String::from(SEND_USAGE),
                },
                None => self.status = String::from(SEND_USAGE),
            },
            Some("set") => match (parts.next(), parts.next()) {
                (Some("encoding"), Some("cp437")) => {
                    self.encoding = Encoding::Cp437;
                    if let Some(g) = &mut self.browser
                        && let Some(v) = &mut g.doc.gopher
                    {
                        v.encoding = gopher::Encoding::Cp437;
                        g.doc.rerender_reply((self.last_inner.0 as usize).max(10));
                    }
                    self.status = String::from("Encoding set to CP437 (BBS art mode).");
                }
                (Some("encoding"), Some("utf8" | "utf-8")) => {
                    self.encoding = Encoding::Utf8;
                    if let Some(g) = &mut self.browser
                        && let Some(v) = &mut g.doc.gopher
                    {
                        v.encoding = gopher::Encoding::Utf8;
                        g.doc.rerender_reply((self.last_inner.0 as usize).max(10));
                    }
                    self.status = String::from("Encoding set to UTF-8.");
                }
                (Some("image"), Some(proto)) => self.set_image_protocol(proto),
                (Some("referrer"), value) => {
                    self.status = crate::command::set_referrer_limit(value);
                }
                (Some("cookies"), Some("on")) => {
                    http::set_cookies_enabled(true);
                    self.status = String::from(
                        "Cookies on: first-party access; bookmarked sites may remember cookies.",
                    );
                }
                (Some("cookies"), Some("off")) => {
                    http::set_cookies_enabled(false);
                    self.status = String::from("Cookies off: no cookie capture, reads, or sends.");
                }
                (Some("js"), Some("on")) => {
                    self.js_enabled = true;
                    self.status = String::from(
                        "JavaScript on: pages run scripts, fetch/XHR allowed (budgeted, capped).",
                    );
                }
                (Some("js"), Some("off")) => {
                    self.js_enabled = false;
                    self.status = String::from("JavaScript off (on is the default).");
                }
                (Some("borders"), Some("on")) => {
                    crate::layout2::set_borders_enabled(true);
                    self.relayout_browser();
                    self.status =
                        String::from("Borders on: CSS borders render as box-drawing chrome.");
                }
                (Some("borders"), Some("off")) => {
                    crate::layout2::set_borders_enabled(false);
                    self.relayout_browser();
                    self.status = String::from("Borders off (the default): borders aren't drawn.");
                }
                _ => {
                    self.status = String::from(
                        "usage: set encoding cp437|utf8 · set image <protocol>|auto · set js on|off · set cookies on|off · set referrer standard|strict|same-origin|off · set borders on|off",
                    )
                }
            },
            Some("toggle" | "t") => match parts.next() {
                Some("crlf") => {
                    self.vt.crlf = !self.vt.crlf;
                    self.status = format!(
                        "Enter now sends {}.",
                        if self.vt.crlf { "CR LF" } else { "CR NUL" }
                    );
                }
                _ => self.status = String::from("usage: toggle crlf"),
            },
            // GNU parity: `status` prints into the session feed — but that
            // feed is hidden while a browser doc is up, so route to the
            // about:status page there (visible, scrollable).
            Some("status" | "st") => {
                if self.browser.is_some() {
                    self.open_about("status");
                } else {
                    self.show_status();
                }
            }
            Some("transcript") => {
                if let Some(text) = self
                    .browser
                    .as_ref()
                    .and_then(|g| g.doc.media_transcript.as_deref())
                {
                    let doc = Self::about_doc(
                        String::from("about:transcript"),
                        text.to_owned(),
                        self.last_inner.0 as usize,
                    );
                    self.status = String::from("Media transcript");
                    self.navigate_to(doc);
                } else {
                    self.status =
                        String::from("No showing media track has a transcript on this page");
                }
            }
            Some("help" | "?") => self.open_about("help"),
            Some("gemini-help") => self.open_about("gemini"),
            Some("outline") => self.reply_view_action("outline", None),
            Some("heading") => self.gemini_heading(parts.next().unwrap_or("next")),
            Some("gemini-width") => self.gemini_width(parts.next()),
            Some("gemini-alt") => match parts.next() {
                None => self.reply_view_action("alt", None),
                Some("on") => self.reply_view_action("alt", Some(true)),
                Some("off") => self.reply_view_action("alt", Some(false)),
                _ => self.status = "usage: gemini-alt [on|off]".into(),
            },
            Some("gopher-info") => match (parts.next(), parts.next()) {
                (None, None) => self.gopher_information(false),
                (Some("page"), None) => self.gopher_information(true),
                _ => self.status = "usage: gopher-info [page]".into(),
            },
            Some("wrap" | "changes") => {
                let action = line.split_whitespace().next().unwrap();
                let value = match parts.next() {
                    None => None,
                    Some("on") => Some(true),
                    Some("off") => Some(false),
                    _ => {
                        self.status = format!("usage: {action} [on|off]");
                        return;
                    }
                };
                self.reply_view_action(action, value);
            }
            Some("rdap") => {
                let current = self.browser.as_ref().and_then(|g| match &g.doc.url {
                    Link::OneShot(url) if url.scheme == oneshot::Scheme::Whois => {
                        Some(url.query.as_str())
                    }
                    _ => None,
                });
                match crate::rdap::command_target(line.trim_start().get(4..).unwrap_or(""), current)
                {
                    Ok(link) => self.start_fetch(link),
                    Err(error) => self.status = error,
                }
            }
            Some("encoding") => {
                let value = match parts.next() {
                    None => None,
                    Some(value) => match crate::whois::Encoding::parse(value) {
                        Some(encoding) => Some(encoding),
                        None => {
                            self.status = "usage: encoding [auto|utf8|latin1]".into();
                            return;
                        }
                    },
                };
                self.whois_encoding(value);
            }
            Some("save") => {
                let server = match parts.next() {
                    None => None,
                    Some(value) => match value.parse::<usize>() {
                        Ok(index) => Some(index),
                        Err(_) => {
                            self.status = "usage: save [server-number]".into();
                            return;
                        }
                    },
                };
                self.save_whois(server);
            }
            Some("finger" | "f") => match parts.next().and_then(crate::finger::command_target) {
                Some(url) => self.start_fetch(Link::OneShot(url)),
                None => self.status = String::from("usage: finger [user]@<host>[:port]"),
            },
            Some("whois") => {
                match crate::whois::command_target(line.trim_start().get(5..).unwrap_or("")) {
                    Ok(url) => self.start_fetch(Link::OneShot(url)),
                    Err(error) => self.status = error,
                }
            }
            Some("dict" | "define") => {
                let arguments = line
                    .trim_start()
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, s)| s);
                match crate::dict::command_target(arguments) {
                    Ok(target) => self.start_fetch(Link::Dict(target)),
                    Err(error) => self.status = error,
                }
            }
            Some("dict-filter") => {
                let filter = line
                    .trim_start()
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, s)| s);
                self.dict_filter(filter);
            }
            Some("certificates" | "identities") => self.open_about("certificates"),
            Some("dict-auth") => {
                let arguments = line
                    .trim_start()
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, s)| s);
                let current = self
                    .browser
                    .as_ref()
                    .and_then(|g| g.doc.dict.as_ref())
                    .map(|p| p.target.clone());
                match crate::dict::auth_command(arguments, current.as_ref()) {
                    Ok(crate::dict::AuthCommand::Prompt(prompt)) => self.open_prompt(*prompt),
                    Ok(crate::dict::AuthCommand::Forgot(status)) => {
                        self.status = status;
                        self.notice = true;
                    }
                    Err(error) => {
                        self.status = error;
                        self.notice = true;
                    }
                }
            }
            Some("identity") => {
                let current = match self.browser.as_ref().map(|g| &g.doc.url) {
                    Some(Link::Gemini(url)) => Some(url.clone()),
                    _ => None,
                };
                let arguments = line
                    .trim_start()
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, s)| s);
                match gemini::security::identity_command(arguments, current.as_ref()) {
                    Ok(result) => {
                        if result.reload {
                            self.reload();
                        }
                        self.status = result.status;
                    }
                    Err(error) => self.status = error,
                }
                self.notice = true;
            }
            // A bare URL — or a bare hostname/IP — opens directly, as if
            // `open` had been typed (the address-bar habit). A schemeless
            // host with no port becomes https (falling back to http).
            Some(target) if crate::command::looks_like_address(target) => {
                if self.leave_for_local_input(line.trim_start()) {
                    return;
                }
                let port = parts.next().and_then(parse_port);
                self.leave_page(Leave::Open(target.to_string(), port));
            }
            // Address-bar fallback: once command and URL/address recognition
            // have both failed, search the complete entered line.
            Some(_) => {
                if self.leave_for_local_input(line.trim_start()) {
                    return;
                }
                let target = crate::command::search_url(line.trim());
                self.leave_page(Leave::Open(target, None));
            }
        }
    }

    /// `set image <protocol>`: force the graphics protocol, or `auto`
    /// to restore what the startup query found. An open viewer
    /// re-encodes under the new protocol.
    fn set_image_protocol(&mut self, proto: &str) {
        let chosen = match proto {
            "sixel" => ProtocolType::Sixel,
            "halfblocks" | "blocks" => ProtocolType::Halfblocks,
            "kitty" => ProtocolType::Kitty,
            "iterm2" => ProtocolType::Iterm2,
            "auto" => self.auto_protocol,
            _ => {
                self.status = String::from("usage: set image sixel|halfblocks|kitty|iterm2|auto");
                return;
            }
        };
        self.picker.set_protocol_type(chosen);
        self.status = format!(
            "Image protocol: {}{}.",
            format!("{chosen:?}").to_lowercase(),
            if proto == "auto" { " (queried)" } else { "" }
        );
        if let Some(v) = &mut self.viewer {
            v.encoded_for = (0, 0); // force the next sync to re-encode
        }
        // Inline page images were encoded under the OLD protocol; drop them
        // (and failed attempts) so `sync_image_encodes` re-encodes the
        // on-screen set under the new one. The epoch bump makes any encode
        // still in flight land stale and get dropped (`on_enc`).
        self.enc_epoch += 1;
        self.image_protocols.clear();
        self.failed_encodes.clear();
        self.image_encoding.clear();
    }

    fn bookmark_context(&self) -> crate::bookmarks::Context {
        let current = if let Some(viewer) = &self.viewer {
            Some((viewer.url.clone(), viewer.url.to_string()))
        } else if let Some(g) = &self.browser {
            Some((g.doc.url.clone(), crate::bookmarks::suggested_title(&g.doc)))
        } else {
            self.host.as_ref().map(|host| {
                let link = Link::Telnet {
                    host: host.clone(),
                    port: self.port,
                    tls: self.tls,
                };
                let title = link.to_string();
                (link, title)
            })
        };
        let selected = self.selected_link().map(|link| {
            let link = if matches!(link, Link::JsClick { .. }) {
                self.web_url_for_link(&link)
                    .and_then(|url| gopher::absolute_link(&url))
                    .unwrap_or(link)
            } else {
                link
            };
            let title = self
                .browser
                .as_ref()
                .and_then(|g| g.selected.and_then(|i| g.doc.lines.get(i)))
                .map(|l| l.text.clone())
                .unwrap_or_else(|| link.to_string());
            (link, title)
        });
        crate::bookmarks::Context { current, selected }
    }

    fn bookmark_command(&mut self, command: &str) {
        let op = match crate::bookmarks::operation(command, &self.bookmark_context()) {
            Ok(op) => op,
            Err(error) => {
                self.status = error;
                self.notice = true;
                return;
            }
        };
        if let crate::bookmarks::Operation::List(filter) = &op {
            self.bookmark_filter = filter.clone();
        }
        if self.bookmarks.is_none() {
            let tx = self.bookmark_tx.clone();
            self.bookmarks = Some(crate::bookmarks::Worker::start(
                &tokio::runtime::Handle::current(),
                move |result| {
                    let _ = tx.send(result);
                },
            ));
        }
        self.status = match self.bookmarks.as_ref().unwrap().submit(op) {
            Ok(()) => "Updating bookmarks…".into(),
            Err(e) => e,
        };
        self.notice = true;
    }

    fn on_bookmark(&mut self, completion: crate::bookmarks::Completion) {
        match completion.result {
            Ok(outcome) => {
                if let Some(source) = outcome.listing {
                    self.retire_fetch("Incomplete reply: bookmarks opened");
                    let doc = Self::about_doc(
                        "about:bookmarks".into(),
                        source,
                        (self.last_inner.0 as usize).max(10),
                    );
                    self.replace_nav = self
                        .browser
                        .as_ref()
                        .is_some_and(|g| g.doc.url == Link::External("about:bookmarks".into()));
                    self.navigate_to(doc);
                    self.mode = Mode::Session;
                } else if self
                    .browser
                    .as_ref()
                    .is_some_and(|g| g.doc.url == Link::External("about:bookmarks".into()))
                    && let Some(worker) = &self.bookmarks
                {
                    let _ = worker.submit(crate::bookmarks::Operation::List(
                        self.bookmark_filter.clone(),
                    ));
                }
                self.status = outcome.message;
            }
            Err(error) => self.status = error,
        }
        self.notice = true;
    }

    fn status_report(&self) -> String {
        let connection = match (&self.host, self.connected) {
            (Some(host), true) if self.tls => {
                format!("Connected to {host}:{} over TLS (TOFU-pinned).", self.port)
            }
            (Some(host), true) => format!("Connected to {host}:{}.", self.port),
            (Some(host), false) => format!("Not connected (last host {host}:{}).", self.port),
            _ => String::from("No connection."),
        };
        let mode = match (self.vt.input_mode, self.char_mode()) {
            (Some(InputMode::Character), _) => "character (forced)",
            (Some(InputMode::Line), _) => "line (forced)",
            (None, true) if self.vt.linemode_active => "character (LINEMODE)",
            (None, false) if self.vt.linemode_active => "line (LINEMODE)",
            (None, true) => "character (negotiated)",
            (None, false) => "line (negotiated)",
        };
        format!(
            "{connection}\n\
             Escape character: Ctrl-]\n\
             Input mode: {mode}\n\
             Enter sends: {eol}\n\
             Encoding: {enc}\n\
             JavaScript: {js}\n\
             {privacy}\n\
             Remote options (WILL): {remote}\n\
             Local options (DO): {local}\n{paths}",
            eol = if self.vt.crlf { "CR LF" } else { "CR NUL" },
            enc = match self.encoding {
                Encoding::Utf8 => "UTF-8",
                Encoding::Cp437 => "CP437",
            },
            js = if self.js_enabled { "on" } else { "off" },
            privacy = crate::command::privacy_status(),
            paths = crate::storage::Paths::discover()
                .map(|p| p.report())
                .unwrap_or_else(|e| e),
            remote = option_names(&self.vt.remote_options),
            local = option_names(&self.vt.local_options),
        )
    }

    /// Keep application controls separate from the remote terminal canvas.
    fn show_status(&mut self) {
        self.vt.report = Some(self.status_report());
        self.mode = Mode::Command;
    }

    /// Gemtext source of an internal `about:` page, or None for a name we
    /// don't serve. Generated fresh each time — `about:status` reflects the
    /// state at the moment it's (re)fetched.
    fn about_body(&self, page: &str) -> Option<String> {
        match page {
            "help" => Some(String::from(HELP_PAGE)),
            "gemini" => Some(String::from(gemini::HELP)),
            "certificates" => Some(gemini::security::manager(gemini::security::MANAGER)),
            _ if page.starts_with("certificates?delete=") => {
                Some(gemini::security::manager(&format!("about:{page}")))
            }
            "status" => Some(format!("# TRust status\n\n{}\n", self.status_report())),
            _ => None,
        }
    }

    /// Build an internal page from its gemtext source. The Doc's URL is
    /// `Link::External("about:…")`: never fetched from the network —
    /// `start_fetch_opts` regenerates the body locally (history deep-travel),
    /// and `sync_browser_wrap` re-wraps from the raw gemtext on resize.
    fn about_doc(url: String, body: String, width: usize) -> Doc {
        let width = width.max(10);
        if url == "about:transcript" {
            // Captions are untrusted plain text, including on rewrap.
            let lines = crate::doc::wrap_plain(&body, width);
            return Doc::from_lines(
                Link::External(url),
                lines,
                body.into_bytes(),
                width,
                false,
                None,
            );
        }
        // RFC 3986 §4: absolute destinations keep their scheme even on an
        // internal page. Bookmarks must resolve like other Gemtext links.
        let lines = gemini::parse_gemtext(body.as_bytes(), width, &|target| {
            gemini::absolute_link(target).unwrap_or_else(|| Link::External(target.to_string()))
        });
        Doc::from_lines(
            Link::External(url),
            lines,
            body.into_bytes(),
            width,
            false,
            None,
        )
    }

    /// Open an internal `about:` page as a browser document (scrollable,
    /// findable, in history) — how `help` always shows, and how `status`
    /// shows when the session feed is hidden behind a browser doc.
    fn open_about(&mut self, page: &str) {
        let Some(body) = self.about_body(page) else {
            self.status = format!("no such page: about:{page}");
            return;
        };
        let width = (self.last_inner.0 as usize).max(10);
        let doc = Self::about_doc(format!("about:{page}"), body, width);
        self.status = format!("about:{page}");
        self.navigate_to(doc);
    }

    fn offer_protocol_handler(&mut self, address: &str) {
        self.replace_nav = false;
        if self.prompt.is_some() {
            return;
        }
        if let Some(prompt) = crate::prompt::Prompt::protocol_handler(address) {
            self.open_prompt(prompt);
        } else {
            self.status = format!("external link: {address}");
            self.notice = true;
        }
    }

    /// Route an open target to the right protocol: gopher(s):// and
    /// gemini:// URLs (or ports 70/1965) get the browser, everything
    /// else is telnet (TLS for telnets:// / port 992).
    /// Open a target. An explicit scheme always wins. With no scheme, a bare
    /// host with NO port opens as the WEB (https→http). An EXPLICIT port picks
    /// the protocol: 80/443→web, 70→gopher, 79→finger, 1965→gemini,
    /// 992→telnets, and ANY OTHER port→telnet (the web lives on its standard
    /// ports; an odd port is a MUD/BBS, so `host:2222` is telnet, not a doomed
    /// HTTP GET). `port` is the explicitly-supplied port, if any; a `host:port`
    /// in the target wins over it.
    fn dispatch_open(&mut self, target: &str, port: Option<u16>) {
        if crate::protocol_handler::is_candidate(target.trim()) {
            self.offer_protocol_handler(target.trim());
            return;
        }
        if let Some((host, target_port, tls)) = crate::command::telnet_target(target) {
            self.open(host, port.unwrap_or(target_port), tls);
            return;
        }
        if target
            .split_once(':')
            .is_some_and(|(scheme, _)| gopher::is_scheme(scheme))
        {
            match GopherUrl::parse(target) {
                Some(url) => self.start_fetch(Link::Gopher(url)),
                None => {
                    self.status = "Invalid Gopher address".into();
                    self.notice = true;
                }
            }
            return;
        }
        if self.dispatch_local_input(target) {
            return;
        }
        if target.eq_ignore_ascii_case("about:bookmarks") {
            self.bookmark_command("bookmarks");
            return;
        }
        if crate::rdap::is_action(target) {
            self.start_fetch(Link::External(target.to_string()));
            return;
        }
        // File API #url-model: a blob URL the user entered resolves in the
        // current page's blob URL store (see `start_fetch_with_timing`).
        if let Some(url) = http::parse_blob_url(target) {
            self.start_fetch(Link::Http(url));
            return;
        }
        if target
            .split_once(':')
            .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("finger"))
        {
            match crate::finger::parse_url(target) {
                Some(url) => self.start_fetch(Link::OneShot(url)),
                None => {
                    self.status = String::from("Invalid Finger address.");
                    self.notice = true;
                }
            }
            return;
        }
        if crate::dict::is_address(target) {
            match crate::dict::Target::parse(target) {
                Ok(url) => self.start_fetch(Link::Dict(url)),
                Err(error) => {
                    self.status = error;
                    self.notice = true;
                }
            }
            return;
        }
        // Do this before bare-host dispatch, whose compatibility path appends
        // `/` and would otherwise change a schemeless `watch?v=id` query.
        if target
            .split_once(':')
            .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("whois"))
        {
            match crate::whois::parse_url(target) {
                Some(url) => self.start_fetch(Link::OneShot(url)),
                None => {
                    self.status = String::from("Invalid WHOIS address.");
                    self.notice = true;
                }
            }
            return;
        }
        if crate::dict::is_address(target) {
            match crate::dict::Target::parse(target) {
                Ok(url) => self.start_fetch(Link::Dict(url)),
                Err(error) => {
                    self.status = error;
                    self.notice = true;
                }
            }
            return;
        }
        // Do this before bare-host dispatch, whose compatibility path appends
        // `/` and would otherwise change a schemeless `watch?v=id` query.
        if let Some(url) = crate::media::youtube_video_url(target) {
            self.start_fetch(Link::Http(url));
        } else if let Some(url) = GopherUrl::parse(target) {
            self.start_fetch(Link::Gopher(url));
        } else if let Some(url) = GeminiUrl::parse(target) {
            self.start_fetch(Link::Gemini(url));
        } else if let Some(url) = http::parse_url(target) {
            self.start_fetch(Link::Http(url));
        } else if let Some(url) = oneshot::OneShotUrl::parse(target) {
            self.start_fetch(Link::OneShot(url));
        } else if let Some(rest) = target.strip_prefix("telnet://") {
            let (host, url_port) = split_host_port(rest.trim_end_matches('/'));
            self.open(host.to_string(), url_port.or(port).unwrap_or(23), false);
        } else if let Some(rest) = target.strip_prefix("telnets://") {
            let (host, url_port) = split_host_port(rest.trim_end_matches('/'));
            self.open(host.to_string(), url_port.or(port).unwrap_or(992), true);
        } else {
            // No scheme: a trailing `:port` on the host wins over the argument.
            // No port → the web (https→http). An explicit port picks the
            // protocol by well-known number; ANY OTHER port is telnet, because
            // the web lives on its standard ports and an odd port is a MUD/BBS.
            let (host, embedded) = split_host_port(target);
            match embedded.or(port) {
                None => self.start_web(host, None),
                Some(80) => self.start_web(host, Some(80)),
                Some(443) => self.start_web(host, Some(443)),
                Some(70) => self.start_fetch(Link::Gopher(GopherUrl {
                    host: host.to_string(),
                    port: 70,
                    tls: false,
                    item_type: '1',
                    query: None,
                    gopher_plus: None,
                    ask: None,
                    selector: Vec::new(),
                })),
                Some(1965) => {
                    self.start_fetch(Link::Gemini(crate::gemini::GeminiUrl::new(host, 1965, "/")))
                }
                // Finger with an empty query: who is logged in.
                Some(79) => self.start_fetch(Link::OneShot(oneshot::OneShotUrl {
                    scheme: oneshot::Scheme::Finger,
                    host: host.to_string(),
                    port: 79,
                    query: String::new(),
                })),
                Some(992) => self.open(host.to_string(), 992, true),
                // Any other explicit port: plain telnet (MUD/BBS).
                Some(p) => self.open(host.to_string(), p, false),
            }
        }
    }

    /// Handle a whole local path before command parsing can split its spaces.
    /// `dispatch_local_input` for what the user typed: a local file it
    /// names opens once the live page allows leaving it (`leave_page`).
    fn leave_for_local_input(&mut self, target: &str) -> bool {
        if matches!(crate::file::url_from_input(target), Ok(Some(_))) {
            self.leave_page(Leave::Local(target.to_string()));
            return true;
        }
        self.dispatch_local_input(target)
    }

    fn dispatch_local_input(&mut self, target: &str) -> bool {
        match crate::file::url_from_input(target) {
            Ok(Some(url)) => self.start_fetch(Link::Http(url)),
            Ok(None) => return false,
            Err(error) => {
                self.status = error;
                self.notice = true;
            }
        }
        true
    }

    /// Open a bare host as the web. With no port it's https with an http
    /// fallback (a bare hostname typed without a scheme — see
    /// `http::fetch_web_default`); port 443 is https, 80 or any other port is
    /// plain http on that port.
    fn start_web(&mut self, host: &str, port: Option<u16>) {
        let (raw, fallback) = match port {
            None => (format!("https://{host}/"), true),
            Some(443) => (format!("https://{host}/"), false),
            Some(80) => (format!("http://{host}/"), false),
            Some(p) => (format!("http://{host}:{p}/"), false),
        };
        match http::parse_url(&raw) {
            Some(url) => self.start_fetch_opts(Link::Http(url), fallback, None),
            None => {
                self.status = format!("bad host: {host}");
                self.notice = true;
            }
        }
    }

    /// `reload`: re-fetch what is on screen (image viewer first, else
    /// the browser document), replacing it in place — history untouched,
    /// scroll kept. The way to re-render after `set js on`.
    fn reload(&mut self) {
        let target = match (&self.viewer, &self.browser) {
            (Some(v), _) => v.url.clone(),
            (None, Some(g)) => g.doc.url.clone(),
            (None, None) => {
                self.status = String::from("Nothing to reload.");
                return;
            }
        };
        self.replace_nav = true;
        self.start_fetch_with_timing(target, false, None, http::NavigationType::Reload);
    }

    /// Fetch a document in the background; the result arrives in the
    /// select loop as a FetchMsg.
    fn start_fetch(&mut self, target: Link) {
        self.start_fetch_opts(target, false, None);
    }

    /// The `Referer` source for a navigation that originates from the page on
    /// screen (a followed link, a form submit, a live-page navigation): the
    /// current document's URL when it's an HTTP(S) or file page. The native
    /// client is retained for authorization even when no Referer is sent.
    /// None for any other source
    /// — a typed URL, the CLI, history back — which carry no referrer, and for
    /// a non-web current page (gopher/gemini have no referer concept).
    fn http_referrer(&self) -> Option<url::Url> {
        match self.browser.as_ref().map(|g| &g.doc.url) {
            Some(Link::Http(u)) => Some(u.clone()),
            _ => None,
        }
    }

    /// The Document on screen as a navigation's source (HTML #navigate's
    /// sourceDocument) under its policy container's referrer policy; None
    /// where `http_referrer` is None.
    fn document_initiator(&self) -> Option<http::NavigationInitiator> {
        let g = self.browser.as_ref()?;
        match &g.doc.url {
            Link::Http(url) => Some(http::NavigationInitiator::document(
                url,
                g.doc.referrer_policy,
            )),
            _ => None,
        }
    }

    /// The current page's blob URL store (`Doc::blobs`).
    fn current_blobs(&self) -> Option<crate::js::BlobMap> {
        self.browser
            .as_ref()
            .and_then(|g| g.doc.blobs.as_ref())
            .map(|blobs| blobs.0.clone())
    }

    /// Follow `target` as if a link on the current page was clicked: a web
    /// target carries the page's Referer under the request context
    /// `initiator` (by default the Document on screen); a foreign scheme
    /// falls back to the plain address-bar dispatch (no referrer).
    fn navigate_from_page(&mut self, target: &str, initiator: Option<http::NavigationInitiator>) {
        let initiator = initiator.or_else(|| self.document_initiator());
        if let Ok(Some(url)) = crate::file::url_from_input(target) {
            if self.allow_page_file_navigation(&Link::Http(url.clone())) {
                self.start_fetch_opts(Link::Http(url), false, initiator);
            }
            return;
        }
        match http::parse_url(target)
            .or_else(|| http::parse_about_blank(target))
            .or_else(|| crate::file::parse_url(target))
            .or_else(|| http::parse_blob_url(target))
        {
            Some(url) => {
                if !self.allow_page_file_navigation(&Link::Http(url.clone())) {
                    return;
                }
                self.start_fetch_opts(Link::Http(url), false, initiator);
            }
            None => self.dispatch_open(target, None),
        }
    }

    fn allow_page_file_navigation(&mut self, target: &Link) -> bool {
        if let Link::Http(url) = target
            && url.scheme() == "file"
            && !self.browser.as_ref().is_some_and(|page| {
                // Bookmarks are trusted browser UI, not a web document.
                matches!(&page.doc.url, Link::External(address) if address == "about:bookmarks")
                    || matches!(&page.doc.url, Link::Http(client) if crate::file::allowed_from(client, url))
            })
        {
            self.status = String::from("Local file navigation blocked for this document.");
            self.notice = true;
            return false;
        }
        true
    }

    /// Fetch a document in the background. With `fallback_http`, an https web
    /// target that fails to connect is retried over plain http — for a bare
    /// host opened without a scheme (see `http::fetch_web_default`).
    /// `initiator` is the Document a link/form was followed from, with its
    /// request referrer policy; None for a browser-initiated navigation.
    fn start_fetch_opts(
        &mut self,
        target: Link,
        fallback_http: bool,
        initiator: Option<http::NavigationInitiator>,
    ) {
        self.start_fetch_with_timing(
            target,
            fallback_http,
            initiator,
            http::NavigationType::Navigate,
        );
    }

    fn start_fetch_with_timing(
        &mut self,
        target: Link,
        fallback_http: bool,
        initiator: Option<http::NavigationInitiator>,
        navigation_type: http::NavigationType,
    ) {
        let mode = match navigation_type {
            http::NavigationType::Reload => crate::history::Mode::Reload,
            http::NavigationType::BackForward => crate::history::Mode::Restore,
            http::NavigationType::Navigate if self.replace_nav => crate::history::Mode::Replace,
            _ => crate::history::Mode::Push,
        };
        self.fetch_history_entry(target, fallback_http, initiator, navigation_type, mode);
    }

    fn prepare_navigation(
        &mut self,
        mode: crate::history::Mode,
        url: Option<&url::Url>,
        initiator: Option<&http::NavigationInitiator>,
    ) -> crate::history::Load {
        let (back, forward) = self
            .browser
            .as_ref()
            .map_or((&[][..], &[][..]), |g| (&g.history[..], &g.forward[..]));
        self.navigation.prepare(
            mode,
            url,
            back,
            forward,
            |entry| &entry.navigation,
            initiator,
        )
    }

    fn fetch_history_entry(
        &mut self,
        target: Link,
        fallback_http: bool,
        initiator: Option<http::NavigationInitiator>,
        navigation_type: http::NavigationType,
        mode: crate::history::Mode,
    ) {
        // URL #concept-url-blob-entry: a blob: target resolves in the current
        // page's store before that page is retired.
        let initiator = match &target {
            Link::Http(url) => {
                http::with_blob_entry(url, initiator, self.current_blobs().as_deref())
            }
            _ => initiator,
        };
        self.clear_gemini_input();
        // Deep history can evict the local page, but bookmarks still reload
        // from disk through their worker rather than the network dispatcher.
        if matches!(&target, Link::External(address) if address == "about:bookmarks") {
            self.retire_fetch("Incomplete reply: bookmarks opened");
            self.bookmark_command("bookmarks");
            return;
        }
        // RFC 2229 §5: "Whenever authentication is required, the client
        // SHOULD request additional information (e.g., a passphrase)".
        if let Link::Dict(dict) = &target
            && let Some(user) = dict.user.clone()
            && crate::dict::credentials::needs_secret(dict)
        {
            let prompt = crate::prompt::Prompt::dict_secret(&dict.server(), &user);
            let pending = dict.clone();
            self.open_prompt(prompt);
            self.pending_dict = Some(pending);
            return;
        }
        if let Link::Gopher(url) = &target {
            if url.needs_query() {
                self.retire_fetch("Incomplete reply: search opened");
                self.search_target = Some(target);
                self.masked_input = false;
                self.mode = Mode::Search;
                self.input.clear();
                self.cursor = 0;
                self.select_anchor = None;
                self.status = "Gopher search: enter a query".into();
                self.notice = true;
                return;
            }
            if url.item_type == '8' && !url.is_metadata() {
                let hint = String::from_utf8_lossy(&url.selector).into_owned();
                self.open(url.host.clone(), url.port, false);
                if !hint.is_empty() {
                    self.status = format!("Telnet login hint: {hint}");
                    self.notice = true;
                }
                return;
            }
            if url.is_download() {
                self.retire_fetch("Incomplete reply: download opened");
                match crate::download::DownloadOffer::from_gopher(url.clone()) {
                    Ok(offer) => {
                        self.file_dialog = Some(FileDialog { offer, selected: 0 });
                        self.mode = Mode::Session;
                        self.status = "Gopher file · Save / Open / Cancel".into();
                    }
                    Err(error) => self.status = error,
                }
                self.notice = true;
                return;
            }
            if !(url.is_text() || url.is_image() || url.is_binary_file()) {
                self.status = format!(
                    "Gopher item type '{}' needs a client TRust does not yet provide",
                    url.item_type
                );
                self.notice = true;
                return;
            }
        }
        let target = if self.replace_nav
            && let Some(g) = &self.browser
            && let Some(rdap) = &g.doc.rdap
            && target == g.doc.url
        {
            crate::rdap::direct_action(&rdap.url)
        } else {
            target
        };
        self.retire_fetch("Incomplete reply: request replaced");
        // A new fetch intent supersedes a pending deep-travel completion
        // (the deep-travel path itself re-sets the flag after this call).
        self.pending_travel = None;
        self.declarative_refresh = None;
        self.declarative_refresh_canceled = true;
        if let Link::Http(url) = &target
            && crate::media::is_youtube_video_url(url)
        {
            // This is still a navigation intent even though no document will
            // be committed. Prevent an older response from arriving after mpv
            // opens and unexpectedly replacing the page the user kept.
            if let Some(task) = self.fetch_task.take() {
                task.abort();
            }
            self.fetch_rx = None;
            self.replace_nav = false;
            let referrer = initiator.as_ref().map(|initiator| &initiator.client);
            self.launch_mpv_with_referrer(url.to_string(), referrer);
            return;
        }
        // Internal pages regenerate locally; the body is built HERE (it
        // needs App state) and echoed through the task so the completion
        // path — including the deep-travel trail shuffle — stays one road.
        let about = match &target {
            Link::External(s) => s
                .strip_prefix("about:")
                .and_then(|page| self.about_body(page)),
            _ => None,
        };
        let (tx, rx) = mpsc::channel(1);
        self.fetch_rx = Some(rx);
        self.status = format!("Fetching {target} ...");
        if matches!(target, Link::Http(_))
            && !initiator
                .as_ref()
                .is_some_and(|source| source.document_aborted)
            && let Some(page) = &self.live_page
        {
            // Abort the old Document's fetches, retaining its Realm until
            // a real replacement commits (HTML #navigate).
            page.stop_loading();
        }
        let f = self.picker.font_size();
        let viewport = self.last_inner;
        let cell_px = (f.width, f.height);
        let history =
            self.prepare_navigation(mode, crate::history::http_url(&target), initiator.as_ref());
        let storage = self.web_storage.clone();
        let js_on = self.js_enabled;
        let task = tokio::spawn(async move {
            if let Link::Gemini(url) = &target {
                let result = gemini::fetch_updates(url, |response| {
                    let tx = tx.clone();
                    let target = target.clone();
                    async move {
                        tx.send(FetchMsg {
                            target,
                            result: Ok(Payload::Gemini(Box::new(response))),
                        })
                        .await
                        .is_ok()
                    }
                })
                .await;
                let _ = tx
                    .send(FetchMsg {
                        target,
                        result: result.map(|response| Payload::Gemini(Box::new(response))),
                    })
                    .await;
                return;
            }
            if let Link::Gopher(url) = &target
                && url.is_binary_file()
            {
                let result = match gopher::fetch_file(url).await {
                    Ok(gopher::FileResponse::Download(offer)) => Ok(Payload::GopherDownload(offer)),
                    Ok(gopher::FileResponse::Document(response)) => {
                        Ok(if response.content_type.starts_with("image/") {
                            Payload::GopherImage(response.body)
                        } else if gopher::file_is_text(&response.content_type) {
                            Payload::Gopher(crate::text_reply::Reply {
                                body: response.body,
                                finished: true,
                                notice: None,
                            })
                        } else {
                            prepare_http_payload(
                                *response, viewport, cell_px, storage, js_on, None, None,
                            )
                            .await
                        })
                    }
                    Err(error) => Err(error),
                };
                let _ = tx.send(FetchMsg { target, result }).await;
                return;
            }
            if let Link::Gopher(url) = &target
                && !url.is_html()
            {
                let result = gopher::fetch_updates(url, |reply| {
                    let tx = tx.clone();
                    let target = target.clone();
                    async move {
                        tx.send(FetchMsg {
                            target,
                            result: Ok(Payload::Gopher(reply)),
                        })
                        .await
                        .is_ok()
                    }
                })
                .await;
                let _ = tx
                    .send(FetchMsg {
                        target,
                        result: result.map(Payload::Gopher),
                    })
                    .await;
                return;
            }
            if let Link::Dict(url) = &target {
                let result = crate::dict::fetch_updates(url, |reply| {
                    let tx = tx.clone();
                    let target = target.clone();
                    async move {
                        tx.send(FetchMsg {
                            target,
                            result: Ok(Payload::Dict(reply)),
                        })
                        .await
                        .is_ok()
                    }
                })
                .await;
                let _ = tx
                    .send(FetchMsg {
                        target,
                        result: result.map(Payload::Dict),
                    })
                    .await;
                return;
            }
            if let Link::OneShot(url) = &target
                && url.scheme == oneshot::Scheme::Finger
            {
                let result = crate::finger::fetch_updates(url, |reply| {
                    let tx = tx.clone();
                    let target = target.clone();
                    async move {
                        tx.send(FetchMsg {
                            target,
                            result: Ok(Payload::Finger(reply)),
                        })
                        .await
                        .is_ok()
                    }
                })
                .await;
                let _ = tx
                    .send(FetchMsg {
                        target,
                        result: result.map(Payload::Finger),
                    })
                    .await;
                return;
            }
            if let Link::OneShot(url) = &target
                && url.scheme == oneshot::Scheme::Whois
            {
                let result = crate::whois::fetch_updates(url, |reply| {
                    let tx = tx.clone();
                    let target = target.clone();
                    async move {
                        tx.send(FetchMsg {
                            target,
                            result: Ok(Payload::Whois(reply)),
                        })
                        .await
                        .is_ok()
                    }
                })
                .await;
                let _ = tx
                    .send(FetchMsg {
                        target,
                        result: result.map(Payload::Whois),
                    })
                    .await;
                return;
            }
            let result = if let Some(body) = about {
                Ok(Payload::About(body))
            } else {
                match crate::core::fetch_protocol_in_profile(
                    &target,
                    fallback_http,
                    initiator.as_ref(),
                    Some(&storage),
                )
                .await
                {
                    Ok(crate::core::FetchedDocument::Gopher(raw)) => Ok(Payload::Gopher(raw.reply)),
                    Ok(crate::core::FetchedDocument::Gemini(response)) => {
                        Ok(Payload::Gemini(response))
                    }
                    Ok(crate::core::FetchedDocument::OneShot(raw)) => Ok(Payload::OneShot(raw)),
                    Ok(crate::core::FetchedDocument::Whois(page)) => Ok(Payload::Whois(page.reply)),
                    Ok(crate::core::FetchedDocument::Rdap(page)) => Ok(Payload::Rdap(page)),
                    Ok(crate::core::FetchedDocument::Dict(page)) => Ok(Payload::Dict(page.reply)),
                    Ok(crate::core::FetchedDocument::Finger(page)) => {
                        Ok(Payload::Finger(page.reply))
                    }
                    Ok(crate::core::FetchedDocument::Http(mut response)) => {
                        if let Some(timing) = response.timing.as_mut() {
                            timing.navigation_type = navigation_type;
                        }
                        Ok(prepare_http_payload(
                            *response,
                            viewport,
                            cell_px,
                            storage,
                            js_on,
                            history,
                            initiator.as_ref(),
                        )
                        .await)
                    }
                    Ok(crate::core::FetchedDocument::Internal(_)) => Err(String::from(
                        "internal document cannot come from the network",
                    )),
                    Err(error) => Err(error),
                }
            };
            let _ = tx.send(FetchMsg { target, result }).await;
        });
        self.fetch_task = Some(task);
    }

    /// POST a form-encoded body to a web URL (her use case; the UX can
    /// grow content-type options once the target application is known).
    fn start_post(
        &mut self,
        url: url::Url,
        body: String,
        initiator: Option<http::NavigationInitiator>,
    ) {
        self.start_post_body(
            url,
            crate::js::FORM_URLENCODED.to_string(),
            body.into_bytes(),
            initiator,
        );
    }

    /// POST an entity body of the given MIME type (HTML form submission's
    /// "submit as entity body" for each enctype).
    fn start_post_body(
        &mut self,
        url: url::Url,
        content_type: String,
        body: Vec<u8>,
        initiator: Option<http::NavigationInitiator>,
    ) {
        self.replace_nav = initiator
            .as_ref()
            .is_some_and(|source| source.replace_submission);
        if crate::media::is_youtube_video_url(&url) {
            self.start_fetch_opts(Link::Http(url), false, initiator);
            return;
        }
        self.retire_fetch("Incomplete reply: request replaced");
        self.pending_travel = None;
        if !initiator
            .as_ref()
            .is_some_and(|source| source.document_aborted)
            && let Some(page) = &self.live_page
        {
            page.stop_loading();
        }
        let (tx, rx) = mpsc::channel(1);
        self.fetch_rx = Some(rx);
        self.status = format!("POSTing to {url} ...");
        let f = self.picker.font_size();
        let viewport = self.last_inner;
        let cell_px = (f.width, f.height);
        let mode = if self.replace_nav {
            crate::history::Mode::Replace
        } else {
            crate::history::Mode::Push
        };
        let history = self.prepare_navigation(mode, Some(&url), initiator.as_ref());
        let storage = self.web_storage.clone();
        let js_on = self.js_enabled;
        let task = tokio::spawn(async move {
            let request = http::navigation_request(
                url.clone(),
                Some((content_type, body)),
                initiator.as_ref(),
            );
            // Fetch #scheme-fetch: a blob: URL answers only GET.
            let result = match if url.scheme() == "blob" {
                Err(String::from("blob URLs accept only GET navigations"))
            } else {
                http::fetch_navigation(
                    &url,
                    request.body.clone(),
                    initiator.as_ref(),
                    &storage,
                    false,
                )
                .await
            } {
                Ok(response) => Ok(prepare_http_payload(
                    response,
                    viewport,
                    cell_px,
                    storage,
                    js_on,
                    history,
                    initiator.as_ref(),
                )
                .await),
                Err(err) => Err(err),
            };
            let _ = tx
                .send(FetchMsg {
                    target: Link::Http(url),
                    result,
                })
                .await;
        });
        self.fetch_task = Some(task);
    }

    /// Decode and scale-to-fit encode an image off the UI thread; the
    /// viewer opens (or refreshes) when the ImgMsg comes back.
    fn open_image(&mut self, url: Link, raw: impl Into<std::sync::Arc<[u8]>>) {
        // The viewer always replaces; a pending reload flag is spent.
        self.replace_nav = false;
        let raw = raw.into();
        let (tx, rx) = mpsc::channel(1);
        self.img_rx = Some(rx);
        self.status = format!("Rendering {url} ...");
        let picker = self.picker.clone();
        let size = self.last_inner;
        // A directly-opened SVG is recolored neutrally (body-text silhouette);
        // a raster ignores the tint.
        let tint = svg_tint();
        tokio::task::spawn_blocking(move || {
            let panel = ratatui::layout::Size::new(size.0, size.1);
            // The full-screen viewer fits (contains) the panel. SVG is
            // rasterized directly at this box, so resize keeps vector quality.
            let result = img::encode_bytes(&picker, &raw, panel, false, Some(tint)).map(
                |(protocol, image)| {
                    (
                        protocol,
                        format!("{}×{} {}", image.width, image.height, image.mime),
                    )
                },
            );
            let _ = tx.blocking_send(ImgMsg {
                url,
                raw,
                size,
                result,
            });
        });
    }

    fn on_img(&mut self, msg: ImgMsg) {
        self.img_rx = None;
        match msg.result {
            Ok((protocol, info)) => {
                self.status = format!("{} — {info}", msg.url);
                self.viewer = Some(ImageView {
                    url: msg.url,
                    raw: msg.raw,
                    info,
                    protocol,
                    encoded_for: msg.size,
                });
            }
            Err(err) => {
                self.status = format!("{} — {err}", msg.url);
                self.notice = true;
            }
        }
    }

    /// Re-encode the viewed image when the panel size (or the protocol,
    /// which zeroes `encoded_for`) changed. One encode in flight at a
    /// time; the old rendering stays up until the new one lands.
    fn sync_viewer_size(&mut self) {
        if self.img_rx.is_some() {
            return;
        }
        let Some(v) = &self.viewer else { return };
        if v.encoded_for == self.last_inner {
            return;
        }
        self.open_image(v.url.clone(), v.raw.clone());
    }

    /// Start the parallel fetch+decode of every page image not already
    /// cached, in flight, or known-failed. Fetches overlap (pooled,
    /// `buffer_unordered`) and each decode runs on a blocking task — no
    /// serial wall, results stream back over the persistent `imgs_rx` and
    /// re-layout as they land. Batches are additive (see `imgs_tx`); the
    /// task handle is kept so Esc/navigation can abort the network work.
    fn start_image_loads(&mut self, page: Url, urls: Vec<String>) {
        let todo: Vec<String> = urls
            .into_iter()
            .filter(|u| {
                !self.image_cache.contains_key(u)
                    && !self.imgs_in_flight.contains(u)
                    && !self.failed_images.contains(u)
                    // One load per canvas at a time; its completion requests
                    // the newest frame (`on_img_load`).
                    && !self.imgs_in_flight.iter().any(|f| same_canvas(f, u))
            })
            .collect();
        if todo.is_empty() {
            return;
        }
        // The current doc's blob byte mirror, for `blob:` srcs (the batches
        // all load for the displayed browser doc).
        let blobs = self
            .browser
            .as_ref()
            .and_then(|g| g.doc.blobs.as_ref().map(|b| b.0.clone()));
        let cookie_restrictions = self
            .browser
            .as_ref()
            .map(|g| g.doc.cookie_restricted_images.clone())
            .unwrap_or_default();
        let images = self.page_images.clone();
        // Fetch #main-fetch step 7: the Document's policy container's policy.
        let referrer_policy = self
            .browser
            .as_ref()
            .map_or_else(Default::default, |g| g.doc.referrer_policy);
        for u in &todo {
            self.imgs_in_flight.insert(u.clone());
        }
        // Keep the handle list bounded: completed batches prune here.
        self.imgs_tasks.retain(|t| !t.is_finished());
        let tx = self.imgs_tx.clone();
        let task = tokio::spawn(async move {
            futures::stream::iter(todo.into_iter().map(|url| {
                let tx = tx.clone();
                let page = page.clone();
                let blobs = blobs.clone();
                let images = images.clone();
                let restricted = cookie_restrictions.contains(&url);
                async move {
                    let decoded = load_image_with_cookie_policy(
                        &page,
                        &url,
                        blobs.as_ref(),
                        images.as_deref(),
                        restricted,
                        referrer_policy,
                    )
                    .await;
                    let _ = tx.send(ImgLoadMsg { url, decoded }).await;
                }
            }))
            .buffer_unordered(IMG_FETCH_CONCURRENCY)
            .for_each(|_| async {})
            .await;
        });
        self.imgs_tasks.push(task);
    }

    /// Resume HTML `loading=lazy` images whose retained CSS-pixel paint boxes
    /// intersect the viewport or one viewport of look-ahead. HTML delegates
    /// the lazy-load intersection observer's root margin to the user agent;
    /// one viewport keeps scrolling smooth while bounding initial network and
    /// decode work on catalog-sized pages.
    fn start_visible_lazy_image_loads(&mut self) {
        let font = self.picker.font_size();
        let cell_h = f32::from(font.height.max(1));
        let viewport_h = f32::from(self.last_inner.1.max(1)) * cell_h;
        let Some((page, urls)) = self.browser.as_ref().and_then(|browser| {
            let Link::Http(page) = &browser.doc.url else {
                return None;
            };
            let urls = deferred_image_candidates(
                &browser.doc.deferred_images,
                browser.scroll as f32 * cell_h,
                viewport_h,
            );
            Some((page.clone(), urls))
        }) else {
            return;
        };
        self.start_image_loads(page, urls);
    }

    /// Abort every in-flight image batch — the network work itself, not just
    /// the result delivery — and forget what was in flight. A result already
    /// queued on the channel still arrives; `apply_pending_image_decodes`
    /// ignores it unless the current doc references its URL.
    fn abort_image_loads(&mut self) {
        for task in self.imgs_tasks.drain(..) {
            task.abort();
        }
        self.imgs_in_flight.clear();
    }

    /// One image finished decoding: cache it and record its URL so the run loop's
    /// coalesce point re-flows the box. A burst of decodes (a page load fetches
    /// dozens; a churning live page streams chat emotes) collapses into ONE scoped
    /// re-lay, not one per image.
    fn on_img_load(&mut self, msg: ImgLoadMsg) {
        self.imgs_in_flight.remove(&msg.url);
        let Some(decoded) = msg.decoded else {
            // The alt text stands — and the failure is REMEMBERED, so a live
            // page's every-render batch can't refetch a broken image forever.
            self.failed_images.insert(msg.url);
            return;
        };
        if let Some((canvas, generation)) = canvas_frame_id(&msg.url) {
            // Keep one decoded frame per canvas: frames are megabytes each, and
            // a live page presents many between navigations.
            let older = |url: &String| {
                canvas_frame_id(url).is_some_and(|(c, g)| c == canvas && g < generation)
            };
            self.image_cache.retain(|url, _| !older(url));
            self.image_sizes.retain(|url, _| !older(url));
            self.image_alpha.retain(|url, _| !older(url));
        }
        let canvas =
            canvas_frame_id(&msg.url).map(|(canvas, generation)| (canvas.to_string(), generation));
        self.pending_decoded_urls.push(msg.url.clone());
        self.image_sizes.insert(msg.url.clone(), decoded.intrinsic);
        self.image_alpha.insert(msg.url.clone(), decoded.has_alpha);
        self.image_cache.insert(msg.url, decoded);
        if let Some((canvas, generation)) = canvas {
            // Frames presented while this one loaded were skipped: load the
            // canvas's newest frame the current document shows.
            let Some((page, newest)) = self.browser.as_ref().and_then(|browser| {
                let Link::Http(page) = &browser.doc.url else {
                    return None;
                };
                let newest = browser
                    .doc
                    .image_urls
                    .iter()
                    .filter(|u| {
                        canvas_frame_id(u).is_some_and(|(c, g)| c == canvas && g > generation)
                    })
                    .max_by_key(|u| canvas_frame_id(u).map(|(_, g)| g))?
                    .clone();
                Some((page.clone(), newest))
            }) else {
                return;
            };
            self.start_image_loads(page, vec![newest]);
        }
    }

    /// Re-flow for the images decoded since the last run-loop turn — SCOPED to
    /// where they sit (the coalesce point for `on_img_load`). An image whose box
    /// lives only inside a scroll region (a chat emote/avatar/badge) re-lays JUST
    /// that region: its formatting context is independent (CSS Containment / a
    /// BFC), so its intrinsic-size reflow can't change anything outside it, and
    /// the region re-lay is O(the messages whose image decoded) via the row cache
    /// — NOT the whole page. Only an image in the main document flow triggers the
    /// (O(document)) full relayout, which then refreshes every region from its
    /// current retained HTML (so chat content + emote boxes stay right). This is
    /// what stopped Twitch's 135 streaming chat images from pegging a core with a
    /// full-page relayout per decode.
    fn apply_pending_image_decodes(&mut self) {
        let urls = std::mem::take(&mut self.pending_decoded_urls);
        if urls.is_empty() {
            return;
        }
        if self.live_page.is_some() {
            // `sync_page_image_sizes` forwards the complete intrinsic-size map
            // later this turn. The actor recomputes the canonical PixelLayout;
            // App never re-lays a serialized region or document.
            return;
        }
        let affects_current = self
            .browser
            .as_ref()
            .is_some_and(|browser| urls.iter().any(|url| browser.doc.image_urls.contains(url)));
        if affects_current {
            self.relayout_browser();
        }
    }
    /// Re-lay-out the current HTTP doc with the decoded-image sizes,
    /// preserving the selected item and scroll (same as a resize re-flow).
    fn relayout_browser(&mut self) {
        // The resident actor owns live HTML layout and will emit a fresh typed
        // PixelLayout after `ImageSizes`; never reparse its source in App.
        if self.live_page.is_some() {
            return;
        }
        let width = (self.last_inner.0 as usize).max(10);
        let height = self.last_inner.1.max(1) as usize;
        let font = self.picker.font_size();
        let Some(g) = &mut self.browser else { return };
        let Link::Http(url) = g.doc.url.clone() else {
            return;
        };
        if g.doc.raw.is_empty() {
            return;
        }
        let item_target = g.sel_item.and_then(|(r, i)| {
            crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r)
                .items
                .get(i)
                .cloned()
        });
        // CSS Scroll Anchoring: a decoded image ABOVE the viewport changes
        // heights up there, which would shift the content the reader sees.
        // Capture the topmost visible followable item (like the live-render
        // path) and re-pin it to its screen offset after the re-flow.
        let view_anchor: Option<(usize, crate::doc::Link)> = {
            let bot = (g.scroll + height).min(g.doc.rows.len());
            (g.scroll..bot).find_map(|r| {
                crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r)
                    .items
                    .iter()
                    .find_map(|it| it.link.clone().map(|l| (r, l)))
            })
        };
        let mut old_offsets = Vec::new();
        Self::collect_region_offsets(&g.doc.regions, &mut old_offsets);
        let meta = g.doc.meta.clone().unwrap_or_default();
        let forms = std::mem::take(&mut g.doc.forms);
        let raw = std::mem::take(&mut g.doc.raw);
        let blobs = g.doc.blobs.take();
        let service_client = g.doc.service_client.take();
        let referrer_policy = g.doc.referrer_policy;
        g.doc = http::parse_seeded_with_svg(
            &url,
            &meta,
            &raw,
            width,
            height,
            (font.width, font.height),
            Some(&forms),
            &self.image_sizes,
            &self.image_alpha,
            std::mem::take(&mut g.doc.svg_images),
        );
        // Same page, same blob mirror (a re-parse must not orphan blob: images).
        g.doc.blobs = blobs;
        g.doc.service_client = service_client;
        g.doc.referrer_policy = referrer_policy;
        // A re-wrap of the SAME HTML (image relayout): the baked scroll signal is
        // stale, so the on-screen offset wins (prefer_signal = false).
        Self::carry_region_offsets(&old_offsets, &mut g.doc.regions, false);
        g.sel_item = item_target.and_then(|t| Self::find_item_like(&g.doc, &t));
        let max_scroll = g.doc.rows.len().saturating_sub(height);
        if let Some((old_r, link)) = &view_anchor
            && let Some(new_r) = Self::find_row_by_link(&g.doc, link, *old_r)
        {
            let offset = old_r.saturating_sub(g.scroll);
            // The adjustment IS the new scroll position (CSS Scroll Anchoring):
            // move the intent with the content, as the live paths do.
            let shift = new_r as isize - *old_r as isize;
            self.scroll_intent = (self.scroll_intent as isize + shift).max(0) as usize;
            g.scroll = new_r.saturating_sub(offset).min(max_scroll);
        } else {
            g.scroll = g.scroll.min(max_scroll);
        }
    }

    /// A hash of everything `ui::draw` paints for the VISIBLE browser frame —
    /// scroll, selection, status/notice/input, the find overlay, each on-screen
    /// row's content (col + height + text + image, AND whether that image's
    /// encoded protocol is ready so an alt-text→image reveal redraws), every
    /// region's visible window, and carousel offsets. Two equal signatures ⇒ a
    /// redraw would paint a byte-identical frame, so it (and its per-image sixel
    /// rebuild) is wasted — the at-rest peg when a background timer ticks an
    /// off-screen node every second.
    ///
    /// `None` (⇒ always draw, never skip) unless we're in the plain browser
    /// display state: a browser doc showing, no image viewer, Session mode (not
    /// the Search/Find input line), no `<select>` dropdown, and not loading (the
    /// loading heart animates). The caller additionally guards terminal SIZE, so
    /// this need not hash it. Computed without touching the terminal — far cheaper
    /// than the draw it elides.
    fn browser_frame_sig(&self) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        if self.viewer.is_some()
            || self.mode != Mode::Session
            || self.select_menu.is_some()
            || self.file_picker.is_some()
            || self.input_picker.is_some()
            || self.loading()
        {
            return None;
        }
        let g = self.browser.as_ref()?;
        let vh = self.last_inner.1 as usize;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.page_fullscreen.hash(&mut h);
        g.scroll.hash(&mut h);
        g.doc.text_view().map(|v| v.horizontal).hash(&mut h);
        g.sel_item.hash(&mut h);
        // The gopher/gemini LINE-model selection: its highlight and the
        // status-bar link preview both render from it, and a selection step
        // often moves WITHOUT scrolling (a menu that fits on screen, any step
        // above the center row) — leaving it out froze the highlight while
        // Enter followed the invisibly-moved selection.
        g.selected.hash(&mut h);
        // The PINNED fixed layer draws every frame independent of scroll, so its
        // selection (hover highlight + status link preview) and content must be
        // in the signature — else hovering a pinned rail link changes `sel_fixed`
        // but the draw is skipped, so no highlight/preview shows until a click
        // changes the page and forces a redraw.
        g.sel_fixed.hash(&mut h);
        for f in &g.doc.fixed {
            (f.col, f.row).hash(&mut h);
            for row in &f.rows {
                for it in &row.items {
                    (it.col, it.height, &it.text, &it.image).hash(&mut h);
                    // Fixed and top-layer images reveal asynchronously just
                    // like document-flow images. If protocol readiness is not
                    // part of the signature, the encoder can finish while the
                    // redraw-economy gate still declares the frame unchanged,
                    // leaving an icon-only modal close button permanently
                    // blank on terminal TRust.
                    if let Some(url) = &it.image {
                        protocol_entry(&self.image_protocols, &EncKey::for_item(url, it))
                            .map(|(key, _)| &key.url)
                            .hash(&mut h);
                    }
                }
            }
        }
        self.status.hash(&mut h);
        self.notice.hash(&mut h);
        self.input.hash(&mut h);
        // A range can step several times without crossing a cell, and its
        // adjustment hint changes when the value and selection stay put.
        if !g.doc.forms.is_empty() {
            let active_range = self.adjusting_range();
            let range = active_range.or_else(|| {
                let Link::Form { form, field } = self.selected_link()? else {
                    return None;
                };
                let field = g.doc.forms.get(form)?.fields.get(field)?;
                matches!(field.kind, crate::doc::FieldKind::Range(_)).then_some(field)
            });
            active_range.is_some().hash(&mut h);
            range
                .map(|field| (&field.name, &field.value, field.disabled))
                .hash(&mut h);
        }
        for line in g.doc.lines.iter().skip(g.scroll).take(vh) {
            line.text.hash(&mut h);
            line.kind.hash(&mut h);
            line.link.is_some().hash(&mut h);
        }
        let end = (g.scroll + vh).min(g.doc.rows.len());
        for r in g.scroll..end {
            let row = crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r);
            for it in &row.items {
                it.col.hash(&mut h);
                it.height.hash(&mut h);
                it.text.hash(&mut h);
                it.image.hash(&mut h);
                // A decoded image reveals when its protocol lands — the row text
                // is unchanged across that transition, so hash readiness too.
                if let Some(url) = &it.image {
                    protocol_entry(&self.image_protocols, &EncKey::for_item(url, it))
                        .map(|(key, _)| &key.url)
                        .hash(&mut h);
                }
            }
        }
        // A region's window can scroll, and a carousel can shift, without the
        // page scroll moving.
        for rg in &g.doc.regions {
            rg.start_row.hash(&mut h);
            rg.voffset.hash(&mut h);
        }
        for c in &g.doc.carousels {
            c.offset.hash(&mut h);
        }
        Some(h.finish())
    }

    fn on_enc(&mut self, msg: EncMsg) {
        if msg.epoch != self.enc_epoch {
            // Encoded under a protocol setting that changed while it was in
            // flight: obsolete. Don't touch `image_encoding` either — the key
            // may have been re-requested under the new epoch.
            return;
        }
        self.image_encoding.remove(&msg.key);
        match msg.protocol {
            Some(protocol) => {
                // A canvas's older frames of this box are superseded.
                if let Some(generation) = msg.key.canvas_generation() {
                    self.image_protocols.retain(|key, _| {
                        !key.same_canvas_box(&msg.key)
                            || key.canvas_generation() >= Some(generation)
                    });
                }
                self.image_protocols.insert(msg.key, protocol);
            }
            // Encode failed: remember it so it isn't re-requested every tick.
            None => {
                self.failed_encodes.insert(msg.key);
            }
        }
    }

    /// Encode every inline image whose box reaches the current viewport but
    /// isn't yet encoded. One `SlicedProtocol` per box, on a blocking task
    /// (parallel), keyed by `(url, w, h, crop)` so scroll — which never changes
    /// the box — never re-encodes (the renderer slices the cached protocol).
    /// Also EVICTS protocols whose boxes have scrolled out of range, so the
    /// cache stays bounded to the on-screen set instead of growing for the
    /// whole session. Called each loop tick before the draw, like
    /// `sync_browser_wrap`.
    fn sync_image_encodes(&mut self) {
        let vh = self.last_inner.1;
        let Some(g) = &self.browser else { return };
        if !g.doc.laid_out() {
            return;
        }
        let end = (g.scroll + vh as usize).min(g.doc.rows.len());
        // Start the scan above the viewport top: a tall image whose top row is
        // already scrolled off the top still reaches down into view (the
        // renderer draws its lower slice).
        let start = g.scroll.saturating_sub(crate::layout2::MAX_IMAGE_LOOKBACK);
        let mut live: HashSet<EncKey> = HashSet::new();
        for (off, row) in g.doc.rows[start..end].iter().enumerate() {
            let doc_row = start + off;
            for item in &row.items {
                let Some(url) = &item.image else { continue };
                // Apply the carousel scroll/clip exactly as the renderer does
                // (`visible_col`): a strip image scrolled into the band is live,
                // one scrolled out of the band isn't.
                if crate::layout2::visible_col(&g.doc.carousels, doc_row, item).is_none() {
                    continue;
                }
                live.insert(EncKey::for_item(url, item));
            }
        }
        // Region buffer images: a vertical scroll region holds its content — text
        // AND images — in its own buffer, not in `doc.rows`, so the loop above
        // never sees them. Scan each on-screen region's windowed buffer (plus the
        // lookback, for a tall image whose top scrolled off the band's top) and
        // mark those boxes live too, else they'd never encode (or get evicted).
        for rg in &g.doc.regions {
            // Skip a region whose band is entirely outside the viewport window.
            if rg.start_row >= end || rg.start_row + rg.height as usize <= start {
                continue;
            }
            let top = rg
                .voffset
                .saturating_sub(crate::layout2::MAX_IMAGE_LOOKBACK);
            let bot = rg.voffset + rg.height as usize;
            for br in top..bot {
                let Some(brow) = rg.buffer.get(br) else {
                    continue;
                };
                for item in &brow.items {
                    let Some(url) = &item.image else { continue };
                    if item.col >= rg.width {
                        continue; // past the scrollport's right edge — never shown
                    }
                    live.insert(EncKey::for_item(url, item));
                }
            }
        }
        // Fixed-layer images: the pinned `position:fixed` rails hold their rows
        // in `doc.fixed`, not `doc.rows`, so the scans above never see them. A
        // rail is always on-screen (viewport-pinned), so every image box in it
        // is live (the panel `Rect` clips at render).
        for fixed in &g.doc.fixed {
            for row in &fixed.rows {
                for item in &row.items {
                    let Some(url) = &item.image else { continue };
                    live.insert(EncKey::for_item(url, item));
                }
            }
        }
        // Bound the caches: drop protocols/failures for boxes no longer in range
        // (a re-scrolled box gets one fresh encode attempt). A canvas's last
        // encoded frame stays drawn until its next frame's encode lands.
        self.image_protocols
            .retain(|k, _| live.contains(k) || live.iter().any(|l| l.same_canvas_box(k)));
        self.failed_encodes.retain(|k| live.contains(k));
        let wanted: Vec<EncKey> = live
            .into_iter()
            .filter(|k| {
                !self.image_protocols.contains_key(k)
                    && !self.image_encoding.contains(k)
                    && !self.failed_encodes.contains(k)
                    // One encode per canvas box at a time: a canvas presents
                    // faster than frames encode, and the newest frame is
                    // requested again once the running encode lands.
                    && !self.image_encoding.iter().any(|e| e.same_canvas_box(k))
            })
            .collect();
        for key in wanted {
            self.request_image_encode(key);
        }
    }

    /// Spawn one blocking encode of a decoded image to a sliced terminal
    /// protocol for the given cell box; the result lands over `enc_rx`.
    fn request_image_encode(&mut self, key: EncKey) {
        // A synthetic composite box (P8): alpha-blend its layers into one
        // protocol instead of encoding a single cached image.
        if key.url.starts_with("x-trust-composite:") {
            self.request_composite_encode(key);
            return;
        }
        let Some(decoded) = self.image_cache.get(&key.url) else {
            return;
        };
        let raw = decoded.raw.clone();
        let picker = self.picker.clone();
        let tx = self.enc_tx.clone();
        let epoch = self.enc_epoch;
        self.image_encoding.insert(key.clone());
        tokio::task::spawn_blocking(move || {
            // Runs on a tokio BLOCKING thread. Sandbox it: a decode/encode
            // panic (a malformed image, or a ratatui-image sixel edge case
            // on an odd box) must fail this ONE image to alt text, never
            // unwind the worker. The terminal is safe regardless — only the
            // run-loop thread restores it (see TERMINAL_OWNER).
            let box_size = ratatui::layout::Size::new(key.w, key.h);
            let protocol = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let protocol = crate::img::encode_sliced_bytes(
                    &picker,
                    &raw,
                    box_size,
                    key.crop,
                    key.pixelated,
                    key.tint,
                    key.image_clip,
                )
                .ok()
                .map(|(protocol, _)| protocol)?;
                // Build the at-rest slice HERE, on the encode thread, so the
                // first on-screen draw of this image is a cache hit instead of a
                // render-thread `to_sequence` build — matters for a streaming
                // chat's steady flow of newly-appearing emotes (see
                // SlicedProtocol::prewarm_sixel_cache).
                protocol.prewarm_sixel_cache();
                Some(protocol)
            }))
            .ok()
            .flatten();
            let _ = tx.blocking_send(EncMsg {
                key,
                protocol,
                epoch,
            });
        });
    }

    /// Spawn one blocking alpha-composite encode for a synthetic composite box
    /// (P8): gather each layer's decoded bytes + used box from `image_cache`,
    /// then `img::encode_composite` blends them into one protocol keyed by the
    /// synthetic URL. If any layer isn't decoded yet, do nothing — a later tick
    /// retries once every layer is cached (the composite key stays uncached, so
    /// `sync_image_encodes` re-requests it).
    fn request_composite_encode(&mut self, key: EncKey) {
        let Some(layers) = self
            .browser
            .as_ref()
            .and_then(|g| g.doc.composites.get(&key.url).cloned())
        else {
            return;
        };
        // Each layer's owned encode inputs, bottom first. If any layer is not
        // decoded yet, bail — a later tick retries once all are cached.
        let mut inputs: Vec<CompositeInput> = Vec::with_capacity(layers.len());
        for l in &layers {
            let Some(dec) = self.image_cache.get(&l.url) else {
                return; // a layer is not decoded yet — retry next tick
            };
            inputs.push(CompositeInput {
                raw: dec.raw.clone(),
                box_cells: (l.w, l.h),
                off_cells: (l.dcol, l.drow),
                crop: l.crop,
                pixelated: l.pixelated,
                clip: l.clip,
            });
        }
        let picker = self.picker.clone();
        let tx = self.enc_tx.clone();
        let epoch = self.enc_epoch;
        let tint = svg_tint();
        let box_size = ratatui::layout::Size::new(key.w, key.h);
        self.image_encoding.insert(key.clone());
        tokio::task::spawn_blocking(move || {
            let protocol = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let refs: Vec<crate::img::CompositeInput<'_>> = inputs
                    .iter()
                    .map(|i| crate::img::CompositeInput {
                        bytes: &i.raw,
                        box_cells: ratatui::layout::Size::new(i.box_cells.0, i.box_cells.1),
                        off_cells: i.off_cells,
                        crop: i.crop,
                        pixelated: i.pixelated,
                        clip: i.clip,
                    })
                    .collect();
                let protocol = crate::img::encode_composite(
                    &picker,
                    box_size,
                    &refs,
                    Some(tint),
                    key.image_clip,
                )
                .ok()?;
                protocol.prewarm_sixel_cache();
                Some(protocol)
            }))
            .ok()
            .flatten();
            let _ = tx.blocking_send(EncMsg {
                key,
                protocol,
                epoch,
            });
        });
    }

    fn retire_fetch(&mut self, reason: &str) {
        if let Some(task) = self.fetch_task.take() {
            task.abort();
        }
        self.fetch_rx = None;
        self.query_fetch_started = false;
        if let Some(g) = &mut self.browser
            && g.doc.text_view().is_some_and(|view| view.loading)
        {
            if let Some(view) = &mut g.doc.gemini {
                view.controls.loading = false;
                view.controls.notice = Some(reason.into());
            } else if let Some(view) = &mut g.doc.gopher {
                view.controls.loading = false;
                view.controls.notice = Some(reason.into());
            } else if let Some(page) = &mut g.doc.dict {
                page.stop(reason);
            } else if let Some(page) = &mut g.doc.whois {
                page.stop(reason);
            } else if let Some(view) = &mut g.doc.finger {
                view.loading = false;
                view.notice = Some(reason.to_string());
            }
            g.doc.rerender_reply((self.last_inner.0 as usize).max(10));
        }
    }

    fn reply_view_action(&mut self, action: &str, enabled: Option<bool>) {
        let Some(g) = &mut self.browser else {
            return;
        };
        let source = g
            .doc
            .gopher
            .as_ref()
            .and_then(|v| v.sources.get(g.scroll))
            .or_else(|| g.doc.gemini.as_ref().and_then(|v| v.sources.get(g.scroll)))
            .copied();
        let selected = g.selected.and_then(|i| g.doc.line_link(i)).cloned();
        let result = if let Some(view) = &mut g.doc.gemini {
            gemini::view_action(view, action, enabled)
        } else if let Some(view) = &mut g.doc.gopher {
            crate::text_reply::view_action(&mut view.controls, action, enabled, false)
        } else if let Some(page) = &mut g.doc.dict {
            page.view_action(action, enabled)
        } else if let Some(page) = &mut g.doc.whois {
            page.view_action(action, enabled)
        } else if let Some(page) = &mut g.doc.rdap {
            page.view_action(action, enabled)
        } else if let Some(view) = &mut g.doc.finger {
            crate::finger::view_action(view, action, enabled)
        } else {
            self.status = String::from(
                "Wrap applies to Finger, WHOIS, RDAP and DICT; changes applies to Finger and WHOIS.",
            );
            return;
        };
        match result {
            Ok(status) => {
                self.status = status.to_string();
                g.doc.rerender_reply((self.last_inner.0 as usize).max(10));
                if action != "outline"
                    && let Some(source) = source
                    && let Some(sources) = g
                        .doc
                        .gopher
                        .as_ref()
                        .map(|v| &v.sources)
                        .or_else(|| g.doc.gemini.as_ref().map(|v| &v.sources))
                {
                    g.scroll = sources.iter().position(|&n| n >= source).unwrap_or(0);
                }
                g.scroll = g
                    .scroll
                    .min(g.doc.extent().saturating_sub(self.last_inner.1 as usize));
                g.selected = Self::browser_visible_links(g, self.last_inner.1 as usize)
                    .first()
                    .copied();
                if let Some(selected) = selected {
                    g.selected = g
                        .doc
                        .lines
                        .iter()
                        .position(|l| l.link.as_ref() == Some(&selected))
                        .or(g.selected);
                }
            }
            Err(status) => self.status = status.to_string(),
        }
        self.notice = true;
    }

    fn gemini_heading(&mut self, which: &str) {
        let Some(g) = &mut self.browser else {
            return;
        };
        let Some(view) = &mut g.doc.gemini else {
            self.status = "Heading navigation applies to Gemtext.".into();
            return;
        };
        let current = if view.outline { 0 } else { g.scroll };
        view.outline = false;
        g.doc.rerender_reply(self.last_inner.0 as usize);
        match gemini::heading_row(g.doc.gemini.as_ref().unwrap(), current, which) {
            Ok(row) => {
                g.scroll = row;
                g.selected = None;
                self.status = "Heading selected.".into();
            }
            Err(error) => self.status = error.into(),
        }
        self.notice = true;
    }

    fn gemini_width(&mut self, value: Option<&str>) {
        let columns = value
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| (20..=240).contains(n));
        let Some(columns) = columns else {
            self.status = "usage: gemini-width 20..240".into();
            return;
        };
        if let Some(g) = &mut self.browser
            && let Some(view) = &mut g.doc.gemini
        {
            view.reading_columns = columns;
            view.controls.horizontal = 0;
            g.doc.rerender_reply(self.last_inner.0 as usize);
            g.scroll = g
                .scroll
                .min(g.doc.extent().saturating_sub(self.last_inner.1 as usize));
            self.status = format!("Gemini reading width: {columns} columns.");
        } else {
            self.status = "Reading width applies to Gemtext.".into();
        }
    }

    fn gopher_encoding(&mut self) {
        let Some(g) = &mut self.browser else {
            return;
        };
        let Some(view) = &mut g.doc.gopher else {
            return;
        };
        view.encoding = view.encoding.next();
        self.status = format!("Gopher encoding: {}", view.encoding.label());
        self.notice = true;
        g.doc.rerender_reply((self.last_inner.0 as usize).max(10));
    }

    fn whois_encoding(&mut self, encoding: Option<crate::whois::Encoding>) {
        let Some(g) = &mut self.browser else {
            return;
        };
        let Some(page) = &mut g.doc.whois else {
            self.status = "Encoding controls apply to WHOIS replies.".into();
            return;
        };
        page.encoding = encoding.unwrap_or(match page.encoding {
            crate::whois::Encoding::Auto => crate::whois::Encoding::Utf8,
            crate::whois::Encoding::Utf8 => crate::whois::Encoding::Latin1,
            crate::whois::Encoding::Latin1 => crate::whois::Encoding::Auto,
        });
        self.status = format!("WHOIS encoding: {}", page.encoding.label());
        let selected = g
            .selected
            .and_then(|row| g.doc.lines.get(row))
            .and_then(|line| line.link.clone());
        g.doc.rerender_reply((self.last_inner.0 as usize).max(10));
        g.scroll = g
            .scroll
            .min(g.doc.extent().saturating_sub(self.last_inner.1 as usize));
        g.selected = selected.and_then(|target| {
            g.doc
                .lines
                .iter()
                .position(|line| line.link.as_ref() == Some(&target))
        });
        self.notice = true;
        if self.mode == Mode::Find {
            self.recompute_find_for_document(true);
        }
    }

    fn save_whois(&mut self, server: Option<usize>) {
        let Some(g) = &self.browser else {
            return;
        };
        if g.doc.gemini.is_some() && server.is_none() {
            match gemini::source_offer(&g.doc) {
                Ok(offer) => {
                    self.file_dialog = Some(FileDialog { offer, selected: 0 });
                    self.mode = Mode::Session;
                    self.status = "Save received Gemini source".into();
                }
                Err(error) => self.status = error,
            }
            return;
        }
        if g.doc.gopher.is_some() && server.is_none() {
            self.file_dialog = Some(FileDialog {
                offer: crate::download::DownloadOffer::from_bytes(
                    url::Url::parse(&g.doc.url.to_string()).unwrap(),
                    "gopher-source.txt".into(),
                    g.doc.raw.clone(),
                ),
                selected: 0,
            });
            self.mode = Mode::Session;
            self.status = "Save received Gopher source".into();
            self.notice = true;
            return;
        }
        if let Some(page) = &g.doc.dict {
            if server.is_some() {
                self.status = "DICT has one reply; use save without a server number.".into();
                return;
            }
            self.file_dialog = Some(FileDialog {
                offer: page.export(),
                selected: 0,
            });
            self.last_file_actions = [None; 3];
            self.mode = Mode::Session;
            self.status = "Save original DICT text.".into();
            return;
        }
        if let Some(page) = &g.doc.rdap {
            if server.is_some() {
                self.status = "RDAP has one JSON reply; use save without a server number.".into();
                return;
            }
            self.file_dialog = Some(FileDialog {
                offer: page.export(),
                selected: 0,
            });
            self.last_file_actions = [None; 3];
            self.mode = Mode::Session;
            self.status = "Save original RDAP JSON.".into();
            return;
        }
        let (Some(page), Link::OneShot(url)) = (&g.doc.whois, &g.doc.url) else {
            self.status = "Save applies to WHOIS, RDAP and DICT replies.".into();
            return;
        };
        match page.export(url, server) {
            Ok(offer) => {
                self.file_dialog = Some(FileDialog { offer, selected: 0 });
                self.last_file_actions = [None; 3];
                self.mode = Mode::Session;
                self.status = "Save received WHOIS reply.".into();
            }
            Err(error) => self.status = error,
        }
        self.notice = true;
    }

    fn gopher_information(&mut self, page: bool) {
        let selected = self
            .viewer
            .is_none()
            .then(|| self.selected_link())
            .flatten();
        let current = self
            .viewer
            .as_ref()
            .map(|viewer| &viewer.url)
            .or_else(|| self.browser.as_ref().map(|g| &g.doc.url));
        match gopher::information_target(selected.as_ref(), current, page) {
            Ok(link) => self.start_fetch(link),
            Err(error) => {
                self.status = error;
                self.notice = true;
            }
        }
    }

    fn on_gopher_reply(&mut self, url: GopherUrl, reply: crate::text_reply::Reply) {
        if url.is_image() {
            if reply.finished {
                self.fetch_rx = None;
                self.fetch_task = None;
                if let Some(error) = reply.notice {
                    self.status = error;
                    self.notice = true;
                } else {
                    self.open_image(Link::Gopher(url.public()), reply.body);
                }
            }
            return;
        }
        let finished = reply.finished;
        self.status = gopher::status(&url, &reply);
        self.notice = reply.notice.is_some();
        let mut page = gopher::Page::new(reply);
        if self.encoding == Encoding::Cp437 {
            page.view.encoding = gopher::Encoding::Cp437;
        }
        if let Some(g) = &self.browser
            && g.doc.url == Link::Gopher(url.clone())
            && (self.query_fetch_started || self.replace_nav)
            && let Some(view) = &g.doc.gopher
        {
            page.view = view.clone();
            // Reloading a form's reply fetches the form again.
            page.view.form_reply = url.has_answers();
        }
        let doc = gopher::render(&url, page, (self.last_inner.0 as usize).max(10));
        self.on_streamed_document(doc, finished);
    }

    fn on_dict_reply(&mut self, target: crate::dict::Target, reply: crate::dict::Reply) {
        let finished = reply.finished;
        let mut page = crate::dict::Page::new(target.clone(), reply);
        if let Some(g) = &self.browser
            && g.doc.url == Link::Dict(target)
            && let Some(old) = &g.doc.dict
            && (self.query_fetch_started || self.replace_nav)
        {
            page = crate::dict::Page::refreshed(page.reply, old);
        }
        self.status = page.status();
        self.notice = page.reply.notice.is_some();
        let doc = crate::dict::render(page, (self.last_inner.0 as usize).max(10));
        self.on_streamed_document(doc, finished);
    }

    fn on_whois_reply(&mut self, url: oneshot::OneShotUrl, reply: crate::whois::Reply) {
        let finished = reply.finished;
        self.status = crate::whois::status(&url, &reply);
        self.notice = reply.notice.is_some();
        let mut page = crate::whois::Page::new(reply);
        if let Some(g) = &self.browser
            && g.doc.url == Link::OneShot(url.clone())
            && let Some(old) = &g.doc.whois
        {
            if self.query_fetch_started {
                let reply = page.reply;
                page = old.clone();
                page.update(reply);
            } else if self.replace_nav {
                page = crate::whois::Page::refreshed(page.reply, old);
            }
        }
        let doc = crate::whois::render(&url, page, (self.last_inner.0 as usize).max(10));
        self.on_streamed_document(doc, finished);
    }

    fn on_finger_reply(&mut self, url: oneshot::OneShotUrl, reply: crate::finger::Reply) {
        let finished = reply.finished;
        let mut view = crate::finger::View::default();
        if let Some(g) = &self.browser
            && g.doc.url == Link::OneShot(url.clone())
            && let Some(old) = &g.doc.finger
            && (self.query_fetch_started || self.replace_nav)
        {
            view = old.clone();
            if !self.query_fetch_started {
                if !old.loading && old.notice.is_none() {
                    view.previous = Some(std::sync::Arc::from(g.doc.raw.as_slice()));
                }
                if view.previous.is_none() {
                    view.changes = false;
                }
            }
        }
        self.status = format!(
            "{url} — {} bytes{} · W wrap · D changes · Shift+←/→ pan",
            reply.body.len(),
            if finished { "" } else { " received …" }
        );
        self.notice = reply.notice.is_some();
        let doc = crate::finger::render(&url, reply, view, (self.last_inner.0 as usize).max(10));
        self.on_streamed_document(doc, finished);
    }

    fn on_streamed_document(&mut self, doc: Doc, finished: bool) {
        if self.query_fetch_started {
            if let Some(g) = &mut self.browser {
                let selected = g
                    .selected
                    .and_then(|line| g.doc.lines.get(line))
                    .and_then(|line| line.link.clone());
                if g.scroll > 0
                    && (g.doc.whois.is_some() || g.doc.dict.is_some())
                    && let Some(row) =
                        crate::registration::anchor(&g.doc.lines, &doc.lines, g.scroll)
                {
                    g.scroll = row;
                }
                g.doc = doc;
                g.scroll = g
                    .scroll
                    .min(g.doc.extent().saturating_sub(self.last_inner.1 as usize));
                g.selected = selected.and_then(|target| {
                    g.doc
                        .lines
                        .iter()
                        .position(|line| line.link.as_ref() == Some(&target))
                });
                if g.selected.is_none() {
                    g.selected = Self::browser_visible_links(g, self.last_inner.1 as usize)
                        .first()
                        .copied();
                }
            }
        } else {
            self.navigate_to(doc);
            self.query_fetch_started = true;
        }
        if finished {
            self.fetch_rx = None;
            self.fetch_task = None;
        }
        if self.mode == Mode::Find {
            self.recompute_find_for_document(true);
        }
    }

    fn on_fetch(&mut self, msg: FetchMsg) {
        if matches!(
            msg.result,
            Ok(Payload::Gemini(_)
                | Payload::Gopher(_)
                | Payload::Finger(_)
                | Payload::Whois(_)
                | Payload::Dict(_))
        ) {
            match (msg.result, msg.target) {
                (Ok(Payload::Gemini(response)), _) => {
                    self.on_gemini_response(*response, (self.last_inner.0 as usize).max(10))
                }
                (Ok(Payload::Gopher(reply)), Link::Gopher(url)) => self.on_gopher_reply(url, reply),
                (Ok(Payload::Finger(reply)), Link::OneShot(url)) => {
                    self.on_finger_reply(url, reply)
                }
                (Ok(Payload::Whois(reply)), Link::OneShot(url)) => self.on_whois_reply(url, reply),
                (Ok(Payload::Dict(reply)), Link::Dict(url)) => self.on_dict_reply(url, reply),
                _ => {}
            }
            return;
        }
        self.fetch_rx = None;
        self.fetch_task = None;
        self.notice = false;
        let failed = msg.result.is_err();
        if failed {
            // A failed reload must not make the NEXT navigation replace,
            // and a failed deep-travel refetch leaves the trail untouched.
            self.replace_nav = false;
            self.pending_travel = None;
        }
        let width = (self.last_inner.0 as usize).max(10);
        match (msg.result, msg.target) {
            (Ok(Payload::GopherImage(raw)), target) => self.open_image(target, raw),
            (Ok(Payload::GopherDownload(offer)), _) => {
                self.status = format!("Gopher file · {}", offer.summary());
                self.notice = true;
                self.mode = Mode::Session;
                self.file_dialog = Some(FileDialog {
                    offer: *offer,
                    selected: 0,
                });
                self.replace_nav = false;
                self.nav_from_post = false;
            }
            (
                Ok(Payload::Gopher(_) | Payload::Finger(_) | Payload::Whois(_) | Payload::Dict(_)),
                _,
            ) => {
                unreachable!("Streaming replies handled above")
            }
            (Ok(Payload::OneShot(raw)), Link::OneShot(url)) => {
                let doc = oneshot::parse(&url, raw, width);
                self.status = format!("{url} — {} lines", doc.lines.len());
                self.navigate_to(doc);
            }
            (Ok(Payload::Gemini(response)), _) => self.on_gemini_response(*response, width),
            (Ok(Payload::Rdap(mut page)), _) => {
                if self.replace_nav
                    && let Some(old) = self.browser.as_ref().and_then(|g| g.doc.rdap.as_ref())
                    && old.url == page.url
                {
                    page.section = old.section;
                    page.view = old.view.clone();
                }
                self.status = format!("RDAP · {}", page.record.title);
                self.navigate_to(crate::rdap::render(page, width));
            }
            (Ok(Payload::Http(response)), _) => self.on_http_response(*response, width),
            (Ok(Payload::Download(mut download)), _) => {
                http::settle_aborted_navigation(
                    &mut download.response,
                    self.current_service_client().as_ref(),
                );
                if download.blocked(crate::js::Sandbox::NONE) {
                    self.status = String::from("Download blocked by document sandbox.");
                } else {
                    let referrer = self.http_referrer();
                    let offer =
                        crate::download::DownloadOffer::from_response(download.response, referrer);
                    self.status = format!("Cannot display {}.", offer.content_type);
                    self.file_dialog = Some(FileDialog { offer, selected: 0 });
                }
                self.notice = true;
                self.mode = Mode::Session;
                self.replace_nav = false;
                self.nav_from_post = false;
            }
            (Ok(Payload::Media(url)), _) => {
                // No document consumed these one-shot navigation flags.
                self.replace_nav = false;
                self.nav_from_post = false;
                self.launch_mpv(url.to_string());
            }
            (Ok(Payload::About(body)), Link::External(url)) => {
                self.status = url.clone();
                let doc = Self::about_doc(url, body, width);
                self.navigate_to(doc);
            }
            (Err(err), target) => {
                self.status = format!("{target} — {err}");
                self.notice = true;
            }
            _ => {}
        }
        // A deep-travel fetch that ended somewhere other than a document
        // (image viewer, mpv, bot wall, a gemini input prompt) is spent —
        // navigate_to consumed the flag if it ran; anything left is stale.
        self.pending_travel = None;
    }

    fn activate_file_action(&mut self, action: usize) {
        if action >= 2 {
            self.file_dialog = None;
            self.last_file_actions = [None; 3];
            self.status = String::from("File action cancelled.");
            self.notice = true;
            return;
        }
        let Some(dialog) = self.file_dialog.take() else {
            return;
        };
        self.last_file_actions = [None; 3];
        let open = action == 1;
        let destination = if open {
            crate::download::open_destination(&dialog.offer.suggested_filename)
        } else {
            crate::download::save_destination(&dialog.offer.suggested_filename)
        };
        let destination = match destination {
            Ok(path) => path,
            Err(error) => {
                self.status = format!("Download failed: {error}");
                self.notice = true;
                return;
            }
        };
        self.downloads_in_flight = self.downloads_in_flight.saturating_add(1);
        self.status = format!(
            "Downloading {} in background…",
            dialog.offer.suggested_filename
        );
        self.notice = true;
        let tx = self.download_tx.clone();
        tokio::spawn(async move {
            let result = crate::download::save(&dialog.offer, &destination).await;
            let _ = tx
                .send(DownloadMsg {
                    path: destination,
                    result,
                    open,
                })
                .await;
        });
    }

    fn on_download(&mut self, message: DownloadMsg) {
        self.downloads_in_flight = self.downloads_in_flight.saturating_sub(1);
        self.notice = true;
        match message.result {
            Ok(bytes) if message.open => match crate::download::open_external(&message.path) {
                Ok(()) => {
                    self.status = format!(
                        "Opened {} ({}).",
                        message.path.display(),
                        crate::download::human_bytes(bytes)
                    );
                }
                Err(error) => self.status = error,
            },
            Ok(bytes) => {
                self.status = format!(
                    "Saved {} ({}).",
                    message.path.display(),
                    crate::download::human_bytes(bytes)
                );
            }
            Err(error) => self.status = format!("Download failed: {error}"),
        }
    }

    /// Act on a gemini response by status class. 3x redirects were
    /// already followed inside the fetch task.
    fn on_gemini_response(&mut self, mut response: gemini::Response, width: usize) {
        self.status = response.status_text();
        self.notice = response.notice.is_some();
        if response.finished {
            self.fetch_rx = None;
            self.fetch_task = None;
        }
        if let Some(offer) = response.download.take() {
            self.status = format!(
                "Gemini file · {}{}",
                offer.summary(),
                response
                    .notice
                    .as_ref()
                    .map_or(String::new(), |note| format!(" · {note}"))
            );
            self.file_dialog = Some(FileDialog { offer, selected: 0 });
            self.mode = Mode::Session;
            self.replace_nav = false;
            return;
        }
        match response.status {
            20..=29 => {
                if response.media_type().is_ok_and(|media| media.is_image()) {
                    let notice = response.notice.clone();
                    self.open_image(Link::Gemini(response.url), response.body);
                    if let Some(notice) = notice {
                        self.status = notice;
                        self.notice = true;
                    }
                    return;
                }
                if let Some(g) = &self.browser
                    && g.doc.url == Link::Gemini(response.url.clone())
                    && (self.query_fetch_started || self.replace_nav)
                    && let Some(view) = &g.doc.gemini
                {
                    // Keep reading choices, never an earlier security page.
                    let security = response.view.security.take();
                    response.view = view.clone();
                    response.view.security = security;
                }
                let doc = response.document(width);
                self.on_streamed_document(doc, response.finished);
            }
            10..=19 => {
                self.clear_gemini_input();
                self.status = response.meta;
                self.search_target = Some(Link::Gemini(response.url));
                self.masked_input = response.status == 11;
                self.mode = Mode::Search;
                self.input.clear();
                self.cursor = 0;
                self.select_anchor = None;
            }
            _ => {
                self.navigate_to(response.document(width));
                self.notice = true;
            }
        }
    }

    /// Render an http response. Non-2xx pages still render when the
    /// server sent a usable body (error pages are content); the status
    /// code always lands in the status bar.
    fn on_http_response(&mut self, mut response: http::Response, width: usize) {
        if http::settle_no_content_navigation(&mut response, self.current_service_client().as_ref())
        {
            self.replace_nav = false;
            self.nav_from_post = false;
            self.pending_travel = None;
            self.status = format!("HTTP {} — keeping current page", response.status);
            return;
        }
        let declarative_refresh = response.declarative_refresh.take();
        self.declarative_refresh_canceled = false;
        let live = response.live.take();
        // A challenge response is still a normal HTML navigation. Its body
        // may contain the provider's browser challenge, an interactive
        // CAPTCHA, or the real page after the resident JS actor completes the
        // proof. Keep it in the ordinary rendering path so the browser gets a
        // chance to execute and display the challenge instead of declaring it
        // impossible before the page has run.
        let media = response
            .content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if response.body.is_empty() {
            http::settle_aborted_navigation(&mut response, self.current_service_client().as_ref());
            self.status = format!(
                "{}: HTTP {} (empty response)",
                response.url, response.status
            );
            self.notice = true;
            return;
        }
        // Images open the viewer. The sniff fallback covers servers
        // that serve pixels as octet-stream (or with no type at all).
        if (response.rendered.is_none() && media.starts_with("image/"))
            || (media == "application/octet-stream" && img::sniff(&response.body).is_some())
        {
            http::settle_aborted_navigation(&mut response, self.current_service_client().as_ref());
            self.open_image(Link::Http(response.url), response.body);
            return;
        }
        let font = self.picker.font_size();
        let mut doc = if let Some(rendered) = response.rendered.take() {
            crate::http::adapt_rendered_terminal(
                &response.url,
                &response.content_type,
                std::mem::take(&mut response.body),
                *rendered,
                crate::layout2::TerminalViewport::from_font_pixels(
                    width,
                    self.last_inner.1 as usize,
                    (font.width, font.height),
                ),
                &self.image_alpha,
            )
        } else {
            crate::http::parse_terminal(
                &response.url,
                &response.content_type,
                &response.body,
                width,
                self.last_inner.1 as usize,
                (font.width, font.height),
                &self.image_sizes,
            )
        };
        // The blob byte mirror rides the Doc (into history too) so the image
        // pipeline can decode this page's `<img src="blob:…">` at any time.
        doc.blobs = response.blobs.clone().map(crate::doc::BlobsHandle);
        doc.service_client = response.service_client.take();
        doc.referrer_policy = http::response_referrer_policy(&response);
        let eager_image_urls = doc.eager_image_urls.clone();
        let page = response.url.clone();
        // JS visibility: a clean run gets a quiet badge; script errors
        // get a count (the page still rendered — no notice).
        let js_note = match &response.js {
            Some(o) if !o.errors.is_empty() => format!(
                " · JS:{}!",
                o.errors
                    .iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len()
            ),
            Some(o) if o.modules_skipped > 0 => String::from(" · JS (modules skipped)"),
            Some(_) => String::from(" · JS"),
            None => String::new(),
        };
        let challenge_note = response
            .challenge
            .as_deref()
            .map(|label| format!(" · {label}"))
            .unwrap_or_default();
        self.status = if response.status == 200 {
            format!("{} — {media}{js_note}{challenge_note}", response.url)
        } else {
            format!(
                "{} — HTTP {} ({media}){js_note}{challenge_note}",
                response.url, response.status
            )
        };
        // A direct POST result's trail entry is exempt from doc eviction
        // (refetching would re-POST); navigate_to consumes this.
        if let Some(url) = GopherUrl::parse(response.url.as_str()) {
            doc.url = Link::Gopher(url);
        }
        self.nav_from_post = response.from_post;
        let crossed = response
            .timing
            .as_ref()
            .is_some_and(|t| t.navigation_cross_origin_redirect)
            || doc
                .service_client
                .as_ref()
                .is_some_and(|client| client.client().origin() != response.url.origin());
        self.commit_document(doc, crossed);
        self.page_images = response.images.take();
        // navigate_to dropped the previous living page; install this one.
        if let Some(live) = live {
            self.attach_service_live_page(live);
            self.page_js_errors = response
                .js
                .as_ref()
                .map(|o| o.errors.iter().cloned().collect())
                .unwrap_or_default();
        }
        // Landed on a URL carrying a `#fragment` (a followed cross-page anchor
        // link, or an address typed with one): scroll the named element to the
        // top, HTML's "scroll to the fragment". The shell doc's `anchor_rows` are
        // already built; a live page keeps this scroll across its later renders
        // (scroll is stable across `Updated`). Unknown fragment → stay at top.
        if let Some(frag) = response.url.fragment().filter(|f| !f.is_empty()) {
            self.scroll_to_fragment(frag);
        }
        // Kick off the parallel image pipeline; decoded images re-flow in.
        self.start_image_loads(page, eager_image_urls);
        self.start_visible_lazy_image_loads();
        if let Some(refresh) = declarative_refresh
            && let Some(deadline) = tokio::time::Instant::now().checked_add(refresh.delay)
        {
            self.declarative_refresh = Some((deadline, refresh.url));
        }
    }

    /// Follow a due HTML declarative refresh with replacement navigation.
    /// Any competing navigation clears the pending deadline first, preventing
    /// a retired document from navigating the new page later.
    fn follow_declarative_refresh(&mut self) {
        let Some((_, url)) = self.declarative_refresh.take() else {
            return;
        };
        self.replace_nav = true;
        self.navigate_from_page(url.as_str(), None);
    }

    /// The live page ends as the terminal leaves it: its Documents unload
    /// (HTML #unload-a-document-and-its-descendants).
    fn drop_live_page(&mut self) {
        self.end_live_page(true);
    }

    /// The live page ends at once, without its unload handlers: the user
    /// killed it, or its actor already ended.
    fn retire_live_page(&mut self) {
        self.end_live_page(false);
    }

    fn end_live_page(&mut self, unload: bool) {
        self.end_live_page_with_swap(unload, None);
    }
    fn end_live_page_with_swap(&mut self, unload: bool, swap: Option<Option<String>>) {
        self.range_adjustment = None;
        let events = self.page_rx.take();
        if let Some(page) = self.live_page.take() {
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) if unload => {
                    let drain = events.map(|mut events| {
                        runtime.spawn(async move { while events.recv().await.is_some() {} })
                    });
                    page.end_with(
                        swap.map_or(
                            crate::js::PageCmd::Unload,
                            crate::js::PageCmd::SwapAndUnload,
                        ),
                        &runtime,
                        drain,
                    );
                }
                _ => page.retire(),
            }
        }
        // Nothing awaits the ended page's questions.
        if let Some(prompt) = self.unload_prompt.take() {
            prompt.answer(true);
        }
        self.page_beforeunload = false;
        self.pending_leave = None;
        http::prune_idle_connections();
        self.last_scroll_sent = None;
        self.image_sizes_sent = None;
        self.viewport_sent = None;
        self.session_history_sent = None;
        self.page_history_updates = 0;
        self.hover_sent = None;
        self.hover_want = None;
        self.region_geom_sent.clear();
        self.picker_open_sent = None;
        self.region_scroll_sent.clear();
        self.region_live.clear();
        self.pending_decoded_urls.clear();
        self.live_regions_sent.clear();
        self.live_boundaries_sent.clear();
        self.page_busy = false;
        self.pending_live_submit = None;
        // Fullscreen API #unloading-document-cleanup-steps: a retired page
        // leaves fullscreen, so TRust's chrome returns.
        self.page_fullscreen = false;
        self.fullscreen_reply = None;
        // The prompts belonged to the retired page; nothing awaits them.
        self.file_picker = None;
        self.file_picker_static = None;
        self.input_picker = None;
        self.pending_file_pickers.clear();
        self.keyboard_drag = false;
    }

    /// Push the current browser scroll position to the live page when it moved
    /// since the last send. The engine updates `window.scrollY`, fires the
    /// `scroll` event, and re-runs IntersectionObserver, so a site's own
    /// infinite-scroll / lazy-load logic reacts to the threaded position. Called
    /// once per run-loop iteration (after input is coalesced) — a single
    /// chokepoint that catches every path that moves `scroll` (wheel, PageUp/Down,
    /// Home/End, Ctrl-F jumps, selection). Cheap and idle-safe: a no-op unless a
    /// live laid-out doc's first visible row actually changed. `y` is in CSS px:
    /// the terminal frontend maps `row * cell_height` before crossing into the
    /// live engine, whose element geometry is already native CSS pixels.
    fn sync_page_scroll(&mut self) {
        let viewport_rows = self.last_inner.1 as usize;
        let cell_h = f64::from(self.picker.font_size().height.max(1));
        let (row, y) = {
            let Some(g) = self.browser.as_ref() else {
                return;
            };
            // Only HTTP laid-out docs use the 2D row model + a live engine; gopher/
            // gemini keep the line model and never carry an engine.
            if !g.doc.laid_out() {
                return;
            }
            let row = g.scroll;
            if self.last_scroll_sent == Some(row) {
                return;
            }
            let total = g.doc.rows.len();
            let max_scroll = total.saturating_sub(viewport_rows);
            // AT the app's bottom row, request the full document height and let
            // the engine clamp to ITS exact bottom (`setScroll` clamps to
            // `scrollHeight − innerHeight`, as CSSOM View clamps any
            // over-large scrollTo) — robust to residual sub-row rounding
            // between the two layouts, and it lands the viewport where an
            // infinite-scroll sentinel sits. Everywhere else, the TRUE
            // position. This used to be a whole-viewport BAND ("within a
            // viewport of the bottom ⇒ tell the engine it's at the bottom"),
            // compensating for two coordinate lies since fixed — the
            // fetch-time innerHeight (PageCmd::Viewport now corrects it) and
            // decode-blind image geometry (PageCmd::ImageSizes now unifies
            // it). The band itself was a third lie: for the last two
            // viewports of the doc the engine believed the reader was at the
            // very bottom, so a virtualized feed (Mastodon) revealed the
            // bottom articles and UN-revealed the ones actually on screen —
            // the reader watched their posts collapse into placeholders.
            let y = if row >= max_scroll {
                total as f64 * cell_h
            } else {
                row as f64 * cell_h
            };
            (row, y)
        };
        let Some(handle) = self.live_page.as_ref() else {
            return;
        };
        if handle
            .try_send_user(crate::js::PageCmd::Scroll { x: 0.0, y })
            .is_ok()
        {
            self.last_scroll_sent = Some(row);
        }
        // On a full channel we leave `last_scroll_sent` stale: the next tick
        // retries with the latest position, so the final scroll is never lost.
    }

    /// Push the browser's true CSS-pixel content-area size to the live page when
    /// it changed since the last send (same discipline as `sync_page_scroll`:
    /// record only on a successful enqueue). The engine adopts it —
    /// `innerWidth`/`innerHeight`, the geometry measure viewport — and fires
    /// `resize` at the Window (CSSOM View §4.1). The fetch-time size the
    /// engine was created with belongs to whatever view was on screen when
    /// the fetch started (at startup: the session layout, taller than the
    /// browser view), so the first push after display corrects it.
    /// Fullscreen API #dom-element-requestfullscreen and #exit-fullscreen:
    /// answer the page once a frame in the requested presentation (chrome
    /// rows hidden, or shown again) was drawn and its viewport sent — on the
    /// same channel, so the page's fullscreenchange observes the new size.
    fn answer_fullscreen_request(&mut self) {
        let Some(request) = self.fullscreen_reply else {
            return;
        };
        let laid_out = self.browser.as_ref().is_some_and(|g| g.doc.laid_out());
        if self.chrome_hidden != self.page_fullscreen
            || (laid_out && self.viewport_sent != Some(self.last_inner))
        {
            return;
        }
        let Some(handle) = self.live_page.as_ref() else {
            self.fullscreen_reply = None;
            return;
        };
        if handle
            .cmds
            .try_send(crate::js::PageCmd::FullscreenResult { request, ok: true })
            .is_ok()
        {
            self.fullscreen_reply = None;
        }
    }

    /// Push the browser's session history (the current entry's index among
    /// the back and forward entries, their number, and how many of the
    /// page's history updates it applied) to the live page when it changed
    /// since the last send (`sync_page_scroll`'s send discipline). The page's
    /// `history.length` and `window.close()` read it (HTML
    /// #dom-history-length, #script-closable).
    fn sync_page_session_history(&mut self) {
        let Some(g) = self.browser.as_ref() else {
            return;
        };
        let state = (
            g.history.len(),
            g.history.len() + 1 + g.forward.len(),
            self.page_history_updates,
        );
        if self.session_history_sent == Some(state) {
            return;
        }
        let Some(handle) = self.live_page.as_ref() else {
            return;
        };
        let (index, length, applied) = state;
        if handle
            .cmds
            .try_send(crate::js::PageCmd::SessionHistory {
                index,
                length,
                applied,
            })
            .is_ok()
        {
            self.session_history_sent = Some(state);
        }
    }

    fn sync_page_viewport(&mut self) {
        {
            let Some(g) = self.browser.as_ref() else {
                return;
            };
            if !g.doc.laid_out() {
                return;
            }
        }
        let vp = self.last_inner;
        if vp.0 == 0 || vp.1 == 0 || self.viewport_sent == Some(vp) {
            return;
        }
        let Some(handle) = self.live_page.as_ref() else {
            return;
        };
        let font = self.picker.font_size();
        let viewport = crate::layout2::Viewport::new(
            f32::from(vp.0) * f32::from(font.width.max(1)),
            f32::from(vp.1) * f32::from(font.height.max(1)),
        );
        if handle
            .cmds
            .try_send(crate::js::PageCmd::Viewport(viewport))
            .is_ok()
        {
            self.viewport_sent = Some(vp);
        }
    }

    /// Push the decoded-image size map to the live page when it grew since the
    /// last send (`sync_page_scroll`'s send discipline: record only on a
    /// successful enqueue, so a full channel retries next tick). The actor
    /// merges it into the geometry pass's `ImageSizes`, making the boxes page
    /// JS measures match the rendered page — one layout truth for both
    /// coordinate systems. Sizes only accrue while a page is displayed, so the
    /// map LENGTH is the change signal.
    fn sync_page_image_sizes(&mut self) {
        let Some(handle) = self.live_page.as_ref() else {
            return;
        };
        let n = self.image_sizes.len();
        if self.image_sizes_sent == Some(n) {
            return;
        }
        if n == 0 {
            // Nothing to push; just mark the empty map as current.
            self.image_sizes_sent = Some(0);
            return;
        }
        let sizes: Vec<(String, (u32, u32))> = self
            .image_sizes
            .iter()
            .map(|(u, &d)| (u.clone(), d))
            .collect();
        if handle
            .cmds
            .try_send(crate::js::PageCmd::ImageSizes(sizes))
            .is_ok()
        {
            self.image_sizes_sent = Some(n);
        }
    }

    /// The viewport-relative CSS-pixel center of a screen cell. This is the
    /// terminal input adapter's cell→CSS mapping for the `clientX`/`clientY`
    /// carried by hover dispatch; live layout geometry itself is never cells.
    fn viewport_px_of(&self, col: u16, row: u16) -> (f64, f64) {
        let f = self.picker.font_size();
        let x = (f64::from(col.saturating_sub(self.last_content_area.x)) + 0.5)
            * f64::from(f.width.max(1));
        let y = (f64::from(row.saturating_sub(self.last_content_area.y)) + 0.5)
            * f64::from(f.height.max(1));
        (x, y)
    }

    /// The live actor node an item resolves to for hover: the parse-time
    /// `Doc.hover_ids` map (nearest `data-trust-hover` / `x-trust-js` marker
    /// — deepest wins structurally), with the item's own `JsClick` link as a
    /// fallback. Shared by the pointer hit-test and the keyboard-selection
    /// hover path.
    fn hover_resolve(g: &BrowserView, item: &crate::layout2::Item) -> Option<usize> {
        if let Some(&actor) = g.doc.hover_ids.get(&item.node) {
            return Some(actor);
        }
        match &item.link {
            Some(crate::doc::Link::JsClick { node, .. }) => Some(*node),
            _ => None,
        }
    }

    /// Everything under the pointer at screen `(col, row)` — see `PointerHit`.
    /// The pinned fixed layer draws on top, so it resolves first (an
    /// interactive fixed hit takes BOTH the selection and the hover; a rail
    /// miss falls through to the doc, matching the old two-scan behavior).
    /// The doc walk goes newest-row-first over the viewport rows reaching the
    /// cursor cell, each row's `visual_columns` computed ONCE; within the
    /// walk the first covering interactive item becomes the selection and the
    /// first covering item that resolves to an actor becomes the hover —
    /// identical results to the two independent scans this replaced, at half
    /// the work per mouse-move event.
    fn pointer_hit(&self, col: u16, row: u16) -> PointerHit {
        let mut hit = PointerHit::default();
        let Some(g) = self.browser.as_ref() else {
            return hit;
        };
        // Native playback buttons have the same priority as their overlay
        // paint pass, including over unrelated authored fixed/top-layer boxes.
        if self.mouse_in_content_area(col, row) {
            let x = col - self.last_content_area.x;
            let y = row - self.last_content_area.y;
            for (fi, fixed) in g.doc.fixed.iter().enumerate().rev() {
                if y < fixed.row || x < fixed.col {
                    continue;
                }
                let r = usize::from(y - fixed.row);
                if let Some(frow) = fixed.rows.get(r) {
                    for (i, start, width, _) in crate::layout2::media_control_columns(frow, &[], r)
                    {
                        if x - fixed.col >= start && x - fixed.col < start.saturating_add(width) {
                            hit.fixed = Some((fi, r, i));
                            return hit;
                        }
                    }
                }
            }
            let r = g.scroll + usize::from(y);
            if r < g.doc.rows.len() {
                let effective = crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r);
                for (i, start, width, _) in
                    crate::layout2::media_control_columns(&effective, &g.doc.carousels, r)
                {
                    if x >= start && x < start.saturating_add(width) {
                        hit.item = Some((r, i));
                        return hit;
                    }
                }
            }
        }
        if let Some((fi, r, i)) = self.fixed_hit_test(col, row, false) {
            hit.hover = Self::hover_resolve(g, &g.doc.fixed[fi].rows[r].items[i]);
            hit.fixed = Some((fi, r, i));
            return hit;
        }
        if !self.mouse_in_content_area(col, row) || !g.doc.laid_out() {
            self.under_document_hit(col, row, &mut hit);
            return hit;
        }
        let local_row = row.saturating_sub(self.last_content_area.y) as usize;
        let doc_row = g.scroll + local_row;
        if doc_row >= g.doc.rows.len() {
            self.under_document_hit(col, row, &mut hit);
            return hit;
        }
        let local_col = col.saturating_sub(self.last_content_area.x);
        // A terminal cannot execute the page's inline media playback. When a
        // custom player paints a JS play button over a `<video>`, the video's
        // standards-permitted external-player representation owns activation
        // throughout its generated box; otherwise the visually obvious click
        // merely runs a playback script that can never succeed here.
        let mut media_surface: Option<(usize, usize, usize)> = None;
        for r in (0..=doc_row).rev() {
            if r >= g.doc.rows.len() {
                continue;
            }
            let row_offset = doc_row - r;
            let effective = crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r);
            for surface in &effective.hits {
                if row_offset >= usize::from(surface.height.max(1)) {
                    continue;
                }
                let Some((start, width)) =
                    crate::layout2::hit_columns(&effective, &g.doc.carousels, r, surface)
                else {
                    continue;
                };
                let end = start.saturating_add(width);
                if local_col >= start
                    && local_col < end
                    && matches!(
                        effective.items[surface.item].link,
                        Some(crate::doc::Link::Media(_))
                    )
                    && media_surface.is_none_or(|(_, _, order)| surface.order > order)
                {
                    media_surface = Some((r, surface.item, surface.order));
                }
            }
        }
        if let Some((r, i, _)) = media_surface {
            hit.item = Some((r, i));
            return hit;
        }
        // Whether any document box paints this cell. An under-document fixed
        // layer is composited beneath every document row, so it can be the
        // topmost target only where the document left the cell empty.
        let mut covered = false;
        'rows: for r in (g.scroll..=doc_row).rev() {
            if r >= g.doc.rows.len() {
                continue;
            }
            let row_offset = doc_row.saturating_sub(r);
            // The effective row merges any scroll-region buffer window over
            // the reserved band, so the hit lands on region content; the
            // visual columns are the SAME on-screen placement the renderer
            // draws (carousel clip + gap-fill + overlap-append).
            let row = crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r);
            for (i, start, vis_w, _cut) in crate::layout2::visual_columns(&row, &g.doc.carousels, r)
            {
                let item = &row.items[i];
                let end = start.saturating_add(vis_w);
                let covers = row_offset < item.height.max(1) as usize
                    && local_col >= start
                    && local_col < end;
                if !covers {
                    continue;
                }
                covered |= item.occupies_cells();
                if hit.item.is_none() && item.is_interactive() {
                    hit.item = Some((r, i));
                }
                if hit.hover.is_none()
                    && let Some(actor) = Self::hover_resolve(g, item)
                {
                    hit.hover = Some(actor);
                }
                if hit.item.is_some() && hit.hover.is_some() {
                    break 'rows;
                }
            }
        }
        // A standards hit-test also considers generated boxes that paint no
        // terminal cells. Keep the established visible-item path above as the
        // compatibility-first fast path, then consult the paint-ordered link
        // surfaces only when no ordinary interactive item covered the point.
        if hit.item.is_none() {
            let mut best: Option<(usize, usize, usize)> = None;
            for r in (0..=doc_row).rev() {
                if r >= g.doc.rows.len() {
                    continue;
                }
                let row_offset = doc_row - r;
                let effective = crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r);
                for surface in &effective.hits {
                    if row_offset >= usize::from(surface.height.max(1)) {
                        continue;
                    }
                    let Some((start, width)) =
                        crate::layout2::hit_columns(&effective, &g.doc.carousels, r, surface)
                    else {
                        continue;
                    };
                    let end = start.saturating_add(width);
                    if local_col < start || local_col >= end {
                        continue;
                    }
                    if best.is_none_or(|(_, _, order)| surface.order > order) {
                        best = Some((r, surface.item, surface.order));
                    }
                }
            }
            if let Some((r, i, _)) = best {
                hit.item = Some((r, i));
                if hit.hover.is_none() {
                    let effective = crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r);
                    if let Some(item) = effective.items.get(i) {
                        hit.hover = Self::hover_resolve(g, item);
                    }
                }
            }
        }
        if hit.item.is_none() && !covered {
            self.under_document_hit(col, row, &mut hit);
        }
        hit
    }

    /// CSSOM View `elementsFromPoint` visits boxes "in paint order, starting
    /// with the topmost box". A fixed box whose CSS 2.1 Appendix E step-8
    /// position precedes later z-index:auto/0 positioned content is composited
    /// beneath every document row (`FixedItem::under_document`). It is not
    /// inert: wherever no document box covers the cell, it is the topmost box
    /// there — Mastodon's side rails sit beside its positioned center column.
    fn under_document_hit(&self, col: u16, row: u16, hit: &mut PointerHit) {
        let Some(g) = self.browser.as_ref() else {
            return;
        };
        if let Some((fi, r, i)) = self.fixed_hit_test(col, row, true) {
            hit.hover = Self::hover_resolve(g, &g.doc.fixed[fi].rows[r].items[i]).or(hit.hover);
            hit.fixed = Some((fi, r, i));
        }
    }

    /// Record a pointer-target change for the live page. The run loop arms the
    /// `HOVER_DWELL` one-shot when `hover_want` differs from what was sent;
    /// `commit_page_hover` dispatches once the pointer rests. A no-change
    /// request is free (the diff is the load-bearing throttle), and a clear
    /// (`None`) is only worth recording after a `Some` was sent.
    fn request_page_hover(&mut self, target: Option<usize>, x: f64, y: f64) {
        if self.live_page.is_none() {
            return;
        }
        let current = self.hover_want.map_or(self.hover_sent, |(t, _, _)| t);
        if current == target {
            return;
        }
        self.hover_want = Some((target, x, y));
    }

    /// The dwell elapsed: send the pending hover target to the live page.
    /// Mirrors `sync_page_scroll`'s send discipline — only record `hover_sent`
    /// on a successful enqueue; on a full channel the want stays pending and
    /// the run loop re-arms, so the final rest target is never lost.
    fn commit_page_hover(&mut self) {
        let Some((target, x, y)) = self.hover_want else {
            return;
        };
        if target == self.hover_sent {
            self.hover_want = None;
            return;
        }
        let Some(handle) = self.live_page.as_ref() else {
            self.hover_want = None;
            return;
        };
        if handle.send_hover(target, x, y) {
            self.hover_sent = target;
            self.hover_want = None;
        }
    }

    /// Feed the keyboard selection into the hover pipeline: the selection IS
    /// the terminal's pointer (her call), so arrowing onto an element hovers
    /// it — Steam's preview pane switches from the keyboard. Resolves the
    /// selected item (fixed layer first, mirroring the draw order) to its
    /// actor node + on-screen cell center.
    fn sync_page_hover_selection(&mut self) {
        if self.live_page.is_none() {
            return;
        }
        let Some(g) = self.browser.as_ref() else {
            return;
        };
        let resolve = |item: &crate::layout2::Item| Self::hover_resolve(g, item);
        let (target, cell) = if let Some((fi, r, i)) = g.sel_fixed {
            let f = &g.doc.fixed[fi];
            let item = &f.rows[r].items[i];
            let col = self.last_content_area.x as usize
                + f.col as usize
                + item.col as usize
                + item.width.max(1) as usize / 2;
            let row = self.last_content_area.y as usize + f.row as usize + r;
            (resolve(item), (col as u16, row as u16))
        } else if let Some((r, i)) = g.sel_item {
            if r < g.scroll || r >= g.scroll + self.last_inner.1 as usize {
                return; // selection is off-screen; no pointer position to report
            }
            let row = crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r);
            let Some(item) = row.items.get(i) else {
                return;
            };
            let col = self.last_content_area.x as usize
                + item.col as usize
                + item.width.max(1) as usize / 2;
            let srow = self.last_content_area.y as usize + (r - g.scroll);
            (resolve(item), (col as u16, srow as u16))
        } else {
            return; // no selection → leave the hover state alone
        };
        let (x, y) = self.viewport_px_of(cell.0, cell.1);
        self.request_page_hover(target, x, y);
    }

    /// Push each inner-scroll region's app-measured box geometry (CSSOM View, px)
    /// to the live page, so the element's `scrollHeight`/`scrollWidth`/
    /// `clientHeight`/`clientWidth` getters read TRUE values — required for the
    /// conditional pin idiom (`if scrollTop + clientHeight >= scrollHeight`). The
    /// app is the only party that lays the region out (clips it to its definite
    /// height + retains the full buffer), so it owns the geometry; the actor's
    /// in-process measure pass flows region content inline and can't distinguish
    /// the clip box from the content extent. Diffed per node (quantized to ints)
    /// so a `RegionGeom` command goes out only when a box changed. Mirrors
    /// `sync_page_scroll`: only mark a node sent on a successful enqueue.
    fn sync_region_state(&mut self) {
        if self.live_page.is_none() {
            return;
        }
        let cell_w = f64::from(self.picker.font_size().width.max(1));
        let cell_h = f64::from(self.picker.font_size().height.max(1));
        let measured: Vec<(usize, f64, f64)> = {
            let Some(g) = self.browser.as_ref() else {
                return;
            };
            // `scroll_clips` covers EVERY definite-height scroll-y box — the
            // overflowing regions AND the ones whose content currently fits (no
            // region) — so the page's `clientHeight` is right from the first
            // message, before content overflows. The CLIP box only: clientHeight =
            // the band, clientWidth = the scrollport (no horizontal inner scroll).
            // scrollHeight is NOT pushed — the actor reads it fresh from `__dom_rect`.
            g.doc
                .scroll_clips
                .iter()
                .map(|&(node, h_rows, w_cells)| {
                    (
                        node,
                        f64::from(h_rows) * cell_h,
                        f64::from(w_cells) * cell_w,
                    )
                })
                .collect()
        };
        // Drop entries for regions that vanished, so a re-appearing node re-sends.
        self.region_geom_sent
            .retain(|node, _| measured.iter().any(|&(n, ..)| n == *node));
        let mut to_send: Vec<(usize, f64, f64)> = Vec::new();
        let mut keys: Vec<(usize, (i64, i64))> = Vec::new();
        for &(node, ch, cw) in &measured {
            let key = (ch as i64, cw as i64);
            if self.region_geom_sent.get(&node) != Some(&key) {
                to_send.push((node, ch, cw));
                keys.push((node, key));
            }
        }
        if to_send.is_empty() {
            return;
        }
        if let Some(handle) = self.live_page.as_ref()
            && handle
                .cmds
                .try_send(crate::js::PageCmd::RegionGeom { items: to_send })
                .is_ok()
        {
            for (node, key) in keys {
                self.region_geom_sent.insert(node, key);
            }
        }
    }

    /// HTML #selector-open: tell the page actor which select's drop-down box
    /// (`select_menu`) is shown, so `:open` matches it while it is. Diffed.
    fn sync_picker_state(&mut self) {
        let Some(handle) = self.live_page.as_ref() else {
            self.picker_open_sent = None;
            return;
        };
        let open = self
            .input_picker
            .as_ref()
            .and_then(|p| match p.target() {
                crate::input_picker::Target::Live(node) => Some(node),
                _ => None,
            })
            .or_else(|| {
                self.select_menu.as_ref().and_then(|menu| {
                    self.browser
                        .as_ref()?
                        .doc
                        .forms
                        .get(menu.form)?
                        .fields
                        .get(menu.field)?
                        .live_node
                })
            });
        if open == self.picker_open_sent {
            return;
        }
        let mut sent = true;
        for (node, open) in [(self.picker_open_sent, false), (open, true)] {
            if let Some(node) = node {
                sent &= handle
                    .cmds
                    .try_send(crate::js::PageCmd::PickerOpen { node, open })
                    .is_ok();
            }
        }
        if sent {
            self.picker_open_sent = open;
        }
    }

    /// Tell the page actor which scroll boxes are CURRENTLY clipped regions (the
    /// live nodes of `Doc.regions`), so it patches a mutation ONLY when confined
    /// to a real region (incremental-layout contract §4b). A box whose content
    /// fits (no `Region`) is NOT included, so a mutation inside it takes the full
    /// path — never a failed patch + resync. Re-sent only when the set changes.
    fn sync_live_regions(&mut self) {
        if self.live_page.is_none() {
            return;
        }
        let current: std::collections::HashSet<usize> = self
            .browser
            .as_ref()
            .map(|g| g.doc.regions.iter().filter_map(|r| r.live_node).collect())
            .unwrap_or_default();
        if current == self.live_regions_sent {
            return;
        }
        if let Some(handle) = self.live_page.as_ref()
            && handle
                .cmds
                .try_send(crate::js::PageCmd::LiveRegions(
                    current.iter().copied().collect(),
                ))
                .is_ok()
        {
            self.live_regions_sent = current;
        }
    }

    /// Tell the page actor which inline IFC boundaries the app has cached as
    /// splice-able boxes (the `Doc.boundaries` node set), so it proposes a
    /// general inline `Patched` ONLY when the box is in this set
    /// (incremental-layout contract §14). A boundary the app hasn't cached (it
    /// overlapped a region/carousel, or hasn't been captured yet) takes the full
    /// path — never a failed patch + resync. Re-sent only when the set changes.
    fn sync_live_boundaries(&mut self) {
        if self.live_page.is_none() {
            return;
        }
        let current: std::collections::HashSet<usize> = self
            .browser
            .as_ref()
            .map(|g| g.doc.boundaries.iter().map(|b| b.node).collect())
            .unwrap_or_default();
        if current == self.live_boundaries_sent {
            return;
        }
        if let Some(handle) = self.live_page.as_ref()
            && handle
                .cmds
                .try_send(crate::js::PageCmd::LiveBoundaries(
                    current.iter().copied().collect(),
                ))
                .is_ok()
        {
            self.live_boundaries_sent = current;
        }
    }

    /// Write an inner-scroll region's new `scrollTop` (rows → px) BACK into the
    /// live element (CSSOM View — the region→page write-back) so the page's
    /// `scroll` handler fires and a conditional pin-to-bottom learns the user
    /// scrolled up. A static region (`live_node == None`, no engine) needs no
    /// write-back — the app's own offset persistence carries it. Deduped per node
    /// so an unchanged offset (a boundary scroll) isn't re-sent.
    fn region_writeback(&mut self, node: Option<usize>, voffset: usize) {
        let Some(node) = node else { return };
        if self.region_scroll_sent.get(&node) == Some(&voffset) {
            return;
        }
        let cell_h = f64::from(self.picker.font_size().height.max(1));
        let top = voffset as f64 * cell_h;
        if let Some(handle) = self.live_page.as_ref()
            && handle
                .try_send_user(crate::js::PageCmd::SetScroll {
                    node,
                    top,
                    left: 0.0,
                })
                .is_ok()
        {
            self.region_scroll_sent.insert(node, voffset);
        }
    }

    /// Apply a page-initiated inner-scroll write (`PageEvt::Scrolled`) to the
    /// matching retained vertical region and/or horizontal carousel. CSS pixels
    /// quantize to terminal rows/columns exactly here, then clamp to the
    /// scrolling area — a cheap re-blit with no re-parse.
    fn apply_inner_scroll(&mut self, node: usize, top: f64, left: f64) {
        let cell_h = f64::from(self.picker.font_size().height.max(1));
        let cell_w = f64::from(self.picker.font_size().width.max(1));
        let rows = (top / cell_h).round().max(0.0) as usize;
        let cols = (left / cell_w).round().max(0.0) as u16;
        let Some(g) = self.browser.as_mut() else {
            return;
        };

        fn apply(
            carousels: &mut [crate::layout2::Carousel],
            regions: &mut [crate::layout2::Region],
            node: usize,
            rows: usize,
            cols: u16,
            region_offset: &mut Option<usize>,
        ) {
            for carousel in carousels {
                if carousel.live_node == Some(node) {
                    carousel.offset = cols.min(carousel.max_offset());
                }
            }
            for region in regions {
                if region.live_node == Some(node) {
                    region.voffset = rows.min(region.max_voffset());
                    region.voffset_from_page = true;
                    *region_offset = Some(region.voffset);
                }
                apply(
                    &mut region.carousels,
                    &mut region.regions,
                    node,
                    rows,
                    cols,
                    region_offset,
                );
            }
        }
        let mut region_offset = None;
        apply(
            &mut g.doc.carousels,
            &mut g.doc.regions,
            node,
            rows,
            cols,
            &mut region_offset,
        );
        // Keep the write-back dedup in sync so a wheel right after a page pin
        // still re-sends (the page owns this value now).
        if let Some(offset) = region_offset {
            self.region_scroll_sent.insert(node, offset);
        }
    }

    /// Esc in the browser: stop any in-flight load and kill the page's JS
    /// engine, leaving whatever has rendered frozen on screen. It never
    /// closes the browser or drops to the telnet terminal; when nothing is
    /// loading and no engine is alive it's a no-op — you stay on the page.
    /// (A backend run already executing on a worker thread finishes its current
    /// budget window in the background — there's no mid-run cancel into the
    /// engine — but the UI stops waiting at once and the resident page actor
    /// is dropped, which ends it.)
    fn stop_loading(&mut self) {
        let was_active = self.fetch_rx.is_some()
            || !self.imgs_in_flight.is_empty()
            || self.live_page.is_some()
            || self.page_busy;
        self.retire_fetch("Incomplete reply: stopped");
        self.declarative_refresh = None;
        self.declarative_refresh_canceled = true;
        self.pending_travel = None;
        self.abort_image_loads();
        self.retire_live_page();
        if was_active {
            self.notice = true;
            self.status = String::from("Stopped — load cancelled, page scripts killed.");
        }
    }

    /// The user agent's "stop loading" (HTML #nav-stop), which is also the
    /// alternative processing of an unconsumed close request (HTML
    /// #close-requests): cancel the navigation and the subresource fetches in
    /// flight, but keep the live page and its scripts. Aborted images are
    /// remembered as failed so the next live render does not refetch them.
    /// Returns whether anything was loading.
    fn stop_loading_keep_page(&mut self) -> bool {
        let was_active = self.fetch_rx.is_some()
            || !self.imgs_in_flight.is_empty()
            || self.declarative_refresh.is_some();
        self.retire_fetch("Incomplete reply: stopped");
        self.declarative_refresh = None;
        self.declarative_refresh_canceled = true;
        self.pending_travel = None;
        let aborted: Vec<String> = self.imgs_in_flight.iter().cloned().collect();
        self.abort_image_loads();
        self.failed_images.extend(aborted);
        let page_fetches = self
            .live_page
            .as_ref()
            .is_some_and(crate::js::PageHandle::stop_loading);
        let stopped = was_active || page_fetches;
        if stopped {
            self.notice = true;
            self.status = String::from("Stopped loading.");
        }
        stopped
    }

    /// Enter on a `Link::JsClick`: send the click to the living page.
    fn dispatch_click(&mut self, node: usize, may_navigate: bool) {
        let Some(handle) = &self.live_page else {
            // The page's engine is gone — it froze (navigated away) or died
            // during load (e.g. a runaway script tripped the iteration
            // limit). Progressive-enhancement fallback: if this clickable is
            // an anchor with a real href, just navigate it, the way a browser
            // falls back to the `<a href>` when JS isn't available. Pure
            // JS-only controls (no href) genuinely need a reload.
            if let Some(url) = self.selected_web_url() {
                self.navigate_from_page(&url, None);
            } else {
                self.status = String::from("This page's scripts are no longer running (reload?).");
                self.notice = true;
            }
            return;
        };
        let queued = if may_navigate {
            handle.try_send_navigation_click(node)
        } else {
            handle.try_send_user(crate::js::PageCmd::Click(node))
        };
        match queued {
            Ok(()) => {
                self.page_busy = true;
                self.status = String::from("· click dispatched to page script");
            }
            Err(_) => {
                self.status = String::from("Page script is busy; try again.");
                self.notice = true;
            }
        }
    }

    fn dispatch_live_form_set(
        &mut self,
        node: usize,
        value: String,
        checked: Option<bool>,
        status: String,
    ) -> bool {
        let Some(handle) = &self.live_page else {
            return false;
        };
        match handle.try_send_user(crate::js::PageCmd::SetValue {
            node,
            value,
            checked,
            commit: true,
        }) {
            Ok(()) => {
                self.page_busy = true;
                self.status = status;
                true
            }
            Err(_) => {
                self.status = String::from("Page script is busy; try again.");
                self.notice = true;
                true
            }
        }
    }

    fn dispatch_live_submit(
        &mut self,
        form_index: usize,
        field_index: usize,
        form_node: usize,
        submitter_node: Option<usize>,
    ) -> bool {
        let Some(handle) = &self.live_page else {
            return false;
        };
        match handle.try_send_user(crate::js::PageCmd::Submit {
            form: form_node,
            submitter: submitter_node,
        }) {
            Ok(()) => {
                self.page_busy = true;
                self.pending_live_submit = Some((form_index, field_index));
                self.status = String::from("· submit dispatched to page script");
                true
            }
            Err(_) => {
                self.status = String::from("Page script is busy; try again.");
                self.notice = true;
                true
            }
        }
    }

    /// A living page spoke. Updates are COALESCED: when several renders
    /// queued up, only the newest typed layout is adapted and drawn.
    fn write_page_clipboard(&self, request: u64, text: Option<&str>) {
        // The terminal's OSC 52 clipboard supports plain text.
        use std::io::Write as _;
        let ok = text.is_some_and(|text| {
            let mut out = std::io::stdout();
            out.write_all(osc52_copy(text).as_bytes())
                .and_then(|()| out.flush())
                .is_ok()
        });
        if let Some(page) = &self.live_page {
            let _ = page.try_send_user(crate::js::PageCmd::ClipboardResult { request, ok });
        }
    }

    fn on_page_evt(&mut self, evt: crate::js::PageEvt) {
        let _t_evt = std::time::Instant::now();
        let r = self.on_page_evt_inner(evt);
        if *DIAG_FRAME {
            PAGE_WORK.with(|w| {
                let (us, n, full, drains) = w.get();
                w.set((
                    us + _t_evt.elapsed().as_micros() as u64,
                    n + 1,
                    full + r.0 as u64,
                    drains + r.1 as u64,
                ));
            });
        }
    }

    /// (did a full replace_live_doc, events drained this call) — for the frame
    /// diagnostic.
    fn on_page_evt_inner(&mut self, evt: crate::js::PageEvt) -> (bool, u32) {
        use crate::js::PageEvt;
        // What the page reports about itself in passing (its title, sound,
        // edits, listeners) answers no request: the page is still busy with
        // what it was asked until another event arrives.
        let informational = |event: &PageEvt| {
            matches!(
                event,
                PageEvt::Title(_)
                    | PageEvt::Audible(_)
                    | PageEvt::UserEdits(_)
                    | PageEvt::BeforeUnloadListeners(_)
                    | PageEvt::DeclarativeRefresh { .. }
            )
        };
        let mut answered = false;
        let mut latest_update: Option<(
            Option<crate::http::RenderedPage>,
            String,
            crate::js::Outcome,
        )> = None;
        let mut trouble: Vec<String> = Vec::new();
        let mut referrer_policy = None;
        let mut navigate: Option<(String, bool, bool, Option<Box<http::NavigationInitiator>>)> =
            None;
        // History API URL writes are same-document updates, not fetch
        // navigations. Preserve their task order while coalescing renders.
        let mut history_updates = Vec::new();
        let mut history_traversals = Vec::new();
        // A same-document fragment scroll the page requested; applied AFTER the
        // render below so it targets the freshly-rendered doc's `anchor_rows`.
        // Newest wins.
        let mut scroll_fragment: Option<String> = None;
        let mut viewport_scroll = None;
        let mut submit_default = false;
        // A page-triggered native submit carries its form and optional
        // submitter arena nodes (requestSubmit() has no submitter when called
        // without an argument).
        let mut submit_nodes: Option<(usize, Option<usize>, Option<crate::js::FormSubmission>)> =
            None;
        // Page-initiated inner-scroll writes (CSSOM View) without a DOM mutation:
        // applied AFTER any content update so they land on the new scrolling
        // boxes. Values are `(actor, scrollTop, scrollLeft)` in CSS pixels.
        let mut scrolled: Vec<(usize, f64, f64)> = Vec::new();
        // HTML #close-requests "alternative processing" for a close request
        // nothing on the page consumed.
        let mut close_request_unconsumed = false;
        // The page's answer to the user's navigation (`PageCmd::CheckUnload`),
        // run once the batch is applied.
        let mut unload_checked: Option<(u64, bool)> = None;
        let mut pending = Some(evt);
        let mut drains = 0u32;
        loop {
            drains += 1;
            answered |= pending.as_ref().is_some_and(|event| !informational(event));
            match pending {
                Some(PageEvt::Updated { html, mut outcome } | PageEvt::Static { html, mut outcome }) => {
                    tally_evt(0);
                    referrer_policy = outcome.referrer_policy.or(referrer_policy);
                    let rendered = outcome.rendered.take().map(|rendered| *rendered);
                    latest_update = Some((rendered, html, outcome));
                }
                Some(PageEvt::Patched {
                    patches: ps,
                    mut outcome,
                }) => {
                    tally_evt(1);
                    let _ = ps;
                    referrer_policy = outcome.referrer_policy.or(referrer_policy);
                    let rendered = outcome.rendered.take().map(|rendered| *rendered);
                    latest_update = Some((rendered, String::new(), outcome));
                }
                Some(PageEvt::Trouble(errors)) => trouble.extend(errors),
                Some(PageEvt::DeclarativeRefresh { due, url }) => {
                    if !self.declarative_refresh_canceled {
                        self.declarative_refresh = Some((tokio::time::Instant::from_std(due), url));
                    }
                }
                Some(PageEvt::Settled) => tally_evt(3),
                Some(
                    PageEvt::KeyDefault { .. }
                    | PageEvt::FormValueApplied { .. }
                    | PageEvt::Focused { .. }
                    | PageEvt::EditableState(_)
                    // The terminal shows one page and has no tab chrome.
                    | PageEvt::Title(_)
                    | PageEvt::Audible(_)
                    | PageEvt::UserEdits(_)
                    // Its pages never request a new top-level traversable:
                    // their environment has none to offer
                    // (`TraversableState::new_traversables`), so they choose
                    // the current navigable instead (HTML
                    // #the-rules-for-choosing-a-navigable).
                    | PageEvt::OpenTraversable(_)
                    | PageEvt::OpenAuxiliary(_)
                    // Its one traversable is the browser itself, which a page
                    // neither closes nor needs to bring to the front.
                    | PageEvt::CloseTraversable
                    | PageEvt::FocusTraversable,
                ) => {}
                Some(PageEvt::BeforeUnloadListeners(listening)) => {
                    self.page_beforeunload = listening;
                }
                Some(PageEvt::UnloadPrompt(prompt)) => self.show_unload_prompt(prompt),
                Some(PageEvt::UnloadChecked { request, proceed }) => {
                    unload_checked = Some((request, proceed));
                }
                Some(PageEvt::Scrolled { node, top, left }) => {
                    tally_evt(2);
                    scrolled.push((node, top, left));
                }
                Some(PageEvt::SubmitDefault) => submit_default = true,
                Some(PageEvt::SubmitForm {
                    form,
                    submitter,
                    submission,
                }) => {
                    submit_nodes = Some((form, submitter, submission));
                }
                Some(PageEvt::Navigate(url, initiator)) => {
                    navigate = Some((url, false, false, initiator));
                }
                Some(PageEvt::Replace(url, initiator)) => {
                    navigate = Some((url, true, false, initiator));
                }
                Some(PageEvt::Reload(url)) => navigate = Some((url, true, true, None)),
                Some(PageEvt::HistoryTraverse { delta }) => history_traversals.push(delta),
                Some(PageEvt::HistoryUpdate { url, replace }) => {
                    history_updates.push(crate::history::Change::Update { url, replace });
                }
                Some(PageEvt::HistoryMetadata(metadata))=>{
                    history_updates.push(crate::history::Change::Metadata{metadata});
                }
                Some(PageEvt::HistoryMove {delta}) => {
                    history_updates.push(crate::history::Change::Move {delta});
                }
                Some(PageEvt::HistoryPrune(prune)) => {
                    history_updates.push(crate::history::Change::Prune { prune });
                }
                Some(PageEvt::ScrollToFragment(frag)) => scroll_fragment = Some(frag),
                Some(PageEvt::ViewportScrolled { x: _, y }) => viewport_scroll = Some(y),
                // The desktop consumes this acknowledgement to order wheel defaults.
                Some(PageEvt::WheelDefaultSettled) => {}
                Some(PageEvt::ClipboardWrite { request, text }) =>
                    self.write_page_clipboard(request, Some(&text)),
                Some(PageEvt::ClipboardWriteFormats { request, contents }) =>
                    self.write_page_clipboard(request, contents.text.as_deref()),
                Some(PageEvt::CloseRequestHandled { consumed }) => {
                    close_request_unconsumed |= !consumed;
                }
                Some(PageEvt::DragFeedback(feedback)) => {
                    if let Some(feedback) = feedback {
                        let effect = match feedback.operation {
                            crate::js::DragOperation::None => "No drop",
                            crate::js::DragOperation::Copy => "Copy",
                            crate::js::DragOperation::Move => "Move",
                            crate::js::DragOperation::Link => "Link",
                        };
                        self.status = format!("{effect} · arrows choose target · Enter drops · Esc cancels");
                    } else {
                        self.keyboard_drag = false;
                        self.status.clear();
                    }
                }
                // The terminal has no page text selection or context menu of
                // its own; it never asks the page for either.
                Some(PageEvt::ContextMenu { .. } | PageEvt::Selection(_)) => {}
                // Fullscreen API: the terminal is the top-level viewport. The
                // page fills it with TRust's chrome rows hidden; the request
                // is answered after the page learns the new viewport.
                Some(PageEvt::FullscreenRequest { request }) => {
                    self.page_fullscreen = true;
                    if let Some(previous) = self.fullscreen_reply.replace(request)
                        && let Some(page) = &self.live_page
                    {
                        let _ = page.try_send_user(crate::js::PageCmd::FullscreenResult {
                            request: previous,
                            ok: true,
                        });
                    }
                }
                Some(PageEvt::FullscreenExit { request }) => {
                    self.page_fullscreen = false;
                    if let Some(previous) = self.fullscreen_reply.replace(request)
                        && let Some(page) = &self.live_page
                    {
                        let _ = page.try_send_user(crate::js::PageCmd::FullscreenResult {
                            request: previous,
                            ok: true,
                        });
                    }
                }
                Some(PageEvt::Download(offer)) => {
                    if self.file_dialog.is_none() {
                        self.file_dialog = Some(FileDialog { offer: *offer, selected: 0 });
                    }
                }
                Some(PageEvt::ProtocolLink(url)) => self.offer_protocol_handler(&url),
                Some(PageEvt::ShowPicker(request)) => self.open_input_picker(*request),
                Some(PageEvt::FilePicker(request)) => self.open_file_picker(request),
                Some(PageEvt::PointerLock { request, node, .. }) => {
                    if node.is_some()
                        && let Some(page) = &self.live_page
                    {
                        let _ = page.try_send_user(crate::js::PageCmd::PointerLockResult {
                            request,
                            error: Some(String::from("NotSupportedError")),
                        });
                    }
                }
                None => break,
            }
            pending = self.page_rx.as_mut().and_then(|rx| rx.try_recv().ok());
        }
        if answered {
            self.page_busy = false;
        }

        if close_request_unconsumed {
            self.stop_loading_keep_page();
        }
        let mut rendered = false;
        let full_replace = latest_update.is_some();
        if let Some((typed, html, outcome)) = latest_update {
            self.page_js_errors.extend(outcome.errors.iter().cloned());
            // The actor only emits an Updated when what we PAINT changed
            // (`extract_changed` compares the typed presentation product), so
            // an update reaching here is real work — apply it at once.
            if let Some(rendered) = typed {
                if html.is_empty() {
                    self.replace_live_rendered(rendered);
                } else {
                    // The retiring actor supplies the settled DOM for
                    // subsequent static image and viewport reflows.
                    self.replace_live_page(Some(html.into_bytes()), Some(rendered));
                }
            } else {
                self.replace_live_doc(html.into_bytes());
            }
            // HTML #meta-referrer: navigations the terminal starts from this
            // Document (a retired page's links) use its current policy.
            if let (Some(policy), Some(g)) = (referrer_policy, self.browser.as_mut()) {
                g.doc.referrer_policy = policy;
            }
            rendered = true;
        }
        if rendered {
            self.status = if self.page_js_errors.is_empty() {
                String::from("page updated · JS")
            } else {
                format!("page updated · JS:{}!", self.page_js_errors.len())
            };
        }
        // Page-initiated scroll writes (a chat pinning to bottom) re-window the
        // region cheaply — after any content update, so they target the new
        // regions. Latest write per node wins (the loop preserves order).
        for (node, top, left) in scrolled {
            self.apply_inner_scroll(node, top, left);
        }
        // A same-document fragment scroll (`#anchor` link inside the live page),
        // applied after any content update so it resolves against the new doc.
        if let Some(frag) = scroll_fragment {
            self.scroll_to_fragment(&frag);
        }
        if let Some(y) = viewport_scroll {
            let row = (y / f64::from(self.picker.font_size().height.max(1)))
                .round()
                .max(0.) as usize;
            self.scroll_intent = row;
            if let Some(browser) = self.browser.as_mut() {
                browser.scroll = row;
            }
        }
        for change in history_updates {
            if let crate::history::Change::Metadata { metadata } = change {
                self.navigation.observe(
                    *metadata,
                    self.browser
                        .as_ref()
                        .and_then(|g| crate::history::http_url(&g.doc.url)),
                );
                continue;
            }
            self.page_history_updates += 1;
            match change {
                crate::history::Change::Update { url, replace } => {
                    self.apply_same_document_history_update(&url, replace)
                }
                crate::history::Change::Metadata { .. } => unreachable!(),
                crate::history::Change::Move { delta } => self.move_history(delta, true),
                crate::history::Change::Prune { prune } => {
                    if let Some(g) = self.browser.as_mut() {
                        let generation = Some(self.document_generation);
                        crate::history::prune(&mut g.history, &mut g.forward, &prune, |entry| {
                            entry.same_document_generation == generation
                        });
                    }
                }
            }
        }
        for delta in history_traversals {
            if self
                .browser
                .as_ref()
                .is_some_and(|g| crate::history::entry(&g.history, &g.forward, delta).is_some())
            {
                self.browser_travel_delta(delta);
            }
        }
        if !trouble.is_empty() {
            self.page_js_errors.extend(trouble.iter().cloned());
            self.status = format!(
                "page JS: {} (JS:{}!)",
                trouble[0],
                self.page_js_errors.len()
            );
            self.notice = true;
        }
        // Consume the recorded submit target only when its SubmitDefault
        // actually arrived. Since the engine runs at rest, an AUTONOMOUS
        // render (a timer tick) can land between the Submit dispatch and the
        // actor's answer — taking the record on every batch dropped it, so
        // the fallback static submit silently never ran. Stale records can't
        // mis-fire: every dispatch overwrites it, and `drop_live_page` clears
        // it (a page-JS-owned submit just leaves it parked until then).
        if submit_default && let Some((form, field)) = self.pending_live_submit.take() {
            self.submit_form_static(form, Some(field));
        }
        if let Some((form_node, submitter_node, submission)) = submit_nodes {
            if let Some(submission) = submission {
                self.submit_page_form(submission);
            } else if let Some((form, field)) =
                self.form_indices_for_nodes(form_node, submitter_node)
            {
                self.submit_form_static(form, field);
            }
        }
        if let Some((url, replace, reload, initiator)) = navigate {
            // A script navigation carries the page's Referer like any followed
            // link. Location.replace additionally swaps the result into the
            // current history slot rather than retaining the intermediary.
            self.replace_nav = replace;
            if reload {
                if let Some(target) = http::parse_url(&url)
                    .or_else(|| crate::file::parse_url(&url))
                    .or_else(|| http::parse_about_blank(&url))
                    && self.allow_page_file_navigation(&Link::Http(target.clone()))
                {
                    self.start_fetch_with_timing(
                        Link::Http(target),
                        false,
                        self.document_initiator(),
                        http::NavigationType::Reload,
                    );
                }
            } else {
                self.navigate_from_page(&url, initiator.map(|initiator| *initiator));
            }
        }
        if let Some((request, proceed)) = unload_checked
            && let Some((waiting, ..)) = &self.pending_leave
            && *waiting == request
            && let Some((_, leave, _)) = self.pending_leave.take()
        {
            if proceed {
                self.run_leave(leave);
            } else {
                self.status = String::from("Stayed on the page.");
                self.notice = true;
            }
        }
        (full_replace, drains)
    }

    /// HTML #navigate from the terminal's own interface: leaving a live
    /// page that listens for beforeunload first asks it
    /// (#checking-if-unloading-is-canceled), and `leave` runs once it
    /// allowed that. A newer navigation replaces one still waiting.
    fn leave_page(&mut self, leave: Leave) {
        self.stop_range_adjustment(true);
        if !self.page_beforeunload || !self.leaves_document(&leave) {
            self.run_leave(leave);
            return;
        }
        if let Some((_, waiting, _)) = &mut self.pending_leave {
            *waiting = leave;
            return;
        }
        self.next_unload_check += 1;
        let request = self.next_unload_check;
        let sent = self.live_page.as_ref().is_some_and(|page| {
            page.try_send_user(crate::js::PageCmd::CheckUnload { request })
                .is_ok()
        });
        if !sent {
            // A page that cannot take the task cannot hold the user on it.
            self.run_leave(leave);
            return;
        }
        let deadline = tokio::time::Instant::now() + UNLOAD_CHECK_TIMEOUT;
        self.pending_leave = Some((request, leave, deadline));
        self.status = String::from("Waiting for the page …");
    }

    /// Whether `leave` navigates away from the live page's Document: a
    /// same-document history step does not.
    fn leaves_document(&self, leave: &Leave) -> bool {
        if self.live_page.is_none() {
            return false;
        }
        let delta = match leave {
            Leave::Back => -1,
            Leave::Forward => 1,
            Leave::Open(target, _) if crate::protocol_handler::is_candidate(target.trim()) => {
                return false;
            }
            Leave::Open(..) | Leave::Local(_) | Leave::Reload | Leave::Quit => return true,
        };
        self.browser.as_ref().is_some_and(|g| {
            crate::history::entry(&g.history, &g.forward, delta).is_some_and(|entry| {
                entry.same_document_generation != Some(self.document_generation)
            })
        })
    }

    fn run_leave(&mut self, leave: Leave) {
        match leave {
            Leave::Open(target, port) => self.dispatch_open(&target, port),
            Leave::Local(target) => {
                self.dispatch_local_input(&target);
            }
            Leave::Back => self.browser_back(),
            Leave::Forward => self.browser_forward(),
            Leave::Reload => self.reload(),
            Leave::Quit => self.quit = true,
        }
    }

    /// The page asks the user to confirm leaving it: a modal question in
    /// the status line (the page waits for the answer).
    fn show_unload_prompt(&mut self, prompt: crate::js::UnloadPrompt) {
        if let Some(previous) = self.unload_prompt.replace(prompt) {
            previous.answer(true);
        }
        self.select_menu = None;
        self.status =
            String::from("Leave this page? Changes you made may not be saved. [L]eave · [S]tay");
        self.notice = true;
    }

    /// The user's answer to the open unload prompt: L/Y/Enter leaves,
    /// S/N/Esc stays; every other key waits.
    fn unload_prompt_key(&mut self, key: KeyEvent) {
        let leave = match key.code {
            KeyCode::Char('l' | 'L' | 'y' | 'Y') | KeyCode::Enter => true,
            KeyCode::Char('s' | 'S' | 'n' | 'N') | KeyCode::Esc => false,
            _ => return,
        };
        if let Some(prompt) = self.unload_prompt.take() {
            prompt.answer(leave);
        }
        self.status = String::from(if leave {
            "Leaving the page …"
        } else {
            "Stayed on the page."
        });
        self.notice = true;
    }

    /// Mirror WHATWG HTML's URL and history update steps in terminal chrome.
    /// The resident realm has already synchronously changed `Document.URL`;
    /// this must neither fetch nor replace that realm. It does, however, pass
    /// the new active URL through the same external-media policy as every
    /// other browser navigation surface.
    fn apply_same_document_history_update(&mut self, address: &str, replace: bool) {
        let Ok(url) = url::Url::parse(address) else {
            self.status = String::from("page supplied an invalid same-document URL");
            self.notice = true;
            return;
        };
        let referrer = self.http_referrer();
        if let Some(g) = &mut self.browser {
            if !replace {
                g.history.push(HistEntry {
                    navigation: self.navigation.current.clone(),
                    same_document_generation: Some(self.document_generation),
                    url: g.doc.url.clone(),
                    pos: ViewPos {
                        selected: g.selected,
                        sel_item: g.sel_item,
                        was_live: self.live_page.is_some(),
                    },
                    scroll: g.scroll,
                    post: self.current_from_post,
                    doc: None,
                });
                g.forward.clear();
                Self::enforce_retention(g);
            }
            g.doc.url = Link::Http(url.clone());
        }
        if crate::media::is_youtube_video_url(&url) {
            self.launch_mpv_with_referrer(url.to_string(), referrer.as_ref());
        }
    }

    /// Swap the living page's fresh render into the browser doc:
    /// history untouched, scroll kept, selection re-found by TARGET
    /// (line indices shift under a mutating page; the gopherus
    /// navigation model must not jumble).
    fn replace_live_doc(&mut self, raw: Vec<u8>) {
        self.replace_live_page(Some(raw), None);
    }

    fn replace_live_rendered(&mut self, rendered: crate::http::RenderedPage) {
        self.replace_live_page(None, Some(rendered));
    }

    fn replace_live_page(
        &mut self,
        raw: Option<Vec<u8>>,
        rendered: Option<crate::http::RenderedPage>,
    ) {
        // DIAG (TRUST_DUMP_RAW=<dir>): dump each live render for offline
        // diffing/replay through the layout_dump/measure_dump harnesses —
        // how the Steam delayed-image regression was cracked.
        if let (Some(dir), Some(raw)) = (std::env::var_os("TRUST_DUMP_RAW"), raw.as_deref()) {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let _ = std::fs::write(
                std::path::Path::new(&dir).join(format!("render_{n}.html")),
                raw,
            );
        }
        let width = (self.last_inner.0 as usize).max(10);
        let height = self.last_inner.1.max(1) as usize;
        let font = self.picker.font_size();
        let scroll_intent = self.scroll_intent;
        let Some(g) = &mut self.browser else { return };
        let Link::Http(url) = g.doc.url.clone() else {
            return;
        };
        // Remember the selected item by its arena node (and link) so the
        // selection survives the DOM mutating under it.
        let selected_target = g.sel_item.and_then(|(r, i)| {
            crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r)
                .items
                .get(i)
                .cloned()
        });
        // CSS Scroll Anchoring: the topmost followable item the reader currently
        // sees (its row + link), and how far below the viewport top it sits. If it
        // survives the re-render we re-pin it to that same screen offset (below),
        // so a transient height change (archive's "Searching…" placeholder, an
        // image-driven reflow) or content inserted above can't bounce the view.
        // Captured from the old presentation before the replacement. Match by
        // link as well as actor identity so an authored link remains a useful
        // anchor even when its generating box is rebuilt.
        let view_anchor: Option<(usize, crate::doc::Link)> = {
            let bot = (g.scroll + height).min(g.doc.rows.len());
            (g.scroll..bot).find_map(|r| {
                crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r)
                    .items
                    .iter()
                    .find_map(|it| it.link.clone().map(|l| (r, l)))
            })
        };
        // Was that selection ON-SCREEN before this update? Only then may we
        // re-center the viewport onto it (the update pushed a visible selection
        // off-screen). If the user had scrolled it out of view, their scroll
        // position is sacred: now that the engine runs at rest, an AUTONOMOUS
        // re-render (a timer/animation tick) arrives here repeatedly, and must
        // never drag the viewport back to an off-screen selection every frame
        // while the user reads elsewhere. (`browser_scroll` deliberately leaves
        // the selection put when the wheel scrolls a laid-out doc.)
        let sel_was_visible = g
            .sel_item
            .is_some_and(|(r, _)| r >= g.scroll && r < g.scroll + height);
        // Did the page have a selection at all? In mouse mode with nothing
        // hovered there's none, and an AUTONOMOUS live update (a timer/anim
        // tick) must not conjure one — popping a selection onto a link, and
        // possibly dragging the viewport, while the user just reads. Only a
        // page that ALREADY had a selection earns the lost-it fallback below.
        let had_selection = g.sel_item.is_some();
        let old_raw = std::mem::take(&mut g.doc.raw);
        let mut doc = if let Some(rendered) = rendered {
            http::adapt_rendered_terminal(
                &url,
                "text/html; charset=utf-8",
                raw.unwrap_or(old_raw),
                rendered,
                crate::layout2::TerminalViewport::from_font_pixels(
                    width,
                    height,
                    (font.width, font.height),
                ),
                &self.image_alpha,
            )
        } else {
            http::parse_seeded(
                &url,
                "text/html; charset=utf-8",
                raw.as_deref().unwrap_or_default(),
                width,
                height,
                (font.width, font.height),
                None,
                &self.image_sizes,
                &self.image_alpha,
            )
        };
        // The live page keeps minting into the same shared blob map, so the
        // replacement presentation must keep carrying it.
        doc.blobs = g.doc.blobs.clone();
        doc.service_client = g.doc.service_client.clone();
        doc.referrer_policy = g.doc.referrer_policy;
        // Carry scroll-region scroll positions across the re-layout (restored
        // below, before the selection re-anchor reads the windowed rows).
        let mut old_offsets = Vec::new();
        Self::collect_region_offsets(&g.doc.regions, &mut old_offsets);
        g.doc = doc;
        // A live re-render carries a FRESH baked scroll signal, so a page-pinned
        // region keeps the page's position (prefer_signal = true); only an
        // un-signalled region restores the user's wheel offset.
        Self::carry_region_offsets(&old_offsets, &mut g.doc.regions, true);
        // A rail selection survives only if its address still resolves in the
        // re-rendered fixed layers (they can reshape under a live update).
        if let Some((fi, r, i)) = g.sel_fixed
            && g.doc
                .fixed
                .get(fi)
                .and_then(|f| f.rows.get(r))
                .and_then(|row| row.items.get(i))
                .is_none()
        {
            g.sel_fixed = None;
        }
        g.sel_item = selected_target
            .and_then(|target| Self::find_item_like(&g.doc, &target))
            // Lost a selection we HAD? Fall back to the first interactive item
            // in view. Had none? Keep it None (see `had_selection`).
            .or_else(|| {
                had_selection
                    .then(|| Self::http_first_visible_item(g, height))
                    .flatten()
            });
        let max_scroll = g.doc.rows.len().saturating_sub(height);
        // The position to restore toward. We RESTORE from `scroll_intent`, not
        // the (possibly already shrink-clamped) live `scroll`, so a transient
        // shrink — a placeholder frame the page paints before it refills (e.g.
        // archive.org's "Searching…") — no longer permanently pops the view up:
        // when the doc grows back, `intent.min(max_scroll)` lands where the
        // reader was. The display value is still clamped to the current content.
        let new_intent: Option<usize> = match g.sel_item {
            // The update pushed a SELECTION that was visible off-screen: follow
            // it (a deliberate reposition, so it becomes the new intent).
            Some((r, _)) if sel_was_visible && (r < g.scroll || r >= g.scroll + height) => {
                g.scroll = r.saturating_sub(height / 2).min(max_scroll);
                Some(g.scroll)
            }
            // Keep the reader's place. Prefer to pin the viewport-top anchor to
            // its old screen offset (CSS Scroll Anchoring — content the reader
            // sees stays put across the re-render); fall back to restoring toward
            // the user's intent, clamped, when the anchor didn't survive (the
            // transient-shrink safety net — there intent stays untouched so the
            // regrow recovers it).
            _ => {
                g.scroll = match &view_anchor {
                    Some((old_r, link)) => match Self::find_row_by_link(&g.doc, link, *old_r) {
                        Some(new_r) => {
                            let offset = old_r.saturating_sub(g.scroll);
                            // CSS Scroll Anchoring: the adjustment IS the new
                            // scroll position — the intent must move WITH the
                            // anchored content (the patch path already does
                            // this). Leaving it behind made the NEXT update's
                            // intent-restore undo this pin: the view oscillated
                            // between the pinned and stale rows with no user
                            // input (observed live on a Mastodon feed as posts
                            // above the viewport reveal/unreveal).
                            let shift = new_r as isize - *old_r as isize;
                            self.scroll_intent =
                                (self.scroll_intent as isize + shift).max(0) as usize;
                            new_r.saturating_sub(offset).min(max_scroll)
                        }
                        None => scroll_intent.min(max_scroll),
                    },
                    None => scroll_intent.min(max_scroll),
                };
                None
            }
        };
        // A live update can introduce images that weren't in the prior
        // render: archive.org's collection tiles (and any SPA's lazily
        // mounted thumbnails) are fetched AFTER first paint and filled in
        // during settle, arriving here — not on the initial-load path that
        // kicks off the parallel image pipeline. Without this the tiles'
        // <img>s never decode and stay alt text. `start_image_loads` skips
        // anything already cached, so a shell image still in flight (not
        // yet cached) is merely re-fetched by the new batch, never lost,
        // and the per-batch channel still closes when done (idle-CPU gate).
        let eager_image_urls = g.doc.eager_image_urls.clone();
        // A deliberate reposition (following an off-screen selection) adopts its
        // new scroll as the intent; the "keep" path left it None to preserve the
        // reader's intended place across a transient shrink.
        if let Some(v) = new_intent {
            self.scroll_intent = v;
        }
        // An open <select> dropdown stays up across unrelated live updates,
        // but closes when the update removed (or retyped) the field it was
        // bound to — its indices would otherwise commit into a stranger.
        if let Some(menu) = &self.select_menu {
            let still_a_select = self
                .browser
                .as_ref()
                .and_then(|g| g.doc.forms.get(menu.form))
                .and_then(|f| f.fields.get(menu.field))
                .is_some_and(|f| matches!(f.kind, crate::doc::FieldKind::Select(_)));
            if !still_a_select {
                self.select_menu = None;
                self.status = String::from("Select closed — the page updated that control.");
                self.notice = true;
            }
        }
        if self.mode == Mode::Find {
            self.recompute_find_for_document(true);
        }
        self.start_image_loads(url, eager_image_urls);
        self.start_visible_lazy_image_loads();
    }

    /// Apply one incremental-layout patch (incremental-layout contract): re-lay
    /// ONLY the boundary's subtree and splice it back, leaving the rest of the
    /// document untouched. Two arms: a live scroll `Region` swaps its buffer
    /// (Tier 1, structurally row-count-invariant); a general inline IFC boundary
    /// splices its rows into `Doc.rows` (Tier 1 in-place / Tier 2 shift). Returns
    /// false when neither applies (the cache is out of sync, the box reshaped, or
    /// it grew a sub-frame) and the caller resyncs to the full path.
    #[cfg(test)]
    fn patch_live_doc(&mut self, patch: &crate::js::SubtreePatch) -> bool {
        // A region boundary (its content lives in a side buffer) takes the
        // buffer-swap arm; everything else is an inline boundary spliced into
        // `Doc.rows`.
        let is_region = self.browser.as_ref().is_some_and(|g| {
            g.doc
                .regions
                .iter()
                .any(|r| r.live_node == Some(patch.node))
        });
        if *DIAG_FRAME {
            let (nreg, live) = self.browser.as_ref().map_or((0, 0), |g| {
                (
                    g.doc.regions.len(),
                    g.doc
                        .regions
                        .iter()
                        .filter(|r| r.live_node.is_some())
                        .count(),
                )
            });
            eprintln!(
                "DIAGROUTE patch.node={} is_region={is_region} tier={:?} doc.regions={nreg} with_live_node={live}",
                patch.node, patch.tier
            );
        }
        if is_region {
            self.patch_live_region(patch)
        } else {
            self.patch_live_boundary(patch)
        }
    }

    /// The region arm of `patch_live_doc`: swap a live scroll `Region`'s buffer
    /// with the boundary's freshly laid content. The band reserves a fixed
    /// `Region.height` rows regardless of the buffer's length, so the outer
    /// layout is invariant by construction — `Doc.rows`, the page scroll, and
    /// every other region stay untouched.
    #[cfg(test)]
    fn patch_live_region(&mut self, patch: &crate::js::SubtreePatch) -> bool {
        self.relay_region_from_html(patch.node, patch.html.as_bytes(), false)
    }

    /// Lay a live scroll `Region`'s buffer from a fragment HTML — shared by the
    /// actor's patch (`patch_live_region`, `keep_scroll=false`: honor the page's
    /// fresh `scrollTop` pin) and an in-place region refresh (`relay_region`,
    /// `keep_scroll=true`: an image decode / post-full-render refresh keeps the
    /// reader's offset). The band reserves a fixed `Region.height` rows regardless
    /// of the buffer's length, so the outer layout is invariant by construction —
    /// `Doc.rows`, the page scroll, and every other region stay untouched. Retains
    /// the fragment HTML + refreshed row cache in `region_live` for the next
    /// re-lay.
    #[cfg(test)]
    fn relay_region_from_html(&mut self, node: usize, html: &[u8], keep_scroll: bool) -> bool {
        let viewport = (
            (self.last_inner.0 as usize).max(10),
            self.last_inner.1.max(1) as usize,
        );
        let url = match self.browser.as_ref().map(|g| g.doc.url.clone()) {
            Some(Link::Http(u)) => u,
            _ => return false,
        };
        // Locate the live region this targets (by the actor node id baked as
        // `data-trust-node`).
        let Some(ri) = self
            .browser
            .as_ref()
            .and_then(|g| g.doc.regions.iter().position(|r| r.live_node == Some(node)))
        else {
            return false;
        };
        let region_width = self.browser.as_ref().unwrap().doc.regions[ri].width as usize;
        // The memoized child-row cache from the previous re-lay (or an empty one),
        // so unchanged messages are reused and only the new/decoded one is laid.
        let old = self.region_live.remove(&node).unwrap_or_default();
        let font = self.picker.font_size();
        let Some(rp) = http::lay_region_patch(
            &url,
            html,
            region_width,
            viewport,
            (font.width, font.height),
            &self.image_sizes,
            node,
        ) else {
            // Re-insert so a transient miss (boundary not found) doesn't discard
            // the retained HTML/memo for the next attempt.
            self.region_live.insert(node, old);
            return false;
        };
        // Serialized patches do not carry immutable browsing contexts. Let
        // the canonical full render authorize new image work instead.
        if !keep_scroll && !rp.image_urls.is_empty() {
            self.region_live.insert(node, old);
            return false;
        }
        self.region_live.insert(
            node,
            RegionLive {
                html: html.to_vec(),
            },
        );
        if *DIAG_FRAME {
            eprintln!(
                "DIAGRELAY stored node={node} keep_scroll={keep_scroll} region_img_urls={} region_live={}",
                rp.image_urls.len(),
                self.region_live.len(),
            );
        }
        let g = self.browser.as_mut().unwrap();
        // Capture a selection sitting INSIDE this region's band, to re-anchor it
        // after the swap. A selection elsewhere keeps its row/item indices — the
        // band's row COUNT is invariant, so nothing outside the region moves.
        let rg = &g.doc.regions[ri];
        let band = rg.start_row..rg.start_row + rg.height as usize;
        let selected_target = g
            .sel_item
            .filter(|&(r, _)| band.contains(&r))
            .and_then(|(r, i)| {
                crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r)
                    .items
                    .get(i)
                    .cloned()
            });
        // Carry the scroll position. An actor patch (`keep_scroll=false`) prefers
        // the page's fresh `scrollTop` signal (a chat pinning to bottom); an
        // in-place refresh (`keep_scroll=true` — an image decode or post-render
        // refresh, no fresh signal) keeps the reader's current offset. Both clamp
        // to the new content height (mirrors `flow_region`/`carry_region_offsets`).
        let new_max = rp.rows.len().saturating_sub(rg.height as usize);
        let (voffset, from_page) = match (keep_scroll, rp.scroll_top) {
            (false, Some(s)) => (s.min(new_max), true),
            _ => (rg.voffset.min(new_max), rg.voffset_from_page),
        };
        let rg = &mut g.doc.regions[ri];
        rg.buffer = rp.rows;
        rg.carousels = rp.carousels;
        rg.voffset = voffset;
        rg.voffset_from_page = from_page;
        // Refresh the region's decode-routing set from the patch fragment, so a
        // newly-arrived chat emote routes to this region (not the full document)
        // even though the last full render predates it.
        rg.image_urls = rp.image_urls.clone();
        // Merge the fragment's nested scroll-clip boxes so `sync_region_state`
        // pushes a fresh `clientHeight` for a scroller living INSIDE this region
        // (replace-or-insert by node; a full re-lay still rebuilds the set).
        for &(node, ch, cw) in &rp.scroll_clips {
            match g.doc.scroll_clips.iter_mut().find(|c| c.0 == node) {
                Some(c) => *c = (node, ch, cw),
                None => g.doc.scroll_clips.push((node, ch, cw)),
            }
        }
        // Re-anchor an in-region selection by target in the new windowed content.
        if let Some(t) = selected_target {
            g.sel_item = Self::find_item_like(&g.doc, &t).or(g.sel_item);
        }
        // New images the patch introduced (chat avatars): merge into the doc +
        // kick decodes (deduped; `start_image_loads` skips anything cached).
        let mut new_urls = Vec::new();
        for u in rp.image_urls {
            if !g.doc.image_urls.contains(&u) {
                g.doc.image_urls.push(u.clone());
                new_urls.push(u);
            }
        }
        if !new_urls.is_empty() {
            self.start_image_loads(url, new_urls);
        }
        true
    }

    /// The general inline arm of `patch_live_doc` (incremental-layout contract §14):
    /// re-lay a block-filling IFC boundary's subtree and splice its rows into
    /// `Doc.rows` at the cached box. The boundary fills its containing block, so
    /// its width is stable; only its HEIGHT can change. Tier 1 (height unchanged)
    /// splices in place — nothing outside moves. Tier 2 (height changed) splices
    /// then SHIFTS every following `Doc.rows`-anchored index by the row delta and
    /// scroll-anchors (CSS Scroll Anchoring) — no relayout of anything outside the
    /// box. Returns false (→ resync) when the cache is out of sync, the box grew a
    /// sub-frame (region/carousel), or the splice would fall outside the doc.
    #[cfg(test)]
    fn patch_live_boundary(&mut self, patch: &crate::js::SubtreePatch) -> bool {
        let viewport = (
            (self.last_inner.0 as usize).max(10),
            self.last_inner.1.max(1) as usize,
        );
        let scroll_intent = self.scroll_intent;
        let url = match self.browser.as_ref().map(|g| g.doc.url.clone()) {
            Some(Link::Http(u)) => u,
            _ => return false,
        };
        // Look up the cached box for this boundary (by the actor node id baked as
        // `data-trust-node`). A miss = the cache is out of sync (a full render
        // hasn't captured it yet, or it was dropped) → resync.
        let (old_range, origin_col, content_width, old_width, sub_box, quantization_phase) = {
            let Some(g) = self.browser.as_ref() else {
                return false;
            };
            let Some(b) = g.doc.boundaries.iter().find(|b| b.node == patch.node) else {
                return false;
            };
            (
                b.row_range.clone(),
                b.origin_col,
                b.content_width as usize,
                b.width,
                b.sub_box,
                b.quantization_phase,
            )
        };
        let Some(laid) = http::lay_subtree_patch(
            &url,
            patch.html.as_bytes(),
            content_width,
            viewport,
            {
                let font = self.picker.font_size();
                (font.width, font.height)
            },
            &self.image_sizes,
            patch.node,
            sub_box,
            quantization_phase,
        ) else {
            return false;
        };
        // The box grew a scroll region / carousel since capture — it's no longer a
        // pure-`Doc.rows` inline boundary, so the full path must re-capture it.
        if laid.has_subframes {
            return false;
        }
        // Width verify (incremental-layout contract §14 step 4.3). A SUB-BOX (flex/
        // grid item, inline-block) is content-sized: if its width CHANGED it
        // reshaped its siblings, so the in-place row splice is no longer valid →
        // resync (strict). A block-filling box fills its band regardless of
        // content, so only an over-band content extent (a wide unbreakable token)
        // is a reshape; a narrower extent is fine.
        let width_ok = if sub_box {
            laid.width == old_width
        } else {
            laid.width as usize <= content_width
        };
        if !width_ok || !laid.image_urls.is_empty() {
            return false;
        }
        let g = self.browser.as_mut().unwrap();
        // The cached range must still be valid against the current doc (a prior
        // patch in the same batch could have shifted it; the actor coalesces to
        // one patch per boundary, but guard anyway).
        if old_range.end > g.doc.rows.len() {
            return false;
        }
        let splice_at = old_range.start;
        let old_len = old_range.len();
        let new_len = laid.height;
        let delta = new_len as isize - old_len as isize;
        // Capture a selection sitting INSIDE the patched box, to re-anchor by
        // target after the splice. A selection outside keeps its item index and
        // only its row shifts (below).
        let selected_target = g
            .sel_item
            .filter(|&(r, _)| old_range.contains(&r))
            .and_then(|(r, i)| {
                crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r)
                    .items
                    .get(i)
                    .cloned()
            });
        // CSS Scroll Anchoring L1 (specialized to the vertical-row model): when
        // the patched box SPANS the viewport top, capture the topmost interactive
        // item the reader actually sees as the scroll anchor — BEFORE the splice,
        // from the old rows. After the splice we re-find it and shift `scroll` by
        // how far it moved, so content appended BELOW the anchor (an infinite-
        // scroll grid loading more rows) leaves the viewport put, while content
        // inserted ABOVE it shifts to compensate. (A box wholly above the viewport
        // is handled by the simpler whole-delta shift below; one at/below the
        // viewport top never moves the reader.)
        let scroll_anchor: Option<(usize, crate::doc::Link)> =
            if delta != 0 && splice_at < g.scroll && g.scroll < old_range.end {
                (g.scroll..old_range.end).find_map(|r| {
                    crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r)
                        .items
                        .iter()
                        .find_map(|it| it.link.clone().map(|l| (r, l)))
                })
            } else {
                None
            };
        // Shift the fragment's cols into the box's absolute band, then splice it
        // in place of the old rows (the Vec splice shifts following rows for us).
        let mut new_rows = laid.rows;
        if origin_col > 0 {
            for row in &mut new_rows {
                for it in &mut row.items {
                    it.col += origin_col;
                    it.terminal_band = it.terminal_band.map(|(left, right)| {
                        (
                            left.saturating_add(origin_col),
                            right.saturating_add(origin_col),
                        )
                    });
                }
            }
        }
        g.doc.rows.splice(old_range.clone(), new_rows);
        // Tier 2: reposition every OTHER `Doc.rows`-anchored index. A box was
        // excluded at capture if it overlapped a region/carousel, so those sit
        // wholly before or wholly after the splice — shift the after ones. A
        // cached boundary INSIDE the patched box (nested) is invalidated: drop it
        // (re-captured on the next full render); the patched box itself is
        // repositioned to its new span.
        let after = old_range.end;
        let shift = |r: usize| -> usize {
            if r >= after {
                (r as isize + delta).max(0) as usize
            } else {
                r
            }
        };
        if delta != 0 {
            for rg in &mut g.doc.regions {
                rg.start_row = shift(rg.start_row);
            }
            for c in &mut g.doc.carousels {
                c.start = shift(c.start);
                c.end = shift(c.end);
            }
        }
        g.doc.boundaries.retain(|b| {
            b.node == patch.node || b.row_range.start < splice_at || b.row_range.start >= after
        });
        for b in &mut g.doc.boundaries {
            if b.node == patch.node {
                b.row_range = splice_at..splice_at + new_len;
            } else if delta != 0 {
                b.row_range = shift(b.row_range.start)..shift(b.row_range.end);
            }
        }
        // Selection: re-anchor an in-box selection by target; shift an after-box
        // one by delta; leave a before-box one. (The viewport itself is scroll-
        // anchored just below.)
        let height = viewport.1;
        if let Some(target) = selected_target {
            g.sel_item = Self::find_item_like(&g.doc, &target).or(g.sel_item);
        } else if delta != 0
            && let Some((r, i)) = g.sel_item
        {
            g.sel_item = Some((shift(r), i));
        }
        // How far the content at the viewport top moved (CSS Scroll Anchoring):
        //  - box wholly ABOVE the viewport ⇒ everything below it (the viewport
        //    included) moved by the full `delta`;
        //  - box SPANS the viewport top ⇒ measure the captured anchor's real
        //    movement (0 for an append below it, `delta`-ish for an insert above);
        //    a lost anchor falls back to 0 (never the runaway whole-`delta` drag);
        //  - box at/below the viewport top ⇒ the reader doesn't move.
        let shift_by: isize = if delta == 0 {
            0
        } else if old_range.end <= g.scroll {
            delta
        } else if let Some((old_r, link)) = &scroll_anchor {
            Self::find_row_by_link(&g.doc, link, *old_r)
                .map_or(0, |new_r| new_r as isize - *old_r as isize)
        } else {
            0
        };
        let max_scroll = g.doc.rows.len().saturating_sub(height);
        if shift_by != 0 {
            // Content moved ABOVE the viewport: shift `scroll` to keep the
            // reader's content visually fixed.
            g.scroll = ((g.scroll as isize + shift_by).max(0) as usize).min(max_scroll);
        } else {
            // The viewport-top content didn't move (an append/change BELOW the
            // viewport, or a transient virtualization shrink — archive.org
            // un-renders an off-screen section, shrinking the doc): restore toward
            // the reader's INTENT, clamped. So a section shrinking below the
            // viewport can't permanently yank the view up (the "snaps up a
            // section" bug) — it clamps for display, then the regrow restores
            // intent. Identical to an append below for the no-shrink case
            // (intent == the reader's row ⇒ no drag, preserving the tilvids fix).
            g.scroll = scroll_intent.min(max_scroll);
        }
        // New images the patch introduced: merge + kick decodes (deduped).
        let mut new_urls = Vec::new();
        for u in laid.image_urls {
            if !g.doc.image_urls.contains(&u) {
                g.doc.image_urls.push(u.clone());
                new_urls.push(u);
            }
        }
        // Keep the scroll intent tracking the same content: when the viewport was
        // scroll-anchored, shift the intent by the same amount. Like the full
        // path, the intent is NOT clamped here — it's the value a later re-render
        // restores toward, so a transient shrink can't lose it.
        if shift_by != 0 {
            self.scroll_intent = (self.scroll_intent as isize + shift_by).max(0) as usize;
        }
        if !new_urls.is_empty() {
            self.start_image_loads(url, new_urls);
        }
        true
    }

    /// Row of the item following `link` that is CLOSEST to `near` (the anchor's
    /// old row) — the scroll-anchor re-find that keeps the content the reader sees
    /// fixed across a re-layout. Matched by LINK (a fresh re-parse reassigns
    /// layout node ids, so a node match would catch a renumbered DIFFERENT
    /// element) and disambiguated by PROXIMITY, because a link can REPEAT in the
    /// document — archive.org lists the same collection in a featured row AND the
    /// main grid, so taking the first occurrence pops the viewport to an
    /// unrelated copy (the "snaps up a section, never reaches the bottom" bug).
    fn find_row_by_link(doc: &Doc, link: &crate::doc::Link, near: usize) -> Option<usize> {
        let mut best: Option<usize> = None;
        for r in 0..doc.rows.len() {
            let here = crate::layout2::effective_row(&doc.rows, &doc.regions, r)
                .items
                .iter()
                .any(|it| it.link.as_ref() == Some(link));
            if here && best.is_none_or(|b| r.abs_diff(near) < b.abs_diff(near)) {
                best = Some(r);
            }
        }
        best
    }

    /// Find the `(row, item)` matching `target` in fresh rows: same arena
    /// node wins (a control that moved), else same link target.
    fn find_item_like(doc: &Doc, target: &crate::layout2::Item) -> Option<(usize, usize)> {
        // Search the EFFECTIVE rows (region buffer windows merged in) so a
        // selection on scroll-region content re-anchors after a re-layout — the
        // returned `(r, i)` indexes the effective row, consistent with how the
        // selection is later read (`selected_link`/render through `effective_row`).
        for r in 0..doc.rows.len() {
            let row = crate::layout2::effective_row(&doc.rows, &doc.regions, r);
            for (i, it) in row.items.iter().enumerate() {
                if !it.is_interactive() {
                    continue;
                }
                let same = (target.node != crate::layout2::NO_NODE && it.node == target.node)
                    || (it.link.is_some() && it.link == target.link);
                if same {
                    return Some((r, i));
                }
            }
        }
        None
    }

    /// Carry scroll-region offsets across a re-layout: match each new region to
    /// an old one by node id and restore its `voffset` (clamped to the new
    /// content). So a re-parse (the chat's per-message update) or a re-wrap
    /// (resize) doesn't reset the reader's scroll position — the region-level
    /// analogue of `find_item_like`'s selection stability.
    ///
    /// `prefer_signal` distinguishes the two re-layout kinds (Phase 3):
    /// - A live re-render (`replace_live_doc`) re-bakes a FRESH
    ///   `data-trust-scroll-top` signal, so a region whose `voffset_from_page` is
    ///   set keeps the page's signalled position (a chat re-pinning to bottom);
    ///   only an un-signalled region restores the user's wheel offset.
    /// - A re-wrap of the SAME HTML (resize / image relayout) carries a STALE
    ///   signal (the page may have scrolled since), so the on-screen offset (the
    ///   old `voffset`) always wins — the user's position is preserved.
    ///
    /// NO heuristic about where a GROWING region should scroll — whether new
    /// content pins to the bottom (a chat) or stays put (a log you're reading) is
    /// the PAGE's call, via its own `element.scrollTop` writes; we never guess it.
    fn carry_region_offsets(
        old: &[(crate::dom::NodeId, usize)],
        regions: &mut [crate::layout2::Region],
        prefer_signal: bool,
    ) {
        for rg in regions.iter_mut() {
            // Keep the page's fresh signal on a live re-render; else restore the
            // old offset by node (regions are keyed by their stable element id).
            // The PRINCIPAL region is exempt from the signal override: the READER
            // scrolls it as "the page", not the page, so its user offset is
            // always restored — a lagging `data-trust-scroll-top` signal must
            // never snap the main content back to the top on a live re-render
            // (the "kicked back up" bug). Same guarantee `g.scroll` already has.
            if rg.node != crate::layout2::NO_NODE
                && !(prefer_signal && rg.voffset_from_page && !rg.principal)
                && let Some(&(_, voff)) = old.iter().find(|&&(n, _)| n == rg.node)
            {
                rg.voffset = voff.min(rg.max_voffset());
            }
            // Nested scrollers persist too — a scroll region inside another.
            Self::carry_region_offsets(old, &mut rg.regions, prefer_signal);
        }
    }

    /// Flatten every region's `(node, voffset)` — nested scrollers included —
    /// so the restore above re-seats them all after a full re-layout.
    fn collect_region_offsets(
        regions: &[crate::layout2::Region],
        out: &mut Vec<(crate::dom::NodeId, usize)>,
    ) {
        for rg in regions {
            if rg.node != crate::layout2::NO_NODE {
                out.push((rg.node, rg.voffset));
            }
            Self::collect_region_offsets(&rg.regions, out);
        }
    }

    /// Show a fetched document, pushing the current one onto the back
    /// history (RAM-only, dropped when the view closes). A pending deep
    /// back/forward (`pending_travel`) completes its trail shuffle here
    /// instead; a pending reload (`replace_nav`) swaps in place.
    fn navigate_to(&mut self, doc: Doc) {
        self.commit_document(doc, false);
    }
    fn commit_document(&mut self, doc: Doc, crossed: bool) {
        self.document_generation = self.document_generation.wrapping_add(1);
        // This history retains rendered snapshots, not the unloaded Window
        // environment. SW #on-client-unload-algorithm must run even after
        // an inert document's JavaScript actor has already retired.
        drop(
            self.browser
                .as_mut()
                .and_then(|g| g.doc.service_client.take()),
        );
        // A new page replaces any image that was being viewed, and ends
        // whatever living page came before it (freeze: its last render
        // is already the doc going into history).
        self.viewer = None;
        // An open <select> dropdown is anchored to the OLD doc's field
        // indices; a live `Navigate` can land here while it's up.
        self.select_menu = None;
        // The old page's image batches die with it (the network work, not
        // just the delivery), and its failure memory is dropped — so a
        // reload retries images that failed last time.
        self.abort_image_loads();
        self.failed_images.clear();
        self.page_images = None;
        // Capture before dropping: a doc going into history that had a
        // living engine should be revived (not restored static) on back.
        let was_live = self.live_page.is_some();
        let url = crate::history::http_url(&doc.url);
        let destination = self
            .navigation
            .pending
            .as_deref()
            .and_then(|snapshot| url.and_then(|url| snapshot.swap(url, crossed)));
        let old_navigation = self.navigation.complete(url, crossed);
        self.end_live_page_with_swap(true, url.is_some().then_some(destination));
        let travel = std::mem::take(&mut self.pending_travel);
        let replace = std::mem::take(&mut self.replace_nav);
        let from_post = std::mem::take(&mut self.nav_from_post);
        let height = self.last_inner.1.max(1) as usize;
        match &mut self.browser {
            // A deep back/forward refetch landing: complete the travel —
            // pop the (evicted) entry this doc was fetched for, park the
            // doc we're leaving on the opposite stack. Falls through to a
            // plain push if the trail changed underneath the fetch (every
            // trail mutation clears `pending_travel`, so it shouldn't).
            Some(g)
                if travel.is_some_and(|delta| {
                    crate::history::entry(&g.history, &g.forward, delta).is_some()
                }) =>
            {
                let delta = travel.expect("validated traversal");
                let old = std::mem::replace(&mut g.doc, doc);
                let parked = HistEntry {
                    navigation: old_navigation,
                    same_document_generation: None,
                    url: old.url.clone(),
                    pos: ViewPos {
                        selected: g.selected,
                        sel_item: g.sel_item,
                        was_live,
                    },
                    scroll: g.scroll,
                    post: self.current_from_post,
                    doc: Some(old),
                };
                let entry =
                    crate::history::traverse(&mut g.history, &mut g.forward, Some(parked), delta)
                        .expect("validated traversal");
                // The content is fresh, so saved selection indices are stale
                // (same rule as revive): restore the scroll clamped to the
                // new extent and let the tail re-pick a visible selection.
                g.selected = None;
                g.sel_item = None;
                g.sel_fixed = None;
                g.scroll = entry.scroll.min(g.doc.extent().saturating_sub(height));
            }
            Some(g) if replace => {
                // Reload: swap the document in place, keep history and
                // ride the scroll — clamped to the fresh content's MAX
                // scroll (extent − viewport), not its last row, so a
                // shorter reload can't park the view on a lone top row
                // with blank space below.
                g.doc = doc;
                g.selected = None;
                g.sel_item = None;
                g.sel_fixed = None;
                g.scroll = g.scroll.min(g.doc.extent().saturating_sub(height));
            }
            Some(g) => {
                let old = std::mem::replace(&mut g.doc, doc);
                let entry = HistEntry {
                    navigation: old_navigation,
                    same_document_generation: None,
                    url: old.url.clone(),
                    pos: ViewPos {
                        selected: g.selected,
                        sel_item: g.sel_item,
                        was_live,
                    },
                    scroll: g.scroll,
                    post: self.current_from_post,
                    doc: Some(old),
                };
                g.history.push(entry);
                // A new navigation abandons the forward branch (browser
                // model); only back/forward themselves preserve it.
                g.forward.clear();
                g.selected = None;
                g.sel_item = None;
                // A stale pinned-rail selection must not outlive its doc:
                // `selected_link` consults it FIRST, so a leftover index makes
                // Enter dead (or follows the wrong rail link on a page that
                // also has fixed layers).
                g.sel_fixed = None;
                g.scroll = 0;
            }
            None => {
                self.browser = Some(BrowserView {
                    doc,
                    selected: None,
                    sel_item: None,
                    sel_fixed: None,
                    scroll: 0,
                    history: Vec::new(),
                    forward: Vec::new(),
                });
            }
        }
        // The shown doc's POST-ness (for the entry it'll be parked into
        // later); a travel refetch is a GET, so `from_post` is false there.
        self.current_from_post = from_post;
        self.bind_service_document();
        // Strict memory: evict docs that just became non-adjacent, then
        // drop decoded images nothing retained references anymore.
        if let Some(g) = &mut self.browser {
            Self::enforce_retention(g);
        }
        self.sweep_image_caches();
        // A fresh page selects its first interactive target.
        if let Some(g) = &mut self.browser {
            if g.doc.laid_out() {
                g.sel_item = Self::http_first_visible_item(g, height);
            } else {
                g.selected = Self::browser_visible_links(g, height).first().copied();
            }
        }
        if (replace || travel.is_some())
            && let Some(g) = self.browser.as_mut()
        {
            for entry in g.history.iter_mut().chain(g.forward.iter_mut()) {
                if entry
                    .navigation
                    .as_ref()
                    .is_some_and(|e| e.belongs_to(&self.navigation.current))
                {
                    entry.same_document_generation = Some(self.document_generation);
                }
            }
        }
        // A navigation resets the scroll intent to the new page's position
        // (0, or the clamped reload scroll). The JS-driven navigate path runs
        // inside a live-page event, where the run-loop tail skips the sync, so
        // set it here too rather than relying on the tail.
        self.scroll_intent = self.browser.as_ref().map_or(0, |g| g.scroll);
    }

    /// gopherus keys: Up/Down scroll the page (the highlight rides the
    /// visible links), Right follows, Left goes back, Alt-Right goes
    /// forward, Esc closes.
    fn browser_nav(&mut self, key: KeyEvent) {
        self.notice = false;
        let page = i64::from(self.last_inner.1.max(2)) - 1;
        if self
            .browser
            .as_ref()
            .is_some_and(|g| g.doc.text_view().is_some())
        {
            match key.code {
                KeyCode::Char('i' | 'I')
                    if !key.modifiers.intersects(
                        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                    ) && self
                        .browser
                        .as_ref()
                        .is_some_and(|g| g.doc.gopher.is_some()) =>
                {
                    self.gopher_information(false);
                    return;
                }
                KeyCode::Char('e' | 'E')
                    if self
                        .browser
                        .as_ref()
                        .is_some_and(|g| g.doc.gopher.is_some()) =>
                {
                    self.gopher_encoding();
                    return;
                }
                KeyCode::Char('e' | 'E')
                    if self.browser.as_ref().is_some_and(|g| g.doc.whois.is_some()) =>
                {
                    self.whois_encoding(None);
                    return;
                }
                KeyCode::Char('s' | 'S')
                    if self.browser.as_ref().is_some_and(|g| {
                        g.doc.registration_section().is_some()
                            || g.doc.dict.is_some()
                            || g.doc.gopher.is_some()
                    }) =>
                {
                    self.save_whois(None);
                    return;
                }

                KeyCode::Char('w' | 'W') => {
                    self.reply_view_action("wrap", None);
                    return;
                }
                KeyCode::Char('d' | 'D') => {
                    self.reply_view_action("changes", None);
                    return;
                }
                KeyCode::Left | KeyCode::Right if key.modifiers.contains(KeyModifiers::SHIFT) => {
                    if let Some(g) = &mut self.browser {
                        let max = g
                            .doc
                            .lines
                            .iter()
                            .map(|line| unicode_width::UnicodeWidthStr::width(line.text.as_str()))
                            .max()
                            .unwrap_or(0)
                            .saturating_sub(
                                g.doc
                                    .gemini
                                    .as_ref()
                                    .map_or(self.last_inner.0 as usize, |v| {
                                        v.reading_columns.min(self.last_inner.0 as usize)
                                    }),
                            );
                        let gemini = g.doc.gemini.is_some();
                        let view = g.doc.text_view_mut().unwrap();
                        if !view.wrap || gemini {
                            view.horizontal = if key.code == KeyCode::Left {
                                view.horizontal.saturating_sub(8)
                            } else {
                                view.horizontal.saturating_add(8).min(max)
                            };
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Up => self.browser_arrow(-1),
            KeyCode::Down => self.browser_arrow(1),
            KeyCode::PageUp => self.browser_scroll(-page, false),
            KeyCode::PageDown => self.browser_scroll(page, false),
            KeyCode::Home => self.browser_scroll(i64::MIN / 2, false),
            KeyCode::End => self.browser_scroll(i64::MAX / 2, false),
            // Alt-Right = forward (the traditional browser pair; plain Left
            // is already back here, so Alt-Left needs no arm of its own).
            KeyCode::Right if key.modifiers.contains(KeyModifiers::ALT) => {
                self.leave_page(Leave::Forward)
            }
            KeyCode::Right | KeyCode::Enter => self.browser_follow(),
            KeyCode::Left => self.leave_page(Leave::Back),
            KeyCode::Char('v' | 'V') => self.open_in_mpv(),
            KeyCode::Char('y' | 'Y') => self.yank_selected_url(),
            KeyCode::Esc => self.stop_loading(),
            _ => {}
        }
    }

    fn http_mouse_hover(&mut self, col: u16, row: u16) -> bool {
        // ONE walk finds the selection target (fixed layer first — it draws
        // on top — then the doc) AND the live hover target; scanning twice
        // per mouse-move was the old cost.
        let hit = self.pointer_hit(col, row);
        let in_area = self.mouse_in_content_area(col, row);
        let laid_out = self.browser.as_ref().is_some_and(|g| g.doc.laid_out());
        if let Some(g) = &mut self.browser {
            if let Some(target) = hit.fixed {
                g.sel_fixed = Some(target);
                g.sel_item = None;
            } else {
                g.sel_fixed = None;
                if let Some(target) = hit.item {
                    g.sel_item = Some(target);
                } else if in_area && laid_out {
                    g.sel_item = None;
                }
            }
        }
        // The pointer moved: feed the live page's hover pipeline (independent
        // of the SELECTION hit — a hover-only div is not interactive but is a
        // hover target; unmarked cells clear).
        let (x, y) = self.viewport_px_of(col, row);
        self.request_page_hover(hit.hover, x, y);
        hit.fixed.is_some() || hit.item.is_some()
    }

    /// Hit-test the PINNED fixed layer at screen `(col, row)`: returns the
    /// `(fixed, row, item)` index of an INTERACTIVE item under the cursor, or
    /// `None`. Fixed items pin to the viewport, so they map by SCREEN position
    /// (content-area origin + the item's `col`/`row`), NOT the scroll offset.
    /// Later items draw on top, so scan in reverse. `under_document` selects
    /// which compositing pass to test: the layers drawn over the document, or
    /// those drawn beneath it (see `under_document_hit`).
    fn fixed_hit_test(
        &self,
        col: u16,
        row: u16,
        under_document: bool,
    ) -> Option<(usize, usize, usize)> {
        if !self.mouse_in_content_area(col, row) {
            return None;
        }
        let g = self.browser.as_ref()?;
        let (ox, oy) = (self.last_content_area.x, self.last_content_area.y);
        for (fi, f) in g.doc.fixed.iter().enumerate().rev() {
            if f.under_document != under_document {
                continue;
            }
            if row >= oy.saturating_add(f.row) && col >= ox.saturating_add(f.col) {
                let local_row = row.saturating_sub(oy.saturating_add(f.row)) as usize;
                let local_col = col.saturating_sub(ox.saturating_add(f.col));
                let mut media: Option<(usize, usize, usize)> = None;
                for (r, frow) in f.rows.iter().enumerate().take(local_row + 1) {
                    let row_offset = local_row - r;
                    for surface in &frow.hits {
                        if row_offset < usize::from(surface.height.max(1))
                            && local_col >= surface.col
                            && local_col < surface.col.saturating_add(surface.width)
                            && matches!(
                                frow.items[surface.item].link,
                                Some(crate::doc::Link::Media(_))
                            )
                            && media.is_none_or(|(_, _, order)| surface.order > order)
                        {
                            media = Some((r, surface.item, surface.order));
                        }
                    }
                }
                if let Some((r, i, _)) = media {
                    return Some((fi, r, i));
                }
            }
            for (r, frow) in f.rows.iter().enumerate() {
                if oy as usize + f.row as usize + r != row as usize {
                    continue;
                }
                for (i, item) in frow.items.iter().enumerate() {
                    let start = ox as usize + f.col as usize + item.col as usize;
                    let end = start + item.width.max(1) as usize;
                    if item.is_interactive() && (col as usize) >= start && (col as usize) < end {
                        return Some((fi, r, i));
                    }
                }
            }
            if row < oy.saturating_add(f.row) || col < ox.saturating_add(f.col) {
                continue;
            }
            let local_row = row.saturating_sub(oy.saturating_add(f.row)) as usize;
            let local_col = col.saturating_sub(ox.saturating_add(f.col));
            let mut best: Option<(usize, usize, usize)> = None;
            for (r, frow) in f.rows.iter().enumerate().take(local_row + 1) {
                let row_offset = local_row - r;
                for surface in &frow.hits {
                    if row_offset < usize::from(surface.height.max(1))
                        && local_col >= surface.col
                        && local_col < surface.col.saturating_add(surface.width)
                        && best.is_none_or(|(_, _, order)| surface.order > order)
                    {
                        best = Some((r, surface.item, surface.order));
                    }
                }
            }
            if let Some((r, i, _)) = best {
                return Some((fi, r, i));
            }
        }
        None
    }

    fn mouse_in_content_area(&self, col: u16, row: u16) -> bool {
        let a = self.last_content_area;
        col >= a.x
            && col < a.x.saturating_add(a.width)
            && row >= a.y
            && row < a.y.saturating_add(a.height)
    }

    fn terminal_drag_target(&self) -> Option<usize> {
        match self.selected_link()? {
            Link::Form { form, field } => {
                self.browser
                    .as_ref()?
                    .doc
                    .forms
                    .get(form)?
                    .fields
                    .get(field)?
                    .live_node
            }
            Link::JsClick { node, .. } => Some(node),
            _ => None,
        }
    }
    fn terminal_drag_action(&mut self, action: crate::js::PageDrag) -> bool {
        self.live_page.as_ref().is_some_and(|page| {
            page.try_send_user(crate::js::PageCmd::PageDrag(action))
                .is_ok()
        })
    }

    /// HTTP 2D navigation: Enter follows, Backspace goes back (Alt-Left/
    /// Alt-Right are history back/forward), Up/Down move the selection to
    /// the nearest interactive item in an adjacent row, Left/Right step
    /// between items (spilling to adjacent rows), Esc closes. The arrows
    /// are free here because nav lives on Enter/Backspace — the HTTP-only
    /// layout model.
    fn http_nav(&mut self, key: KeyEvent) {
        use crate::js::PageDrag;
        if self.keyboard_drag {
            match key.code {
                KeyCode::Esc | KeyCode::Char('d' | 'D') => {
                    if self.terminal_drag_action(PageDrag::Cancel) {
                        self.keyboard_drag = false;
                    }
                    return;
                }
                KeyCode::Enter => {
                    if self.terminal_drag_action(PageDrag::Drop(self.terminal_drag_target())) {
                        self.keyboard_drag = false;
                    }
                    return;
                }
                KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right
                    if key.modifiers.is_empty() =>
                {
                    self.http_move(
                        if matches!(key.code, KeyCode::Up | KeyCode::Left) {
                            -1
                        } else {
                            1
                        },
                        matches!(key.code, KeyCode::Left | KeyCode::Right),
                    );
                    self.terminal_drag_action(PageDrag::Over(self.terminal_drag_target()));
                    return;
                }
                _ => return,
            }
        }
        // A terminal may report only key presses. As with picker
        // shortcuts, send one complete sequence to the resident page.
        if key.modifiers == (KeyModifiers::ALT | KeyModifiers::SHIFT)
            && let KeyCode::Char(ch) = key.code
            && ch.is_ascii_alphanumeric()
            && let Some(handle) = &self.live_page
        {
            use crate::core::{Key, KeyInput, KeyState, Modifiers};
            let code = if ch.is_ascii_digit() {
                format!("Digit{ch}")
            } else {
                format!("Key{}", ch.to_ascii_uppercase())
            };
            for state in [KeyState::Pressed, KeyState::Released] {
                let input = KeyInput {
                    key: Key::Character(ch.into()),
                    code: code.clone(),
                    location: 0,
                    state,
                    modifiers: Modifiers {
                        alt: true,
                        shift: true,
                        ..Default::default()
                    },
                    repeat: state == KeyState::Pressed && key.kind == KeyEventKind::Repeat,
                    composing: false,
                };
                let _ = handle.try_send_user(crate::js::PageCmd::Key { node: None, input });
            }
            return;
        }
        self.notice = false;
        let page = i64::from(self.last_inner.1.max(2)) - 1;
        match key.code {
            KeyCode::Char('d' | 'D')
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                if let Some(node) = self.terminal_drag_target()
                    && self.terminal_drag_action(PageDrag::Lift(node))
                {
                    self.keyboard_drag = true;
                    self.status = "Drag · arrows choose target · Enter drops · Esc cancels".into();
                }
            }
            KeyCode::F(4) => {
                if let Some(Link::Form { form, field }) = self.selected_link() {
                    self.request_input_picker(form, field, true);
                }
            }
            KeyCode::Up => self.http_move(-1, false),
            KeyCode::Down => self.http_move(1, false),
            // Alt-Left/Alt-Right = history back/forward (the traditional
            // browser pair), checked before the plain-arrow selection moves.
            KeyCode::Left if key.modifiers.contains(KeyModifiers::ALT) => {
                self.leave_page(Leave::Back)
            }
            KeyCode::Right if key.modifiers.contains(KeyModifiers::ALT) => {
                self.leave_page(Leave::Forward)
            }
            // In a carousel, ←/→ scroll the strip a card at a time; elsewhere
            // they move the selection laterally.
            KeyCode::Left if self.scroll_selected_carousel(-1) => {}
            KeyCode::Right if self.scroll_selected_carousel(1) => {}
            KeyCode::Left => self.http_move(-1, true),
            KeyCode::Right => self.http_move(1, true),
            // PgUp/PgDn scroll the region under the cursor, if any (chaining to
            // the document at its boundary); otherwise they page the document.
            KeyCode::PageUp if self.region_page_scroll(-1) => {}
            KeyCode::PageDown if self.region_page_scroll(1) => {}
            KeyCode::PageUp => self.http_scroll(-page),
            KeyCode::PageDown => self.http_scroll(page),
            KeyCode::Home => self.http_scroll(i64::MIN / 2),
            KeyCode::End => self.http_scroll(i64::MAX / 2),
            KeyCode::Enter => self.browser_follow(),
            KeyCode::Backspace => self.leave_page(Leave::Back),
            KeyCode::Char('v' | 'V') => self.open_in_mpv(),
            KeyCode::Char('y' | 'Y') => self.yank_selected_url(),
            KeyCode::Esc => self.stop_loading(),
            _ => {}
        }
    }

    /// Absolute terminal-cell hit-test: which drawn scrollbar (if any) covers
    /// `(col,row)`. The vertical bar (right-border track) is tested first; a
    /// carousel bar never overlaps it, so the order is only for determinism.
    fn scrollbar_at(&self, col: u16, row: u16) -> Option<ScrollDrag> {
        if let Some(v) = self.last_vbar
            && rect_has(v.rect, col, row)
        {
            return Some(ScrollDrag::Vertical);
        }
        self.last_hbars
            .iter()
            .find(|h| rect_has(h.rect, col, row))
            .map(|h| ScrollDrag::Carousel(h.car))
    }

    /// Seek the grabbed scrollbar to the pointer position (the drag body).
    fn seek_scroll_drag(&mut self, col: u16, row: u16) {
        match self.scroll_drag {
            Some(ScrollDrag::Vertical) => self.vbar_seek(row),
            Some(ScrollDrag::Carousel(car)) => self.hbar_seek(car, col),
            None => {}
        }
    }

    /// Map a pointer row on the vertical scrollbar track to a scroll position
    /// (thumb centered on the cursor) and apply it — to the principal region's
    /// voffset when the bar tracks one, else to the document scroll.
    fn vbar_seek(&mut self, row: u16) {
        let Some(v) = self.last_vbar else { return };
        let pos = track_position(v.rect.y, v.rect.height, row, v.content, v.viewport);
        if v.principal {
            let Some(g) = self.browser.as_mut() else {
                return;
            };
            let wb = g.doc.principal_region_mut().map(|rg| {
                rg.voffset = pos.min(rg.max_voffset());
                rg.voffset_from_page = false;
                (rg.live_node, rg.voffset)
            });
            if let Some((node, voff)) = wb {
                self.region_writeback(node, voff);
            }
        } else {
            let height = self.last_inner.1.max(1) as usize;
            let Some(g) = self.browser.as_mut() else {
                return;
            };
            let max_scroll = g.doc.rows.len().saturating_sub(height);
            g.scroll = pos.min(max_scroll);
            // Re-aim the selection into the viewport if it scrolled away.
            if let Some((r, _)) = g.sel_item
                && (r < g.scroll || r >= g.scroll + height)
            {
                g.sel_item = Self::http_first_visible_item(g, height);
            }
        }
    }

    /// Map a pointer column on a carousel's horizontal scrollbar track to a
    /// strip offset (thumb centered on the cursor) and apply it.
    fn hbar_seek(&mut self, car: usize, col: u16) {
        let Some(h) = self.last_hbars.iter().find(|h| h.car == car).copied() else {
            return;
        };
        let Some(g) = self.browser.as_mut() else {
            return;
        };
        let Some(c) = g.doc.carousels.get_mut(car) else {
            return;
        };
        let max_off = c.max_offset() as usize;
        if max_off == 0 {
            return;
        }
        let pos = track_position(
            h.rect.x,
            h.rect.width,
            col,
            c.width as usize,
            c.view_width() as usize,
        );
        c.offset = pos.min(max_off) as u16;
    }

    /// If the selection sits in a horizontal carousel, scroll it one card
    /// (`dir` ±1) and re-anchor the selection to the first card now visible.
    /// Returns whether a carousel handled the key.
    fn scroll_selected_carousel(&mut self, dir: i32) -> bool {
        // The strip to scroll: the one holding the current selection, else the
        // one under the mouse cursor (a seamless hover-scroll, like the region
        // wheel — no injected buttons required; the page defines itself).
        let Some(idx) = self.carousel_to_scroll() else {
            return false;
        };
        let Some(g) = self.browser.as_mut() else {
            return false;
        };
        g.doc.carousels[idx].scroll_cards(dir);
        // Re-anchor onto the first interactive card now in the band, so the
        // highlight stays visible and Enter follows something on screen.
        let c = g.doc.carousels[idx].clone();
        let target = (c.start..c.end).find_map(|r| {
            g.doc
                .rows
                .get(r)?
                .items
                .iter()
                .enumerate()
                .find_map(|(i, it)| {
                    (it.link.is_some() && it.col >= c.left && c.shows(it.col, it.width))
                        .then_some((r, i))
                })
        });
        if let Some(sel) = target {
            g.sel_item = Some(sel);
        }
        true
    }

    /// The carousel `←/→` should scroll: the one holding the current selection,
    /// else the one under the mouse cursor (hover-scroll).
    fn carousel_to_scroll(&self) -> Option<usize> {
        let g = self.browser.as_ref()?;
        if let Some((row, _)) = g.sel_item
            && let Some(idx) = g.doc.carousels.iter().position(|c| c.contains_row(row))
        {
            return Some(idx);
        }
        let (col, row) = self.last_mouse?;
        if !self.mouse_in_content_area(col, row) || !g.doc.laid_out() {
            return None;
        }
        let doc_row = g.scroll + row.saturating_sub(self.last_content_area.y) as usize;
        let local_col = col.saturating_sub(self.last_content_area.x);
        g.doc
            .carousels
            .iter()
            .position(|c| c.contains_row(doc_row) && local_col >= c.left && local_col < c.right)
    }

    /// Interactive item indices on a row (followable links; form controls
    /// fold in later).
    fn row_interactives(row: &crate::layout2::Row) -> Vec<usize> {
        Self::row_interactives_excluding(row, crate::layout2::NO_NODE)
    }

    /// Interactive item indices on a row, excluding pieces of `skip` (a
    /// link that wrapped onto this row) so navigation steps link-to-link
    /// rather than through one link's own wrapped fragments.
    fn row_interactives_excluding(row: &crate::layout2::Row, skip: usize) -> Vec<usize> {
        row.items
            .iter()
            .enumerate()
            .filter(|(_, it)| {
                it.link.is_some() && (skip == crate::layout2::NO_NODE || it.node != skip)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// The first interactive item in the viewport, `(row, item)`. Reads
    /// through `effective_row` so scroll-region content (merged into its
    /// band) is selectable by keyboard exactly as it is by mouse.
    fn http_first_visible_item(g: &BrowserView, height: usize) -> Option<(usize, usize)> {
        let end = (g.scroll + height).min(g.doc.rows.len());
        (g.scroll..end).find_map(|r| {
            Self::row_interactives(&crate::layout2::effective_row(
                &g.doc.rows,
                &g.doc.regions,
                r,
            ))
            .first()
            .map(|&i| (r, i))
        })
    }

    /// Every interactive target on screen, from the scrolling document and the
    /// pinned fixed layers, with its screen row and `[left, right)` columns.
    fn screen_targets(g: &BrowserView, height: usize) -> Vec<(NavTarget, usize, u16, u16)> {
        let mut out = Vec::new();
        let end = (g.scroll + height).min(g.doc.rows.len());
        for r in g.scroll..end {
            let row = crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r);
            for (i, start, width, _) in crate::layout2::visual_columns(&row, &g.doc.carousels, r) {
                if row.items[i].is_interactive() {
                    out.push((
                        NavTarget::Doc(r, i),
                        r - g.scroll,
                        start,
                        start.saturating_add(width.max(1)),
                    ));
                }
            }
        }
        for (fi, layer) in g.doc.fixed.iter().enumerate() {
            for (r, row) in layer.rows.iter().enumerate() {
                let y = usize::from(layer.row) + r;
                if y >= height {
                    break;
                }
                for (i, item) in row.items.iter().enumerate() {
                    if item.is_interactive() {
                        let left = layer.col.saturating_add(item.col);
                        out.push((
                            NavTarget::Fixed(fi, r, i),
                            y,
                            left,
                            left.saturating_add(item.width.max(1)),
                        ));
                    }
                }
            }
        }
        out
    }

    /// Left/Right from a target into another layer — the document beside a
    /// pinned rail, or a rail beside the document: the nearest target in that
    /// direction by screen row, then by distance. Returns whether it moved.
    fn http_move_across_layers(g: &mut BrowserView, height: usize, dir: i64) -> bool {
        let current = match (g.sel_fixed, g.sel_item) {
            (Some((fi, r, i)), _) => NavTarget::Fixed(fi, r, i),
            (None, Some((r, i))) => NavTarget::Doc(r, i),
            (None, None) => return false,
        };
        let targets = Self::screen_targets(g, height);
        let Some(&(_, row, left, right)) = targets.iter().find(|target| target.0 == current) else {
            return false;
        };
        let best = targets
            .iter()
            .filter(|target| target.0.layer() != current.layer())
            .filter(|target| {
                if dir > 0 {
                    target.2 >= right
                } else {
                    target.3 <= left
                }
            })
            .min_by_key(|target| {
                let gap = if dir > 0 {
                    target.2 - right
                } else {
                    left - target.3
                };
                (target.1.abs_diff(row), gap)
            });
        match best {
            Some(&(NavTarget::Doc(r, i), ..)) => {
                g.sel_item = Some((r, i));
                g.sel_fixed = None;
                true
            }
            Some(&(NavTarget::Fixed(fi, r, i), ..)) => {
                g.sel_fixed = Some((fi, r, i));
                g.sel_item = None;
                true
            }
            None => false,
        }
    }

    /// Left/Right to the nearest link on the same row of a pinned rail.
    fn fixed_row_step(g: &mut BrowserView, (fi, r, i): (usize, usize, usize), dir: i64) -> bool {
        let Some(row) = g.doc.fixed.get(fi).and_then(|layer| layer.rows.get(r)) else {
            return false;
        };
        let Some(col) = row.items.get(i).map(|item| item.col) else {
            return false;
        };
        let next = row
            .items
            .iter()
            .enumerate()
            .filter(|&(j, item)| {
                j != i
                    && item.is_interactive()
                    && if dir > 0 {
                        item.col > col
                    } else {
                        item.col < col
                    }
            })
            .min_by_key(|(_, item)| item.col.abs_diff(col))
            .map(|(j, _)| j);
        if let Some(j) = next {
            g.sel_fixed = Some((fi, r, j));
            true
        } else {
            false
        }
    }

    /// Move the item selection. `horizontal` steps within/between rows in
    /// document order; otherwise it jumps to the column-nearest item in an
    /// adjacent row. The page scrolls to keep the new selection visible.
    /// Every INTERACTIVE item in the pinned fixed layer, as `(fixed, row, item)`
    /// addresses in reading order — the keyboard-navigable rail links. Layers
    /// composited beneath the document are included: their links are painted
    /// and pointer-reachable wherever the document leaves them uncovered.
    fn fixed_interactives(g: &BrowserView) -> Vec<(usize, usize, usize)> {
        let mut out = Vec::new();
        for (fi, f) in g.doc.fixed.iter().enumerate() {
            for (r, row) in f.rows.iter().enumerate() {
                for (i, it) in row.items.iter().enumerate() {
                    if it.is_interactive() {
                        out.push((fi, r, i));
                    }
                }
            }
        }
        out
    }

    fn http_move(&mut self, dir: i64, horizontal: bool) {
        self.http_move_inner(dir, horizontal);
        // The selection is the terminal's pointer (her call): arrowing onto an
        // element hovers it, so hover-driven UI (Steam's preview pane) works
        // from the keyboard. Dwell-gated like the mouse path — key repeat
        // commits only the target the selection rests on.
        self.sync_page_hover_selection();
    }

    fn http_move_inner(&mut self, dir: i64, horizontal: bool) {
        let height = self.last_inner.1.max(1) as usize;
        let Some(g) = &mut self.browser else { return };
        // The pinned rail links are keyboard-navigable like any other link — no
        // special-casing beyond WHERE they draw. The selection cycles: document
        // items → (boundary) → rail links → (boundary) → document items.
        let fixed = Self::fixed_interactives(g);

        // Selection is in a pinned rail: Left/Right first move along its own
        // row, then across to the document or another rail beside it; other
        // steps go through the rail links, and past the end drop back into
        // the document.
        if let Some(cur) = g.sel_fixed {
            if horizontal
                && (Self::fixed_row_step(g, cur, dir)
                    || Self::http_move_across_layers(g, height, dir))
            {
                self.http_keep_visible();
                return;
            }
            // An icon and its label are two items of one link (a rail's nav
            // entries): step to the next different target.
            let link_of =
                |(fi, r, i): (usize, usize, usize)| g.doc.fixed[fi].rows[r].items[i].link.clone();
            let current_link = link_of(cur);
            let mut next = fixed
                .iter()
                .position(|&t| t == cur)
                .map(|p| p as i64 + dir)
                .filter(|&n| n >= 0 && (n as usize) < fixed.len());
            while let Some(n) = next
                && link_of(fixed[n as usize]) == current_link
            {
                next = Some(n + dir).filter(|&n| n >= 0 && (n as usize) < fixed.len());
            }
            match next {
                Some(n) => g.sel_fixed = Some(fixed[n as usize]),
                None => {
                    g.sel_fixed = None;
                    g.sel_item = Self::http_first_visible_item(g, height);
                }
            }
            self.http_keep_visible();
            return;
        }

        // No selection yet: the first document item, else the first rail link.
        let Some((cr, ci)) = g.sel_item else {
            g.sel_item = Self::http_first_visible_item(g, height);
            if g.sel_item.is_none() && !fixed.is_empty() {
                g.sel_fixed = Some(fixed[0]);
            }
            self.http_keep_visible();
            return;
        };

        // A selection on scroll-region content steps through the region's
        // WHOLE buffer vertically (auto-scrolling its window), not just the
        // rows it happens to show; only when the buffer is exhausted does
        // the step fall out into the surrounding document.
        if !horizontal {
            let origin = crate::layout2::item_origin(&g.doc.rows, &g.doc.regions, cr, ci);
            if let crate::layout2::ItemOrigin::Region {
                region,
                brow,
                bitem,
            } = origin
                && self.region_step_vertical(region, brow, bitem, dir)
            {
                return;
            }
        }

        let Some(g) = &mut self.browser else { return };
        let target = if horizontal {
            Self::http_step_horizontal(&g.doc.rows, &g.doc.regions, cr, ci, dir)
        } else {
            Self::http_step_vertical(&g.doc.rows, &g.doc.regions, cr, ci, dir)
        };
        // Left/Right past the last target on this row moves to the pinned
        // rail beside it before spilling into another document row.
        if horizontal
            && target.is_none_or(|(row, _)| row != cr)
            && Self::http_move_across_layers(g, height, dir)
        {
            self.http_keep_visible();
            return;
        }
        if let Some(next) = target {
            g.sel_item = Some(next);
        } else if !fixed.is_empty() {
            // No further document item this way → enter the pinned rails.
            g.sel_item = None;
            g.sel_fixed = Some(if dir > 0 {
                fixed[0]
            } else {
                fixed[fixed.len() - 1]
            });
        }
        self.http_keep_visible();
    }

    /// Vertical keyboard step within a scroll region's buffer: find the
    /// column-nearest interactive on the nearest buffer row in `dir`, shift
    /// the window minimally to reveal it (a wheel-like user scroll, written
    /// back to the live element), and select it at its band position.
    /// Returns false when no further interactive exists in the buffer that
    /// way — the caller steps out into the document.
    fn region_step_vertical(&mut self, region: usize, brow: usize, bitem: usize, dir: i64) -> bool {
        let Some(g) = &mut self.browser else {
            return false;
        };
        let Some(rg) = g.doc.regions.get_mut(region) else {
            return false;
        };
        let cur = rg.buffer.get(brow).and_then(|r| r.items.get(bitem));
        let cur_col = cur.map_or(0, |it| it.col);
        let cur_node = cur.map_or(crate::layout2::NO_NODE, |it| it.node);
        let candidates: Box<dyn Iterator<Item = usize>> = if dir > 0 {
            Box::new((brow + 1)..rg.buffer.len())
        } else {
            Box::new((0..brow).rev())
        };
        let mut hit = None;
        for br in candidates {
            // Only items the merge will show (inside the scrollport's right
            // edge) — a clipped item has no merged index to select.
            let best = rg.buffer[br]
                .items
                .iter()
                .enumerate()
                .filter(|(_, it)| {
                    it.link.is_some()
                        && it.col < rg.width
                        && (cur_node == crate::layout2::NO_NODE || it.node != cur_node)
                })
                .min_by_key(|(_, it)| (i32::from(it.col) - i32::from(cur_col)).abs())
                .map(|(bi, _)| bi);
            if let Some(bi) = best {
                hit = Some((br, bi));
                break;
            }
        }
        let Some((br, bi)) = hit else { return false };
        // Minimal window shift to reveal the target row.
        let rh = (rg.height as usize).max(1);
        if br < rg.voffset {
            rg.voffset = br;
        } else if br >= rg.voffset + rh {
            rg.voffset = br + 1 - rh;
        }
        rg.voffset_from_page = false;
        let band = rg.start_row + (br - rg.voffset);
        let writeback = (rg.live_node, rg.voffset);
        // The target's merged index in the (freshly scrolled) effective row.
        let row = crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, band);
        let idx = (0..row.items.len()).find(|&i| {
            matches!(
                crate::layout2::item_origin(&g.doc.rows, &g.doc.regions, band, i),
                crate::layout2::ItemOrigin::Region { region: r2, brow: b2, bitem: i2 }
                    if r2 == region && b2 == br && i2 == bi
            )
        });
        let Some(idx) = idx else { return false };
        g.sel_item = Some((band, idx));
        g.sel_fixed = None;
        self.http_keep_visible();
        self.region_writeback(writeback.0, writeback.1);
        true
    }

    /// Next interactive item in document order from `(cr, ci)`, scanning
    /// items on the current row first, then spilling into later/earlier
    /// rows. Rows are read through `effective_row`, so a scroll region's
    /// visible window is stepped through like any other content.
    fn http_step_horizontal(
        rows: &[crate::layout2::Row],
        regions: &[crate::layout2::Region],
        cr: usize,
        ci: usize,
        dir: i64,
    ) -> Option<(usize, usize)> {
        let eff = |r: usize| crate::layout2::effective_row(rows, regions, r);
        let here_row = eff(cr);
        let cur_node = here_row
            .items
            .get(ci)
            .map_or(crate::layout2::NO_NODE, |it| it.node);
        let here = Self::row_interactives_excluding(&here_row, cur_node);
        if dir > 0 {
            if let Some(&i) = here.iter().find(|&&i| i > ci) {
                return Some((cr, i));
            }
            ((cr + 1)..rows.len()).find_map(|r| {
                Self::row_interactives_excluding(&eff(r), cur_node)
                    .first()
                    .map(|&i| (r, i))
            })
        } else {
            if let Some(&i) = here.iter().rev().find(|&&i| i < ci) {
                return Some((cr, i));
            }
            (0..cr).rev().find_map(|r| {
                Self::row_interactives_excluding(&eff(r), cur_node)
                    .last()
                    .map(|&i| (r, i))
            })
        }
    }

    /// The interactive item in the next row (in `dir`) whose column is
    /// nearest the current item's column. Rows are read through
    /// `effective_row` (scroll-region windows included).
    fn http_step_vertical(
        rows: &[crate::layout2::Row],
        regions: &[crate::layout2::Region],
        cr: usize,
        ci: usize,
        dir: i64,
    ) -> Option<(usize, usize)> {
        let eff = |r: usize| crate::layout2::effective_row(rows, regions, r);
        let here_row = eff(cr);
        let cur_col = here_row.items.get(ci).map_or(0, |it| it.col);
        let cur_node = here_row
            .items
            .get(ci)
            .map_or(crate::layout2::NO_NODE, |it| it.node);
        let candidates: Box<dyn Iterator<Item = usize>> = if dir > 0 {
            Box::new((cr + 1)..rows.len())
        } else {
            Box::new((0..cr).rev())
        };
        for r in candidates {
            let row = eff(r);
            let inter = Self::row_interactives_excluding(&row, cur_node);
            if let Some(&best) = inter
                .iter()
                .min_by_key(|&&i| (i32::from(row.items[i].col) - i32::from(cur_col)).abs())
            {
                return Some((r, best));
            }
        }
        None
    }

    /// Scroll the HTTP viewport by `delta` rows, dropping any selection
    /// that scrolls out of view onto the nearest visible interactive item.
    fn http_scroll(&mut self, delta: i64) {
        // A locked-viewport page scrolls its principal region as "the page"
        // (PgUp/PgDn off a region, Home/End); its `rows` hold no scroll content.
        if self.scroll_principal_region(delta) {
            return;
        }
        let height = self.last_inner.1.max(1) as usize;
        let Some(g) = &mut self.browser else { return };
        let max_scroll = g.doc.rows.len().saturating_sub(height);
        let target = (g.scroll as i64)
            .saturating_add(delta)
            .clamp(0, max_scroll as i64);
        g.scroll = target as usize;
        // Re-aim the selection into the viewport if it scrolled away.
        if let Some((r, _)) = g.sel_item
            && (r < g.scroll || r >= g.scroll + height)
        {
            g.sel_item = Self::http_first_visible_item(g, height);
        } else if g.sel_item.is_none() {
            g.sel_item = Self::http_first_visible_item(g, height);
        }
    }

    /// Scroll just enough that the selected item's row is on screen,
    /// keeping it roughly centered when it would otherwise be clipped.
    fn http_keep_visible(&mut self) {
        let height = self.last_inner.1.max(1) as usize;
        let Some(g) = &mut self.browser else { return };
        let Some((r, _)) = g.sel_item else { return };
        let max_scroll = g.doc.rows.len().saturating_sub(height);
        if r < g.scroll {
            g.scroll = r.min(max_scroll);
        } else if r >= g.scroll + height {
            g.scroll = r.saturating_sub(height / 2).min(max_scroll);
        }
    }

    /// One Up/Down press, gopherus-style. If the adjacent line is also a
    /// link, the highlight steps onto it (the page scrolls along once the
    /// selection has reached the center of the screen, so it tends to stay
    /// there except near the document's ends). Otherwise the page scrolls
    /// under the sticky selection, and `browser_retarget` decides when a
    /// new link takes the highlight. With the page pinned at either end,
    /// the highlight walks between the visible links instead.
    fn browser_arrow(&mut self, dir: i64) {
        let height = self.last_inner.1.max(1) as i64;
        let center_row = (height - 1) / 2;
        let Some(g) = &mut self.browser else { return };
        let len = g.doc.lines.len() as i64;
        let max_scroll = (len - height).max(0);

        // Adjacent link: the highlight transitions instead of sticking.
        if let Some(sel) = g.selected {
            let next = sel as i64 + dir;
            if (0..len).contains(&next) && g.doc.lines[next as usize].link.is_some() {
                g.selected = Some(next as usize);
                let row = next - g.scroll as i64;
                if dir > 0 && row > center_row && (g.scroll as i64) < max_scroll {
                    g.scroll += 1;
                } else if dir < 0 && row < center_row && g.scroll > 0 {
                    g.scroll -= 1;
                }
                return;
            }
        }

        let can_scroll = if dir > 0 {
            (g.scroll as i64) < max_scroll
        } else {
            g.scroll > 0
        };
        if can_scroll {
            g.scroll = (g.scroll as i64 + dir) as usize;
            self.browser_retarget(dir);
        } else {
            self.browser_walk(dir);
        }
    }

    /// Scroll the viewport by `delta` lines (wheel, page keys, jumps) and
    /// re-aim the highlight. When the viewport can't move and
    /// `walk_at_edge` is set, step the highlight instead.
    fn browser_scroll(&mut self, delta: i64, walk_at_edge: bool) {
        let height = self.last_inner.1.max(1) as i64;
        let Some(g) = &mut self.browser else { return };
        // HTTP laid-out docs index by `rows` (their `lines` is empty), and
        // use the 2D item selection, not the gopherus line highlight. The
        // wheel is the one pure viewport scroll: move `scroll` line-by-line,
        // clamp, and leave the selection where it is.
        if g.doc.laid_out() {
            let max_scroll = (g.doc.rows.len() as i64 - height).max(0);
            g.scroll = (g.scroll as i64).saturating_add(delta).clamp(0, max_scroll) as usize;
            return;
        }
        let len = g.doc.lines.len() as i64;
        let max_scroll = (len - height).max(0);
        let target = (g.scroll as i64).saturating_add(delta).clamp(0, max_scroll);
        let moved = target != g.scroll as i64;
        g.scroll = target as usize;
        let dir = if delta >= 0 { 1 } else { -1 };
        if moved {
            self.browser_retarget(dir);
        } else if walk_at_edge && delta != 0 {
            self.browser_walk(dir);
        }
    }

    /// Route a wheel scroll. A wheel with the cursor over a scroll region
    /// scrolls ONLY that region — and TRAPS the scroll there: even at the
    /// region's boundary the wheel never leaks to the page (her call — a region
    /// must never scroll the whole canvas while the cursor is inside it; this is
    /// `overscroll-behavior: contain`, NOT the chaining `auto`). Off any region,
    /// the document scrolls as before. `delta` rows, positive = down.
    fn browser_wheel(&mut self, delta: i64, col: u16, row: u16) {
        if let Some(path) = self.region_path_under(col, row) {
            // A user wheel overrides the page's pin: write the new scrollTop back
            // so a conditional chat learns we scrolled and stops following.
            if let Some((node, voff)) = self.scroll_region_path(&path, delta) {
                self.region_writeback(node, voff);
            }
            return; // trapped in the (deepest) region — never chains to the doc
        }
        // Off any region: a locked-viewport page scrolls its principal region as
        // "the page" (its content isn't in `rows`); else the document scrolls.
        if self.scroll_principal_region(delta) {
            return;
        }
        self.browser_scroll(delta, true);
    }

    /// Scroll the region addressed by `path` (a chain of nested-region indices,
    /// outermost first) by `delta`; returns the deepest region's live node +
    /// new offset when it moved (for the scrollTop write-back). This is what
    /// makes a scroll container NESTED inside another independently scrollable.
    fn scroll_region_path(&mut self, path: &[usize], delta: i64) -> Option<(Option<usize>, usize)> {
        let g = self.browser.as_mut()?;
        let (&last, parents) = path.split_last()?;
        let mut regions = &mut g.doc.regions;
        for &idx in parents {
            regions = &mut regions.get_mut(idx)?.regions;
        }
        let rg = regions.get_mut(last)?;
        let moved = rg.scroll_by(delta);
        if moved {
            rg.voffset_from_page = false;
        }
        moved.then_some((rg.live_node, rg.voffset))
    }

    /// Scroll the page's PRINCIPAL scroll region (a locked-viewport app shell —
    /// Twitch and every SPA — keeps its whole content in a region, not in
    /// `rows`) by `delta` rows, AS "the page": write the new scrollTop back to
    /// the live engine and mark it user-driven so `carry_region_offsets` keeps
    /// this position across the re-render. Returns whether a principal region
    /// existed — when it does, the page-level gesture (wheel off a nested
    /// region, PgUp/PgDn, Home/End) is consumed by it (there is nothing else to
    /// scroll), even at a boundary.
    fn scroll_principal_region(&mut self, delta: i64) -> bool {
        let Some(g) = self.browser.as_mut() else {
            return false;
        };
        let Some(rg) = g.doc.principal_region_mut() else {
            return false;
        };
        let wb = rg.scroll_by(delta).then(|| {
            rg.voffset_from_page = false;
            (rg.live_node, rg.voffset)
        });
        if let Some((node, voff)) = wb {
            self.region_writeback(node, voff);
        }
        true
    }

    /// The DEEPEST scroll region under the cursor, as a path of nested-region
    /// indices (outermost first) — a wheel/key routes here, so the innermost
    /// scroller wins (CSS: the event targets the deepest scroll container).
    fn region_path_under(&self, col: u16, row: u16) -> Option<Vec<usize>> {
        if !self.mouse_in_content_area(col, row) {
            return None;
        }
        let g = self.browser.as_ref()?;
        if !g.doc.laid_out() {
            return None;
        }
        let mut r = g.scroll + row.saturating_sub(self.last_content_area.y) as usize;
        let mut c = col.saturating_sub(self.last_content_area.x);
        let mut regions: &[crate::layout2::Region] = &g.doc.regions;
        let mut path = Vec::new();
        loop {
            let idx = regions
                .iter()
                .position(|rg| rg.contains_row(r) && rg.contains_col(c))?;
            path.push(idx);
            let rg = &regions[idx];
            // Descend into this region's buffer coordinates.
            let buf_row = rg.voffset + (r - rg.start_row);
            let buf_col = c.saturating_sub(rg.left);
            if rg
                .regions
                .iter()
                .any(|nr| nr.contains_row(buf_row) && nr.contains_col(buf_col))
            {
                regions = &rg.regions;
                r = buf_row;
                c = buf_col;
            } else {
                return Some(path);
            }
        }
    }

    /// The region addressed by `path` (read-only) — for reading the deepest
    /// region's page size.
    fn region_at_path(&self, path: &[usize]) -> Option<&crate::layout2::Region> {
        let g = self.browser.as_ref()?;
        let mut rg = g.doc.regions.get(*path.first()?)?;
        for &idx in &path[1..] {
            rg = rg.regions.get(idx)?;
        }
        Some(rg)
    }

    /// The index of the scroll region whose scrollport is under the cursor
    /// `(col, row)` (absolute terminal cells), if any.
    /// PgUp/PgDn over a scroll region scrolls THAT region by a page (its own
    /// height), using the last hovered cell ("scroll the hovered region") — the
    /// deepest one when scrollers are nested. Returns whether the cursor was
    /// over a region (which then TRAPS the page key — never pages the document
    /// — to match the wheel); otherwise `false` and the document pages as usual.
    fn region_page_scroll(&mut self, dir: i64) -> bool {
        let Some((col, row)) = self.last_mouse else {
            return false;
        };
        let Some(path) = self.region_path_under(col, row) else {
            return false;
        };
        // A page is the scrollport height less one row of overlap (mirrors the
        // document's `last_inner.1 - 1` page step).
        let page = self
            .region_at_path(&path)
            .map_or(1, |rg| (i64::from(rg.height) - 1).max(1));
        if let Some((node, voff)) = self.scroll_region_path(&path, dir * page) {
            self.region_writeback(node, voff);
        }
        true // over a region ⇒ trap the key (don't fall through to the document)
    }

    fn pending_browser_wrap_target(&self) -> Option<(usize, bool)> {
        let width = (self.last_inner.0 as usize).max(10);
        let cp437 = self.encoding == Encoding::Cp437;
        let g = self.browser.as_ref()?;
        let cp437 = g
            .doc
            .gopher
            .as_ref()
            .map_or(cp437 && matches!(g.doc.url, Link::Gopher(_)), |v| {
                v.encoding == gopher::Encoding::Cp437
            });
        if (g.doc.raw.is_empty() && g.doc.dict.is_none())
            || (g.doc.wrapped_to == width && g.doc.cp437 == cp437)
        {
            return None;
        }
        Some((width, cp437))
    }

    /// Re-wrap (and re-decode) the current document when the panel width
    /// or the encoding changed since it was parsed — including documents
    /// restored from history at an older width. The selection is carried
    /// over by its position in the document's link order.
    fn sync_browser_wrap(&mut self) {
        let live_html = self.live_page.is_some()
            && self
                .browser
                .as_ref()
                .is_some_and(|g| matches!(g.doc.url, Link::Http(_)));
        if live_html {
            return;
        }
        let width = (self.last_inner.0 as usize).max(10);
        let cp437 = self.encoding == Encoding::Cp437;
        let height = self.last_inner.1.max(1) as usize;
        let font = self.picker.font_size();
        let Some(g) = &mut self.browser else { return };
        let cp437 = g
            .doc
            .gopher
            .as_ref()
            .map_or(cp437 && matches!(g.doc.url, Link::Gopher(_)), |v| {
                v.encoding == gopher::Encoding::Cp437
            });
        if (g.doc.raw.is_empty() && g.doc.dict.is_none())
            || (g.doc.wrapped_to == width && g.doc.cp437 == cp437)
        {
            return;
        }
        let link_ordinal = g.selected.map(|sel| {
            g.doc.lines[..=sel]
                .iter()
                .filter(|l| l.link.is_some())
                .count()
        });
        // For laid-out docs, carry the selection over by its item identity, and
        // the scroll-region offsets so a resize keeps each region's scroll spot.
        let item_target = g.sel_item.and_then(|(r, i)| {
            crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r)
                .items
                .get(i)
                .cloned()
        });
        let mut old_offsets = Vec::new();
        Self::collect_region_offsets(&g.doc.regions, &mut old_offsets);
        let source_row = g
            .doc
            .gopher
            .as_ref()
            .and_then(|v| v.sources.get(g.scroll))
            .or_else(|| g.doc.gemini.as_ref().and_then(|v| v.sources.get(g.scroll)))
            .copied();
        let gemini_view = g.doc.gemini.take();
        let gopher_view = g.doc.gopher.take();
        let finger_view = g.doc.finger.take();
        let whois_page = g.doc.whois.take();
        let rdap_page = g.doc.rdap.take();
        let dict_page = g.doc.dict.take();
        let raw = std::mem::take(&mut g.doc.raw);
        let blobs = g.doc.blobs.take();
        let service_client = g.doc.service_client.take();
        let referrer_policy = g.doc.referrer_policy;
        g.doc = match g.doc.url.clone() {
            url if gemini_view.is_some() => gemini::render(
                url,
                g.doc.meta.as_deref().unwrap_or("text/gemini"),
                &raw,
                width,
                gemini_view.unwrap(),
            ),
            Link::Dict(_) => crate::dict::render(dict_page.expect("DICT page"), width),
            Link::Gopher(url) if gopher_view.is_none() && g.doc.meta.is_some() => {
                let mut doc = http::parse_terminal(
                    &url::Url::parse(&url.to_string()).unwrap(),
                    g.doc.meta.as_deref().unwrap(),
                    &raw,
                    width,
                    height,
                    (font.width, font.height),
                    &self.image_sizes,
                );
                doc.url = Link::Gopher(url);
                doc
            }
            Link::Gopher(url) => {
                let view = gopher_view.unwrap_or_default();
                let reply = crate::text_reply::Reply {
                    body: raw,
                    finished: !view.controls.loading,
                    notice: view.controls.notice.clone(),
                };
                gopher::render(&url, gopher::Page { reply, view }, width)
            }
            Link::Gemini(url) => {
                let meta = g.doc.meta.clone().unwrap_or_default();
                gemini::parse(&url, &meta, &raw, width)
            }
            Link::Http(_) if rdap_page.is_some() => crate::rdap::render(rdap_page.unwrap(), width),
            Link::Http(url) => {
                let meta = g.doc.meta.clone().unwrap_or_default();
                // Seed so typed-in form values survive the re-parse.
                let forms = std::mem::take(&mut g.doc.forms);
                http::parse_seeded_with_svg(
                    &url,
                    &meta,
                    &raw,
                    width,
                    height,
                    (font.width, font.height),
                    Some(&forms),
                    &self.image_sizes,
                    &self.image_alpha,
                    std::mem::take(&mut g.doc.svg_images),
                )
            }
            Link::OneShot(url) if whois_page.is_some() => {
                crate::whois::render(&url, whois_page.unwrap(), width)
            }
            Link::OneShot(url) => match finger_view {
                Some(view) => crate::finger::render(
                    &url,
                    crate::finger::Reply {
                        body: raw,
                        finished: !view.loading,
                        notice: view.notice.clone(),
                    },
                    view,
                    width,
                ),
                None => oneshot::parse(&url, raw, width),
            },
            // Internal pages re-wrap from their raw gemtext source.
            Link::External(s) if s.starts_with("about:") => {
                let body = String::from_utf8_lossy(&raw).into_owned();
                Self::about_doc(s, body, width)
            }
            Link::Form { .. } | Link::JsClick { .. } | Link::External(_) | Link::Telnet { .. } => {
                return;
            }
            Link::Media(_) => return,
        };
        // Same page, same blob mirror (a re-wrap must not orphan blob: images).
        if let Some(source) = source_row
            && let Some(sources) = g
                .doc
                .gopher
                .as_ref()
                .map(|v| &v.sources)
                .or_else(|| g.doc.gemini.as_ref().map(|v| &v.sources))
        {
            g.scroll = sources.iter().position(|&n| n >= source).unwrap_or(0);
        }
        g.doc.blobs = blobs;
        g.doc.service_client = service_client;
        g.doc.referrer_policy = referrer_policy;
        if g.doc.laid_out() {
            // Re-flow at the new width re-laid the rows; re-anchor the
            // selected item by identity and restore region scroll positions. A
            // resize re-wraps the SAME HTML, so the baked scroll signal is stale —
            // the on-screen offset wins (prefer_signal = false).
            Self::carry_region_offsets(&old_offsets, &mut g.doc.regions, false);
            g.sel_item = item_target.and_then(|t| Self::find_item_like(&g.doc, &t));
            let max_scroll = g.doc.rows.len().saturating_sub(height);
            g.scroll = match g.sel_item {
                Some((r, _)) => r.saturating_sub(height / 2).min(max_scroll),
                None => g.scroll.min(max_scroll),
            };
            return;
        }
        g.selected = link_ordinal.and_then(|n| {
            g.doc
                .lines
                .iter()
                .enumerate()
                .filter(|(_, l)| l.link.is_some())
                .map(|(i, _)| i)
                // `n == 0` (the invariant says `selected` is always a link
                // line, but don't underflow on it) → no selection.
                .nth(n.checked_sub(1)?)
        });
        // Keep the selection on screen, roughly centered.
        let max_scroll = g.doc.lines.len().saturating_sub(height);
        g.scroll = match g.selected {
            Some(sel) => sel.saturating_sub(height / 2).min(max_scroll),
            None => g.scroll.min(max_scroll),
        };
    }

    /// Indices of the links currently in the viewport.
    fn browser_visible_links(g: &BrowserView, height: usize) -> Vec<usize> {
        let visible = g.scroll..(g.scroll + height).min(g.doc.lines.len());
        g.doc.lines[visible.clone()]
            .iter()
            .enumerate()
            .filter(|(_, l)| l.link.is_some())
            .map(|(off, _)| visible.start + off)
            .collect()
    }

    /// After the viewport moved: the selection is sticky, but hands the
    /// highlight to the *next* link in the travel direction (nearest in
    /// document order — never skipping over links) whenever that handoff
    /// moves the highlight closer to the center of the screen. Stepping
    /// nearest-first means the highlight walks inward from the page edges
    /// and then sticks near the center. A selection that scrolled off
    /// screen is replaced by the nearest visible link it left behind;
    /// none visible means none highlighted.
    fn browser_retarget(&mut self, dir: i64) {
        let height = self.last_inner.1.max(1) as usize;
        let Some(g) = &mut self.browser else { return };
        let links = Self::browser_visible_links(g, height);
        if links.is_empty() {
            g.selected = None;
            return;
        }
        let center = g.scroll as i64 + (height as i64 - 1) / 2;
        let dist = |i: usize| (i as i64 - center).abs();
        let visible = g.scroll..g.scroll + height;
        match g.selected {
            Some(cur) if visible.contains(&cur) => {
                let next = if dir > 0 {
                    links.iter().copied().find(|&i| i > cur)
                } else {
                    links.iter().rev().copied().find(|&i| i < cur)
                };
                if let Some(next) = next
                    && dist(next) < dist(cur)
                {
                    g.selected = Some(next);
                }
            }
            _ => {
                // The old selection left through one edge (or none existed):
                // take the nearest link from that side of the viewport.
                g.selected = Some(if dir > 0 {
                    links[0]
                } else {
                    *links.last().unwrap()
                });
            }
        }
    }

    /// Step the highlight between the visible links (used when the page
    /// is pinned at the top or bottom of the document).
    fn browser_walk(&mut self, dir: i64) {
        let height = self.last_inner.1.max(1) as usize;
        let Some(g) = &mut self.browser else { return };
        let links = Self::browser_visible_links(g, height);
        g.selected = match (g.selected, links.as_slice()) {
            (_, []) => None,
            (None, links) => Some(if dir > 0 {
                links[0]
            } else {
                *links.last().unwrap()
            }),
            (Some(cur), links) => Some(if dir > 0 {
                links.iter().copied().find(|&i| i > cur).unwrap_or(cur)
            } else {
                links
                    .iter()
                    .rev()
                    .copied()
                    .find(|&i| i < cur)
                    .unwrap_or(cur)
            }),
        };
    }

    fn browser_follow(&mut self) {
        if let Some(link) = self.selected_link() {
            self.browser_follow_link(link);
        }
    }

    fn dict_filter(&mut self, filter: &str) {
        let Some(g) = &mut self.browser else {
            return;
        };
        let Some(page) = &mut g.doc.dict else {
            self.status = "Filter applies to dictionary pages.".into();
            return;
        };
        match page.set_filter(filter) {
            Ok(()) => {
                g.doc.rerender_reply((self.last_inner.0 as usize).max(10));
                g.scroll = 0;
                g.selected = Self::browser_visible_links(g, self.last_inner.1 as usize)
                    .first()
                    .copied();
            }
            Err(error) => self.status = error,
        }
    }

    fn browser_follow_link(&mut self, link: Link) {
        if !self.allow_page_file_navigation(&link) {
            return;
        }
        if let Some(action) = gopher::AskAction::from_link(&link)
            && self.ask_action(action)
        {
            return;
        }
        if let Some(action) = gemini::security::Action::from_link(&link) {
            self.security_action(action);
            return;
        }
        if matches!(&link, Link::External(address) if address == gemini::security::MANAGER) {
            self.open_about("certificates");
            return;
        }
        if let Some(action) = crate::dict::Action::from_link(&link) {
            let Some(g) = &mut self.browser else {
                return;
            };
            let Some(page) = &mut g.doc.dict else {
                return;
            };
            if let Some(command) = page.command_for(&action) {
                self.input = command;
                self.cursor = self.input.chars().count();
                self.select_anchor = None;
                self.mode = Mode::Command;
                return;
            }
            if action == crate::dict::Action::Save {
                self.save_whois(None);
                return;
            }
            if action == crate::dict::Action::SignIn {
                let prompt = page.sign_in_prompt();
                self.open_prompt(prompt);
                return;
            }
            if let crate::dict::Action::Attachment(index) = action {
                match page.attachment_offer(index) {
                    Some(offer) => {
                        self.status = format!("DICT attachment · {}", offer.summary());
                        self.file_dialog = Some(FileDialog { offer, selected: 0 });
                        self.mode = Mode::Session;
                    }
                    None => self.status = String::from("That attachment is not on this page."),
                }
                self.notice = true;
                return;
            }
            match page.apply(&action) {
                Ok(()) => {
                    g.doc.rerender_reply((self.last_inner.0 as usize).max(10));
                    g.scroll = 0;
                    g.selected = Self::browser_visible_links(g, self.last_inner.1 as usize)
                        .first()
                        .copied();
                }
                Err(error) => self.status = error,
            }
            return;
        }
        if let Some(section) = crate::registration::Section::from_link(&link) {
            let Some(g) = &mut self.browser else {
                return;
            };
            if let Some(page) = &mut g.doc.whois {
                page.section = section;
                page.view.changes = false;
            } else if let Some(page) = &mut g.doc.rdap {
                page.section = section;
            } else {
                return;
            }
            g.doc.rerender_reply((self.last_inner.0 as usize).max(10));
            g.scroll = 0;
            g.selected = Self::browser_visible_links(g, self.last_inner.1 as usize)
                .first()
                .copied();
            return;
        }
        // Concrete YouTube player pages remain an explicit media integration.
        // Direct files must be fetched and classified from response metadata so
        // unsupported media receives the same Save / Open / Cancel choice as
        // every other top-level resource; extensions are not MIME metadata.
        if let Some(url) = self.web_url_for_link(&link)
            && crate::media::youtube_video_url(&url).is_some()
        {
            self.launch_mpv(url);
            return;
        }
        match link {
            Link::Gopher(url) => self.start_fetch(Link::Gopher(url)),
            Link::Gemini(url) => self.start_fetch(Link::Gemini(url)),
            Link::Http(url) => {
                // A same-document `#fragment` link scrolls to the anchor instead
                // of re-fetching (HTML "navigate to a fragment"). A fragment link
                // to a DIFFERENT page falls through and fetches; its fragment is
                // applied after that page renders (see `start_fetch`).
                if url.fragment().is_some()
                    && let Some(Link::Http(cur)) = self.browser.as_ref().map(|g| &g.doc.url)
                    && same_document(&url, cur)
                {
                    let frag = url.fragment().unwrap_or("").to_string();
                    if !self.scroll_to_fragment(&frag) {
                        self.status = format!("no such anchor: #{frag}");
                    }
                    return;
                }
                let initiator = self.document_initiator();
                self.start_fetch_opts(Link::Http(url), false, initiator);
            }
            Link::OneShot(url) => self.start_fetch(Link::OneShot(url)),
            Link::Dict(url) => self.start_fetch(Link::Dict(url)),
            Link::Telnet { host, port, tls } => self.open(host, port, tls),
            // A `<video>`/`<audio>` representation: hand its URL to mpv (a direct
            // file, or — for a streaming player — the page URL that yt-dlp
            // resolves). The terminal can't play it inline.
            Link::Media(url) => self.launch_mpv(url.to_string()),
            Link::Form { form, field } => self.form_interact(form, field),
            Link::JsClick { node, href } => self.dispatch_click(node, !href.is_empty()),
            Link::External(target) if crate::rdap::is_action(&target) => {
                self.start_fetch(Link::External(target))
            }
            Link::External(target) if target == "about:bookmarks" => {
                self.bookmark_command("bookmarks")
            }
            Link::External(target) => self.offer_protocol_handler(&target),
        }
    }

    /// `v`: hand the selected link's URL to mpv, which plays direct video
    /// files and — via yt-dlp — YouTube, Vimeo, and hundreds of others.
    /// TRust shows the page; mpv plays the stream. (TRust's first
    /// external-process delegation; nothing persists.) No-op with a notice
    /// when nothing web-shaped is selected or mpv isn't on PATH.
    fn open_in_mpv(&mut self) {
        let Some(url) = self.selected_web_url() else {
            self.status = String::from("Select a web link first (v opens it in mpv).");
            self.notice = true;
            return;
        };
        self.launch_mpv(url);
    }

    /// Spawn mpv on a URL, detached. Shared by the `v` key, the automatic
    /// YouTube routing, and the `<video>`/`<audio>` → mpv path.
    fn launch_mpv(&mut self, url: String) {
        // Many media hosts hotlink-protect their files with a Referer check —
        // erome's mp4s 403 without one. Hand mpv the current page as referrer
        // so a direct media URL plays (harmless for yt-dlp-handled links).
        let referrer = self.http_referrer();
        self.launch_mpv_with_referrer(url, referrer.as_ref());
    }

    fn launch_mpv_with_referrer(&mut self, url: String, referrer: Option<&url::Url>) {
        // Keep confirmation/errors above selected-link hints until the next
        // keypress, including for typed and startup playback URLs.
        self.notice = true;
        match crate::media::launch_mpv(&url, referrer) {
            Ok(()) => self.status = format!("▶ mpv {url}"),
            Err(error) => self.status = error,
        }
    }

    /// The active selection's link, whichever model the doc uses (HTTP
    /// item selection or the gopher/gemini line selection).
    pub(crate) fn selected_link(&self) -> Option<Link> {
        let g = self.browser.as_ref()?;
        // A selection in the PINNED fixed layer resolves to that item's link.
        if let Some((fi, r, i)) = g.sel_fixed {
            return g.doc.fixed.get(fi)?.rows.get(r)?.items.get(i)?.link.clone();
        }
        if g.doc.laid_out() {
            let (r, i) = g.sel_item?;
            // Through `effective_row` so a selection that landed on scroll-region
            // content (whose items live in the region buffer, not the blank
            // reserved doc row) resolves to its link.
            crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, r)
                .items
                .get(i)?
                .link
                .clone()
        } else {
            g.selected
                .and_then(|i| g.doc.lines.get(i))
                .and_then(|l| l.link.clone())
        }
    }

    /// The selected link as an http(s) URL string, for handing to an
    /// external program. Relative JS-page hrefs resolve against the page;
    /// foreign schemes (mailto:, …) and non-link selections return None.
    fn selected_web_url(&self) -> Option<String> {
        self.web_url_for_link(&self.selected_link()?)
    }

    fn web_url_for_link(&self, link: &Link) -> Option<String> {
        let g = self.browser.as_ref()?;
        let raw: String = match link {
            Link::Http(url) => url.to_string(),
            Link::Media(url) => url.to_string(),
            Link::JsClick { href, .. } if !href.is_empty() => href.clone(),
            Link::External(s) => s.clone(),
            _ => return None,
        };
        if let Ok(u) = url::Url::parse(&raw) {
            return matches!(u.scheme(), "http" | "https").then(|| u.to_string());
        }
        // Relative href on a living JS page: resolve against the page URL.
        if let Link::Http(base) = &g.doc.url
            && let Ok(u) = base.join(&raw)
            && matches!(u.scheme(), "http" | "https")
        {
            return Some(u.to_string());
        }
        None
    }

    /// The selected link as the URL string `y` copies: any followable
    /// scheme — web URLs resolved absolute, gopher/gemini/one-shot spelled
    /// out, foreign schemes (mailto:, irc:) verbatim (copying is exactly
    /// what a scheme we don't speak is for). Form controls and carousel
    /// buttons aren't URLs.
    fn yank_target(&self) -> Option<String> {
        if let Some(url) = self.selected_web_url() {
            return Some(url);
        }
        match self.selected_link()? {
            Link::Gopher(u) => Some(u.to_string()),
            Link::Gemini(u) => Some(u.to_string()),
            Link::OneShot(u) => Some(u.to_string()),
            Link::Dict(u) => Some(u.to_string()),
            Link::Media(u) => Some(u.to_string()),
            Link::External(s) => Some(s),
            Link::JsClick { href, .. } if !href.is_empty() => Some(href),
            _ => None,
        }
    }

    /// `y` in the browser: copy the selected link's URL to the system
    /// clipboard via OSC 52 (foot supports it; nothing touches disk —
    /// RAM-only friendly). The sequence bypasses ratatui's cell buffer:
    /// it's a pure control string, invisible to the screen.
    fn yank_selected_url(&mut self) {
        let Some(url) = self.yank_target() else {
            self.status = String::from("No link selected to copy.");
            self.notice = true;
            return;
        };
        use std::io::Write;
        let mut out = std::io::stdout();
        let _ = out.write_all(osc52_copy(&url).as_bytes());
        let _ = out.flush();
        self.status = format!("Copied {url}");
        self.notice = true;
    }

    /// Enter on a form control: edit, toggle, cycle, or submit per kind.
    fn form_interact(&mut self, form: usize, field: usize) {
        use crate::doc::FieldKind;
        if self.request_input_picker(form, field, false) {
            return;
        }
        let Some((kind, name, value, live_node, read_only)) = self
            .browser
            .as_ref()
            .and_then(|g| g.doc.forms.get(form))
            .and_then(|f| f.fields.get(field))
            .filter(|f| !f.disabled)
            .map(|f| {
                (
                    f.kind.clone(),
                    f.name.clone(),
                    f.editing_value().to_string(),
                    f.live_node,
                    f.read_only,
                )
            })
        else {
            return;
        };
        match kind {
            FieldKind::Range(_) => self.start_range_adjustment(form, field),
            FieldKind::Text | FieldKind::Number | FieldKind::Password | FieldKind::Textarea => {
                self.dispatch_page_focus(live_node);
                if read_only {
                    self.status = String::from("This field is read-only.");
                    return;
                }
                self.input = value;
                self.cursor = self.input.chars().count();
                self.select_anchor = None;
                self.search_target = Some(Link::Form { form, field });
                // The page widget already bullets password values; the edit
                // prompt must not undo that by echoing the secret.
                self.masked_input = kind == FieldKind::Password;
                self.mode = Mode::Search;
                self.status = format!("Editing {name} — Enter sets, Esc cancels.");
            }
            FieldKind::Checkbox => {
                if let Some(node) = live_node
                    && self.live_page.is_some()
                {
                    // HTML checkbox activation is a cancelable click, not a
                    // direct checked-value edit followed by synthetic events.
                    self.dispatch_click(node, false);
                    return;
                }
                if let Some(g) = &mut self.browser {
                    let f = &mut g.doc.forms[form].fields[field];
                    f.checked = !f.checked;
                }
                self.refresh_forms();
            }
            FieldKind::Radio => {
                if let Some(node) = live_node
                    && self.live_page.is_some()
                {
                    self.dispatch_click(node, false);
                    return;
                }
                if let Some(g) = &mut self.browser {
                    for (i, f) in g.doc.forms[form].fields.iter_mut().enumerate() {
                        if f.kind == FieldKind::Radio
                            && (i == field || !name.is_empty() && f.name == name)
                        {
                            f.checked = i == field;
                        }
                    }
                }
                self.refresh_forms();
            }
            FieldKind::Select(options) => self.open_select_menu(form, field, options, &value),
            // HTML #file-upload-state-(type=file): the activation behavior
            // (in the live page) shows the picker, which needs the click's
            // transient activation.
            FieldKind::File(control) => {
                if let Some(node) = live_node
                    && self.live_page.is_some()
                {
                    self.dispatch_click(node, false);
                } else {
                    // A page without scripts: the activation shows the
                    // picker for the painted control itself.
                    self.file_picker_static = Some((form, field, self.document_generation));
                    self.open_file_picker(crate::js::FilePickerRequest {
                        request: 0,
                        accept: control.accept,
                        multiple: control.multiple,
                        directory: control.directory,
                    });
                }
            }
            FieldKind::Submit => self.submit_form(form, field),
            FieldKind::Button => {
                if let Some(node) = live_node {
                    self.dispatch_click(node, false);
                }
            }
            FieldKind::Reset => {
                if let Some(node) = live_node {
                    self.dispatch_click(node, false);
                    return;
                }
                if let Some(g) = &mut self.browser
                    && let Some(form) = g.doc.forms.get_mut(form)
                {
                    form.reset_static();
                }
                self.refresh_forms();
            }
            FieldKind::Picker | FieldKind::Hidden => {}
        }
    }

    /// Enter activates the specialized control. F4 also reaches
    /// suggestions for number and range without stealing step keys.
    fn request_input_picker(&mut self, form: usize, field: usize, shortcut: bool) -> bool {
        let Some(control) = self
            .browser
            .as_ref()
            .and_then(|g| g.doc.forms.get(form))
            .and_then(|f| f.fields.get(field))
        else {
            return false;
        };
        let Some(def) = control.picker.as_ref() else {
            return false;
        };
        if !shortcut && matches!(def.input_type.as_str(), "number" | "range") {
            return false;
        }
        if !def.mutable || control.disabled {
            return true;
        }
        if let Some(node) = control.live_node
            && let Some(handle) = &self.live_page
        {
            if shortcut {
                use crate::core::{Key, KeyInput, KeyState};
                for state in [KeyState::Pressed, KeyState::Released] {
                    let _ = handle.try_send_user(crate::js::PageCmd::Key {
                        node: Some(node),
                        input: KeyInput {
                            key: Key::Other("F4".into()),
                            code: "F4".into(),
                            location: 0,
                            state,
                            modifiers: Default::default(),
                            repeat: false,
                            composing: false,
                        },
                    });
                }
            } else {
                self.dispatch_click(node, false);
            }
        } else if let Some(request) = crate::input_picker::Request::from_field(control, form, field)
        {
            self.open_input_picker(request);
        }
        true
    }
    fn finish_input_picker(&mut self, outcome: crate::input_picker::Outcome) {
        use crate::input_picker::{Choice, Outcome, Target};
        if outcome == Outcome::Continue {
            return;
        }
        let Some(picker) = self.input_picker.take() else {
            return;
        };
        self.input_picker_cells.clear();
        self.sync_picker_state();
        self.status.clear();
        let Outcome::Commit(choice) = outcome else {
            return;
        };
        match picker.target() {
            Target::Live(node) => {
                if let Some(page) = &self.live_page
                    && page
                        .try_send_user(crate::js::PageCmd::PickerChoice {
                            node,
                            choice: Box::new(choice),
                        })
                        .is_err()
                {
                    self.status = "The page is busy. Choose the value again.".into();
                }
            }
            Target::Field { form, field } => {
                if let Some(control) = self
                    .browser
                    .as_mut()
                    .and_then(|g| g.doc.forms.get_mut(form))
                    .and_then(|f| f.fields.get_mut(field))
                    && let Choice::Input { value, .. } = choice
                {
                    control.set_editing_value(value);
                    self.refresh_forms();
                }
            }
        }
    }

    fn input_picker_key(&mut self, key: KeyEvent) {
        let Some(picker) = &mut self.input_picker else {
            return;
        };
        let text;
        let name = match key.code {
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                text = c.to_string();
                &text
            }
            KeyCode::Tab | KeyCode::BackTab => "Tab",
            KeyCode::Esc => "Escape",
            KeyCode::Enter => "Enter",
            KeyCode::Delete => "Delete",
            KeyCode::Backspace => "Backspace",
            KeyCode::Up => "ArrowUp",
            KeyCode::Down => "ArrowDown",
            KeyCode::Left => "ArrowLeft",
            KeyCode::Right => "ArrowRight",
            KeyCode::PageUp => "PageUp",
            KeyCode::PageDown => "PageDown",
            KeyCode::Home => "Home",
            KeyCode::End => "End",
            _ => return,
        };
        let result = picker.key(
            name,
            matches!(key.code, KeyCode::Char(_)).then_some(name),
            key.modifiers.contains(KeyModifiers::SHIFT) || key.code == KeyCode::BackTab,
        );
        self.finish_input_picker(result);
    }

    fn input_picker_mouse(&mut self, mouse: MouseEvent) {
        use crate::input_picker::Action;
        let Some(picker) = &mut self.input_picker else {
            return;
        };
        let action = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => self
                .input_picker_cells
                .iter()
                .find(|(r, _)| rect_has(*r, mouse.column, mouse.row))
                .map_or(Action::Cancel, |(_, a)| *a),
            MouseEventKind::ScrollDown => Action::Page(1),
            MouseEventKind::ScrollUp => Action::Page(-1),
            _ => return,
        };
        let outcome = picker.activate(action);
        self.finish_input_picker(outcome);
    }

    fn open_input_picker(&mut self, request: crate::input_picker::Request) {
        if self.file_picker.is_some() {
            return;
        }
        self.select_menu = None;
        self.stop_range_adjustment(false);
        self.input_picker = Some(crate::input_picker::Picker::new(request));
        self.sync_picker_state();
        self.status = "Type a value or use Tab and arrows · Enter chooses · Esc cancels".into();
    }

    /// HTML #show-the-picker,-if-applicable: display the page's file prompt,
    /// or queue it behind the open one ("wait until any prior execution of
    /// this algorithm has terminated").
    fn open_file_picker(&mut self, request: crate::js::FilePickerRequest) {
        if self.file_picker.is_some() {
            self.pending_file_pickers.push_back(request);
            return;
        }
        self.select_menu = None;
        self.finish_input_picker(crate::input_picker::Outcome::Cancel);
        self.stop_range_adjustment(false);
        let picker = crate::file_picker::FilePicker::new(&request, self.file_picker_dir.clone());
        self.status = format!("{} — {}", picker.title(), picker.hints());
        self.file_picker = Some(picker);
    }

    /// Answer the open prompt and show the next queued one.
    fn finish_file_picker(&mut self, outcome: crate::file_picker::Outcome) {
        use crate::file_picker::Outcome;
        let Some(picker) = self.file_picker.take() else {
            return;
        };
        let files = match outcome {
            Outcome::Pending => {
                self.file_picker = Some(picker);
                return;
            }
            Outcome::Dismissed => {
                self.status = String::from("File selection canceled.");
                None
            }
            Outcome::Chosen(files) => {
                self.status = match files.as_slice() {
                    [one] => format!("Selected {}", crate::file_select::file_name_of(one)),
                    many => format!("Selected {} files", many.len()),
                };
                Some(files)
            }
        };
        self.notice = true;
        self.file_picker_dir = Some(picker.dir.clone());
        if let Some((generation, control)) = self.ask_file.take() {
            // A file chosen for a page the user has since left stays unused.
            if let Some(path) = files.as_ref().and_then(|files| files.first())
                && generation == self.document_generation
            {
                let item = self.browser.as_ref().and_then(|g| {
                    g.doc
                        .gopher
                        .as_ref()?
                        .ask
                        .as_ref()
                        .map(|form| form.item().clone())
                });
                if let Some(item) = item {
                    match self.with_ask_form(&item, |form| form.set_file(control, path)) {
                        Ok(name) => self.status = format!("Selected {name}"),
                        Err(error) => self.status = error,
                    }
                }
            }
        } else if let Some((form, field, generation)) = self.file_picker_static.take() {
            // Files chosen for a document the user has since left stay unused.
            if let Some(files) = files
                && generation == self.document_generation
            {
                self.select_static_files(form, field, &files);
            }
        } else if let Some(page) = &self.live_page {
            let _ = page.try_send_user(crate::js::PageCmd::FilePickerResult {
                request: picker.request,
                files,
            });
        }
        if let Some(next) = self.pending_file_pickers.pop_front() {
            self.open_file_picker(next);
        }
    }

    /// HTML #update-the-file-selection for a static control (no script realm
    /// observes it): snapshot the chosen files for its form's submission.
    fn select_static_files(&mut self, form: usize, field: usize, paths: &[std::path::PathBuf]) {
        use crate::doc::FieldKind;
        let Some(field) = self
            .browser
            .as_mut()
            .and_then(|g| g.doc.forms.get_mut(form))
            .and_then(|form| form.fields.get_mut(field))
        else {
            return;
        };
        let FieldKind::File(control) = &mut field.kind else {
            return;
        };
        let mut paths = paths.to_vec();
        if !control.multiple && !control.directory {
            paths.truncate(1);
        }
        match crate::file_select::selection_from_paths(&paths, control.directory, false) {
            Ok(files) => {
                let names: Vec<String> = files.iter().map(|file| file.name.clone()).collect();
                field.label = crate::doc::file_selection_summary(&names);
                field.value = names
                    .first()
                    .map_or_else(String::new, |name| format!("C:\\fakepath\\{name}"));
                control.files = files;
                self.refresh_forms();
            }
            Err(error) => {
                self.status = format!("File selection failed: {error}");
                self.notice = true;
            }
        }
    }

    fn file_picker_key(&mut self, key: KeyEvent) {
        let page = self
            .last_file_picker_rows
            .map_or(10, |rect| rect.height as usize);
        let Some(picker) = self.file_picker.as_mut() else {
            return;
        };
        let outcome = picker.key(key, page);
        self.finish_file_picker(outcome);
    }

    /// The picker grabs the mouse: the wheel moves the highlight, a click on
    /// a row opens a directory or chooses (or marks) a file.
    fn file_picker_mouse(&mut self, mouse: MouseEvent) {
        let rows = self.last_file_picker_rows;
        let Some(picker) = self.file_picker.as_mut() else {
            return;
        };
        let outcome = match mouse.kind {
            MouseEventKind::ScrollUp => {
                picker.highlight = picker.highlight.saturating_sub(1);
                crate::file_picker::Outcome::Pending
            }
            MouseEventKind::ScrollDown => {
                picker.highlight =
                    (picker.highlight + 1).min(picker.entries.len().saturating_sub(1));
                crate::file_picker::Outcome::Pending
            }
            MouseEventKind::Down(MouseButton::Left) => match rows {
                Some(rect) if rect.contains((mouse.column, mouse.row).into()) => {
                    let index = picker.scroll + usize::from(mouse.row - rect.y);
                    picker.click(index)
                }
                _ => crate::file_picker::Outcome::Pending,
            },
            _ => crate::file_picker::Outcome::Pending,
        };
        self.finish_file_picker(outcome);
    }

    /// Open the dropdown overlay for a `<select>`, highlighting its current
    /// value and anchoring to the field's position on the page.
    fn open_select_menu(
        &mut self,
        form: usize,
        field: usize,
        options: Vec<(String, String)>,
        value: &str,
    ) {
        if options.is_empty() {
            return;
        }
        let highlight = options.iter().position(|(_, v)| v == value).unwrap_or(0);
        let (anchor_row, anchor_col) = self.browser.as_ref().map_or((0, 0), |g| match g.sel_item {
            Some((r, i)) => (
                r,
                g.doc
                    .rows
                    .get(r)
                    .and_then(|row| row.items.get(i))
                    .map_or(0, |it| it.col),
            ),
            None => (g.scroll, 0),
        });
        self.select_menu = Some(SelectMenu {
            form,
            field,
            options,
            highlight,
            scroll: 0,
            anchor_row,
            anchor_col,
        });
        self.status = String::from("Select — ↑↓ choose · Enter set · Esc cancel");
    }

    /// Keys while a `<select>` dropdown is open.
    fn select_menu_nav(&mut self, key: KeyEvent) {
        let Some(menu) = self.select_menu.as_mut() else {
            return;
        };
        let last = menu.options.len().saturating_sub(1);
        match key.code {
            KeyCode::Up => menu.highlight = menu.highlight.saturating_sub(1),
            KeyCode::Down => menu.highlight = (menu.highlight + 1).min(last),
            KeyCode::Home => menu.highlight = 0,
            KeyCode::End => menu.highlight = last,
            KeyCode::PageUp => menu.highlight = menu.highlight.saturating_sub(10),
            KeyCode::PageDown => menu.highlight = (menu.highlight + 10).min(last),
            KeyCode::Enter => self.commit_select_highlight(),
            KeyCode::Esc => {
                self.select_menu = None;
                self.status = String::from("Select cancelled.");
            }
            _ => {}
        }
    }

    /// The dropdown option index under a screen point, if it lands on the
    /// open menu's option rows (the rect interior, minus its border).
    fn select_option_at(&self, col: u16, row: u16) -> Option<usize> {
        let menu = self.select_menu.as_ref()?;
        let r = self.last_select_rect?;
        let inside = col > r.x
            && col < r.right().saturating_sub(1)
            && row > r.y
            && row < r.bottom().saturating_sub(1);
        let idx = menu.scroll + (row.saturating_sub(r.y + 1)) as usize;
        (inside && idx < menu.options.len()).then_some(idx)
    }

    /// Mouse while a `<select>` dropdown is open: wheel and hover move the
    /// highlight, a click picks the option under the cursor (or cancels if
    /// outside the popup).
    fn select_menu_mouse(&mut self, mouse: MouseEvent) {
        let Some(last) = self
            .select_menu
            .as_ref()
            .map(|m| m.options.len().saturating_sub(1))
        else {
            return;
        };
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if let Some(m) = self.select_menu.as_mut() {
                    m.highlight = m.highlight.saturating_sub(1);
                }
            }
            MouseEventKind::ScrollDown => {
                if let Some(m) = self.select_menu.as_mut() {
                    m.highlight = (m.highlight + 1).min(last);
                }
            }
            MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Left) => {
                // Hover follows the cursor (no commit).
                if let Some(idx) = self.select_option_at(mouse.column, mouse.row)
                    && let Some(m) = self.select_menu.as_mut()
                {
                    m.highlight = idx;
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                match self.select_option_at(mouse.column, mouse.row) {
                    Some(idx) => {
                        if let Some(m) = self.select_menu.as_mut() {
                            m.highlight = idx;
                        }
                        self.commit_select_highlight();
                    }
                    None => {
                        self.select_menu = None;
                        self.status = String::from("Select cancelled.");
                    }
                }
            }
            _ => {}
        }
    }

    /// Commit the highlighted option and close the dropdown.
    fn commit_select_highlight(&mut self) {
        let Some(menu) = self.select_menu.take() else {
            return;
        };
        let value = menu.options[menu.highlight].1.clone();
        self.commit_select(menu.form, menu.field, value);
    }

    /// Write a chosen `<select>` value back: a living page sees a real
    /// `change`; otherwise the static field updates and re-renders.
    fn commit_select(&mut self, form: usize, field: usize, value: String) {
        let (name, live_node) = self
            .browser
            .as_ref()
            .and_then(|g| g.doc.forms.get(form))
            .and_then(|f| f.fields.get(field))
            .map_or((String::new(), None), |f| (f.name.clone(), f.live_node));
        if let Some(node) = live_node
            && self.dispatch_live_form_set(
                node,
                value.clone(),
                None,
                format!("· {name} changed by page script"),
            )
        {
            return;
        }
        // Re-resolve instead of indexing: a live re-render while the dropdown
        // was open can reshape `forms`, and the menu's indices are from the
        // doc it opened over — a miss drops the write (never a panic).
        if let Some(f) = self
            .browser
            .as_mut()
            .and_then(|g| g.doc.forms.get_mut(form))
            .and_then(|f| f.fields.get_mut(field))
        {
            f.value = value;
            self.refresh_forms();
        } else {
            self.status = String::from("That control changed under a page update.");
            self.notice = true;
        }
    }

    /// Map a page-triggered submit's form and optional submitter arena nodes to
    /// the doc model. No-argument `requestSubmit()` intentionally maps to
    /// `None`: HTML does not serialize an arbitrary submit button in that case.
    fn form_indices_for_nodes(
        &self,
        form_node: usize,
        submitter_node: Option<usize>,
    ) -> Option<(usize, Option<usize>)> {
        use crate::doc::FieldKind;
        let g = self.browser.as_ref()?;
        let form_index = g
            .doc
            .forms
            .iter()
            .position(|f| f.live_node == Some(form_node))?;
        let form = &g.doc.forms[form_index];
        let field = submitter_node.map(|node| {
            form.fields
                .iter()
                .position(|f| f.live_node == Some(node))
                // A live submitter should normally have a node mapping. Keep
                // the native click path resilient if extraction omitted it.
                .or_else(|| form.fields.iter().position(|f| f.kind == FieldKind::Submit))
                .unwrap_or(0)
        });
        Some((form_index, field))
    }

    /// Fire a form: a living page sees a real submit event first. If page
    /// JS does not preventDefault(), the static HTTP submit proceeds.
    fn submit_form(&mut self, form: usize, pressed: usize) {
        if let Some((form_node, submitter_node)) = self.browser.as_ref().and_then(|g| {
            let form_doc = g.doc.forms.get(form)?;
            Some((form_doc.live_node?, form_doc.fields.get(pressed)?.live_node))
        }) && self.dispatch_live_submit(form, pressed, form_node, submitter_node)
        {
            return;
        }
        self.submit_form_static(form, Some(pressed));
    }

    /// Fire a static form: GET serializes into the action's query string,
    /// POST goes form-urlencoded through the existing post plumbing.
    fn submit_form_static(&mut self, form: usize, submitter: Option<usize>) {
        use crate::doc::FormMethod;
        let form_index = form;
        let Some(form) = self.browser.as_ref().and_then(|g| g.doc.forms.get(form)) else {
            return;
        };
        // HTML #form-submission-algorithm: the submitter's method, action
        // and enctype (a submit button's formmethod, formaction and
        // formenctype override the form's); an action that fails to parse
        // submits nothing. Its target (formtarget, else the form's or the
        // base element's) chooses the one top-level traversable TRust
        // presents: a static page has no child navigables, and `_blank` or
        // an unknown name, which would create a new top-level traversable,
        // degrades to it as hyperlinks do.
        let Some(submission) = form.submission(submitter) else {
            return;
        };
        // Unless the submitter's no-validate state (formnovalidate, else
        // novalidate) is true, an invalid form is not submitted and the
        // first invalid control's problem is reported
        // (#interactively-validate-the-constraints).
        if !submission.no_validate
            && let Some(g) = self.browser.as_ref()
            && let Link::Http(url) = &g.doc.url
            && let Some((field, message)) = crate::form_validation::first_invalid_control(
                url,
                g.doc.meta.as_deref().unwrap_or("text/html"),
                &g.doc.raw,
                &g.doc.forms,
                form_index,
            )
        {
            let name = g.doc.forms[form_index].fields[field].name.clone();
            self.status = if name.is_empty() {
                message
            } else {
                format!("{message} ({name})")
            };
            self.notice = true;
            return;
        }
        let Some(form) = self
            .browser
            .as_ref()
            .and_then(|g| g.doc.forms.get(form_index))
        else {
            return;
        };
        let body = match submission.method {
            // The dialog method closes the form's nearest ancestor dialog
            // and never navigates.
            FormMethod::Dialog => {
                self.close_static_form_dialog(form_index);
                return;
            }
            // HTML #submit-body: a POST carries the enctype's entity body; a
            // multipart body reads the chosen files now.
            FormMethod::Post => match form.entity_body(submitter) {
                Ok(body) => Some(body),
                Err(error) => {
                    self.status = format!("Form submission failed: {error}");
                    self.notice = true;
                    return;
                }
            },
            FormMethod::Get => None,
        };
        let query = form.encode(submitter);
        let action = submission.action;
        if !self.allow_page_file_navigation(&Link::Http(action.clone())) {
            return;
        }
        let initiator = self.document_initiator();
        match body {
            None => {
                self.replace_nav = false;
                // HTML #submit-mutate-action: the query becomes the
                // urlencoded entry list, even when that is empty.
                let mut url = action;
                url.set_query(Some(query.as_str()));
                self.start_fetch_opts(Link::Http(url), false, initiator);
            }
            Some((content_type, body)) => {
                self.start_post_body(action, content_type, body, initiator)
            }
        }
    }

    /// HTML #form-submission-algorithm's dialog method for a static form:
    /// without an ancestor dialog nothing happens; otherwise #close-the-dialog
    /// removes the dialog's `open` attribute, which the static presentation
    /// keeps across its re-parses of the document.
    fn close_static_form_dialog(&mut self, form: usize) {
        let Some(form) = self
            .browser
            .as_mut()
            .and_then(|g| g.doc.forms.get_mut(form))
        else {
            return;
        };
        if form.dialog.is_none() {
            return;
        }
        form.dialog_closed = true;
        self.refresh_forms();
    }

    /// Navigate a page-driven form entry list constructed in the resident JS
    /// DOM. Unlike the painted `Doc`, that DOM retains hidden/display:none
    /// controls, which remain successful controls under the HTML standard.
    fn submit_page_form(&mut self, mut submission: crate::js::FormSubmission) {
        let Ok(mut action) = url::Url::parse(&submission.action) else {
            return;
        };
        if !self.allow_page_file_navigation(&Link::Http(action.clone())) {
            return;
        }
        // HTML #form-submission-algorithm: the form's node document and its
        // noreferrer policy, as the page actor reported them.
        let initiator = submission
            .initiator
            .take()
            .map(|initiator| *initiator)
            .or_else(|| self.document_initiator());
        match submission.method.as_str() {
            "post" => {
                self.start_post_body(action, submission.content_type, submission.body, initiator)
            }
            "dialog" => {}
            _ => {
                self.replace_nav = initiator
                    .as_ref()
                    .is_some_and(|source| source.replace_submission);
                action.set_query(submission.query());
                self.start_fetch_opts(Link::Http(action), false, initiator);
            }
        }
    }

    /// Re-render the page after a form value changed: force the wrap
    /// sync's re-parse, which seeds the fresh parse from live form state.
    fn refresh_forms(&mut self) {
        if let Some(g) = &mut self.browser {
            g.doc.wrapped_to = 0;
        }
        self.sync_browser_wrap();
    }

    fn browser_back(&mut self) {
        if self.conn.is_some()
            && self.browser.as_ref().is_some_and(|g| {
                g.history.is_empty() && g.doc.url == Link::External("about:bookmarks".into())
            })
        {
            self.retire_fetch("Incomplete reply: returned to Telnet");
            self.browser = None;
            self.mode = Mode::Session;
            self.status = "Returned to Telnet".into();
            return;
        }

        self.browser_travel(false);
    }

    fn browser_forward(&mut self) {
        self.browser_travel(true);
    }

    /// Shared back/forward. An entry that still holds its doc (adjacent, or
    /// a retained POST result) restores instantly from RAM, parking the
    /// leaving doc on the opposite stack; an EVICTED entry starts a refetch
    /// and the arriving response completes the travel in `navigate_to` —
    /// until then the trail is untouched, so a failed fetch changes nothing.
    fn browser_travel(&mut self, forward: bool) {
        self.browser_travel_delta(if forward { 1 } else { -1 });
    }

    fn browser_travel_delta(&mut self, delta: i32) {
        self.move_history(delta, false);
    }

    fn move_history(&mut self, delta: i32, applied_in_page: bool) {
        if applied_in_page
            && (self.live_page.is_none()
                || self
                    .browser
                    .as_ref()
                    .and_then(|g| crate::history::entry(&g.history, &g.forward, delta))
                    .is_none_or(|entry| {
                        entry.same_document_generation != Some(self.document_generation)
                    }))
        {
            return;
        }
        let forward = delta > 0;
        if self
            .browser
            .as_ref()
            .is_some_and(|g| crate::history::entry(&g.history, &g.forward, delta).is_some())
        {
            self.retire_fetch("Incomplete reply: left this page");
            self.replace_nav = false;
        }
        let js = self.js_enabled;
        // Captured before the drop below: the doc we're leaving should be
        // revived (not restored static) when travelled back onto.
        let was_live = self.live_page.is_some();
        // Any manual travel supersedes an in-flight deep-travel fetch —
        // its doc must not shuffle a trail that changed underneath it
        // (it degrades to a plain navigation push if it still lands).
        self.pending_travel = None;
        let Some(g) = &mut self.browser else { return };
        let Some(top) = crate::history::entry(&g.history, &g.forward, delta) else {
            self.status = if forward {
                String::from("Nothing forward in history.")
            } else {
                String::from("History empty (Esc returns to terminal).")
            };
            // Without the notice flag the selected-link hint overrides
            // the message and the key looks dead.
            self.notice = true;
            return;
        };
        if top.same_document_generation == Some(self.document_generation) && was_live {
            let parked = HistEntry {
                navigation: self.navigation.current.clone(),
                same_document_generation: Some(self.document_generation),
                url: g.doc.url.clone(),
                pos: ViewPos {
                    selected: g.selected,
                    sel_item: g.sel_item,
                    was_live,
                },
                scroll: g.scroll,
                post: self.current_from_post,
                doc: None,
            };
            let entry =
                crate::history::traverse(&mut g.history, &mut g.forward, Some(parked), delta)
                    .expect("validated traversal");
            self.navigation.current = entry.navigation;
            g.doc.url = entry.url;
            g.selected = entry.pos.selected;
            g.sel_item = entry.pos.sel_item;
            g.sel_fixed = None;
            if applied_in_page {
                return;
            }
            if let Some(page) = &self.live_page {
                let _ = page.try_send_user(crate::js::PageCmd::TraverseHistory {
                    url: g.doc.url.to_string(),
                    delta,
                    index: g.history.len(),
                    length: g.history.len() + 1 + g.forward.len(),
                    applied: self.page_history_updates,
                    fallback_scroll: (
                        0.,
                        entry.scroll as f64 * f64::from(self.picker.font_size().height.max(1)),
                    ),
                });
            }
            // HTML #restore-persisted-user-state. As on the desktop, let
            // the actor decide after popstate and report any scroll.
            return;
        }
        if top.doc.is_none() {
            // Deep travel: the doc was evicted (strict memory, depth-1
            // retention). Refetch it; the response completes the shuffle.
            let url = top.url.clone();
            self.fetch_history_entry(
                url,
                false,
                None,
                http::NavigationType::BackForward,
                crate::history::Mode::Traverse(delta),
            );
            self.pending_travel = Some(delta);
            return;
        }
        let target_index = if forward {
            g.forward.len()
        } else {
            g.history.len()
        } - delta.unsigned_abs() as usize;
        let target = if forward {
            &mut g.forward[target_index]
        } else {
            &mut g.history[target_index]
        };
        drop(g.doc.service_client.take());
        let old = std::mem::replace(&mut g.doc, target.doc.take().expect("just checked"));
        let parked = HistEntry {
            navigation: self.navigation.current.clone(),
            same_document_generation: None,
            url: old.url.clone(),
            pos: ViewPos {
                selected: g.selected,
                sel_item: g.sel_item,
                was_live,
            },
            scroll: g.scroll,
            post: self.current_from_post,
            doc: Some(old),
        };
        let entry = crate::history::traverse(&mut g.history, &mut g.forward, Some(parked), delta)
            .expect("validated traversal");
        self.navigation.current = entry.navigation;
        self.document_generation = self.document_generation.wrapping_add(1);
        // A document restored from RAM is a new top-level navigation too: its
        // re-laid inline SVG must not draw images the page we left loaded.
        crate::img::begin_document_svg_navigation();
        // The old top of the receiving stack just became non-adjacent.
        Self::enforce_retention(g);
        g.selected = entry.pos.selected;
        g.sel_item = entry.pos.sel_item;
        // Not carried in ViewPos: the restored doc's fixed layers are
        // a different array, so a leftover rail selection is stale.
        g.sel_fixed = None;
        g.scroll = entry.scroll;
        self.current_from_post = entry.post;
        // Revive a page that was interactive when we left it: re-run its
        // JS so links/forms work again, rather than restoring a frozen
        // snapshot with dead script links. The frozen doc shows meanwhile;
        // the reload replaces it in place (history already adjusted).
        // Needs JS on + http(s) — and never a POST result: a GET of the
        // action URL is a different page, the retained doc stands.
        let revive = entry.pos.was_live && js && !entry.post;
        let url = g.doc.url.clone();
        if let Link::Http(url) = &url
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let blobs = g
                .doc
                .blobs
                .get_or_insert_with(|| crate::doc::BlobsHandle(Default::default()));
            g.doc.service_client = crate::trust_js_backend::prepare_service_worker_document(
                &self.web_storage,
                &blobs.0,
                handle,
                url,
                crate::js::TraversableState::SHOWN,
            );
        }
        let image_urls = g.doc.image_urls.clone();
        self.bind_service_document();
        // Whatever living page was foreground froze when we left.
        self.drop_live_page();
        self.sweep_image_caches();
        if revive && let Link::Http(u) = &url {
            self.replace_nav = true;
            self.start_fetch_with_timing(
                Link::Http(u.clone()),
                false,
                None,
                http::NavigationType::BackForward,
            );
            // After start_fetch (which sets its own "Fetching"
            // status) so the user sees why we're reloading.
            self.status = String::from("Reviving page scripts …");
        } else if let Link::Http(u) = &url {
            // Restored from RAM: refetch any images the sweep dropped
            // while this doc sat deep in the trail (a retained POST
            // result keeps text only); still-cached URLs no-op.
            self.start_image_loads(u.clone(), image_urls);
        }
    }

    /// Keep adjacent documents and POST results, plus a bounded 8 MiB/32-page
    /// Gopher reading trail. Small-net Back should not normally need a server.
    fn enforce_retention(g: &mut BrowserView) {
        let mut bytes = 0usize;
        let mut count = 0;
        for stack in [&mut g.history, &mut g.forward] {
            let top = stack.len().saturating_sub(1);
            for (i, entry) in stack.iter_mut().enumerate().rev() {
                let gopher_size = entry.doc.as_ref().filter(|d| d.gopher.is_some()).map(|d| {
                    d.raw.capacity()
                        + d.lines.capacity() * std::mem::size_of::<crate::doc::DocLine>()
                        + d.lines
                            .iter()
                            .map(|line| {
                                line.text.capacity()
                                    + line
                                        .link
                                        .as_ref()
                                        .map_or(0, |link| link.retained_memory().0)
                            })
                            .sum::<usize>()
                        + d.gopher.as_ref().map_or(0, |v| {
                            (v.sources.capacity() + v.owners.capacity())
                                * std::mem::size_of::<usize>()
                        })
                });
                let retain = gopher_size.is_some_and(|size| {
                    if count >= 32 || size > (8 * 1024 * 1024usize).saturating_sub(bytes) {
                        false
                    } else {
                        bytes += size;
                        count += 1;
                        true
                    }
                });
                if i != top && !entry.post && !retain {
                    entry.doc = None;
                }
            }
        }
    }

    /// Strict image memory: keep decoded images (and their size mirror)
    /// only for URLs referenced by the docs held ADJACENT to the screen —
    /// the current doc and the two stack tops. Anything else (including a
    /// deep retained POST result's images) refetches on restore, like a
    /// page load. Runs after every trail mutation; no LRU, no byte
    /// accounting — bounded by construction.
    fn sweep_image_caches(&mut self) {
        let Some(g) = &self.browser else {
            self.image_cache.clear();
            self.image_sizes.clear();
            return;
        };
        let adjacent = [
            g.history.last().and_then(|e| e.doc.as_ref()),
            g.forward.last().and_then(|e| e.doc.as_ref()),
        ];
        let keep: HashSet<&str> = g
            .doc
            .image_urls
            .iter()
            .chain(
                adjacent
                    .into_iter()
                    .flatten()
                    .flat_map(|d| d.image_urls.iter()),
            )
            .map(String::as_str)
            .collect();
        self.image_cache.retain(|u, _| keep.contains(u.as_str()));
        self.image_sizes.retain(|u, _| keep.contains(u.as_str()));
    }

    fn submit_prompt(&mut self, prompt: crate::prompt::Prompt, text: &str) {
        use crate::prompt::Outcome;
        let reopen = |app: &mut Self, prompt: crate::prompt::Prompt, error: String| {
            let sensitive = prompt.sensitive;
            app.open_prompt(prompt);
            // Keep what was typed, except a secret.
            if !sensitive {
                app.input = text.to_string();
                app.cursor = app.input.chars().count();
            }
            app.status = error;
            app.notice = true;
        };
        match prompt.submit(text) {
            Ok(Outcome::Dismissed(status)) => {
                self.status = status.to_owned();
                self.notice = true;
            }
            Ok(Outcome::Navigate(link)) if prompt.is_protocol_handler() => {
                self.leave_page(Leave::Open(link.to_string(), None));
            }
            Ok(Outcome::Navigate(link)) => {
                // A new identity's retry replaces the page that asked for it.
                if matches!(prompt.purpose, crate::prompt::Purpose::IdentityName { .. }) {
                    self.replace_nav = true;
                }
                self.start_fetch(link);
            }
            Ok(Outcome::Next(next)) => self.open_prompt(next),
            Ok(Outcome::Answer {
                item,
                control,
                line,
                text: answer,
            }) => match self.with_ask_form(&item, |form| form.set_text(control, line, &answer)) {
                Ok(()) => self.status = String::from("Answer set."),
                Err(error) => reopen(self, prompt, error),
            },
            Ok(Outcome::DictCredentials { server, status }) => {
                self.status = status;
                self.notice = true;
                if let Some(target) = self
                    .pending_dict
                    .take()
                    .filter(|target| target.server() == server)
                {
                    self.start_fetch(Link::Dict(target));
                } else if let Some(g) = &self.browser
                    && let Some(page) = &g.doc.dict
                    && page.target.server() == server
                {
                    self.reload();
                }
            }
            Err(error) => reopen(self, prompt, error),
        }
    }

    /// Change the current page's Gopher+ form, provided it is still `item`;
    /// the page re-renders with the answer.
    fn with_ask_form<T>(
        &mut self,
        item: &GopherUrl,
        edit: impl FnOnce(&mut gopher::AskForm) -> Result<T, String>,
    ) -> Result<T, String> {
        let width = (self.last_inner.0 as usize).max(10);
        let g = self
            .browser
            .as_mut()
            .ok_or("The Gopher+ form is no longer open.")?;
        let form = g
            .doc
            .gopher
            .as_mut()
            .and_then(|view| view.ask.as_deref_mut())
            .filter(|form| form.item() == item)
            .ok_or("The Gopher+ form is no longer open.")?;
        let result = edit(form)?;
        let selected = g.selected;
        g.doc.rerender_reply(width);
        g.selected = selected.filter(|row| *row < g.doc.lines.len());
        Ok(result)
    }

    /// UMN Gopher+ §2.8: act on one of the current form's controls. Only the
    /// form's own page honors these links.
    fn ask_action(&mut self, action: gopher::AskAction) -> bool {
        use gopher::AskAction;
        let Some(g) = &self.browser else {
            return false;
        };
        let Link::Gopher(target) = &g.doc.url else {
            return false;
        };
        let Some(view) = &g.doc.gopher else {
            return false;
        };
        let Some(form) = view.ask.as_deref().filter(|form| form.item() == target) else {
            return false;
        };
        let item = form.item().clone();
        match action {
            AskAction::Edit(_) | AskAction::EditLine(..) | AskAction::AddLine(_) => {
                match form.edit_for(action, view.encoding) {
                    Some(edit) => {
                        let prompt = crate::prompt::Prompt::gopher_answer(&item, edit);
                        self.open_prompt(prompt);
                    }
                    None => self.status = String::from("This question cannot be edited."),
                }
            }
            AskAction::File(control) => {
                if form.accepts_file(control) {
                    self.ask_file = Some((self.document_generation, control));
                    self.open_file_picker(crate::js::FilePickerRequest {
                        request: 0,
                        accept: String::new(),
                        multiple: false,
                        directory: false,
                    });
                } else {
                    self.status = String::from("This file question is not part of the form.");
                }
            }
            AskAction::Submit => self.submit_ask(),
            other => {
                if let Err(error) = self.with_ask_form(&item, |form| form.apply(other)) {
                    self.status = error;
                    self.notice = true;
                }
            }
        }
        true
    }

    fn submit_ask(&mut self) {
        let Some(g) = &mut self.browser else {
            return;
        };
        let Some(view) = &mut g.doc.gopher else {
            return;
        };
        let encoding = view.encoding;
        let Some(form) = view.ask.as_deref_mut() else {
            return;
        };
        let submission = match form.submission(encoding) {
            Ok(submission) => submission,
            Err(error) => {
                self.status = error;
                self.notice = true;
                return;
            }
        };
        // The form page goes into history; a typed password must not.
        form.clear_secrets();
        let width = (self.last_inner.0 as usize).max(10);
        g.doc.rerender_reply(width);
        if submission.save_as.is_some() || submission.url.is_download() {
            match crate::download::DownloadOffer::from_gopher_submission(&submission) {
                Ok(offer) => {
                    self.status = format!(
                        "Gopher+ form reply · {} · Save / Open / Cancel",
                        offer.summary()
                    );
                    self.file_dialog = Some(FileDialog { offer, selected: 0 });
                    self.mode = Mode::Session;
                }
                Err(error) => self.status = error,
            }
            self.notice = true;
            return;
        }
        self.start_fetch(Link::Gopher(submission.url));
    }

    fn security_action(&mut self, action: gemini::security::Action) {
        use gemini::security::{Context, Outcome};
        let Some(g) = &self.browser else {
            return;
        };
        let address = g.doc.url.clone();
        let security = g.doc.gemini.as_ref().and_then(|view| view.security.clone());
        match gemini::security::apply(
            &action,
            &Context {
                address: &address,
                security: security.as_ref(),
            },
        ) {
            Ok(Outcome::Navigate(link)) => {
                self.replace_nav = true;
                self.start_fetch(link);
            }
            Ok(Outcome::Prompt(prompt)) => self.open_prompt(prompt),
            Ok(Outcome::Scope(index)) => {
                let width = (self.last_inner.0 as usize).max(10);
                if let Some(g) = &mut self.browser
                    && let Some(security) = g.doc.gemini.as_mut().and_then(|v| v.security.as_mut())
                    && gemini::security::choose_scope(security, index)
                {
                    let selected = g.selected;
                    g.doc.rerender_reply(width);
                    g.selected = selected.filter(|row| *row < g.doc.lines.len());
                }
            }
            Ok(Outcome::Manager(address)) => {
                self.open_about(address.strip_prefix("about:").unwrap_or("certificates"));
            }
            Err(error) => {
                self.status = error;
                self.notice = true;
            }
        }
    }

    /// Run a query the page asked for: gopher type-7 search (RFC 1436:
    /// selector TAB query) or a gemini 1x input (percent-encoded ?query).
    fn run_search(&mut self, query: &str) {
        if let Some(prompt) = self.prompt.take() {
            self.masked_input = false;
            self.submit_prompt(prompt, query);
            return;
        }
        match self.search_target.take() {
            Some(Link::Gopher(base)) => match base.with_query(query) {
                Ok(url) => self.start_fetch(Link::Gopher(url)),
                Err(error) => {
                    self.status = error;
                    self.notice = true;
                }
            },
            Some(Link::Gemini(base)) => {
                match base.with_input(query, self.masked_input) {
                    Ok(url) => self.start_fetch(Link::Gemini(url)),
                    Err(error) => {
                        self.status = error;
                        self.notice = true;
                    }
                }
                self.masked_input = false;
            }
            // A form field edit: living pages receive input/change in
            // the DOM; static pages store the value in Doc.forms.
            Some(Link::Form { form, field }) => {
                let target = self.browser.as_ref().and_then(|g| {
                    let f = g.doc.forms.get(form)?.fields.get(field)?;
                    Some((f.name.clone(), f.live_node))
                });
                if let Some((name, Some(node))) = target
                    && self.dispatch_live_form_set(
                        node,
                        query.to_string(),
                        None,
                        if name.is_empty() {
                            String::from("· field changed by page script")
                        } else {
                            format!("· {name} changed by page script")
                        },
                    )
                {
                    return;
                }
                if let Some(g) = &mut self.browser
                    && let Some(f) = g
                        .doc
                        .forms
                        .get_mut(form)
                        .and_then(|f| f.fields.get_mut(field))
                {
                    f.set_editing_value(query.to_string());
                    self.status = if f.name.is_empty() {
                        String::from("Field set.")
                    } else {
                        format!("{} set.", f.name)
                    };
                }
                self.refresh_forms();
            }
            _ => {}
        }
    }

    fn open(&mut self, host: String, port: u16, use_tls: bool) {
        self.terminal_tls = use_tls;
        self.terminal_draft = None;
        self.session_history.detach();
        self.terminal_size_sent = None;
        self.retire_fetch("Incomplete reply: left this page");
        self.replace_nav = false;
        self.pending_travel = None;
        // A fresh telnet session takes the screen; a browser or image
        // viewer left open would hide the connection behind it.
        self.browser = None;
        self.viewer = None;
        self.drop_live_page();
        // The dropped browser's image batches have nothing to deliver to,
        // and its decoded images (the whole trail's) die with it.
        self.abort_image_loads();
        self.failed_images.clear();
        self.sweep_image_caches();
        self.reset_screen();
        let size = crate::terminal::bounded_size(self.last_inner.0, self.last_inner.1);
        let (handle, events) = telnet::connect(host.clone(), port, size, use_tls, self.encoding);
        self.conn = Some(handle);
        self.events = Some(events);
        self.connected = false;
        self.tls = false;
        self.vt.remote_options.clear();
        self.vt.local_options.clear();
        self.vt.linemode_active = false;
        self.vt.linemode_edit = false;
        let padlock = if use_tls { " (TLS)" } else { "" };
        self.status = format!("Trying {host}:{port}{padlock}...");
        self.host = Some(host);
        self.port = port;
        self.telnet_opened = true;
    }

    async fn on_telnet_event(&mut self, event: telnet::Event) {
        self.vt.observe(&event);
        match event {
            telnet::Event::Connected { peer, tls } => {
                self.connected = true;
                self.tls = tls;
                let padlock = if tls { " over TLS" } else { "" };
                self.status = format!("Connected to {peer}{padlock}. Escape character is Ctrl-].");
            }
            telnet::Event::Data(data) => {
                // Answer terminal probes directly, not via send_bytes, so a
                // background query doesn't yank the scrollback view to live.
                for reply in self.on_data(&data) {
                    if let Some(conn) = &self.conn
                        && let Err(error) = conn.commands.try_send(telnet::Command::Send(reply))
                    {
                        self.status = format!("Terminal reply: {error}");
                    }
                }
                if self.take_bell() {
                    ring_terminal_bell();
                }
            }
            telnet::Event::Charset(encoding) => {
                self.encoding = encoding;
                self.status = format!(
                    "Server negotiated the {} character set",
                    match encoding {
                        Encoding::Utf8 => "UTF-8",
                        Encoding::Cp437 => "CP437",
                    }
                );
            }
            telnet::Event::Negotiation { .. }
            | telnet::Event::LineMode { .. }
            | telnet::Event::Slc { .. } => {}
            telnet::Event::Closed(reason) => {
                self.connected = false;
                self.tls = false;
                self.vt.remote_options.clear();
                self.vt.local_options.clear();
                self.vt.linemode_active = false;
                self.vt.linemode_edit = false;
                self.conn = None;
                self.events = None;
                self.status = match reason {
                    Some(err) => format!("Connection failed: {err}"),
                    None => String::from("Connection closed by foreign host."),
                };
            }
        }
    }

    /// Shared parser callbacks answer each query at its position in the stream.
    fn on_data(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.vt.process(data)
    }

    /// True once per BEL the emulator has seen since the last call.
    fn take_bell(&mut self) -> bool {
        let bells = self.vt.callbacks().bells;
        let ring = bells > self.bells_seen;
        self.bells_seen = bells;
        ring
    }
}

/// Resolve a port argument: a number, or a well-known service name —
/// GNU telnet's getservbyname, in miniature.
pub use crate::command::parse_port;

/// Split a trailing `:port` off a host string, the way users write
/// telnet targets (`isharmud.com:23`). Hosts with more than one colon
/// (raw IPv6 literals) are left whole.
use crate::command::split_host_port;

/// Pass a BEL through to the real terminal.
fn ring_terminal_bell() {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x07");
    let _ = out.flush();
}

const SEND_USAGE: &str = "usage: send brk|ip|ao|ayt|ec|el|ga|nop|escape";

/// The OSC 52 set-clipboard control string for `text` (base64 payload,
/// `c` = the clipboard selection, BEL-terminated).
fn osc52_copy(text: &str) -> String {
    format!(
        "\x1b]52;c;{}\x07",
        crate::img::base64_encode(text.as_bytes())
    )
}

/// Map GNU telnet `send` argument names to IAC command codes (RFC 854).
fn iac_code(name: &str) -> Option<u8> {
    Some(match name {
        "brk" | "break" => 243,
        "ip" => 244,
        "ao" => 245,
        "ayt" => 246,
        "ec" => 247,
        "el" => 248,
        "ga" => 249,
        "nop" => 241,
        _ => return None,
    })
}

/// Human-readable names for negotiated options in `status` output.
/// Append every case-insensitive (ASCII-folded) occurrence of `query`
/// (already lowercased) in `text` as non-overlapping char-offset ranges.
/// Non-ASCII case is matched exactly — an honest limitation; find queries
/// are virtually always ASCII.
fn push_text_matches(text: &str, query: &[char], loc: FindLoc, out: &mut Vec<FindMatch>) {
    // Cheap pre-filter before any allocation: a text with fewer BYTES than
    // the query has CHARS can't hold it (chars ≤ bytes). Most items are short
    // words, so find-as-you-type skips the per-item char collection for them.
    if query.is_empty() || text.len() < query.len() {
        return;
    }
    let lower: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    if query.len() > lower.len() {
        return;
    }
    let mut i = 0;
    while i + query.len() <= lower.len() {
        if lower[i..i + query.len()] == *query {
            out.push(FindMatch {
                loc,
                start: i,
                end: i + query.len(),
            });
            i += query.len();
        } else {
            i += 1;
        }
    }
}

fn option_names(opts: &HashSet<u8>) -> String {
    if opts.is_empty() {
        return String::from("(none)");
    }
    let mut names: Vec<String> = opts
        .iter()
        .map(|&opt| match opt {
            op_option::BINARY => String::from("BINARY"),
            op_option::ECHO => String::from("ECHO"),
            op_option::SGA => String::from("SGA"),
            op_option::TTYPE => String::from("TTYPE"),
            op_option::NAWS => String::from("NAWS"),
            op_option::STATUS => String::from("STATUS"),
            op_option::TSPEED => String::from("TSPEED"),
            op_option::LFLOW => String::from("LFLOW"),
            op_option::LINEMODE => String::from("LINEMODE"),
            op_option::NEWENVIRON => String::from("NEW-ENVIRON"),
            other => other.to_string(),
        })
        .collect();
    names.sort();
    names.join(", ")
}

/// Receive from an optional channel, pending forever when there is none, so
/// the select loop works whether or not the channel exists.
async fn recv_opt<T>(rx: &mut Option<mpsc::Receiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// How many page images fetch+decode at once.
const IMG_FETCH_CONCURRENCY: usize = 8;

/// Fetch one page image (pooled GET, SSRF-guarded against private
/// addresses) and decode it on a blocking task, returning its raw bytes
/// and decode-first cell box. `None` on any failure (the alt text stands).
#[cfg(test)]
async fn load_one_image(
    page: &Url,
    url: &str,
    blobs: Option<&crate::js::BlobMap>,
) -> Option<DecodedImage> {
    load_image_with_cookie_policy(page, url, blobs, None, false, Default::default()).await
}

async fn load_image_with_cookie_policy(
    page: &Url,
    url: &str,
    blobs: Option<&crate::js::BlobMap>,
    images: Option<&crate::page_images::PageImages>,
    restricted: bool,
    referrer_policy: crate::referrer_policy::ReferrerPolicy,
) -> Option<DecodedImage> {
    // An inline SVG's `<image>` loads as an ordinary page image of its URL;
    // the outcome is also recorded for the SVG decoder (`img::inline_svg`).
    let Some(document_image) = crate::img::document_svg_image_target(url) else {
        return load_page_image(page, url, blobs, images, restricted, referrer_policy).await;
    };
    let decoded = load_page_image(
        page,
        document_image.url(),
        blobs,
        images,
        restricted,
        referrer_policy,
    )
    .await;
    crate::img::record_document_svg_image(
        &document_image,
        decoded.as_ref().map(|decoded| &decoded.raw[..]),
    );
    decoded
}

async fn load_page_image(
    page: &Url,
    url: &str,
    blobs: Option<&crate::js::BlobMap>,
    images: Option<&crate::page_images::PageImages>,
    restricted: bool,
    referrer_policy: crate::referrer_policy::ReferrerPolicy,
) -> Option<DecodedImage> {
    if images.is_some_and(|store| store.local_refused(url)) {
        return None;
    }
    // HTML #updating-the-image-data: a live document requests its own
    // images. Present its response instead of fetching the URL again.
    if let Some(images) = images
        && !url.starts_with("data:")
        && !url.starts_with("canvas:")
    {
        match images.presentation(url).await {
            crate::page_images::Presentation::Image(image) => {
                if image.status != 200 || image.body.is_empty() {
                    return None;
                }
                let raw = image.body.clone();
                let (intrinsic, has_alpha) = decoded_intrinsic(raw.clone()).await?;
                crate::img::record_svg_intrinsic_metadata(url, &raw);
                return Some(DecodedImage {
                    raw,
                    intrinsic,
                    has_alpha,
                });
            }
            crate::page_images::Presentation::Failed => return None,
            crate::page_images::Presentation::Unavailable => {}
        }
    }
    // A canvas presentation was handed over as raw pixels by the page's own
    // rendering; its key names the canvas, not a resource.
    if url.starts_with("canvas:") {
        let raw = crate::img::registered_canvas_frame(url)?;
        let (intrinsic, has_alpha) = decoded_intrinsic(raw.clone()).await?;
        return Some(DecodedImage {
            raw,
            intrinsic,
            has_alpha,
        });
    }
    // A `data:` image (a rewritten inline SVG, or a page's own data image)
    // carries its bytes — decode locally, no fetch, no SSRF concern.
    if url.starts_with("data:") {
        let raw: std::sync::Arc<[u8]> = crate::img::decode_data_url(url)?.into();
        let (intrinsic, has_alpha) = decoded_intrinsic(raw.clone()).await?;
        return Some(DecodedImage {
            raw,
            intrinsic,
            has_alpha,
        });
    }
    // A `blob:` image resolves from the page's blob byte mirror — bytes the
    // page's own JS minted via `URL.createObjectURL` (Steam's login QR).
    // Keyed without a fragment, like the JS-side store; never the wire.
    if url.starts_with("blob:") {
        let raw: std::sync::Arc<[u8]> =
            crate::page_images::presentation_blob(page, url, blobs, images)?
                .read()
                .ok()?
                .into();
        let (intrinsic, has_alpha) = decoded_intrinsic(raw.clone()).await?;
        return Some(DecodedImage {
            raw,
            intrinsic,
            has_alpha,
        });
    }
    let parsed = http::parse_url(url).or_else(|| crate::file::parse_url(url))?;
    if !http::subresource_allowed(page, &parsed) {
        return None;
    }
    // Send a Referer like a browser does: many image/media CDNs (gelbooru
    // and most boorus, plenty of others) hotlink-protect and 302/403 a
    // refererless request to a placeholder instead of the file.
    let mut req = http::Request::subresource(parsed, page, "image", None);
    req.web.request_policy = images.and_then(|images| images.presentation_policy(&req.url));
    req.cookie_context.as_mut().unwrap().cross_site_ancestor = restricted;
    http::set_image_accept(&mut req);
    // Fetch #determine-requests-referrer under the Document's policy.
    http::set_request_referrer(&mut req, Some(page), referrer_policy);
    let resp = http::fetch(&req).await.ok()?;
    if resp.status != 200 || resp.body.is_empty() {
        return None;
    }
    let raw: std::sync::Arc<[u8]> = resp.body.into();
    let (intrinsic, has_alpha) = decoded_intrinsic(raw.clone()).await?;
    // SVG 2 §8.12: a viewBox supplies an intrinsic ratio, but auto/percentage
    // root dimensions do not supply intrinsic dimensions. Publish that
    // distinction only after a successful decode, before layout receives the
    // decoder's concrete fallback bitmap dimensions.
    crate::img::record_svg_intrinsic_metadata(url, &raw);
    Some(DecodedImage {
        raw,
        intrinsic,
        has_alpha,
    })
}

/// Decode an image's intrinsic pixel dimensions on a blocking thread (sandboxed: a bad
/// image fails to `None`, never unwinds the worker — the terminal is safe
/// regardless, only the run loop restores it). The intrinsic box is the
/// fallback size; an SVG (or any image) whose element carries a CSS/attr
/// `width`/`height` is sized by that in `image_used_box`, which is why an
/// inline `<svg>` keeps its own element's replaced box (see
/// `Dom::svg_image_data`) instead of being clamped here.
async fn decoded_intrinsic(bytes: std::sync::Arc<[u8]>) -> Option<((u32, u32), bool)> {
    tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::img::info(&bytes)
                .ok()
                .map(|info| ((info.width, info.height), info.has_alpha))
        }))
        .ok()
        .flatten()
    })
    .await
    .ok()?
}

/// The cell box an image occupies: its natural size at the terminal font,
/// scaled down (never up) to fit `IMG_MAX_CELLS` while preserving aspect.
/// Layout clamps the width further to the content width (rescaling height).
#[cfg(test)]
fn natural_cell_box_dimensions(
    width: u32,
    height: u32,
    font: ratatui_image::FontSize,
) -> (u16, u16) {
    // Match ratatui-image's natural_size rounding exactly, without forcing SVG
    // through a throwaway intrinsic-size rasterization just to read dimensions.
    let cw = (width as f32 / f32::from(font.width.max(1)))
        .ceil()
        .max(1.0);
    let ch = (height as f32 / f32::from(font.height.max(1)))
        .ceil()
        .max(1.0);
    let scale = (IMG_MAX_CELLS.0 / cw).min(IMG_MAX_CELLS.1 / ch).min(1.0);
    let w = (cw * scale).round().max(1.0) as u16;
    let h = (ch * scale).round().max(1.0) as u16;
    (w, h)
}

/// Compatibility helper for the frontend's key regression tests.
#[cfg(test)]
fn encode_key(key: KeyEvent, crlf: bool) -> Option<Vec<u8>> {
    let mut terminal = Vt::new(24, 80);
    terminal.crlf = crlf;
    terminal
        .encode_key(&crate::terminal::from_crossterm(key))
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    #[test]
    fn bookmark_page_resolves_every_protocol_when_opened_and_rewrapped() {
        let addresses = [
            "http://example.test/",
            "https://example.test/",
            "gopher://example.test/7/a/../search%FF%09rust%20lang",
            "gophers://example.test/7/a/../search%FF%09rust%20lang",
            "gemini://example.test/",
            "finger://example.test/alice",
            "whois://example.test/example.test",
            "dict://example.test/d:hello",
            "telnet://[::1]:23",
            "telnets://example.test:992",
        ];
        let entries: Vec<_> = addresses
            .iter()
            .enumerate()
            .map(|(i, address)| crate::bookmarks::Entry {
                id: i as u64 + 1,
                title: format!("Destination {i} with a title long enough to wrap"),
                url: (*address).into(),
            })
            .collect();
        let source = crate::bookmarks::listing(&entries, "");
        for width in [100, 20] {
            let doc = super::App::about_doc("about:bookmarks".into(), source.clone(), width);
            let links: Vec<_> = doc
                .lines
                .iter()
                .filter_map(|line| line.link.clone())
                .collect();
            let expected: Vec<_> = addresses
                .iter()
                .map(|address| crate::gopher::absolute_link(address).unwrap())
                .collect();
            assert_eq!(links, expected);
        }
    }

    #[tokio::test]
    async fn bookmark_shortcuts_save_current_page_and_preserve_telnet_bytes() {
        let mut app = super::App::new(None, 23);
        let (worker, mut requests) = crate::bookmarks::Worker::test_channel();
        app.bookmarks = Some(worker);
        let url = crate::gopher::GopherUrl::parse("gopher://e/7/search%09rust%20lang").unwrap();
        app.navigate_to(crate::gopher::parse(
            &url,
            b"iHi\t\te\t70\r\n.\r\n".to_vec(),
            false,
            80,
        ));
        app.mode = super::Mode::Session;
        app.on_terminal_event(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('b'),
                crossterm::event::KeyModifiers::CONTROL,
            ),
        ))
        .await;
        assert!(
            matches!(requests.try_recv().unwrap(), crate::bookmarks::Operation::Add { url: saved, .. } if saved == url.to_string())
        );
        app.on_terminal_event(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('b'),
                crossterm::event::KeyModifiers::ALT,
            ),
        ))
        .await;
        assert!(matches!(
            requests.try_recv().unwrap(),
            crate::bookmarks::Operation::List(_)
        ));
        app.browser = None;
        app.connected = true;
        app.vt.input_mode = Some(super::InputMode::Character);
        let (commands, mut remote) = tokio::sync::mpsc::channel(8);
        app.conn = Some(crate::telnet::Handle::for_test(commands));
        for (modifier, expected) in [
            (crossterm::event::KeyModifiers::CONTROL, b"\x02".as_slice()),
            (crossterm::event::KeyModifiers::ALT, b"\x1bb".as_slice()),
        ] {
            app.on_terminal_event(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Char('b'), modifier),
            ))
            .await;
            assert!(
                matches!(remote.try_recv().unwrap(), crate::telnet::Command::Send(bytes) if bytes == expected)
            );
            assert!(requests.try_recv().is_err());
        }
        app.host = Some("bbs.example".into());
        app.port = 992;
        app.tls = true;
        app.execute_command("bookmark").await;
        assert!(
            matches!(requests.try_recv().unwrap(), crate::bookmarks::Operation::Add { url, .. } if url == "telnets://bbs.example:992")
        );
    }

    #[tokio::test]
    async fn gopher_search_and_file_types_choose_their_handlers() {
        let mut app = super::App::new(None, 23);
        app.dispatch_open("gopher://e/7/search", None);
        assert_eq!(app.mode, super::Mode::Search);
        assert!(app.fetch_task.is_none());
        app.dispatch_open("gopher://e/7/search%09rust%20lang", None);
        assert!(app.fetch_task.is_some());
        app.dispatch_open("gopher://e/9/archive.zip", None);
        assert!(app.file_dialog.is_none());
        assert!(
            app.fetch_task.is_some(),
            "generic files need a content check"
        );
        app.dispatch_open("gopher://e/6/archive.uu", None);
        assert!(app.file_dialog.is_some());
        assert!(app.fetch_task.is_none());
    }

    use super::{HISTORY_CAP, History};
    use crate::doc::Link;

    fn download_offer() -> crate::download::DownloadOffer {
        crate::download::DownloadOffer {
            url: url::Url::parse("https://example.test/report.pdf").unwrap(),
            content_type: String::from("application/pdf"),
            suggested_filename: String::from("report.pdf"),
            content_length: Some(42),
            body: b"%PDF-1.7".to_vec(),
            referrer: None,
            fetch_body: false,
            gopher: None,
            transfer: None,
        }
    }

    #[test]
    fn command_replaces_file_dialog_without_touching_background_downloads() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.file_dialog = Some(super::FileDialog {
            offer: download_offer(),
            selected: 0,
        });
        app.downloads_in_flight = 2;

        app.open_command();

        assert_eq!(app.mode, super::Mode::Command);
        assert!(app.file_dialog.is_none());
        assert_eq!(app.downloads_in_flight, 2);
    }

    #[tokio::test]
    async fn unsupported_navigation_becomes_prompt_before_page_execution() {
        let response = crate::http::Response {
            internal: None,
            service_client: None,
            url: url::Url::parse("https://example.test/report.pdf").unwrap(),
            status: 200,
            status_text: String::new(),
            content_type: String::from("application/pdf"),
            headers: vec![],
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
        let payload = super::prepare_http_payload(
            response,
            (80, 24),
            (8, 16),
            Default::default(),
            true,
            None,
            None,
        )
        .await;
        assert!(matches!(payload, super::Payload::Download(_)));
    }

    #[test]
    fn lazy_image_candidates_follow_viewport_and_keep_fixed_content_eager() {
        let image = |source: &str, y: f32, fixed: bool| crate::doc::DeferredImage {
            source: source.into(),
            rect: crate::render::CssRect::new(0.0, y, 100.0, 100.0),
            fixed,
        };
        let images = vec![
            image("near", 900.0, false),
            image("far", 4_000.0, false),
            image("fixed", 0.0, true),
            image("near", 950.0, false),
        ];

        assert_eq!(
            super::deferred_image_candidates(&images, 0.0, 800.0),
            vec![String::from("near"), String::from("fixed")],
            "one viewport of look-ahead loads once per source"
        );
        assert_eq!(
            super::deferred_image_candidates(&images, 3_200.0, 800.0),
            vec![String::from("far"), String::from("fixed")],
            "scrolling resumes the newly-near resource"
        );
    }

    fn parse_for_app(
        app: &super::App,
        url: &url::Url,
        content_type: &str,
        body: &[u8],
        width: usize,
        viewport_height: usize,
        images: &crate::layout2::ImageSizes,
    ) -> crate::doc::Doc {
        let font = app.picker.font_size();
        crate::http::parse_terminal(
            url,
            content_type,
            body,
            width,
            viewport_height,
            (font.width, font.height),
            images,
        )
    }

    #[test]
    fn recalls_entries_and_restores_draft() {
        let mut h = History::default();
        h.push("north");
        h.push("kill rat");

        assert_eq!(h.up("unfinished"), Some("kill rat".into()));
        assert_eq!(h.up(""), Some("north".into()));
        assert_eq!(h.up(""), None); // already at the oldest
        assert_eq!(h.down(), Some("kill rat".into()));
        assert_eq!(h.down(), Some("unfinished".into())); // draft restored
        assert_eq!(h.down(), None); // already editing fresh
    }

    #[test]
    fn skips_empty_and_consecutive_duplicates() {
        let mut h = History::default();
        h.push("north");
        h.push("north");
        h.push("");
        h.push("south");
        h.push("north");
        assert_eq!(h.entries, ["north", "south", "north"]);
    }

    #[test]
    fn editing_detaches_from_browse_position() {
        let mut h = History::default();
        h.push("look");
        assert_eq!(h.up(""), Some("look".into()));
        h.detach();
        // Up now stashes the edited text as the new draft.
        assert_eq!(h.up("look around"), Some("look".into()));
        assert_eq!(h.down(), Some("look around".into()));
    }

    #[test]
    fn new_connection_gets_a_fresh_emulator() {
        let mut app = super::App::new(None, 23);

        // A server killed mid-redraw leaves a scroll region (rows 1-20,
        // e.g. a BBS with a status bar) with the cursor parked below it.
        app.vt.process(b"\x1b[1;20r\x1b[24;1H");

        // Reproduce the bug: below the region, LF can neither advance nor
        // scroll, so every line of the next session lands on row 24,
        // overwriting itself.
        app.vt.process(b"one\r\ntwo\r\nthree");
        let stale = app.vt.screen().contents();
        assert!(!stale.contains("one"), "scroll region should eat old lines");
        assert!(!stale.contains("two"), "scroll region should eat old lines");
        assert!(stale.contains("three"));

        // The fix: open() resets the emulator before connecting.
        app.reset_screen();
        app.vt.process(b"one\r\ntwo\r\nthree");
        let screen = app.vt.screen();
        assert_eq!(screen.cell(0, 0).unwrap().contents(), "o");
        assert_eq!(screen.cell(1, 0).unwrap().contents(), "t");
        assert_eq!(screen.cell(2, 0).unwrap().contents(), "t");
        let fresh = screen.contents();
        assert!(fresh.contains("one") && fresh.contains("two") && fresh.contains("three"));
    }

    #[test]
    fn answers_ansi_detection_probes() {
        let mut app = super::App::new(None, 23);

        // Synchronet-style ANSI detection: park the cursor far off-screen,
        // then ask where it actually ended up.
        let replies = app.on_data(b"\x1b[255;255H\x1b[6n");
        assert_eq!(replies, [b"\x1b[24;80R".to_vec()]);

        // Status report and device attributes.
        let replies = app.on_data(b"\x1b[5n\x1b[c");
        assert_eq!(replies, [b"\x1b[0n".to_vec(), b"\x1b[?1;2c".to_vec()]);

        // No probes in plain ANSI art: color codes must not trigger replies.
        assert!(app.on_data(b"\x1b[1;35mNIGHT CITY\x1b[0m\r\n").is_empty());
    }

    #[test]
    fn detects_probe_split_across_segments() {
        let mut det = super::new_vt(24, 80);
        assert!(det.process(b"hello \x1b[").is_empty());
        assert!(det.process(b"6").is_empty());
        assert_eq!(det.process(b"n world"), [b"\x1b[1;7R".to_vec()]);
    }

    #[test]
    fn enter_defers_nvt_encoding_to_the_transport() {
        use crossterm::event::{KeyCode, KeyEvent};
        let enter = KeyEvent::from(KeyCode::Enter);
        assert_eq!(super::encode_key(enter, false), Some(b"\r".to_vec()));
        assert_eq!(super::encode_key(enter, true), Some(b"\r\n".to_vec()));
    }

    /// Char-mode sessions forward the keys a full-screen BBS app binds:
    /// F1-F4 as the VT100 PF keys (SS3), F5-F12 as the VT220-style CSI codes
    /// (with the historic gaps at 16/22), Insert, and Shift-Tab as CSI Z.
    #[test]
    fn char_mode_encodes_function_and_editing_keys() {
        use crossterm::event::{KeyCode, KeyEvent};
        let k = |code| super::encode_key(KeyEvent::from(code), false);
        assert_eq!(k(KeyCode::F(1)), Some(b"\x1bOP".to_vec()));
        assert_eq!(k(KeyCode::F(4)), Some(b"\x1bOS".to_vec()));
        assert_eq!(k(KeyCode::F(5)), Some(b"\x1b[15~".to_vec()));
        assert_eq!(k(KeyCode::F(6)), Some(b"\x1b[17~".to_vec()));
        assert_eq!(k(KeyCode::F(10)), Some(b"\x1b[21~".to_vec()));
        assert_eq!(k(KeyCode::F(12)), Some(b"\x1b[24~".to_vec()));
        assert_eq!(k(KeyCode::F(13)), Some(b"\x1b[25~".to_vec()));
        assert_eq!(k(KeyCode::Insert), Some(b"\x1b[2~".to_vec()));
        assert_eq!(k(KeyCode::BackTab), Some(b"\x1b[Z".to_vec()));
    }

    /// Regression (live-verified before the fix): the redraw-economy frame
    /// signature must track the gopher/gemini LINE-model selection. A Down
    /// that steps the highlight without scrolling hashed identical, so the
    /// draw was skipped — the highlight and status preview froze while Enter
    /// followed the invisibly-moved selection.
    #[test]
    fn frame_sig_tracks_the_line_model_selection() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.navigate_to(gopher_doc("xxxx"));
        let before = app.browser_frame_sig().expect("plain browser state hashes");
        // The gopherus walk: the selection steps, the scroll stays pinned
        // (the page fits on screen).
        app.browser_walk(1);
        assert_ne!(selected(&app), Some(0), "walk moved the selection");
        let after = app.browser_frame_sig().expect("still hashable");
        assert_ne!(before, after, "selection change must change the sig");
    }

    #[test]
    fn frame_sig_tracks_fixed_image_protocol_readiness() {
        use ratatui::layout::Size;

        let url = url::Url::parse("https://example.com/").unwrap();
        let image_url = String::from("https://example.com/close.png");
        let mut images = crate::layout2::ImageSizes::new();
        images.insert(image_url.clone(), (4, 4));
        let doc = crate::http::parse(
            &url,
            "text/html",
            br#"<body><div style="position:fixed;left:0;top:0"><img src="/close.png"></div></body>"#,
            80,
            24,
            &images,
        );
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.browser = Some(super::BrowserView {
            doc,
            selected: None,
            sel_item: None,
            sel_fixed: None,
            scroll: 0,
            history: vec![],
            forward: vec![],
        });
        let item = app
            .browser
            .as_ref()
            .unwrap()
            .doc
            .fixed
            .iter()
            .flat_map(|fixed| &fixed.rows)
            .flat_map(|row| &row.items)
            .find(|item| item.image.as_deref() == Some(image_url.as_str()))
            .cloned()
            .expect("fixed image item");
        let key = super::EncKey::for_item(&image_url, &item);
        let before = app.browser_frame_sig().expect("fixed page hashes");

        let (decoded, _) = crate::img::decode(&crate::img::red_png()).unwrap();
        let protocol = crate::img::encode_sliced(
            &app.picker,
            decoded,
            Size::new(key.w, key.h),
            key.crop,
            key.pixelated,
        )
        .unwrap();
        app.image_protocols.insert(key, protocol);
        let after = app.browser_frame_sig().expect("fixed page still hashes");
        assert_ne!(before, after, "fixed image reveal must request a redraw");
    }

    /// Navigating (push, back, or reload) drops a pinned-rail selection with
    /// the doc it addressed — `selected_link` consults `sel_fixed` FIRST, so
    /// a stale address left Enter dead (or aimed at the wrong rail link on a
    /// page that also has fixed layers). An open <select> dropdown is
    /// likewise anchored to the old doc and closes.
    #[test]
    fn navigation_clears_stale_rail_selection_and_select_menu() {
        let mut app = super::App::new(None, 23);
        app.navigate_to(gopher_doc("x"));
        app.browser.as_mut().unwrap().sel_fixed = Some((3, 2, 1));
        app.select_menu = Some(super::SelectMenu {
            form: 0,
            field: 0,
            options: vec![(String::from("A"), String::from("a"))],
            highlight: 0,
            scroll: 0,
            anchor_row: 0,
            anchor_col: 0,
        });
        app.navigate_to(gopher_doc("xx"));
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.sel_fixed, None, "push cleared the rail selection");
        assert!(app.select_menu.is_none(), "push closed the dropdown");

        app.browser.as_mut().unwrap().sel_fixed = Some((3, 2, 1));
        app.browser_back();
        assert_eq!(app.browser.as_ref().unwrap().sel_fixed, None, "back too");

        app.browser.as_mut().unwrap().sel_fixed = Some((3, 2, 1));
        app.replace_nav = true;
        app.navigate_to(gopher_doc("xxx"));
        assert_eq!(
            app.browser.as_ref().unwrap().sel_fixed,
            None,
            "reload (replace) too"
        );
    }

    /// A page-event batch that is NOT the submit answer (an autonomous timer
    /// render, a bare Settled) must not consume the recorded submit target:
    /// the engine runs at rest, so such batches routinely land between the
    /// Submit dispatch and its SubmitDefault answer — taking the record on
    /// every batch silently dropped the fallback static submit.
    #[tokio::test]
    async fn intervening_page_events_do_not_drop_the_pending_submit() {
        let mut app = app_browsing(
            "text/html",
            r#"<form action="/go" method="get"><input type="text" name="q" value="hi"><input type="submit" value="Go"></form>"#,
        );
        app.pending_live_submit = Some((0, 1));
        // An unrelated batch (what a timer tick's settle looks like).
        app.on_page_evt(crate::js::PageEvt::Settled);
        assert_eq!(app.pending_live_submit, Some((0, 1)), "record survives");
        // The real answer arrives: the static GET submit fires.
        app.on_page_evt(crate::js::PageEvt::SubmitDefault);
        assert_eq!(app.pending_live_submit, None, "record consumed");
        assert!(app.loading(), "static submit kicked off the fetch");
        assert!(
            app.status.contains("/go"),
            "fetching the form action: {}",
            app.status
        );
    }

    #[tokio::test]
    async fn page_form_payload_submits_even_when_the_form_is_not_painted() {
        // Live rendering omits display:none form subtrees. A requestSubmit
        // event therefore carries the entry list built in the resident page
        // DOM, rather than depending on a form-node mapping in the painted Doc.
        let mut app = app_browsing(
            "text/html",
            "<main>Please wait</main><form style=\"display:none\"><input name=solution></form>",
        );
        app.on_page_evt(crate::js::PageEvt::SubmitForm {
            form: 999,
            submitter: None,
            submission: Some(crate::js::FormSubmission {
                action: String::from("https://example.com/verify?old=discarded"),
                method: String::from("get"),
                content_type: String::new(),
                body: b"solution=42&token=abc".to_vec(),
                initiator: None,
            }),
        });
        assert!(app.loading(), "page-driven native GET started");
        assert!(
            app.status
                .contains("https://example.com/verify?solution=42&token=abc"),
            "GET entry list replaces the action query: {}",
            app.status
        );
    }

    /// Committing a <select> whose indices went stale (a live re-render
    /// reshaped `forms` while the dropdown was open) drops the write with a
    /// notice — it used to index straight into `forms[form].fields[field]`
    /// and panic the main thread.
    #[test]
    fn select_commit_with_stale_indices_is_dropped_not_a_panic() {
        let mut app = app_browsing("text/html", "<p>no forms here</p>");
        app.select_menu = Some(super::SelectMenu {
            form: 3,
            field: 7,
            options: vec![(String::from("A"), String::from("a"))],
            highlight: 0,
            scroll: 0,
            anchor_row: 0,
            anchor_col: 0,
        });
        app.commit_select_highlight(); // must not panic
        assert!(app.notice, "the dropped write is surfaced");
        assert!(app.select_menu.is_none());
    }

    /// A live re-render closes an open <select> dropdown only when it
    /// removed (or retyped) the field the menu is bound to; an unrelated
    /// update leaves the user's open menu alone.
    #[test]
    fn live_render_closes_the_select_menu_only_when_its_field_vanishes() {
        let html = r#"<form action="/f"><select name="s"><option value="1">one</option></select></form><p id="x">hi</p>"#;
        let mut app = app_browsing("text/html", html);
        let field = app.browser.as_ref().unwrap().doc.forms[0]
            .fields
            .iter()
            .position(|f| matches!(f.kind, crate::doc::FieldKind::Select(_)))
            .expect("select field");
        app.select_menu = Some(super::SelectMenu {
            form: 0,
            field,
            options: vec![(String::from("one"), String::from("1"))],
            highlight: 0,
            scroll: 0,
            anchor_row: 0,
            anchor_col: 0,
        });
        app.replace_live_doc(html.as_bytes().to_vec());
        assert!(app.select_menu.is_some(), "unrelated update keeps the menu");
        app.replace_live_doc(b"<p>form gone</p>".to_vec());
        assert!(app.select_menu.is_none(), "vanished field closes the menu");
    }

    /// `set image <proto>` drops inline-image encodes (they're baked for the
    /// OLD protocol) and stale in-flight results land ignored — the page
    /// otherwise kept rendering sixel after `set image halfblocks`.
    #[test]
    fn protocol_switch_drops_cached_and_inflight_encodes() {
        let mut app = super::App::new(None, 23);
        let key = super::EncKey {
            url: String::from("https://example.com/a.png"),
            w: 4,
            h: 2,
            image_clip: None,
            crop: false,
            pixelated: false,
            tint: Some(super::svg_tint()),
        };
        app.failed_encodes.insert(key.clone());
        app.image_encoding.insert(key.clone());
        app.set_image_protocol("halfblocks");
        assert!(app.failed_encodes.is_empty(), "failure cache dropped");
        assert!(app.image_encoding.is_empty(), "in-flight markers dropped");
        assert!(app.image_protocols.is_empty());
        // A result from before the switch is recognized as stale: nothing is
        // recorded, and a re-requested key's fresh in-flight marker survives.
        app.image_encoding.insert(key.clone());
        app.on_enc(super::EncMsg {
            key: key.clone(),
            protocol: None,
            epoch: 0, // pre-switch epoch
        });
        assert!(app.failed_encodes.is_empty(), "stale result not recorded");
        assert!(app.image_encoding.contains(&key), "fresh marker survives");
        // A current-epoch result applies normally.
        app.on_enc(super::EncMsg {
            key: key.clone(),
            protocol: None,
            epoch: app.enc_epoch,
        });
        assert!(app.failed_encodes.contains(&key));
        assert!(app.image_encoding.is_empty());
    }

    /// Esc must abort the image fetch batch itself — the old code only
    /// dropped the receiver, so a 100-image page kept fetching them all in
    /// the background after "Stopped — load cancelled".
    #[tokio::test]
    async fn stop_loading_aborts_image_batches() {
        let mut app = app_browsing("text/html", "<p>x</p>");
        let page = url::Url::parse("http://127.0.0.1:9/").unwrap();
        app.start_image_loads(page, vec![String::from("http://127.0.0.1:9/a.png")]);
        assert!(!app.imgs_in_flight.is_empty());
        assert!(app.loading(), "a batch drives the loading pulse");
        assert_eq!(app.imgs_tasks.len(), 1);
        app.stop_loading();
        assert!(app.imgs_in_flight.is_empty(), "Esc forgets in-flight urls");
        assert!(app.imgs_tasks.is_empty(), "Esc aborted the batch task");
        assert!(!app.loading());
    }

    /// A failed fetch/decode is REMEMBERED for the page: a live page that
    /// re-renders every second passes the full URL list to
    /// `start_image_loads` each time, and without the negative cache it
    /// refetched every broken image once per render. Navigation clears the
    /// memory, so a reload retries.
    #[tokio::test]
    async fn a_failed_image_is_not_refetched_until_navigation() {
        let mut app = app_browsing("text/html", "<p>x</p>");
        let url = String::from("https://example.com/broken.png");
        app.on_img_load(super::ImgLoadMsg {
            url: url.clone(),
            decoded: None,
        });
        assert!(app.failed_images.contains(&url), "failure remembered");
        let page = url::Url::parse("https://example.com/").unwrap();
        app.start_image_loads(page, vec![url.clone()]);
        assert!(
            app.imgs_in_flight.is_empty(),
            "no refetch of a known-bad url"
        );
        assert!(app.imgs_tasks.is_empty(), "no batch spawned");
        app.navigate_to(gopher_doc("x"));
        assert!(app.failed_images.is_empty(), "navigation clears the memory");
    }

    /// A reload that lands a shorter document clamps the ridden scroll to
    /// the new MAX scroll (extent − viewport), not to the last row — which
    /// parked the viewport on a lone top row with blank space below.
    #[test]
    fn reload_clamps_scroll_by_viewport_height() {
        let mut app = super::App::new(None, 23);
        app.navigate_to(gopher_doc(&"i".repeat(100)));
        app.browser.as_mut().unwrap().scroll = 90;
        app.replace_nav = true;
        app.navigate_to(gopher_doc(&"i".repeat(50)));
        let height = app.last_inner.1.max(1) as usize;
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.scroll, 50usize.saturating_sub(height));
    }

    /// A decode that raced a navigation (its result was already queued when
    /// the batch was aborted) must not trigger a relayout of the unrelated
    /// NEW page — only URLs the current doc references count.
    #[test]
    fn stale_decodes_do_not_relayout_the_new_page() {
        let mut app = app_browsing("text/html", "<p>no images here</p>");
        app.pending_decoded_urls
            .push(String::from("https://old.example/x.png"));
        // Sentinel: a relayout re-parses and overwrites `wrapped_to` with
        // the real width; the stale URL must not trigger one.
        app.browser.as_mut().unwrap().doc.wrapped_to = 7777;
        app.apply_pending_image_decodes();
        assert_eq!(
            app.browser.as_ref().unwrap().doc.wrapped_to,
            7777,
            "no relayout for a URL the doc doesn't reference"
        );
        assert!(app.pending_decoded_urls.is_empty(), "pending drained");
    }

    /// A live resize is owned by the resident actor. App sends the CSS-pixel
    /// viewport and leaves its current presentation intact until the actor's
    /// next typed PixelLayout arrives; it never reparses stale raw/patch HTML.
    #[test]
    fn live_resize_waits_for_the_actor_pixel_layout_without_reparsing_html() {
        let base = url::Url::parse("https://ex.com/").unwrap();
        // A definite-height overflow-y box with enough content to become a
        // Region, carrying the actor node id the live serializer bakes.
        let stale: String = (0..40).map(|i| format!("<div>STALE{i}</div>")).collect();
        let body = format!(
            "<body><div data-trust-node=\"7\" style=\"height:96px;overflow-y:auto\">{stale}</div></body>"
        );
        let mut app = super::App::new(None, 23);
        app.last_inner = (40, 50);
        let doc = crate::http::parse(
            &base,
            "text/html; charset=utf-8",
            body.as_bytes(),
            40,
            50,
            &crate::layout2::ImageSizes::new(),
        );
        app.navigate_to(doc);
        {
            let g = app.browser.as_ref().unwrap();
            assert_eq!(g.doc.regions.len(), 1, "the overflow box is a region");
            assert_eq!(g.doc.regions[0].live_node, Some(7));
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));

        // Even if legacy retained-patch state exists, resize must not use it as
        // a second source of DOM truth.
        let fresh: String = (0..40).map(|i| format!("<div>FRESH{i}</div>")).collect();
        let fragment = format!(
            "<div data-trust-node=\"7\" style=\"height:96px;overflow-y:auto\">{fresh}</div>"
        );
        app.region_live.insert(
            7,
            super::RegionLive {
                html: fragment.into_bytes(),
            },
        );
        // Resize leaves the current terminal adapter untouched and asks the
        // canonical actor for a new CSS-pixel layout.
        app.last_inner = (60, 50);
        app.sync_browser_wrap();
        let texts = |app: &super::App| {
            app.browser.as_ref().unwrap().doc.regions[0]
                .buffer
                .iter()
                .flat_map(|row| &row.items)
                .map(|item| item.text.clone())
                .collect::<Vec<_>>()
        };
        assert!(texts(&app).iter().any(|text| text.contains("STALE0")));

        app.sync_page_viewport();
        let viewport = match rx.try_recv().expect("viewport sent to actor") {
            crate::js::PageCmd::Viewport(viewport) => viewport,
            other => panic!("expected viewport update, got {other:?}"),
        };

        // Simulate the actor's response from its canonical, already-mutated
        // arena. The App adapter consumes the typed result directly.
        let actor_html =
            format!("<body><div style=\"height:96px;overflow-y:auto\">{fresh}</div></body>");
        let mut dom = crate::dom::Dom::parse_document(&actor_html);
        dom.set_render_clickables(Default::default(), true);
        let rendered = crate::http::render_arena(
            &dom,
            &base,
            viewport,
            1.0,
            None,
            &crate::layout2::ImageSizes::new(),
        );
        app.replace_live_rendered(rendered);
        let texts = texts(&app);
        assert!(
            texts.iter().any(|text| text.contains("FRESH0")),
            "{texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.contains("STALE0")),
            "{texts:?}"
        );
    }

    #[test]
    fn cp437_encoding_renders_bbs_art() {
        let mut app = super::App::new(None, 23);

        // Box-drawing bytes are invalid UTF-8: garbage without translation.
        app.on_data(b"\xC9\xCD\xBB");
        assert!(!app.vt.screen().contents().contains("╔═╗"));

        app.reset_screen();
        app.vt.encoding = super::Encoding::Cp437;
        app.on_data(b"\xC9\xCD\xBB");
        assert!(app.vt.screen().contents().contains("╔═╗"));
    }

    #[tokio::test]
    async fn terminal_encoding_is_isolated_from_other_protocol_preferences() {
        let mut app = super::App::new(None, 23);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        app.conn = Some(crate::telnet::Handle::for_test(tx));
        app.connected = true;
        app.mode = super::Mode::Session;
        app.vt.input_mode = Some(super::InputMode::Character);
        app.vt.encoding = super::Encoding::Cp437;
        app.encoding = super::Encoding::Utf8; // another protocol's preference
        app.on_data(b"\xc9\xcd\xbb");
        assert!(app.vt.visible_text().contains("╔═╗"));
        app.on_paste("é".into()).await;
        assert!(
            matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == [0x82])
        );
    }

    #[test]
    fn bell_fires_once_per_bel() {
        let mut app = super::App::new(None, 23);
        assert!(!app.take_bell());
        app.on_data(b"ding\x07");
        assert!(app.take_bell());
        assert!(!app.take_bell());
        app.on_data(b"\x07\x07");
        assert!(app.take_bell());
    }

    #[tokio::test]
    async fn referrer_limit_command_and_status_share_browser_settings() {
        // Like the cookie setting, this affects every tab. Isolate the
        // preference from other tests and exercise startup and live changes.
        if std::env::var_os("TRUST_TEST_REFERRER_CHILD").is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "referrer_limit_command_and_status_share_browser_settings",
                    "--nocapture",
                ])
                .env("TRUST_TEST_REFERRER_CHILD", "1")
                .env("TRUST_REFERRER_LIMIT", "strict")
                .env_remove("TRUST_CONTENT_BLOCKING")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        let mut tab = super::App::new(None, 23);
        let other = super::App::new(None, 23);
        let source = url::Url::parse("https://publisher.example/view?id=1").unwrap();
        let target = url::Url::parse("https://cdn.example/").unwrap();
        let referer = |destination: &url::Url| {
            crate::referrer_policy::ReferrerPolicy::UnsafeUrl
                .determine(&source, destination)
                .map(|url| url.to_string())
        };
        let status = other.status_report();
        assert!(status.contains("Ad and tracker filtering: on"));
        assert!(status.contains("Global Privacy Control: on"));
        assert!(status.contains("Referrer limit: strict"));
        assert_eq!(
            referer(&target).as_deref(),
            Some("https://publisher.example/")
        );
        tab.execute_command("set referrer same-origin").await;
        assert_eq!(referer(&target), None);
        assert_eq!(referer(&source).as_deref(), Some(source.as_str()));
        tab.execute_command("set referrer off").await;
        assert_eq!(referer(&source), None);
        tab.execute_command("set referrer unknown").await;
        assert!(tab.status.contains("usage: set referrer"));
        assert!(other.status_report().contains("Referrer limit: off"));
        tab.execute_command("set referrer standard").await;
        assert_eq!(referer(&target).as_deref(), Some(source.as_str()));
    }

    #[tokio::test]
    async fn status_command_preserves_the_remote_canvas() {
        let mut app = super::App::new(None, 23);
        app.vt.process(b"remote screen");
        let before = app.vt.screen().contents();
        app.execute_command("status").await;
        assert_eq!(app.vt.screen().contents(), before);
        assert_eq!(app.mode, super::Mode::Command);
        assert!(app.vt.report.as_ref().unwrap().contains("Disconnected"));
    }

    #[tokio::test]
    async fn media_caption_transcript_is_searchable_plain_text_at_each_width() {
        let mut app = super::App::new(None, 23);
        app.execute_command("help").await;
        let source = "English\n=> https://example.com/ a lyric\n# The very long second line";
        app.browser.as_mut().unwrap().doc.media_transcript = Some(source.into());
        app.execute_command("transcript").await;
        for width in [60, 20] {
            app.last_inner.0 = width;
            app.sync_browser_wrap();
            let doc = &app.browser.as_ref().unwrap().doc;
            assert_eq!(doc.raw, source.as_bytes());
            assert!(
                doc.lines
                    .iter()
                    .all(|line| line.link.is_none() && matches!(line.kind, crate::doc::Kind::Text))
            );
            assert!(doc.lines.iter().any(|line| line.text.contains("English")));
        }
    }

    #[tokio::test]
    async fn help_command_opens_the_about_page() {
        use crate::doc::{Kind, Link};
        let mut app = super::App::new(None, 23);
        app.execute_command("help").await;
        let g = app.browser.as_ref().expect("help opens a browser doc");
        assert!(matches!(&g.doc.url, Link::External(s) if s == "about:help"));
        assert!(
            g.doc
                .lines
                .iter()
                .any(|l| l.kind == Kind::Heading(1) && l.text.contains("TRust help"))
        );
        assert!(
            g.doc
                .lines
                .iter()
                .any(|l| l.kind == Kind::Pre && l.text.contains("open <host>")),
            "the command table renders preformatted"
        );

        // `?` is an alias.
        let mut app = super::App::new(None, 23);
        app.execute_command("?").await;
        assert!(app.browser.is_some());
    }

    #[tokio::test]
    async fn status_while_browsing_shows_a_page_and_back_returns() {
        use crate::doc::Link;
        let mut app = super::App::new(None, 23);
        app.navigate_to(gopher_doc("x.x"));
        app.execute_command("status").await;
        let g = app.browser.as_ref().unwrap();
        assert!(
            matches!(&g.doc.url, Link::External(s) if s == "about:status"),
            "status over a hidden feed renders as a page"
        );
        assert!(
            g.doc
                .lines
                .iter()
                .any(|l| l.text.contains("No connection."))
        );
        app.browser_back();
        let g = app.browser.as_ref().unwrap();
        assert!(
            matches!(&g.doc.url, Link::Gopher(_)),
            "back returns to the page"
        );
    }

    #[test]
    fn about_pages_rewrap_on_resize() {
        let mut app = super::App::new(None, 23);
        app.open_about("help");
        let before = app.browser.as_ref().unwrap().doc.wrapped_to;
        app.last_inner = (40, 20);
        app.sync_browser_wrap();
        let g = app.browser.as_ref().unwrap();
        assert_ne!(before, 40, "the test needs a real width change");
        assert_eq!(g.doc.wrapped_to, 40);
        assert!(!g.doc.lines.is_empty());
    }

    #[tokio::test]
    async fn deep_travel_regenerates_about_pages_locally() {
        use crate::doc::Link;
        let mut app = super::App::new(None, 23);
        app.open_about("help");
        app.navigate_to(http_doc("/a"));
        app.navigate_to(http_doc("/b"));
        let g = app.browser.as_ref().unwrap();
        assert!(g.history[0].doc.is_none(), "the deep about entry evicts");
        app.browser_back(); // /a, adjacent
        app.browser_back(); // about:help — deep, refetches
        assert_eq!(app.pending_travel, Some(-1));
        let msg = app
            .fetch_rx
            .as_mut()
            .expect("a local regeneration was dispatched")
            .recv()
            .await
            .expect("the about fetch settles");
        app.on_fetch(msg);
        let g = app.browser.as_ref().unwrap();
        assert!(
            matches!(&g.doc.url, Link::External(s) if s == "about:help"),
            "travel landed back on the regenerated page"
        );
        assert!(!g.doc.lines.is_empty());
        assert!(g.history.is_empty());
        assert_eq!(g.forward.len(), 2);
    }

    /// Build a browser doc from a pattern: 'x' = link line, '.' = text.
    fn gopher_doc(pattern: &str) -> crate::doc::Doc {
        use crate::doc::{Doc, DocLine, Kind, Link};
        let url = crate::gopher::GopherUrl::parse("gopher://test.host").unwrap();
        let lines = pattern
            .chars()
            .enumerate()
            .map(|(i, c)| DocLine {
                kind: if c == 'x' { Kind::Dir } else { Kind::Info },
                text: format!("line {i}"),
                link: (c == 'x').then(|| {
                    Link::Gopher(crate::gopher::GopherUrl {
                        host: String::from("test.host"),
                        port: 70,
                        tls: false,
                        item_type: '1',
                        query: None,
                        gopher_plus: None,
                        ask: None,
                        selector: format!("/{i}").into_bytes(),
                    })
                }),
            })
            .collect();
        // synthetic docs are never re-wrapped (empty `raw`)
        Doc::from_lines(Link::Gopher(url), lines, Vec::new(), 80, false, None)
    }

    fn selected(app: &super::App) -> Option<usize> {
        app.browser.as_ref().unwrap().selected
    }

    #[tokio::test]
    async fn reload_replaces_in_place_without_history_growth() {
        let mut app = super::App::new(None, 23);
        app.navigate_to(gopher_doc("ix"));
        app.navigate_to(gopher_doc("xxi"));
        let depth = app.browser.as_ref().unwrap().history.len();
        assert_eq!(depth, 1);

        // A reload-flagged navigation swaps the doc, history untouched.
        app.replace_nav = true;
        app.navigate_to(gopher_doc("iii"));
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.history.len(), 1);
        assert_eq!(g.doc.lines.len(), 3);

        // The flag is one-shot: the next navigation pushes again.
        app.navigate_to(gopher_doc("x"));
        assert_eq!(app.browser.as_ref().unwrap().history.len(), 2);

        // Nothing on screen: reload is a polite no-op.
        app.browser = None;
        app.reload();
        assert_eq!(app.status, "Nothing to reload.");
    }

    #[test]
    fn gopherus_highlight_rides_the_viewport() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 4); // 4-line viewport
        //                 lines: 0    1    2  3  4  5    6  7
        app.navigate_to(gopher_doc(".x...x.."));

        // First visible link is selected on load.
        assert_eq!(selected(&app), Some(1));
        // Scroll down: the link is still on screen, highlight stays put.
        app.browser_arrow(1);
        assert_eq!(selected(&app), Some(1));
        // It scrolls off the top: highlight jumps to the next visible link.
        app.browser_arrow(1);
        assert_eq!(selected(&app), Some(5));
        // Scrolling back up: 5 leaves through the bottom, 1 returns.
        app.browser_arrow(-1);
        assert_eq!(selected(&app), Some(1));
    }

    #[test]
    fn gopherus_no_visible_link_means_no_highlight() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 3);
        app.navigate_to(gopher_doc("x......x"));

        assert_eq!(selected(&app), Some(0));
        // Scroll into the link-free middle: nothing highlighted.
        app.browser_arrow(1);
        assert_eq!(selected(&app), None);
        app.browser_scroll(3, true); // mouse wheel
        assert_eq!(selected(&app), None);
        // The next link enters the viewport and takes the highlight.
        app.browser_arrow(1);
        assert_eq!(selected(&app), Some(7));
    }

    #[test]
    fn gopherus_walks_links_when_page_cannot_scroll() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 10); // taller than the document
        app.navigate_to(gopher_doc(".x.xx"));

        assert_eq!(selected(&app), Some(1));
        // The page is pinned, so Up/Down step between visible links.
        app.browser_arrow(1);
        assert_eq!(selected(&app), Some(3));
        app.browser_arrow(1); // line 4 is adjacent to 3: direct transition
        assert_eq!(selected(&app), Some(4));
        app.browser_arrow(1);
        assert_eq!(selected(&app), Some(4), "stays on the last link");
        app.browser_arrow(-1); // adjacent transition back
        assert_eq!(selected(&app), Some(3));
        app.browser_arrow(-1);
        app.browser_arrow(-1);
        assert_eq!(selected(&app), Some(1), "stays on the first link");
    }

    #[test]
    fn rewrap_on_resize_preserves_the_selected_link() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 10);
        let url = crate::gopher::GopherUrl::parse("gopher://t.h").unwrap();
        let raw = format!(
            "i{}\t\terror.host\t1\r\n1Link one\t/1\tt.h\t70\r\n1Link two\t/2\tt.h\t70\r\n.\r\n",
            "prose ".repeat(30) // 180 chars of info text above the links
        )
        .into_bytes();
        app.navigate_to(crate::gopher::parse(&url, raw, false, 80));

        // Select the second link.
        app.browser_arrow(1);
        let g = app.browser.as_ref().unwrap();
        let lines_at_80 = g.doc.lines.len();
        assert_eq!(g.doc.lines[g.selected.unwrap()].text, "Link two");

        // Halving the width re-wraps the prose; the links move to new
        // line indices but the selection stays on "Link two".
        app.last_inner = (40, 10);
        app.sync_browser_wrap();
        let g = app.browser.as_ref().unwrap();
        assert!(g.doc.lines.len() > lines_at_80, "narrower wrap adds rows");
        assert!(g.doc.lines.iter().all(|l| l.text.chars().count() <= 40));
        assert_eq!(g.doc.lines[g.selected.unwrap()].text, "Link two");
    }

    #[test]
    fn following_a_same_page_anchor_scrolls_without_refetching() {
        // A `<a href="#id">` on the current page scrolls the view to that anchor
        // (HTML "navigate to a fragment") instead of re-fetching. `anchor_rows`
        // resolves the id → row; the view moves and the doc is unchanged.
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 6); // small viewport so the anchor is below the fold
        let url = url::Url::parse("https://example.com/page").unwrap();
        let mut html = String::from("<body><a href=\"#bottom\">jump</a>");
        for i in 0..40 {
            html.push_str(&format!("<p>filler {i}</p>"));
        }
        html.push_str("<h2 id=bottom>END-MARKER</h2></body>");
        app.navigate_to(parse_for_app(
            &app,
            &url,
            "text/html",
            html.as_bytes(),
            80,
            6,
            &Default::default(),
        ));
        let bottom_row = *app
            .browser
            .as_ref()
            .unwrap()
            .doc
            .anchor_rows
            .get("bottom")
            .expect("anchor_rows has the #bottom section");
        assert!(bottom_row > 6, "anchor is below the 6-row fold");
        select_item(
            &mut app,
            |it| matches!(&it.link, Some(crate::doc::Link::Http(u)) if u.fragment() == Some("bottom")),
        );
        app.browser_follow();
        let g = app.browser.as_ref().unwrap();
        let max_scroll = g.doc.extent().saturating_sub(6);
        assert_eq!(
            g.scroll,
            bottom_row.min(max_scroll),
            "the view scrolled to the anchor (clamped near the end)"
        );
        assert!(g.scroll > 0, "the view actually moved");
        assert!(
            matches!(&g.doc.url, crate::doc::Link::Http(u) if u.as_str() == "https://example.com/page"),
            "still the same document — no refetch"
        );
    }

    #[test]
    fn v_routing_extracts_only_web_urls() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 24);
        let url = url::Url::parse("https://example.com/watch").unwrap();
        let html = b"<body><a href=\"https://youtu.be/dQw4w9WgXcQ\">vid</a>\
                     <a href=\"mailto:x@y.z\">mail</a></body>";
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            80,
            0,
            &Default::default(),
        ));

        // A web link → its absolute URL, ready for mpv.
        select_item(&mut app, |it| {
            matches!(&it.link, Some(crate::doc::Link::Http(_)))
        });
        assert_eq!(
            app.selected_web_url().as_deref(),
            Some("https://youtu.be/dQw4w9WgXcQ")
        );

        // A foreign scheme (mailto:) is not something mpv should get.
        select_item(&mut app, |it| {
            matches!(&it.link, Some(crate::doc::Link::External(_)))
        });
        assert_eq!(app.selected_web_url(), None);
    }

    #[test]
    fn mouse_wheel_scrolls_an_http_laid_out_doc() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let body: String = (0..40).map(|i| format!("<p>row {i}</p>")).collect();
        let html = format!("<body>{body}</body>");
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html.as_bytes(),
            80,
            0,
            &Default::default(),
        ));
        assert!(app.browser.as_ref().unwrap().doc.laid_out());
        assert_eq!(app.browser.as_ref().unwrap().scroll, 0);
        // Wheel down moves the viewport (the bug: lines.len()==0 pinned it).
        app.browser_scroll(3, true);
        assert_eq!(
            app.browser.as_ref().unwrap().scroll,
            3,
            "wheel scrolled down"
        );
        app.browser_scroll(3, true);
        assert_eq!(app.browser.as_ref().unwrap().scroll, 6);
        // Wheel up returns; clamps at the top.
        app.browser_scroll(-9, true);
        assert_eq!(
            app.browser.as_ref().unwrap().scroll,
            0,
            "clamped at the top"
        );
    }

    fn mouse(
        kind: crossterm::event::MouseEventKind,
        col: u16,
        row: u16,
    ) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind,
            column: col,
            row,
            modifiers: crossterm::event::KeyModifiers::empty(),
        }
    }

    fn item_point(
        app: &super::App,
        pred: impl Fn(&crate::layout2::Item) -> bool,
    ) -> (u16, u16, (usize, usize)) {
        let g = app.browser.as_ref().expect("a browser");
        for (r, row) in g.doc.rows.iter().enumerate() {
            for (i, item) in row.items.iter().enumerate() {
                if pred(item) {
                    return (
                        app.last_content_area.x + item.col,
                        app.last_content_area.y + r.saturating_sub(g.scroll) as u16,
                        (r, i),
                    );
                }
            }
        }
        panic!("target item not found")
    }

    #[test]
    fn http_mouse_hover_selects_clickable_item() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(2, 1, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let html = b"<body><p>plain <a href='/next'>next</a></p></body>";
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            80,
            0,
            &Default::default(),
        ));
        app.browser.as_mut().unwrap().sel_item = None;
        let (x, y, target) = item_point(&app, |it| it.link.is_some());

        app.on_mouse_event(mouse(crossterm::event::MouseEventKind::Moved, x, y));

        assert_eq!(app.browser.as_ref().unwrap().sel_item, Some(target));
    }

    /// A Mastodon-shaped page: a `position:fixed` rail followed in tree order
    /// by a positioned center column. CSS 2.1 Appendix E step 8 paints the
    /// later z-index:auto box above the rail, so the terminal composites the
    /// rail beneath the document (`under_document`).
    fn under_document_rail_app() -> super::App {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(1, 1, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let html = b"<body style='margin:0'>\
            <div style='position:fixed;top:0;left:0;width:160px'>\
              <a href='/rail'>Rail link</a><div>Rail text</div></div>\
            <div style='position:relative;margin-left:240px'>\
              <div>Center one</div><div>Center <a href='/center'>two</a></div></div>\
            </body>";
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            80,
            0,
            &Default::default(),
        ));
        let g = app.browser.as_mut().unwrap();
        assert!(
            g.doc.fixed.len() == 1 && g.doc.fixed[0].under_document,
            "the rail is composited beneath the later positioned column"
        );
        g.sel_item = None;
        g.sel_fixed = None;
        app
    }

    fn rail_item_point(app: &super::App, text: &str) -> (u16, u16, (usize, usize, usize)) {
        let g = app.browser.as_ref().unwrap();
        for (fi, layer) in g.doc.fixed.iter().enumerate() {
            for (r, row) in layer.rows.iter().enumerate() {
                for (i, item) in row.items.iter().enumerate() {
                    if item.text.contains(text) {
                        return (
                            app.last_content_area.x + layer.col + item.col,
                            app.last_content_area.y + layer.row + r as u16,
                            (fi, r, i),
                        );
                    }
                }
            }
        }
        panic!("rail item {text:?} not found")
    }

    #[test]
    fn under_document_fixed_rail_links_are_pointer_targets_where_uncovered() {
        // CSSOM View #dom-document-elementsfrompoint: hit testing visits boxes
        // topmost-first in paint order. Beside the positioned column nothing
        // covers the rail, so its link is the target (Mastodon's side rails).
        let mut app = under_document_rail_app();
        let (x, y, target) = rail_item_point(&app, "Rail");
        assert!(target.1 == 0, "the link is on the rail's first row");

        app.on_mouse_event(mouse(crossterm::event::MouseEventKind::Moved, x, y));

        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.sel_fixed, Some(target));
        assert_eq!(
            g.doc.fixed[target.0].rows[target.1].items[target.2].link,
            Some(crate::doc::Link::Http(
                url::Url::parse("https://example.com/rail").unwrap()
            ))
        );
        // Document content still wins over the rail where it paints.
        let (cx, cy, center) = item_point(&app, |it| it.link.is_some());
        app.on_mouse_event(mouse(crossterm::event::MouseEventKind::Moved, cx, cy));
        let g = app.browser.as_ref().unwrap();
        assert_eq!((g.sel_item, g.sel_fixed), (Some(center), None));
    }

    /// A rail of icon-and-label entries (two items per link) beside a feed.
    fn rail_nav_app() -> super::App {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(1, 1, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let html = b"<body style='margin:0'>\
            <div style='position:fixed;top:0;left:0;width:160px'>\
              <a href='/home'><span>*</span> Home</a><br>\
              <a href='/explore'><span>#</span> Trending</a></div>\
            <div style='position:relative;margin-left:240px'>\
              <div>Feed <a href='/post'>post</a></div><div>More <a href='/more'>more</a></div></div>\
            </body>";
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            80,
            0,
            &Default::default(),
        ));
        let g = app.browser.as_mut().unwrap();
        g.sel_item = None;
        g.sel_fixed = None;
        app
    }

    fn selected_link(app: &super::App) -> Option<String> {
        app.selected_link().map(|link| link.to_string())
    }

    #[test]
    fn left_and_right_move_between_the_document_and_a_pinned_rail() {
        let mut app = rail_nav_app();
        let (_, _, post) = item_point(&app, |it| it.text.contains("post"));
        app.browser.as_mut().unwrap().sel_item = Some(post);
        app.http_move(-1, true);
        assert_eq!(
            selected_link(&app).as_deref(),
            Some("https://example.com/home"),
            "Left from the feed's first row reaches the rail entry beside it"
        );
        app.http_move(1, true);
        assert_eq!(
            selected_link(&app).as_deref(),
            Some("https://example.com/post")
        );
    }

    #[test]
    fn rail_steps_skip_an_entrys_icon_and_label_twin() {
        let mut app = rail_nav_app();
        let (_, _, home) = rail_item_point(&app, "*");
        app.browser.as_mut().unwrap().sel_fixed = Some(home);
        app.http_move(1, false);
        assert_eq!(
            selected_link(&app).as_deref(),
            Some("https://example.com/explore")
        );
        app.http_move(-1, false);
        assert_eq!(
            selected_link(&app).as_deref(),
            Some("https://example.com/home")
        );
    }

    #[test]
    fn under_document_fixed_rail_links_are_keyboard_navigable() {
        let app = under_document_rail_app();
        let g = app.browser.as_ref().unwrap();
        let (_, _, target) = rail_item_point(&app, "Rail");
        assert_eq!(super::App::fixed_interactives(g), vec![target]);
    }

    #[test]
    fn document_rows_do_not_erase_an_under_document_rail() {
        // A document row's gap fill is not paint: the rail beneath shows
        // through every cell no document item occupies (CSS 2.1 Appendix E).
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = under_document_rail_app();
        let mut terminal = Terminal::new(TestBackend::new(82, 14)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row_text = |y: u16| -> String {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        };
        let top = app.last_content_area.y;
        let first = row_text(top);
        let second = row_text(top + 1);
        assert!(
            first.contains("Rail link") && first.contains("Center one"),
            "{first:?}"
        );
        assert!(
            second.contains("Rail text") && second.contains("Center two"),
            "{second:?}"
        );
    }

    #[test]
    fn track_position_maps_cursor_to_scroll() {
        // 100 rows of content, 10-row viewport (max scroll 90), track at rows
        // 1..11: the top of the track maps to 0, the bottom near the max, and a
        // fitting document (content ≤ viewport) never scrolls.
        assert_eq!(super::track_position(1, 10, 1, 100, 10), 0);
        assert!(
            super::track_position(1, 10, 10, 100, 10) >= 85,
            "bottom of the track seeks near the end"
        );
        assert_eq!(super::track_position(1, 10, 5, 8, 10), 0);
    }

    #[test]
    fn vertical_scrollbar_click_and_drag_seek_the_document() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(1, 1, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let body: String = (0..60).map(|i| format!("<p>line {i}</p>")).collect();
        let html = format!("<body>{body}</body>");
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html.as_bytes(),
            80,
            0,
            &Default::default(),
        ));
        let total = app.browser.as_ref().unwrap().doc.rows.len();
        assert!(total > 10, "the document is taller than the viewport");
        // Emulate the renderer recording the right-border track (rows 1..11).
        app.last_vbar = Some(super::ScrollTrack {
            rect: ratatui::layout::Rect::new(81, 1, 1, 10),
            principal: false,
            content: total,
            viewport: 10,
        });
        use crossterm::event::{MouseButton, MouseEventKind};
        // A left-press near the BOTTOM of the track grabs it and seeks toward
        // the end.
        app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), 81, 10));
        let after_click = app.browser.as_ref().unwrap().scroll;
        assert!(
            after_click > total / 2,
            "bottom click seeks near the end (got {after_click} of {total})"
        );
        // Dragging back to the TOP returns the scroll to 0 (the grab persists).
        app.on_mouse_event(mouse(MouseEventKind::Drag(MouseButton::Left), 81, 1));
        assert_eq!(app.browser.as_ref().unwrap().scroll, 0, "drag to top → 0");
        // Button-up releases the grab, so a later drag elsewhere is inert.
        app.on_mouse_event(mouse(MouseEventKind::Up(MouseButton::Left), 81, 1));
        app.on_mouse_event(mouse(MouseEventKind::Drag(MouseButton::Left), 40, 5));
        assert_eq!(
            app.browser.as_ref().unwrap().scroll,
            0,
            "no grab ⇒ a stray drag doesn't scroll"
        );
    }

    #[test]
    fn terminal_drag_keyboard_uses_only_explicit_drop_and_cancel() {
        use crate::js::{PageCmd, PageDrag};
        use crossterm::event::{KeyCode, KeyEvent};
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(2, 1, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let html =
            b"<body><p><a href='x-trust-js:42:'>from</a></p><p><a href='x-trust-js:77:'>to</a></p>";
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            80,
            0,
            &Default::default(),
        ));
        let (tx, mut rx) = tokio::sync::mpsc::channel(24);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        app.browser.as_mut().unwrap().sel_item = None;
        app.http_move(1, false);
        assert_eq!(app.terminal_drag_target(), Some(42));
        for code in [
            KeyCode::Char('d'),
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Char('d'),
            KeyCode::Esc,
        ] {
            app.http_nav(KeyEvent::from(code));
        }
        let mut actions = vec![];
        while let Ok(cmd) = rx.try_recv() {
            if let PageCmd::PageDrag(action) = cmd {
                actions.push(action);
            }
        }
        assert_eq!(
            actions,
            [
                PageDrag::Lift(42),
                PageDrag::Over(Some(77)),
                PageDrag::Drop(Some(77)),
                PageDrag::Lift(77),
                PageDrag::Cancel
            ]
        );
        assert!(!app.keyboard_drag);
    }

    #[test]
    fn mouse_and_keyboard_hover_feed_the_live_page_diffed() {
        // The hover pipeline end-to-end on the app side: mouse motion over a
        // marked target records a pending hover; the (dwell-elapsed) commit
        // sends ONE PageCmd::Hover; an unchanged target is free; a hover-only
        // (non-interactive) element resolves via the parse-time map; leaving
        // to chrome sends a single clear — and only after a Some was sent.
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(2, 1, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        // The x-trust-js anchor marker (a live clickable, actor node 42) and a
        // data-trust-hover host (hover-only div, actor node 77) — exactly what
        // the live serializer bakes.
        let html = b"<body><p>plain <a href='x-trust-js:42:/next'>next</a></p>\
             <div data-trust-hover='77'>hotzone</div></body>";
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            80,
            0,
            &Default::default(),
        ));
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));

        // Mouse over the anchor → pending target 42; the commit sends it.
        let (x, y, _) = item_point(&app, |it| it.text.contains("next"));
        app.on_mouse_event(mouse(crossterm::event::MouseEventKind::Moved, x, y));
        assert_eq!(app.hover_want.map(|(t, _, _)| t), Some(Some(42)));
        app.commit_page_hover();
        match rx.try_recv() {
            Ok(crate::js::PageCmd::Hover { node, .. }) => assert_eq!(node, Some(42)),
            other => panic!("expected Hover(42), got {other:?}"),
        }
        // The same target again is a no-op (the diff is the throttle).
        app.on_mouse_event(mouse(crossterm::event::MouseEventKind::Moved, x, y));
        assert_eq!(app.hover_want, None, "unchanged target must not re-arm");

        // The hover-only div is NOT interactive (never the selection), but it
        // IS a hover target via the parse-time map.
        let (hx, hy, _) = item_point(&app, |it| it.text.contains("hotzone"));
        app.on_mouse_event(mouse(crossterm::event::MouseEventKind::Moved, hx, hy));
        assert_eq!(app.hover_want.map(|(t, _, _)| t), Some(Some(77)));
        app.commit_page_hover();
        match rx.try_recv() {
            Ok(crate::js::PageCmd::Hover { node, .. }) => assert_eq!(node, Some(77)),
            other => panic!("expected Hover(77), got {other:?}"),
        }

        // Leaving to chrome clears — once.
        app.on_mouse_event(mouse(crossterm::event::MouseEventKind::Moved, 0, 0));
        assert_eq!(app.hover_want.map(|(t, _, _)| t), Some(None));
        app.commit_page_hover();
        match rx.try_recv() {
            Ok(crate::js::PageCmd::Hover { node, .. }) => assert_eq!(node, None),
            other => panic!("expected Hover(None), got {other:?}"),
        }
        app.on_mouse_event(mouse(crossterm::event::MouseEventKind::Moved, 0, 0));
        assert_eq!(app.hover_want, None, "a second clear must not be queued");

        // Keyboard: arrowing the selection onto the link hovers it too (the
        // selection is the terminal's pointer).
        app.browser.as_mut().unwrap().sel_item = None;
        app.http_move(1, false);
        assert_eq!(
            app.hover_want.map(|(t, _, _)| t),
            Some(Some(42)),
            "keyboard selection feeds the hover pipeline"
        );
    }

    #[test]
    fn hovering_a_link_clears_a_sticky_notice_so_the_preview_shows() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(2, 1, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let html = b"<body><p>plain <a href='/next'>next</a></p></body>";
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            80,
            0,
            &Default::default(),
        ));
        // A sticky message is up (the mpv-launch confirmation / a fetch error),
        // which the status bar pins over the selected-link preview.
        app.notice = true;
        let (x, y, _) = item_point(&app, |it| it.link.is_some());

        app.on_mouse_event(mouse(crossterm::event::MouseEventKind::Moved, x, y));

        assert!(
            !app.notice,
            "hovering a link releases the notice so the link preview shows"
        );
    }

    #[test]
    fn live_mouse_press_and_release_leave_the_click_to_the_page_actor() {
        // UI Events #handle-native-mouse-click: the page actor hit-tests the
        // press and release itself and dispatches the click they generate;
        // the terminal sends the native button transitions only.
        use crate::js::{PageCmd, PageHandle};
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(2, 1, 80, 10);
        let url = url::Url::parse("https://example.test/").unwrap();
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            b"<body><a href='x-trust-js:42:'>Check</a><p>Outside</p></body>",
            80,
            10,
            &Default::default(),
        ));
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        app.live_page = Some(PageHandle::from_test_sender(tx));
        let (x, y, _) = item_point(&app, |it| matches!(it.link, Some(Link::JsClick { .. })));
        let drain = |rx: &mut tokio::sync::mpsc::Receiver<PageCmd>| {
            let mut commands = Vec::new();
            while let Ok(command) = rx.try_recv() {
                if !matches!(command, PageCmd::Hover { .. }) {
                    commands.push(command);
                }
            }
            commands
        };
        app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        assert!(matches!(
            drain(&mut rx).as_slice(),
            [PageCmd::PointerButton {
                node: Some(42),
                pressed: true,
                ..
            }]
        ));
        app.on_mouse_event(mouse(MouseEventKind::Up(MouseButton::Left), x, y));
        assert!(matches!(
            drain(&mut rx).as_slice(),
            [PageCmd::PointerButton {
                node: Some(42),
                pressed: false,
                ..
            }]
        ));
        app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        drain(&mut rx);
        app.on_mouse_event(mouse(MouseEventKind::Up(MouseButton::Left), 79, 9));
        assert!(matches!(
            drain(&mut rx).as_slice(),
            [PageCmd::PointerButton { pressed: false, .. }]
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protocol_handler_terminal_link_cancellation_and_explicit_choice() {
        use crossterm::event::{Event, KeyCode, KeyEvent};
        let server = crate::http::referer_server::Server::start(|_| {
            (
                "text/html".into(),
                String::new(),
                b"<!doctype html><p>Received</p>".to_vec(),
            )
        })
        .await;
        let base = url::Url::parse(&server.base).unwrap();
        let handler = || {
            crate::protocol_handler::Handler::normalize(
                "web+term",
                "/open/%s",
                &base,
                &base.origin(),
                encoding_rs::UTF_8,
            )
            .unwrap()
        };
        handler().update(true);
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(3, 2, 80, 10);
        app.navigate_to(crate::http::parse(
            &base,
            "text/html",
            br#"<body><p><a href="web+term:abc">Open</a></p></body>"#,
            80,
            0,
            &Default::default(),
        ));
        let (x, y, _) = item_point(&app, |it| matches!(it.link, Some(Link::External(_))));
        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            x,
            y,
        ));
        assert!(
            app.prompt
                .as_ref()
                .is_some_and(crate::prompt::Prompt::is_protocol_handler)
        );
        assert_eq!(app.mode, super::Mode::Search);
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Esc)))
            .await;
        assert!(app.prompt.is_none());
        assert_eq!(server.referer("/open/web%2Bterm%3Aabc"), None);
        app.dispatch_open("web+term:abc", None);
        let label = app.prompt.as_ref().unwrap().label();
        assert!(label.contains(&server.base) && !label.contains("abc"));
        for c in label
            .split_once("Type ")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap()
            .chars()
        {
            app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Char(c))))
                .await;
        }
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
            .await;
        server.wait_for(&["/open/web%2Bterm%3Aabc"]).await;
        assert_eq!(server.referer("/open/web%2Bterm%3Aabc"), Some(None));
        handler().update(false);
        app.dispatch_open("web+term:9876", None);
        assert!(app.prompt.is_none() && app.conn.is_none());
        assert_eq!(app.status, "external link: web+term:9876");
    }

    #[test]
    fn http_mouse_left_click_activates_link() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(3, 2, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let html = b"<body><p><a href='mailto:x@y.z'>mail</a></p></body>";
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            80,
            0,
            &Default::default(),
        ));
        let (x, y, target) = item_point(&app, |it| matches!(it.link, Some(Link::External(_))));

        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            x,
            y,
        ));

        assert_eq!(app.browser.as_ref().unwrap().sel_item, Some(target));
        assert_eq!(app.status, "external link: mailto:x@y.z");
    }

    #[test]
    fn http_mouse_left_click_activates_empty_overlay_anchor_box() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(3, 2, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let html = br#"<body style="margin:0">
            <div style="position:relative;width:160px;height:32px">
              <a href="mailto:fish@example.com"
                 style="position:absolute;inset:0;z-index:1"></a>
              <span>Fish community</span>
            </div>
          </body>"#;
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            80,
            0,
            &Default::default(),
        ));
        let (row, surface) = {
            let g = app.browser.as_ref().unwrap();
            g.doc
                .rows
                .iter()
                .enumerate()
                .find_map(|(r, row)| row.hits.first().map(|hit| (r, hit.clone())))
                .expect("empty anchor hit surface")
        };
        let target = (row, surface.item);
        let x = app.last_content_area.x + surface.col + surface.width / 2;
        let y = app.last_content_area.y + row as u16 + surface.height / 2;

        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            x,
            y,
        ));

        assert_eq!(app.browser.as_ref().unwrap().sel_item, Some(target));
        assert_eq!(app.status, "external link: mailto:fish@example.com");
    }

    #[test]
    fn a_custom_players_video_surface_wins_over_its_js_play_overlay() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 20);
        app.last_content_area = ratatui::layout::Rect::new(2, 1, 80, 20);
        let url = url::Url::parse("https://example.com/watch").unwrap();
        let html = br#"<body style="margin:0">
            <div style="position:relative;width:320px;height:160px">
              <video style="position:absolute;inset:0;width:100%;height:100%"></video>
              <a href="x-trust-js:42:" style="position:absolute;inset:0;z-index:1">Play</a>
            </div>
          </body>"#;
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            80,
            0,
            &Default::default(),
        ));
        let (row, surface) = {
            let g = app.browser.as_ref().unwrap();
            g.doc
                .rows
                .iter()
                .enumerate()
                .flat_map(|(r, row)| row.hits.iter().map(move |hit| (r, hit)))
                .find(|(r, hit)| {
                    matches!(
                        g.doc.rows[*r].items[hit.item].link,
                        Some(crate::doc::Link::Media(_))
                    )
                })
                .map(|(r, hit)| (r, hit.clone()))
                .expect("video media hit surface")
        };
        let x = app.last_content_area.x + surface.col + surface.width / 2;
        let y = app.last_content_area.y + row as u16 + surface.height / 2;
        let hit = app.pointer_hit(x, y);
        let target = hit.item.expect("interactive player surface");
        let item = &app.browser.as_ref().unwrap().doc.rows[target.0].items[target.1];
        assert!(matches!(
            &item.link,
            Some(crate::doc::Link::Media(url)) if url.as_str() == "https://example.com/watch"
        ));
        assert_eq!(hit.hover, None, "the inline play script is not dispatched");
    }

    #[test]
    fn media_control_paints_and_hits_above_authored_fixed_layers() {
        let mut app = app_browsing(
            "text/html",
            r#"<body style="margin:0">
          <div style="position:relative;width:320px;height:160px">
            <video src=clip.mp4 style="position:absolute;inset:0;width:100%;height:100%"></video>
            <div style="position:absolute;inset:0;background:black">Poster</div>
          </div><a href=/page style="position:fixed;inset:0;z-index:100;background:black">Covered</a>"#,
        );
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(82, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let g = app.browser.as_ref().unwrap();
        let (r, item) = g
            .doc
            .rows
            .iter()
            .enumerate()
            .find_map(|(r, row)| {
                row.items
                    .iter()
                    .find(|item| item.kind == crate::layout2::ItemKind::MediaControl)
                    .map(|item| (r, item))
            })
            .unwrap();
        let x = app.last_content_area.x + item.col;
        let y = app.last_content_area.y + r as u16;
        assert_eq!(terminal.backend().buffer()[(x, y)].symbol(), "▶");
        let hit = app.pointer_hit(x, y);
        let (r, i) = hit.item.expect("native button above page fixed link");
        assert!(
            matches!(&g.doc.rows[r].items[i].link, Some(crate::doc::Link::Media(url)) if url.path() == "/clip.mp4")
        );
        assert_eq!(hit.hover, None);
        let node = g.doc.rows[r].items[i].node;
        let hidden_anchor = g.doc.rows[r]
            .items
            .iter()
            .position(|item| item.node == node && item.kind == crate::layout2::ItemKind::HitRegion)
            .unwrap();
        app.browser.as_mut().unwrap().sel_item = Some((r, hidden_anchor));
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(
            terminal.backend().buffer()[(x, y)]
                .modifier
                .contains(ratatui::style::Modifier::REVERSED),
            "keyboard selection of the media anchor highlights its native button"
        );
    }

    /// An app showing a page with a fixed-height (96px ≈ 6 rows)
    /// `overflow-y:auto` scroll region holding 40 link rows, followed by a tall
    /// footer (so the document itself is ALSO scrollable — for chain tests). The
    /// content area starts at row 1 (row 0 is the title chrome).
    fn region_app() -> super::App {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(0, 1, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let mut links = String::new();
        for i in 0..40 {
            links.push_str(&format!("<div><a href='/L{i:02}'>L{i:02}</a></div>"));
        }
        let foot: String = (0..20).map(|i| format!("<p>F{i:02}</p>")).collect();
        let html = format!(
            "<html><body><div id='s' style='height:96px;overflow-y:auto'>{links}</div>{foot}</body></html>"
        );
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html.as_bytes(),
            80,
            10,
            &Default::default(),
        ));
        app
    }

    /// The absolute screen `(col, row)` of the first link in the region's
    /// current top visible row (the same placement the renderer draws).
    fn region_top_link_point(app: &super::App) -> (u16, u16) {
        let g = app.browser.as_ref().unwrap();
        let rg = &g.doc.regions[0];
        let row = crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, rg.start_row);
        let start = crate::layout2::visual_columns(&row, &g.doc.carousels, rg.start_row)
            .into_iter()
            .find(|&(i, ..)| row.items[i].is_interactive())
            .map(|(_, c, ..)| c)
            .expect("a link in the region top row");
        (
            app.last_content_area.x + start,
            app.last_content_area.y + (rg.start_row - g.scroll) as u16,
        )
    }

    #[test]
    fn wheel_over_a_region_scrolls_it_not_the_document() {
        let mut app = region_app();
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.doc.regions.len(), 1, "the overflow box is a region");
        assert_eq!(g.scroll, 0);
        assert_eq!(g.doc.regions[0].voffset, 0);
        let start_row = g.doc.regions[0].start_row;
        let rg_row = app.last_content_area.y + start_row as u16 + 1;
        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::ScrollDown,
            3,
            rg_row,
        ));
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.doc.regions[0].voffset, 3, "the wheel scrolled the region");
        assert_eq!(g.scroll, 0, "the document did NOT scroll");
        app.on_mouse_event(mouse(crossterm::event::MouseEventKind::ScrollUp, 3, rg_row));
        assert_eq!(
            app.browser.as_ref().unwrap().doc.regions[0].voffset,
            0,
            "and back up"
        );
    }

    #[test]
    fn a_region_at_its_bottom_traps_the_wheel_does_not_scroll_the_page() {
        // Her call: a wheel with the cursor inside a region scrolls ONLY the
        // region — even at its boundary it never leaks to the page (NOT the
        // chaining `auto`; this is `overscroll-behavior: contain`).
        let mut app = region_app();
        let (start_row, max) = {
            let g = app.browser.as_mut().unwrap();
            let max = g.doc.regions[0].max_voffset();
            assert!(max > 0, "the region overflows");
            g.doc.regions[0].voffset = max; // pin to the bottom
            (g.doc.regions[0].start_row, max)
        };
        let rg_row = app.last_content_area.y + start_row as u16 + 1;
        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::ScrollDown,
            3,
            rg_row,
        ));
        let g = app.browser.as_ref().unwrap();
        assert_eq!(
            g.doc.regions[0].voffset, max,
            "the region stayed at its bottom"
        );
        assert_eq!(
            g.scroll, 0,
            "the page did NOT scroll — the wheel was trapped"
        );
    }

    #[test]
    fn a_link_inside_a_region_is_hoverable_and_resolves() {
        let mut app = region_app();
        let (x, y) = region_top_link_point(&app);
        app.on_mouse_event(mouse(crossterm::event::MouseEventKind::Moved, x, y));
        assert!(
            app.browser.as_ref().unwrap().sel_item.is_some(),
            "hover selected the region's content"
        );
        assert_eq!(
            app.selected_link(),
            Some(crate::doc::Link::Http(
                url::Url::parse("https://example.com/L00").unwrap()
            )),
            "the selected link resolves through the region buffer"
        );
    }

    #[test]
    fn pgup_pgdn_scroll_the_hovered_region() {
        let mut app = region_app();
        let start_row = app.browser.as_ref().unwrap().doc.regions[0].start_row;
        app.last_mouse = Some((3, app.last_content_area.y + start_row as u16 + 1));
        // PgDn pages the hovered region (height 6 → a 5-row step).
        assert!(
            app.region_page_scroll(1),
            "the hovered region consumed PgDn"
        );
        assert_eq!(app.browser.as_ref().unwrap().doc.regions[0].voffset, 5);
        assert!(app.region_page_scroll(-1), "PgUp pages it back");
        assert_eq!(app.browser.as_ref().unwrap().doc.regions[0].voffset, 0);
        // At the top, PgUp is still TRAPPED (consumed) — it must not page the
        // document while the cursor is inside the region — but the offset stays.
        assert!(
            app.region_page_scroll(-1),
            "the key stays trapped in the region at its boundary"
        );
        assert_eq!(app.browser.as_ref().unwrap().doc.regions[0].voffset, 0);
        // With nothing under the cursor it falls through to the document.
        app.last_mouse = Some((3, app.last_content_area.y + 200));
        assert!(!app.region_page_scroll(1));
    }

    #[test]
    fn region_scroll_offset_persists_across_relayout() {
        let mut app = region_app();
        app.browser.as_mut().unwrap().doc.regions[0].voffset = 5;
        // A relayout (image decode / resize) re-parses from raw — the region's
        // scroll position is carried over by node id.
        app.relayout_browser();
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.doc.regions.len(), 1);
        assert_eq!(
            g.doc.regions[0].voffset, 5,
            "the region kept its scroll position across the re-layout"
        );
    }

    /// A region app whose scroll container carries the live serializer's
    /// `data-trust-node` (so the app can correlate it with the resident actor),
    /// and optionally a baked CSS-pixel `data-trust-scroll-top` signal. This
    /// helper accepts rows for concise terminal expectations, then performs the
    /// same 16px-per-row frontend mapping as the live page path.
    fn region_app_with_node(scroll_top_rows: Option<u32>) -> super::App {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(0, 1, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let mut links = String::new();
        for i in 0..40 {
            links.push_str(&format!("<div><a href='/L{i:02}'>L{i:02}</a></div>"));
        }
        let sig = scroll_top_rows
            .map(|row| format!(" data-trust-scroll-top='{}'", row * 16))
            .unwrap_or_default();
        let html = format!(
            "<html><body><div id='s' data-trust-node='99'{sig} style='height:96px;overflow-y:auto'>{links}</div></body></html>"
        );
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html.as_bytes(),
            80,
            10,
            &Default::default(),
        ));
        app
    }

    #[test]
    fn a_baked_scroll_top_signal_seeds_the_region_voffset() {
        // The page set `element.scrollTop`; the live serializer baked CSS px +
        // the actor node id, and the terminal adapter opens the region at the
        // corresponding row (CSSOM View — obey the page, no heuristic).
        let app = region_app_with_node(Some(7));
        let rg = &app.browser.as_ref().unwrap().doc.regions[0];
        assert_eq!(
            rg.voffset, 7,
            "the region opened at the page's signalled scrollTop"
        );
        assert_eq!(rg.live_node, Some(99), "the actor node id round-tripped");
        assert!(rg.voffset_from_page, "the offset came from the page signal");
    }

    #[test]
    fn a_baked_scroll_top_signal_clamps_to_the_content() {
        // A signal past the bottom (e.g. `scrollTop = scrollHeight` before the
        // app re-measured) clamps to `scrollHeight − clientHeight` = the bottom.
        let app = region_app_with_node(Some(9999));
        let rg = &app.browser.as_ref().unwrap().doc.regions[0];
        assert_eq!(rg.voffset, rg.max_voffset(), "clamped to the bottom");
    }

    #[test]
    fn carry_region_offsets_respects_the_page_signal_only_on_a_live_render() {
        use crate::layout2::Region;
        let mk = |voffset: usize, from_page: bool| Region {
            node: 5,
            start_row: 0,
            left: 0,
            width: 10,
            height: 4,
            buffer: vec![crate::layout2::Row::default(); 20], // max_voffset = 16
            voffset,
            live_node: Some(99),
            voffset_from_page: from_page,
            principal: false,
            carousels: Vec::new(),
            regions: Vec::new(),
            image_urls: Vec::new(),
        };
        let old = [(5usize, 9usize)];
        // Live render + the page dictated the offset → keep the fresh signal (3).
        let mut regions = [mk(3, true)];
        super::App::carry_region_offsets(&old, &mut regions, true);
        assert_eq!(regions[0].voffset, 3, "the page's signal is kept");
        // Live render, no page signal → restore the user's wheel offset (9).
        let mut regions = [mk(3, false)];
        super::App::carry_region_offsets(&old, &mut regions, true);
        assert_eq!(
            regions[0].voffset, 9,
            "un-signalled region restores the wheel offset"
        );
        // A resize (same HTML, stale signal) → the on-screen offset always wins.
        let mut regions = [mk(3, true)];
        super::App::carry_region_offsets(&old, &mut regions, false);
        assert_eq!(
            regions[0].voffset, 9,
            "resize preserves the on-screen position"
        );
        // The PRINCIPAL region is exempt from the signal override — the reader
        // scrolls it as "the page", so a live re-render restores the user's
        // offset (9) even though the page baked a fresh signal (the "kicked back
        // up" fix). Same lock `g.scroll` has.
        let mut principal = mk(3, true);
        principal.principal = true;
        let mut regions = [principal];
        super::App::carry_region_offsets(&old, &mut regions, true);
        assert_eq!(
            regions[0].voffset, 9,
            "the principal region ignores the page signal and stays where the reader put it"
        );
    }

    #[test]
    fn the_principal_region_is_scrolled_as_the_page() {
        // A locked-viewport app shell (Twitch) keeps its whole content in a
        // principal region, not in `rows`. The page-level scroll gestures drive
        // THAT region, and the document itself never moves.
        let mut app = region_app();
        assert_eq!(app.browser.as_ref().unwrap().doc.regions.len(), 1);
        // No principal region yet ⇒ the gesture isn't consumed (document scroll).
        assert!(
            !app.scroll_principal_region(3),
            "no principal region → the page-level gesture falls through to the document"
        );
        // Promote the region to the page's principal scroller.
        app.browser.as_mut().unwrap().doc.regions[0].principal = true;
        // A page key (PgDn/Home/End all route through http_scroll) pages it, and
        // the gesture is consumed — the document rows hold no scroll content.
        app.http_scroll(4);
        {
            let g = app.browser.as_ref().unwrap();
            assert_eq!(
                g.doc.regions[0].voffset, 4,
                "the key scrolled the principal region"
            );
            assert_eq!(g.scroll, 0, "the document stayed put");
            // The reader drove it ⇒ marked user-owned so a live re-render keeps it.
            assert!(
                !g.doc.regions[0].voffset_from_page,
                "a user scroll of the principal region is not a page signal"
            );
        }
        // End (a huge delta) clamps to the bottom, still on the region.
        app.http_scroll(i64::MAX / 2);
        let g = app.browser.as_ref().unwrap();
        assert_eq!(
            g.doc.regions[0].voffset,
            g.doc.regions[0].max_voffset(),
            "End clamps the principal region to its bottom"
        );
        assert_eq!(g.scroll, 0, "the document never moved");
    }

    #[test]
    fn a_wheel_off_the_principal_region_still_scrolls_it_as_the_page() {
        // A wheel over the chrome around the principal region (not over any
        // region band) scrolls the principal region — it IS "the page".
        let mut app = region_app();
        app.browser.as_mut().unwrap().doc.regions[0].principal = true;
        let (band_row, below) = {
            let g = app.browser.as_ref().unwrap();
            let rg = &g.doc.regions[0];
            let below = app.last_content_area.y + (rg.start_row + rg.height as usize + 1) as u16;
            (app.last_content_area.y + rg.start_row as u16, below)
        };
        // A wheel BELOW the region band (off it) drives the principal region.
        app.browser_wheel(2, 3, below);
        assert_eq!(
            app.browser.as_ref().unwrap().doc.regions[0].voffset,
            2,
            "an off-region wheel scrolls the principal region"
        );
        assert_eq!(app.browser.as_ref().unwrap().scroll, 0, "not the document");
        // A wheel INSIDE the band scrolls the same region directly (unchanged).
        app.browser_wheel(1, 3, band_row);
        assert_eq!(app.browser.as_ref().unwrap().doc.regions[0].voffset, 3);
    }

    #[test]
    fn a_user_wheel_writes_the_scroll_back_to_the_live_page() {
        // The region→page write-back (CSSOM View): a wheel over a live region
        // sends its new scrollTop back so a conditional pin learns we scrolled.
        let mut app = region_app_with_node(None);
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        let start_row = app.browser.as_ref().unwrap().doc.regions[0].start_row;
        let rg_row = app.last_content_area.y + start_row as u16 + 1;
        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::ScrollDown,
            3,
            rg_row,
        ));
        assert_eq!(app.browser.as_ref().unwrap().doc.regions[0].voffset, 3);
        match rx.try_recv().expect("a SetScroll write-back") {
            crate::js::PageCmd::SetScroll { node, top, .. } => {
                assert_eq!(node, 99);
                let cell_h = f64::from(app.picker.font_size().height);
                assert_eq!(top, 3.0 * cell_h, "scrollTop in px = voffset × cell height");
            }
            other => panic!("expected SetScroll, got {other:?}"),
        }
    }

    #[test]
    fn sync_picker_state_reports_the_open_drop_down_box() {
        // HTML #selector-open: the page actor learns which select's
        // drop-down box the terminal shows, once per change.
        let mut app = super::App::new(None, 23);
        let url = url::Url::parse("https://example.com/").unwrap();
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            b"<html><body><form><select name=s data-trust-node='42'><option>a</option>\
              <option>b</option></select></form></body></html>",
            80,
            10,
            &Default::default(),
        ));
        assert_eq!(
            app.browser.as_ref().unwrap().doc.forms[0].fields[0].live_node,
            Some(42)
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        app.select_menu = Some(super::SelectMenu {
            form: 0,
            field: 0,
            options: vec![(String::from("a"), String::from("a"))],
            highlight: 0,
            scroll: 0,
            anchor_row: 0,
            anchor_col: 0,
        });
        app.sync_picker_state();
        match rx.try_recv() {
            Ok(crate::js::PageCmd::PickerOpen {
                node: 42,
                open: true,
            }) => {}
            other => panic!("expected the drop-down box to open, got {other:?}"),
        }
        app.sync_picker_state();
        assert!(rx.try_recv().is_err(), "unchanged state is not re-sent");
        app.select_menu = None;
        app.sync_picker_state();
        match rx.try_recv() {
            Ok(crate::js::PageCmd::PickerOpen {
                node: 42,
                open: false,
            }) => {}
            other => panic!("expected the drop-down box to close, got {other:?}"),
        }
    }

    #[test]
    fn sync_region_state_pushes_geometry_then_dedups() {
        let mut app = region_app_with_node(None);
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        app.sync_region_state();
        match rx.try_recv().expect("a RegionGeom push") {
            crate::js::PageCmd::RegionGeom { items } => {
                let (node, ch, _cw) = items[0];
                assert_eq!(node, 99);
                let cell_h = f64::from(app.picker.font_size().height);
                assert_eq!(ch, 6.0 * cell_h, "clientHeight = the 6-row viewport");
            }
            other => panic!("expected RegionGeom, got {other:?}"),
        }
        // Unchanged geometry isn't re-sent.
        app.sync_region_state();
        assert!(rx.try_recv().is_err(), "geometry deduped when unchanged");
    }

    #[test]
    fn apply_region_scroll_windows_the_region_from_the_page_signal() {
        let mut app = region_app_with_node(None);
        let cell_h = f64::from(app.picker.font_size().height);
        app.apply_inner_scroll(99, 5.0 * cell_h, 0.0);
        let rg = &app.browser.as_ref().unwrap().doc.regions[0];
        assert_eq!(rg.voffset, 5);
        assert!(rg.voffset_from_page);
        // A pin past the bottom clamps (CSSOM View).
        app.apply_inner_scroll(99, 9999.0 * cell_h, 0.0);
        let rg = &app.browser.as_ref().unwrap().doc.regions[0];
        assert_eq!(rg.voffset, rg.max_voffset(), "clamped to the bottom");
    }

    #[test]
    fn apply_inner_scroll_moves_a_live_horizontal_carousel() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let html = r#"<body style="margin:0"><div data-trust-node="77" style="display:flex;overflow-x:auto;width:80px"><div style="flex:0 0 80px">one</div><div style="flex:0 0 80px">two</div><div style="flex:0 0 80px">three</div></div></body>"#;
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html.as_bytes(),
            80,
            10,
            &Default::default(),
        ));
        let cell_w = f64::from(app.picker.font_size().width);
        app.apply_inner_scroll(77, 0.0, 10.0 * cell_w);
        let carousel = &app.browser.as_ref().unwrap().doc.carousels[0];
        assert_eq!(carousel.live_node, Some(77));
        assert_eq!(carousel.offset, 10, "CSS scrollLeft quantizes to cells");
    }

    #[test]
    fn a_region_patch_swaps_only_the_buffer_leaving_doc_rows_untouched() {
        // incremental-layout contract Tier 1: a patch re-lays ONLY the region's
        // buffer; the document rows (the fixed band + everything outside) are
        // untouched, so nothing on the page moves.
        let mut app = region_app_with_node(None);
        let (rows_before, buf_before, region_w) = {
            let g = app.browser.as_ref().unwrap();
            let rg = &g.doc.regions[0];
            assert_eq!(rg.live_node, Some(99), "the region carries its actor node");
            (g.doc.rows.len(), rg.buffer.len(), rg.width)
        };
        // A patch replacing the region's 40 links with 2 new ones.
        let frag = r#"<div data-trust-frag=""><div data-trust-node="99" style="height:96px;overflow-y:auto"><div><a href="/N00">N00</a></div><div><a href="/N01">N01</a></div></div></div>"#;
        let patch = crate::js::SubtreePatch {
            node: 99,
            html: frag.to_string(),
            tier: crate::js::BoundaryTier::Size,
        };
        assert!(app.patch_live_doc(&patch), "the region patch applies");
        let g = app.browser.as_ref().unwrap();
        // The document row COUNT is unchanged — the band is invariant.
        assert_eq!(g.doc.rows.len(), rows_before, "doc rows untouched");
        let rg = &g.doc.regions[0];
        assert_eq!(rg.width, region_w, "band width unchanged");
        assert_ne!(rg.buffer.len(), buf_before, "the buffer was replaced");
        assert!(
            rg.buffer
                .iter()
                .flat_map(|r| &r.items)
                .any(|it| it.text.contains("N00")),
            "the patched content is in the new buffer"
        );
        assert!(
            !rg.buffer
                .iter()
                .flat_map(|r| &r.items)
                .any(|it| it.text.contains("L00")),
            "the old content is gone"
        );
        // A patch for a node that ISN'T a live region or cached boundary asks for
        // a resync (false).
        let bogus = crate::js::SubtreePatch {
            node: 12345,
            html: frag.to_string(),
            tier: crate::js::BoundaryTier::Size,
        };
        assert!(
            !app.patch_live_doc(&bogus),
            "an uncached boundary can't be patched"
        );
    }

    #[test]
    fn an_inline_boundary_patch_splices_like_a_full_relayout() {
        // incremental-layout contract §9/§14 (the splice-level differential): a
        // grown inline IFC boundary patched into Doc.rows is byte-for-byte the
        // same as a FULL re-layout of the mutated page — the patched box's rows
        // replace the old ones, and content OUTSIDE (HEADER above, FOOTER below)
        // is identity-shifted, never re-laid.
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let page = |lines: usize| -> String {
            let mut s = String::from(
                r#"<html><body><p>HEADER</p><div data-trust-node="42" style="display:flow-root">"#,
            );
            for i in 0..lines {
                s.push_str(&format!("<div>line{i}</div>"));
            }
            s.push_str("</div><p>FOOTER</p></body></html>");
            s
        };
        // Initial render (3 lines) captures Doc.boundaries[42].
        app.navigate_to(parse_for_app(
            &app,
            &url,
            "text/html",
            page(3).as_bytes(),
            80,
            10,
            &Default::default(),
        ));
        assert!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .boundaries
                .iter()
                .any(|b| b.node == 42),
            "the flow-root boundary was captured at load"
        );
        let rows_before = app.browser.as_ref().unwrap().doc.rows.len();
        // Patch: the boundary grew to 5 lines (Tier 2 — height changed).
        let frag = r#"<div data-trust-frag=""><div data-trust-node="42" style="display:flow-root"><div>line0</div><div>line1</div><div>line2</div><div>line3</div><div>line4</div></div></div>"#;
        let patch = crate::js::SubtreePatch {
            node: 42,
            html: frag.to_string(),
            tier: crate::js::BoundaryTier::WidthStable,
        };
        assert!(
            app.patch_live_doc(&patch),
            "the inline boundary patch applies"
        );
        // The mutated page laid the full way is the oracle.
        let full = parse_for_app(
            &app,
            &url,
            "text/html",
            page(5).as_bytes(),
            80,
            10,
            &Default::default(),
        );
        let got = &app.browser.as_ref().unwrap().doc;
        assert_eq!(
            got.rows.len(),
            full.rows.len(),
            "row count matches a full relayout (Tier-2 shift added 2 rows)"
        );
        assert_eq!(got.rows.len(), rows_before + 2, "two lines were added");
        for (i, (g, f)) in got.rows.iter().zip(full.rows.iter()).enumerate() {
            assert_eq!(
                crate::layout2::render_row(g),
                crate::layout2::render_row(f),
                "spliced row {i} matches the full relayout"
            );
        }
        // The cached boundary box was repositioned to its new span.
        let b = got.boundaries.iter().find(|b| b.node == 42).unwrap();
        assert_eq!(b.row_range.len(), 5, "the boundary now spans 5 rows");
    }

    #[test]
    fn an_inline_boundary_tier1_patch_leaves_outside_rows_identical() {
        // incremental-layout contract §14 Tier 1: a content change that keeps the
        // box's HEIGHT splices in place — every row OUTSIDE the boundary is
        // byte-identical (nothing shifts).
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let html = r#"<html><body><p>HEADER</p><div data-trust-node="42" style="display:flow-root"><div>old0</div><div>old1</div></div><p>FOOTER</p></body></html>"#;
        app.navigate_to(parse_for_app(
            &app,
            &url,
            "text/html",
            html.as_bytes(),
            80,
            10,
            &Default::default(),
        ));
        let before: Vec<String> = app
            .browser
            .as_ref()
            .unwrap()
            .doc
            .rows
            .iter()
            .map(crate::layout2::render_row)
            .collect();
        let footer_row = before
            .iter()
            .position(|r| r.contains("FOOTER"))
            .expect("footer present");
        // Same line COUNT, different text → Tier 1 (delta 0), no shift.
        let frag = r#"<div data-trust-frag=""><div data-trust-node="42" style="display:flow-root"><div>new0</div><div>new1</div></div></div>"#;
        let patch = crate::js::SubtreePatch {
            node: 42,
            html: frag.to_string(),
            tier: crate::js::BoundaryTier::WidthStable,
        };
        assert!(app.patch_live_doc(&patch), "the Tier-1 patch applies");
        let after: Vec<String> = app
            .browser
            .as_ref()
            .unwrap()
            .doc
            .rows
            .iter()
            .map(crate::layout2::render_row)
            .collect();
        assert_eq!(after.len(), before.len(), "row count unchanged (delta 0)");
        assert_eq!(
            after[footer_row], before[footer_row],
            "FOOTER row is byte-identical (nothing outside moved)"
        );
        assert_eq!(after[0], before[0], "HEADER row is byte-identical");
        assert!(
            after.iter().any(|r| r.contains("new0")),
            "the new content was spliced in"
        );
        assert!(
            !after.iter().any(|r| r.contains("old0")),
            "the old content is gone"
        );
    }

    #[test]
    fn live_flex_item_growth_and_shrink_match_full_layout() {
        // CSS Flexbox #layout-algorithm (81c27f686901): implementation choices
        // must preserve the specified layout result. Exercise the production
        // typed-update path, not the retired, test-only HTML subtree splicer.
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let contents =
            |rows: usize| -> String { (0..rows).map(|i| format!("<div>row{i}</div>")).collect() };
        let page = |rows: usize| -> String {
            format!(
                r#"<html><body><p>HEADER</p><div style="display:flex;flex-direction:column"><div>before</div><div id="changing">{}</div><div>after</div></div><p>FOOTER</p></body></html>"#,
                contents(rows)
            )
        };
        let images = crate::layout2::ImageSizes::new();
        app.navigate_to(parse_for_app(
            &app,
            &url,
            "text/html",
            page(2).as_bytes(),
            80,
            10,
            &images,
        ));
        let font = app.picker.font_size();
        let viewport = crate::layout2::Viewport::new(
            80.0 * f32::from(font.width.max(1)),
            10.0 * f32::from(font.height.max(1)),
        );
        // Lay out as the terminal page actor does: in the cell font.
        let _cells = crate::text::cell_metrics_scope(crate::http::terminal_cell_metrics((
            font.width,
            font.height,
        )));
        let mut dom = crate::dom::Dom::parse_document(&page(2));
        dom.set_render_clickables(Default::default(), true);
        let changing = dom.get_by_id("changing").unwrap();
        for rows in [4, 1, 5, 2] {
            let children = dom.parse_fragment_into("div", &contents(rows));
            dom.replace_all_children(changing, children);
            let rendered = crate::http::render_arena(&dom, &url, viewport, 1.0, None, &images);
            app.replace_live_rendered(rendered);
            let got: Vec<_> = app
                .browser
                .as_ref()
                .unwrap()
                .doc
                .rows
                .iter()
                .map(crate::layout2::render_row)
                .collect();
            let fresh = parse_for_app(
                &app,
                &url,
                "text/html",
                page(rows).as_bytes(),
                80,
                10,
                &images,
            );
            let expected: Vec<_> = fresh.rows.iter().map(crate::layout2::render_row).collect();
            assert_eq!(
                got, expected,
                "live flex item with {rows} children matches a fresh document"
            );
            for child in 0..5 {
                assert_eq!(
                    got.iter().any(|row| row.contains(&format!("row{child}"))),
                    child < rows,
                    "live update must insert and remove the changed item's content"
                );
            }
        }
    }

    /// A list-boundary fixture spanning far past the viewport: HEADER, an IFC
    /// boundary (node 42) of `n` one-row link items, then FOOTER.
    fn infinite_list_app(n: usize) -> (super::App, url::Url) {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let mut s = String::from(
            r#"<html><body><p>HEADER</p><div data-trust-node="42" style="display:flow-root">"#,
        );
        for i in 0..n {
            s.push_str(&format!(r#"<div><a href="/v/{i}">item{i}</a></div>"#));
        }
        s.push_str("</div><p>FOOTER</p></body></html>");
        app.navigate_to(parse_for_app(
            &app,
            &url,
            "text/html",
            s.as_bytes(),
            80,
            10,
            &Default::default(),
        ));
        (app, url)
    }

    fn list_patch(n: usize) -> crate::js::SubtreePatch {
        let mut frag = String::from(
            r#"<div data-trust-frag=""><div data-trust-node="42" style="display:flow-root">"#,
        );
        for i in 0..n {
            frag.push_str(&format!(r#"<div><a href="/v/{i}">item{i}</a></div>"#));
        }
        frag.push_str("</div></div>");
        crate::js::SubtreePatch {
            node: 42,
            html: frag,
            tier: crate::js::BoundaryTier::WidthStable,
        }
    }

    #[test]
    fn infinite_scroll_append_below_does_not_drag_the_viewport() {
        // THE suck-down regression (tilvids/peertube, archive grids): an
        // infinite-scroll list is an IFC boundary that STARTS above the viewport
        // and EXTENDS below it. Appending a batch at its BOTTOM must leave the
        // reader's viewport exactly where it is. The old anchor heuristic shifted
        // `scroll` by the boundary's WHOLE growth whenever it merely started above
        // the viewport — pinning the reader to the new bottom every load, which
        // re-fired the at-bottom infinite-scroll anchor into a runaway "suck
        // down". CSS Scroll Anchoring keys on the CONTENT the reader sees, and an
        // append below it doesn't move that content.
        let (mut app, _url) = infinite_list_app(40);
        let b = app
            .browser
            .as_ref()
            .unwrap()
            .doc
            .boundaries
            .iter()
            .find(|b| b.node == 42)
            .cloned()
            .expect("the list boundary was captured at load");
        // Park the viewport wholly inside the list (top inside the boundary).
        let scroll = b.row_range.start + 18;
        assert!(
            scroll > b.row_range.start && scroll + 10 < b.row_range.end,
            "the 10-row viewport sits wholly inside the list ({:?})",
            b.row_range
        );
        app.browser.as_mut().unwrap().scroll = scroll;
        app.scroll_intent = scroll;
        let top_before =
            crate::layout2::render_row(&app.browser.as_ref().unwrap().doc.rows[scroll]);
        // The list appends a batch at the bottom (40 → 60).
        assert!(
            app.patch_live_doc(&list_patch(60)),
            "the append patch applies"
        );
        assert_eq!(
            app.browser.as_ref().unwrap().scroll,
            scroll,
            "the viewport did NOT drift when content appended below it"
        );
        assert_eq!(
            app.scroll_intent, scroll,
            "the scroll intent held too (no runaway re-anchor to the new bottom)"
        );
        assert_eq!(
            crate::layout2::render_row(&app.browser.as_ref().unwrap().doc.rows[scroll]),
            top_before,
            "the reader still sees the same item at the viewport top"
        );
    }

    #[test]
    fn content_growth_above_the_viewport_shifts_scroll_to_keep_it_pinned() {
        // The complement (the legitimate scroll-anchoring case the old heuristic
        // existed for, preserved): when a boundary ENTIRELY ABOVE the viewport
        // grows, the content below it (what the reader sees) moves down, so
        // `scroll` shifts by the same amount to keep it visually fixed.
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let page = |n: usize| -> String {
            let mut s =
                String::from(r#"<html><body><div data-trust-node="42" style="display:flow-root">"#);
            for i in 0..n {
                s.push_str(&format!("<div>top{i}</div>"));
            }
            s.push_str("</div>");
            for i in 0..40 {
                s.push_str(&format!("<div>filler{i}</div>"));
            }
            s.push_str("</body></html>");
            s
        };
        app.navigate_to(parse_for_app(
            &app,
            &url,
            "text/html",
            page(3).as_bytes(),
            80,
            10,
            &Default::default(),
        ));
        let b = app
            .browser
            .as_ref()
            .unwrap()
            .doc
            .boundaries
            .iter()
            .find(|b| b.node == 42)
            .cloned()
            .expect("the top boundary was captured");
        // Park the viewport in the filler, wholly BELOW the boundary.
        let scroll = b.row_range.end + 8;
        app.browser.as_mut().unwrap().scroll = scroll;
        app.scroll_intent = scroll;
        let top_before =
            crate::layout2::render_row(&app.browser.as_ref().unwrap().doc.rows[scroll]);
        // The top boundary grows 3 → 6 (three rows inserted above the viewport).
        let mut frag = String::from(
            r#"<div data-trust-frag=""><div data-trust-node="42" style="display:flow-root">"#,
        );
        for i in 0..6 {
            frag.push_str(&format!("<div>top{i}</div>"));
        }
        frag.push_str("</div></div>");
        let patch = crate::js::SubtreePatch {
            node: 42,
            html: frag,
            tier: crate::js::BoundaryTier::WidthStable,
        };
        assert!(app.patch_live_doc(&patch), "the growth patch applies");
        let new_scroll = app.browser.as_ref().unwrap().scroll;
        assert_eq!(
            new_scroll,
            scroll + 3,
            "scroll shifted down by the growth so the reader's content stays put"
        );
        assert_eq!(
            crate::layout2::render_row(&app.browser.as_ref().unwrap().doc.rows[new_scroll]),
            top_before,
            "the same filler line is still at the viewport top"
        );
    }

    #[tokio::test]
    async fn a_full_rerender_pins_the_viewport_to_what_the_reader_sees() {
        // CSS Scroll Anchoring through the FULL-replace path (the archive.org
        // "bounce up at the end" family): a live re-render that inserts content
        // ABOVE the viewport keeps the content the reader sees visually fixed (it
        // does NOT keep the raw scroll number, which would shove the page up under
        // them). Same mechanism re-pins the viewport-top item across a transient
        // shrink/regrow instead of bouncing it.
        let url = url::Url::parse("https://example.com/").unwrap();
        let body = |extra: usize| -> String {
            let mut s = String::from("<body>");
            for i in 0..extra {
                s.push_str(&format!(r#"<div><a href="/x/{i}">x{i}</a></div>"#));
            }
            for i in 0..40 {
                s.push_str(&format!(r#"<div><a href="/v/{i}">item{i}</a></div>"#));
            }
            s.push_str("</body>");
            s
        };
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.navigate_to(parse_for_app(
            &app,
            &url,
            "text/html",
            body(0).as_bytes(),
            80,
            10,
            &Default::default(),
        ));
        let scroll = 20usize;
        app.browser.as_mut().unwrap().scroll = scroll;
        app.scroll_intent = scroll;
        let top_before =
            crate::layout2::render_row(&app.browser.as_ref().unwrap().doc.rows[scroll]);
        // A re-render inserts 5 items above the viewport.
        app.replace_live_doc(body(5).into_bytes());
        let new_scroll = app.browser.as_ref().unwrap().scroll;
        assert_eq!(
            new_scroll,
            scroll + 5,
            "scroll shifted by the inserted-above count to keep the reader's content"
        );
        assert_eq!(
            crate::layout2::render_row(&app.browser.as_ref().unwrap().doc.rows[new_scroll]),
            top_before,
            "the same item is still at the viewport top after the re-render"
        );
    }

    #[tokio::test]
    async fn an_anchor_adjustment_moves_the_scroll_intent_with_it() {
        // CSS Scroll Anchoring: the anchoring adjustment IS the new scroll
        // position, so `scroll_intent` must move with it. The full-replace
        // path used to pin `scroll` but leave the intent stale; the NEXT
        // update's intent-restore (`patch_live_boundary`'s shift_by==0 arm,
        // or another render's lost-anchor fallback) then snapped the view
        // back — on a Mastodon feed the viewport oscillated between the
        // pinned and stale rows with no user input.
        let url = url::Url::parse("https://example.com/").unwrap();
        let body = |extra: usize| -> String {
            let mut s = String::from("<body>");
            for i in 0..extra {
                s.push_str(&format!(r#"<div><a href="/x/{i}">x{i}</a></div>"#));
            }
            for i in 0..40 {
                s.push_str(&format!(r#"<div><a href="/v/{i}">item{i}</a></div>"#));
            }
            s.push_str("</body>");
            s
        };
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.navigate_to(parse_for_app(
            &app,
            &url,
            "text/html",
            body(0).as_bytes(),
            80,
            10,
            &Default::default(),
        ));
        let scroll = 20usize;
        app.browser.as_mut().unwrap().scroll = scroll;
        app.scroll_intent = scroll;
        // A re-render inserts 5 items above the viewport: the pin shifts
        // scroll by 5, and the intent must ride along.
        app.replace_live_doc(body(5).into_bytes());
        assert_eq!(app.browser.as_ref().unwrap().scroll, scroll + 5);
        assert_eq!(
            app.scroll_intent,
            scroll + 5,
            "the intent moves with the anchoring adjustment"
        );
    }

    #[tokio::test]
    async fn an_image_decode_reflow_keeps_the_readers_content_pinned() {
        // CSS Scroll Anchoring through the image-decode reflow: a decoded
        // image ABOVE the viewport grows from its one-row alt line to its
        // real box; the content the reader sees must stay visually fixed
        // (`relayout_browser` used to keep the raw scroll number, shoving
        // the page down under them on every decode burst).
        let url = url::Url::parse("https://example.com/").unwrap();
        let mut body = String::from(r#"<body><img src="/big.png" alt="big">"#);
        for i in 0..40 {
            body.push_str(&format!(r#"<div><a href="/v/{i}">item{i}</a></div>"#));
        }
        body.push_str("</body>");
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.navigate_to(parse_for_app(
            &app,
            &url,
            "text/html",
            body.as_bytes(),
            80,
            10,
            &Default::default(),
        ));
        let scroll = 20usize;
        app.browser.as_mut().unwrap().scroll = scroll;
        app.scroll_intent = scroll;
        let top_before =
            crate::layout2::render_row(&app.browser.as_ref().unwrap().doc.rows[scroll]);
        // Intrinsic data is raw pixels. Choose a resource whose natural box is
        // 10×7 cells only at this terminal-adapter boundary.
        let font = app.picker.font_size();
        app.image_sizes.insert(
            String::from("https://example.com/big.png"),
            (u32::from(font.width) * 10, u32::from(font.height) * 7),
        );
        app.relayout_browser();
        let new_scroll = app.browser.as_ref().unwrap().scroll;
        assert_eq!(
            crate::layout2::render_row(&app.browser.as_ref().unwrap().doc.rows[new_scroll]),
            top_before,
            "the same item is still at the viewport top after the decode reflow"
        );
        assert!(
            new_scroll > scroll,
            "the pin shifted scroll down past the grown image"
        );
        assert_eq!(
            app.scroll_intent, new_scroll,
            "the intent moves with the adjustment"
        );
    }

    #[tokio::test]
    async fn the_scroll_anchor_picks_the_nearest_duplicate_link_not_the_first() {
        // archive.org's "snaps up a section, never reaches the bottom" bug: it
        // lists the same collection in a featured row AND the main grid, so the
        // viewport-top tile's link is NOT unique. The scroll anchor must re-find
        // the occurrence CLOSEST to where the reader was; taking the FIRST
        // (higher) copy yanked the whole page up to an unrelated tile every
        // re-render, so the reader could never reach the bottom (and the
        // infinite-scroll sentinel there never fired).
        let url = url::Url::parse("https://example.com/").unwrap();
        let body = || {
            let mut s = String::from("<body>");
            // an earlier copy of the duplicated link (a "featured" row)
            s.push_str(r#"<div><a href="/dup">dup-featured</a></div>"#);
            for i in 1..25 {
                s.push_str(&format!(r#"<div><a href="/b{i}">b{i}</a></div>"#));
            }
            // the same link again, deep in the doc (the main grid) — row 25
            s.push_str(r#"<div><a href="/dup">dup-grid</a></div>"#);
            for i in 26..60 {
                s.push_str(&format!(r#"<div><a href="/b{i}">b{i}</a></div>"#));
            }
            s.push_str("</body>");
            s
        };
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.navigate_to(parse_for_app(
            &app,
            &url,
            "text/html",
            body().as_bytes(),
            80,
            10,
            &Default::default(),
        ));
        // The viewport top sits on the SECOND `/dup` (the deep grid copy). Find
        // its row rather than hard-coding it — the exact index is the engine's
        // row math, not what this test is about.
        let scroll = app
            .browser
            .as_ref()
            .unwrap()
            .doc
            .rows
            .iter()
            .position(|r| r.items.first().is_some_and(|it| it.text == "dup-grid"))
            .expect("fixture: the grid copy of the duplicated link is laid out");
        app.browser.as_mut().unwrap().scroll = scroll;
        app.scroll_intent = scroll;
        // A re-render with identical content (an image-decode reflow on archive).
        app.replace_live_doc(body().into_bytes());
        assert_eq!(
            app.browser.as_ref().unwrap().scroll,
            scroll,
            "the viewport stayed on the NEAR duplicate, not snapped up to the first copy"
        );
    }

    #[test]
    fn http_mouse_left_click_activates_linked_image_on_bottom_row() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(3, 2, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let mut images = crate::layout2::ImageSizes::new();
        // Intrinsic sizes are raw image/CSS pixels. At this test adapter's
        // explicit 8×16px terminal cells, 80×64 becomes a 10×4-cell item.
        images.insert("https://example.com/cat.png".to_owned(), (80, 64));
        let html = b"<body><a href='mailto:x@y.z'><img src='/cat.png' alt='cat'></a></body>";
        app.navigate_to(crate::http::parse(&url, "text/html", html, 80, 0, &images));

        let g = app.browser.as_ref().unwrap();
        let (img_row, img_item) = g
            .doc
            .rows
            .iter()
            .enumerate()
            .find_map(|(r, row)| {
                row.items
                    .iter()
                    .enumerate()
                    .find(|(_, it)| it.image.is_some() && it.link.is_some())
                    .map(|(i, _)| (r, i))
            })
            .expect("linked image item");
        let img = &g.doc.rows[img_row].items[img_item];
        assert_eq!(img.height, 4, "test must cover a multi-row image box");
        let x = app.last_content_area.x + img.col + img.width - 1;
        let y = app.last_content_area.y + img_row as u16 + img.height - 1;

        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            x,
            y,
        ));

        assert_eq!(
            app.browser.as_ref().unwrap().sel_item,
            Some((img_row, img_item))
        );
        assert_eq!(app.status, "external link: mailto:x@y.z");
    }

    #[test]
    fn a_pinned_fixed_rail_link_hovers_and_resolves_at_its_viewport_position() {
        // A `position:fixed` rail (Mastodon's side nav) is captured into the
        // pinned overlay; a hover over it (SCREEN position, not scroll-offset)
        // selects the rail link so a click activates it.
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 20);
        app.last_content_area = ratatui::layout::Rect::new(0, 1, 80, 20);
        let url = url::Url::parse("https://example.com/").unwrap();
        let images = crate::layout2::ImageSizes::new();
        let html = b"<body><div style='display:flex;justify-content:center'>\
            <div style='min-width:120px'>\
              <div style='position:fixed;width:120px'><a href='/dest'>RAILLINK</a></div>\
            </div>\
            <main style='width:100px'>FEED</main>\
          </div></body>";
        app.navigate_to(crate::http::parse(&url, "text/html", html, 80, 20, &images));

        let g = app.browser.as_ref().unwrap();
        assert!(!g.doc.fixed.is_empty(), "a fixed rail was captured");
        // Locate the RAILLINK item + its screen position in the fixed layer.
        let mut hit = None;
        for (fi, f) in g.doc.fixed.iter().enumerate() {
            for (r, row) in f.rows.iter().enumerate() {
                for (i, it) in row.items.iter().enumerate() {
                    if it.text.contains("RAILLINK") && it.link.is_some() {
                        hit = Some((fi, r, i, f.col + it.col, f.row + r as u16));
                    }
                }
            }
        }
        let (fi, r, i, col_in_box, row_in_box) = hit.expect("RAILLINK captured with a link");
        let sx = app.last_content_area.x + col_in_box;
        let sy = app.last_content_area.y + row_in_box;

        app.on_mouse_event(mouse(crossterm::event::MouseEventKind::Moved, sx, sy));
        assert_eq!(
            app.browser.as_ref().unwrap().sel_fixed,
            Some((fi, r, i)),
            "hover selects the pinned rail link at its screen position"
        );
        assert_eq!(app.browser.as_ref().unwrap().sel_item, None);
        // The click path (browser_follow) resolves through selected_link.
        assert!(
            matches!(app.selected_link(), Some(crate::doc::Link::Http(u)) if u.as_str() == "https://example.com/dest"),
            "the rail link resolves to its href: {:?}",
            app.selected_link()
        );

        // KEYBOARD reaches the rail too: with no document link to take, an arrow
        // step enters the pinned rail (same link, same activation path).
        app.browser.as_mut().unwrap().sel_fixed = None;
        app.http_move(1, false);
        assert_eq!(
            app.browser.as_ref().unwrap().sel_fixed,
            Some((fi, r, i)),
            "an arrow key selects the pinned rail link"
        );
    }

    #[test]
    fn http_mouse_left_click_activates_form_text_box() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(4, 2, 80, 10);
        let url = url::Url::parse("https://example.com/").unwrap();
        let html = b"<body><form><input name=q value=old></form></body>";
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            80,
            0,
            &Default::default(),
        ));
        let (x, y, target) = item_point(&app, |it| matches!(it.link, Some(Link::Form { .. })));

        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            x,
            y,
        ));

        assert_eq!(app.browser.as_ref().unwrap().sel_item, Some(target));
        assert_eq!(app.mode, super::Mode::Search);
        assert_eq!(app.input, "old");
        assert!(matches!(app.search_target, Some(Link::Form { .. })));
    }

    #[test]
    fn clicking_away_commits_each_kind_of_text_editor() {
        use crossterm::event::{MouseButton, MouseEventKind};
        for field in [
            "<input name=q value=old>",
            "<input name=q type=password value=old>",
            "<textarea name=q>old</textarea>",
            "<div contenteditable=true>old</div>",
        ] {
            let mut app = super::App::new(None, 23);
            app.mode = super::Mode::Session;
            app.last_inner = (80, 20);
            app.last_content_area = ratatui::layout::Rect::new(0, 1, 80, 20);
            let url = url::Url::parse("https://example.test/").unwrap();
            let html = format!("<body>{field}<p>Click outside here</p></body>");
            app.navigate_to(crate::http::parse(
                &url,
                "text/html",
                html.as_bytes(),
                80,
                20,
                &Default::default(),
            ));
            let (x, y, _) = item_point(&app, |it| matches!(it.link, Some(Link::Form { .. })));
            app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
            let Some(Link::Form { form, field }) = app.search_target else {
                panic!("editor")
            };
            app.input = String::from("my draft");
            app.cursor = 8;
            app.select_anchor = Some(0);
            app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), 78, 19));
            assert_eq!(app.mode, super::Mode::Session);
            assert_eq!(app.search_target, None);
            assert!(app.input.is_empty());
            assert_eq!(app.select_anchor, None);
            assert!(!app.masked_input);
            assert_eq!(
                app.browser.as_ref().unwrap().doc.forms[form].fields[field].value,
                "my draft"
            );
        }
    }

    #[test]
    fn clicking_away_can_switch_fields_or_follow_the_clicked_link() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 20);
        app.last_content_area = ratatui::layout::Rect::new(0, 1, 80, 20);
        let url = url::Url::parse("https://example.test/").unwrap();
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            b"<body><form><input name=a value=first><br><input name=b value=second></form>\
              <p><a href='mailto:test@example.test'>Contact</a></p></body>",
            80,
            20,
            &Default::default(),
        ));
        let (x, y, _) = item_point(&app, |it| {
            matches!(it.link, Some(Link::Form { field: 0, .. }))
        });
        app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        app.input = String::from("draft one");
        app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        assert_eq!(app.mode, super::Mode::Search);
        assert_eq!(
            app.input, "draft one",
            "reclicking the field must not reset the draft"
        );
        app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), 5, 22));
        assert_eq!(
            app.mode,
            super::Mode::Search,
            "the native prompt is not outside the editor"
        );
        let (x, y, _) = item_point(&app, |it| {
            matches!(it.link, Some(Link::Form { field: 1, .. }))
        });
        app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        assert_eq!(app.mode, super::Mode::Search);
        assert_eq!(app.input, "second");
        app.input = String::from("draft two");
        let (x, y, _) = item_point(&app, |it| it.text.contains("Contact"));
        app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        assert_eq!(app.mode, super::Mode::Session);
        assert_eq!(app.status, "external link: mailto:test@example.test");
        let form = &app.browser.as_ref().unwrap().doc.forms[0];
        assert_eq!(form.fields[0].value, "draft one");
        assert_eq!(form.fields[1].value, "draft two");
    }

    #[test]
    fn clicking_away_sends_the_live_draft_before_blur() {
        use crate::js::{PageCmd, PageHandle};
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 20);
        app.last_content_area = ratatui::layout::Rect::new(0, 1, 80, 20);
        let url = url::Url::parse("https://example.test/").unwrap();
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            b"<input name=q value=old>",
            80,
            20,
            &Default::default(),
        ));
        app.browser.as_mut().unwrap().doc.forms[0].fields[0].live_node = Some(42);
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        app.live_page = Some(PageHandle::from_test_sender(tx));
        app.form_interact(0, 0);
        assert!(matches!(rx.try_recv(), Ok(PageCmd::Focus(Some(42)))));
        app.input = String::from("live draft");
        app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), 78, 19));
        let mut commands = Vec::new();
        while let Ok(command) = rx.try_recv() {
            if !matches!(command, PageCmd::Hover { .. }) {
                commands.push(command);
            }
        }
        assert!(
            matches!(commands.as_slice(), [PageCmd::SetValue { node: 42, value, .. }, PageCmd::PointerButton { node: None, pressed: true, .. }] if value == "live draft"),
            "{commands:?}"
        );
        assert_eq!(app.mode, super::Mode::Session);
    }

    #[test]
    fn clicking_away_does_not_run_non_form_prompts() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut app = super::App::new(None, 23);
        app.last_content_area = ratatui::layout::Rect::new(0, 1, 80, 20);
        app.mode = super::Mode::Search;
        app.search_target = Some(gopher_doc(".x.").url);
        app.input = "unsubmitted query".into();
        app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), 50, 10));
        assert_eq!(app.mode, super::Mode::Search);
        assert_eq!(app.input, "unsubmitted query");
        assert!(app.search_target.is_some());
        assert!(app.fetch_rx.is_none());
    }

    #[tokio::test]
    async fn gopher_mouse_hover_and_click_select_and_follow_links() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(2, 1, 80, 10);
        // Lines: 0 info, 1 link, 2 info, 3 link, 4 info. Default = first link.
        app.navigate_to(gopher_doc(".x.x."));
        assert_eq!(selected(&app), Some(1));

        // Hovering the second link line (doc line 3 → screen row y+3) selects it.
        app.on_mouse_event(mouse(MouseEventKind::Moved, 4, 4));
        assert_eq!(selected(&app), Some(3));

        // Hovering a non-link line leaves the highlight where it is (sticky,
        // matching the gopherus model — unlike HTTP, which clears it).
        app.on_mouse_event(mouse(MouseEventKind::Moved, 4, 1));
        assert_eq!(selected(&app), Some(3));

        // A left-click on the first link line selects AND follows it.
        app.on_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), 4, 2));
        assert_eq!(selected(&app), Some(1));
        assert!(
            app.status.starts_with("Fetching gopher://test.host"),
            "got: {}",
            app.status
        );
    }

    #[test]
    fn clicking_the_chrome_bars_opens_the_command_console() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        // Content at (2,1)→ title row is 0; status line at row 13.
        app.last_content_area = ratatui::layout::Rect::new(2, 1, 80, 10);
        app.last_status_row = 13;
        let click = |row| mouse(MouseEventKind::Down(MouseButton::Left), 5, row);

        // The top address bar (the bordered title row) opens the console.
        app.on_mouse_event(click(0));
        assert_eq!(app.mode, super::Mode::Command);

        // So does the bottom status line.
        app.mode = super::Mode::Session;
        app.on_mouse_event(click(13));
        assert_eq!(app.mode, super::Mode::Command);

        // A click in the content area does not (no link there → no-op).
        app.mode = super::Mode::Session;
        app.navigate_to(gopher_doc("..."));
        app.on_mouse_event(click(3));
        assert_eq!(app.mode, super::Mode::Session);
    }

    #[test]
    fn top_bar_click_prefills_the_current_address() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 10);
        app.last_content_area = ratatui::layout::Rect::new(2, 1, 80, 10);
        app.last_status_row = 13;
        let click = |row| mouse(MouseEventKind::Down(MouseButton::Left), 5, row);

        // A browser page on screen: clicking the top title row opens the
        // console prefilled with the page's address, cursor at the end — an
        // editable address bar.
        app.navigate_to(gopher_doc("xxx"));
        let addr = app.browser.as_ref().unwrap().doc.url.to_string();
        assert!(!addr.is_empty());
        app.on_mouse_event(click(0));
        assert_eq!(app.mode, super::Mode::Command);
        assert_eq!(app.input, addr);
        assert_eq!(app.cursor, addr.chars().count());

        // The bottom status line still opens the console without prefilling.
        app.mode = super::Mode::Session;
        app.input.clear();
        app.cursor = 0;
        app.on_mouse_event(click(13));
        assert_eq!(app.mode, super::Mode::Command);
        assert!(app.input.is_empty());
    }

    /// A trail entry holding `doc` (as every freshly-parked entry does),
    /// with an empty saved selection.
    fn entry(doc: crate::doc::Doc, was_live: bool, scroll: usize) -> super::HistEntry {
        super::HistEntry {
            navigation: None,
            same_document_generation: None,
            url: doc.url.clone(),
            pos: super::ViewPos {
                selected: None,
                sel_item: None,
                was_live,
            },
            scroll,
            post: false,
            doc: Some(doc),
        }
    }

    fn http_doc(path: &str) -> crate::doc::Doc {
        let url = url::Url::parse(&format!("https://example.com{path}")).unwrap();
        crate::http::parse(
            &url,
            "text/html",
            b"<body><p>hi</p></body>",
            80,
            0,
            &Default::default(),
        )
    }

    /// Like `http_doc`, with an `<img>` so the doc references an image URL.
    fn http_doc_img(path: &str, img: &str) -> crate::doc::Doc {
        let url = url::Url::parse(&format!("https://example.com{path}")).unwrap();
        crate::http::parse(
            &url,
            "text/html",
            format!(r#"<body><p>hi</p><img src="{img}" alt="pic"></body>"#).as_bytes(),
            80,
            0,
            &Default::default(),
        )
    }

    #[test]
    fn an_inline_image_does_not_shift_following_text_left() {
        // An inline image carries empty text but a real width box (its pixels
        // are overlaid in a second pass). The render pass must reserve those
        // columns so text after it stays at its laid-out column — else the row
        // collapses left UNDER the image (the header logo painting over the
        // nav links; an avatar over its post title).
        let mut images = crate::layout2::ImageSizes::new();
        images.insert("https://example.com/logo.png".to_owned(), (6, 2));
        let url = url::Url::parse("https://example.com/").unwrap();
        let doc = crate::http::parse(
            &url,
            "text/html",
            br#"<body><span style="display:inline-flex"><img src="/logo.png" style="display:block"></span><a href="/f">Forums</a></body>"#,
            80, 0,
            &images,
        );
        let g = super::BrowserView {
            doc,
            selected: None,
            sel_item: None,
            sel_fixed: None,
            scroll: 0,
            history: vec![],
            forward: vec![],
        };
        let lines = crate::ui::browser_rows(&g, 24, None);
        let forums_item = g
            .doc
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .find(|i| i.text.contains("Forums"))
            .expect("Forums laid out");
        let img = g
            .doc
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .find(|i| i.image.is_some())
            .expect("image laid out");
        // The inline image box is taller than one row, and text beside an inline
        // atom is bottom-aligned to its last row — so "Forums" renders on the
        // image's bottom row, not the top. Find that row; this test is about its
        // COLUMN (not shifted left under the image), not which row it lands on.
        let rendered: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .find(|s| s.contains("Forums"))
            .expect("Forums rendered");
        let forums_col = rendered.find("Forums").unwrap();
        assert_eq!(
            forums_col, forums_item.col as usize,
            "rendered 'Forums' column matches the layout (not shifted under the image)"
        );
        assert!(
            forums_col >= (img.col + img.width) as usize,
            "'Forums' renders after the image box (col {forums_col}, image ends {})",
            img.col + img.width
        );
    }

    /// Build an App showing a browser doc parsed from `body` with `mime`.
    fn app_browsing(mime: &str, body: &str) -> super::App {
        let images = crate::layout2::ImageSizes::new();
        let url = url::Url::parse("https://example.com/").unwrap();
        let doc = crate::http::parse(&url, mime, body.as_bytes(), 80, 0, &images);
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.browser = Some(super::BrowserView {
            doc,
            selected: None,
            sel_item: None,
            sel_fixed: None,
            scroll: 0,
            history: vec![],
            forward: vec![],
        });
        app
    }

    #[test]
    fn push_text_matches_is_case_insensitive_and_nonoverlapping() {
        use super::FindLoc;
        let q: Vec<char> = "foo".chars().collect();
        let mut out = Vec::new();
        super::push_text_matches("Foo foo fOo bar", &q, FindLoc::Line(7), &mut out);
        assert_eq!(out.len(), 3);
        assert_eq!((out[0].start, out[0].end), (0, 3));
        assert_eq!((out[1].start, out[1].end), (4, 7));
        assert_eq!((out[2].start, out[2].end), (8, 11));
        assert_eq!(out[0].loc, FindLoc::Line(7));
        // Overlapping query advances past each hit (no double-count).
        let q: Vec<char> = "aa".chars().collect();
        let mut out = Vec::new();
        super::push_text_matches("aaaa", &q, FindLoc::Line(0), &mut out);
        assert_eq!(out.len(), 2);
        // The byte-length fast path can't reject a match it shouldn't: a
        // multi-byte text shorter in chars than in bytes still scans.
        let q: Vec<char> = "héllo".chars().collect();
        let mut out = Vec::new();
        super::push_text_matches("say Héllo", &q, FindLoc::Line(0), &mut out);
        assert_eq!(out.len(), 1, "non-ASCII exact-case match still found");
    }

    #[test]
    fn find_over_a_line_model_doc_navigates_and_wraps() {
        // text/plain → line model (rows empty).
        let mut app = app_browsing("text/plain", "alpha beta\ngamma beta delta\nbeta");
        assert!(!app.browser.as_ref().unwrap().doc.laid_out());

        app.open_find();
        assert_eq!(app.mode, super::Mode::Find);
        app.input = String::from("beta");
        app.cursor = 4;
        app.recompute_find();

        let f = app.find.as_ref().unwrap();
        assert_eq!(f.matches.len(), 3);
        assert_eq!(
            f.matches.iter().map(|m| m.loc).collect::<Vec<_>>(),
            [
                super::FindLoc::Line(0),
                super::FindLoc::Line(1),
                super::FindLoc::Line(2)
            ]
        );
        assert_eq!(f.current, Some(0));

        app.find_next();
        assert_eq!(app.find.as_ref().unwrap().current, Some(1));
        app.find_next();
        app.find_next();
        assert_eq!(app.find.as_ref().unwrap().current, Some(0), "wraps forward");
        app.find_prev();
        assert_eq!(
            app.find.as_ref().unwrap().current,
            Some(2),
            "wraps backward"
        );
    }

    #[test]
    fn find_over_an_http_doc_matches_within_items() {
        let mut app = app_browsing(
            "text/html",
            "<body><p>alpha beta</p><p>gamma beta</p></body>",
        );
        assert!(app.browser.as_ref().unwrap().doc.laid_out());

        app.open_find();
        app.input = String::from("beta");
        app.cursor = 4;
        app.recompute_find();

        let f = app.find.as_ref().unwrap();
        assert_eq!(f.matches.len(), 2);
        assert!(
            f.matches
                .iter()
                .all(|m| matches!(m.loc, super::FindLoc::Item { .. }))
        );
        assert_eq!(f.current, Some(0));
    }

    #[tokio::test]
    async fn find_in_page_terminal_selects_skipped_text_once_and_reanchors_on_repaint() {
        use super::FindLoc;
        use crate::js::{PageCmd, PageHandle};
        let mut app = app_browsing("text/html", "<body></body>");
        app.last_inner = (80, 24);
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        app.live_page = Some(PageHandle::from_test_sender(tx));
        let mut dom = crate::dom::Dom::parse_document(
            "<p>Target</p><div id=h hidden=until-found>Target</div><p>Target</p>",
        );
        dom.set_render_clickables(Default::default(), true);
        let url = url::Url::parse("https://example.com/").unwrap();
        let render = |dom: &crate::dom::Dom| {
            crate::http::render_arena(
                dom,
                &url,
                crate::layout2::Viewport::new(640., 384.),
                1.,
                None,
                &Default::default(),
            )
        };
        app.replace_live_rendered(render(&dom));
        app.open_find();
        app.input = "target".into();
        app.recompute_find();
        let f = app.find.as_ref().unwrap();
        assert_eq!(f.matches.len(), 3);
        let FindLoc::Reveal(node) = f.matches[1].loc else {
            panic!("second match needs reveal")
        };
        assert!(rx.try_recv().is_err());
        app.find_next();
        assert!(matches!(rx.try_recv(),Ok(PageCmd::RevealFindMatch(n)) if n==node));
        app.recompute_find_for_document(true);
        assert!(rx.try_recv().is_err(), "no reveal loop on paint");
        dom.remove_attr(dom.get_by_id("h").unwrap(), "hidden");
        app.replace_live_rendered(render(&dom));
        let f = app.find.as_ref().unwrap();
        assert_eq!(f.current, Some(1));
        assert!(matches!(f.matches[1].loc, FindLoc::Item { .. }));
    }

    #[test]
    fn find_scrolls_the_active_match_into_view() {
        let body: String = (0..100)
            .map(|i| {
                if i == 60 {
                    "needle".to_string()
                } else {
                    format!("line {i}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut app = app_browsing("text/plain", &body);
        app.last_inner = (80, 24);

        app.open_find();
        app.input = String::from("needle");
        app.cursor = 6;
        app.recompute_find();

        let g = app.browser.as_ref().unwrap();
        // The match on line 60 is centred (60 - 24/2 = 48), within the viewport.
        assert!(
            g.scroll <= 60 && 60 < g.scroll + 24,
            "match visible (scroll {})",
            g.scroll
        );
        assert_eq!(g.scroll, 48);
    }

    #[test]
    fn keyboard_walks_links_inside_a_scroll_region() {
        let mut app = region_app();
        // The fresh page selected its first interactive: region content
        // (reached through the effective row, like the mouse).
        let g = app.browser.as_ref().unwrap();
        let (cr, ci) = g.sel_item.expect("initial selection");
        assert!(
            matches!(
                crate::layout2::item_origin(&g.doc.rows, &g.doc.regions, cr, ci),
                crate::layout2::ItemOrigin::Region { .. }
            ),
            "keyboard selection reaches region content"
        );
        assert!(
            matches!(app.selected_link(), Some(Link::Http(u)) if u.path() == "/L00"),
            "starts on the first buffered link: {:?}",
            app.selected_link()
        );

        // Walk deeper than the window: the region auto-scrolls under the
        // selection instead of the selection skipping past the region.
        for _ in 0..10 {
            app.http_move(1, false);
        }
        let g = app.browser.as_ref().unwrap();
        let rg = &g.doc.regions[0];
        assert!(
            matches!(app.selected_link(), Some(Link::Http(u)) if u.path() == "/L10"),
            "ten steps land on the tenth link: {:?}",
            app.selected_link()
        );
        assert!(rg.voffset > 0, "the window scrolled to follow");
        assert!(!rg.voffset_from_page, "keyboard owns the offset now");

        // Walking back up returns to the top of the buffer.
        for _ in 0..10 {
            app.http_move(-1, false);
        }
        let g = app.browser.as_ref().unwrap();
        assert!(
            matches!(app.selected_link(), Some(Link::Http(u)) if u.path() == "/L00"),
            "the walk retraces to the first link: {:?}",
            app.selected_link()
        );
        assert_eq!(
            g.doc.regions[0].voffset, 0,
            "window followed back to the top"
        );
    }

    #[test]
    fn find_searches_a_regions_whole_buffer_and_scrolls_it() {
        use super::FindLoc;
        let mut app = region_app();
        app.open_find();
        app.input = String::from("l35"); // deep in the buffer, case-folded
        app.cursor = 3;
        app.recompute_find();

        let f = app.find.as_ref().unwrap();
        assert_eq!(f.matches.len(), 1, "the whole buffer is searched");
        let FindLoc::Region {
            region,
            brow,
            bitem,
        } = f.matches[0].loc
        else {
            panic!("expected a region match");
        };
        assert_eq!(region, 0);

        // Revealed: the region scrolled its window onto the match …
        let g = app.browser.as_ref().unwrap();
        let rg = &g.doc.regions[0];
        assert!(
            rg.voffset <= brow && brow < rg.voffset + rg.height as usize,
            "buffer row {brow} inside window at voffset {}",
            rg.voffset
        );
        assert!(!rg.voffset_from_page, "find owns the offset like a wheel");
        // … and the doc scrolled the band row into the viewport.
        let band = rg.start_row + (brow - rg.voffset);
        let height = app.last_inner.1 as usize;
        assert!(
            g.scroll <= band && band < g.scroll + height,
            "band row {band} visible at scroll {}",
            g.scroll
        );

        // The renderer's origin translation reaches the same item, so the
        // highlight lands on the matched text.
        let row = crate::layout2::effective_row(&g.doc.rows, &g.doc.regions, band);
        let hit = row.items.iter().enumerate().find(|(i, _)| {
            matches!(
                crate::layout2::item_origin(&g.doc.rows, &g.doc.regions, band, *i),
                crate::layout2::ItemOrigin::Region { region: r, brow: b, bitem: bi }
                    if r == region && b == brow && bi == bitem
            )
        });
        assert!(
            hit.is_some_and(|(_, it)| it.text.contains("L35")),
            "origin maps back to the matched region item"
        );
    }

    #[test]
    fn find_matches_on_a_pinned_rail_without_scrolling() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (80, 20);
        let url = url::Url::parse("https://example.com/").unwrap();
        let html = b"<body><div style='display:flex;justify-content:center'>\
            <div style='min-width:120px'>\
              <div style='position:fixed;width:120px'><a href='/dest'>RAILLINK</a></div>\
            </div>\
            <main style='width:100px'>FEED</main>\
          </div></body>";
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            80,
            20,
            &Default::default(),
        ));
        assert!(!app.browser.as_ref().unwrap().doc.fixed.is_empty());

        app.open_find();
        app.input = String::from("raillink");
        app.cursor = 8;
        app.recompute_find();
        let f = app.find.as_ref().unwrap();
        assert_eq!(f.matches.len(), 1, "rail text is searched");
        assert!(matches!(f.matches[0].loc, super::FindLoc::Fixed { .. }));

        // A pinned match never scrolls the document (it's always on screen).
        let before = app.browser.as_ref().unwrap().scroll;
        app.find_next();
        assert_eq!(app.browser.as_ref().unwrap().scroll, before);
    }

    #[tokio::test]
    async fn ctrl_f_opens_find_only_with_a_browser_and_esc_closes() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let ctrl_f = || Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));

        // No browser: Ctrl-F is not intercepted (it would reach the remote).
        let mut bare = super::App::new(None, 23);
        bare.mode = super::Mode::Session;
        bare.on_terminal_event(ctrl_f()).await;
        assert_ne!(
            bare.mode,
            super::Mode::Find,
            "no find without a browser doc"
        );

        // With a browser: Ctrl-F opens find, typing finds, Esc closes.
        let mut app = app_browsing("text/plain", "find the beta here");
        app.on_terminal_event(ctrl_f()).await;
        assert_eq!(app.mode, super::Mode::Find);
        for c in "beta".chars() {
            app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Char(c))))
                .await;
        }
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 1);
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Esc)))
            .await;
        assert_eq!(app.mode, super::Mode::Session);
        assert!(app.find.is_none(), "Esc clears find state");
    }

    #[test]
    fn mouse4_goes_back_in_browser_history() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.browser = Some(super::BrowserView {
            doc: http_doc("/b"),
            selected: None,
            sel_item: None,
            sel_fixed: None,
            scroll: 0,
            history: vec![entry(http_doc("/a"), false, 7)],
            forward: vec![],
        });

        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Mouse4),
            0,
            0,
        ));

        let g = app.browser.as_ref().unwrap();
        assert!(
            matches!(&g.doc.url, Link::Http(u) if u.path() == "/a"),
            "Mouse4 should navigate back to the previous page"
        );
        assert_eq!(g.scroll, 7);
    }

    #[tokio::test]
    async fn back_to_a_live_page_revives_it() {
        // A page that was interactive (had a JS engine) when we left it
        // is reloaded (re-run JS) on back, not restored as a dead snapshot.
        let mut app = super::App::new(None, 23);
        app.js_enabled = true;
        app.browser = Some(super::BrowserView {
            doc: http_doc("/b"),
            selected: None,
            sel_item: None,
            sel_fixed: None,
            scroll: 0,
            history: vec![entry(http_doc("/a"), true, 0)],
            forward: vec![],
        });

        app.browser_back();

        assert!(app.replace_nav, "revive reloads in place");
        assert!(app.status.contains("Reviving"), "status: {}", app.status);
        assert!(app.fetch_rx.is_some(), "a revive fetch was started");
        assert!(
            matches!(&app.browser.as_ref().unwrap().doc.url, Link::Http(u) if u.path() == "/a"),
            "the popped page shows (static) while reviving",
        );
    }

    #[tokio::test]
    async fn back_to_a_non_live_page_stays_static() {
        // A page that had no engine restores instantly, no reload.
        let mut app = super::App::new(None, 23);
        app.js_enabled = true;
        app.browser = Some(super::BrowserView {
            doc: http_doc("/b"),
            selected: None,
            sel_item: None,
            sel_fixed: None,
            scroll: 0,
            history: vec![entry(http_doc("/a"), false, 0)],
            forward: vec![],
        });

        app.browser_back();

        assert!(!app.replace_nav, "static back does not reload");
        assert!(app.fetch_rx.is_none(), "no fetch for a static back");
    }

    #[test]
    fn mouse5_goes_forward_in_browser_history() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.browser = Some(super::BrowserView {
            doc: http_doc("/b"),
            selected: None,
            sel_item: None,
            sel_fixed: None,
            scroll: 0,
            history: vec![],
            forward: vec![entry(http_doc("/c"), false, 3)],
        });

        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Mouse5),
            0,
            0,
        ));

        let g = app.browser.as_ref().unwrap();
        assert!(
            matches!(&g.doc.url, Link::Http(u) if u.path() == "/c"),
            "Mouse5 should navigate forward to the parked page"
        );
        assert_eq!(g.scroll, 3);
        assert!(
            matches!(&g.history.last().unwrap().url, Link::Http(u) if u.path() == "/b"),
            "the page we left goes onto the back stack"
        );
    }

    #[test]
    fn script_history_delta_preserves_terminal_actor_and_scroll() {
        let mut app = super::App::new(None, 23);
        app.navigate_to(http_doc("/start"));
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        for n in 1..=3 {
            app.browser.as_mut().unwrap().scroll = n * 10;
            app.apply_same_document_history_update(&format!("https://example.com/{n}"), false);
        }
        app.on_page_evt_inner(crate::js::PageEvt::HistoryTraverse { delta: -2 });
        let view = app.browser.as_ref().unwrap();
        assert_eq!(view.doc.url.to_string(), "https://example.com/1");
        assert_eq!(view.scroll, 30, "no scroll before popstate");
        assert_eq!((view.history.len(), view.forward.len()), (1, 2));
        assert!(app.live_page.is_some());
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::TraverseHistory { delta: -2, fallback_scroll:(0.,y), .. })
                if y==20.0*f64::from(app.picker.font_size().height.max(1))
        ));
        assert!(rx.try_recv().is_err(), "no unconditional Scroll");
        app.on_page_evt_inner(crate::js::PageEvt::HistoryTraverse { delta: 2 });
        assert_eq!(
            app.browser.as_ref().unwrap().doc.url.to_string(),
            "https://example.com/3"
        );
        app.on_page_evt_inner(crate::js::PageEvt::HistoryTraverse { delta: i32::MIN });
        assert_eq!(
            app.browser.as_ref().unwrap().doc.url.to_string(),
            "https://example.com/3"
        );
        while rx.try_recv().is_ok() {}
        app.on_page_evt_inner(crate::js::PageEvt::HistoryMove { delta: -2 });
        assert_eq!(
            app.browser.as_ref().unwrap().doc.url.to_string(),
            "https://example.com/1"
        );
        assert!(!matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::TraverseHistory { .. })
        ));
    }

    #[test]
    fn back_then_forward_round_trips() {
        // Back parks the current doc on the forward stack (it used to be
        // dropped outright); forward restores it, position and all.
        let mut app = super::App::new(None, 23);
        app.browser = Some(super::BrowserView {
            doc: http_doc("/b"),
            selected: None,
            sel_item: Some((0, 0)),
            sel_fixed: None,
            scroll: 5,
            history: vec![entry(http_doc("/a"), false, 0)],
            forward: vec![],
        });

        app.browser_back();
        {
            let g = app.browser.as_ref().unwrap();
            assert!(matches!(&g.doc.url, Link::Http(u) if u.path() == "/a"));
            assert_eq!(g.forward.len(), 1, "back parks the doc for forward");
            assert!(g.history.is_empty());
        }

        app.browser_forward();
        let g = app.browser.as_ref().unwrap();
        assert!(matches!(&g.doc.url, Link::Http(u) if u.path() == "/b"));
        assert_eq!(g.scroll, 5, "forward restores the scroll we left at");
        assert_eq!(g.sel_item, Some((0, 0)), "and the selection");
        assert!(g.forward.is_empty());
        assert_eq!(g.history.len(), 1, "/a is reachable by back again");
    }

    #[test]
    fn new_navigation_clears_forward_history_but_reload_keeps_it() {
        let mut app = super::App::new(None, 23);
        app.navigate_to(http_doc("/a"));
        app.navigate_to(http_doc("/b"));
        app.browser_back();
        assert_eq!(app.browser.as_ref().unwrap().forward.len(), 1);

        // A reload (replace-flagged, also the revive-on-back path) swaps in
        // place and must not abandon the forward branch.
        app.replace_nav = true;
        app.navigate_to(http_doc("/a"));
        assert_eq!(app.browser.as_ref().unwrap().forward.len(), 1);

        // A real navigation from a mid-history position truncates it.
        app.navigate_to(http_doc("/d"));
        let g = app.browser.as_ref().unwrap();
        assert!(g.forward.is_empty(), "navigating abandons the branch");
    }

    #[tokio::test]
    async fn forward_to_a_live_page_revives_it() {
        // Same revive rule as back: a page that had a JS engine when we
        // backed away from it is reloaded on forward, not shown frozen.
        let mut app = super::App::new(None, 23);
        app.js_enabled = true;
        app.browser = Some(super::BrowserView {
            doc: http_doc("/a"),
            selected: None,
            sel_item: None,
            sel_fixed: None,
            scroll: 0,
            history: vec![],
            forward: vec![entry(http_doc("/b"), true, 0)],
        });

        app.browser_forward();

        assert!(app.replace_nav, "revive reloads in place");
        assert!(app.status.contains("Reviving"), "status: {}", app.status);
        assert!(app.fetch_rx.is_some(), "a revive fetch was started");
        assert!(
            matches!(&app.browser.as_ref().unwrap().doc.url, Link::Http(u) if u.path() == "/b"),
            "the parked page shows (static) while reviving",
        );
    }

    #[test]
    fn alt_arrows_travel_history_in_both_nav_models() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = super::App::new(None, 23);
        app.navigate_to(http_doc("/a"));
        app.navigate_to(http_doc("/b"));

        // HTTP 2D model: Alt-Left back, Alt-Right forward (plain arrows
        // keep moving the selection).
        app.http_nav(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT));
        assert!(
            matches!(&app.browser.as_ref().unwrap().doc.url, Link::Http(u) if u.path() == "/a")
        );
        app.http_nav(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT));
        assert!(
            matches!(&app.browser.as_ref().unwrap().doc.url, Link::Http(u) if u.path() == "/b")
        );

        // gopherus line model: plain Left is already back; Alt-Right goes
        // forward instead of following the selected link.
        app.browser_nav(KeyEvent::new(KeyCode::Left, KeyModifiers::empty()));
        assert!(
            matches!(&app.browser.as_ref().unwrap().doc.url, Link::Http(u) if u.path() == "/a")
        );
        app.browser_nav(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT));
        assert!(
            matches!(&app.browser.as_ref().unwrap().doc.url, Link::Http(u) if u.path() == "/b")
        );
    }

    #[test]
    fn forward_on_an_empty_stack_is_a_polite_no_op() {
        let mut app = super::App::new(None, 23);
        app.navigate_to(http_doc("/a"));
        app.browser_forward();
        let g = app.browser.as_ref().unwrap();
        assert!(matches!(&g.doc.url, Link::Http(u) if u.path() == "/a"));
        assert!(app.status.contains("Nothing forward"), "{}", app.status);
    }

    #[test]
    fn deep_trail_docs_are_evicted_but_the_trail_remains() {
        let mut app = super::App::new(None, 23);
        app.navigate_to(http_doc("/a"));
        app.navigate_to(http_doc("/b"));
        app.navigate_to(http_doc("/c"));
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.history.len(), 2, "the trail keeps every entry");
        assert!(g.history[0].doc.is_none(), "depth-2 doc is evicted");
        assert!(matches!(&g.history[0].url, Link::Http(u) if u.path() == "/a"));
        assert!(g.history[1].doc.is_some(), "the adjacent doc is retained");
    }

    #[tokio::test]
    async fn deep_back_refetches_and_completes_on_arrival() {
        let mut app = super::App::new(None, 23);
        app.navigate_to(http_doc("/a"));
        app.navigate_to(http_doc("/b"));
        app.navigate_to(http_doc("/c"));
        app.browser_back(); // adjacent: instant restore of /b
        assert!(
            matches!(&app.browser.as_ref().unwrap().doc.url, Link::Http(u) if u.path() == "/b")
        );
        assert!(app.fetch_rx.is_none(), "adjacent back needs no fetch");

        app.browser_back(); // deep: /a was evicted → refetch
        assert!(app.fetch_rx.is_some(), "deep back starts a refetch");
        assert_eq!(app.pending_travel, Some(-1));
        let g = app.browser.as_ref().unwrap();
        assert!(
            matches!(&g.doc.url, Link::Http(u) if u.path() == "/b"),
            "the current page stays until the refetch lands"
        );
        assert_eq!(g.history.len(), 1, "trail untouched while in flight");
        assert_eq!(g.forward.len(), 1);

        // The refetched doc lands (simulated): the travel completes — /b
        // parks on forward, /a shows, and the old forward top (/c) just
        // became non-adjacent, so its doc drops to trail-only.
        app.navigate_to(http_doc("/a"));
        let g = app.browser.as_ref().unwrap();
        assert!(matches!(&g.doc.url, Link::Http(u) if u.path() == "/a"));
        assert!(g.history.is_empty());
        assert_eq!(g.forward.len(), 2);
        assert!(matches!(&g.forward[1].url, Link::Http(u) if u.path() == "/b"));
        assert!(g.forward[1].doc.is_some(), "the parked doc is adjacent");
        assert!(g.forward[0].doc.is_none(), "/c fell out of adjacency");

        // And the deep-forward mirror: /b restores instantly, /c refetches.
        app.browser_forward();
        assert!(
            matches!(&app.browser.as_ref().unwrap().doc.url, Link::Http(u) if u.path() == "/b")
        );
        app.browser_forward();
        assert_eq!(app.pending_travel, Some(1), "deep forward refetches");
        assert!(app.fetch_rx.is_some());
    }

    #[tokio::test]
    async fn deep_travel_fetch_failure_leaves_the_trail_untouched() {
        let mut app = super::App::new(None, 23);
        app.navigate_to(http_doc("/a"));
        app.navigate_to(http_doc("/b"));
        app.navigate_to(http_doc("/c"));
        app.browser_back(); // /b, adjacent
        app.browser_back(); // deep → refetch starts
        assert_eq!(app.pending_travel, Some(-1));

        let target = app.browser.as_ref().unwrap().history[0].url.clone();
        app.on_fetch(super::FetchMsg {
            target,
            result: Err(String::from("connection refused")),
        });

        assert!(app.pending_travel.is_none(), "failure clears the intent");
        assert!(app.notice);
        let g = app.browser.as_ref().unwrap();
        assert!(
            matches!(&g.doc.url, Link::Http(u) if u.path() == "/b"),
            "still on the page we were on"
        );
        assert_eq!(g.history.len(), 1);
        assert_eq!(g.forward.len(), 1);
        // The trail is intact: a later real navigation pushes normally.
        app.navigate_to(http_doc("/d"));
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.history.len(), 2);
        assert!(g.forward.is_empty(), "a real navigation truncates forward");
    }

    #[test]
    fn post_results_are_never_evicted_and_restore_from_ram() {
        let mut app = super::App::new(None, 23);
        app.navigate_to(http_doc("/form"));
        // The POST lands: what's shown is a direct POST result.
        app.nav_from_post = true;
        app.navigate_to(http_doc("/submitted"));
        assert!(app.current_from_post);
        // Two more navigations push the POST result deep into the trail.
        app.navigate_to(http_doc("/x"));
        app.navigate_to(http_doc("/y"));
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.history.len(), 3);
        assert!(g.history[0].doc.is_none(), "/form evicts normally");
        assert!(g.history[1].post, "the POST entry is marked");
        assert!(
            g.history[1].doc.is_some(),
            "and keeps its doc, however deep"
        );

        // Travel back onto it: restored from RAM, no refetch (a re-POST
        // would double-submit; a GET of the URL is a different page).
        app.browser_back(); // /x (adjacent)
        app.browser_back(); // /submitted — deep but retained
        assert!(
            app.fetch_rx.is_none(),
            "no refetch for a retained POST result"
        );
        let g = app.browser.as_ref().unwrap();
        assert!(matches!(&g.doc.url, Link::Http(u) if u.path() == "/submitted"));
        assert!(
            app.current_from_post,
            "its POST-ness survives the round trip"
        );
    }

    #[tokio::test]
    async fn a_live_post_result_restores_frozen_instead_of_get_refetching() {
        let mut app = super::App::new(None, 23);
        app.js_enabled = true;
        app.browser = Some(super::BrowserView {
            doc: http_doc("/next"),
            selected: None,
            sel_item: None,
            sel_fixed: None,
            scroll: 0,
            history: vec![super::HistEntry {
                post: true,
                ..entry(http_doc("/chat"), true, 0)
            }],
            forward: vec![],
        });
        app.browser_back();
        assert!(app.fetch_rx.is_none(), "no GET revive for a POST result");
        assert!(!app.replace_nav);
        assert!(
            matches!(&app.browser.as_ref().unwrap().doc.url, Link::Http(u) if u.path() == "/chat")
        );
    }

    #[test]
    fn image_caches_are_swept_to_adjacent_docs() {
        let mut app = super::App::new(None, 23);
        app.navigate_to(http_doc_img("/a", "/a.png"));
        app.navigate_to(http_doc_img("/b", "/b.png"));
        for u in ["/a.png", "/b.png", "/c.png", "/stale.png"] {
            let url = format!("https://example.com{u}");
            app.image_cache.insert(
                url.clone(),
                super::DecodedImage {
                    raw: std::sync::Arc::from(&b"px"[..]),
                    intrinsic: (8, 16),
                    has_alpha: false,
                },
            );
            app.image_sizes.insert(url, (8, 16));
        }
        // Navigating to /c makes /a non-adjacent: its decoded image (and the
        // never-referenced stale entry) drop; current + adjacent survive.
        app.navigate_to(http_doc_img("/c", "/c.png"));
        let kept = |u: &str| {
            app.image_cache
                .contains_key(&format!("https://example.com{u}"))
        };
        assert!(!kept("/a.png"), "deep page's image dropped");
        assert!(kept("/b.png"), "adjacent page's image kept");
        assert!(kept("/c.png"), "current page's image kept");
        assert!(!kept("/stale.png"), "unreferenced entry dropped");
        assert!(
            !app.image_sizes.contains_key("https://example.com/a.png"),
            "the size mirror is swept too"
        );
        assert!(app.image_sizes.contains_key("https://example.com/b.png"));
    }

    /// Point an HTTP laid-out doc's item selection at the first item that
    /// matches `pred`.
    fn select_item(app: &mut super::App, pred: impl Fn(&crate::layout2::Item) -> bool) {
        let g = app.browser.as_mut().expect("a browser");
        for (r, row) in g.doc.rows.iter().enumerate() {
            if let Some(i) = row.items.iter().position(&pred) {
                g.sel_item = Some((r, i));
                return;
            }
        }
        panic!("no item matched the predicate");
    }

    #[test]
    fn gopherus_steps_to_nearest_link_never_skipping() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 9); // center row 4
        // Links at 1, 3, and 6: from the top, 6 sits nearest the center,
        // but Down must visit 3 first.
        app.navigate_to(gopher_doc(".x.x..x......."));

        assert_eq!(selected(&app), Some(1));
        app.browser_arrow(1);
        assert_eq!(selected(&app), Some(3), "nearest link, not the center one");
        app.browser_arrow(1);
        assert_eq!(selected(&app), Some(6));
        // No further links below: sticks near the center while scrolling.
        app.browser_arrow(1);
        assert_eq!(selected(&app), Some(6));
        // Mirror going up: 3 is farther from the center than 6, so the
        // handoff back upward waits (sticky) rather than snapping.
        app.browser_arrow(-1);
        assert_eq!(selected(&app), Some(6));
    }

    #[test]
    fn gopherus_adjacent_links_transition_and_hold_center() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 5); // center row 2
        app.navigate_to(gopher_doc("..xxx..."));

        let g = |app: &super::App| {
            let g = app.browser.as_ref().unwrap();
            (g.selected, g.scroll)
        };
        // First link sits exactly on the center row.
        assert_eq!(g(&app), (Some(2), 0));
        // Adjacent links below: the highlight steps down and the page
        // scrolls along, holding the selection on the center row.
        app.browser_arrow(1);
        assert_eq!(g(&app), (Some(3), 1));
        app.browser_arrow(1);
        assert_eq!(g(&app), (Some(4), 2));
        // Next line is text: the selection sticks and the page scrolls.
        app.browser_arrow(1);
        assert_eq!(g(&app), (Some(4), 3));
        // Page now pinned at the bottom, no link below: nothing changes.
        app.browser_arrow(1);
        assert_eq!(g(&app), (Some(4), 3));
    }

    #[test]
    fn gopherus_handoff_when_next_link_nears_center() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 7); // center row 3
        app.navigate_to(gopher_doc(".x...x...."));

        assert_eq!(selected(&app), Some(1));
        // One scroll: link 5 is now closer to the center than the stuck
        // link 1, so the highlight hands off downward.
        app.browser_arrow(1);
        assert_eq!(selected(&app), Some(5));
        // Scrolling back up: link 1 is merely *as* close to the center,
        // not closer, so the selection stays put (sticky).
        app.browser_arrow(-1);
        assert_eq!(selected(&app), Some(5));
    }

    #[test]
    fn capped_at_limit() {
        let mut h = History::default();
        for i in 0..HISTORY_CAP + 10 {
            h.push(&format!("line {i}"));
        }
        assert_eq!(h.entries.len(), HISTORY_CAP);
        assert_eq!(h.entries[0], "line 10");
    }

    /// A page shaped like rubymaelstrom.com/chat, in the browser.
    fn chat_app() -> super::App {
        let html = r#"
            <p>Talkie says hello.</p>
            <form method="POST" action="/chat">
              <input type="hidden" name="session" value="cafe123">
              <input type="text" name="msg" placeholder="Type a message...">
              <button type="submit">Send</button>
            </form>"#;
        let base = url::Url::parse("https://example.com/chat").unwrap();
        let mut app = super::App::new(None, 23);
        app.last_inner = (60, 10);
        app.navigate_to(crate::http::parse(
            &base,
            "text/html",
            html.as_bytes(),
            60,
            0,
            &Default::default(),
        ));
        app
    }

    #[test]
    fn form_field_edits_through_the_input_prompt() {
        let mut app = chat_app();
        // The msg field is a selectable Form item on the laid-out doc.
        select_item(&mut app, |it| {
            it.link == Some(Link::Form { form: 0, field: 1 })
        });

        // Enter on the field opens the input prompt (empty: no value yet).
        app.browser_follow();
        assert_eq!(app.mode, super::Mode::Search);
        assert_eq!(
            app.search_target,
            Some(Link::Form { form: 0, field: 1 }),
            "prompt is aimed at the field"
        );
        assert_eq!(app.input, "");

        // Submitting the prompt stores the value and re-renders the row.
        app.mode = super::Mode::Search; // as the Enter handler leaves it
        app.run_search("hello there");
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.doc.forms[0].fields[1].value, "hello there");
        assert!(
            g.doc
                .rows
                .iter()
                .flat_map(|r| &r.items)
                // The widget pads to its used-width box, so match the value.
                .any(|it| it.text.contains("hello there")),
            "widget item shows the value"
        );

        // Re-editing prefills the prompt with the current value (the
        // selection re-anchored to the field across the re-render).
        select_item(&mut app, |it| {
            it.link == Some(Link::Form { form: 0, field: 1 })
        });
        app.browser_follow();
        assert_eq!(app.input, "hello there");
        assert_eq!(app.cursor, "hello there".chars().count());
    }

    #[test]
    fn osc52_copy_encodes_the_clipboard_sequence() {
        // "hi" → aGk= (RFC 4648); c = the clipboard selection.
        assert_eq!(super::osc52_copy("hi"), "\x1b]52;c;aGk=\x07");
    }

    #[test]
    fn yank_copies_the_selected_link_url() {
        // gopher line model: the selected link's full URL.
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.navigate_to(gopher_doc("x"));
        assert_eq!(app.yank_target().as_deref(), Some("gopher://test.host/1/0"));
        app.yank_selected_url();
        assert!(app.status.starts_with("Copied gopher://"), "{}", app.status);
        assert!(app.notice);

        // http laid-out model: absolute web URL.
        let html = r#"<a href="/next">next</a> <form action="/f"><input name="q"></form>"#;
        let base = url::Url::parse("https://example.com/page").unwrap();
        app.navigate_to(crate::http::parse(
            &base,
            "text/html",
            html.as_bytes(),
            60,
            0,
            &Default::default(),
        ));
        select_item(
            &mut app,
            |it| matches!(&it.link, Some(Link::Http(u)) if u.path() == "/next"),
        );
        assert_eq!(
            app.yank_target().as_deref(),
            Some("https://example.com/next")
        );

        // A form control is not a URL: yank refuses with a notice.
        select_item(&mut app, |it| matches!(&it.link, Some(Link::Form { .. })));
        assert_eq!(app.yank_target(), None);
        app.yank_selected_url();
        assert_eq!(app.status, "No link selected to copy.");
    }

    #[tokio::test]
    async fn paste_inserts_atomically_into_the_console() {
        use crossterm::event::Event;
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Command;
        // Via the real event path: the Tab inside must not toggle the
        // console, the newline must not run the command.
        app.on_terminal_event(Event::Paste(String::from("open\texample.com\n")))
            .await;
        assert_eq!(app.mode, super::Mode::Command, "paste runs nothing");
        assert_eq!(app.input, "open example.com");
        assert_eq!(app.cursor, app.input.chars().count());

        // A paste lands as one edit over the selection.
        app.select_anchor = Some(0);
        app.cursor = app.input.chars().count();
        app.on_paste(String::from("gopher://sdf.org")).await;
        assert_eq!(app.input, "gopher://sdf.org");
    }

    #[tokio::test]
    async fn paste_while_browsing_is_swallowed() {
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.navigate_to(gopher_doc("x.x"));
        app.on_paste(String::from("stray\x1btext")).await;
        assert!(app.input.is_empty(), "no field to paste into");
        assert!(app.notice, "the user is told where paste goes");
        assert!(app.browser.is_some(), "the page stayed put");
    }

    #[tokio::test]
    async fn char_mode_paste_hits_the_wire_atomically() {
        use crate::telnet;
        use tokio::sync::mpsc;
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.connected = true; // char_mode needs a live session
        app.vt.input_mode = Some(super::InputMode::Character);
        let (tx, mut rx) = mpsc::channel(8);
        app.conn = Some(telnet::Handle::for_test(tx));

        // Newlines travel as CR, the terminal paste rule.
        app.on_paste(String::from("two\nlines\n")).await;
        let telnet::Command::Send(bytes) = rx.recv().await.unwrap() else {
            panic!("expected a Send");
        };
        assert_eq!(bytes, b"two\rlines\r".to_vec());

        // A remote app that enabled bracketed paste (mode 2004) gets the
        // markers a real terminal would send it.
        app.vt.process(b"\x1b[?2004h");
        app.on_paste(String::from("marked")).await;
        let telnet::Command::Send(bytes) = rx.recv().await.unwrap() else {
            panic!("expected a Send");
        };
        assert_eq!(bytes, b"\x1b[200~marked\x1b[201~".to_vec());
    }

    #[tokio::test]
    async fn terminal_line_home_end_edit_and_select_without_scrolling_or_sending() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut app = super::App::new(None, 23);
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        app.conn = Some(crate::telnet::Handle::for_test(tx));
        app.connected = true;
        app.mode = super::Mode::Session;
        app.vt.input_mode = Some(crate::terminal::InputMode::Line);
        app.vt.process("old output\r\n".repeat(100).as_bytes());
        app.input = "@ a  界e\u{301}".into();
        app.cursor = app.input.chars().count();
        let end = app.cursor;
        for control in [KeyModifiers::NONE, KeyModifiers::CONTROL] {
            for (code, modifiers, cursor, selection) in [
                (KeyCode::Home, control, 0, None),
                (
                    KeyCode::End,
                    control | KeyModifiers::SHIFT,
                    end,
                    Some((0, end)),
                ),
                (KeyCode::Home, control, 0, None),
                (KeyCode::End, control, end, None),
                (
                    KeyCode::Home,
                    control | KeyModifiers::SHIFT,
                    0,
                    Some((0, end)),
                ),
                (KeyCode::End, control, end, None),
            ] {
                app.on_terminal_event(Event::Key(KeyEvent::new(code, modifiers)))
                    .await;
                assert_eq!(app.cursor, cursor);
                assert_eq!(app.selection(), selection);
                assert_eq!(app.vt.screen().scrollback(), 0);
                assert_eq!(app.input, "@ a  界e\u{301}");
                assert!(rx.try_recv().is_err());
            }
        }
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Home,
            KeyModifiers::SHIFT,
        )))
        .await;
        app.on_paste("replacement".into()).await;
        assert_eq!(app.input, "replacement");
        assert!(rx.try_recv().is_err());
        app.vt.input_mode = Some(crate::terminal::InputMode::Character);
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Home)))
            .await;
        assert!(
            matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == b"\x1b[H")
        );
    }

    #[tokio::test]
    async fn terminal_line_history_recalls_restores_drafts_and_separates_command_history() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let key = |code| Event::Key(KeyEvent::from(code));
        let mut app = super::App::new(None, 23);
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        app.conn = Some(crate::telnet::Handle::for_test(tx));
        app.connected = true;
        app.mode = super::Mode::Session;
        for text in ["north", "south", "south", ""] {
            app.input = text.into();
            app.cursor = text.chars().count();
            app.on_terminal_event(key(KeyCode::Enter)).await;
            assert!(matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(_))));
        }
        assert_eq!(app.session_history.entries, ["north", "south"]);
        app.input = "unfinished 界".into();
        app.cursor = app.input.chars().count();
        for (code, expected) in [
            (KeyCode::Up, "south"),
            (KeyCode::Up, "north"),
            (KeyCode::Up, "north"),
            (KeyCode::Down, "south"),
            (KeyCode::Down, "unfinished 界"),
            (KeyCode::Down, "unfinished 界"),
        ] {
            app.on_terminal_event(key(code)).await;
            assert_eq!(app.input, expected);
            assert_eq!(app.cursor, expected.chars().count());
            assert_eq!(app.selection(), None);
        }
        assert!(rx.try_recv().is_err(), "recalling text never sends it");

        // Editing a recalled line makes it the new draft, including SLC edits.
        for (edit, expected) in [
            (KeyEvent::from(KeyCode::Char('!')), "south!"),
            (KeyEvent::from(KeyCode::Backspace), "sout"),
            (KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), ""),
            (KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL), ""),
        ] {
            app.on_terminal_event(key(KeyCode::Up)).await;
            app.on_terminal_event(Event::Key(edit)).await;
            assert_eq!(app.input, expected);
            app.on_terminal_event(key(KeyCode::Up)).await;
            assert_eq!(app.input, "south");
            app.on_terminal_event(key(KeyCode::Down)).await;
            assert_eq!(app.input, expected);
        }
        app.on_terminal_event(key(KeyCode::Up)).await;
        app.command_history.push("help");
        app.open_command();
        app.on_terminal_event(key(KeyCode::Up)).await;
        assert_eq!(app.input, "help");
        app.on_terminal_event(key(KeyCode::Esc)).await;
        assert_eq!(app.input, "south");
        app.on_terminal_event(key(KeyCode::Up)).await;
        assert_eq!(app.input, "north");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn terminal_line_history_survives_new_connections_with_fresh_navigation() {
        let mut app = super::App::new(None, 23);
        app.session_history.push("north");
        app.session_history.push("south");
        assert_eq!(
            app.session_history.up("old draft").as_deref(),
            Some("south")
        );
        assert_eq!(app.session_history.up("").as_deref(), Some("north"));
        app.open("127.0.0.1".into(), 0, false);
        assert_eq!(app.session_history.up("").as_deref(), Some("south"));
        assert_eq!(app.session_history.down().as_deref(), Some(""));
        let mut fresh_app = super::App::new(None, 23);
        assert!(fresh_app.session_history.up("").is_none());
    }

    #[tokio::test]
    async fn terminal_line_history_records_completed_paste_lines_and_keeps_the_draft() {
        use crossterm::event::{Event, KeyCode, KeyEvent};
        let mut app = super::App::new(None, 23);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        app.conn = Some(crate::telnet::Handle::for_test(tx));
        app.connected = true;
        app.mode = super::Mode::Session;
        app.input = "say ".into();
        app.cursor = 4;
        app.on_paste("é界\r\none\ttwo\rtail".into()).await;
        assert_eq!(app.session_history.entries, ["say é界", "one\ttwo"]);
        assert!(
            matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == "say é界\r\none\ttwo\r\n".as_bytes())
        );
        assert_eq!(app.input, "tail");
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Up)))
            .await;
        assert_eq!(app.input, "one\ttwo");
        app.on_paste("!".into()).await;
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Up)))
            .await;
        assert_eq!(app.input, "one\ttwo");
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Down)))
            .await;
        assert_eq!(app.input, "one\ttwo!");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn terminal_line_history_ignores_passwords_and_leaves_character_arrows_remote() {
        use crate::telnet::{op_command, op_option};
        use crossterm::event::{Event, KeyCode, KeyEvent};
        let key = |code| Event::Key(KeyEvent::from(code));
        let mut app = super::App::new(None, 23);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        app.conn = Some(crate::telnet::Handle::for_test(tx));
        app.connected = true;
        app.mode = super::Mode::Session;
        app.session_history.push("look");
        app.vt.observe(&crate::telnet::Event::LineMode {
            active: true,
            mode: 1,
        });
        app.vt.observe(&crate::telnet::Event::Negotiation {
            command: op_command::WILL,
            option: op_option::ECHO,
        });
        app.input = "private value".into();
        app.cursor = app.input.chars().count();
        for code in [KeyCode::Up, KeyCode::Down] {
            app.on_terminal_event(key(code)).await;
            assert_eq!(app.input, "private value");
        }
        app.on_terminal_event(key(KeyCode::Enter)).await;
        assert!(
            matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == b"private value\r\n")
        );
        app.on_paste("pasted secret\n".into()).await;
        assert!(
            matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == b"pasted secret\r\n")
        );
        assert_eq!(app.session_history.entries, ["look"]);
        app.vt.observe(&crate::telnet::Event::Negotiation {
            command: op_command::WONT,
            option: op_option::ECHO,
        });
        app.on_terminal_event(key(KeyCode::Up)).await;
        assert_eq!(app.input, "look");
        app.on_terminal_event(key(KeyCode::Down)).await;
        assert!(
            app.input.is_empty(),
            "history must not stash a password draft"
        );
        app.vt.input_mode = Some(super::InputMode::Character);
        for (code, expected) in [(KeyCode::Up, b"\x1b[A"), (KeyCode::Down, b"\x1b[B")] {
            app.on_terminal_event(key(code)).await;
            assert!(
                matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == expected)
            );
        }
        assert_eq!(app.session_history.entries, ["look"]);
    }

    #[tokio::test]
    async fn terminal_line_submission_retains_selects_resends_and_replaces_text() {
        use crossterm::event::{Event, KeyCode, KeyEvent};
        let mut app = super::App::new(None, 23);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        app.conn = Some(crate::telnet::Handle::for_test(tx));
        app.connected = true;
        app.mode = super::Mode::Session;
        let text = "say e\u{301}界👩‍💻";
        app.input = text.into();
        app.cursor = text.chars().count();
        for _ in 0..3 {
            app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
                .await;
            assert!(
                matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == format!("{text}\r\n").as_bytes())
            );
            assert_eq!(app.input, text);
            assert_eq!(app.selection(), Some((0, text.chars().count())));
        }
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Char('n'))))
            .await;
        assert_eq!(app.input, "n");
        assert_eq!(app.selection(), None);
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
            .await;
        assert!(
            matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == b"n\r\n")
        );

        app.on_paste("south\nwest".into()).await;
        assert!(
            matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == b"south\r\n")
        );
        assert_eq!(app.input, "west");
        assert_eq!(app.selection(), None);
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
            .await;
        assert!(
            matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == b"west\r\n")
        );
        app.on_paste("look".into()).await;
        assert_eq!(app.input, "look");
        assert_eq!(app.selection(), None);
        assert!(rx.try_recv().is_err(), "an unfinished paste stays local");

        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
            .await;
        assert!(
            matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == b"look\r\n")
        );
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Backspace)))
            .await;
        assert!(app.input.is_empty());
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
            .await;
        assert!(
            matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == b"\r\n")
        );
        assert_eq!(app.selection(), None);
    }

    #[tokio::test]
    async fn terminal_line_submission_clears_passwords_and_keeps_encoding_failures() {
        use crate::telnet::{op_command, op_option};
        use crossterm::event::{Event, KeyCode, KeyEvent};
        let mut app = super::App::new(None, 23);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        app.conn = Some(crate::telnet::Handle::for_test(tx));
        app.connected = true;
        app.mode = super::Mode::Session;
        // RFC 1184 §2.2: EDIT and ECHO are independent; the local editor
        // must still clear a password when the server suppresses its echo.
        app.on_telnet_event(crate::telnet::Event::LineMode {
            active: true,
            mode: 1,
        })
        .await;
        app.on_telnet_event(crate::telnet::Event::Negotiation {
            command: op_command::WILL,
            option: op_option::ECHO,
        })
        .await;
        app.input = "private value".into();
        app.cursor = app.input.chars().count();
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
            .await;
        assert!(
            matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == b"private value\r\n")
        );
        assert!(app.input.is_empty());
        assert_eq!(app.cursor, 0);
        assert_eq!(app.selection(), None);
        assert!(!app.vt.transcript().contains("private value"));
        app.on_telnet_event(crate::telnet::Event::Negotiation {
            command: op_command::WONT,
            option: op_option::ECHO,
        })
        .await;
        assert!(app.input.is_empty());
        assert!(app.session_history.up("").is_none());

        app.vt.encoding = crate::terminal::Encoding::Cp437;
        app.input = "say 👩‍💻".into();
        app.cursor = 3;
        app.select_anchor = Some(1);
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
            .await;
        assert!(rx.try_recv().is_err());
        assert_eq!(app.input, "say 👩‍💻");
        assert_eq!(app.selection(), Some((1, 3)));
        assert!(app.status.contains("CP437"));
        assert!(app.session_history.up("").is_none());
    }

    #[tokio::test]
    async fn line_mode_paste_sends_completed_lines() {
        use crate::telnet;
        use tokio::sync::mpsc;
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.connected = true;
        let (tx, mut rx) = mpsc::channel(8);
        app.conn = Some(telnet::Handle::for_test(tx));
        app.input = String::from("say ");
        app.cursor = 4;
        app.on_paste(String::from("hello\nworld")).await;
        // The newline completed the first line, like typing Enter …
        let telnet::Command::Send(bytes) = rx.recv().await.unwrap() else {
            panic!("expected a Send");
        };
        assert_eq!(bytes, b"say hello\r\n".to_vec());
        // … and the remainder stays in the editor, unsent.
        assert_eq!(app.input, "world");
        assert_eq!(app.cursor, 5);
    }

    #[tokio::test]
    async fn terminal_command_escape_and_address_click_preserve_the_draft() {
        use crossterm::event::{Event, KeyCode, KeyEvent};
        let mut app = super::App::new(Some("example.test".into()), 23);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        app.conn = Some(crate::telnet::Handle::for_test(tx));
        app.connected = true;
        app.mode = super::Mode::Session;
        app.input = "unfinished command".into();
        app.cursor = 5;
        app.select_anchor = Some(0);
        app.open_command_with_address();
        assert_eq!(app.input, "example.test:23");
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Esc)))
            .await;
        assert_eq!(app.input, "unfinished command");
        assert_eq!(app.cursor, 5);
        assert_eq!(app.selection(), Some((0, 5)));
        app.toggle_command_mode();
        app.input = "status".into();
        app.cursor = 6;
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
            .await;
        assert_eq!(app.mode, super::Mode::Command);
        app.toggle_command_mode();
        assert_eq!(app.input, "unfinished command");
        assert_eq!(app.cursor, 5);
        assert_eq!(app.selection(), Some((0, 5)));
    }

    #[tokio::test]
    async fn terminal_full_input_queue_retains_enter_and_multiline_paste() {
        use crossterm::event::{Event, KeyCode, KeyEvent};
        let mut app = super::App::new(None, 23);
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(crate::telnet::Command::Send(b"busy".to_vec()))
            .unwrap();
        app.conn = Some(crate::telnet::Handle::for_test(tx));
        app.connected = true;
        app.mode = super::Mode::Session;
        app.input = "keep me".into();
        app.cursor = 7;
        app.select_anchor = Some(2);
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
            .await;
        assert_eq!(app.input, "keep me");
        assert_eq!(app.selection(), Some((2, 7)));
        assert!(app.status.contains("not sent"));
        app.on_paste("\nsecond\nthird".into()).await;
        assert_eq!(app.input, "keep me");
        assert_eq!(app.selection(), Some((2, 7)));
        assert!(app.status.contains("not sent"));
        assert!(!app.vt.transcript().contains("keep me"));
        assert!(app.session_history.up("").is_none());
    }

    #[tokio::test]
    async fn terminal_edit_keeps_untrapped_controls_until_enter() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut app = super::App::new(None, 23);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        app.conn = Some(crate::telnet::Handle::for_test(tx));
        app.connected = true;
        app.mode = super::Mode::Session;
        app.vt.observe(&crate::telnet::Event::LineMode {
            active: true,
            mode: 1,
        });
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )))
        .await;
        assert!(rx.try_recv().is_err());
        assert_eq!(app.input, "\x03");
        app.on_paste("👩‍💻".into()).await;
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Backspace)))
            .await;
        assert_eq!(
            app.input, "\x03",
            "erase removes a complete streamed emoji cluster"
        );
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
            .await;
        assert!(
            matches!(rx.try_recv(), Ok(crate::telnet::Command::Send(bytes)) if bytes == b"\x03\r\n")
        );
    }

    #[test]
    fn address_bar_names_the_target_until_a_telnet_session_opens() {
        // Before the first document commits, the address bar shows the target
        // being opened. A port belongs only to a telnet session: a URL or a
        // local path is not `host:23`.
        use ratatui::{Terminal, backend::TestBackend};
        let title = |app: &mut super::App| {
            let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
            terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..buffer.area.width)
                .map(|x| buffer[(x, 0)].symbol().to_string())
                .collect::<String>()
        };
        let mut app = super::App::new(Some("fixtures/x.html".into()), 23);
        let top = title(&mut app);
        assert!(top.contains("TRUST :: fixtures/x.html ▓"), "{top}");
        assert!(!top.contains(":23"), "{top}");
        app.host = Some("bbs.example".into());
        app.port = 2323;
        app.telnet_opened = true;
        let top = title(&mut app);
        assert!(top.contains("TRUST :: bbs.example:2323"), "{top}");
    }

    #[test]
    fn terminal_command_overlay_keeps_geometry_and_resize_paints_immediately() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = super::App::new(None, 23);
        app.connected = true;
        app.mode = super::Mode::Session;
        app.vt.input_mode = Some(super::InputMode::Character);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let size = app.vt.size();
        app.mode = super::Mode::Command;
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(app.vt.size(), size);
        terminal.backend_mut().resize(60, 20);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(app.vt.size(), (app.last_inner.1, app.last_inner.0));
        assert_ne!(app.vt.size(), size);
    }

    #[tokio::test]
    async fn gemini_sensitive_input_clears_on_cancel_mode_switch_and_submit() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        for code in [KeyCode::Esc, KeyCode::Tab, KeyCode::Enter] {
            let mut app = super::App::new(None, 23);
            app.last_inner = (80, 10);
            let url = crate::gemini::GeminiUrl::new("127.0.0.9", 1, "/password");
            app.on_gemini_response(crate::gemini::Response::new(url, 11, "Password".into()), 80);
            app.input = "private value".into();
            app.cursor = 13;
            app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)))
                .await;
            assert_eq!(app.input, "private value");
            app.on_terminal_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
                .await;
            assert!(app.input.is_empty());
            assert!(!app.masked_input);
            assert!(!app.status.contains("private"));
            assert!(app.active_history().up("").is_none());
            app.retire_fetch("test complete");
        }
    }

    #[test]
    fn gemini_streaming_reading_controls_and_saved_source_survive_stop() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (40, 10);
        let url = crate::gemini::GeminiUrl::new("example.org", 1965, "/document");
        let mut response = crate::gemini::Response::new(url, 20, "text/gemini".into());
        response.body = b"# First\n=> /a A long link label that spans many rows\n```chart\nABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz\n```\n## Second\n".to_vec();
        response.finished = false;
        app.on_gemini_response(response.clone(), 40);
        app.reply_view_action("alt", Some(true));
        app.on_gemini_response(response, 40);
        assert!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .gemini
                .as_ref()
                .unwrap()
                .show_alt
        );
        app.gemini_heading("2");
        assert_eq!(
            app.browser.as_ref().unwrap().doc.lines[app.browser.as_ref().unwrap().scroll].text,
            "Second"
        );
        app.retire_fetch("Incomplete reply: stopped");
        let doc = &app.browser.as_ref().unwrap().doc;
        assert!(!doc.gemini.as_ref().unwrap().controls.loading);
        assert!(
            doc.gemini
                .as_ref()
                .unwrap()
                .controls
                .notice
                .as_deref()
                .unwrap()
                .contains("stopped")
        );
        let source = doc.raw.clone();
        app.save_whois(None);
        assert_eq!(app.file_dialog.unwrap().offer.body, source);
    }

    #[test]
    fn gemini_sensitive_input_masks_the_prompt() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 10);
        let url = crate::gemini::GeminiUrl::parse("gemini://astro.test/pw").unwrap();
        app.on_gemini_response(
            crate::gemini::Response {
                url: url.clone(),
                status: 11,
                meta: String::from("Password"),
                body: Vec::new(),
                identity: false,
                identity_configured: false,
                identity_name: None,
                tls12: false,
                finished: true,
                notice: None,
                download: None,
                view: Default::default(),
            },
            80,
        );
        assert_eq!(app.mode, super::Mode::Search);
        assert!(app.masked_input, "status 11 is sensitive input");

        // Whatever is typed renders as bullets, never as the secret.
        app.input = String::from("hunter2");
        app.cursor = 7;
        let mut term = Terminal::new(TestBackend::new(80, 12)).unwrap();
        term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(!screen.contains("hunter2"), "the secret must not echo");
        assert!(screen.contains("•••••••"), "bullets stand in for it");
        assert!(screen.contains("SECRET"), "the prompt is labeled");

        // Plain status 10 input is NOT masked.
        app.on_gemini_response(
            crate::gemini::Response {
                url,
                status: 10,
                meta: String::from("Search term"),
                body: Vec::new(),
                identity: false,
                identity_configured: false,
                identity_name: None,
                tls12: false,
                finished: true,
                notice: None,
                download: None,
                view: Default::default(),
            },
            80,
        );
        assert!(!app.masked_input);
    }

    #[test]
    fn password_field_edit_masks_the_prompt() {
        let html = r#"
            <form method="POST" action="/login">
              <input type="text" name="user">
              <input type="password" name="pw" value="s3cret">
            </form>"#;
        let base = url::Url::parse("https://example.com/login").unwrap();
        let mut app = super::App::new(None, 23);
        app.last_inner = (60, 10);
        app.navigate_to(crate::http::parse(
            &base,
            "text/html",
            html.as_bytes(),
            60,
            0,
            &Default::default(),
        ));
        app.form_interact(0, 1);
        assert_eq!(app.mode, super::Mode::Search);
        assert!(app.masked_input, "a password field masks its editor");
        assert_eq!(app.input, "s3cret", "the value is still editable");

        // A plain text field is not masked (the flag re-arms per prompt).
        app.mode = super::Mode::Session;
        app.form_interact(0, 0);
        assert!(!app.masked_input);
    }

    #[test]
    fn a_bot_challenge_remains_a_renderable_navigation() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 10);
        let response = crate::http::Response {
            internal: None,
            service_client: None,
            url: url::Url::parse("https://www.imdb.com/list/ls123/").unwrap(),
            status: 202,
            status_text: String::new(),
            content_type: String::from("text/html"),
            headers: Vec::new(),
            blobs: None,
            // The challenge interstitial: an empty shell with no real content.
            body: b"<html><body><div id=\"challenge-container\"></div></body></html>".to_vec(),
            rendered: None,
            js: None,
            live: None,
            images: None,
            declarative_refresh: None,
            challenge: Some(String::from("AWS WAF (challenge)")),
            from_post: false,
            timing: None,
            referrer: String::new(),
            referrer_policy: None,
        };
        app.on_http_response(response, 60);
        assert!(
            app.browser.is_some(),
            "the challenge body remains renderable"
        );
        assert!(
            app.status.contains("HTTP 202")
                && app.status.contains("AWS WAF (challenge)")
                && !app.status.contains("can't pass"),
            "status keeps the challenge actionable: {}",
            app.status
        );
    }

    #[test]
    fn live_checkbox_and_radio_activation_queues_click_not_value_edit() {
        let mut app = super::App::new(None, 23);
        let url = url::Url::parse("https://example.com/").unwrap();
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            b"<form><input type=checkbox><input type=radio></form>",
            80,
            0,
            &Default::default(),
        ));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        for field in 0..2 {
            app.browser.as_mut().unwrap().doc.forms[0].fields[field].live_node = Some(42 + field);
            app.form_interact(0, field);
            assert!(
                matches!(rx.try_recv(), Ok(crate::js::PageCmd::Click(node)) if node == 42 + field)
            );
            assert!(
                !app.browser.as_ref().unwrap().doc.forms[0].fields[field].checked,
                "only the page actor may commit or cancel live checkedness"
            );
        }
        assert!(rx.try_recv().is_err());
    }

    async fn live_form_app(html: &str) -> super::App {
        let base = url::Url::parse("https://example.com/chat").unwrap();
        let mut app = super::App::new(None, 23);
        app.last_inner = (60, 10);
        let response = crate::http::Response {
            internal: None,
            service_client: None,
            url: base,
            status: 200,
            status_text: String::new(),
            content_type: String::from("text/html"),
            headers: Vec::new(),
            blobs: None,
            body: html.as_bytes().to_vec(),
            rendered: None,
            js: None,
            live: None,
            images: None,
            declarative_refresh: None,
            challenge: None,
            from_post: false,
            timing: None,
            referrer: String::new(),
            referrer_policy: None,
        };
        let response =
            crate::http::execute_js(response, app.last_inner, (8, 16), Default::default()).await;
        app.on_http_response(response, 60);
        app
    }

    #[tokio::test]
    async fn terminal_page_end_unloads_the_parked_document() {
        const DOCUMENT: &str = r#"<!doctype html><script defer src="/later.js"></script>
            <button onclick="
              const request = new XMLHttpRequest();
              request.open('GET', '/hold-actor', false);
              request.send();
            ">Hold the current actor</button>
            <script>
              addEventListener('unload', () => navigator.sendBeacon('/unloaded', 'done'));
            </script>"#;
        let (release_later, later) = tokio::sync::watch::channel(false);
        let (release_actor, actor) = tokio::sync::watch::channel(false);
        let server = crate::http::referer_server::Server::start_async(move |path| {
            let mut later = later.clone();
            let mut actor = actor.clone();
            async move {
                let (kind, body) = match path.as_str() {
                    "/page" => ("text/html", DOCUMENT),
                    "/later.js" => {
                        later.wait_for(|released| *released).await.unwrap();
                        ("text/javascript", "fetch('/late-script-ran');")
                    }
                    "/hold-actor" => {
                        actor.wait_for(|released| *released).await.unwrap();
                        ("text/plain", "ok")
                    }
                    _ => ("text/plain", "ok"),
                };
                (kind.into(), String::new(), body.as_bytes().to_vec())
            }
        })
        .await;
        let request = crate::http::Request::get(format!("{}/page", server.base).parse().unwrap());
        let response = crate::http::fetch(&request).await.unwrap();
        let mut app = super::App::new(None, 23);
        app.last_inner = (60, 10);
        let response =
            crate::http::execute_js(response, app.last_inner, (8, 16), Default::default()).await;
        assert!(response.js.as_ref().unwrap().before_dom_content_loaded);
        let node = response.rendered.as_ref().unwrap().focus_order[0];
        app.on_http_response(response, 60);
        let commands = app.live_page.as_ref().unwrap().cmds.clone();
        app.dispatch_click(node, false);
        server.wait_for(&["/hold-actor"]).await;

        app.drop_live_page();
        assert!(app.page_rx.is_none());
        release_actor.send(true).unwrap();
        server.wait_for(&["/unloaded"]).await;
        tokio::time::timeout(std::time::Duration::from_secs(10), commands.closed())
            .await
            .expect("unload ends the old actor before the deferred script is released");
        release_later.send(true).unwrap();
        assert!(server.referer("/late-script-ran").is_none());
    }

    #[tokio::test]
    async fn terminal_range_uses_a_track_and_step_keys_on_static_pages() {
        use crate::layout2::ItemKind;
        use crossterm::event::MouseButton::Left;
        use crossterm::event::{
            Event as TermEvent, KeyCode, KeyEvent, KeyModifiers, MouseEventKind,
        };
        let mut app = super::App::new(None, 23);
        app.last_inner = (60, 20);
        app.last_content_area = ratatui::layout::Rect::new(0, 1, 60, 20);
        let url = url::Url::parse("https://example.com/").unwrap();
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            br#"<style>html,body{margin:0} input{display:block;width:160px;height:16px}
            #vertical{writing-mode:vertical-rl;direction:rtl;width:16px;height:96px}</style>
            <input type=range name=size min=3 max=13 step=4 value=7>
            <input id=vertical type=range name=tall min=0 max=10 value=0>
            <input type=range name=disabled disabled value=20>"#,
            60,
            0,
            &Default::default(),
        ));
        let value = |app: &super::App, field: usize| {
            app.browser.as_ref().unwrap().doc.forms[0].fields[field]
                .value
                .clone()
        };
        app.mode = super::Mode::Session;
        let first = |item: &crate::layout2::Item| {
            item.link == Some(Link::Form { form: 0, field: 0 })
                && matches!(item.kind, ItemKind::Range(track) if !track.vertical)
        };
        let (x, y, selection) = item_point(&app, first);
        app.browser.as_mut().unwrap().sel_item = Some(selection);
        let inactive_frame = app.browser_frame_sig().unwrap();
        app.on_terminal_event(TermEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .await;
        assert_eq!(app.mode, super::Mode::Session);
        assert!(app.search_target.is_none());
        assert_eq!(app.adjusting_range().unwrap().name, "size");
        assert_ne!(app.browser_frame_sig(), Some(inactive_frame));
        for (key, expected) in [
            (KeyCode::Right, "11"),
            (KeyCode::Right, "11"),
            (KeyCode::Home, "3"),
            (KeyCode::Char('9'), "3"),
            (KeyCode::End, "11"),
            (KeyCode::Enter, "11"),
        ] {
            app.on_terminal_event(TermEvent::Key(KeyEvent::new(key, KeyModifiers::NONE)))
                .await;
            assert_eq!(value(&app, 0), expected);
        }
        assert!(app.adjusting_range().is_none());

        app.on_mouse_event(mouse(MouseEventKind::Down(Left), x, y));
        assert_eq!(value(&app, 0), "3");
        app.on_mouse_event(mouse(MouseEventKind::Drag(Left), 59, y + 1));
        app.on_mouse_event(mouse(MouseEventKind::Up(Left), 59, y + 1));
        assert_eq!(value(&app, 0), "11");
        assert!(app.range_adjustment.is_some());

        let (vx, vy, (row, item)) = item_point(
            &app,
            |item| matches!(item.kind, ItemKind::Range(track) if track.vertical && track.offset == 0),
        );
        let vertical = &app.browser.as_ref().unwrap().doc.rows[row].items[item];
        assert_eq!(vertical.text, "│");
        app.on_mouse_event(mouse(MouseEventKind::Down(Left), vx, vy));
        app.on_mouse_event(mouse(MouseEventKind::Up(Left), vx, vy));
        assert_eq!(value(&app, 1), "10", "RTL vertical maximum is at the top");
        app.on_terminal_event(TermEvent::Key(KeyEvent::new(
            KeyCode::Down,
            KeyModifiers::NONE,
        )))
        .await;
        assert_eq!(value(&app, 1), "9");

        let (dx, dy, _) = item_point(&app, |item| {
            matches!(item.link, Some(Link::Form { field: 2, .. }))
                && matches!(item.kind, ItemKind::Range(_))
        });
        app.on_mouse_event(mouse(MouseEventKind::Down(Left), dx, dy));
        app.on_mouse_event(mouse(MouseEventKind::Up(Left), dx, dy));
        assert_eq!(value(&app, 2), "20");
        assert!(app.adjusting_range().is_none());
    }

    #[tokio::test]
    async fn terminal_access_key_delivers_cancellable_commands_and_a_key_release() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut app = live_form_app(
            r#"
            <button accesskey="b" type=button id=press>Press</button>
            <p id=report></p><script>
            let n=0;
            const report=document.getElementById("report");
            document.getElementById("press").onclick=()=>++n;
            document.addEventListener("keydown",e=>e.preventDefault(),{once:true});
            document.addEventListener("keyup",e=>{
                report.textContent = "released-"+n+"-"+(e.altKey&&e.shiftKey);
            });
            </script>"#,
        )
        .await;
        app.mode = super::Mode::Session;
        for count in 0..2 {
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::Char('B'),
                KeyModifiers::ALT | KeyModifiers::SHIFT,
            )))
            .await;
            wait_for_rendered_text(&mut app, &format!("released-{count}-true")).await;
        }
    }

    #[tokio::test]
    async fn terminal_range_respects_live_pointer_and_keyboard_defaults() {
        use crate::layout2::ItemKind;
        use crossterm::event::MouseButton::Left;
        use crossterm::event::{
            Event as TermEvent, KeyCode, KeyEvent, KeyModifiers, MouseEventKind,
        };
        let mut app = live_form_app(r#"
            <style>html,body{margin:0} input{display:block;width:160px;height:16px}</style>
            <input id=slider type=range min=3 max=13 step=4 value=7>
            <p id=events></p>
            <script>
            const control = document.getElementById('slider');
            const events = document.getElementById('events');
            let blockPointer = true, blockKey = true;
            control.addEventListener('pointerdown', e => {
              if (blockPointer) { blockPointer = false; e.preventDefault(); events.textContent += ' blocked-pointer'; }
            });
            control.addEventListener('keydown', e => {
              if (blockKey) { blockKey = false; e.preventDefault(); events.textContent += ' blocked-key'; }
            });
            for (const type of ['input', 'change']) {
              control.addEventListener(type, e => events.textContent += ' ' + e.type + control.value + e.isTrusted);
            }
            </script>
        "#).await;
        app.mode = super::Mode::Session;
        app.last_content_area = ratatui::layout::Rect::new(0, 1, 60, 10);
        let (x, y, (row, item)) = item_point(&app, |item| matches!(item.kind, ItemKind::Range(_)));
        let last = x + app.browser.as_ref().unwrap().doc.rows[row].items[item].width - 1;
        app.on_mouse_event(mouse(MouseEventKind::Down(Left), x, y));
        app.on_mouse_event(mouse(MouseEventKind::Up(Left), x, y));
        wait_for_rendered_text(&mut app, "blocked-pointer").await;
        assert_eq!(app.adjusting_range().unwrap().value, "7");

        app.on_mouse_event(mouse(MouseEventKind::Down(Left), last, y));
        app.on_mouse_event(mouse(MouseEventKind::Up(Left), last, y));
        wait_for_rendered_text(&mut app, "change11true").await;
        assert_eq!(app.adjusting_range().unwrap().value, "11");
        assert_eq!(app.mode, super::Mode::Session);

        let left = TermEvent::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.on_terminal_event(left.clone()).await;
        wait_for_rendered_text(&mut app, "blocked-key").await;
        assert_eq!(app.adjusting_range().unwrap().value, "11");
        app.on_terminal_event(left).await;
        wait_for_rendered_text(&mut app, "input7true").await;
        assert_eq!(app.adjusting_range().unwrap().value, "7");
        app.on_terminal_event(TermEvent::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        )))
        .await;
        wait_for_rendered_text(&mut app, "change7true").await;
        assert!(app.adjusting_range().is_none());
        assert!(app.search_target.is_none());
    }

    async fn wait_for_rendered_text(app: &mut super::App, expected: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !app
                .browser
                .as_ref()
                .unwrap()
                .doc
                .rows
                .iter()
                .flat_map(|row| &row.items)
                .any(|item| item.text.contains(expected))
            {
                drain_page_event(app).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("terminal page never displayed {expected:?}"));
    }

    #[tokio::test]
    async fn live_nested_contenteditable_click_opens_terminal_editor() {
        // HTML #editing-host / #click-focusable: preserving the editor's
        // authored block children must not discard its editing interaction.
        let template = r#"
          <style>html,body{margin:0}#editor{position:POSITION;left:80px;top:48px;width:320px;height:48px}
          #editor p{margin:0;line-height:32px}#editor p:before{content:attr(data-placeholder)}</style>
          <div id=editor contenteditable=true><p data-placeholder="Ask anything"><br></p></div>
          <script>document.getElementById('editor').addEventListener('input', () => {});</script>"#;
        for position in ["fixed", "relative"] {
            let mut app = live_form_app(&template.replace("POSITION", position)).await;
            app.last_content_area = ratatui::layout::Rect::new(0, 0, 60, 10);
            let doc = &app.browser.as_ref().unwrap().doc;
            let targets: Vec<_> = doc
                .rows
                .iter()
                .enumerate()
                .flat_map(|(r, row)| row.items.iter().map(move |item| (0, r as u16, item)))
                .chain(doc.fixed.iter().flat_map(|f| {
                    f.rows.iter().enumerate().flat_map(move |(r, row)| {
                        row.items
                            .iter()
                            .map(move |item| (f.col, f.row + r as u16, item))
                    })
                }))
                .filter(|(_, _, item)| matches!(item.link, Some(Link::Form { .. })))
                .map(|(x, y, item)| (x + item.col + item.width - 1, y + item.height.max(1) - 1))
                .collect();
            assert!(
                targets.len() >= 2,
                "both placeholder text and empty editor box need editing actions"
            );
            for (x, y) in targets {
                app.mode = super::Mode::Session;
                app.on_mouse_event(mouse(
                    crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                    x,
                    y,
                ));
                assert!(
                    app.mode == super::Mode::Search,
                    "{position} editor click at {x},{y} must open editing, not only dispatch a page click"
                );
            }
        }
    }

    #[tokio::test]
    async fn fixed_only_live_button_click_uses_layout_hit_testing() {
        let html = r#"
          <style>html,body{margin:0}#overlay{position:fixed;left:0;top:0;width:480px;height:160px;background:#111;color:white}button{display:block;margin:24px;width:240px;height:40px}</style>
          <div id="overlay"><button id="ok">Accept All</button></div>
          <script>
            document.getElementById('ok').addEventListener('click', () => {
              document.getElementById('overlay').remove();
              document.body.setAttribute('data-done', 'yes');
            });
          </script>"#;
        let mut app = live_form_app(html).await;
        app.mode = super::Mode::Session;
        app.last_content_area = ratatui::layout::Rect::new(0, 0, 60, 10);
        let fixed = app.browser.as_ref().unwrap().doc.fixed.clone();
        let target = fixed
            .iter()
            .enumerate()
            .find_map(|(fi, f)| {
                f.rows.iter().enumerate().find_map(|(r, row)| {
                    row.items.iter().enumerate().find_map(|(i, it)| {
                        it.text
                            .contains("Accept All")
                            .then_some((fi, r, i, it.col, it.width))
                    })
                })
            })
            .expect("accept fixed item");
        let (_fi, r, _i, col, width) = target;
        let x = col + width.max(1) / 2;
        let y = r as u16;
        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            x,
            y,
        ));
        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            x,
            y,
        ));
        // The page actor hit-tests the press and release and runs the click.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !app.browser.as_ref().unwrap().doc.fixed.is_empty() {
                drain_page_event(&mut app).await;
            }
        })
        .await
        .expect("the click removed the overlay");
    }

    #[tokio::test]
    async fn fixed_nested_action_button_hides_its_dialog() {
        let html = r#"
          <style>html,body{margin:0}#sheet{position:fixed;left:0;top:0;width:480px;height:160px;background:#111;color:white}button{display:block;margin:24px;width:240px;height:40px}</style>
          <div id="sheet"><button id="ok"><span>Accept All<ac-call></ac-call></span></button></div>
          <script>
            class AcCall extends HTMLElement {
              connectedCallback() {
                const trigger = this.parentElement && this.parentElement.closest('button');
                trigger.addEventListener('click', () => document.querySelector('#sheet').hide());
                this.remove();
              }
            }
            customElements.define('ac-call', AcCall);
            document.querySelector('#sheet').hide = function() { this.remove(); };
          </script>"#;
        let mut app = live_form_app(html).await;
        app.mode = super::Mode::Session;
        app.last_content_area = ratatui::layout::Rect::new(0, 0, 60, 10);
        let fixed = app.browser.as_ref().unwrap().doc.fixed.clone();
        let target = fixed
            .iter()
            .enumerate()
            .find_map(|(fi, f)| {
                f.rows.iter().enumerate().find_map(|(r, row)| {
                    row.items.iter().enumerate().find_map(|(i, it)| {
                        it.text
                            .contains("Accept All")
                            .then_some((fi, r, i, it.col, it.width))
                    })
                })
            })
            .expect("nested accept button");
        let (_fi, r, _i, col, width) = target;
        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            col + width.max(1) / 2,
            r as u16,
        ));
        app.on_mouse_event(mouse(
            crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            col + width.max(1) / 2,
            r as u16,
        ));
        // The page actor hit-tests the press and release and runs the click.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !app.browser.as_ref().unwrap().doc.fixed.is_empty() {
                drain_page_event(&mut app).await;
            }
        })
        .await
        .expect("the click hid the dialog");
    }

    /// Apply the page's events up to its next answer; what it reports in
    /// passing (title, sound, edits, listeners) is applied on the way.
    async fn drain_page_event(app: &mut super::App) {
        loop {
            let evt = app
                .page_rx
                .as_mut()
                .expect("live page receiver")
                .recv()
                .await
                .expect("page event");
            let informational = matches!(
                evt,
                crate::js::PageEvt::Title(_)
                    | crate::js::PageEvt::Audible(_)
                    | crate::js::PageEvt::UserEdits(_)
                    | crate::js::PageEvt::BeforeUnloadListeners(_)
            );
            app.on_page_evt(evt);
            if !informational {
                break;
            }
        }
    }

    /// A live SPA's anchor with a click listener becomes a `JsClick` marker
    /// that normally routes through the page actor. If the engine is gone
    /// (it died during load — e.g. a runaway script tripped the iteration
    /// limit), following such a link must FALL BACK to navigating its real
    /// href (progressive enhancement, what a browser does when JS is
    /// unavailable) instead of dead-ending on "scripts are no longer
    /// running". archive.org/details is the live case: most of its links are
    /// listener-wrapped anchors with real `/search.php?...` hrefs.
    #[tokio::test]
    async fn dead_engine_click_falls_back_to_navigating_the_href() {
        let mut app = live_form_app(
            r#"<a href="/next" onclick="window.x=1">go</a><button onclick="void 0">b</button><script>window.y=1</script>"#,
        )
        .await;
        assert!(app.live_page.is_some(), "page started live");
        // Select the anchor — wrapped as a JsClick carrying href "/next".
        let sel = {
            let g = app.browser.as_ref().unwrap();
            g.doc.rows.iter().enumerate().find_map(|(r, row)| {
                row.items.iter().enumerate().find_map(|(i, it)| {
                    matches!(&it.link, Some(Link::JsClick { href, .. }) if href.contains("next"))
                        .then_some((r, i))
                })
            })
        }
        .expect("the listener-bound anchor became a JsClick with its href");
        app.browser.as_mut().unwrap().sel_item = Some(sel);
        // The engine dies (what the RuntimeLimit panic does to the actor).
        app.drop_live_page();
        assert!(app.live_page.is_none());
        // Following it now navigates the href instead of dead-ending.
        app.browser_follow();
        assert!(
            app.loading(),
            "dead-engine click kicked off a navigation (status: {})",
            app.status
        );
        assert!(
            app.status.contains("/next"),
            "navigated to the anchor's href: {}",
            app.status
        );
        assert!(
            !app.status.contains("no longer running"),
            "did not dead-end: {}",
            app.status
        );
    }

    #[tokio::test]
    async fn live_form_field_edits_through_the_page_actor() {
        let html = r#"
            <form method="POST" action="/chat">
              <input type="hidden" name="session" value="cafe123">
              <input id="msg" type="text" name="msg" placeholder="Type a message...">
              <button type="submit">Send</button>
            </form>
            <p id="out"></p>
            <script>
              const msg = document.getElementById('msg');
              const out = document.getElementById('out');
              const log = [];
              msg.addEventListener('input', () => log.push('input:' + msg.value));
              msg.addEventListener('change', () => { log.push('change:' + msg.value); out.textContent = log.join('|'); });
            </script>"#;
        let mut app = live_form_app(html).await;
        assert!(app.live_page.is_some(), "scripted form stays live");
        select_item(&mut app, |it| {
            it.link == Some(Link::Form { form: 0, field: 1 })
        });
        app.browser_follow();
        assert_eq!(app.mode, super::Mode::Search);
        app.run_search("hello live");
        assert!(app.page_busy, "edit dispatched to page actor");
        // Focusing the control can publish its focus outline before the edit.
        wait_for_rendered_text(&mut app, "input:hello live|change:hello live").await;
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.doc.forms[0].fields[1].value, "hello live");
    }

    #[tokio::test]
    async fn live_form_prevented_submit_updates_without_http_fetch() {
        let html = r#"
            <form method="POST" action="/chat">
              <input id="msg" type="text" name="msg" value="hi">
              <button type="submit">Send</button>
            </form>
            <p id="out"></p>
            <script>
              const form = document.querySelector('form');
              form.addEventListener('submit', (event) => {
                event.preventDefault();
                document.getElementById('out').textContent = 'handled:' + form.querySelector('input').value + ':' + event.submitter.textContent;
              });
            </script>"#;
        let mut app = live_form_app(html).await;
        let submit = app.browser.as_ref().unwrap().doc.forms[0]
            .fields
            .iter()
            .position(|f| f.kind == crate::doc::FieldKind::Submit)
            .expect("submit field");
        select_item(&mut app, move |it| {
            it.link
                == Some(Link::Form {
                    form: 0,
                    field: submit,
                })
        });
        app.browser_follow();
        assert!(app.page_busy, "submit dispatched to page actor");
        drain_page_event(&mut app).await;
        assert!(app.fetch_rx.is_none(), "preventDefault blocked HTTP submit");
        assert!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .rows
                .iter()
                .flat_map(|r| &r.items)
                .any(|it| it.text.contains("handled:hi:Send")),
            "submit handler result rendered"
        );
    }

    /// Regression: a live update that introduces an image (mounted AFTER
    /// first paint) must start the image pipeline for it. archive.org's
    /// collection tiles are `services/img/<id>` raster thumbnails fetched
    /// post-DOMContentLoaded — they arrive in the FILLED render via the
    /// live channel, not on the initial-load path. Here a `setTimeout(0)`
    /// (fires during settle) mounts an `<img>`, so the shell has no image
    /// but the fill does; `replace_live_doc` must kick off the decode or
    /// the tile stays alt text forever.
    #[tokio::test]
    async fn live_update_loads_images_mounted_after_first_paint() {
        let html = r#"
            <button onclick="void 0">menu</button>
            <div id="grid"></div>
            <script>
              setTimeout(function () {
                var img = document.createElement('img');
                img.src = 'tile.png';
                img.alt = 'tile';
                document.getElementById('grid').appendChild(img);
              }, 0);
            </script>"#;
        let mut app = live_form_app(html).await;
        assert!(app.live_page.is_some(), "clickable page stays live");
        // The shell painted first, before the setTimeout fired — no image
        // yet, so the initial-load path started no batch.
        assert!(app.imgs_in_flight.is_empty(), "shell carried no images");
        // Drain renders up to the filled one the settle (setTimeout) produced: a
        // rendering opportunity may come before the timer's task.
        let mounted = |app: &super::App| {
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .image_urls
                .iter()
                .any(|u| u.ends_with("tile.png"))
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while !mounted(&app) {
                drain_page_event(&mut app).await;
            }
        })
        .await;
        let g = app.browser.as_ref().unwrap();
        assert!(
            g.doc.image_urls.iter().any(|u| u.ends_with("tile.png")),
            "filled render carries the mounted tile image: {:?}",
            g.doc.image_urls
        );
        assert!(
            !app.imgs_in_flight.is_empty(),
            "the live update kicked off the image pipeline for the new tile"
        );
    }

    #[tokio::test]
    async fn live_lazy_image_waits_for_its_viewport_band() {
        let html = r#"
            <button onclick="void 0">menu</button>
            <div style="height:5000px">spacer</div>
            <img loading="lazy" src="far-tile.png" width="320" height="180" alt="far tile">
        "#;
        let mut app = live_form_app(html).await;
        let deferred = app.browser.as_ref().unwrap().doc.deferred_images.clone();
        assert_eq!(deferred.len(), 1, "the actor retained one deferred image");
        assert!(
            app.imgs_in_flight.is_empty(),
            "an off-screen lazy image must not keep initial loading alive"
        );

        let cell_h = f32::from(app.picker.font_size().height.max(1));
        app.browser.as_mut().unwrap().scroll = (deferred[0].rect.y / cell_h) as usize;
        app.start_visible_lazy_image_loads();
        assert!(
            app.imgs_in_flight
                .iter()
                .any(|url| url.ends_with("far-tile.png")),
            "approaching the image resumes its fetch"
        );
        app.abort_image_loads();
    }

    #[test]
    fn the_js_error_badge_counts_distinct_errors_not_occurrences() {
        // The live engine runs at rest, so a page whose data is gated behind a bot
        // wall re-attempts (and re-throws the same error) every tick. The badge must
        // count DISTINCT errors, not occurrences — otherwise one recurring problem
        // reads as a climbing `JS:30!` that overstates how many things are wrong.
        let mut app = super::App::new(None, 23);
        for _ in 0..6 {
            app.on_page_evt(crate::js::PageEvt::Trouble(vec![
                "timer: unknown value".to_string(),
            ]));
        }
        assert_eq!(
            app.page_js_errors.len(),
            1,
            "the same error six times is one distinct problem"
        );
        assert!(
            app.status.contains("JS:1!"),
            "badge shows the distinct count: {}",
            app.status
        );
        // A genuinely different error increments the distinct count.
        app.on_page_evt(crate::js::PageEvt::Trouble(vec![
            "timer: something else".to_string(),
        ]));
        assert_eq!(app.page_js_errors.len(), 2);
        assert!(app.status.contains("JS:2!"), "{}", app.status);
    }

    /// Build a tall laid-out HTTP browser fixture: a `/top` link, then `filler`
    /// short paragraphs (so the doc far exceeds the 10-row viewport).
    fn tall_browser_app(filler: usize) -> (super::App, String) {
        let url = url::Url::parse("https://example.com/p").unwrap();
        let mut body = String::from(r#"<body><a href="/top">top link</a>"#);
        for i in 0..filler {
            body += &format!("<p>line {i}</p>");
        }
        body += "</body>";
        let doc = crate::http::parse(
            &url,
            "text/html",
            body.as_bytes(),
            60,
            0,
            &Default::default(),
        );
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (60, 10);
        app.browser = Some(super::BrowserView {
            doc,
            selected: None,
            sel_item: None,
            sel_fixed: None,
            scroll: 0,
            history: Vec::new(),
            forward: Vec::new(),
        });
        (app, body)
    }

    #[tokio::test]
    async fn an_autonomous_rerender_keeps_a_scrolled_away_view() {
        // Now that the engine runs at rest, a timer/animation re-renders the
        // live doc on its own. Such an autonomous update must NOT drag the
        // viewport back to a selection the user scrolled away from — their
        // scroll is sacred (else a background timer makes the page unreadable,
        // snapping to the selection every frame).
        let (mut app, body) = tall_browser_app(50);
        let height = 10usize;
        {
            let g = app.browser.as_mut().unwrap();
            g.sel_item = super::App::http_first_visible_item(g, height);
            assert!(
                g.sel_item.is_some_and(|(r, _)| r < height),
                "the top link is selected and on-screen at load"
            );
            // The user wheel-scrolls far down; the selection is now off-screen.
            g.scroll = 30;
        }
        // A real user scroll records its intent (the run-loop tail does this);
        // mirror it here since the test pokes `scroll` directly.
        app.scroll_intent = 30;
        // A timer tick re-renders with unchanged content.
        app.replace_live_doc(body.into_bytes());
        assert_eq!(
            app.browser.as_ref().unwrap().scroll,
            30,
            "the user's scroll survived the autonomous re-render"
        );
    }

    #[tokio::test]
    async fn an_autonomous_rerender_does_not_pop_a_selection_onto_a_link() {
        // Mouse mode, nothing hovered: there is NO selection — even though a
        // link sits in the viewport (`tall_browser_app` puts `/top` at row 0,
        // scroll 0, so it's on-screen). A live timer/anim re-render must leave
        // the selection empty: it must NOT pop one onto that visible link (the
        // bug — `http_first_visible_item` would have found it and grabbed it).
        let (mut app, body) = tall_browser_app(50);
        {
            let g = app.browser.as_ref().unwrap();
            assert!(g.sel_item.is_none(), "no link is selected to begin with");
            assert!(
                super::App::http_first_visible_item(g, 10).is_some(),
                "a link IS visible in the viewport (so the old fallback would fire)"
            );
        }
        app.replace_live_doc(body.into_bytes());
        let g = app.browser.as_ref().unwrap();
        assert!(
            g.sel_item.is_none(),
            "the autonomous re-render left the selection empty (got {:?})",
            g.sel_item
        );
        assert_eq!(g.scroll, 0, "the scroll position survived untouched");
    }

    #[tokio::test]
    async fn an_update_recenters_a_selection_it_pushed_off_screen() {
        // The complement: when the selection WAS visible and an update inserts
        // content above it (shoving it off-screen), the viewport follows so it
        // stays in view. Proves the narrowed re-center still fires when it should.
        let (mut app, _) = tall_browser_app(50);
        let height = 10usize;
        {
            let g = app.browser.as_mut().unwrap();
            g.sel_item = super::App::http_first_visible_item(g, height);
            // scroll stays 0 — the selected top link is visible.
        }
        assert!(
            app.browser
                .as_ref()
                .unwrap()
                .sel_item
                .is_some_and(|(r, _)| r < height)
        );
        // The update prepends 30 lines above the link, pushing it below the fold.
        let mut updated = String::from("<body>");
        for i in 0..30 {
            updated += &format!("<p>before {i}</p>");
        }
        updated += r#"<a href="/top">top link</a>"#;
        for i in 0..50 {
            updated += &format!("<p>after {i}</p>");
        }
        updated += "</body>";
        app.replace_live_doc(updated.into_bytes());
        let g = app.browser.as_ref().unwrap();
        assert!(
            g.scroll > 0,
            "the viewport followed the selection the update pushed off-screen (scroll={})",
            g.scroll
        );
        let (r, _) = g.sel_item.expect("selection re-found after the update");
        assert!(
            r >= g.scroll && r < g.scroll + height,
            "the re-found selection {r} is visible in [{}, {})",
            g.scroll,
            g.scroll + height
        );
    }

    #[tokio::test]
    async fn a_transient_shrink_restores_scroll_when_the_doc_grows_back() {
        // The infinite-scroll judder (archive.org "every time"): a living page
        // momentarily SHRINKS — it paints a short "Searching…" placeholder — and
        // then refills. The reader's scroll must not pop PERMANENTLY: it can only
        // clamp for the placeholder frame (the doc is genuinely shorter then) and
        // must be RESTORED when the content grows back. The old code kept the
        // shrink-clamped row index, so the view settled at the top forever.
        let (mut app, body) = tall_browser_app(50); // ~51 rows, viewport 10
        let height = 10usize;
        {
            let g = app.browser.as_mut().unwrap();
            g.sel_item = None; // a pure wheel scroll, no selection
            g.scroll = 30; // the user scrolled well down
        }
        // A real wheel scroll records the intent (the run-loop tail does this);
        // the test pokes `scroll` directly, so mirror it.
        app.scroll_intent = 30;

        // The page blanks to a tiny placeholder, shorter than the viewport.
        app.replace_live_doc(b"<body><p>loading</p></body>".to_vec());
        {
            let g = app.browser.as_ref().unwrap();
            let max = g.doc.rows.len().saturating_sub(height);
            assert!(
                g.scroll <= max,
                "the display scroll is clamped to the shrunken content (scroll={}, max={max})",
                g.scroll
            );
        }

        // The page refills with the original content; the reader returns to place.
        app.replace_live_doc(body.into_bytes());
        assert_eq!(
            app.browser.as_ref().unwrap().scroll,
            30,
            "scroll was restored to the reader's intent after the regrow"
        );
    }

    #[tokio::test]
    async fn form_submits_via_the_button_item() {
        let mut app = chat_app();
        // Fill the message, then press the Send button item.
        select_item(&mut app, |it| {
            it.link == Some(Link::Form { form: 0, field: 1 })
        });
        app.browser_follow();
        app.mode = super::Mode::Search;
        app.run_search("hi talkie");
        // The submit control is the button (field 2 in the chat form).
        let submit = app.browser.as_ref().unwrap().doc.forms[0]
            .fields
            .iter()
            .position(|f| f.kind == crate::doc::FieldKind::Submit)
            .expect("a submit control");
        select_item(&mut app, move |it| {
            it.link
                == Some(Link::Form {
                    form: 0,
                    field: submit,
                })
        });
        app.browser_follow();
        // A POST fetch to the form action is now in flight (hidden +
        // typed fields encoded).
        assert!(app.loading(), "submit kicked off a fetch");
    }

    /// Render a grid of `object-fit:contain` tile images (archive.org's
    /// collection tiles) to a TestBackend and assert it doesn't panic. The
    /// abort on `/details/<id>` is in the render path (layout + JS are
    /// clean): the contain-fit change makes the (now shorter) covers fit the
    /// viewport, so render_inline_images actually draws them.
    #[tokio::test]
    async fn rendering_a_grid_of_contain_tile_images_does_not_panic() {
        use ratatui::{Terminal, backend::TestBackend};
        // A real raster "cover" (landscape, like a librivox cover).
        let cover = image::RgbImage::from_fn(140, 90, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 90])
        });
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(cover)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        // A wrapping grid of tiles, each: <a> → contain cover + title.
        let mut tiles = String::new();
        for i in 0..18 {
            tiles.push_str(&format!(
                r#"<a href="/d{i}"><div style="display:flex;height:16rem;justify-content:center">
                   <img src="/c{i}.png" style="width:100%;height:100%;object-fit:contain"></div>
                   <h3>Tile {i}</h3></a>"#
            ));
        }
        let html =
            format!(r#"<body><div style="display:flex;flex-wrap:wrap">{tiles}</div></body>"#);
        let base = url::Url::parse("https://ex.com/").unwrap();
        let mut images = crate::layout2::ImageSizes::new();
        for i in 0..18 {
            images.insert(format!("https://ex.com/c{i}.png"), (140, 90));
        }

        let mut app = super::App::new(None, 23);
        // A few viewport sizes incl. a narrow single-column one (her shot).
        for (w, h) in [(90u16, 40u16), (44, 30), (38, 50)] {
            app.last_inner = (w.saturating_sub(2), h.saturating_sub(5));
            app.image_protocols.clear();
            let doc = crate::http::parse(
                &base,
                "text/html; charset=utf-8",
                html.as_bytes(),
                app.last_inner.0 as usize,
                0,
                &images,
            );
            app.navigate_to(doc);
            // Encode a protocol for every laid-out image item, the way
            // sync_image_encodes → on_enc would before a draw.
            let keys: Vec<super::EncKey> = app
                .browser
                .as_ref()
                .unwrap()
                .doc
                .rows
                .iter()
                .flat_map(|r| &r.items)
                .filter_map(|it| it.image.as_deref().map(|u| super::EncKey::for_item(u, it)))
                .collect();
            for key in keys {
                if app.image_protocols.contains_key(&key) {
                    continue;
                }
                let (image, _) = crate::img::decode(&png).unwrap();
                let size = ratatui::layout::Size::new(key.w, key.h);
                if let Ok(proto) =
                    crate::img::encode_sliced(&app.picker, image, size, key.crop, key.pixelated)
                {
                    app.image_protocols.insert(key, proto);
                }
            }
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
            // Scroll through and redraw — encodes/areas shift as tiles enter.
            for _ in 0..6 {
                app.browser.as_mut().unwrap().scroll += 4;
                term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
            }
        }
    }

    #[test]
    fn steam_navigation_survives_ten_terminal_framebuffer_paints() {
        use std::{
            io::{self, Write},
            sync::{Arc, Mutex},
        };

        use ratatui::{
            Terminal, TerminalOptions, Viewport, backend::CrosstermBackend, layout::Rect,
        };

        #[derive(Clone, Default)]
        struct SharedBytes(Arc<Mutex<Vec<u8>>>);

        impl Write for SharedBytes {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        const HTML: &str = r#"<body style="margin:0;font:14px/20px Arial,sans-serif">
          <div style="height:40px"></div>
          <nav style="margin-left:42px;display:flex;gap:18px">
            <a style="width:60px;overflow:hidden;white-space:nowrap">Browse</a>
            <a style="width:150px;overflow:hidden;white-space:nowrap">Recommendations</a>
            <a style="width:100px;overflow:hidden;white-space:nowrap">Categories</a>
            <a style="width:80px;overflow:hidden;white-space:nowrap">Hardware</a>
            <a style="width:120px;overflow:hidden;white-space:nowrap">Ways to Play</a>
            <a style="width:160px;overflow:hidden;white-space:nowrap">Special Sections</a>
          </nav>
        </body>"#;

        const ARROW: &str = "https://store.steampowered.com/dropdown-arrow.png";
        let url = url::Url::parse("https://store.steampowered.com/").unwrap();
        let parse = |columns| {
            let mut doc = crate::http::parse_terminal(
                &url,
                "text/html; charset=utf-8",
                HTML.as_bytes(),
                columns,
                18,
                (10, 20),
                &crate::layout2::ImageSizes::new(),
            );
            // Steam's delayed dropdown SVGs begin one raw cell before the end
            // of their labels after proportional CSS geometry is quantized.
            // `visual_columns` moves each atomic icon after the complete word;
            // the decoded-image pass must use that same placement.
            for label in ["Browse", "Recommendations", "Hardware"] {
                let (row_index, col, terminal_band) = doc
                    .rows
                    .iter()
                    .enumerate()
                    .find_map(|(row_index, row)| {
                        row.items
                            .iter()
                            .find(|item| item.text == label)
                            .map(|item| (row_index, item.col + item.width - 1, item.terminal_band))
                    })
                    .expect("fixture label");
                doc.rows[row_index].items.push(crate::layout2::Item {
                    image_clip: None,
                    col,
                    width: 2,
                    height: 1,
                    text: String::new(),
                    kind: crate::layout2::ItemKind::Image,
                    image: Some(String::from(ARROW)),
                    emph: crate::layout2::Emphasis::default(),
                    node: crate::layout2::NO_NODE,
                    link: None,
                    crop: false,
                    pixelated: false,
                    invisible: false,
                    terminal_band,
                });
                doc.rows[row_index].items.sort_by_key(|item| item.col);
            }
            doc
        };
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session;
        app.last_inner = (128, 18);
        app.navigate_to(parse(128));

        let output = SharedBytes::default();
        let mut terminal = Terminal::with_options(
            CrosstermBackend::new(output.clone()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 130, 20)),
            },
        )
        .unwrap();
        let mut displayed = super::new_vt(20, 130);
        let mut consumed = 0;
        for frame in 0..10 {
            if frame == 1 {
                terminal.resize(Rect::new(0, 0, 131, 20)).unwrap();
                displayed.resize(131, 20);
            }
            if frame == 2 {
                // Model the delayed live-page replacement which schedules the
                // repaint in the reported failure: same DOM contents, freshly
                // adapted terminal document at the resized viewport.
                app.browser.as_mut().unwrap().doc = parse(129);
            }
            if frame == 3 {
                // The first frames contain only the correctly placed reserved
                // cells. The bug appeared precisely when decode completed and
                // the image pass began painting those cells.
                let arrow = app
                    .browser
                    .as_ref()
                    .unwrap()
                    .doc
                    .rows
                    .iter()
                    .flat_map(|row| &row.items)
                    .find(|item| item.image.as_deref() == Some(ARROW))
                    .unwrap();
                let key = super::EncKey::for_item(ARROW, arrow);
                let (decoded, _) = crate::img::decode(&crate::img::red_png()).unwrap();
                let protocol = crate::img::encode_sliced(
                    &app.picker,
                    decoded,
                    ratatui::layout::Size::new(key.w, key.h),
                    key.crop,
                    key.pixelated,
                )
                .unwrap();
                app.image_protocols.insert(key, protocol);
            }
            terminal
                .draw(|framebuffer| crate::ui::draw(framebuffer, &mut app))
                .unwrap();
            let bytes = output.0.lock().unwrap();
            displayed.process(&bytes[consumed..]);
            consumed = bytes.len();
            let screen = displayed.screen().contents();
            for label in [
                "Browse",
                "Recommendations",
                "Categories",
                "Hardware",
                "Ways to Play",
                "Special Sections",
            ] {
                assert!(
                    screen.contains(label),
                    "frame {frame} framebuffer omitted {label:?}:\n{screen}"
                );
            }
        }
    }

    /// Replays an actual `script(1)` capture of TRust's Crossterm output into
    /// the same VT parser used by the application. This is intentionally a
    /// manual diagnostic because its input is a live terminal session:
    /// `TRUST_TTY_CAPTURE=/tmp/session.out TRUST_TTY_TIMING=/tmp/session.time`.
    #[test]
    #[ignore = "manual diagnostic, needs a script(1) output and timing log"]
    fn replay_ten_real_terminal_frames() {
        let capture = std::fs::read(std::env::var("TRUST_TTY_CAPTURE").unwrap()).unwrap();
        let timing = std::fs::read_to_string(std::env::var("TRUST_TTY_TIMING").unwrap()).unwrap();
        let (cols, rows) = std::env::var("TRUST_TTY_SIZE")
            .unwrap_or_else(|_| String::from("130x20"))
            .split_once('x')
            .map(|(cols, rows)| (cols.parse::<u16>().unwrap(), rows.parse::<u16>().unwrap()))
            .unwrap();
        let start = capture
            .windows(b"\x1b[?1049h".len())
            .position(|window| window == b"\x1b[?1049h")
            .expect("capture did not enter the alternate screen");
        let mut offset = start;
        let mut elapsed = 0.0f64;
        let mut terminal = super::new_vt(rows, cols);
        let mut frames = Vec::new();
        let mut navigation_at = None;
        let mut samples = Vec::new();
        let sample_times = [1.0, 5.0, 10.0];
        for line in timing.lines() {
            let mut fields = line.split_whitespace();
            if fields.next() != Some("O") {
                continue;
            }
            elapsed += fields.next().unwrap().parse::<f64>().unwrap();
            let count = fields.next().unwrap().parse::<usize>().unwrap();
            let end = offset + count;
            terminal.process(&capture[offset..end]);
            offset = end;
            let screen = terminal.screen().contents();
            if screen.contains("Browse") || screen.contains("Recommendations") {
                let navigation_at = *navigation_at.get_or_insert(elapsed);
                frames.push((elapsed, screen));
                if samples.len() < sample_times.len()
                    && elapsed - navigation_at >= sample_times[samples.len()]
                {
                    samples.push((elapsed - navigation_at, terminal.screen().clone()));
                }
            }
        }
        for (elapsed, screen) in &samples {
            eprintln!("SAMPLE +{elapsed:.3}s\n{}\n", screen.contents());
            let contents = screen.contents();
            for label in [
                "Browse",
                "Recommendations",
                "Categories",
                "Hardware",
                "Ways to Play",
                "Special Sections",
            ] {
                assert!(
                    contents.contains(label),
                    "live terminal sample +{elapsed:.3}s omitted {label:?}:\n{contents}"
                );
            }
            for row in 0..rows {
                let text = (0..cols)
                    .filter_map(|col| screen.cell(row, col))
                    .map(|cell| cell.contents())
                    .collect::<String>();
                if text.contains("Brows") || text.contains("Recommend") {
                    eprint!("row {row} cells:");
                    for col in 0..cols {
                        let Some(cell) = screen.cell(row, col) else {
                            continue;
                        };
                        if cell.has_contents() {
                            eprint!(
                                " {col}={:?}/fg={:?}/bg={:?}",
                                cell.contents(),
                                cell.fgcolor(),
                                cell.bgcolor()
                            );
                        }
                    }
                    eprintln!();
                }
            }
        }
        assert!(
            frames.len() >= 10,
            "only captured {} candidate frames",
            frames.len()
        );
        assert_eq!(
            samples.len(),
            sample_times.len(),
            "capture ended before +10s"
        );
    }

    #[tokio::test]
    async fn canvas_frames_supersede_each_other_without_blank_gaps() {
        use ratatui::layout::Size;
        // A canvas presents a new frame under a new key each time it changes.
        assert_eq!(
            super::canvas_frame_id("canvas:1f/7"),
            Some(("canvas:1f/", 7))
        );
        assert!(super::canvas_frame_id("https://ex.com/canvas:1/2").is_none());
        assert!(super::same_canvas("canvas:1f/7", "canvas:1f/9"));
        assert!(!super::same_canvas("canvas:1f/7", "canvas:2f/7"));
        let key = |url: &str| super::EncKey {
            url: url.to_string(),
            w: 4,
            h: 2,
            image_clip: None,
            crop: false,
            pixelated: false,
            tint: Some(super::svg_tint()),
        };
        let picker = ratatui_image::picker::Picker::halfblocks();
        let encode = || {
            let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
                8,
                8,
                image::Rgba([1, 2, 3, 255]),
            ));
            crate::img::encode_sliced(&picker, image, Size::new(4, 2), false, false).unwrap()
        };
        let mut app = super::App::new(None, 23);
        let (old, new) = (key("canvas:1f/7"), key("canvas:1f/9"));
        // While the newer frame encodes, the older one stays drawn.
        app.image_protocols.insert(old.clone(), encode());
        let drawn = super::protocol_entry(&app.image_protocols, &new).map(|(k, _)| k.url.clone());
        assert_eq!(drawn.as_deref(), Some("canvas:1f/7"));
        // Another canvas or another box never stands in.
        assert!(super::protocol_entry(&app.image_protocols, &key("canvas:2f/9")).is_none());
        assert!(
            super::protocol_entry(
                &app.image_protocols,
                &super::EncKey {
                    w: 5,
                    ..new.clone()
                }
            )
            .is_none()
        );
        // Its encode supersedes the older frame of the box.
        app.image_encoding.insert(new.clone());
        app.on_enc(super::EncMsg {
            key: new.clone(),
            protocol: Some(encode()),
            epoch: app.enc_epoch,
        });
        assert!(app.image_protocols.contains_key(&new));
        assert!(!app.image_protocols.contains_key(&old));
        // Decoded frames are megabytes: only a canvas's newest is kept.
        for generation in [7, 9] {
            app.on_img_load(super::ImgLoadMsg {
                url: format!("canvas:1f/{generation}"),
                decoded: Some(super::DecodedImage {
                    raw: crate::img::canvas_frame(1, 1, false, &[1, 2, 3, 255]),
                    intrinsic: (1, 1),
                    has_alpha: false,
                }),
            });
        }
        assert!(app.image_cache.contains_key("canvas:1f/9"));
        assert!(!app.image_cache.contains_key("canvas:1f/7"));
    }

    /// The core of the `SlicedProtocol` switch: a box encodes ONCE and every
    /// scroll position reuses it (the key is scroll-independent), so scrolling a
    /// tall image never re-encodes — and a box scrolled out of range is evicted
    /// so the cache stays bounded to the on-screen set.
    #[tokio::test]
    async fn scrolling_reuses_one_encode_and_evicts_when_out_of_range() {
        use ratatui::layout::Size;
        let png = crate::img::red_png();
        let (decoded, _) = crate::img::decode(&png).unwrap();
        let base = url::Url::parse("https://ex.com/").unwrap();
        let mut images = crate::layout2::ImageSizes::new();
        images.insert(
            "https://ex.com/banner.png".to_string(),
            (decoded.width(), decoded.height()),
        );
        // Image near the top, then a long column of text (> MAX_IMAGE_LOOKBACK
        // rows) so it can scroll entirely out of the encode scan range.
        let mut body = String::from(r#"<body><img src="/banner.png">"#);
        for i in 0..320 {
            body.push_str(&format!("<p>line {i}</p>"));
        }
        body.push_str("</body>");

        let mut app = super::App::new(None, 23);
        app.last_inner = (40, 12);
        let doc = crate::http::parse(
            &base,
            "text/html; charset=utf-8",
            body.as_bytes(),
            40,
            0,
            &images,
        );
        app.navigate_to(doc);
        // Seed the decoded cache + ONE box-keyed encode, as the pipeline would.
        app.image_cache.insert(
            "https://ex.com/banner.png".to_string(),
            super::DecodedImage {
                raw: png.clone().into(),
                intrinsic: (decoded.width(), decoded.height()),
                has_alpha: false,
            },
        );
        let key = app
            .browser
            .as_ref()
            .unwrap()
            .doc
            .rows
            .iter()
            .flat_map(|r| &r.items)
            .find_map(|it| it.image.as_deref().map(|u| super::EncKey::for_item(u, it)))
            .expect("an image item is laid out");
        let proto = crate::img::encode_sliced(
            &app.picker,
            decoded,
            Size::new(key.w, key.h),
            key.crop,
            key.pixelated,
        )
        .unwrap();
        app.image_protocols.insert(key.clone(), proto);

        // Scroll line-by-line through the image: the box key is scroll-invariant,
        // so it is ALREADY cached and sync requests NOTHING new (no per-line
        // re-encode) and never drops the still-visible encode.
        for scroll in 0..8usize {
            app.browser.as_mut().unwrap().scroll = scroll;
            app.sync_image_encodes();
            assert!(
                app.image_encoding.is_empty(),
                "scroll {scroll} spawned a re-encode"
            );
            assert!(
                app.image_protocols.contains_key(&key),
                "scroll {scroll} dropped the visible encode"
            );
        }

        // Scrolled far past the image (beyond the look-back window): it's evicted
        // so the protocol cache stays bounded to the on-screen set.
        let total = app.browser.as_ref().unwrap().doc.rows.len();
        let far = total.saturating_sub(12);
        assert!(
            far > crate::layout2::MAX_IMAGE_LOOKBACK + key.h as usize,
            "page must be tall enough to scroll the image fully out of range"
        );
        app.browser.as_mut().unwrap().scroll = far;
        app.sync_image_encodes();
        assert!(
            !app.image_protocols.contains_key(&key),
            "an off-screen image's encode should be evicted (#3)"
        );
    }

    #[tokio::test]
    async fn a_region_buffer_image_is_marked_live_for_encoding() {
        // A vertical scroll region holds its content (incl. images) in its own
        // buffer, NOT in `doc.rows`. The encode pass must scan that buffer, else a
        // region image would never encode — or, once encoded, get evicted because
        // the doc-rows scan never marks it live. (Phase 4 images-in-regions.)
        use ratatui::layout::Size;
        let png = crate::img::red_png();
        let (decoded, _) = crate::img::decode(&png).unwrap();
        let base = url::Url::parse("https://ex.com/").unwrap();
        let mut images = crate::layout2::ImageSizes::new();
        images.insert(
            "https://ex.com/av.png".to_string(),
            (decoded.width(), decoded.height()),
        );
        // A definite-height `overflow-y:auto` region whose content includes an
        // image plus enough rows to overflow (so it becomes a Region + buffer).
        let mut content = String::from(r#"<img src="/av.png">"#);
        for i in 0..40 {
            content.push_str(&format!("<div>L{i}</div>"));
        }
        let body = format!("<body><div style='height:96px;overflow-y:auto'>{content}</div></body>");
        let mut app = super::App::new(None, 23);
        app.last_inner = (40, 50); // tall enough that the region band is on-screen
        let doc = crate::http::parse(
            &base,
            "text/html; charset=utf-8",
            body.as_bytes(),
            40,
            50,
            &images,
        );
        app.navigate_to(doc);
        let key = {
            let g = app.browser.as_ref().unwrap();
            assert_eq!(g.doc.regions.len(), 1, "the overflow box is a region");
            g.doc.regions[0]
                .buffer
                .iter()
                .flat_map(|r| &r.items)
                .find_map(|it| it.image.as_deref().map(|u| super::EncKey::for_item(u, it)))
                .expect("the region buffer holds the image item")
        };
        // Seed the decoded cache + a box-keyed encode, as the pipeline would.
        app.image_cache.insert(
            "https://ex.com/av.png".to_string(),
            super::DecodedImage {
                raw: png.clone().into(),
                intrinsic: (decoded.width(), decoded.height()),
                has_alpha: false,
            },
        );
        let proto = crate::img::encode_sliced(
            &app.picker,
            decoded,
            Size::new(key.w, key.h),
            key.crop,
            key.pixelated,
        )
        .unwrap();
        app.image_protocols.insert(key.clone(), proto);
        // The encode pass scans the region buffer ⇒ the image is LIVE ⇒ kept.
        app.sync_image_encodes();
        assert!(
            app.image_protocols.contains_key(&key),
            "the region image's encode is kept (the region scan marks it live)"
        );
    }

    /// The image-encode sandbox contract: a panic on the blocking thread
    /// (a malformed image, a ratatui-image sixel edge case) is CAUGHT — it
    /// yields no protocol and the task completes normally, never unwinding
    /// the worker or aborting the process. And — the crux of the
    /// `/details/<id>` partial-crash bug — a background thread NEVER owns the
    /// terminal, so the panic hook leaves the live TUI untouched even when
    /// the contain-fit change lets many tile covers actually encode.
    #[tokio::test]
    async fn a_panicking_image_encode_is_contained() {
        // (The caught panic still logs a line via the default hook — that's
        // expected; the point is that it's caught, not fatal.)
        let result = tokio::task::spawn_blocking(|| {
            let protocol: Option<u8> =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Option<u8> {
                    panic!("simulated ratatui-image encode panic");
                }))
                .ok()
                .flatten();
            // A spawned/blocking thread is NOT the terminal owner, so the
            // global hook would not restore the screen for this panic.
            (protocol, super::TERMINAL_OWNER.with(|c| c.get()))
        })
        .await;
        let (protocol, owns_terminal) = result.expect("blocking task did not abort");
        assert_eq!(protocol, None, "the panic was caught → no protocol");
        assert!(
            !owns_terminal,
            "a background thread must never own the terminal (hook leaves the TUI alone)"
        );
    }

    /// Deliver a decoded+encoded image to the app, the way the
    /// blocking task does (halfblocks picker: deterministic, no tty).
    fn deliver_image(app: &mut super::App, url: Link, raw: Vec<u8>) {
        let size = ratatui::layout::Size::new(app.last_inner.0, app.last_inner.1);
        let (protocol, image) =
            crate::img::encode_bytes(&app.picker, &raw, size, false, Some(super::svg_tint()))
                .unwrap();
        let info = format!("{}×{} {}", image.width, image.height, image.mime);
        app.on_img(super::ImgMsg {
            url,
            raw: raw.into(),
            size: app.last_inner,
            result: Ok((protocol, info)),
        });
    }

    fn svg_fixture() -> Vec<u8> {
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="80" height="32"
                    viewBox="0 0 80 32">
                <rect width="80" height="32" fill="#00ff00"/>
              </svg>"##
            .to_vec()
    }

    /// A `blob:` image resolves from the page's blob URL store (`Doc.blobs`)
    /// — never the wire. This is how a client-GENERATED image renders: the
    /// page mints `URL.createObjectURL(blob)` (Steam's login QR), which adds
    /// an entry to the store (`__blob_url`), and the app's image pipeline
    /// decodes from it. A URL missing from the store (revoked, or another
    /// page's) decodes to nothing, like a 404.
    /// The terminal image loader records an inline SVG `<image>` load for the
    /// SVG decoder too, fetching the plain URL (SVG 2
    /// linking.html#processingURL-fetch).
    #[tokio::test]
    async fn inline_svg_document_image_loads_reach_the_svg_decoder() {
        let page = url::Url::parse("https://example.com/flood").unwrap();
        let blob_url = "blob:https://example.com/terminal-inline-svg-texture";
        let blobs = crate::js::BlobMap::default();
        blobs.add_bytes(blob_url, crate::img::red_png(), "image/png");
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><image href="{blob_url}" width="4" height="4"/></svg>"#
        );
        let images = [blob_url.to_string()];
        let before =
            crate::img::document_svg_data_url_for_navigation(&svg, 0, &images, u64::MAX / 2 + 101);
        let request = crate::img::document_svg_image_requests(&before).remove(0);
        let decoded = super::load_one_image(&page, &request, Some(&blobs))
            .await
            .expect("the document image decodes as a page image");
        assert_eq!(decoded.raw.as_ref(), crate::img::red_png().as_slice());
        let after =
            crate::img::document_svg_data_url_for_navigation(&svg, 0, &images, u64::MAX / 2 + 101);
        let bytes = crate::img::decode_data_url(&after).unwrap();
        let image = crate::img::decode(&bytes).unwrap().0.to_rgba8();
        assert!(image.pixels().all(|pixel| pixel.0 == [255, 0, 0, 255]));
    }

    #[tokio::test]
    async fn terminal_blob_image_requires_the_page_or_an_authorized_response() {
        let blobs = crate::js::BlobMap::default();
        let url = "blob:https://other.test/example";
        let page = url::Url::parse("https://document.test/").unwrap();
        blobs.add_bytes(url, crate::img::red_png(), "image/png");
        assert!(
            super::load_one_image(&page, url, Some(&blobs))
                .await
                .is_none()
        );
        let same = url::Url::parse("https://other.test/").unwrap();
        assert!(
            super::load_one_image(&same, url, Some(&blobs))
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn blob_image_urls_decode_from_the_doc_blob_mirror() {
        let page = url::Url::parse("https://example.com/login").unwrap();
        let blob_url = "blob:https://example.com/0f7c18cd-0475-4912-9865-1cd4adacebaa";
        let blobs = crate::js::BlobMap::default();
        blobs.add_bytes(blob_url, svg_fixture(), "image/svg+xml");
        let decoded = super::load_one_image(&page, blob_url, Some(&blobs))
            .await
            .expect("blob image decoded from the mirror");
        assert_eq!(decoded.raw.as_ref(), svg_fixture().as_slice());
        // A fragment is ignored when keying the store (File API).
        let with_frag = format!("{blob_url}#frag");
        assert!(
            super::load_one_image(&page, &with_frag, Some(&blobs))
                .await
                .is_some(),
            "fragment-carrying blob URL resolves"
        );
        // Unknown URL / no map: no decode, no network.
        assert!(
            super::load_one_image(&page, "blob:https://example.com/missing", Some(&blobs))
                .await
                .is_none()
        );
        assert!(super::load_one_image(&page, blob_url, None).await.is_none());
    }

    #[tokio::test]
    async fn gopher_generic_menu_files_open_in_the_terminal_and_restore_the_menu() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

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
                crate::gopher::file_tests::serve_transport(bytes.clone(), selector, tls).await;
            let mut parent = url.clone();
            parent.item_type = '1';
            parent.selector = b"/menu".to_vec();
            let menu = format!(
                "9File\t{}\t{}\t{}\r\n.\r\n",
                String::from_utf8_lossy(selector),
                url.host,
                url.port
            );
            let mut app = super::App::new(None, 23);
            app.picker = ratatui_image::picker::Picker::halfblocks();
            app.last_inner = (80, 24);
            app.mode = super::Mode::Session;
            app.navigate_to(crate::gopher::render(&parent, menu.into_bytes().into(), 80));
            let target = app
                .browser
                .as_ref()
                .unwrap()
                .doc
                .lines
                .iter()
                .find_map(|line| line.link.clone())
                .unwrap();
            assert_eq!(target, Link::Gopher(url.clone()));
            app.browser_follow_link(target.clone());
            assert!(
                app.file_dialog.is_none(),
                "generic files must first be identified"
            );
            let message = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                app.fetch_rx.as_mut().unwrap().recv(),
            )
            .await
            .unwrap()
            .unwrap();
            app.on_fetch(message);
            assert_eq!(server.await.unwrap(), url.request().unwrap());
            if image {
                let message = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    app.img_rx.as_mut().expect("image decode started").recv(),
                )
                .await
                .unwrap()
                .unwrap();
                app.on_img(message);
                let viewer = app.viewer.as_ref().expect("WebP opened in TRust");
                assert_eq!(viewer.url, target);
                assert_eq!(viewer.raw.as_ref(), bytes.as_slice());
                assert!(viewer.info.contains("2×2 image/webp"), "{}", viewer.info);
                assert!(app.file_dialog.is_none());
                app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)))
                    .await;
                assert!(app.viewer.is_none());
            } else {
                assert!(app.viewer.is_none());
                assert_eq!(
                    app.file_dialog.as_ref().unwrap().offer.content_type,
                    "application/zip"
                );
                app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)))
                    .await;
                assert!(app.file_dialog.is_none());
            }
            assert_eq!(app.browser.as_ref().unwrap().doc.url, Link::Gopher(parent));
            assert!(
                app.fetch_task.is_none(),
                "returning to the menu must not refetch it"
            );
        }
    }

    #[tokio::test]
    async fn gopher_generic_html_stays_html_when_the_terminal_resizes() {
        let raw = b"<main><h1>A file</h1><p>Hello</p></main>\r\n.\r\n..after\r\n";
        let (url, server) = crate::gopher::file_tests::serve(raw.to_vec(), b"/file.html").await;
        let mut app = super::App::new(None, 23);
        app.js_enabled = false;
        app.last_inner = (80, 24);
        app.browser_follow_link(Link::Gopher(url.clone()));
        let message = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            app.fetch_rx.as_mut().unwrap().recv(),
        )
        .await
        .unwrap()
        .unwrap();
        app.on_fetch(message);
        server.await.unwrap();
        assert!(app.file_dialog.is_none());
        for width in [80, 40] {
            app.last_inner.0 = width;
            app.sync_browser_wrap();
            let doc = &app.browser.as_ref().unwrap().doc;
            assert_eq!(doc.url, Link::Gopher(url.clone()));
            // The HTML pipeline serializes the DOM, but binary Gopher framing
            // must leave the literal dot lines in the document's text.
            assert!(String::from_utf8_lossy(&doc.raw).contains("\n.\n..after\n"));
            assert_eq!(
                doc.meta.as_deref().unwrap().split(';').next(),
                Some("text/html")
            );
            assert!(doc.laid_out() && doc.gopher.is_none());
            assert_eq!(doc.wrapped_to, usize::from(width));
        }
    }

    #[tokio::test]
    async fn standalone_http_svg_routes_through_the_image_viewer() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (40, 12);
        let url = url::Url::parse("https://example.com/logo.svg").unwrap();
        app.on_http_response(
            crate::http::Response {
                internal: None,
                service_client: None,
                url: url.clone(),
                status: 200,
                status_text: String::new(),
                content_type: String::from("image/svg+xml"),
                headers: Vec::new(),
                blobs: None,
                body: svg_fixture(),
                rendered: None,
                js: None,
                live: None,
                images: None,
                declarative_refresh: None,
                challenge: None,
                from_post: false,
                timing: None,
                referrer: String::new(),
                referrer_policy: None,
            },
            40,
        );
        let msg = app
            .img_rx
            .as_mut()
            .expect("SVG viewer encode started")
            .recv()
            .await
            .expect("SVG viewer encode completed");
        app.on_img(msg);

        let viewer = app.viewer.as_ref().expect("SVG viewer opened");
        assert_eq!(viewer.url, Link::Http(url));
        assert!(
            viewer.info.contains("80×32 image/svg+xml"),
            "{}",
            viewer.info
        );
        assert_eq!(viewer.encoded_for, (40, 12));
    }

    #[tokio::test]
    async fn svg_decodes_to_its_intrinsic_box_uncapped() {
        let font = ratatui_image::picker::Picker::halfblocks().font_size();
        // An SVG decodes to its INTRINSIC cell box, never an artificial cap: a
        // 200×40 viewBox (no element CSS size) yields the same box a 200×40
        // raster would. The `<svg>` element's own CSS/attr `width`/`height`
        // (its replaced box) is what resizes it, applied later in
        // `image_used_box`, not here.
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="40" viewBox="0 0 200 40"><path d="M0 0h200v40H0z"/></svg>"#;
        let (intrinsic, svg_alpha) = super::decoded_intrinsic(std::sync::Arc::from(&svg[..]))
            .await
            .unwrap();
        assert_eq!(intrinsic, (200, 40));
        assert_eq!(
            super::natural_cell_box_dimensions(intrinsic.0, intrinsic.1, font),
            super::natural_cell_box_dimensions(200, 40, font)
        );
        assert!(!svg_alpha, "SVG rasterizes to an opaque silhouette");
        // A raster keeps its natural box too — same path, no special-casing.
        let png = crate::img::red_png();
        let (raster_intrinsic, raster_alpha) =
            super::decoded_intrinsic(std::sync::Arc::from(&png[..]))
                .await
                .unwrap();
        assert_eq!(raster_intrinsic, (4, 4));
        assert!(!raster_alpha, "an opaque RGB PNG has no transparency");
    }

    #[tokio::test]
    async fn inline_http_svg_fetches_decodes_and_reflows_as_an_image_box() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let svg = svg_fixture();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/svg+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                svg.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(&svg).await.unwrap();
        });

        let page = url::Url::parse(&format!("http://{address}/page")).unwrap();
        let image_url = format!("http://{address}/logo.svg");
        let html =
            format!(r#"<body><p>before</p><img src="{image_url}" alt="logo"><p>after</p></body>"#);
        let mut app = super::App::new(None, 23);
        app.last_inner = (40, 12);
        let font = app.picker.font_size();
        let doc = crate::http::parse_terminal(
            &page,
            "text/html; charset=utf-8",
            html.as_bytes(),
            40,
            0,
            (font.width, font.height),
            &crate::layout2::ImageSizes::new(),
        );
        app.navigate_to(doc);
        let expected_cell = super::natural_cell_box_dimensions(80, 32, app.picker.font_size());
        app.start_image_loads(page, vec![image_url.clone()]);
        assert!(!app.imgs_in_flight.is_empty(), "inline SVG load started");
        let msg = app.imgs_rx.recv().await.expect("inline SVG load completed");
        app.on_img_load(msg);
        // The run loop coalesces image-load relayouts to one per turn; drive it.
        app.apply_pending_image_decodes();
        server.await.unwrap();

        let decoded = app.image_cache.get(&image_url).expect("SVG cached");
        assert_eq!(decoded.intrinsic, (80, 32));
        let item = app
            .browser
            .as_ref()
            .unwrap()
            .doc
            .rows
            .iter()
            .flat_map(|row| &row.items)
            .find(|item| item.image.as_deref() == Some(image_url.as_str()))
            .expect("reflow produced a real image item");
        assert_eq!((item.width, item.height), expected_cell);
    }

    #[tokio::test]
    async fn image_viewer_opens_over_the_browser_and_closes_back() {
        use crossterm::event::{Event, KeyCode, KeyEvent};

        let mut app = chat_app();
        app.mode = super::Mode::Session; // keys go to the panels, not the prompt
        let url = Link::Http(url::Url::parse("https://example.com/cat.png").unwrap());
        deliver_image(&mut app, url.clone(), crate::img::red_png());

        let v = app.viewer.as_ref().expect("viewer open");
        assert_eq!(v.url, url);
        assert!(v.info.contains("4×4") && v.info.contains("image/png"));
        assert_eq!(v.encoded_for, app.last_inner);

        // Browser keys are captured by the viewer: Down must not move
        // the page selection underneath.
        let before = app.browser.as_ref().unwrap().selected;
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Down)))
            .await;
        assert_eq!(app.browser.as_ref().unwrap().selected, before);
        assert!(app.viewer.is_some());

        // Esc closes the viewer; the page beneath is intact.
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Esc)))
            .await;
        assert!(app.viewer.is_none());
        let g = app.browser.as_ref().expect("browser survived");
        assert!(
            g.doc
                .rows
                .iter()
                .flat_map(|r| &r.items)
                .any(|it| it.text.contains("Talkie"))
        );
    }

    #[test]
    fn failed_image_decode_reports_and_keeps_the_page() {
        let mut app = chat_app();
        app.on_img(super::ImgMsg {
            url: Link::Http(url::Url::parse("https://example.com/cat.png").unwrap()),
            raw: Vec::new().into(),
            size: app.last_inner,
            result: Err(String::from("unrecognized image format")),
        });
        assert!(app.viewer.is_none());
        assert!(app.notice, "failure must not hide behind the link hint");
        assert!(app.status.contains("unrecognized image format"));
    }

    #[tokio::test]
    async fn gopher_image_items_are_followable() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 10);
        let mut doc = gopher_doc("x");
        doc.lines[0].link = Some(Link::Gopher(crate::gopher::GopherUrl {
            host: String::from("test.host"),
            port: 70,
            tls: false,
            item_type: 'p',
            query: None,
            gopher_plus: None,
            ask: None,
            selector: b"/cat.png".to_vec(),
        }));
        app.navigate_to(doc);
        app.browser_follow();
        assert!(
            app.status.starts_with("Fetching"),
            "type p starts a fetch instead of 'not supported': {}",
            app.status
        );
    }

    #[tokio::test]
    async fn set_image_forces_protocol_and_reencodes_the_viewer() {
        use ratatui_image::picker::ProtocolType;

        let mut app = super::App::new(None, 23);
        app.last_inner = (40, 12);
        let url = Link::Http(url::Url::parse("https://example.com/cat.png").unwrap());
        deliver_image(&mut app, url, crate::img::red_png());

        app.execute_command("set image sixel").await;
        assert_eq!(app.picker.protocol_type(), ProtocolType::Sixel);
        assert_eq!(
            app.viewer.as_ref().unwrap().encoded_for,
            (0, 0),
            "open viewer is marked for re-encode"
        );
        app.execute_command("set image auto").await;
        assert_eq!(
            app.picker.protocol_type(),
            ProtocolType::Halfblocks,
            "auto restores the startup query result"
        );
        app.execute_command("set image vhs").await;
        assert!(app.status.starts_with("usage:"));
    }

    #[tokio::test]
    async fn shift_movement_selects_and_edits_replace() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut app = super::App::new(None, 23); // starts at the trust> prompt
        app.input = String::from("open bbs.example 23");
        app.cursor = app.input.chars().count();
        let key = |code, mods| Event::Key(KeyEvent::new(code, mods));

        // Shift+Left three times selects " 23"; Backspace removes it.
        for _ in 0..3 {
            app.on_terminal_event(key(KeyCode::Left, KeyModifiers::SHIFT))
                .await;
        }
        assert_eq!(app.selection(), Some((16, 19)));
        app.on_terminal_event(key(KeyCode::Backspace, KeyModifiers::NONE))
            .await;
        assert_eq!(app.input, "open bbs.example");
        assert_eq!(app.cursor, 16);
        assert_eq!(app.selection(), None);

        // Shift+Home selects everything; typing replaces the lot.
        app.on_terminal_event(key(KeyCode::Home, KeyModifiers::SHIFT))
            .await;
        assert_eq!(app.selection(), Some((0, 16)));
        app.on_terminal_event(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .await;
        assert_eq!(app.input, "q");
        assert_eq!(app.cursor, 1);

        // A plain arrow clears any selection instead of extending it.
        app.on_terminal_event(key(KeyCode::Left, KeyModifiers::SHIFT))
            .await;
        assert!(app.selection().is_some());
        app.on_terminal_event(key(KeyCode::Right, KeyModifiers::NONE))
            .await;
        assert_eq!(app.selection(), None);
        assert_eq!(app.input, "q", "plain movement must not edit");
    }

    #[tokio::test]
    async fn opening_telnet_closes_the_browser() {
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 10);
        app.navigate_to(gopher_doc(".x."));
        deliver_image(
            &mut app,
            Link::Http(url::Url::parse("https://example.com/cat.png").unwrap()),
            crate::img::red_png(),
        );
        assert!(app.browser.is_some() && app.viewer.is_some());

        // `open <host> 23` for telnet must take the screen, not connect
        // invisibly behind the browser. (Port 23 still routes to telnet;
        // a bare host or other port would open the web instead.)
        app.execute_command("open 127.0.0.1 23").await;
        assert!(app.browser.is_none(), "browser closed");
        assert!(app.viewer.is_none(), "viewer closed");
    }

    #[test]
    fn splits_trailing_ports_but_not_ipv6() {
        use super::split_host_port;
        assert_eq!(
            split_host_port("isharmud.com:23"),
            ("isharmud.com", Some(23))
        );
        assert_eq!(split_host_port("bbs.example"), ("bbs.example", None));
        // Not a port: left attached to the host.
        assert_eq!(split_host_port("host:name"), ("host:name", None));
        // Raw IPv6 literals keep all their colons.
        assert_eq!(split_host_port("::1"), ("::1", None));
        assert_eq!(split_host_port("fe80::1:23"), ("fe80::1:23", None));
    }

    #[tokio::test]
    async fn esc_opens_command_mode_in_line_mode() {
        use crossterm::event::{Event, KeyCode, KeyEvent};
        let mut app = super::App::new(Some(String::from("h")), 23);
        assert_eq!(app.mode, super::Mode::Session);

        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Esc)))
            .await;
        assert_eq!(app.mode, super::Mode::Command);
        // And Esc backs out again.
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Esc)))
            .await;
        assert_eq!(app.mode, super::Mode::Session);
    }

    #[test]
    fn char_mode_follows_linemode_edit_independently_of_echo() {
        use super::{InputMode, op_option};

        let mut app = super::App::new(Some(String::from("h")), 23);
        app.connected = true;

        // No LINEMODE, no ECHO → line mode (local editing).
        assert!(!app.char_mode());

        // LINEMODE active with EDIT set stays line mode...
        app.vt.linemode_active = true;
        app.vt.linemode_edit = true;
        assert!(!app.char_mode());
        // ...and EDIT clear flips to character-at-a-time.
        app.vt.linemode_edit = false;
        assert!(app.char_mode());

        // ECHO dominates even under LINEMODE EDIT (password prompts): the
        // server echoing forces character mode regardless of the EDIT bit.
        app.vt.linemode_edit = true;
        app.vt.remote_options.insert(op_option::ECHO);
        assert!(!app.char_mode());
        app.vt.remote_options.remove(&op_option::ECHO);

        // A manual override still wins over the negotiated state.
        app.vt.linemode_edit = false; // negotiated character mode
        app.vt.input_mode = Some(InputMode::Line);
        assert!(!app.char_mode());
        app.vt.input_mode = Some(InputMode::Character);
        assert!(app.char_mode());
    }

    #[tokio::test]
    async fn tab_toggles_the_command_console() {
        use crossterm::event::{Event, KeyCode, KeyEvent};
        // No host → starts at the command prompt.
        let mut app = super::App::new(None, 23);
        assert_eq!(app.mode, super::Mode::Command);
        // Tab folds the console away (back to the session)...
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Tab)))
            .await;
        assert_eq!(app.mode, super::Mode::Session);
        // ...and Tab opens it again.
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Tab)))
            .await;
        assert_eq!(app.mode, super::Mode::Command);
    }

    #[tokio::test]
    async fn esc_stops_loading_and_keeps_the_browser_open() {
        use crossterm::event::{Event, KeyCode, KeyEvent};
        let mut app = super::App::new(None, 23);
        app.mode = super::Mode::Session; // browsing captures session-mode keys
        app.last_inner = (80, 10);
        app.navigate_to(gopher_doc(".x."));
        assert!(app.browser.is_some());
        // Simulate an in-flight fetch.
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        app.fetch_rx = Some(rx);
        assert!(app.loading());

        // Esc stops the load but does NOT close the browser or drop to the
        // telnet terminal (the new web-first behaviour).
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Esc)))
            .await;
        assert!(!app.loading(), "the load was cancelled");
        assert!(app.browser.is_some(), "browser stays open on Esc");
        assert!(app.status.starts_with("Stopped"), "got: {}", app.status);
    }

    #[tokio::test]
    async fn esc_is_a_close_request_and_kill_drops_the_live_page() {
        // HTML #close-requests (local WHATWG HTML e5071a20c856): on a live
        // page Esc goes to the page actor as a close request. A consumed one
        // changes nothing here; an unconsumed one is the alternative
        // processing — stop loading (HTML #nav-stop) — which keeps the page
        // and its scripts. The `kill` command drops the page as Esc used to.
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut app = app_browsing("text/html", "<p>x</p>");
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        let page = url::Url::parse("http://127.0.0.1:9/").unwrap();
        app.start_image_loads(page, vec![String::from("http://127.0.0.1:9/a.png")]);
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::SHIFT)))
            .await;
        assert!(
            matches!(rx.try_recv(), Ok(crate::js::PageCmd::SystemFocus(true))),
            "native keyboard focus precedes the close request"
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::CloseRequest { modifiers }) if modifiers.shift
        ));
        assert!(app.live_page.is_some() && !app.imgs_in_flight.is_empty());
        app.on_page_evt(crate::js::PageEvt::CloseRequestHandled { consumed: true });
        assert!(app.live_page.is_some() && !app.imgs_in_flight.is_empty());
        app.on_page_evt(crate::js::PageEvt::CloseRequestHandled { consumed: false });
        assert!(matches!(rx.try_recv(), Ok(crate::js::PageCmd::StopLoading)));
        assert!(
            app.live_page.is_some(),
            "the page and its scripts keep running"
        );
        assert!(app.imgs_in_flight.is_empty() && app.imgs_tasks.is_empty());
        assert!(
            app.failed_images.contains("http://127.0.0.1:9/a.png"),
            "a stopped image is not refetched by the next render"
        );
        assert_eq!(app.status, "Stopped loading.");
        app.execute_command("kill").await;
        assert!(app.live_page.is_none(), "kill drops the page");
        assert!(app.browser.is_some(), "the browser stays open");
    }

    #[tokio::test]
    async fn the_live_page_learns_the_session_history_size() {
        // HTML #script-closable: window.close() needs the top-level
        // traversable's session history size, which only the frontend has.
        let mut app = app_browsing("text/html", "<p>hello</p>");
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        let size = |app: &super::App| {
            let g = app.browser.as_ref().unwrap();
            g.history.len() + 1 + g.forward.len()
        };
        let before = size(&app);
        app.sync_page_session_history();
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::SessionHistory { index, length, applied: 0 })
                if length == before && index == before - 1
        ));
        app.sync_page_session_history();
        assert!(rx.try_recv().is_err(), "an unchanged size is not resent");
        app.on_page_evt(crate::js::PageEvt::HistoryUpdate {
            url: String::from("http://example.test/pushed"),
            replace: false,
        });
        app.sync_page_session_history();
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::SessionHistory { index, length, applied: 1 })
                if length == before + 1 && index == before
        ));
    }

    #[tokio::test]
    async fn fullscreen_pages_fill_the_terminal_without_chrome_rows() {
        // Fullscreen API: the terminal is the top-level viewport. A page's
        // fullscreen request hides TRust's address and status rows, the
        // request is answered after the full-terminal viewport was sent, and
        // an exit (or a retired page) restores the chrome.
        let mut app = app_browsing("text/html", "<p>hello</p>");
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        let backend = ratatui::backend::TestBackend::new(40, 12);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let normal = app.last_inner;
        assert!(normal.0 < 40 && normal.1 < 12, "{normal:?}");
        app.on_page_evt(crate::js::PageEvt::FullscreenRequest { request: 9 });
        assert!(app.page_fullscreen);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(app.last_inner, (40, 12), "the page fills the terminal");
        assert!(app.chrome_hidden);
        app.sync_page_viewport();
        app.answer_fullscreen_request();
        assert!(matches!(rx.try_recv(), Ok(crate::js::PageCmd::Viewport(_))));
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::FullscreenResult {
                request: 9,
                ok: true
            })
        ));
        app.on_page_evt(crate::js::PageEvt::FullscreenExit { request: 11 });
        app.answer_fullscreen_request();
        assert!(rx.try_recv().is_err(), "answered after the restored frame");
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(app.last_inner, normal);
        assert!(!app.chrome_hidden);
        app.sync_page_viewport();
        app.answer_fullscreen_request();
        assert!(matches!(rx.try_recv(), Ok(crate::js::PageCmd::Viewport(_))));
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::js::PageCmd::FullscreenResult {
                request: 11,
                ok: true
            })
        ));
        app.on_page_evt(crate::js::PageEvt::FullscreenRequest { request: 10 });
        app.drop_live_page();
        assert!(!app.page_fullscreen, "a retired page leaves fullscreen");
    }

    #[test]
    fn host_like_tokens_are_recognized() {
        use crate::command::looks_like_host;
        assert!(looks_like_host("example.com"));
        assert!(looks_like_host("www.rubymaelstrom.com"));
        assert!(looks_like_host("192.168.0.1"));
        assert!(looks_like_host("localhost"));
        assert!(looks_like_host("localhost:8080"));
        assert!(looks_like_host("shop.example:1701"));
        // Bare words (command typos) are not host-like.
        assert!(!looks_like_host("reload"));
        assert!(!looks_like_host("quit"));
        assert!(!looks_like_host("status"));
    }

    #[tokio::test]
    async fn bare_urls_open_and_telnet_urls_split_ports() {
        let mut app = super::App::new(None, 23);

        // A bare URL at the trust> prompt behaves like `open <url>`.
        app.execute_command("gemini://gem.sdf.org").await;
        assert!(
            app.status.starts_with("Fetching gemini://gem.sdf.org"),
            "got: {}",
            app.status
        );

        // telnet:// URLs treat a trailing :port as the port.
        app.execute_command("telnet://isharmud.com:2323").await;
        assert_eq!(app.host.as_deref(), Some("isharmud.com"));
        assert_eq!(app.port, 2323);

        // telnets:// without a port keeps its 992 convention.
        app.execute_command("open telnets://secure.example").await;
        assert_eq!(app.port, 992);
        assert!(app.tls || !app.connected, "TLS path taken");

        // A bare host:port on a telnet port still opens telnet (host:port split).
        app.execute_command("open bbs.example:23").await;
        assert_eq!(app.host.as_deref(), Some("bbs.example"));
        assert_eq!(app.port, 23);

        // A bare host:port on ANY non-web port opens TELNET — the web lives on
        // its standard ports, an odd port is a MUD/BBS (the
        // flexiblesurvival.com:2222 fix; this used to fire an HTTP GET).
        app.execute_command("open shop.example:1701").await;
        assert_eq!(app.host.as_deref(), Some("shop.example"));
        assert_eq!(app.port, 1701);
        assert!(!app.tls, "plain telnet, not telnets");

        // ...but the standard web ports stay web even when given explicitly.
        app.execute_command("open shop.example:80").await;
        assert!(
            app.status.starts_with("Fetching http://shop.example/"),
            "got: {}",
            app.status
        );

        // A bare hostname with no port opens the web — https by default.
        app.execute_command("open www.rubymaelstrom.com").await;
        assert!(
            app.status
                .starts_with("Fetching https://www.rubymaelstrom.com/"),
            "got: {}",
            app.status
        );

        // The same hostname typed WITHOUT `open` (the address-bar habit)
        // opens too; non-address text becomes a DuckDuckGo Lite search.
        app.execute_command("duckduckgo.com").await;
        assert!(
            app.status.starts_with("Fetching https://duckduckgo.com/"),
            "got: {}",
            app.status
        );
        app.execute_command("notacommand").await;
        assert!(
            app.status
                .starts_with("Fetching https://lite.duckduckgo.com/lite?q=notacommand"),
            "got: {}",
            app.status
        );
        app.execute_command("rust browser & terminal").await;
        assert!(
            app.status.starts_with(
                "Fetching https://lite.duckduckgo.com/lite?q=rust+browser+%26+terminal"
            ),
            "got: {}",
            app.status
        );
    }

    #[tokio::test]
    async fn file_terminal_commands_preserve_spaces_and_page_navigation_is_not_a_user_grant() {
        use url::Url;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Idle Heart.PNG");
        std::fs::write(&path, include_bytes!("assets/IdleHeart30.png")).unwrap();
        let url = Url::from_file_path(&path).unwrap();
        let mut app = super::App::new(None, 23);
        let mut doc = gopher_doc("remote page");
        doc.url = Link::Http(Url::parse("https://example.test/").unwrap());
        app.navigate_to(doc);
        app.browser_follow_link(Link::Http(url.clone()));
        assert!(
            app.status.contains("Local file navigation blocked"),
            "{}",
            app.status
        );
        assert!(!app.loading());
        app.navigate_from_page(path.to_str().unwrap(), None);
        assert!(!app.loading());
        for command in [
            path.display().to_string(),
            format!("open {}", path.display()),
            url.to_string(),
        ] {
            app.execute_command(&command).await;
            assert!(
                app.status.starts_with(&format!("Fetching {url}")),
                "{}",
                app.status
            );
            assert!(app.loading());
        }
        let local_page = url.join("index.html").unwrap();
        let decoded = super::load_one_image(&local_page, url.as_str(), None)
            .await
            .expect("terminal local image decodes");
        assert!(!decoded.raw.is_empty());
        assert!(
            super::load_one_image(
                &Url::parse("https://example.test/").unwrap(),
                url.as_str(),
                None
            )
            .await
            .is_none()
        );
    }

    #[tokio::test]
    async fn script_location_replace_marks_terminal_navigation_as_replacement() {
        let mut app = super::App::new(None, 23);
        app.on_page_evt_inner(crate::js::PageEvt::Replace(
            String::from("http://127.0.0.1:9/destination"),
            None,
        ));
        assert!(app.replace_nav);
        assert!(
            app.status
                .starts_with("Fetching http://127.0.0.1:9/destination"),
            "got: {}",
            app.status
        );
    }

    #[tokio::test]
    async fn oneshot_commands_build_the_right_queries() {
        let mut app = super::App::new(None, 23);

        app.execute_command("finger ruby@sdf.org").await;
        assert!(
            app.status.starts_with("Fetching finger://sdf.org/ruby"),
            "got: {}",
            app.status
        );
        app.execute_command("whois example.com").await;
        assert!(
            app.status
                .starts_with("Fetching whois://whois.iana.org/example.com"),
            "got: {}",
            app.status
        );
        app.execute_command("dict rain").await;
        assert!(
            app.status.starts_with("Fetching dict://dict.org/d:rain:*"),
            "got: {}",
            app.status
        );
        // URLs work through open and bare dispatch too.
        app.execute_command("dict://dict.org/d:neon").await;
        assert!(
            app.status.starts_with("Fetching dict://dict.org/d:neon:!"),
            "got: {}",
            app.status
        );
        app.execute_command("finger").await;
        assert!(app.status.starts_with("usage: finger"));
    }

    #[test]
    fn ports_resolve_by_number_or_service_name() {
        use super::parse_port;
        assert_eq!(parse_port("2323"), Some(2323));
        assert_eq!(parse_port("telnet"), Some(23));
        assert_eq!(parse_port("smtp"), Some(25));
        assert_eq!(parse_port("gemini"), Some(1965));
        assert_eq!(parse_port("warpgate"), None);
    }

    #[tokio::test]
    async fn gopher_plus_form_answers_toggles_and_submits_from_the_terminal() {
        use crate::doc::Link;
        use crate::gopher::{self, GopherUrl};
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 20);
        app.mode = super::Mode::Session;
        // Port 9 (discard) is closed locally: the submission fails fast.
        let item = GopherUrl::new("127.0.0.1".into(), 9, '0', b"/form".to_vec()).with_plus(b"?");
        let body = b"+INFO: 0Form\t/form\t127.0.0.1\t9\t?\r\n+ASK:\r\n Ask: Name\r\n Select: Subscribe:0\r\n AskL: Comments\r\n".to_vec();
        app.navigate_to(gopher::render(&item, gopher::Page::from(body), 80));
        let link = |action: gopher::AskAction| action.link();
        app.browser_follow_link(link(gopher::AskAction::Edit(0)));
        assert_eq!(app.mode, super::Mode::Search);
        assert!(app.prompt.is_some());
        app.mode = super::Mode::Session; // as Enter does
        app.run_search("Ruby");
        app.browser_follow_link(link(gopher::AskAction::Toggle(1)));
        app.browser_follow_link(link(gopher::AskAction::AddLine(2)));
        app.mode = super::Mode::Session;
        app.run_search("first line");
        let lines: Vec<String> = app
            .browser
            .as_ref()
            .unwrap()
            .doc
            .lines
            .iter()
            .map(|l| l.text.clone())
            .collect();
        assert!(lines.contains(&"Name: [Ruby]".to_string()), "{lines:?}");
        assert!(lines.contains(&"[x] Subscribe".to_string()));
        assert!(lines.contains(&"  1│ first line".to_string()));
        // A line break cannot be smuggled into an answer.
        app.browser_follow_link(link(gopher::AskAction::Edit(0)));
        app.mode = super::Mode::Session;
        app.run_search("a\r\nb");
        assert_eq!(app.mode, super::Mode::Search, "the prompt stays open");
        app.prompt = None;
        app.mode = super::Mode::Session;
        app.browser_follow_link(link(gopher::AskAction::Submit));
        assert!(
            app.status
                .starts_with("Fetching gopher://127.0.0.1:9/0/form"),
            "{}",
            app.status
        );
        // Spoofed actions on another page are ignored.
        app.navigate_to(crate::doc::Doc::from_lines(
            Link::Gopher(GopherUrl::new("127.0.0.1".into(), 9, '1', b"/".to_vec())),
            Vec::new(),
            Vec::new(),
            80,
            false,
            None,
        ));
        app.browser_follow_link(link(gopher::AskAction::Edit(0)));
        assert!(app.prompt.is_none());
    }

    #[tokio::test]
    async fn status_60_offers_identities_and_names_a_new_one_only_when_asked() {
        let _lock = crate::gemini::identity::test_lock();
        let mut app = super::App::new(None, 23);
        app.last_inner = (80, 10);
        app.mode = super::Mode::Session;
        let url = crate::gemini::GeminiUrl::parse("gemini://astro.test/app").unwrap();
        let mut response =
            crate::gemini::Response::new(url.clone(), 60, "Certificate required".into());
        response.view.security = Some(crate::gemini::security::Security::Certificate(Box::new(
            crate::gemini::security::CertificateRequest::new(
                &url,
                60,
                "Certificate required",
                None,
                false,
                false,
            ),
        )));
        app.on_gemini_response(response, 80);
        // The page explains the request; nothing is created automatically.
        assert_eq!(app.mode, super::Mode::Session);
        let doc = &app.browser.as_ref().unwrap().doc;
        assert!(doc.lines.iter().any(|l| l.text == "Certificate required"));
        let new = crate::gemini::security::Action::NewIdentity.link();
        assert!(doc.lines.iter().any(|l| l.link.as_ref() == Some(&new)));

        // Choosing to create one asks for its name, which the capsule will
        // see: never prefilled from the local account.
        app.browser_follow_link(new.clone());
        assert_eq!(app.mode, super::Mode::Search);
        assert!(app.input.is_empty());
        assert!(matches!(
            app.prompt.as_ref().unwrap().purpose,
            crate::prompt::Purpose::IdentityName { .. }
        ));
        app.mode = super::Mode::Session; // as Enter does
        app.run_search("neon-ruby");
        assert!(app.prompt.is_none());
        let created = crate::gemini::identity::select(&url)
            .unwrap()
            .expect("scoped identity");
        assert_eq!(created.name, "neon-ruby");
        assert!(
            app.status.starts_with("Fetching gemini://astro.test"),
            "retries the page: {}",
            app.status
        );
        crate::gemini::identity::delete(&created.fingerprint).unwrap();

        // The same link on an ordinary page does nothing.
        app.navigate_to(crate::doc::Doc::from_lines(
            Link::Gemini(url.clone()),
            vec![crate::doc::DocLine {
                kind: crate::doc::Kind::GemLink,
                text: String::from("Spoofed"),
                link: Some(new.clone()),
            }],
            Vec::new(),
            80,
            false,
            None,
        ));
        app.browser_follow_link(new);
        assert!(app.prompt.is_none());
        assert_eq!(app.mode, super::Mode::Session);
    }

    #[test]
    fn static_form_reset_drops_files_drafts_and_user_state_only_for_its_owner() {
        use crate::doc::FieldKind;
        let html = br#"<form>
            <input name=locked readonly value=locked>
            <input name=disabled disabled type=checkbox>
            <input type=radio><input type=radio>
            <input name=pick type=radio value=lose checked>
            <input name=pick type=radio value=win checked>
            <select name=s multiple><option selected>A</option><option selected>B</option></select>
            <input name=n type=number value=4><input name=file type=file>
            <input type=reset>
            </form><form><input name=a value=original></form>
            <input name=outside value=original><input type=reset>"#;
        let mut app = super::App::new(None, 23);
        app.js_enabled = false;
        app.last_inner = (60, 20);
        let url = url::Url::parse("https://example.test/").unwrap();
        app.navigate_to(crate::http::parse(
            &url,
            "text/html",
            html,
            60,
            20,
            &Default::default(),
        ));
        app.form_interact(0, 0);
        assert_ne!(app.mode, super::Mode::Search);
        app.form_interact(0, 1);
        app.form_interact(0, 2);
        app.form_interact(0, 3);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chosen.txt");
        std::fs::write(&path, "data").unwrap();
        {
            let forms = &mut app.browser.as_mut().unwrap().doc.forms;
            let fields = &mut forms[0].fields;
            assert!(!fields[1].checked);
            assert!(fields[2].checked && fields[3].checked);
            fields[6].select.as_mut().unwrap().pick(1).unwrap();
            fields[7].set_editing_value("-".into());
            let FieldKind::File(file) = &mut fields[8].kind else {
                panic!("file")
            };
            file.files
                .push(crate::file_select::SelectedFile::from_path(&path, String::new()).unwrap());
            assert!(forms[0].encode(None).contains("file=chosen.txt"));
            forms[1].fields[0].set_editing_value("keep".into());
            forms[2].fields[0].set_editing_value("outside".into());
        }
        app.form_interact(0, 9);
        app.form_interact(2, 1);
        let forms = &app.browser.as_ref().unwrap().doc.forms;
        assert_eq!(
            forms[0].encode(None),
            "locked=locked&pick=win&s=A&s=B&n=4&file="
        );
        assert_eq!(forms[0].fields[7].editing_value(), "4");
        assert!(forms[0].fields.iter().all(|field| !field.user_edited));
        assert_eq!(forms[1].encode(None), "a=keep");
        assert_eq!(forms[2].encode(None), "outside=outside");
    }

    #[test]
    fn form_selects_cycle_and_checkboxes_toggle() {
        use crossterm::event::{KeyCode, KeyEvent};
        let html = r#"
            <form action="/s">
              <select name="region">
                <option value="all" selected>Everywhere</option>
                <option value="us">United States</option>
              </select>
              <input type="checkbox" name="safe">
              <input type="submit" value="Go">
            </form>"#;
        let base = url::Url::parse("http://search.example/").unwrap();
        let mut app = super::App::new(None, 23);
        app.last_inner = (60, 10);
        app.navigate_to(crate::http::parse(
            &base,
            "text/html",
            html.as_bytes(),
            60,
            0,
            &Default::default(),
        ));

        let has_widget = |app: &super::App, needle: &str| {
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .rows
                .iter()
                .flat_map(|r| &r.items)
                .any(|it| it.text.contains(needle))
        };

        // Activating a <select> opens the dropdown, highlighting the
        // current value; it doesn't change anything until a pick.
        app.form_interact(0, 0);
        let menu = app.select_menu.as_ref().expect("dropdown open");
        assert_eq!(menu.options.len(), 2);
        assert_eq!(menu.highlight, 0, "starts on the current value");
        assert_eq!(
            app.browser.as_ref().unwrap().doc.forms[0].fields[0].value,
            "all"
        );
        // Arrow down to "United States" and pick it.
        app.select_menu_nav(KeyEvent::from(KeyCode::Down));
        app.select_menu_nav(KeyEvent::from(KeyCode::Enter));
        assert!(app.select_menu.is_none(), "dropdown closes on pick");
        assert_eq!(
            app.browser.as_ref().unwrap().doc.forms[0].fields[0].value,
            "us"
        );
        assert!(has_widget(&app, "[United States ▾]"));

        // Esc cancels without changing the value.
        app.form_interact(0, 0);
        app.select_menu_nav(KeyEvent::from(KeyCode::Down));
        app.select_menu_nav(KeyEvent::from(KeyCode::Esc));
        assert!(app.select_menu.is_none());
        assert_eq!(
            app.browser.as_ref().unwrap().doc.forms[0].fields[0].value,
            "us"
        );

        app.form_interact(0, 1); // toggle the box
        assert!(app.browser.as_ref().unwrap().doc.forms[0].fields[1].checked);
        assert!(has_widget(&app, "[x] safe"));
        let g = app.browser.as_ref().unwrap();
        // The chosen select survived the toggle's re-render (seeding).
        assert_eq!(g.doc.forms[0].fields[0].value, "us");
    }

    #[test]
    fn select_menu_hover_moves_highlight() {
        use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};
        let mut app = super::App::new(None, 23);
        app.select_menu = Some(super::SelectMenu {
            form: 0,
            field: 0,
            options: vec![
                ("A".into(), "a".into()),
                ("B".into(), "b".into()),
                ("C".into(), "c".into()),
            ],
            highlight: 0,
            scroll: 0,
            anchor_row: 0,
            anchor_col: 0,
        });
        // A 10×5 popup at (5,2): border on the edges, options on rows 3,4,5.
        app.last_select_rect = Some(ratatui::layout::Rect::new(5, 2, 10, 5));
        let moved = |col, row| MouseEvent {
            kind: MouseEventKind::Moved,
            column: col,
            row,
            modifiers: KeyModifiers::empty(),
        };
        // Hovering an option row moves the highlight to it.
        app.select_menu_mouse(moved(8, 4));
        assert_eq!(app.select_menu.as_ref().unwrap().highlight, 1);
        app.select_menu_mouse(moved(8, 5));
        assert_eq!(app.select_menu.as_ref().unwrap().highlight, 2);
        // Hovering off the popup leaves the highlight (and the menu) alone.
        app.select_menu_mouse(moved(8, 30));
        assert!(app.select_menu.is_some());
        assert_eq!(app.select_menu.as_ref().unwrap().highlight, 2);
    }
}

#[cfg(test)]
mod gopher_column_tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[tokio::test]
    async fn gopher_plus_terminal_information_key_opens_a_view_and_returns_to_details() {
        use crossterm::event::Event;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let bytes = crate::gopher::file_tests::webp();
        let metadata = format!(
            "+INFO: 0Picture\t/image\t127.0.0.1\t{port}\t+\r\n+VIEWS:\r\n image/webp: <1k>\r\n"
        )
        .into_bytes();
        let server = tokio::spawn(async move {
            for (request, body) in [
                (b"/image\t!\r\n".as_slice(), metadata),
                (b"/image\t+image/webp\r\n", bytes),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut got = Vec::new();
                while !got.ends_with(b"\r\n") {
                    got.push(stream.read_u8().await.unwrap());
                }
                assert_eq!(got, request);
                stream
                    .write_all(format!("+{}\r\n", body.len()).as_bytes())
                    .await
                    .unwrap();
                stream.write_all(&body).await.unwrap();
            }
        });
        let mut app = App::new(None, 23);
        app.picker = ratatui_image::picker::Picker::halfblocks();
        app.mode = Mode::Session;
        app.last_inner = (80, 24);
        let parent = GopherUrl::parse("gopher://example.test").unwrap();
        app.navigate_to(gopher::parse(
            &parent,
            format!("0Picture\t/image\t127.0.0.1\t{port}\t+\r\n.\r\n").into_bytes(),
            false,
            80,
        ));
        app.browser_nav(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        let message = tokio::time::timeout(
            Duration::from_secs(3),
            app.fetch_rx.as_mut().unwrap().recv(),
        )
        .await
        .unwrap()
        .unwrap();
        app.on_fetch(message);
        let doc = &app.browser.as_ref().unwrap().doc;
        let details = doc.url.clone();
        assert!(matches!(&details, Link::Gopher(url) if url.is_metadata()));
        let view = doc
            .lines
            .iter()
            .find_map(|line| match &line.link {
                Some(Link::Gopher(url)) if url.is_image() => line.link.clone(),
                _ => None,
            })
            .unwrap();
        app.browser_follow_link(view.clone());
        let message = tokio::time::timeout(
            Duration::from_secs(3),
            app.fetch_rx.as_mut().unwrap().recv(),
        )
        .await
        .unwrap()
        .unwrap();
        app.on_fetch(message);
        let image =
            tokio::time::timeout(Duration::from_secs(3), app.img_rx.as_mut().unwrap().recv())
                .await
                .unwrap()
                .unwrap();
        app.on_img(image);
        assert_eq!(app.viewer.as_ref().unwrap().url, view);
        assert!(app.file_dialog.is_none());
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)))
            .await;
        assert!(app.viewer.is_none());
        assert_eq!(app.browser.as_ref().unwrap().doc.url, details);
        assert!(app.fetch_task.is_none());
        server.await.unwrap();
    }

    fn draw_at_width(app: &mut App, width: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, 14)).unwrap();
        terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
        app.sync_browser_wrap();
        terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
        terminal
    }

    #[tokio::test]
    async fn gopher_centered_terminal_preserves_labels_and_gutter_hit_testing_on_resize() {
        let mut app = App::new(None, 23);
        app.mode = Mode::Session;
        app.last_inner = (120, 11);
        let url = gopher::GopherUrl::parse("gopher://example.test").unwrap();
        let label = "x".repeat(34);
        let raw = format!("0{label}\t/a\texample.test\t70\r\n1Next\t/b\texample.test\t70\r\n.\r\n");
        app.on_gopher_reply(
            url,
            crate::text_reply::Reply {
                body: raw.as_bytes().to_vec(),
                finished: true,
                notice: None,
            },
        );
        let terminal = draw_at_width(&mut app, 122);
        let buffer = terminal.backend().buffer();
        assert_eq!(
            app.last_inner,
            (120, 11),
            "viewport geometry remains full width"
        );
        assert_eq!(
            app.last_content_area,
            ratatui::layout::Rect::new(44, 1, 34, 11)
        );
        assert_eq!(buffer[(43, 1)].symbol(), " ");
        assert_eq!(buffer[(44, 1)].symbol(), "x");
        assert_eq!(buffer[(77, 1)].symbol(), "x");
        assert_eq!(app.gopher_hit_test(43, 1), None);
        assert_eq!(app.gopher_hit_test(44, 1), Some(0));
        assert_eq!(app.gopher_hit_test(78, 1), None);

        draw_at_width(&mut app, 26);
        assert_eq!(app.last_content_area.x, 1);
        assert_eq!(app.last_content_area.width, 24);
        assert_eq!(
            app.gopher_hit_test(2, 2),
            Some(0),
            "wrapped rows keep their owner"
        );
        assert!(
            app.pending_browser_wrap_target().is_none(),
            "resize settles"
        );

        draw_at_width(&mut app, 143);
        assert_eq!(app.last_inner.0, 141);
        assert_eq!(
            app.last_content_area.x, 54,
            "odd spare width rounds only at paint"
        );
        assert_eq!(app.last_content_area.width, 34);
        assert_eq!(app.browser.as_ref().unwrap().doc.lines[0].text, label);
        assert_eq!(app.browser.as_ref().unwrap().doc.raw, raw.as_bytes());
        assert_eq!(app.browser.as_ref().unwrap().selected, Some(0));

        app.navigate_to(App::about_doc(
            "about:test".into(),
            "other protocol".into(),
            141,
        ));
        draw_at_width(&mut app, 143);
        assert_eq!(app.last_content_area.x, 1);
        assert_eq!(app.last_content_area.width, 141);
    }

    #[tokio::test]
    async fn gopher_centered_terminal_expands_for_wide_text_and_clears_stale_pan() {
        let mut app = App::new(None, 23);
        app.mode = Mode::Session;
        app.last_inner = (60, 11);
        let url = gopher::GopherUrl::parse("gopher://example.test/0/phlog").unwrap();
        let raw = format!("  {}MARK\r\n", "x".repeat(82));
        app.on_gopher_reply(
            url,
            crate::text_reply::Reply {
                body: raw.as_bytes().to_vec(),
                finished: true,
                notice: None,
            },
        );
        app.reply_view_action("wrap", Some(false));
        draw_at_width(&mut app, 62);
        app.browser_nav(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        assert_eq!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .text_view()
                .unwrap()
                .horizontal,
            8
        );

        let terminal = draw_at_width(&mut app, 122);
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.doc.text_view().unwrap().horizontal, 0);
        assert_eq!(g.doc.lines.len(), 1);
        assert_eq!(g.doc.lines[0].text, raw.trim_end_matches(['\r', '\n']));
        assert_eq!(
            app.last_content_area,
            ratatui::layout::Rect::new(17, 1, 88, 11)
        );
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(17, 1)].symbol(), " ");
        assert_eq!(buffer[(18, 1)].symbol(), " ");
        assert_eq!(buffer[(19, 1)].symbol(), "x");
        assert_eq!(buffer[(101, 1)].symbol(), "M");
        assert_eq!(buffer[(104, 1)].symbol(), "K");
    }
}

#[cfg(test)]
mod finger_tests {
    use super::*;
    use crate::finger::Reply;

    fn url(user: &str) -> oneshot::OneShotUrl {
        oneshot::OneShotUrl::parse(&format!("finger://example.test/{user}")).unwrap()
    }
    fn reply(body: &str, finished: bool) -> Reply {
        Reply {
            body: body.as_bytes().to_vec(),
            finished,
            notice: None,
        }
    }

    #[tokio::test]
    async fn finger_encoding_and_resize_settle_without_losing_view_state() {
        let mut app = App::new(None, 23);
        app.last_inner = (20, 10);
        app.on_finger_reply(url("alice"), reply("a\tb\r\n", true));
        app.encoding = Encoding::Cp437;
        assert!(app.pending_browser_wrap_target().is_none());
        app.reply_view_action("wrap", Some(true));
        app.last_inner = (12, 10);
        assert!(app.pending_browser_wrap_target().is_some());
        app.sync_browser_wrap();
        assert!(app.pending_browser_wrap_target().is_none());
        assert!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .finger
                .as_ref()
                .unwrap()
                .wrap
        );
        assert_eq!(app.browser.as_ref().unwrap().doc.lines[0].text, "a       b");
    }

    #[tokio::test]
    async fn finger_terminal_paints_tabs_wide_text_and_horizontal_pan() {
        let mut app = App::new(None, 23);
        app.mode = Mode::Session;
        app.last_inner = (28, 9);
        app.on_finger_reply(
            url("alice"),
            reply(
                "Login:\tAlice\r\n界界\r\n012345678901234567890123456789MARK\r\n",
                true,
            ),
        );
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 12)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let screen = |terminal: &ratatui::Terminal<ratatui::backend::TestBackend>| -> String {
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        };
        let before = screen(&terminal);
        assert!(before.contains("Login:  Alice"));
        assert!(before.contains("界 界 "));
        assert!(!before.contains("MARK"));
        app.browser_nav(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(screen(&terminal).contains("MARK"));
        app.reply_view_action("wrap", Some(true));
        assert_eq!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .finger
                .as_ref()
                .unwrap()
                .horizontal,
            0
        );
    }

    #[tokio::test]
    async fn finger_find_reveals_offscreen_text_and_updates_without_jumping() {
        let mut app = App::new(None, 23);
        app.last_inner = (28, 9);
        let first = format!("{}needle\r\n", "x".repeat(40));
        app.on_finger_reply(url("alice"), reply(&first, false));
        app.open_find();
        app.input = "needle".into();
        app.recompute_find();
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 1);
        let g = app.browser.as_ref().unwrap();
        let pan = g.doc.finger.as_ref().unwrap().horizontal;
        let scroll = g.scroll;
        assert!(pan > 0);
        app.on_finger_reply(url("alice"), reply(&format!("{first}needle\r\n"), false));
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 2);
        assert_eq!(app.find.as_ref().unwrap().current, Some(0));
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.scroll, scroll);
        assert_eq!(g.doc.finger.as_ref().unwrap().horizontal, pan);
    }

    #[tokio::test]
    async fn finger_stream_commits_history_once_and_stop_preserves_text() {
        let mut app = App::new(None, 23);
        app.last_inner = (80, 10);
        app.on_finger_reply(url("alice"), reply("old\r\n", true));
        app.query_fetch_started = false;
        app.on_finger_reply(url("bob"), reply("first\r\n", false));
        app.on_finger_reply(url("bob"), reply("first\r\nsecond\r\n", false));
        assert_eq!(app.browser.as_ref().unwrap().history.len(), 1);
        app.stop_loading();
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.doc.raw, b"first\r\nsecond\r\n");
        assert!(!g.doc.finger.as_ref().unwrap().loading);
        assert!(g.doc.lines.last().unwrap().text.contains("stopped"));
        app.browser_back();
        assert_eq!(
            app.browser.as_ref().unwrap().doc.url,
            Link::OneShot(url("alice"))
        );
    }

    #[tokio::test]
    async fn finger_manual_refresh_compares_only_the_previous_reply() {
        let mut app = App::new(None, 23);
        app.last_inner = (80, 10);
        for text in ["first\r\n", "second\r\n", "third\r\n"] {
            app.query_fetch_started = false;
            app.replace_nav = app.browser.is_some();
            app.on_finger_reply(url("alice"), reply(text, true));
        }
        let g = app.browser.as_ref().unwrap();
        assert!(g.history.is_empty());
        assert_eq!(
            g.doc.finger.as_ref().unwrap().previous.as_deref(),
            Some(b"second\r\n".as_slice())
        );
        app.reply_view_action("changes", Some(true));
        assert!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .lines
                .iter()
                .any(|line| line.text == "+ third")
        );
        app.mode = Mode::Session;
        let before = app.browser_frame_sig();
        assert!(before.is_some());
        app.browser.as_mut().unwrap().doc.lines[0].text = "same-length edited content".into();
        assert_ne!(
            before,
            app.browser_frame_sig(),
            "text changes must invalidate the frame"
        );
        app.retire_fetch("stopped");
        app.replace_nav = true;
        app.on_finger_reply(
            url("alice"),
            Reply {
                notice: Some("Incomplete".into()),
                ..reply("partial", true)
            },
        );
        app.retire_fetch("stopped");
        app.replace_nav = true;
        app.on_finger_reply(url("alice"), reply("complete", true));
        assert_eq!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .finger
                .as_ref()
                .unwrap()
                .previous
                .as_deref(),
            Some(b"third\r\n".as_slice())
        );
    }

    #[tokio::test]
    async fn finger_replacing_fetch_closes_the_old_socket() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut target = url("alice");
        target.host = "127.0.0.1".into();
        target.port = listener.local_addr().unwrap().port();
        let mut app = App::new(None, 23);
        app.start_fetch(Link::OneShot(target.clone()));
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut request = [0; 7];
        socket.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"alice\r\n");
        app.start_fetch(Link::OneShot(target));
        let n = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut request))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0, "superseded request must actually close TCP");
        app.stop_loading();
    }
}

#[cfg(test)]
mod whois_tests {
    use super::*;

    fn url(query: &str) -> oneshot::OneShotUrl {
        crate::whois::server_target("example.test", query).unwrap()
    }
    fn reply(query: &str, bytes: &[u8], finished: bool) -> crate::whois::Reply {
        let mut reply = crate::whois::Reply::from_bytes(url(query), bytes.to_vec());
        reply.finished = finished;
        if !finished {
            reply.hops[0].state = crate::whois::HopState::Receiving;
        }
        reply
    }

    #[tokio::test]
    async fn whois_summary_insertion_anchors_scroll_and_local_sections_do_not_fetch() {
        let mut app = App::new(None, 23);
        app.last_inner = (80, 6);
        let first = "Domain Name: example.com\nRegistrar: Example Registrar\nCreation Date: 2001-01-01\nName Server: ns.example.com\n";
        app.on_whois_reply(
            url("example.com"),
            reply("example.com", first.as_bytes(), false),
        );
        let g = app.browser.as_mut().unwrap();
        let anchor = g
            .doc
            .lines
            .iter()
            .position(|line| line.text.starts_with("Registered"))
            .unwrap();
        g.scroll = anchor;
        let anchor_text = g.doc.lines[anchor].text.clone();
        let next =
            format!("{first}Registrant Organization: Later Organization\nRegistrant Country: NL\n");
        app.on_whois_reply(
            url("example.com"),
            reply("example.com", next.as_bytes(), true),
        );
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.doc.lines[g.scroll].text, anchor_text);
        app.browser_follow_link(crate::registration::Section::Raw.action());
        assert!(app.fetch_task.is_none() && app.fetch_rx.is_none());
        assert_eq!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .whois
                .as_ref()
                .unwrap()
                .section,
            crate::registration::Section::Raw
        );
        app.browser_follow_link(crate::registration::Section::Summary.action());
        assert!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .lines
                .iter()
                .any(|line| line.text.contains("Later Organization"))
        );
    }

    #[tokio::test]
    async fn rdap_terminal_uses_record_view_and_exports_original_json() {
        let response = crate::rdap::tests::response(
            serde_json::json!({"objectClassName":"domain", "ldhName":"example.test", "secureDNS":{"delegationSigned":true}}),
        );
        let raw = response.body.clone();
        let payload = prepare_http_payload(
            response,
            (80, 24),
            (8, 16),
            Default::default(),
            true,
            None,
            None,
        )
        .await;
        let Payload::Rdap(page) = payload else {
            panic!("RDAP must not enter HTML/JS layout")
        };
        let mut app = App::new(None, 23);
        app.last_inner = (80, 24);
        app.navigate_to(crate::rdap::render(page, 80));
        assert!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .lines
                .iter()
                .any(|line| line.text.contains("Signed delegation"))
        );
        app.browser_follow_link(crate::registration::Section::Raw.action());
        assert!(app.fetch_task.is_none());
        app.save_whois(None);
        assert_eq!(app.file_dialog.as_ref().unwrap().offer.body, raw);
        assert_eq!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .rdap
                .as_ref()
                .unwrap()
                .section,
            crate::registration::Section::Raw
        );
    }

    #[tokio::test]
    async fn whois_terminal_stream_preserves_find_pan_selection_and_save_bytes() {
        let mut app = App::new(None, 23);
        app.last_inner = (38, 8);
        let first = format!("{}needle\r\nURL: https://example.test/\r\n", "x".repeat(60));
        app.on_whois_reply(
            url("example.com"),
            reply("example.com", first.as_bytes(), false),
        );
        app.open_find();
        app.input = "needle".into();
        app.recompute_find();
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 1);
        let g = app.browser.as_ref().unwrap();
        let pan = g.doc.text_view().unwrap().horizontal;
        let scroll = g.scroll;
        assert!(pan > 0);
        let selected = g
            .doc
            .lines
            .iter()
            .position(|line| matches!(&line.link, Some(Link::Http(_))))
            .unwrap();
        let selected_link = g.doc.lines[selected].link.clone();
        app.browser.as_mut().unwrap().selected = Some(selected);
        let second = format!("{first}needle\r\n");
        app.on_whois_reply(
            url("example.com"),
            reply("example.com", second.as_bytes(), false),
        );
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.scroll, scroll);
        assert_eq!(g.doc.text_view().unwrap().horizontal, pan);
        assert_eq!(g.doc.lines[g.selected.unwrap()].link, selected_link);
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 2);
        app.whois_encoding(Some(crate::whois::Encoding::Latin1));
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 2);
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.doc.lines[g.selected.unwrap()].link, selected_link);
        app.stop_loading();
        let page = app.browser.as_ref().unwrap().doc.whois.as_ref().unwrap();
        assert_eq!(&*page.reply.hops[0].body, second.as_bytes());
        assert!(page.reply.finished && page.reply.notice.is_some());
        app.save_whois(Some(1));
        assert_eq!(
            app.file_dialog.as_ref().unwrap().offer.body,
            second.as_bytes()
        );
        assert!(!app.file_dialog.as_ref().unwrap().offer.fetch_body);
    }

    #[tokio::test]
    async fn whois_terminal_history_refresh_wrap_and_encoding_keep_originals() {
        let mut app = App::new(None, 23);
        app.last_inner = (80, 10);
        app.on_whois_reply(url("old"), reply("old", b"old", true));
        app.query_fetch_started = false;
        app.on_whois_reply(url("new"), reply("new", b"name:\tAndr\xe9\r\n", false));
        app.on_whois_reply(url("new"), reply("new", b"name:\tAndr\xe9\r\n", true));
        assert_eq!(app.browser.as_ref().unwrap().history.len(), 1);
        assert!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .lines
                .iter()
                .any(|line| line.text == "name:   André")
        );
        app.reply_view_action("wrap", Some(true));
        app.whois_encoding(Some(crate::whois::Encoding::Latin1));
        app.last_inner = (20, 10);
        app.sync_browser_wrap();
        assert!(app.pending_browser_wrap_target().is_none());
        app.query_fetch_started = false;
        app.replace_nav = true;
        app.on_whois_reply(url("new"), reply("new", b"name: changed\r\n", true));
        app.reply_view_action("changes", Some(true));
        let g = app.browser.as_ref().unwrap();
        assert_eq!(g.history.len(), 1);
        assert!(
            g.doc
                .lines
                .iter()
                .any(|line| line.text == "+ name: changed")
        );
        let page = g.doc.whois.as_ref().unwrap();
        assert!(page.view.wrap);
        assert_eq!(page.encoding, crate::whois::Encoding::Latin1);
        assert_eq!(
            &*page.previous.as_ref().unwrap().hops[0].body,
            b"name:\tAndr\xe9\r\n"
        );
        app.browser_back();
        assert_eq!(
            app.browser.as_ref().unwrap().doc.url,
            Link::OneShot(url("old"))
        );
    }
}

#[cfg(test)]
mod dict_tests {
    use super::*;
    #[tokio::test]
    async fn dict_empty_catalog_search_all_prompts_before_sending_a_word() {
        let mut app = App::new(None, 23);
        app.last_inner = (60, 20);
        let target = crate::dict::Target::parse("dict://example.test/d::wn")
            .unwrap()
            .catalog(crate::dict::Operation::Databases);
        app.on_dict_reply(
            target,
            crate::dict::Reply {
                finished: true,
                complete: true,
                ..Default::default()
            },
        );
        let link = app
            .browser
            .as_ref()
            .unwrap()
            .doc
            .lines
            .iter()
            .find(|line| line.text == "Search all dictionaries")
            .unwrap()
            .link
            .clone()
            .unwrap();
        app.browser_follow_link(link);
        assert_eq!(app.mode, Mode::Command);
        assert!(app.fetch_task.is_none());
        let command = format!("{}\"ice cream\"", app.input);
        let lookup = crate::dict::command_target(command.strip_prefix("dict ").unwrap()).unwrap();
        assert_eq!(lookup.host, "example.test");
        assert_eq!(lookup.database, "*");
        assert_eq!(lookup.word, "ice cream");
    }

    #[tokio::test]
    async fn dict_terminal_keeps_source_raw_view_and_exports_while_streaming() {
        let mut app = App::new(None, 23);
        app.last_inner = (60, 20);
        let target = crate::dict::Target::parse("dict://example.test/d:word:*").unwrap();
        let mut reply = crate::dict::Reply {
            raw: std::sync::Arc::new(b"exact\r\n".to_vec()),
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
        app.on_dict_reply(target.clone(), reply.clone());
        app.browser_follow_link(crate::dict::Action::Select(1).link());
        app.on_dict_reply(target.clone(), reply.clone());
        assert_eq!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .dict
                .as_ref()
                .unwrap()
                .selected,
            1
        );
        app.browser_follow_link(crate::dict::Action::Section(crate::dict::Section::Raw).link());
        app.on_dict_reply(target.clone(), reply.clone());
        assert_eq!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .dict
                .as_ref()
                .unwrap()
                .section,
            crate::dict::Section::Raw
        );
        app.save_whois(None);
        assert_eq!(app.file_dialog.as_ref().unwrap().offer.body, b"exact\r\n");
        app.file_dialog = None;
        app.last_inner = (24, 12);
        app.sync_browser_wrap();
        assert_eq!(
            app.browser
                .as_ref()
                .unwrap()
                .doc
                .dict
                .as_ref()
                .unwrap()
                .selected,
            1
        );
        app.browser_follow_link(crate::dict::Action::Lookup.link());
        assert_eq!(app.mode, Mode::Command);
        assert!(app.input.contains("--server \"example.test\""));
        app.mode = Mode::Session;
        app.retire_fetch("Incomplete reply: stopped");
        let page = app.browser.as_ref().unwrap().doc.dict.as_ref().unwrap();
        assert!(page.reply.finished && !page.reply.complete);
        assert_eq!(page.reply.definitions.len(), 2);
    }
    #[tokio::test]
    async fn dict_terminal_command_and_encoded_links_preserve_query_fields() {
        let mut app = App::new(None, 23);
        app.execute_command("dict --database wn \"ice cream\" 127.0.0.1:9")
            .await;
        assert!(
            app.status.contains("dict://127.0.0.1:9/d:ice%20cream:wn"),
            "{}",
            app.status
        );
        app.retire_fetch("stopped");
        app.execute_command("DICT://127.0.0.1:9/m:neo::prefix")
            .await;
        assert!(app.status.contains("/m:neo:!:prefix"), "{}", app.status);
        app.retire_fetch("stopped");
    }
}

#[cfg(test)]
mod file_picker_tests {
    use super::*;
    use crate::js::{FilePickerRequest, PageCmd};
    use crossterm::event::{Event, KeyCode, KeyEvent};
    use ratatui::{Terminal, backend::TestBackend};

    fn request(request: u64) -> FilePickerRequest {
        FilePickerRequest {
            request,
            accept: String::from(".txt"),
            multiple: false,
            directory: false,
        }
    }

    #[tokio::test]
    async fn terminal_input_picker_keyboard_pointer_and_cancel() {
        use crate::input_picker::Action;
        let mut app = App::new(None, 23);
        app.last_inner = (72, 24);
        app.last_content_area = ratatui::layout::Rect::new(0, 1, 72, 24);
        let url = url::Url::parse("https://example.com/form").unwrap();
        app.navigate_to(crate::http::parse(&url,"text/html",br#"<form><input type=date name=day value=2024-02-28>
            <input id=name name=town list=l><datalist id=l><option disabled>Old<option>Berlin<option>Tokyo</datalist></form>"#,72,0,&Default::default()));
        let key = |code| Event::Key(KeyEvent::from(code));
        let value = |app: &App, index: usize| {
            app.browser.as_ref().unwrap().doc.forms[0].fields[index]
                .value
                .clone()
        };
        app.form_interact(0, 0);
        assert!(app.input_picker.is_some());
        app.on_terminal_event(key(KeyCode::Right)).await;
        app.on_terminal_event(key(KeyCode::Esc)).await;
        assert!(app.input_picker.is_none());
        assert_eq!(value(&app, 0), "2024-02-28");
        app.form_interact(0, 0);
        app.on_terminal_event(key(KeyCode::Right)).await;
        app.on_terminal_event(key(KeyCode::Enter)).await;
        assert_eq!(value(&app, 0), "2024-02-29");
        app.form_interact(0, 1);
        app.on_terminal_event(Event::Paste("TOK".into())).await;
        let mut terminal = Terminal::new(TestBackend::new(72, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            screen.contains("Tokyo") && !screen.contains("Berlin"),
            "{screen}"
        );
        let (r, _) = app
            .input_picker_cells
            .iter()
            .find(|(_, a)| matches!(a, Action::Suggest(_)))
            .unwrap();
        app.on_mouse_event(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x + 1,
            row: r.y,
            modifiers: KeyModifiers::empty(),
        });
        assert!(app.input_picker.is_none());
        assert_eq!(value(&app, 1), "Tokyo");
    }

    #[tokio::test]
    async fn file_prompts_are_modal_one_at_a_time_and_answer_the_live_page() {
        // HTML #show-the-picker,-if-applicable: one prompt at a time; the
        // user's choice or dismissal answers the page.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
        std::fs::write(dir.path().join("b.png"), b"b").unwrap();
        let mut app = App::new(None, 23);
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        app.file_picker_dir = Some(dir.path().to_path_buf());
        app.open_file_picker(request(4));
        app.open_file_picker(request(5));
        assert_eq!(app.pending_file_pickers.len(), 1, "the second prompt waits");
        // Tab completes in the picker instead of toggling the console.
        let mode = app.mode;
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Tab)))
            .await;
        assert_eq!(app.mode, mode);
        assert!(
            matches!(rx.try_recv(), Ok(PageCmd::SystemFocus(true))),
            "native keyboard focus precedes the picker response"
        );
        let picker = app.file_picker.as_ref().expect("picker stays open");
        assert_eq!(
            picker
                .entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["..", "a.txt"],
            "accept hides other types"
        );
        // The picker draws over the browser panel.
        let mut terminal = Terminal::new(TestBackend::new(70, 20)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("CHOOSE FILE"), "{screen}");
        assert!(screen.contains("a.txt"), "{screen}");
        assert!(app.last_file_picker_rows.is_some());
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
            .await;
        match rx.try_recv() {
            Ok(PageCmd::FilePickerResult { request, files }) => {
                assert_eq!(request, 4);
                assert_eq!(files, Some(vec![dir.path().join("a.txt")]));
            }
            other => panic!("expected a picker result, got {other:?}"),
        }
        assert_eq!(
            app.file_picker.as_ref().map(|picker| picker.request),
            Some(5)
        );
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Esc)))
            .await;
        match rx.try_recv() {
            Ok(PageCmd::FilePickerResult {
                request: 5,
                files: None,
            }) => {}
            other => panic!("expected a dismissal, got {other:?}"),
        }
        assert!(app.file_picker.is_none());
        // Leaving the page drops its prompts.
        app.open_file_picker(request(6));
        app.drop_live_page();
        assert!(app.file_picker.is_none() && app.pending_file_pickers.is_empty());
    }

    #[tokio::test]
    async fn leaving_a_page_that_listens_for_beforeunload_asks_it_first() {
        // HTML #navigate from the browser's interface: the terminal asks a
        // live page that listens for beforeunload (PageCmd::CheckUnload)
        // before it leaves, and its unload prompt is modal until answered.
        let mut app = App::new(None, 23);
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        app.live_page = Some(crate::js::PageHandle::from_test_sender(tx));
        app.on_page_evt_inner(crate::js::PageEvt::BeforeUnloadListeners(true));
        app.leave_page(Leave::Open(String::from("https://example.test/"), None));
        let request = match rx.try_recv() {
            Ok(PageCmd::CheckUnload { request }) => request,
            other => panic!("expected a check, got {other:?}"),
        };
        assert!(app.fetch_rx.is_none(), "the navigation waits");
        // The page asks the user; every key belongs to the question.
        let (answer, mut reply) = tokio::sync::oneshot::channel();
        app.on_page_evt_inner(crate::js::PageEvt::UnloadPrompt(
            crate::js::UnloadPrompt::new(answer),
        ));
        assert!(app.status.contains("Leave this page?"), "{}", app.status);
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Tab)))
            .await;
        assert!(app.unload_prompt.is_some());
        assert!(
            matches!(rx.try_recv(), Ok(PageCmd::SystemFocus(true))),
            "native keyboard focus precedes later navigation commands"
        );
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Char('s'))))
            .await;
        assert_eq!(reply.try_recv(), Ok(false));
        app.on_page_evt_inner(crate::js::PageEvt::UnloadChecked {
            request,
            proceed: false,
        });
        assert!(app.pending_leave.is_none());
        assert!(app.fetch_rx.is_none(), "staying keeps the page");
        // Asked again, the page lets the user leave.
        app.leave_page(Leave::Open(String::from("https://example.test/"), None));
        let request = match rx.try_recv() {
            Ok(PageCmd::CheckUnload { request }) => request,
            other => panic!("expected a check, got {other:?}"),
        };
        app.on_page_evt_inner(crate::js::PageEvt::UnloadChecked {
            request,
            proceed: true,
        });
        assert!(app.fetch_rx.is_some(), "the navigation started");
        assert!(matches!(rx.try_recv(), Ok(PageCmd::StopLoading)));
        assert!(
            app.live_page.is_some(),
            "the old Document remains until a replacement commits"
        );
        // Killing the page retires it without unloading.
        app.stop_loading();
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn static_file_controls_choose_files_without_page_scripts() {
        // `set js off`: the painted control's activation shows the picker,
        // and its chosen file survives form re-parses for submission.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), b"static upload").unwrap();
        let base = url::Url::parse("https://ex.test/").unwrap();
        let html = "<form method=post enctype=multipart/form-data action=/up>\
                    <input type=file name=up accept=.txt><input type=submit name=go value=Go></form>";
        let mut app = App::new(None, 23);
        app.js_enabled = false;
        app.last_inner = (60, 20);
        let doc = crate::http::parse(
            &base,
            "text/html; charset=utf-8",
            html.as_bytes(),
            60,
            20,
            &crate::layout2::ImageSizes::new(),
        );
        app.navigate_to(doc);
        let fields = |app: &App| app.browser.as_ref().unwrap().doc.forms[0].fields.clone();
        assert_eq!(fields(&app)[0].row_label(), "[ Browse… ] No file selected.");
        app.file_picker_dir = Some(dir.path().to_path_buf());
        app.form_interact(0, 0);
        assert!(app.file_picker.is_some());
        app.on_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)))
            .await;
        assert!(app.file_picker.is_none());
        let field = &fields(&app)[0];
        assert_eq!(field.row_label(), "[ Browse… ] note.txt");
        let crate::doc::FieldKind::File(control) = &field.kind else {
            panic!("file field");
        };
        assert_eq!(control.files.len(), 1);
        let form = app.browser.as_ref().unwrap().doc.forms[0].clone();
        let (content_type, body) = form.entity_body(Some(1)).unwrap();
        assert!(content_type.starts_with("multipart/form-data; boundary="));
        let body = String::from_utf8(body).unwrap();
        assert!(
            body.contains(
                "filename=\"note.txt\"\r\nContent-Type: text/plain\r\n\r\nstatic upload\r\n"
            ),
            "{body}"
        );
    }
}

#[cfg(test)]
mod referrer_navigation_tests {
    use super::*;
    use crate::referrer_policy::ReferrerPolicy;

    async fn finish_fetch(app: &mut App) {
        let message = tokio::time::timeout(
            Duration::from_secs(20),
            app.fetch_rx.as_mut().unwrap().recv(),
        )
        .await
        .unwrap()
        .unwrap();
        app.on_fetch(message);
    }

    fn browsing(page: &url::Url, policy: ReferrerPolicy) -> App {
        let images = crate::layout2::ImageSizes::new();
        let mut doc = crate::http::parse(page, "text/html", b"<p>source</p>", 80, 0, &images);
        doc.referrer_policy = policy;
        let mut app = App::new(None, 23);
        app.mode = Mode::Session;
        app.last_inner = (80, 24);
        app.js_enabled = false;
        app.browser = Some(BrowserView {
            doc,
            selected: None,
            sel_item: None,
            sel_fixed: None,
            scroll: 0,
            history: vec![],
            forward: vec![],
        });
        app
    }

    #[tokio::test]
    async fn terminal_page_form_history_matches_the_planned_get_or_post() {
        let server = crate::http::referer_server::Server::start(|_| {
            (
                "text/html".into(),
                String::new(),
                b"<p>submitted</p>".to_vec(),
            )
        })
        .await;
        let page = url::Url::parse(&format!("{}/form", server.base)).unwrap();
        for (method, replace) in [
            ("get", true),
            ("post", true),
            ("get", false),
            ("post", false),
        ] {
            let mut app = browsing(&page, ReferrerPolicy::default());
            app.replace_nav = !replace;
            let mut source =
                crate::http::NavigationInitiator::document(&page, ReferrerPolicy::default());
            source.replace_submission = replace;
            app.submit_page_form(crate::js::FormSubmission {
                action: format!("{}/action", server.base),
                method: method.into(),
                content_type: crate::js::FORM_URLENCODED.into(),
                body: b"k=v".to_vec(),
                initiator: Some(Box::new(source)),
            });
            assert_eq!(app.replace_nav, replace);
            finish_fetch(&mut app).await;
            assert_eq!(
                app.browser.as_ref().unwrap().history.len(),
                usize::from(!replace),
                "{method}"
            );
            assert!(!app.replace_nav);
        }
    }

    #[tokio::test]
    async fn terminal_navigations_use_the_source_documents_referrer_policy() {
        // HTML #navigate: a link the terminal follows, a script navigation and a form
        // submission carry the source Document's referrer (Fetch #determine-requests-referrer)
        // under its policy container's policy or the hyperlink's or form's own.
        let server = crate::http::referer_server::Server::start(|_| {
            (String::from("text/plain"), String::new(), b"ok".to_vec())
        })
        .await;
        let base = server.base.clone();
        let page = url::Url::parse(&format!("{base}/doc/page?q=1")).unwrap();
        let mut app = browsing(&page, ReferrerPolicy::Origin);
        app.navigate_from_page(&format!("{base}/followed"), None);
        finish_fetch(&mut app).await;
        let mut app = browsing(&page, ReferrerPolicy::Origin);
        let mut initiator =
            crate::http::NavigationInitiator::document(&page, ReferrerPolicy::Origin);
        initiator.referrer_policy = ReferrerPolicy::NoReferrer;
        app.on_page_evt_inner(crate::js::PageEvt::Navigate(
            format!("{base}/scripted"),
            Some(Box::new(initiator)),
        ));
        finish_fetch(&mut app).await;
        let mut app = browsing(&page, ReferrerPolicy::Origin);
        let mut initiator =
            crate::http::NavigationInitiator::document(&page, ReferrerPolicy::Origin);
        initiator.referrer_policy = ReferrerPolicy::UnsafeUrl;
        app.submit_page_form(crate::js::FormSubmission {
            action: format!("{base}/posted"),
            method: String::from("post"),
            content_type: String::from(crate::js::FORM_URLENCODED),
            body: b"k=v".to_vec(),
            initiator: Some(Box::new(initiator)),
        });
        finish_fetch(&mut app).await;
        server
            .wait_for(&["/followed", "/scripted", "/posted"])
            .await;
        assert_eq!(server.referer("/followed"), Some(Some(format!("{base}/"))));
        assert_eq!(server.referer("/scripted"), Some(None));
        assert_eq!(server.referer("/posted"), Some(Some(page.to_string())));
    }

    #[tokio::test]
    async fn terminal_top_level_blob_navigation_loads_the_blob_as_a_document() {
        // File API #url-model and Fetch #scheme-fetch: navigating the top-level traversable
        // to a blob: URL loads the entry's bytes with its type, from the entry the
        // navigation's URL parse resolved or, for a URL the user enters, the page's store.
        let page = url::Url::parse("https://maker.test/app").unwrap();
        let store = crate::js::BlobMap::default();
        store.add_bytes(
            "blob:https://maker.test/5d7a",
            b"<p>made here</p>".to_vec(),
            "text/html",
        );
        let mut app = browsing(&page, ReferrerPolicy::default());
        app.browser.as_mut().unwrap().doc.blobs = Some(crate::doc::BlobsHandle(store.clone()));
        app.navigate_from_page("blob:https://maker.test/5d7a#part", None);
        finish_fetch(&mut app).await;
        let doc = &app.browser.as_ref().unwrap().doc;
        assert!(
            matches!(&doc.url, Link::Http(url) if url.as_str() == "blob:https://maker.test/5d7a#part"),
            "{:?}",
            doc.url
        );
        assert!(String::from_utf8_lossy(&doc.raw).contains("made here"));
        // A URL typed into the address bar resolves in the current page's store too.
        let mut app = browsing(&page, ReferrerPolicy::default());
        app.browser.as_mut().unwrap().doc.blobs = Some(crate::doc::BlobsHandle(store));
        app.dispatch_open("blob:https://maker.test/5d7a", None);
        finish_fetch(&mut app).await;
        let doc = &app.browser.as_ref().unwrap().doc;
        assert!(String::from_utf8_lossy(&doc.raw).contains("made here"));
        // Without an entry, the navigation is a network error.
        let mut app = browsing(&page, ReferrerPolicy::default());
        app.dispatch_open("blob:https://maker.test/missing", None);
        finish_fetch(&mut app).await;
        assert!(app.status.contains("blob URL"), "{}", app.status);
    }
}
