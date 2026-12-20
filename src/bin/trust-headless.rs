//! Window-free, scriptable page dump: navigate through the shared browser
//! controller, wait for the page to stop changing, and print its text.
//!
//! This is deliberately NOT a third frontend with its own pipeline. It drives
//! the same [`BrowserController`](trust::core::BrowserController) the terminal
//! and desktop frontends share — navigation, fetch, the resident JavaScript
//! actor, and the one CSS-pixel layout product — and then reads the
//! renderer-neutral display list those frontends paint from. Nothing here
//! initializes Ratatui, Crossterm, winit, or a terminal graphics protocol, so
//! it runs with no TTY at all.
//!
//! Completion is answered in two tiers. The engine knows exactly when it is
//! done with a document: a fetch that commits without a resident actor can
//! never render again, and an actor that classifies its document inert sends
//! `PageEvt::Static` and retires itself. The controller's
//! [`page_render_is_final`](trust::core::BrowserController::page_render_is_final)
//! verdict, and the driver trusts it outright, so a script-free page stops the
//! moment its render lands. Only a page that keeps its actor open — timers,
//! workers, hover, in-flight fetches — can refuse to answer, and for that page
//! `--settle` is a quiet-period fallback with the imprecision that implies.
//! `--timeout` is the hard wall-clock bound either way.
//!
//! Two more things a caller needs are reported rather than assumed. The closing
//! line carries what the protocol answered — `HTTP 404 (text/html)` — because a
//! dump of an error page is worthless if it cannot be told from a dump of the
//! page that was asked for; the page's own status note is the wrong source, since
//! a resident script actor replaces it the moment it repaints. And the text is
//! capped at `--max-chars` characters, because a page of plain text is unbounded.
//!
//! Geometry: layout and the CSSOM viewport are reported against the synthetic
//! `--width`/`--height` viewport exactly as the desktop frontend reports them
//! against its window. The terminal cell model does not exist here, so the
//! 1x1-cell desktop adapter is the only meaningful mapping.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::time::{Duration, Instant};

use url::Url;

use trust::accessibility::SemanticTree;
use trust::core::{
    BrowserController, BrowserPage, ButtonState, CssPoint, CssSize, FetchedDocument, PointerButton,
    UserAction,
};
use trust::core::{Key, KeyInput, KeyState};
use trust::doc::{Doc, Link};
use trust::dom::PseudoEl;
use trust::js::{PointerMetadata, RangePointer};
use trust::render::picker::Dialog;
use trust::render::{DisplayCommand, PagePaint};

/// One positioned text run lifted out of the display list.
struct Run {
    y: f32,
    x: f32,
    width: f32,
    height: f32,
    text: String,
    link: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    /// Visual-order text read from the display list.
    Text,
    /// The accessible role/name/bounds tree.
    Semantic,
}

/// How the driver decided to stop waiting, reported on every run so the
/// difference between an engine verdict and a clock guess stays visible.
#[derive(PartialEq, Eq)]
enum Settle {
    /// The engine says no further render will arrive for this document.
    Engine,
    /// The page kept its actor open and merely stopped changing.
    Quiet,
    /// The caller's patience ran out.
    Timeout,
}

#[derive(Clone)]
enum Interaction {
    Click(CssPoint),
    Tap(CssPoint),
    Drag { points: Vec<CssPoint>, cancel: bool },
    Key(String),
}

#[derive(Clone)]
struct Options {
    address: String,
    width: f32,
    height: f32,
    timeout: Duration,
    settle: Duration,
    format: Format,
    list_links: bool,
    max_chars: usize,
    js_diagnostics: bool,
    focused: bool,
    site_data: bool,
    popup_limit: u8,
    allow_autoplay: bool,
    virtual_fullscreen: bool,
    /// Explicit user steps, in order, after the page settles.
    interactions: Vec<Interaction>,
    /// The quiet period after each click (default: `settle`).
    click_settle: Option<Duration>,
}

const USAGE: &str = "\
usage: trust-headless [options] URL|FILE

  --width N       CSS viewport width in CSS pixels (default 1024)
  --height N      CSS viewport height in CSS pixels (default 768)
  --timeout SECS  stop waiting after this long (default 10)
  --settle SECS   for a page that never goes inert, stop once it has been this
                  long quiet (default 0.75; 0 waits for the engine verdict only)
  --max-chars N   print at most N characters of page text (default 8000;
                  unlimited keeps the whole page)
  --format F      text (default) or semantic
  --links         also list every linked target found in the page
  --js-diagnostics  print the last page-script outcome: JS errors, console
                  output, module skips, panic flag, and fetch count
  --focused       model a foreground window with keyboard focus
  --virtual-fullscreen  model fullscreen on the headless viewport (still needs activation)
  --allow-popups  allow up to 16 additional headless windows during the dump
  --popup-limit N allow up to N additional headless windows (1 to 32)
  --allow-autoplay  allow silent media and Web Audio to start without a gesture
  --site-data     load the saved profile's bookmarked-site cookies and
                  storage (under XDG_DATA_HOME) and write changes back to it
  --click X,Y     after the page settles, click this viewport point as the
                  desktop does, then settle again (repeatable; the dump and
                  snapshot show the final page)
  --tap X,Y       tap a viewport point with a primary touch contact
  --drag X,Y,X,Y[,X,Y...]  drag through viewport points and release
  --drag-cancel X,Y,X,Y[,X,Y...]  drag and press Escape before release
  --key KEY       press and release a UI Events key, e.g. F4, ArrowDown,
                  Enter, Escape or a single character. Modifier prefixes
                  are supported, e.g. Alt+Shift+B (repeatable)
  --click-settle SECONDS  quiet period after each action (default: --settle)
  -h, --help      show this message

Exit status: 0 when the dump is complete, 1 when no page loaded, 2 on a bad
command line, 3 when text was dumped but the page never stopped changing. A
page that answers 404 or 500 still exits 0: the fetch worked, and what the
server said is in the closing line for the caller to decide about.
";

fn drag_points(raw: &str) -> Option<Vec<CssPoint>> {
    let coordinate = |value: &str| value.trim().parse::<f32>().ok().filter(|v| v.is_finite());
    let mut points = Vec::new();
    let mut coords = raw.split(',');
    while let Some(x) = coords.next() {
        points.push(CssPoint::new(coordinate(x)?, coordinate(coords.next()?)?));
    }
    (points.len() >= 2).then_some(points)
}

fn parse_args() -> Result<Option<Options>, String> {
    parse_options(std::env::args().skip(1))
}
fn parse_options(mut args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut address: Option<String> = None;
    let mut width = 1024.0f32;
    let mut height = 768.0f32;
    let mut timeout = 10.0f32;
    let mut settle = 0.75f32;
    let mut format = Format::Text;
    let mut list_links = false;
    let mut max_chars = 8000usize;
    let mut js_diagnostics = false;
    let mut focused = false;
    let mut site_data = false;
    let mut popup_limit = 0;
    let mut interactions = Vec::new();
    let mut click_settle = None;

    let mut allow_autoplay = false;
    let mut virtual_fullscreen = false;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "-h" | "--help" => return Ok(None),
            "--width" => width = number("--width", &mut args)?,
            "--height" => height = number("--height", &mut args)?,
            "--timeout" => timeout = number("--timeout", &mut args)?,
            "--settle" => settle = number("--settle", &mut args)?,
            "--format" => {
                format = match string("--format", &mut args)?.as_str() {
                    "text" => Format::Text,
                    "semantic" => Format::Semantic,
                    other => {
                        return Err(format!(
                            "unknown format {other:?} (expected text or semantic)"
                        ));
                    }
                };
            }
            "--links" => list_links = true,
            "--focused" => focused = true,
            "--allow-popups" => popup_limit = DEFAULT_POPUPS,
            "--popup-limit" => {
                let raw = string("--popup-limit", &mut args)?;
                popup_limit = raw
                    .parse::<u8>()
                    .ok()
                    .filter(|n| (1..=MAX_POPUPS).contains(n))
                    .ok_or_else(|| {
                        format!("--popup-limit needs an integer from 1 to {MAX_POPUPS}, got {raw}")
                    })?;
            }
            "--allow-autoplay" => allow_autoplay = true,
            "--virtual-fullscreen" => virtual_fullscreen = true,
            "--js-diagnostics" => js_diagnostics = true,
            "--site-data" => site_data = true,
            "--click" | "--tap" => {
                let raw = string(&argument, &mut args)?;
                let point = raw
                    .split_once(',')
                    .and_then(|(x, y)| Some((x.trim().parse().ok()?, y.trim().parse().ok()?)))
                    .filter(|(x, y): &(f32, f32)| x.is_finite() && y.is_finite())
                    .ok_or_else(|| format!("{argument} needs X,Y in CSS pixels, got {raw}"))?;
                let point = CssPoint::new(point.0, point.1);
                interactions.push(if argument == "--tap" {
                    Interaction::Tap(point)
                } else {
                    Interaction::Click(point)
                });
            }
            "--drag" | "--drag-cancel" => {
                let raw = string(&argument, &mut args)?;
                let points = drag_points(&raw).ok_or_else(|| {
                    format!("{argument} needs at least two X,Y points in CSS pixels, got {raw}")
                })?;
                interactions.push(Interaction::Drag {
                    points,
                    cancel: argument == "--drag-cancel",
                });
            }
            "--key" => {
                let key = string("--key", &mut args)?;
                if key.is_empty() || key.chars().any(char::is_control) {
                    return Err("--key needs a key name or a character".into());
                }
                interactions.push(Interaction::Key(key));
            }
            "--click-settle" => {
                click_settle = Some(Duration::from_secs_f32(
                    number("--click-settle", &mut args)?.max(0.0),
                ));
            }
            "--max-chars" => {
                let raw = string("--max-chars", &mut args)?;
                max_chars = match raw.as_str() {
                    "unlimited" => 0,
                    _ => raw
                        .parse::<usize>()
                        .map_err(|_| format!("--max-chars needs a count, got {raw}"))?,
                };
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other} (try --help)"));
            }
            _ if address.is_none() => address = Some(argument),
            _ => return Err(String::from("more than one URL or file path was given")),
        }
    }

    let Some(address) = address else {
        return Err(String::from("a URL or file path is required (try --help)"));
    };
    Ok(Some(Options {
        address,
        width: positive(width, "the viewport")?,
        height: positive(height, "the viewport")?,
        timeout: Duration::from_secs_f32(timeout.max(0.05)),
        settle: Duration::from_secs_f32(settle.max(0.0)),
        format,
        list_links,
        max_chars,
        js_diagnostics,
        focused,
        site_data,
        popup_limit,
        interactions,
        allow_autoplay,
        virtual_fullscreen,
        click_settle,
    }))
}

fn positive(value: f32, what: &str) -> Result<f32, String> {
    if !value.is_finite() || value < 1.0 {
        return Err(format!("{what} must be at least one CSS pixel"));
    }
    Ok(value)
}

fn number(option: &str, args: &mut impl Iterator<Item = String>) -> Result<f32, String> {
    let raw = string(option, args)?;
    raw.parse::<f32>()
        .map_err(|_| format!("{option} needs a number, got {raw}"))
}

fn string(option: &str, args: &mut impl Iterator<Item = String>) -> Result<String, String> {
    args.next()
        .ok_or_else(|| format!("{option} requires a value"))
}

fn main() {
    trust::dom::set_grid_output(false);
    let options = match parse_args() {
        Ok(Some(options)) => options,
        Ok(None) => {
            print!("{USAGE}");
            return;
        }
        Err(error) => {
            eprintln!("trust-headless: {error}");
            eprint!("{USAGE}");
            std::process::exit(2);
        }
    };

    // Media plays in silent real time: a headless render has no listener.
    trust::media::audio::disable_device_output();
    // Site storage is opt-in: without it a dump never reads or writes the profile.
    let site_data = options.site_data;
    if site_data && let Err(error) = trust::site_storage::initialize() {
        eprintln!("trust-headless: site data: {error}");
        std::process::exit(1);
    }
    let mut outcome = match try_run(options) {
        Ok(complete) => Ok(complete),
        Err(error) => Err(error.to_string()),
    };
    if site_data
        && let Err(error) = trust::site_storage::shutdown()
        && outcome.is_ok()
    {
        outcome = Err(format!("site data: {error}"));
    }
    // Navigation boundaries are where the allocator's arenas get their largest
    // one-off reclaim, and this process exits after exactly one of them.
    trust::release_allocator_memory();
    match outcome {
        Ok(true) => {}
        Ok(false) => std::process::exit(3),
        Err(error) => {
            eprintln!("trust-headless: {error}");
            std::process::exit(1);
        }
    }
}

/// One page, dumped: returns whether the text is a complete picture of the page
/// as opposed to whatever it looked like when `--timeout` expired.
fn try_run(options: Options) -> Result<bool, Box<dyn Error>> {
    // Warm the page engine while the runtime starts and the document is
    // fetched. Only a click can lead this single-document dump to another
    // navigation, so only then does a navigation warm a further spare.
    if trust::js::enable_spare_page_engine(!options.interactions.is_empty())
        && trust::js::start_address_may_use_page_engine(&options.address)
    {
        trust::js::prewarm_page_engine();
    }
    // Multi-thread like the desktop frontend: the controller spawns fetch,
    // image, and resident-actor work on this handle and reports back over its
    // channel, so the pump loop must let those tasks advance.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("trust-headless-net")
        .build()?;
    let outcome = runtime.block_on(async {
        let mut controller = BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            CssSize::new(options.width, options.height),
        );
        let outcome = navigate_and_settle(&mut controller, &options).await;
        // Close the actor's event receiver before joining the page thread.
        // A parser waiting on a deferred fetch can otherwise stay parked
        // after the snapshot's hard timeout.
        controller.handle_action(UserAction::Kill);
        outcome
    });
    trust::js::shutdown_page_threads();
    outcome
}

/// HTML #the-rules-for-choosing-a-navigable. An explicit test preference
/// can enable auxiliary browsing contexts without touching the desktop or
/// fabricating user activation. Keep the original window as the dump target.
/// One lifetime budget also bounds chains of new browsing context groups.
const DEFAULT_POPUPS: u8 = 16;
const MAX_POPUPS: u8 = 32;

// Fullscreen #dom-element-requestfullscreen and #dom-document-exitfullscreen.
// The virtual screen has the same size as the normal viewport and no
// window chrome. Only acknowledge changes already authorized by the page
// actor. This neither grants activation nor opens a native window.
fn acknowledge_virtual_fullscreen(window: &mut BrowserController, enabled: bool) -> bool {
    use trust::core::FullscreenChange;
    if !enabled {
        return false;
    }
    let mut changed = false;
    while let Some(change) = window.take_fullscreen_change() {
        match change {
            FullscreenChange::Enter(request) | FullscreenChange::Exit(Some(request)) => {
                window.handle_action(UserAction::FullscreenResult { request, ok: true });
            }
            FullscreenChange::Exit(None) => {}
        }
        changed = true;
    }
    changed
}

#[derive(Default)]
struct SecondaryWindows {
    virtual_fullscreen: bool,
    limit: u8,
    opened: u8,
    windows: Vec<BrowserController>,
}

impl SecondaryWindows {
    fn new(limit: u8, virtual_fullscreen: bool) -> Self {
        Self {
            limit,
            virtual_fullscreen,
            opened: 0,
            windows: Vec::new(),
        }
    }

    fn configure(&self, window: &mut BrowserController, screen: CssSize) {
        window.set_virtual_screen(screen);
        window.set_fullscreen_available(self.virtual_fullscreen);
        window.set_new_traversables_available(true);
        window.set_popup_allowance(self.limit - self.opened);
    }

    /// Pump the same window channels as desktop tabs. A secondary load
    /// can still post a message to the opener before its quiet period ends.
    fn pump(&mut self, main: &mut BrowserController, viewport: CssSize) -> bool {
        use trust::core::NewTraversableRequest;
        let mut busy = false;
        let mut requests = Vec::new();
        while let Some(request) = main.take_new_traversable() {
            requests.push(request);
        }
        self.windows.retain_mut(|window| {
            let outcome = window.process_async_events();
            busy |= acknowledge_virtual_fullscreen(window, self.virtual_fullscreen);
            while let Some(request) = window.take_new_traversable() {
                requests.push(request);
            }
            if window.take_close_request() {
                window.close();
                busy = true;
                return false;
            }
            busy |= window.is_loading()
                || window.page_awaiting_dom_content_loaded()
                || (outcome.invalidated && !window.animation_frames_only());
            true
        });
        for request in requests {
            if self.opened == self.limit {
                break;
            }
            self.opened += 1;
            let mut child = main.new_in_same_profile(|| {}, viewport);
            self.configure(&mut child, viewport);
            match request {
                NewTraversableRequest::Navigate(navigation) => {
                    child.open_new_traversable(navigation)
                }
                NewTraversableRequest::Auxiliary(auxiliary) => child.adopt_auxiliary(auxiliary),
            }
            self.windows.push(child);
            busy = true;
        }
        busy
    }
}

impl Drop for SecondaryWindows {
    fn drop(&mut self) {
        for window in &mut self.windows {
            window.handle_action(UserAction::Kill);
        }
    }
}

/// Process events until the current document settles (see [`Settle`]),
/// measuring the timeout and quiet period from `started`.
async fn settle_page(
    controller: &mut BrowserController,
    secondary: &mut SecondaryWindows,
    options: &Options,
    started: Instant,
    timeline_origin: &mut Option<Instant>,
) -> Settle {
    let mut last_change = started;
    let mut revision = controller.snapshot().page_revision;
    let mut settled = Settle::Timeout;
    loop {
        let outcome = controller.process_async_events();
        let fullscreen_changed =
            acknowledge_virtual_fullscreen(controller, options.virtual_fullscreen);
        let secondary_busy = options.popup_limit > 0
            && secondary.pump(controller, CssSize::new(options.width, options.height));
        let snapshot = controller.snapshot();
        let now = Instant::now();
        // CSS animation frames keep a live page changing forever; the
        // document is settled once anything else stops changing.
        if fullscreen_changed
            || secondary_busy
            || ((outcome.invalidated || snapshot.page_revision != revision)
                && !controller.animation_frames_only())
        {
            last_change = now;
        }
        revision = snapshot.page_revision;
        if timeline_origin.is_none() && controller.current_page().is_some() {
            *timeline_origin = Some(now);
        }
        if now - started >= options.timeout {
            break;
        }
        // Prefer the engine's own verdict: a document is final once its fetch
        // committed without an actor, or once that actor classified the document
        // inert and retired itself. Nothing is guessed from a clock in that case,
        // so a script-free page never pays the settle window.
        if controller.page_render_is_final() {
            settled = Settle::Engine;
            break;
        }
        // A page that keeps its actor open (timers, workers, hover, fetches)
        // can settle after a quiet period. HTML #the-end runs deferred
        // scripts before DOMContentLoaded. Wait for those initialization
        // steps even when the actor has already presented a frame.
        if options.settle > Duration::ZERO
            && !snapshot.loading
            && !controller.page_awaiting_dom_content_loaded()
            && snapshot.page_revision > 0
            && now - last_change >= options.settle
        {
            settled = Settle::Quiet;
            break;
        }
        // Yield so the fetch, image, and actor tasks can run between drains.
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    settled
}

/// Replay one primary click at a viewport point as the graphical frontend
/// delivers it: pointer motion and hover, press and release to the page
/// actor and the browser, then activation of the hit target. Describes the
/// hit for the log.
fn replay_click(
    controller: &mut BrowserController,
    options: &Options,
    point: CssPoint,
    serial: u32,
    touch: bool,
) -> String {
    let viewport = CssSize::new(options.width, options.height);
    let scene = controller
        .current_page()
        .and_then(BrowserPage::rendered_page)
        .map(|rendered| {
            trust::render::chromeless_interactive_scene(
                &rendered.layout.paint,
                viewport,
                controller.interaction(),
            )
        });
    let hit = scene.as_ref().and_then(|scene| scene.page_hit_at(point));
    let actor = hit.as_ref().and_then(|hit| {
        hit.actor.or(match &hit.link {
            Some(Link::JsClick { node, .. }) => Some(*node),
            _ => None,
        })
    });
    let geometry = hit
        .as_ref()
        .and_then(|hit| scene.as_ref()?.range_control(hit.node));
    let slider_part = geometry.and_then(|geometry| {
        if geometry.is_on_thumb(point) {
            Some(PseudoEl::SliderThumb)
        } else if geometry.is_on_fill(point) {
            Some(PseudoEl::SliderFill)
        } else if geometry.is_on_track(point) {
            Some(PseudoEl::SliderTrack)
        } else {
            None
        }
    });
    let metadata = PointerMetadata {
        slider_part,
        ..PointerMetadata::default()
    };
    let range = geometry.and_then(|geometry| {
        let node = actor?;
        let fraction = geometry.unit_at(point)?.clamp(0.0, 1.0);
        Some((
            node,
            (slider_part != Some(PseudoEl::SliderThumb)).then_some(fraction),
        ))
    });
    if !touch {
        controller.handle_action(UserAction::PointerMove(point));
        controller.handle_action(UserAction::PageHover {
            actor,
            position: point,
            metadata,
        });
    }
    for pressed in [true, false] {
        let range = range.map(|(node, fraction)| {
            if pressed {
                RangePointer::Begin {
                    node,
                    serial,
                    fraction,
                }
            } else {
                RangePointer::End {
                    node,
                    serial,
                    fraction,
                }
            }
        });
        if touch {
            use trust::touch::{TouchInput, TouchPhase};
            controller.handle_action(UserAction::PageTouch(TouchInput {
                id: ((serial % 2_000_000_000) as i32) + 2,
                phase: if pressed {
                    TouchPhase::Down
                } else {
                    TouchPhase::Up
                },
                node: actor,
                position: point,
                metadata: PointerMetadata { range, ..metadata },
                pressure: if pressed { 0.5 } else { 0. },
                primary: true,
                mouse: false,
                tap: !pressed,
            }));
            continue;
        }
        controller.handle_action(UserAction::PagePointerButton {
            actor,
            position: point,
            pressed,
            button: 0,
            metadata: PointerMetadata { range, ..metadata },
        });
        controller.handle_action(UserAction::PointerButton {
            position: point,
            button: PointerButton::Primary,
            state: if pressed {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            },
        });
    }
    // UI Events #handle-native-mouse-click: a live page's actor dispatched
    // the click of that release itself, with its activation behavior, as in
    // trust-desktop. A static page has no actor: activate the hit here.
    let live = controller.page_is_live();
    let Some(hit) = hit else {
        return String::from(if live {
            "no activatable region (the page dispatched its own click)"
        } else {
            "nothing activatable"
        });
    };
    let activation = match (&hit.link, hit.actor) {
        (Some(Link::Media(_)), _) => hit.link.clone(),
        _ if live => None,
        (link, actor) => link.clone().or_else(|| {
            actor.map(|node| Link::JsClick {
                node,
                href: String::new(),
            })
        }),
    };
    let description = format!(
        "node {} link {:?} actor {:?}",
        hit.node, hit.link, hit.actor
    );
    if !live
        && let Some(Link::Form { form, field }) = &activation
        && controller.request_static_picker(*form, *field)
    {
        return description;
    }
    if let Some(link) = activation {
        controller.handle_action(UserAction::Activate(link));
    }
    description
}

/// Replay actual primary pointer transitions. Let motion reach the live
/// page before release even with a coalescing hover channel. A script
/// may change layout while the pointer is down, so hit-test each step.
async fn replay_drag(
    controller: &mut BrowserController,
    options: &Options,
    points: &[CssPoint],
    cancel: bool,
    serial: u32,
) {
    let viewport = CssSize::new(options.width, options.height);
    let hit = |c: &BrowserController, position: CssPoint| {
        let scene = c
            .current_page()
            .and_then(BrowserPage::rendered_page)
            .map(|page| {
                trust::render::chromeless_interactive_scene(
                    &page.layout.paint,
                    viewport,
                    c.interaction(),
                )
            });
        let node = scene
            .as_ref()
            .and_then(|s| s.page_hit_at(position))
            .and_then(|hit| {
                hit.actor.or(match hit.link {
                    Some(Link::JsClick { node, .. }) => Some(node),
                    _ => None,
                })
            });
        let point = scene.as_ref().and_then(|s| s.text_point_at(position));
        (
            node,
            PointerMetadata {
                selection: Some(trust::js::PointerSelection::new(point, serial)),
                screen: Some((f64::from(position.x), f64::from(position.y))),
                ..Default::default()
            },
        )
    };
    let [from, .., to] = points else {
        return;
    };
    let (from, to) = (*from, *to);
    let (actor, metadata) = hit(controller, from);
    let generation = controller.document_generation();
    controller.handle_action(UserAction::PointerMove(from));
    controller.handle_action(UserAction::PagePointerButton {
        actor,
        position: from,
        pressed: true,
        button: 0,
        metadata,
    });
    for &point in &points[1..] {
        let (actor, metadata) = hit(controller, point);
        controller.handle_action(UserAction::PointerMove(point));
        controller.handle_action(UserAction::PageHover {
            actor,
            position: point,
            metadata,
        });
        let movement = Instant::now();
        while movement.elapsed() < Duration::from_millis(240) {
            controller.process_async_events();
            if controller.document_generation() != generation {
                return;
            }
            if (controller.drag_feedback().is_some()
                && movement.elapsed() >= Duration::from_millis(16))
                || !controller.page_is_live()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
    }
    if let Some(feedback) = controller.drag_feedback() {
        eprintln!(
            "[drag] source {} effect {:?}",
            feedback.node, feedback.operation
        );
    }
    if cancel {
        let mut input = replay_key("Escape");
        controller.handle_action(UserAction::Key(input.clone()));
        input.state = KeyState::Released;
        controller.handle_action(UserAction::Key(input));
    }
    let (actor, metadata) = hit(controller, to);
    controller.handle_action(UserAction::PagePointerButton {
        actor,
        position: to,
        pressed: false,
        button: 0,
        metadata,
    });
}

fn replay_key(mut key: &str) -> KeyInput {
    let mut modifiers = trust::core::Modifiers::default();
    while let Some((prefix, rest)) = key.split_once('+')
        && !rest.is_empty()
    {
        match prefix {
            "Alt" => modifiers.alt = true,
            "Shift" => modifiers.shift = true,
            "Ctrl" | "Control" => modifiers.control = true,
            "Meta" => modifiers.meta = true,
            _ => break,
        }
        key = rest;
    }
    let key = match key {
        "Enter" => Key::Enter,
        "Tab" => Key::Tab,
        "Backspace" => Key::Backspace,
        "Delete" => Key::Delete,
        "Escape" => Key::Escape,
        "ArrowLeft" => Key::ArrowLeft,
        "ArrowRight" => Key::ArrowRight,
        "ArrowUp" => Key::ArrowUp,
        "ArrowDown" => Key::ArrowDown,
        "PageUp" => Key::PageUp,
        "PageDown" => Key::PageDown,
        "Home" => Key::Home,
        "End" => Key::End,
        s if s.chars().count() == 1 => Key::Character(s.to_owned()),
        other => Key::Other(other.to_owned()),
    };
    KeyInput {
        code: match &key {
            Key::Character(ch) if ch.len() == 1 && ch.as_bytes()[0].is_ascii_alphabetic() => {
                format!("Key{}", ch.to_ascii_uppercase())
            }
            Key::Character(ch) if ch.len() == 1 && ch.as_bytes()[0].is_ascii_digit() => {
                format!("Digit{ch}")
            }
            Key::Character(_) => String::new(),
            _ => key.dom_name().to_owned(),
        },
        key,
        location: 0,
        state: KeyState::Pressed,
        modifiers,
        repeat: false,
        composing: false,
    }
}

/// Drive one navigation to a settled page and print it.
async fn navigate_and_settle(
    controller: &mut BrowserController,
    options: &Options,
) -> Result<bool, Box<dyn Error>> {
    // HTML #tlbc-system-focus: model a focused window when a test
    // requests one, or when the caller sends genuine interaction steps.
    if options.focused || !options.interactions.is_empty() {
        controller.handle_action(UserAction::Focus(true));
    }
    controller.set_allow_autoplay(options.allow_autoplay);
    controller.set_fullscreen_available(options.virtual_fullscreen);
    let mut secondary = SecondaryWindows::new(options.popup_limit, options.virtual_fullscreen);
    if options.popup_limit > 0 {
        secondary.configure(controller, CssSize::new(options.width, options.height));
    }
    controller.handle_action(UserAction::Navigate(options.address.clone()));

    let started = Instant::now();
    // Web Animations #document-timelines: like the desktop frontend, the
    // timeline starts once the navigation has produced its document.
    let mut timeline_origin: Option<Instant> = None;
    let mut settled = settle_page(
        controller,
        &mut secondary,
        options,
        started,
        &mut timeline_origin,
    )
    .await;
    let mut dialog = None;
    let viewport = trust::render::CssRect::new(0., 0., options.width, options.height);
    for (index, step) in options.interactions.iter().enumerate() {
        Dialog::sync(&mut dialog, controller);
        let mut outcome = trust::input_picker::Outcome::Continue;
        let message = match step {
            Interaction::Click(point) | Interaction::Tap(point) => {
                let touch = matches!(step, Interaction::Tap(_));
                let kind = if touch { "tap" } else { "click" };
                let target = if let Some(picker) = &mut dialog {
                    let action = picker.hit(viewport, *point);
                    outcome = picker.activate(action);
                    format!("picker {action:?}")
                } else {
                    replay_click(
                        controller,
                        options,
                        *point,
                        (index as u32).wrapping_add(1),
                        touch,
                    )
                };
                eprintln!("[{kind}] {},{} hit {target}", point.x, point.y);
                format!("[{kind}] {},{}", point.x, point.y)
            }
            Interaction::Drag { points, cancel } => {
                let from = points.first().unwrap();
                let to = points.last().unwrap();
                if dialog.is_none() {
                    replay_drag(
                        controller,
                        options,
                        points,
                        *cancel,
                        (index as u32).wrapping_add(1),
                    )
                    .await;
                }
                format!("[drag] {},{} to {},{}", from.x, from.y, to.x, to.y)
            }
            Interaction::Key(key) => {
                let mut input = replay_key(key);
                let text = if let Key::Character(s) = &input.key {
                    Some(s.as_str())
                } else {
                    None
                };
                let description = if text.is_some() { "character" } else { key };
                if let Some(picker) = &mut dialog {
                    outcome = picker.key(&input, text);
                } else {
                    // UI Events #event-type-keydown and Input Events 2 §6.
                    // Use the desktop's actor-owned editing default, after
                    // key handlers have settled focus and cancellation.
                    let action = match text {
                        Some(text)
                            if !input.modifiers.alt
                                && !input.modifiers.control
                                && !input.modifiers.meta
                                && !text.chars().any(char::is_control) =>
                        {
                            UserAction::PageEditKey {
                                node: None,
                                input: input.clone(),
                                text: Some(text.to_owned()),
                            }
                        }
                        _ => UserAction::Key(input.clone()),
                    };
                    controller.handle_action(action);
                    input.state = KeyState::Released;
                    controller.handle_action(UserAction::Key(input));
                }
                format!("[key] {description}")
            }
        };
        if let Some((form, field, value)) = Dialog::finish(&mut dialog, controller, outcome) {
            controller.apply_static_picker(form, field, value);
        }
        let clicked = Instant::now();
        let after = Options {
            settle: options.click_settle.unwrap_or(options.settle),
            ..options.clone()
        };
        settled = settle_page(
            controller,
            &mut secondary,
            &after,
            clicked,
            &mut timeline_origin,
        )
        .await;
        let address = controller
            .current_page()
            .map_or_else(|| String::from("(no page)"), BrowserPage::address);
        eprintln!(
            "{message} settled after {} ms at {address}",
            clicked.elapsed().as_millis()
        );
    }
    Dialog::sync(&mut dialog, controller);

    let snapshot = controller.snapshot();
    let Some(page) = controller.current_page() else {
        return Err(format!("no page loaded: {}", snapshot.status).into());
    };

    // Relative `href` values are resolved against the address that answered,
    // exactly as a click resolves them.
    let base = document_base(page);

    // A line-model protocol document has no layout product; fall back to the
    // protocol-neutral Doc the desktop adapter parses for it.
    let rendered = page.rendered_page();
    let fallback: Option<Doc> = match rendered {
        None => trust::render::documents::document(page),
        Some(_) => None,
    };

    let mut links: Vec<String> = Vec::new();
    let body = match (rendered, fallback.as_ref()) {
        (Some(rendered), _) if options.format == Format::Semantic => {
            semantic_text(&rendered.semantics, &mut links)
        }
        (Some(rendered), _) => {
            let runs = collect_runs(&rendered.layout.paint, base.as_ref());
            if options.list_links {
                links_of(&runs, &mut links);
            }
            lines_of_runs(&runs).join("\n")
        }
        (None, Some(doc)) if doc.lines.is_empty() => {
            return Err(format!("page {} produced no readable text", page.address()).into());
        }
        (None, Some(doc)) => doc
            .lines
            .iter()
            .map(|line| {
                let text = line.text.trim_end();
                match &line.link {
                    Some(link) if options.list_links => format!("{text}\t{link}"),
                    _ => text.to_string(),
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        (None, None) => {
            return Err(format!(
                "no readable presentation for {}: {}",
                page.address(),
                snapshot.status
            )
            .into());
        }
    };

    let waited = started.elapsed();
    // What the protocol answered is a fact about the document, and the
    // controller's status is not it: the status set when a fetch commits is
    // replaced by a resident actor's own note as soon as it repaints, so a
    // server's 404 vanishes behind "Page updated". A caller reading this dump
    // needs to know whether the page it asked for is the page it got.
    let verdict = describe_fetch(&page.document);
    let full = body.chars().count();
    let body = cap_to_chars(body, options.max_chars);
    let capped = body.chars().count() != full;
    let how = match settled {
        Settle::Engine => String::from("the engine reports this render is final"),
        Settle::Quiet => format!(
            "quiet for {}s while the page kept its actor open",
            options.settle.as_secs_f32()
        ),
        Settle::Timeout => format!(
            "timed out after {}s without the engine calling it final",
            options.timeout.as_secs_f32()
        ),
    };
    eprintln!(
        "trust-headless: {} · {}{} · {}x{} CSS px · {} in {}ms ({})",
        page.address(),
        verdict,
        if capped {
            format!(
                " · text capped at {} of {full} characters",
                options.max_chars
            )
        } else {
            String::new()
        },
        options.width as u32,
        options.height as u32,
        how,
        waited.as_millis(),
        if settled == Settle::Timeout {
            "INCOMPLETE"
        } else {
            "ok"
        }
    );
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    use std::io::Write;
    let _ = out.write_all(body.as_bytes());
    if !body.is_empty() {
        let _ = out.write_all(b"\n");
    }
    if options.list_links && !links.is_empty() {
        let _ = out.write_all(b"\n--- links ---\n");
        for link in links {
            let _ = writeln!(out, "{link}");
        }
    }
    if options.js_diagnostics {
        match controller.last_js_outcome() {
            Some(outcome) => {
                if !outcome.errors.is_empty() {
                    eprintln!("[js-errors] {} error(s):", outcome.errors.len());
                    for error in &outcome.errors {
                        eprintln!("  {error}");
                    }
                }
                if !outcome.console.is_empty() {
                    eprintln!("[js-console] {} line(s):", outcome.console.len());
                    for line in &outcome.console {
                        eprintln!("  {line}");
                    }
                }
                eprintln!(
                    "[js-outcome] panicked={} modules_skipped={} fetches={}",
                    outcome.panicked, outcome.modules_skipped, outcome.fetches
                );
            }
            None => eprintln!("[js-outcome] none (page ran no script render event)"),
        }
    }
    let _ = out.flush();
    if let Some(path) = std::env::var_os("TRUST_HEADLESS_PNG")
        && let Some((layout, store, loaded, failed)) =
            snapshot_with_images(controller, options).await
    {
        // A document that went final at once would otherwise be captured
        // at the first frame of its CSS animations. Let animated pages run
        // for the settle time, as an interactive viewer would see them.
        let origin = timeline_origin.unwrap_or(started);
        if layout.paint.has_css_animations() {
            tokio::time::sleep(options.settle.saturating_sub(origin.elapsed())).await;
        }
        // Web Animations #document-timelines: a page actor's paint carries
        // the timeline its animations' start times are measured on.
        let timeline = layout
            .paint
            .timeline_seconds()
            .unwrap_or_else(|| origin.elapsed().as_secs_f32());
        let frame = trust::render::headless::render_interactive_paint(
            &layout.paint,
            CssSize::new(options.width, options.height),
            store,
            timeline,
            dialog.as_mut(),
            controller.interaction(),
        )?;
        trust::render::headless::write_png(&frame, path)?;
        eprintln!("[snapshot] display list with {loaded} image(s) loaded, {failed} failed");
    }
    Ok(settled != Settle::Timeout)
}

/// The images one snapshot round presents: eager, painted and near-viewport
/// lazy images not yet `settled` (decoded or failed), at most
/// [`SNAPSHOT_IMAGE_LIMIT`].
///
/// HTML #lazy-loading-attributes: a live document's `loading=lazy` image
/// requests wait for its lazy load resumption steps, which only its lazy load
/// intersection observer (or a switch to the Eager state) runs. Presentation
/// waits for the document's own response, so a painted lazy image the page
/// will not resume at this viewport would hold the snapshot until its deadline.
/// As in the desktop frontend, live lazy images come only from the deferred
/// images within two viewport heights, inside the page's own lazy load scroll
/// margin. A page that is no longer live runs no observer and is presented
/// from direct fetches, so its painted requests are all taken.
fn snapshot_image_sources(
    rendered: &trust::http::RenderedPage,
    viewport_height: f32,
    scroll_y: f32,
    live: bool,
    settled: impl Fn(&str) -> bool,
) -> Vec<String> {
    // Match the translated viewport used for painting. Bound the
    // look-ahead on both sides so a jump down a long page never waits
    // for skipped lazy resources. Prefer the viewport at the batch limit.
    let near_top = scroll_y - viewport_height;
    let near_bottom = scroll_y + viewport_height * 2.;
    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    for source in rendered
        .deferred_images
        .iter()
        .filter(|image| {
            image.fixed
                || (image.rect.y < near_bottom && image.rect.y + image.rect.height >= near_top)
        })
        .map(|image| &image.source)
        .chain(&rendered.eager_image_urls)
        .chain(
            rendered
                .layout
                .paint
                .image_requests
                .iter()
                .filter(|request| !live || !rendered.lazy_image_handles.contains(&request.handle))
                .map(|request| &request.source),
        )
    {
        if !settled(source) && seen.insert(source.as_str()) {
            sources.push(source.clone());
            if sources.len() == SNAPSHOT_IMAGE_LIMIT {
                break;
            }
        }
    }
    sources
}

/// Images one snapshot round may start, and how long all rounds may take.
const SNAPSHOT_IMAGE_LIMIT: usize = 200;
const SNAPSHOT_IMAGE_DEADLINE: Duration = Duration::from_secs(20);

/// The page's layout and decoded images for a PNG snapshot. Like the desktop
/// frontend, fetch the eager, painted and near-viewport image sources, decode
/// them, and lay the page out again with their intrinsic sizes (in the page
/// actor when it is live), repeating while that reveals further images.
async fn snapshot_with_images(
    controller: &mut BrowserController,
    options: &Options,
) -> Option<(
    std::sync::Arc<trust::layout2::PixelLayout>,
    trust::render::ImageStore,
    usize,
    usize,
)> {
    use futures::StreamExt;
    let deadline = Instant::now() + SNAPSHOT_IMAGE_DEADLINE;
    let mut sizes = trust::layout2::ImageSizes::new();
    let mut decoded: HashMap<String, trust::render::ImageResource> = HashMap::new();
    let mut failed: HashSet<String> = HashSet::new();
    let mut relaid: Option<trust::http::RenderedPage> = None;
    loop {
        let page = controller.current_page()?;
        let FetchedDocument::Http(response) = &page.document else {
            break;
        };
        let rendered = relaid.as_ref().or(page.rendered_page())?;
        let sources = snapshot_image_sources(
            rendered,
            options.height,
            controller.interaction().scroll.y,
            controller.page_is_live(),
            |source| decoded.contains_key(source) || failed.contains(source),
        );
        let remaining = deadline.saturating_duration_since(Instant::now());
        if sources.is_empty() || remaining.is_zero() {
            break;
        }
        let base = response.url.clone();
        let blobs = response.blobs.clone();
        // The live document owns its image requests; present its responses.
        let images = response.images.clone();
        let referrer_policy = trust::http::response_referrer_policy(response);
        let restricted = rendered.cookie_restricted_images.clone();
        let results: Vec<_> = futures::stream::iter(sources)
            .map(|source| {
                let (base, blobs, images) = (base.clone(), blobs.clone(), images.clone());
                let restricted = restricted.contains(&source);
                async move {
                    let fetched = tokio::time::timeout(
                        remaining,
                        trust::http::fetch_presentation_image(
                            &base,
                            &source,
                            blobs.as_ref(),
                            images.as_deref(),
                            restricted,
                            referrer_policy,
                        ),
                    )
                    .await
                    .unwrap_or_else(|_| Err(String::from("timed out")));
                    let image = match fetched {
                        Ok(bytes) => {
                            let decode_source = source.clone();
                            tokio::task::spawn_blocking(move || {
                                trust::img::decode_graphical_image_for_source(&decode_source, bytes)
                            })
                            .await
                            .map_err(|error| error.to_string())
                            .and_then(|result| result)
                            .map(|decoded| decoded.image)
                        }
                        Err(error) => Err(error),
                    };
                    (source, image)
                }
            })
            .buffer_unordered(8)
            .collect()
            .await;
        for (source, image) in results {
            match image {
                Ok(image) => {
                    sizes.insert(source.clone(), (image.width, image.height));
                    decoded.insert(source, image);
                }
                Err(_) => {
                    failed.insert(source);
                }
            }
        }
        if controller.page_is_live() {
            let before = controller.current_page()?.rendered_revision();
            if !controller.send_image_sizes(&sizes) {
                break;
            }
            // The document already learned the sizes of the images it
            // requested itself, so the sizes alone need not change anything.
            // Ask for a complete render after them: it reflects every image
            // completion the actor processed, even behind a long task.
            controller.request_live_resync();
            // A page that keeps rendering (marquees, timers) can publish
            // revisions the sizes have not reached yet: take the render only
            // once the actor has gone quiet after the first new revision.
            let waited = Instant::now();
            let mut last = (before, Instant::now());
            while waited.elapsed() < Duration::from_secs(5) {
                controller.process_async_events();
                let revision = controller.current_page()?.rendered_revision();
                if revision != last.0 {
                    last = (revision, Instant::now());
                } else if revision != before && last.1.elapsed() >= Duration::from_millis(400) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        } else {
            relaid = trust::http::render_html_for_environment(
                response,
                trust::layout2::Viewport::new(options.width, options.height),
                1.0,
                Some(&rendered.forms),
                &sizes,
            );
        }
    }
    let layout = match relaid {
        Some(rendered) => rendered.layout,
        None => controller.current_page()?.rendered_page()?.layout.clone(),
    };
    let store = trust::render::ImageStore::default();
    for request in &layout.paint.image_requests {
        if let Some(image) = decoded.get(&request.source) {
            store.insert(request.handle, image.clone());
        }
    }
    Some((layout, store, decoded.len(), failed.len()))
}

/// What the protocol said about a fetched document, in the same words the
/// terminal frontend puts in its status line (`core::fetched_status`) minus the
/// address, which this driver prints separately. The two copies are worth
/// keeping in step by hand rather than exporting a helper from the shared
/// controller for one driver's status line.
fn describe_fetch(document: &FetchedDocument) -> String {
    match document {
        FetchedDocument::Http(response) => {
            let media = response.content_type.split(';').next().unwrap_or("").trim();
            if response.url.scheme() == "file" {
                format!("local file ({media})")
            } else {
                format!("HTTP {} ({media})", response.status)
            }
        }
        FetchedDocument::Gemini(response) => {
            format!("Gemini {} {}", response.status, response.meta)
        }
        FetchedDocument::Whois(page) => format!(
            "WHOIS: {} bytes, {} servers",
            page.reply.bytes(),
            page.reply.hops.len()
        ),
        FetchedDocument::Gopher(page) => format!("{} bytes", page.reply.body.len()),
        FetchedDocument::OneShot(bytes) => {
            format!("{} bytes", bytes.len())
        }
        FetchedDocument::Dict(page) => page.status(),
        FetchedDocument::Finger(page) => format!("Finger: {} bytes", page.reply.body.len()),
        FetchedDocument::Rdap(page) => {
            format!("RDAP: {} bytes (HTTP {})", page.raw.len(), page.status)
        }
        // The driver prints the address of an in-process document anyway.
        FetchedDocument::Internal(_) => String::from("in-process document"),
    }
}

/// Trim text to a character budget without ending in the middle of a line when
/// a line ended recently anyway: give back whatever follows the last line break
/// in the final quarter of the budget, so a reader is not handed half a
/// sentence and nothing to tell them so.
fn cap_to_chars(text: String, max_chars: usize) -> String {
    if max_chars == 0 || text.chars().count() <= max_chars {
        return text;
    }
    let kept: String = text.chars().take(max_chars).collect();
    let earliest_useful = max_chars - max_chars / 4;
    let mut cut = None;
    // Only a break in the last quarter of the budget is worth losing text for.
    for (char_index, (byte_offset, ch)) in kept.char_indices().enumerate() {
        if ch == '\n' && char_index >= earliest_useful {
            cut = Some(byte_offset);
        }
    }
    match cut {
        Some(byte_offset) if byte_offset > 0 => kept[..byte_offset].to_string(),
        _ => kept,
    }
}

/// Lift every positioned glyph run out of the renderer-neutral display list.
///
/// The scrolled document, the viewport-fixed layers, and the top layer are all
/// part of one page's readable content, so all of them contribute. Transform
/// scopes (scroll, sticky, fixed, animated) carry the document-space offset
/// into the run's own origin, which is all a text dump needs.
fn collect_runs(paint: &PagePaint, base: Option<&Url>) -> Vec<Run> {
    let mut runs = Vec::new();
    for layer in [
        &paint.primitives,
        &paint.fixed_under_primitives,
        &paint.fixed_primitives,
    ] {
        gather(layer, &mut runs, base);
    }
    for entry in &paint.top_layer {
        gather(&entry.primitives, &mut runs, base);
    }
    runs
}

fn gather(commands: &[DisplayCommand], runs: &mut Vec<Run>, base: Option<&Url>) {
    for command in commands {
        if let DisplayCommand::GlyphRun {
            origin,
            shaped,
            link,
            ..
        } = command
        {
            let text = shaped.text.replace('\n', " ");
            if text.trim().is_empty() {
                continue;
            }
            runs.push(Run {
                y: origin.y,
                x: origin.x,
                width: shaped.advance,
                height: (shaped.ascent + shaped.descent).max(1.0),
                text,
                link: link.as_ref().and_then(|link| reported_link(link, base)),
            });
        }
    }
}

/// Group runs into visual lines and join them into readable rows.
///
/// Runs are ordered by baseline, then left-to-right within a line. Runs that
/// share a baseline (within half a line's height) are one output row; the
/// horizontal gap between two runs decides whether they join directly or with
/// a space, which is what keeps hyphenated inline styling from splitting words
/// while still separating table cells and columns. A vertical gap of more than
/// one-and-a-half lines becomes the blank line between paragraphs.
/// Word spaces measured across real pages are about a fifth of a line, and
/// gaps between unrelated boxes on the same visual line are three line-heights
/// or more. Anything past a line and a half is therefore not a word space but a
/// column or an unconnected widget, and boxes that overlap by more than a fifth
/// of a line are not adjacent text at all. Ratios are used rather than fixed
/// pixels so the rule holds at any font size or device pixel ratio.
const COLUMN_GAP_LINES: f32 = 1.5;
const OVERLAPPING_LINES: f32 = -0.2;

impl Run {
    fn bottom(&self) -> f32 {
        self.y + self.height
    }
}

/// Group runs into the visual lines they were painted on.
///
/// Runs must not simply be sorted by `y`. A heading whose second fragment sits
/// a few pixels above the first (docs.python.org's `dataclasses — Data Classes`,
/// 149.3 against 152.3) sorts first, and then every run to its left is measured
/// as though it continued rightward from the fragment: a negative gap, no space,
/// and the fragments of one heading arrive as `— Data Classesdataclasses`. So
/// runs are collected into lines by how much their vertical bands overlap, and
/// each line is read left to right on its own.
fn visual_lines<'a>(runs: &[&'a Run]) -> Vec<Vec<&'a Run>> {
    let mut ordered = runs.to_vec();
    ordered.sort_by(|a, b| {
        let center_a = a.y + a.height / 2.0;
        let center_b = b.y + b.height / 2.0;
        center_a
            .partial_cmp(&center_b)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut lines: Vec<Vec<&Run>> = Vec::new();
    let mut line: Vec<&Run> = Vec::new();
    // The band a line is measured against stays the band of the run that
    // opened it; letting it grow to the union of its members lets one tall run
    // reach down into the next line and merge them.
    let mut band = (f32::NAN, f32::NAN);
    for run in ordered {
        if line.is_empty() {
            band = (run.y, run.bottom());
            line.push(run);
            continue;
        }
        let overlap = band.1.min(run.bottom()) - band.0.max(run.y);
        if overlap >= run.height.min(band.1 - band.0) * 0.5 {
            line.push(run);
        } else {
            lines.push(std::mem::take(&mut line));
            band = (run.y, run.bottom());
            line.push(run);
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// Group runs into the blocks they were painted in.
///
/// The display list is already in the order the page drew its content, which for
/// in-flow content is document order, and geometry alone cannot separate an
/// article line from the sidebar entry beside it: a heading in one column sits in
/// the vertical band of a line in the other, so any reading order built from
/// coordinates alone interleaves them. A run continues the block being built when
/// it is on the same line, or below the previous line and still inside the same
/// column; otherwise it opens a new block.
fn painted_blocks<'a>(runs: &[&'a Run]) -> Vec<Vec<&'a Run>> {
    let mut blocks: Vec<Vec<&Run>> = Vec::new();
    let mut block: Vec<&Run> = Vec::new();
    let mut last_band = (f32::NAN, f32::NAN);
    let mut column = (f32::NAN, f32::NAN);
    for run in runs {
        if block.is_empty() {
            block.push(run);
            last_band = (run.y, run.bottom());
            column = (run.x, run.x + run.width);
            continue;
        }
        // Reaching the same band is not enough: a Wikipedia infobox title sits
        // in the vertical band of the article line beside it, and letting that
        // merge the two drops the infobox into the middle of a paragraph. A
        // block is text that is actually next to other text in it.
        let on_the_last_line = last_band.1.min(run.bottom()) - last_band.0.max(run.y)
            >= run.height.min(last_band.1 - last_band.0) * 0.5
            && run.x + run.width >= column.0 - run.height
            && run.x <= column.1 + run.height * COLUMN_GAP_LINES;
        let continues_down = run.y > last_band.0
            && run.y - last_band.1 < run.height
            && run.x + run.width > column.0
            && run.x < column.1;
        if on_the_last_line || continues_down {
            block.push(run);
            if !on_the_last_line {
                last_band = (run.y, run.bottom());
            }
            column.0 = column.0.min(run.x);
            column.1 = column.1.max(run.x + run.width);
        } else {
            blocks.push(std::mem::take(&mut block));
            block.push(run);
            last_band = (run.y, run.bottom());
            column = (run.x, run.x + run.width);
        }
    }
    if !block.is_empty() {
        blocks.push(block);
    }
    blocks
}

fn lines_of_runs(runs: &[Run]) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut previous_y = f32::NAN;

    let ordered = painted_blocks(&runs.iter().collect::<Vec<_>>())
        .into_iter()
        .flat_map(|block| visual_lines(&block))
        .collect::<Vec<Vec<_>>>();

    for mut line in ordered {
        let Some(first) = line.first().copied() else {
            continue;
        };
        // A break between paragraphs is a property of where the line sits, so
        // it is measured before the line is read, and always follows the line
        // that came before it.
        if !previous_y.is_nan() && first.y - previous_y > first.height * 1.6 {
            lines.push(String::new());
        }
        previous_y = first.y;

        // A visual line is read left to right whatever order the page drew it
        // in, which is the only reordering done here: the blocks themselves
        // stay in the order the page painted them.
        line.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
        let mut row = String::new();
        let mut right = f32::NAN;
        for run in line {
            if row.is_empty() {
                row.push_str(&run.text);
                right = run.x + run.width;
                continue;
            }
            let gap = run.x - right;
            if gap > run.height * COLUMN_GAP_LINES || gap < run.height * OVERLAPPING_LINES {
                // Either a gap no word space explains (a second column or an
                // unconnected widget on the same line) or boxes that would
                // collide if read as one sentence.
                lines.push(std::mem::take(&mut row));
            } else if gap > 0.5 {
                row.push(' ');
            }
            row.push_str(&run.text);
            right = right.max(run.x + run.width);
        }
        if !row.is_empty() {
            lines.push(row);
        }
    }

    finish_lines(lines)
}

/// Trim trailing whitespace, collapse any run of blank rows to a single
/// paragraph break, and drop leading and trailing blank rows.
fn finish_lines(lines: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines.iter().map(|line| line.trim_end().to_string()) {
        if line.trim().is_empty() {
            // A break is only meaningful between two rows of content.
            if out.is_empty() {
                continue;
            }
            if out.last().is_some_and(|last| last.trim().is_empty()) {
                continue;
            }
        }
        out.push(line);
    }
    while out.last().is_some_and(|line| line.trim().is_empty()) {
        out.pop();
    }
    out
}

/// The address that actually answered, after redirects: what a relative
/// `href` resolves against. Everything except a fetched HTTP document already
/// prints its own complete address.
fn document_base(page: &BrowserPage) -> Option<Url> {
    match &page.document {
        FetchedDocument::Http(response) => Some(response.url.clone()),
        _ => Url::parse(&page.address()).ok(),
    }
}

/// A link worth printing. A button or form control has no address to report,
/// and `Link::JsClick` carries the *raw* attribute, which is a relative
/// reference on almost every page: `/foo` on one host and `../bar.html` in one
/// directory are useless to a caller that has to guess where it was reading
/// from, so they are resolved against the document here exactly as a click
/// would resolve them.
fn reported_link(link: &Link, base: Option<&Url>) -> Option<String> {
    match link {
        Link::JsClick { href, .. } if href.trim().is_empty() => None,
        Link::JsClick { href, .. } => Some(resolve_reference(base, href.trim())),
        Link::Form { .. } => None,
        other => Some(other.to_string()),
    }
}

fn resolve_reference(base: Option<&Url>, href: &str) -> String {
    // Already absolute, including `mailto:` and friends: leave the author's
    // spelling alone.
    if Url::parse(href).is_ok() {
        return href.to_string();
    }
    base.and_then(|base| base.join(href).ok())
        .map(|resolved| resolved.to_string())
        // A reference the base cannot resolve (`javascript:…`, a bare `#` with
        // no URL to anchor) is still what the author wrote, so report it as
        // written rather than dropping the link.
        .unwrap_or_else(|| href.to_string())
}

fn links_of(runs: &[Run], out: &mut Vec<String>) {
    let mut seen = HashSet::new();
    for run in runs {
        if let Some(link) = &run.link
            && seen.insert(link.clone())
        {
            out.push(link.clone());
        }
    }
}

/// Walk the accessibility tree in tree order. Bounds are the reader's cue for
/// visual position; the walk order is the composed DOM order, which is what a
/// screen reader would speak.
fn semantic_text(tree: &SemanticTree, links: &mut Vec<String>) -> String {
    let index: HashMap<u64, &trust::accessibility::SemanticNode> =
        tree.nodes.iter().map(|node| (node.id, node)).collect();
    let mut out = String::new();
    let mut seen = HashSet::new();
    let mut stack = vec![tree.root];
    while let Some(id) = stack.pop() {
        let Some(node) = index.get(&id).copied() else {
            continue;
        };
        if !node.name.trim().is_empty() {
            let role = format!("{:?}", node.role).to_ascii_lowercase();
            out.push_str(&format!("{role} \"{}\"\n", node.name.trim()));
        }
        if node.role == trust::accessibility::Role::Link
            && let Some(href) = node.value.as_ref()
            && seen.insert(href.clone())
        {
            links.push(href.clone());
        }
        for child in node.children.iter().rev() {
            stack.push(*child);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        BrowserController, CssSize, Duration, Format, Instant, Options, Run, Settle, UserAction,
        cap_to_chars, collect_runs, describe_fetch, finish_lines, lines_of_runs, reported_link,
        resolve_reference, settle_page, snapshot_image_sources,
    };
    use trust::core::FetchedDocument;

    #[test]
    fn access_key_replay_supports_modifiers_letters_digits_and_a_literal_plus() {
        let key = super::replay_key("Alt+Shift+B");
        assert_eq!(key.key.dom_name(), "B");
        assert_eq!(key.code, "KeyB");
        assert!(key.modifiers.alt && key.modifiers.shift && !key.modifiers.control);
        assert_eq!(super::replay_key("Shift+2").code, "Digit2");
        assert_eq!(super::replay_key("Ctrl++").key.dom_name(), "+");
        assert_eq!(super::replay_key("+").key.dom_name(), "+");
        assert_eq!(super::replay_key("Shift+Tab").key, super::Key::Tab);
    }

    #[test]
    fn popup_limit_is_bounded_and_opt_in() {
        for (args, expected) in [
            (vec![], 0),
            (vec!["--allow-popups"], 16),
            (vec!["--popup-limit", "1"], 1),
            (vec!["--popup-limit", "32"], 32),
        ] {
            let args = args.into_iter().chain(["about:blank"]).map(String::from);
            assert_eq!(
                super::parse_options(args).unwrap().unwrap().popup_limit,
                expected
            );
        }
        for value in ["-1", "0", "33", "256", "2.5"] {
            let args = ["--popup-limit", value, "about:blank"]
                .into_iter()
                .map(String::from);
            assert!(super::parse_options(args).is_err());
        }
    }

    #[tokio::test]
    async fn virtual_fullscreen_requires_opt_in_and_a_gesture_and_completes_exit() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("fullscreen.html");
        std::fs::write(
            &path,
            r#"<!doctype html><style>body{margin:0}button{width:200px;height:80px}</style>
            <button>Start</button><output></output><script>
            const o=document.querySelector('output'), b=document.querySelector('button');
            const record=[document.fullscreenEnabled,navigator.userActivation.isActive];
            b.requestFullscreen().catch(e=>record.push(e.name));
            b.onclick=async()=>{
                try{
                    await b.requestFullscreen();
                    record.push(document.fullscreenElement===b);
                    await document.exitFullscreen();
                    record.push(document.fullscreenElement===null);
                }catch(e){record.push(e.name)}
                o.textContent=record.join('|');
            };
            </script>"#,
        )
        .unwrap();
        for enabled in [false, true] {
            let mut args = vec![
                url::Url::from_file_path(&path).unwrap().to_string(),
                "--click".into(),
                "34,22".into(),
            ];
            if enabled {
                args.push("--virtual-fullscreen".into());
            }
            let options = super::parse_options(args.into_iter()).unwrap().unwrap();
            let mut controller = BrowserController::new(
                tokio::runtime::Handle::current(),
                || {},
                CssSize::new(options.width, options.height),
            );
            super::navigate_and_settle(&mut controller, &options)
                .await
                .unwrap();
            let page = controller.current_page().unwrap().rendered_page().unwrap();
            let value = lines_of_runs(&collect_runs(&page.layout.paint, None)).join(" ");
            assert!(
                value.contains(if enabled {
                    "true|false|TypeError|true|true"
                } else {
                    "false|false|TypeError|TypeError"
                }),
                "{value}"
            );
            assert!(!controller.page_fullscreen());
            controller.handle_action(UserAction::Kill);
        }
    }

    #[tokio::test]
    async fn silent_autoplay_is_opt_in_and_does_not_grant_activation() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("media.html");
        std::fs::write(
            &path,
            r#"<!doctype html><output></output><script>
            const a=new Audio();
            a.play().catch(()=>{});
            document.querySelector("output").textContent=[a.paused,
                navigator.userActivation.isActive,navigator.userActivation.hasBeenActive].join("|");
        </script>"#,
        )
        .unwrap();
        for allow in [false, true] {
            let mut args = vec![url::Url::from_file_path(&path).unwrap().to_string()];
            if allow {
                args.push("--allow-autoplay".into());
            }
            let options = super::parse_options(args.into_iter()).unwrap().unwrap();
            let mut controller = BrowserController::new(
                tokio::runtime::Handle::current(),
                || {},
                CssSize::new(options.width, options.height),
            );
            super::navigate_and_settle(&mut controller, &options)
                .await
                .unwrap();
            let page = controller.current_page().unwrap().rendered_page().unwrap();
            let value = lines_of_runs(&collect_runs(&page.layout.paint, None)).join(" ");
            assert!(
                value.contains(if allow {
                    "false|false|false"
                } else {
                    "true|false|false"
                }),
                "{value}"
            );
            controller.handle_action(UserAction::Kill);
        }
    }

    #[tokio::test]
    async fn headless_popups_require_opt_in_and_respect_sandbox_and_creation_limits() {
        // HTML #the-rules-for-choosing-a-navigable, #sandboxed-auxiliary-navigation-browsing-context-flag.
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("opener.html");
        std::fs::write(&path,r#"<!doctype html><output></output><script>
            const results=[];
            const write=value=>{
                results.push(value);
                document.querySelector("output").textContent=results.join("|");
            };
            addEventListener("message",e=>write(e.data));
            const frame=document.createElement("iframe");
            frame.sandbox="allow-scripts";
            frame.srcdoc="<script>parent.postMessage(open()===null?'sandboxed':'leaked','*');<\/script>";
            document.body.appendChild(frame);
            const first=open("","first");
            write(first===null?"blocked":Origin.from(first).isSameOrigin(Origin.from(self))?"inherited":"wrong");
            write(!navigator.userActivation.isActive);
            if(first) {
                write(open("","first")===first);
                write(!!open());
                write(open()===null);
            }
        </script>"#).unwrap();
        for allow_popups in [false, true] {
            let options = Options {
                address: url::Url::from_file_path(&path).unwrap().to_string(),
                width: 540.,
                height: 240.,
                timeout: Duration::from_secs(10),
                settle: Duration::from_millis(400),
                format: Format::Text,
                list_links: false,
                max_chars: 0,
                js_diagnostics: false,
                focused: true,
                site_data: false,
                popup_limit: if allow_popups { 2 } else { 0 },
                interactions: vec![],
                allow_autoplay: false,
                virtual_fullscreen: false,
                click_settle: None,
            };
            let mut controller = BrowserController::new(
                tokio::runtime::Handle::current(),
                || {},
                CssSize::new(options.width, options.height),
            );
            let mut secondary =
                super::SecondaryWindows::new(options.popup_limit, options.virtual_fullscreen);
            if allow_popups {
                secondary.configure(&mut controller, CssSize::new(options.width, options.height));
            }
            controller.handle_action(UserAction::Focus(true));
            controller.handle_action(UserAction::Navigate(options.address.clone()));
            settle_page(
                &mut controller,
                &mut secondary,
                &options,
                Instant::now(),
                &mut None,
            )
            .await;
            let page = controller.current_page().unwrap().rendered_page().unwrap();
            let text = lines_of_runs(&collect_runs(&page.layout.paint, None)).join(" ");
            let expected = if allow_popups {
                "inherited|true|true|true|true|sandboxed"
            } else {
                "blocked|true|sandboxed"
            };
            assert!(text.contains(expected), "{allow_popups}: {text}");
            assert_eq!(secondary.opened, if allow_popups { 2 } else { 0 });
            controller.handle_action(UserAction::Kill);
        }
    }

    #[test]
    fn headless_drag_replays_ordered_waypoints_and_rejects_bad_pairs() {
        for bad in [
            "",
            "1,2",
            "1,2,,3",
            "1,2,3",
            "1,2,3,4,",
            "1,2,NaN,4",
            "1,2,3,-inf",
        ] {
            assert!(super::drag_points(bad).is_none(), "{bad}");
        }
        let points = super::drag_points(" 4,16, 22.5,-8,4,16 ").unwrap();
        assert_eq!(points.len(), 3);
        assert_eq!(points[0], points[2]);
        assert_eq!(points[1], super::CssPoint::new(22.5, -8.));
    }

    #[tokio::test]
    async fn headless_drag_targets_the_element_inside_the_child_document() {
        // HTML #drag-and-drop-processing-model. The destination frame
        // has no click handlers and accepts only a drag to its inner zone.
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("frame-drag.html");
        std::fs::write(&path,r#"<!doctype html><style>
            body{margin:0} div,iframe{position:absolute;top:0;width:180px;height:100px;border:0}
            iframe{left:220px}output{position:absolute;top:130px}</style>
            <div draggable=true id=source>Drag me</div>
            <iframe srcdoc="<div style='height:80px' ondragenter='event.preventDefault()'
                ondragover='event.preventDefault()' ondrop='event.preventDefault();parent.postMessage(event.dataTransfer.getData(&quot;text&quot;),&quot;*&quot;)'>Drop here</div>"></iframe>
            <output></output><script>
            document.querySelector('#source').ondragstart=e=>e.dataTransfer.setData('text','dropped-here');
            onmessage=e=>document.querySelector('output').textContent=e.data;
            </script>"#).unwrap();
        let options = Options {
            address: url::Url::from_file_path(path).unwrap().to_string(),
            width: 460.,
            height: 200.,
            timeout: Duration::from_secs(12),
            settle: Duration::from_millis(300),
            format: Format::Text,
            list_links: false,
            max_chars: 0,
            js_diagnostics: false,
            focused: true,
            site_data: false,
            popup_limit: 0,
            allow_autoplay: false,
            virtual_fullscreen: false,
            interactions: vec![],
            click_settle: None,
        };
        let mut controller = BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            CssSize::new(options.width, options.height),
        );
        controller.handle_action(UserAction::Focus(true));
        controller.handle_action(UserAction::Navigate(options.address.clone()));
        let mut timeline = None;
        settle_page(
            &mut controller,
            &mut Default::default(),
            &options,
            Instant::now(),
            &mut timeline,
        )
        .await;
        for cancel in [true, false] {
            super::replay_drag(
                &mut controller,
                &options,
                &[
                    super::CssPoint::new(30., 40.),
                    super::CssPoint::new(265., 40.),
                ],
                cancel,
                1,
            )
            .await;
            settle_page(
                &mut controller,
                &mut Default::default(),
                &options,
                Instant::now(),
                &mut timeline,
            )
            .await;
            let page = controller.current_page().unwrap().rendered_page().unwrap();
            let text = lines_of_runs(&collect_runs(&page.layout.paint, None)).join("\n");
            assert_eq!(text.contains("dropped-here"), !cancel, "{text}");
        }
    }

    #[tokio::test]
    async fn headless_character_keys_run_the_live_edit_after_cancelable_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("controls.html");
        std::fs::write(&path, r#"<!doctype html><meta charset=utf-8>
            <textarea>abc</textarea><input readonly value="locked"><p></p>
            <script>
            const area = document.querySelector("textarea"), log=document.querySelector("p");
            area.focus();
            area.setSelectionRange(1,2);
            const events = [];
            for (const name of ["keydown", "beforeinput", "input","keyup"]) {
                area.addEventListener(name, event => {
                    if (!event.isTrusted) throw Error("untrusted " + name);
                    if (event.key === "x" || event.data === "x") events.push(event.type);
                    if (name === "keydown" && event.key === "b") event.preventDefault();
                    if (name === "beforeinput" && event.data === "z") event.preventDefault();
                    if (name === "keyup" && event.key === "x") log.textContent=events.join();
                    if (name === "keyup" && event.key === "中") document.querySelector("input").focus();
                });
            }
            </script>"#).unwrap();
        let options = super::parse_options(
            [
                "--settle",
                "0.15",
                "--click-settle",
                "0.1",
                "--key",
                "x",
                "--key",
                "b",
                "--key",
                "z",
                "--key",
                "Ctrl+C",
                "--key",
                "中",
                "--key",
                "y",
                path.to_str().unwrap(),
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap()
        .unwrap();
        let mut controller = BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            CssSize::new(options.width, options.height),
        );
        super::navigate_and_settle(&mut controller, &options)
            .await
            .unwrap();
        let page = controller.current_page().unwrap().rendered_page().unwrap();
        let runs = collect_runs(&page.layout.paint, None);
        let text = lines_of_runs(&runs).join("\n");
        assert!(text.contains("keydown,beforeinput,input,keyup"), "{text}");
        assert_eq!(page.forms[0].fields[0].value, "ax中c");
        assert_eq!(page.forms[0].fields[1].value, "locked");
    }

    #[tokio::test]
    async fn headless_click_adjusts_a_live_range_in_painted_coordinates() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("range.html");
        std::fs::write(
            &path,
            r#"<!doctype html><style>
            html,body{margin:0}
            input{display:block;margin:0;padding:0;border:0;width:160px;height:24px;transform:translateX(40px)}
            </style><input id=slider type=range min=0 max=8 step=2 value=2><p id=events></p>
            <script>
            const slider = document.getElementById('slider');
            const events = document.getElementById('events');
            for (const type of ['input', 'change']) {
                slider.addEventListener(type, e => events.textContent += ' ' + e.type + slider.value + e.isTrusted);
            }
            </script>"#,
        ).unwrap();
        let options = Options {
            address: url::Url::from_file_path(path).unwrap().to_string(),
            width: 240.0,
            height: 120.0,
            timeout: Duration::from_secs(10),
            settle: Duration::from_millis(150),
            format: Format::Text,
            list_links: false,
            max_chars: 0,
            js_diagnostics: false,
            focused: false,
            site_data: false,
            popup_limit: 0,
            allow_autoplay: false,
            virtual_fullscreen: false,
            interactions: Vec::new(),
            click_settle: None,
        };
        let mut controller = BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            CssSize::new(options.width, options.height),
        );
        controller.handle_action(UserAction::Navigate(options.address.clone()));
        let mut timeline = None;
        settle_page(
            &mut controller,
            &mut Default::default(),
            &options,
            Instant::now(),
            &mut timeline,
        )
        .await;
        assert!(controller.page_is_live());
        let hit = super::replay_click(
            &mut controller,
            &options,
            super::CssPoint::new(195.0, 12.0),
            1,
            false,
        );
        assert!(hit.contains("Form"), "{hit}");
        settle_page(
            &mut controller,
            &mut Default::default(),
            &options,
            Instant::now(),
            &mut timeline,
        )
        .await;
        let page = controller.current_page().unwrap().rendered_page().unwrap();
        assert_eq!(page.forms[0].fields[0].value, "8");
        let runs = collect_runs(&page.layout.paint, None);
        assert!(
            lines_of_runs(&runs)
                .join("\n")
                .contains("input8true change8true")
        );
    }

    #[tokio::test]
    async fn headless_quiet_period_waits_for_deferred_script() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        use trust::referrer_policy::ReferrerPolicy;

        // HTML #the-end (local c4aab9ee4477): initial presentation can
        // precede deferred scripts and DOMContentLoaded. The quiet period
        // must still let their DOM and policy updates reach headless capture.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/page", listener.local_addr().unwrap());
        let (release_script, script_gate) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            for (path, mime, body, gate) in [
                (
                    "/page",
                    "text/html",
                    r#"<!doctype html><meta name=referrer content=unsafe-url>
                    <script defer src="/deferred.js"></script>
                    <button id="message">Shell</button><script>
                        const button = document.getElementById("message");
                        button.addEventListener("click", () => {});
                        document.addEventListener("DOMContentLoaded", () => {
                            button.textContent = window.deferredText;
                        });
                    </script>"#,
                    None,
                ),
                (
                    "/deferred.js",
                    "text/javascript",
                    r#"window.deferredText = "Deferred content";
                    document.querySelector("meta").content = "no-referrer";"#,
                    Some(script_gate),
                ),
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert!(line.starts_with(&format!("GET {path} ")), "{line}");
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                if let Some(gate) = gate {
                    gate.await.unwrap();
                }
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });

        let options = Options {
            address,
            width: 640.0,
            height: 480.0,
            timeout: Duration::from_secs(20),
            settle: Duration::from_millis(50),
            format: Format::Text,
            list_links: false,
            max_chars: 0,
            js_diagnostics: false,
            focused: false,
            site_data: false,
            popup_limit: 0,
            allow_autoplay: false,
            virtual_fullscreen: false,
            interactions: Vec::new(),
            click_settle: None,
        };
        let mut controller = BrowserController::new(
            tokio::runtime::Handle::current(),
            || {},
            CssSize::new(options.width, options.height),
        );
        controller.handle_action(UserAction::Navigate(options.address.clone()));
        tokio::time::timeout(options.timeout, async {
            while controller.current_page().is_none() {
                controller.process_async_events();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the shell should appear while the deferred response is held");
        assert!(controller.page_awaiting_dom_content_loaded());
        assert_eq!(
            controller.link_initiator().unwrap().referrer_policy,
            ReferrerPolicy::UnsafeUrl
        );

        let mut timeline_origin = None;
        let settled = {
            let mut secondary = Default::default();
            let capture = settle_page(
                &mut controller,
                &mut secondary,
                &options,
                Instant::now(),
                &mut timeline_origin,
            );
            tokio::pin!(capture);
            assert!(
                tokio::time::timeout(options.settle * 5, &mut capture)
                    .await
                    .is_err(),
                "headless reported a quiet page while a deferred script was pending"
            );
            release_script.send(()).unwrap();
            capture.await
        };
        assert!(settled == Settle::Quiet);
        assert!(!controller.page_awaiting_dom_content_loaded());
        assert_eq!(
            controller.link_initiator().unwrap().referrer_policy,
            ReferrerPolicy::NoReferrer
        );
        let page = controller.current_page().unwrap().rendered_page().unwrap();
        let runs = collect_runs(&page.layout.paint, None);
        assert!(lines_of_runs(&runs).join("\n").contains("Deferred content"));
        server.await.unwrap();
    }

    #[test]
    fn snapshots_present_lazy_images_only_inside_the_documents_lazy_margin() {
        // HTML #lazy-loading-attributes: a live document's lazy image request
        // waits for its resumption steps, which run only near the viewport.
        // Asking for a far lazy image would hold the snapshot until its
        // deadline; a page without a running observer loads it eagerly.
        let response = trust::http::Response {
            internal: None,
            service_client: None,
            url: Url::parse("https://images.example/page").unwrap(),
            status: 200,
            status_text: String::new(),
            content_type: String::from("text/html"),
            headers: Vec::new(),
            body: br#"<body style="margin:0">
                <img src="eager.png" width="10" height="10">
                <img loading="lazy" src="near.png" width="10" height="10">
                <div style="height:5000px"></div>
                <img loading="lazy" src="far.png" width="10" height="10">
                <div style="width:10px;height:10px;background-image:url(far-css.png)"></div>
            </body>"#
                .to_vec(),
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
        let rendered = trust::http::render_html_for_environment(
            &response,
            trust::layout2::Viewport::new(800.0, 600.0),
            1.0,
            None,
            &Default::default(),
        )
        .unwrap();
        let names = |live| {
            let mut names: Vec<_> = snapshot_image_sources(&rendered, 600.0, 0., live, |_| false)
                .into_iter()
                .map(|source| source.rsplit('/').next().unwrap().to_string())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(true), ["eager.png", "far-css.png", "near.png"]);
        assert_eq!(
            names(false),
            ["eager.png", "far-css.png", "far.png", "near.png"]
        );
        let scrolled = snapshot_image_sources(&rendered, 600., 5000., true, |_| false);
        assert!(scrolled.iter().any(|s| s.ends_with("far.png")));
        assert!(!scrolled.iter().any(|s| s.ends_with("near.png")));
        let settled = snapshot_image_sources(&rendered, 600.0, 0., true, |source| {
            source.ends_with("eager.png")
        });
        assert!(!settled.iter().any(|source| source.ends_with("eager.png")));
    }

    #[test]
    fn a_document_reports_the_verdict_its_protocol_gave() {
        // The status a resident script actor writes over the controller's says
        // nothing about whether the server answered 404, so the driver reads the
        // verdict from the document itself.
        let missing = FetchedDocument::Http(Box::new(trust::http::Response {
            internal: None,
            service_client: None,
            url: Url::parse("https://example.com/gone").unwrap(),
            status: 404,
            status_text: String::new(),
            content_type: String::from("text/html; charset=utf-8"),
            headers: Vec::new(),
            body: b"<p>gone</p>".to_vec(),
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
        }));
        assert_eq!(describe_fetch(&missing), "HTTP 404 (text/html)");
        assert_eq!(
            describe_fetch(&FetchedDocument::Gopher(vec![0u8; 7].into())),
            "7 bytes"
        );
    }

    #[test]
    fn text_over_its_budget_ends_on_a_line_and_under_it_is_untouched() {
        let budget = 20;
        assert_eq!(cap_to_chars(String::new(), 0), String::new());
        let unlimited = "x".repeat(budget * 4);
        assert_eq!(cap_to_chars(unlimited.clone(), 0), unlimited);
        let short = "one\ntwo".to_string();
        assert_eq!(cap_to_chars(short.clone(), budget), short);
        // One break, but 16 characters into a 20-character budget: the quarter
        // worth giving back starts at 15, so the break at 16 is the last one
        // close enough to the end, and the tail after it is dropped rather than
        // reported as a line.
        let break_near_end = format!("{}\n{}", "a".repeat(16), "b".repeat(9));
        assert_eq!(cap_to_chars(break_near_end, budget), "a".repeat(16));
        // A break only at the very start is too expensive to reach for.
        let break_at_front = format!("\n{}", "c".repeat(40));
        assert_eq!(
            cap_to_chars(break_at_front, budget),
            "\n".to_string() + &"c".repeat(19)
        );
    }

    use trust::doc::Link;
    use url::Url;

    fn run(x: f32, y: f32, width: f32, text: &str) -> Run {
        sized_run(x, y, width, 20.0, text)
    }

    fn sized_run(x: f32, y: f32, width: f32, height: f32, text: &str) -> Run {
        Run {
            y,
            x,
            width,
            height,
            text: text.to_string(),
            link: None,
        }
    }

    #[test]
    fn adjacent_inline_fragments_share_one_row() {
        // An inline-styled fragment inside one sentence must not gain a space,
        // and must survive arriving out of display order.
        let lines = lines_of_runs(&[
            run(70.0, 0.0, 50.0, "world"),
            run(0.0, 0.0, 70.0, "Hello, "),
        ]);
        assert_eq!(lines, vec!["Hello, world".to_string()]);
    }

    #[test]
    fn separated_runs_join_with_one_space() {
        let lines = lines_of_runs(&[run(0.0, 0.0, 40.0, "Total"), run(50.0, 0.0, 20.0, "42")]);
        assert_eq!(lines, vec!["Total 42".to_string()]);
    }

    #[test]
    fn a_gap_no_word_space_explains_starts_a_new_line_instead() {
        // This used to assert "Total 42" for the pair below. A gap of seven
        // line-heights is not a space in front of a number, it is the space
        // between two unrelated boxes on one visual line, and joining them is
        // how one column of a page ended up inside another's sentence.
        let lines = lines_of_runs(&[run(0.0, 0.0, 40.0, "Total"), run(180.0, 0.0, 20.0, "42")]);
        assert_eq!(lines, vec!["Total".to_string(), "42".to_string()]);
    }

    #[test]
    fn a_normal_leading_gap_wraps_without_a_paragraph_break() {
        let lines = lines_of_runs(&[
            run(0.0, 0.0, 60.0, "A paragraph"),
            run(0.0, 24.0, 60.0, "that wraps"),
        ]);
        assert_eq!(
            lines,
            vec!["A paragraph".to_string(), "that wraps".to_string()]
        );
    }

    #[test]
    fn a_wide_vertical_gap_becomes_one_paragraph_break() {
        let lines = lines_of_runs(&[
            run(0.0, 0.0, 60.0, "First."),
            run(0.0, 120.0, 60.0, "Second."),
            run(0.0, 240.0, 60.0, "Third."),
        ]);
        assert_eq!(
            lines,
            vec![
                "First.".to_string(),
                String::new(),
                "Second.".to_string(),
                String::new(),
                "Third.".to_string(),
            ]
        );
    }

    #[test]
    fn outer_and_repeated_blank_rows_are_dropped() {
        let kept = finish_lines(vec![
            String::new(),
            "  Body".to_string(),
            String::new(),
            String::new(),
            "Next".to_string(),
            "   ".to_string(),
        ]);
        // Leading indentation is the document's own; only trailing space and
        // whole blank rows are removable.
        assert_eq!(
            kept,
            vec!["  Body".to_string(), String::new(), "Next".to_string()]
        );
    }

    #[test]
    fn a_heading_fragment_sitting_above_the_rest_still_reads_left_to_right() {
        // docs.python.org/3/library/dataclasses.html, as painted: the h1's
        // classifier sits 3px above the word it classifies. Sorting by y would
        // emit it first and append the word with no gap to measure.
        let lines = lines_of_runs(&[
            sized_run(504.7, 149.3, 220.5, 38.4, "\u{2014} Data Classes"),
            sized_run(292.2, 152.3, 204.5, 35.9, "dataclasses"),
        ]);
        assert_eq!(lines, vec!["dataclasses \u{2014} Data Classes".to_string()]);
    }

    #[test]
    fn text_ordered_by_x_is_not_reordered_into_the_wrong_line() {
        // A classifier above and to the right, then two lines that start well
        // to its left: sorting runs by x alone would put the short indented
        // lines before the classifier they follow, and the paragraph would
        // arrive with its tail first.
        let heading = Run {
            y: 152.3,
            x: 44.0,
            width: 90.0,
            height: 38.4,
            text: "dataclasses".into(),
            link: None,
        };
        let a = Run {
            y: 175.0,
            x: 516.5,
            width: 115.7,
            height: 19.2,
            text: "— Data Classes".into(),
            link: None,
        };
        let b = Run {
            y: 194.2,
            x: 44.0,
            width: 200.0,
            height: 19.2,
            text: "or a variable that already".into(),
            link: None,
        };
        let c = Run {
            y: 213.4,
            x: 56.0,
            width: 180.0,
            height: 19.2,
            text: "existed".into(),
            link: None,
        };
        assert_eq!(
            lines_of_runs(&[heading, a, b, c]),
            vec![
                "dataclasses".to_string(),
                "— Data Classes".to_string(),
                "or a variable that already".to_string(),
                "existed".to_string(),
            ]
        );
    }

    #[test]
    fn a_sidebar_label_and_the_text_beside_it_do_not_become_one_sentence() {
        // Same page: the contents entry ends at x=218.0 and "Source code:" does
        // not start until x=291.2, a gap of 4.6 line-heights. Nothing about
        // those boxes reads as one sentence.
        let lines = lines_of_runs(&[
            sized_run(37.0, 211.1, 85.2, 15.0, "dataclasses"),
            sized_run(126.1, 210.1, 91.9, 16.0, "\u{2014} Data Classes"),
            sized_run(291.2, 213.8, 92.9, 19.2, "Source code:"),
        ]);
        assert_eq!(
            lines,
            vec![
                "dataclasses \u{2014} Data Classes".to_string(),
                "Source code:".to_string(),
            ]
        );
    }

    #[test]
    fn boxes_that_overlap_are_not_read_as_adjacent_words() {
        // keras.rstudio.com paints a screen-reader-only label on top of the
        // logo, sharing a baseline.
        let lines = lines_of_runs(&[
            sized_run(0.0, 0.0, 100.0, 20.0, "keras3"),
            sized_run(60.0, 0.0, 80.0, 20.0, "keras3 1.5.1"),
        ]);
        assert_eq!(
            lines,
            vec!["keras3".to_string(), "keras3 1.5.1".to_string()]
        );
    }

    #[test]
    fn relative_references_resolve_against_the_address_that_answered() {
        let base = Url::parse("https://docs.python.org/3/library/dataclasses.html").unwrap();
        assert_eq!(
            resolve_reference(Some(&base), "../bugs.html"),
            "https://docs.python.org/3/bugs.html"
        );
        assert_eq!(
            resolve_reference(Some(&base), "#mutable-default-values"),
            "https://docs.python.org/3/library/dataclasses.html#mutable-default-values"
        );
        assert_eq!(
            resolve_reference(Some(&base), "/3/search.html"),
            "https://docs.python.org/3/search.html"
        );
        // Already absolute, and schemes with no base to resolve against.
        assert_eq!(
            resolve_reference(Some(&base), "mailto:ruby@example.com"),
            "mailto:ruby@example.com"
        );
        assert_eq!(
            resolve_reference(None, "../bugs.html"),
            "../bugs.html".to_string()
        );
        // Something no resolver can mean anything by is reported as written.
        assert_eq!(
            resolve_reference(Some(&base), "javascript:void(0)"),
            "javascript:void(0)".to_string()
        );
    }

    #[test]
    fn a_button_reports_no_link_and_a_js_anchor_reports_its_resolved_href() {
        let base = Url::parse("https://example.com/blog/post.html").unwrap();
        assert_eq!(
            reported_link(
                &Link::JsClick {
                    node: 7,
                    href: String::new(),
                },
                Some(&base),
            ),
            None
        );
        assert_eq!(
            reported_link(&Link::Form { form: 0, field: 1 }, Some(&base),),
            None
        );
        assert_eq!(
            reported_link(
                &Link::JsClick {
                    node: 7,
                    href: "/comments/".to_string(),
                },
                Some(&base),
            ),
            Some("https://example.com/comments/".to_string())
        );
    }
}
