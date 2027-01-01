// Native TRust desktop frontend: winit events → shared browser controller →
// renderer-neutral scene → selected Vello backend → native surface.

use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use accesskit::{
    Action as AccessAction, ActionData, ActionRequest, Affine, Node as AccessNode,
    NodeId as AccessNodeId, Rect as AccessRect, Role as AccessRole, TreeId, TreeInfo, TreeUpdate,
    Vec2 as AccessVec2,
};
use accesskit_winit::{Adapter as AccessAdapter, Event as AccessEvent};
use softbuffer::{Context, Surface};
use tokio::runtime::Handle;
use trust::accessibility::{Role as SemanticRole, SemanticTree};
use trust::core::{
    BrowserController, ButtonState, CssPoint, CssSize, FetchedDocument, FullscreenChange,
    ImeAction, Key, KeyInput, KeyState, Modifiers, PhysicalSize, PointerButton, ScaleFactor,
    UserAction, ViewportMetrics,
};
use trust::doc::{FieldKind, Link};
use trust::render::vello_cpu::VelloCpuRenderer;
use trust::render::vello_hybrid::{PresentOutcome, VelloHybridRenderer};
use trust::render::{
    ChromeModel, CommandPanelGeometry, CommandResponse, ControlId, CssRect, DisplayCommand,
    DownloadVisual, EditorVisual, HeartVisual, ImageHandle, ImageResource, ImageStore, PageHit,
    PaintBrush, PaintColor, PaintShape, RasterBackend, RendererKind, RendererPreference, Scene,
    SceneDamage, ScrollContainer, ScrollbarAxis, StrokeStyle, TextSelection, desktop_chrome,
    desktop_heart_image_handle, horizontal_heart_track, paint_desktop_overlay, paint_text_editor,
    raster_damage, scene_damage_with_image_changes, scrollbar_fraction, scrollbar_position,
    scrollbar_track_fraction, vertical_heart_track,
};
use trust::text::{TextEditor, TextStyle};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{
    DeviceEvent, DeviceId, ElementState, Ime, MouseButton, MouseScrollDelta, TouchPhase,
    WindowEvent,
};
use winit::event_loop::{
    ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy, OwnedDisplayHandle,
};
use winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey};
use winit::window::{CursorGrabMode, CursorIcon, CustomCursor, Fullscreen, Window, WindowId};

const PAGE_ACCESS_BASE: u64 = 10_000;
const ACCESS_ROOT: AccessNodeId = AccessNodeId(0);
const ACCESS_FIND: AccessNodeId = AccessNodeId(6);
const ACCESS_COMMAND: AccessNodeId = AccessNodeId(7);
const ACCESS_TERMINAL: AccessNodeId = AccessNodeId(8);
const ACCESS_TERMINAL_INPUT: AccessNodeId = AccessNodeId(9);
/// The page's context menu and, from the next id on, its items.
const ACCESS_CONTEXT_MENU: AccessNodeId = AccessNodeId(20);
const ACCESS_CONTEXT_MENU_ITEMS: u64 = 21;
const IMAGE_FETCH_CONCURRENCY: usize = 8;
/// How long a page's fullscreen request waits for the window manager's resize.
const FULLSCREEN_REPLY_DEADLINE: std::time::Duration = std::time::Duration::from_millis(750);
/// Encoded animation sources are much smaller than decoded frame sequences,
/// but remain attacker-controlled cache data. Keep this document-local pool
/// bounded independently of the 256 MiB current-frame `ImageStore`.
const MAX_ANIMATION_SOURCES: usize = 512;
const MAX_ANIMATION_SOURCE_BYTES: usize = 256 * 1024 * 1024;
const MAX_ACTIVE_ANIMATIONS: usize = 128;
const MAX_ACTIVE_ANIMATION_WORKING_BYTES: usize = 256 * 1024 * 1024;
/// Explicit image-animation presentation ceiling. GIF89a permits zero-delay
/// frames and delegates timing policy to the decoder; a 100 fps ceiling keeps
/// hostile streams bounded while preserving all ordinarily authored motion.
const MAX_IMAGE_ANIMATION_FPS: u32 = 100;
/// GIF permits a zero delay, APNG allows viewers to impose a reasonable lower
/// bound, and WebP explicitly makes zero/very-short duration handling an
/// implementation choice. Ten milliseconds preserves 100 fps content while
/// preventing a malformed zero-delay stream from becoming an idle spin.
const MIN_ANIMATION_FRAME_DELAY: Duration =
    Duration::from_millis(1_000 / MAX_IMAGE_ANIMATION_FPS as u64);
const CSS_ANIMATION_FRAME_DELAY: Duration = Duration::from_nanos(16_666_667);
/// Preserve absolute frame deadlines (PNG 3 §11.3.6.2) but cap one overdue
/// catch-up burst so an expensive/corrupt animation cannot monopolize the one
/// shared worker and starve other visible images.
const MAX_ANIMATION_CATCH_UP_FRAMES: usize = 8;
/// Coalesce a slow image stream into an occasional progressive relayout. A
/// fast page bypasses this timer and relayouts as soon as its whole request set
/// reaches available/broken state. Full CSS layout can be substantially more
/// expensive than fetching another bounded network wave, so this fallback must
/// never interrupt an ordinary gallery burst every few hundred milliseconds.
const IMAGE_PROGRESS_RELAYOUT_DELAY: std::time::Duration = std::time::Duration::from_secs(5);
/// Internal `ImageSizes` sentinel. Layout turns it into HTML's 300×150 CSS
/// default object size without applying a responsive candidate's density; no
/// decodable image can reach this pair (the decoder caps each axis at 12,000).
const PENDING_IMAGE_SIZE: (u32, u32) = (u32::MAX, u32::MAX);
const IDLE_HEART_PNG: &[u8] = include_bytes!("../assets/IdleHeart30.png");
const ACTIVE_HEART_PNG: &[u8] = include_bytes!("../assets/ActiveHeart30.png");
static HEART_ASSETS: OnceLock<Result<[(ImageHandle, ImageResource); 2], String>> = OnceLock::new();

fn embedded_heart_assets() -> &'static Result<[(ImageHandle, ImageResource); 2], String> {
    HEART_ASSETS.get_or_init(|| {
        // PNG Third Edition §6.2 defines PNG alpha as non-associated. TRust's
        // graphical decoder preserves that straight RGBA representation until
        // each Vello backend performs its one retained upload conversion.
        // https://www.w3.org/TR/png-3/#6AlphaRepresentation
        let idle = trust::img::decode_graphical(IDLE_HEART_PNG)?;
        let active = trust::img::decode_graphical(ACTIVE_HEART_PNG)?;
        if [(&idle, "idle"), (&active, "active")]
            .iter()
            .any(|(image, _)| image.width != 30 || image.height != 30 || !image.has_alpha)
        {
            return Err(String::from(
                "embedded heart assets must be 30×30 PNGs with alpha",
            ));
        }
        Ok([
            (desktop_heart_image_handle(false), idle),
            (desktop_heart_image_handle(true), active),
        ])
    })
}

fn ensure_embedded_heart_assets(store: &ImageStore) -> Result<(), String> {
    let assets = embedded_heart_assets()
        .as_ref()
        .map_err(std::clone::Clone::clone)?;
    for (handle, image) in assets {
        if !store.contains(*handle) {
            store.insert(*handle, image.clone());
        }
    }
    Ok(())
}

#[derive(Debug)]
enum DesktopEvent {
    Bookmarks(trust::bookmarks::Completion),
    /// The shown tab's controller or shared services have asynchronous events.
    BrowserWake,
    /// The tab strip's loading jewels need their next frame.
    StripTick,
    ImageLoaded {
        generation: u64,
        image_epoch: u64,
        handle: ImageHandle,
        source: String,
        result: Result<trust::img::DecodedGraphicalImage, String>,
    },
    LazyImagesResumed {
        generation: u64,
        image_epoch: u64,
    },
    ImagesReady {
        generation: u64,
        image_epoch: u64,
    },
    AnimationWake,
    /// A media element's player showed a new frame (`media::player`).
    MediaFrame,
    Access(AccessEvent),
    Telnet {
        session: u64,
        events: Vec<trust::telnet::Event>,
        acknowledged: tokio::sync::oneshot::Sender<()>,
    },
    DownloadFinished {
        path: std::path::PathBuf,
        result: Result<u64, String>,
        open: bool,
    },
    /// The native file dialog for a page's file prompt closed (`None`: dismissed).
    FilesPicked {
        request: u64,
        files: Option<Vec<std::path::PathBuf>>,
    },
    /// The next iteration of a native file drag's processing model (HTML DnD: every 350ms).
    FileDragTick {
        session: u64,
    },
    /// A selection drag beyond the content viewport scrolls it.
    SelectionAutoscroll,
    /// Ctrl+N's window opens even when the window manager does not answer
    /// its request for an activation token in time (`windowing`).
    NewWindowDue(winit::event_loop::AsyncRequestSerial),
}

/// A drag of native files from another application over the window. winit reports the files
/// (`HoveredFile`, then `DroppedFile` or `HoveredFileCancelled`) one event per file and without
/// a pointer position; the burst is collected until the event loop is about to wait, and the
/// position comes from `native_pointer`.
struct NativeFileDrag {
    session: u64,
    hovered: Vec<std::path::PathBuf>,
    entered: bool,
    dropped: Option<Vec<std::path::PathBuf>>,
}

impl NativeFileDrag {
    /// `HoveredFile`: start a drag, or add to the burst that starts it.
    fn hover(slot: &mut Option<Self>, next_session: &mut u64, path: std::path::PathBuf) {
        match slot {
            Some(drag) if !drag.entered => drag.hovered.push(path),
            Some(_) => {}
            None => {
                *slot = Some(Self {
                    session: *next_session,
                    hovered: vec![path],
                    entered: false,
                    dropped: None,
                });
                *next_session += 1;
            }
        }
    }

    /// `DroppedFile`: one of the dropped files (a drop may arrive without a hover).
    fn drop_file(slot: &mut Option<Self>, path: std::path::PathBuf) {
        let drag = slot.get_or_insert_with(|| Self {
            session: 0,
            hovered: Vec::new(),
            entered: false,
            dropped: None,
        });
        drag.dropped.get_or_insert_with(Vec::new).push(path);
    }
}

#[path = "trust-desktop/context_menu.rs"]
mod context_menu;
#[path = "trust-desktop/input_picker.rs"]
mod input_picker;
#[path = "trust-desktop/range.rs"]
mod range;
#[path = "trust-desktop/single_instance.rs"]
mod single_instance;
#[path = "trust-desktop/tabs.rs"]
mod tabs;
#[path = "trust-desktop/text_selection.rs"]
mod text_selection;
#[path = "trust-desktop/touch.rs"]
mod touch;
#[path = "trust-desktop/unload_prompt.rs"]
mod unload_prompt;
#[path = "trust-desktop/window_chrome.rs"]
mod window_chrome;
#[path = "trust-desktop/windowing.rs"]
mod windowing;

use windowing::{AppEvent, AppRequest, DesktopApp, NewWindow, WindowProxy};

/// The pointer's position in the window while another application's drag holds the pointer
/// grab (winit 0.30 delivers no motion then), in physical pixels.
mod native_pointer {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    thread_local! {
        static X11: std::cell::RefCell<Option<x11rb::rust_connection::RustConnection>> =
            const { std::cell::RefCell::new(None) };
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn query(window: &winit::window::Window) -> Option<(f64, f64)> {
        use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
        use x11rb::protocol::xproto::ConnectionExt as _;
        let id = match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(handle) => u32::try_from(handle.window).ok()?,
            RawWindowHandle::Xcb(handle) => handle.window.get(),
            _ => return None,
        };
        X11.with(|cell| {
            let mut connection = cell.borrow_mut();
            if connection.is_none() {
                *connection = x11rb::connect(None).ok().map(|(connection, _)| connection);
            }
            let reply = connection.as_ref()?.query_pointer(id).ok()?.reply().ok()?;
            Some((f64::from(reply.win_x), f64::from(reply.win_y)))
        })
    }

    /// Close the query connection when a drag ends.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn release() {
        X11.with(|cell| cell.borrow_mut().take());
    }

    #[cfg(windows)]
    pub fn query(window: &winit::window::Window) -> Option<(f64, f64)> {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
        use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
        let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let mut point = POINT { x: 0, y: 0 };
        // SAFETY: `point` is a valid, writable POINT and `hwnd` is the live
        // window winit created; both calls only read or write that POINT.
        let ok = unsafe {
            GetCursorPos(&mut point) != 0 && ScreenToClient(handle.hwnd.get() as _, &mut point) != 0
        };
        ok.then(|| (f64::from(point.x), f64::from(point.y)))
    }

    #[cfg(windows)]
    pub fn release() {}

    #[cfg(not(any(target_os = "linux", target_os = "freebsd", windows)))]
    pub fn query(_window: &winit::window::Window) -> Option<(f64, f64)> {
        None
    }

    #[cfg(not(any(target_os = "linux", target_os = "freebsd", windows)))]
    pub fn release() {}
}

/// HTML DnD: the processing model's iterations run every 350ms (±200ms) while a drag lasts.
const FILE_DRAG_ITERATION: Duration = Duration::from_millis(350);

#[derive(Default)]
struct AnimationSourceStore {
    entries: HashMap<ImageHandle, trust::img::GraphicalAnimation>,
    order: VecDeque<ImageHandle>,
    bytes: usize,
}

impl AnimationSourceStore {
    fn insert(
        &mut self,
        handle: ImageHandle,
        source: trust::img::GraphicalAnimation,
    ) -> Vec<ImageHandle> {
        if let Some(old) = self.entries.remove(&handle) {
            self.bytes = self.bytes.saturating_sub(old.encoded_len());
            self.order.retain(|candidate| *candidate != handle);
        }
        self.bytes = self.bytes.saturating_add(source.encoded_len());
        self.entries.insert(handle, source);
        self.order.push_back(handle);

        let mut evicted = Vec::new();
        while self.entries.len() > MAX_ANIMATION_SOURCES || self.bytes > MAX_ANIMATION_SOURCE_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(old.encoded_len());
                evicted.push(oldest);
            }
        }
        evicted
    }

    fn contains(&self, handle: ImageHandle) -> bool {
        self.entries.contains_key(&handle)
    }

    fn remove(&mut self, handle: ImageHandle) -> Option<trust::img::GraphicalAnimation> {
        let source = self.entries.remove(&handle)?;
        self.bytes = self.bytes.saturating_sub(source.encoded_len());
        self.order.retain(|candidate| *candidate != handle);
        Some(source)
    }

    fn touch_visible(&mut self, handles: &HashSet<ImageHandle>) {
        let mut handles: Vec<_> = handles
            .iter()
            .copied()
            .filter(|handle| self.entries.contains_key(handle))
            .collect();
        handles.sort_unstable_by_key(|handle| handle.0);
        for handle in handles {
            self.order.retain(|candidate| *candidate != handle);
            self.order.push_back(handle);
        }
    }

    fn bounded_active_handles(
        &self,
        visible: &HashSet<ImageHandle>,
        images: &ImageStore,
    ) -> HashSet<ImageHandle> {
        let mut active = HashSet::new();
        let mut working_bytes = 0usize;
        for handle in self.order.iter().rev().copied() {
            let Some(source) = self.entries.get(&handle) else {
                continue;
            };
            let bytes = source.decoder_working_set_bytes();
            if visible.contains(&handle)
                && images.contains(handle)
                && active.len() < MAX_ACTIVE_ANIMATIONS
                && working_bytes.saturating_add(bytes) <= MAX_ACTIVE_ANIMATION_WORKING_BYTES
            {
                working_bytes = working_bytes.saturating_add(bytes);
                active.insert(handle);
            }
        }
        active
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

enum AnimationCommand {
    Reset {
        generation: u64,
        image_epoch: u64,
    },
    Register {
        generation: u64,
        image_epoch: u64,
        handle: ImageHandle,
        source: trust::img::GraphicalAnimation,
    },
    Unregister(ImageHandle),
    SetActive {
        generation: u64,
        image_epoch: u64,
        handles: HashSet<ImageHandle>,
    },
    Shutdown,
}

struct AnimationUpdate {
    generation: u64,
    image_epoch: u64,
    handle: ImageHandle,
    result: Result<ImageResource, String>,
}

#[derive(Default)]
struct AnimationOutput {
    latest: HashMap<ImageHandle, AnimationUpdate>,
    wake_pending: bool,
}

struct AnimationPlayer {
    commands: mpsc::Sender<AnimationCommand>,
    output: Arc<Mutex<AnimationOutput>>,
    thread: Option<JoinHandle<()>>,
}

impl AnimationPlayer {
    fn new(proxy: WindowProxy) -> Self {
        let (commands, receiver) = mpsc::channel();
        let output = Arc::new(Mutex::new(AnimationOutput::default()));
        let worker_output = Arc::clone(&output);
        let thread = std::thread::Builder::new()
            .name(String::from("trust-image-animation"))
            .spawn(move || animation_worker(receiver, worker_output, proxy))
            .ok();
        Self {
            commands,
            output,
            thread,
        }
    }

    fn reset(&self, generation: u64, image_epoch: u64) {
        let _ = self.commands.send(AnimationCommand::Reset {
            generation,
            image_epoch,
        });
    }

    fn register(
        &self,
        generation: u64,
        image_epoch: u64,
        handle: ImageHandle,
        source: trust::img::GraphicalAnimation,
    ) {
        let _ = self.commands.send(AnimationCommand::Register {
            generation,
            image_epoch,
            handle,
            source,
        });
    }

    fn unregister(&self, handle: ImageHandle) {
        let _ = self.commands.send(AnimationCommand::Unregister(handle));
    }

    fn set_active(&self, generation: u64, image_epoch: u64, handles: HashSet<ImageHandle>) {
        let _ = self.commands.send(AnimationCommand::SetActive {
            generation,
            image_epoch,
            handles,
        });
    }

    fn drain(&self) -> Vec<AnimationUpdate> {
        let mut output = self.output.lock().expect("animation output poisoned");
        output.wake_pending = false;
        output.latest.drain().map(|(_, update)| update).collect()
    }
}

impl Drop for AnimationPlayer {
    fn drop(&mut self) {
        let _ = self.commands.send(AnimationCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct WorkerAnimation {
    source: trust::img::GraphicalAnimation,
    decoder: Option<trust::img::GraphicalAnimationDecoder>,
    loop_count: Option<trust::img::AnimationLoopCount>,
    plays_completed: u32,
    deadline: Option<Instant>,
    active: bool,
    started_once: bool,
    finished: bool,
    last_delay: Duration,
}

impl WorkerAnimation {
    fn new(source: trust::img::GraphicalAnimation) -> Self {
        Self {
            source,
            decoder: None,
            loop_count: None,
            plays_completed: 0,
            deadline: None,
            active: false,
            started_once: false,
            finished: false,
            last_delay: MIN_ANIMATION_FRAME_DELAY,
        }
    }

    fn can_start_play(&self) -> bool {
        match self.loop_count {
            None | Some(trust::img::AnimationLoopCount::Infinite) => true,
            Some(trust::img::AnimationLoopCount::Finite(count)) => self.plays_completed < count,
        }
    }

    fn start_play(&mut self, now: Instant) -> Result<Option<ImageResource>, String> {
        if !self.can_start_play() {
            self.finished = true;
            self.deadline = None;
            return Ok(None);
        }
        let mut decoder = self.source.decoder()?;
        if self.loop_count.is_none() {
            self.loop_count = Some(decoder.loop_count());
        }
        if !self.can_start_play() {
            self.finished = true;
            return Ok(None);
        }
        let Some(first) = decoder.next_frame()? else {
            self.finished = true;
            return Ok(None);
        };
        self.last_delay = animation_frame_delay(first.delay);
        self.deadline = Some(now + self.last_delay);
        self.decoder = Some(decoder);
        let publish = self.started_once.then_some(first.image);
        self.started_once = true;
        Ok(publish)
    }

    fn activate(&mut self, now: Instant) -> Result<Option<ImageResource>, String> {
        if self.active || self.finished {
            return Ok(None);
        }
        self.active = true;
        self.start_play(now)
    }

    fn deactivate(&mut self) {
        self.active = false;
        self.deadline = None;
        // Sequential decoders retain logical-canvas buffers. Releasing them is
        // what keeps a long, image-heavy document cheap while it is off-screen.
        self.decoder = None;
    }

    fn advance(&mut self, now: Instant) -> Result<Option<ImageResource>, String> {
        let frame_started = self.deadline.unwrap_or(now);
        let next = match self.decoder.as_mut() {
            Some(decoder) => decoder.next_frame()?,
            None => return Ok(None),
        };
        if let Some(frame) = next {
            self.last_delay = animation_frame_delay(frame.delay);
            self.deadline = self.deadline.map(|deadline| deadline + self.last_delay);
            return Ok(Some(frame.image));
        }
        self.decoder = None;
        self.plays_completed = self.plays_completed.saturating_add(1);
        self.start_play(frame_started)
    }
}

/// Repaint when any video element shows a new frame: one pending wake at a
/// time, however many players publish frames before the window redraws.
/// The redraw finds each visible video's new frame by its image revision
/// and rasterizes only that damage.
static MEDIA_FRAME_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn install_media_frame_waker(proxy: EventLoopProxy<AppEvent>) {
    let proxy = Mutex::new(proxy);
    trust::media::player::set_frame_waker(move |_surface| {
        if !MEDIA_FRAME_PENDING.swap(true, std::sync::atomic::Ordering::AcqRel)
            && let Ok(proxy) = proxy.lock()
        {
            let _ = proxy.send_event(AppEvent::MediaFrame);
        }
    });
}

fn animation_frame_delay(delay: Duration) -> Duration {
    delay.max(MIN_ANIMATION_FRAME_DELAY)
}

/// One native event-loop deadline shared by loading chrome, CSS animation and
/// terminal blink. HTML #update-the-rendering permits coalescing rendering
/// tasks (local snapshot e5071a20c856). Replacing a later wake must not leave a
/// sleeping task that can subsequently clear or duplicate the new timer.
#[derive(Default)]
struct FrameWake {
    deadline: Option<Instant>,
}

impl FrameWake {
    fn schedule(&mut self, deadline: Instant) {
        self.deadline = Some(self.deadline.map_or(deadline, |old| old.min(deadline)));
    }

    fn take_due(&mut self, now: Instant) -> bool {
        if self.deadline.is_some_and(|deadline| deadline <= now) {
            self.deadline = None;
            true
        } else {
            false
        }
    }
}

fn publish_animation_update(
    output: &Arc<Mutex<AnimationOutput>>,
    proxy: &WindowProxy,
    update: AnimationUpdate,
) -> bool {
    let wake = {
        let mut output = output.lock().expect("animation output poisoned");
        output.latest.insert(update.handle, update);
        if output.wake_pending {
            false
        } else {
            output.wake_pending = true;
            true
        }
    };
    !wake || proxy.send_event(DesktopEvent::AnimationWake)
}

fn animation_worker(
    commands: mpsc::Receiver<AnimationCommand>,
    output: Arc<Mutex<AnimationOutput>>,
    proxy: WindowProxy,
) {
    let mut generation = 0;
    let mut image_epoch = 0;
    let mut animations: HashMap<ImageHandle, WorkerAnimation> = HashMap::new();

    loop {
        let now = Instant::now();
        let due: Vec<_> = animations
            .iter()
            .filter_map(|(handle, animation)| {
                animation
                    .deadline
                    .filter(|deadline| *deadline <= now)
                    .map(|_| *handle)
            })
            .collect();
        for handle in due {
            let Some(animation) = animations.get_mut(&handle) else {
                continue;
            };
            let mut latest = None;
            let mut error = None;
            for _ in 0..MAX_ANIMATION_CATCH_UP_FRAMES {
                if animation.deadline.is_none_or(|deadline| deadline > now) {
                    break;
                }
                match animation.advance(now) {
                    Ok(frame) => latest = frame.or(latest),
                    Err(reason) => {
                        animation.finished = true;
                        animation.deactivate();
                        error = Some(reason);
                        break;
                    }
                }
            }
            if animation.deadline.is_some_and(|deadline| deadline <= now) {
                // We decoded enough to preserve disposal state but are still
                // behind. Re-anchor rather than spin through an unbounded
                // backlog; subsequent frame spacing remains source-accurate.
                animation.deadline = Some(now + animation.last_delay);
            }
            let result = error.map_or_else(|| latest.map(Ok), |reason| Some(Err(reason)));
            if let Some(result) = result
                && !publish_animation_update(
                    &output,
                    &proxy,
                    AnimationUpdate {
                        generation,
                        image_epoch,
                        handle,
                        result,
                    },
                )
            {
                return;
            }
        }

        let timeout = animations
            .values()
            .filter_map(|animation| animation.deadline)
            .min()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let command = match timeout {
            Some(timeout) => match commands.recv_timeout(timeout) {
                Ok(command) => Some(command),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            },
            None => match commands.recv() {
                Ok(command) => Some(command),
                Err(_) => return,
            },
        };
        let Some(command) = command else {
            continue;
        };
        match command {
            AnimationCommand::Reset {
                generation: next_generation,
                image_epoch: next_epoch,
            } => {
                generation = next_generation;
                image_epoch = next_epoch;
                animations.clear();
                let mut pending = output.lock().expect("animation output poisoned");
                pending.latest.clear();
            }
            AnimationCommand::Register {
                generation: candidate_generation,
                image_epoch: candidate_epoch,
                handle,
                source,
            } if candidate_generation == generation && candidate_epoch == image_epoch => {
                animations.insert(handle, WorkerAnimation::new(source));
            }
            AnimationCommand::Register { .. } => {}
            AnimationCommand::Unregister(handle) => {
                animations.remove(&handle);
            }
            AnimationCommand::SetActive {
                generation: candidate_generation,
                image_epoch: candidate_epoch,
                handles,
            } if candidate_generation == generation && candidate_epoch == image_epoch => {
                let now = Instant::now();
                for (handle, animation) in &mut animations {
                    if handles.contains(handle) {
                        let result = match animation.activate(now) {
                            Ok(Some(image)) => Some(Ok(image)),
                            Ok(None) => None,
                            Err(reason) => Some(Err(reason)),
                        };
                        if let Some(result) = result
                            && !publish_animation_update(
                                &output,
                                &proxy,
                                AnimationUpdate {
                                    generation,
                                    image_epoch,
                                    handle: *handle,
                                    result,
                                },
                            )
                        {
                            return;
                        }
                    } else {
                        animation.deactivate();
                    }
                }
            }
            AnimationCommand::SetActive { .. } => {}
            AnimationCommand::Shutdown => return,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FocusTarget {
    Page,
    Find,
    Download,
    #[default]
    Command,
    Form {
        form: usize,
        field: usize,
    },
}

impl FocusTarget {
    fn for_startup(address: Option<&str>) -> Self {
        if address.is_some() {
            Self::Page
        } else {
            Self::Command
        }
    }

    fn viewport(self, size: CssSize) -> CssSize {
        // COMMAND is an overlay (CSS Values 4 #viewport-variants). In
        // particular, changing Page <-> Command must not dispatch Resize:
        // CSSOM View #resizing-viewports fires it only for a changed viewport.
        let reserved = match self {
            Self::Download => trust::render::COMMAND_PANEL_HEIGHT,
            Self::Find => trust::render::FIND_PANEL_HEIGHT,
            _ => 0.0,
        };
        CssSize::new(size.width, (size.height - reserved).max(0.0))
    }
}

fn tab_keeps_document_focus(focus: FocusTarget, has_text_editor: bool) -> bool {
    matches!(focus, FocusTarget::Form { .. }) && has_text_editor
}

/// A native key awaiting its resident-page acknowledgement. Page script can
/// cancel keyboard defaults (scrolling, activation, or an editor's Enter).
#[derive(Clone, Debug)]
struct PendingPageKey {
    form: Option<(usize, usize)>,
    input: KeyInput,
    text: Option<String>,
    actor_default: bool,
    previewed: bool,
    clipboard: Option<ClipboardDefault>,
}

#[derive(Clone, Copy, Debug)]
enum ClipboardDefault {
    Copy,
    Paste,
}

enum FormInput {
    Key(PendingPageKey),
    Ime(ImeAction),
}

impl FormInput {
    fn key(&self) -> Option<&PendingPageKey> {
        match self {
            Self::Key(key) => Some(key),
            Self::Ime(_) => None,
        }
    }

    fn key_mut(&mut self) -> Option<&mut PendingPageKey> {
        match self {
            Self::Key(key) => Some(key),
            Self::Ime(_) => None,
        }
    }
}

/// UI Events #event-flow-default-cancel permits reversible native feedback.
/// The DOM still runs keydown → beforeinput → edit → input in its actor. Rebase
/// only unacknowledged feedback after cancellation or script value/selection
/// changes; never send the preview back as an additional DOM edit.
fn reconcile_text_preview<'a>(
    editor: &mut TextEditor,
    state: &trust::js::EditableState,
    pending: impl Iterator<Item = &'a PendingPageKey>,
    target: (usize, usize),
) {
    sync_editor_value(editor, &state.text);
    editor.set_control_selection(state.selection);
    replay_text_feedback(editor, pending, target);
}

fn apply_editor_key(editor: &mut TextEditor, input: &KeyInput, text: Option<&str>) {
    if !editor.handle_key(input)
        && let Some(text) = text
    {
        editor.replace_selection(text);
    }
}

fn replay_text_feedback<'a>(
    editor: &mut TextEditor,
    pending: impl Iterator<Item = &'a PendingPageKey>,
    target: (usize, usize),
) {
    for key in pending.filter(|key| key.previewed && key.form == Some(target)) {
        apply_editor_key(editor, &key.input, key.text.as_deref());
    }
}

fn native_text_feedback_key(
    input: &KeyInput,
    text: Option<&str>,
    control: &trust::doc::Field,
) -> bool {
    input.state == KeyState::Pressed
        && !input.composing
        && !input.modifiers.control
        && !input.modifiers.meta
        && !input.modifiers.alt
        && control.selection.is_some()
        && matches!(
            control.kind,
            FieldKind::Text | FieldKind::Password | FieldKind::Textarea
        )
        && (actor_text_key(input, text, control)
            || matches!(
                input.key,
                Key::Backspace
                    | Key::Delete
                    | Key::ArrowLeft
                    | Key::ArrowRight
                    | Key::Home
                    | Key::End
            )
            || (control.kind == FieldKind::Textarea
                && matches!(input.key, Key::Enter | Key::ArrowUp | Key::ArrowDown)))
}

/// Preview only an unmodified single-character insertion into a plain
/// contenteditable. The actor still runs the cancelable key and beforeinput
/// events, then reports the authoritative DOM selection for reconciliation.
/// Input Events 2 #event-type-beforeinput, Selection API #definition.
fn native_contenteditable_feedback_key(input: &KeyInput, text: Option<&str>) -> bool {
    let Key::Character(key) = &input.key else {
        return false;
    };
    input.state == KeyState::Pressed
        && !input.composing
        && !input.modifiers.control
        && !input.modifiers.meta
        && !input.modifiers.alt
        && text == Some(key.as_str())
        // A neutral or Latin ASCII insertion cannot turn an existing LTR
        // `dir=auto` editing paragraph into RTL before the actor renders it.
        && key.is_ascii()
        && key.chars().count() == 1
        && !key.chars().any(char::is_control)
}

/// Input Events 2 #event-type-beforeinput: the page actor still owns every
/// queued edit. Once it has painted an editable line, replay native feedback
/// for insertions that arrived while there was only a generated placeholder.
/// Stop at the first key whose default or selection change is unknown.
fn preview_queued_contenteditable_keys<'a>(
    editor: &mut TextEditor,
    state: &trust::js::EditableState,
    pending: impl Iterator<Item = &'a mut PendingPageKey>,
    target: (usize, usize),
    primitives: &[DisplayCommand],
    node: usize,
    presentation: &trust::layout2::RichEditorPresentation,
) {
    let selection = editor.selection();
    if editor.is_composing()
        || !selection.is_empty()
        || state.selection.start != state.selection.end
        || !state.text.is_ascii()
    {
        return;
    }
    let mut insertions = String::new();
    let mut keys = Vec::new();
    for key in pending
        .filter(|key| key.input.state == KeyState::Pressed)
        .skip_while(|key| key.previewed && key.form == Some(target))
    {
        let Some(text) = key.text.as_deref() else {
            break;
        };
        if key.form != Some(target)
            || key.previewed
            || !key.actor_default
            || !native_contenteditable_feedback_key(&key.input, Some(text))
        {
            break;
        }
        insertions.push_str(text);
        keys.push(key);
    }
    if keys.is_empty() {
        return;
    }
    let current = editor.raw_text();
    let Some((before, after)) = current.split_at_checked(selection.start) else {
        return;
    };
    let prospective = [before, &insertions, after].concat();
    if trust::render::can_paint_scoped_editor(primitives, node, presentation, current, &prospective)
    {
        editor.replace_selection(&insertions);
        for key in keys {
            key.previewed = true;
        }
    }
}

/// A contenteditable uses the document Selection rather than a text
/// control's selection. Its latest actor state may change after a key's
/// acknowledgement when script changes the selection or contents.
fn canonical_editor_state<'a>(
    browser: &'a BrowserController,
    control: &trust::doc::Field,
) -> Option<&'a trust::js::EditableState> {
    let node = control.live_node?;
    if control.kind == FieldKind::Textarea && control.selection.is_none() {
        browser.page_editable_state(node)
    } else {
        browser
            .page_text_control_state(node)
            .or_else(|| browser.page_editable_state(node))
    }
}

fn editor_state_ahead_of_paint(state: &str, painted: &str) -> bool {
    state != painted && !state.chars().filter(|&ch| ch != '\n').eq(painted.chars())
}

fn actor_text_key(input: &KeyInput, text: Option<&str>, control: &trust::doc::Field) -> bool {
    if input.state == KeyState::Released {
        return true;
    }
    let (Key::Character(key), Some(text)) = (&input.key, text) else {
        return false;
    };
    !input.composing
        && !input.modifiers.control
        && !input.modifiers.alt
        && !input.modifiers.meta
        && !text.is_empty()
        && !text.chars().any(char::is_control)
        && matches!(
            control.kind,
            FieldKind::Text | FieldKind::Password | FieldKind::Textarea
        )
        && (control.selection.is_some()
            || (control.kind == FieldKind::Textarea && key == text && key.chars().count() == 1))
}

fn sync_editor_value(editor: &mut TextEditor, value: &str) {
    if !editor.is_composing() && editor.text() != value {
        editor.set_text(value);
    }
}

/// Move a textarea scroll axis only far enough to show the caret.
fn textarea_reveal_scroll_axis(start: f32, length: f32, current: f32, viewport: f32) -> f32 {
    if viewport <= 0.0 {
        return current;
    }
    if start < current {
        return start.max(0.0);
    }
    if start + length > current + viewport {
        return (start + length - viewport).min(start).max(0.0);
    }
    current
}

fn remap_form_index(
    old: &[trust::doc::Form],
    new: &[trust::doc::Form],
    (form, field): (usize, usize),
) -> Option<(usize, usize)> {
    let node = old.get(form)?.fields.get(field)?.live_node?;
    new.iter().enumerate().find_map(|(form, entry)| {
        entry
            .fields
            .iter()
            .position(|field| field.live_node == Some(node))
            .map(|field| (form, field))
    })
}

#[derive(Clone, Copy, Debug)]
enum FindTarget {
    Text(TextSelection),
    Reveal(usize),
}

fn desktop_find_targets(
    scene: &Scene,
    query: &str,
    content: Option<&trust::layout2::FindContent>,
) -> Vec<FindTarget> {
    let mut matches: Vec<_> = scene
        .find_text(query)
        .into_iter()
        .map(FindTarget::Text)
        .collect();
    if let Some(content) = content {
        content.merge(
            query,
            &mut matches,
            |hit| match hit {
                FindTarget::Reveal(node) => *node,
                FindTarget::Text(range) => match &scene.primitives[range.anchor.command] {
                    DisplayCommand::GlyphRun {
                        node, selection, ..
                    } => selection
                        .sources
                        .as_deref()
                        .and_then(|sources| {
                            sources
                                .iter()
                                .find(|span| (span.end as usize) > range.anchor.byte)
                        })
                        .map_or(*node, |span| span.node),
                    _ => usize::MAX,
                },
            },
            FindTarget::Reveal,
        );
    }
    matches
}

struct PageLayoutCache {
    generation: u64,
    revision: u64,
    rendered_revision: u64,
    viewport: CssSize,
    device_pixel_ratio: f32,
    /// The actor and resource work were explicitly retired. Keep the last
    /// complete display list even if navigation subsequently fails.
    frozen: bool,
    document: DesktopPageAdapter,
    layout: std::sync::Arc<trust::layout2::PixelLayout>,
    scroll_offsets: HashMap<usize, CssPoint>,
}

#[allow(clippy::too_many_arguments)]
fn may_reuse_page_layout(
    cache_generation: u64,
    document_generation: u64,
    cache_rendered_revision: u64,
    rendered_revision: u64,
    cache_viewport: CssSize,
    viewport: CssSize,
    cache_device_pixel_ratio: f32,
    device_pixel_ratio: f32,
    page_is_live: bool,
    navigation_pending: bool,
    frozen: bool,
) -> bool {
    cache_generation == document_generation
        && (navigation_pending
            || frozen
            || (cache_rendered_revision == rendered_revision
                && (page_is_live
                    || (cache_viewport == viewport
                        && cache_device_pixel_ratio == device_pixel_ratio))))
}

/// Native interaction facts paired with the canonical actor's pixel layout.
/// This deliberately has no DOM, selector engine, cascade, or layout entry
/// point: desktop is an adapter over `RenderedPage`, not a second browser.
struct DesktopPageAdapter {
    base: url::Url,
    forms: Vec<trust::doc::Form>,
    controls: trust::layout2::ControlMap,
    rich_editors: HashMap<usize, trust::layout2::RichEditorPresentation>,
    focus_order: Vec<usize>,
    direct_actor_nodes: bool,
    lazy_image_handles: HashSet<ImageHandle>,
    deferred_images: Vec<trust::doc::DeferredImage>,
    parents: HashMap<usize, usize>,
    fragment_y: HashMap<String, Option<f32>>,
    semantics: SemanticTree,
}

impl DesktopPageAdapter {
    fn from_rendered(
        base: url::Url,
        rendered: trust::http::RenderedPage,
    ) -> (Self, std::sync::Arc<trust::layout2::PixelLayout>) {
        let layout = rendered.layout.clone();
        (
            Self {
                base,
                forms: rendered.forms,
                controls: rendered.controls,
                rich_editors: rendered.rich_editors,
                focus_order: rendered.focus_order,
                direct_actor_nodes: rendered.direct_actor_nodes,
                lazy_image_handles: rendered.lazy_image_handles,
                deferred_images: rendered.deferred_images,
                parents: rendered.parents,
                fragment_y: rendered.fragment_y,
                semantics: rendered.semantics,
            },
            layout,
        )
    }

    fn is_inclusive_ancestor(&self, ancestor: usize, mut node: usize) -> bool {
        loop {
            if node == ancestor {
                return true;
            }
            let Some(parent) = self.parents.get(&node).copied() else {
                return false;
            };
            node = parent;
        }
    }
}

fn form_target_for_node(
    mut node: usize,
    controls: &trust::layout2::ControlMap,
    parents: &HashMap<usize, usize>,
) -> Option<(usize, usize)> {
    loop {
        if let Some(target) = controls.get(&node).copied() {
            return Some(target);
        }
        let parent = parents.get(&node).copied()?;
        if parent == node {
            return None;
        }
        node = parent;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ImageScheduleKey {
    generation: u64,
    revision: u64,
    scroll: CssPoint,
    viewport: CssSize,
}

#[derive(Clone, Copy, Debug)]
struct HeartDrag {
    axis: ScrollbarAxis,
    pointer_offset: f32,
    scrollport: Option<usize>,
    generation: u64,
}

impl HeartDrag {
    fn begin(
        scene: &Scene,
        control: ControlId,
        point: CssPoint,
        generation: u64,
    ) -> Option<(Self, bool)> {
        let (axis, thumb, scrollport) = match control {
            ControlId::VerticalHeart | ControlId::VerticalRail => {
                scene.vertical_heart_fraction(0.0)?;
                (
                    ScrollbarAxis::Vertical,
                    ControlId::VerticalHeart,
                    scene.principal_scrollport().map(|container| container.node),
                )
            }
            ControlId::HorizontalHeart | ControlId::HorizontalRail => {
                scrollbar_fraction(0.0, scene.page_size.width, scene.content_viewport.width)?;
                (ScrollbarAxis::Horizontal, ControlId::HorizontalHeart, None)
            }
            _ => return None,
        };
        let on_rail = control != thumb;
        let pointer_offset = if on_rail {
            0.0
        } else {
            let rect = scene
                .controls
                .iter()
                .find(|region| region.id == thumb)?
                .rect;
            match axis {
                ScrollbarAxis::Vertical => point.y - (rect.y + rect.height / 2.0),
                ScrollbarAxis::Horizontal => point.x - (rect.x + rect.width / 2.0),
            }
        };
        Some((
            Self {
                axis,
                pointer_offset,
                scrollport,
                generation,
            },
            on_rail,
        ))
    }
}

#[derive(Clone, Copy, Debug)]
struct HeartGlide {
    from: f32,
    to: f32,
    started: Instant,
}

struct ProtocolPageCache {
    generation: u64,
    revision: u64,
    viewport: CssSize,
    document: trust::doc::Doc,
    layout: trust::render::documents::ProtocolPaint,
    /// Parsed line index highlighted by the Gopherus keyboard model. This is
    /// present only for Gopher/Gemini; one-shot text protocols remain plain.
    selected: Option<usize>,
}

impl ProtocolPageCache {
    fn select(&mut self, selected: Option<usize>) -> bool {
        if self.selected == selected {
            return false;
        }
        self.selected = selected;
        trust::render::documents::select(&mut self.layout, &self.document, selected);
        true
    }

    fn selected_link(&self) -> Option<&Link> {
        self.selected
            .and_then(|line| self.document.lines.get(line))
            .and_then(|line| line.link.as_ref())
    }

    fn hover(&mut self, hit: Option<&PageHit>, pointer_owns_selection: bool) -> bool {
        if !pointer_owns_selection {
            return false;
        }
        let Some(hit) = hit.filter(|hit| hit.actor.is_none() && hit.link.is_some()) else {
            return false;
        };
        // Protocol paint uses one-based line identities, shared by every
        // wrapped fragment. Equal URLs on separate lines remain distinct.
        let Some(line) = hit.node.checked_sub(1).filter(|&line| {
            self.document
                .lines
                .get(line)
                .is_some_and(|line| line.link == hit.link)
        }) else {
            return false;
        };
        self.select(Some(line))
    }
}

/// Per-document image request state. The HTML image processing model keeps a
/// request available/broken once it reaches that state; this scheduler mirrors
/// that lifecycle while bounding the native frontend's network/decode work.
#[derive(Default)]
struct ImageLoadScheduler {
    generation: Option<u64>,
    page: Option<String>,
    epoch: u64,
    queued: VecDeque<trust::render::ImageRequest>,
    pending: HashSet<ImageHandle>,
    failed: HashSet<ImageHandle>,
    completed: HashSet<ImageHandle>,
    // At most one sleeping notification per document, outside the fetch
    // pool. Deferred images do not keep the loading animation running.
    lazy_wake: Option<tokio::task::JoinHandle<()>>,
    retired: bool,
}

/// Image request epochs are unique across tabs, so a completion for one
/// tab's document can never be taken for another's.
fn next_image_epoch() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Drop for ImageLoadScheduler {
    fn drop(&mut self) {
        self.cancel_lazy_wake();
    }
}

impl ImageLoadScheduler {
    fn cancel_lazy_wake(&mut self) {
        if let Some(wake) = self.lazy_wake.take() {
            wake.abort();
        }
    }

    fn advance_epoch(&mut self) {
        self.cancel_lazy_wake();
        self.epoch = next_image_epoch();
    }

    /// The tab went to the background: its requests stop, and those still
    /// wanted are made again when it is shown (they are neither failed nor
    /// complete).
    fn suspend(&mut self) {
        self.advance_epoch();
        self.queued.clear();
        self.pending.clear();
    }

    /// HTML #nav-stop for a document that stays live: requests in flight end
    /// as broken (their fetches were aborted) and their completions become
    /// inert, while the document may still request images afterwards.
    fn stop_pending(&mut self) -> bool {
        if self.retired
            || (self.pending.is_empty() && self.queued.is_empty() && self.lazy_wake.is_none())
        {
            return false;
        }
        self.advance_epoch();
        self.queued.clear();
        let pending: Vec<ImageHandle> = self.pending.drain().collect();
        self.failed.extend(pending);
        true
    }

    fn reset(&mut self, generation: u64, page: &url::Url) -> bool {
        if self.generation == Some(generation) && self.page.as_deref() == Some(page.as_str()) {
            return false;
        }
        self.generation = Some(generation);
        self.page = Some(page.to_string());
        self.advance_epoch();
        self.queued.clear();
        self.pending.clear();
        self.failed.clear();
        self.completed.clear();
        self.retired = false;
        true
    }

    fn retire(&mut self) -> bool {
        if self.retired {
            return false;
        }
        self.retired = true;
        self.advance_epoch();
        self.queued.clear();
        self.pending.clear();
        true
    }

    fn epoch(&self) -> u64 {
        self.epoch
    }

    fn accepts(&self, generation: u64, image_epoch: u64) -> bool {
        !self.retired && self.generation == Some(generation) && self.epoch == image_epoch
    }

    fn enqueue(&mut self, request: trust::render::ImageRequest) {
        if self.retired {
            return;
        }
        if self.pending.contains(&request.handle)
            || self.failed.contains(&request.handle)
            || self.completed.contains(&request.handle)
        {
            return;
        }
        self.pending.insert(request.handle);
        self.queued.push_back(request);
    }

    fn take_ready(
        &mut self,
        slots: usize,
        mut deferred: impl FnMut(&trust::render::ImageRequest) -> bool,
    ) -> Vec<trust::render::ImageRequest> {
        let mut ready = Vec::new();
        while !self.retired && ready.len() < slots {
            let Some(request) = self.queued.pop_front() else {
                break;
            };
            if deferred(&request) {
                // Reconsider only if still wanted at the next wake or scroll.
                self.pending.remove(&request.handle);
            } else {
                ready.push(request);
            }
        }
        ready
    }

    fn finish(&mut self, handle: ImageHandle, success: bool) -> bool {
        if !self.pending.remove(&handle) {
            return false;
        }
        if success {
            self.completed.insert(handle);
        } else {
            self.failed.insert(handle);
        }
        true
    }

    fn mark_cached(&mut self, handle: ImageHandle) -> bool {
        self.failed.remove(&handle);
        self.pending.remove(&handle);
        self.completed.insert(handle)
    }

    /// A miss in the decoded store can be a first load or a retry. The
    /// dimensions outlive the pixels, even when eviction removed the
    /// handle from this tab's set of resident images.
    fn begin_decode(&mut self, handle: ImageHandle, known_size: bool, visible: bool) -> bool {
        if self.failed.contains(&handle) || self.pending.contains(&handle) {
            return false;
        }
        if !visible && (self.completed.contains(&handle) || known_size) {
            return false;
        }
        // A different tab can evict a shared image without notifying us.
        self.completed.remove(&handle);
        true
    }

    /// SVG 2 #RenderingTree and HTML #update-the-rendering: an inline SVG's
    /// current geometry is part of this rendering update. Its serialized data
    /// URL is a presentation detail, not a new external image load per frame.
    /// Prepare these bounded, self-contained vectors before scene submission.
    /// Local snapshots: svgwg c403ca46ad04, HTML e5071a20c856 (2026-09-06).
    fn prepare_svg_data(
        &mut self,
        request: &trust::render::ImageRequest,
        store: &ImageStore,
        sizes: &mut trust::layout2::ImageSizes,
    ) -> Option<Result<Vec<ImageHandle>, String>> {
        trust::img::decode_graphical_svg_data_url(&request.source).map(|result| match result {
            Ok(image) => {
                sizes.insert(request.source.clone(), (image.width, image.height));
                let evicted = store.insert(request.handle, image);
                self.mark_cached(request.handle);
                Ok(evicted)
            }
            Err(error) => {
                self.failed.insert(request.handle);
                Err(error)
            }
        })
    }

    fn retry_evicted(&mut self, handle: ImageHandle) {
        self.completed.remove(&handle);
    }
}

/// Actor ids of graphical boundaries currently represented by retained
/// geometry. Scroll containers are Tier `Size`, independent formatting
/// contexts are Tier `WidthStable`, and paint-only hover selector subjects are
/// Tier `Paint`. Publishing only laid, correlated nodes is the graphical
/// counterpart of terminal `Doc.regions`/`Doc.boundaries`.
fn graphical_live_boundaries(layout: &trust::layout2::GraphicalLayout) -> (Vec<usize>, Vec<usize>) {
    let regions: Vec<usize> = layout
        .paint
        .scroll_containers
        .iter()
        .filter_map(|container| container.actor)
        .collect();
    let mut boundaries = layout
        .patch_boundaries
        .iter()
        .map(|boundary| boundary.actor)
        .chain(
            layout
                .paint_boundaries
                .iter()
                .map(|boundary| boundary.actor),
        )
        .collect::<Vec<_>>();
    boundaries.sort_unstable();
    boundaries.dedup();
    (regions, boundaries)
}

fn image_sizes_for_layout(
    decoded: &trust::layout2::ImageSizes,
    failed: &HashSet<ImageHandle>,
    sources: &[String],
) -> trust::layout2::ImageSizes {
    let mut sizes = decoded.clone();
    for source in sources {
        let handle = ImageHandle::for_source(source);
        if !failed.contains(&handle) {
            // HTML Rendering: while the UA expects an image to become
            // available, it remains a replaced element. CSS 2.2 §10.3.2's
            // no-intrinsic default object size is 300×150 CSS px. This avoids
            // laying a gallery's accessibility text out as page content while
            // its image requests are merely pending. A failed request is
            // deliberately omitted so the canonical alt-text path takes over.
            sizes.entry(source.clone()).or_insert(PENDING_IMAGE_SIZE);
        }
    }
    sizes
}

/// HTML lazy-image scheduling with a two-viewport look-ahead. Eager resources
/// keep their existing immediate path; lazy resources enter the queue shortly
/// before they can be painted. The returned visible set is also the only set
/// allowed to retry after decoded-cache eviction, preventing an off-screen
/// gallery from cycling forever through the bounded LRU.
fn scheduled_page_images(
    page: &PageLayoutCache,
    scroll: CssPoint,
    viewport: CssSize,
    scene: Option<&Scene>,
) -> (Vec<trust::render::ImageRequest>, HashSet<ImageHandle>) {
    // The visibility set is used only to schedule requests and retry
    // evicted images. HTML #lazy-loading-attributes also needs elements
    // whose pending images have no paint command yet.
    if page.layout.paint.image_requests.is_empty() && page.document.deferred_images.is_empty() {
        return (Vec::new(), HashSet::new());
    }
    let band = CssRect::new(
        scroll.x - viewport.width,
        scroll.y - viewport.height * 2.0,
        viewport.width * 3.0,
        viewport.height * 5.0,
    );
    let mut visible = HashSet::new();
    if let Some(scene) = scene {
        // Lazy fetching follows the same native nested-scroll/fixed transforms
        // as painting, even before the page actor handles its scroll task.
        let near_viewport = CssRect::new(
            scene.content_viewport.x - viewport.width,
            scene.content_viewport.y - viewport.height * 2.,
            viewport.width * 3.,
            viewport.height * 5.,
        );
        collect_visible_image_handles(&scene.primitives, near_viewport, &mut visible);
    } else {
        collect_visible_image_handles(&page.layout.paint.primitives, band, &mut visible);
    }
    // Fixed-position image commands are viewport-relative. They are cheap and
    // necessarily near the user whenever their layer is active.
    for command in page
        .layout
        .paint
        .fixed_under_primitives
        .iter()
        .chain(page.layout.paint.fixed_primitives.iter())
        .chain(
            page.layout
                .paint
                .top_layer
                .iter()
                .flat_map(|entry| entry.primitives.iter()),
        )
    {
        if let trust::render::DisplayCommand::Image { handle, .. } = command {
            visible.insert(*handle);
        }
    }
    // HTML #lazy-loading-attributes observes elements, not decoded image
    // commands. An unsized pending img can paint only alt text; retain the
    // canonical element rectangles so it can start fetching in that state.
    for image in &page.document.deferred_images {
        let rect = image.rect;
        if image.fixed
            || (rect.x <= band.x + band.width
                && rect.x + rect.width >= band.x
                && rect.y <= band.y + band.height
                && rect.y + rect.height >= band.y)
        {
            visible.insert(ImageHandle::for_source(&image.source));
        }
    }
    let mut requests: Vec<_> = page
        .layout
        .paint
        .image_requests
        .iter()
        .filter(|request| {
            !page.document.lazy_image_handles.contains(&request.handle)
                || visible.contains(&request.handle)
        })
        .cloned()
        .collect();
    let mut requested: HashSet<_> = requests.iter().map(|request| request.handle).collect();
    for image in &page.document.deferred_images {
        let handle = ImageHandle::for_source(&image.source);
        if visible.contains(&handle) && requested.insert(handle) {
            requests.push(trust::render::ImageRequest {
                handle,
                source: image.source.clone(),
            });
        }
    }
    // The look-ahead admits first loads. Only pixels in the clipped,
    // composed viewport justify decoding an evicted image again. Several
    // screens of large images can easily exceed the entire decoded LRU.
    let retries = match scene {
        Some(scene) => scene.visible_image_revisions().into_keys().collect(),
        None => visible,
    };
    (requests, retries)
}

fn collect_visible_image_handles(
    commands: &[trust::render::DisplayCommand],
    band: CssRect,
    visible: &mut HashSet<ImageHandle>,
) {
    let mut transform = trust::render::Affine2d::IDENTITY;
    let mut stack = Vec::new();
    for command in commands {
        match command {
            trust::render::DisplayCommand::PushTransform(next) => {
                stack.push(transform);
                transform = transform.then(*next);
            }
            trust::render::DisplayCommand::PopTransform => {
                transform = stack.pop().unwrap_or(trust::render::Affine2d::IDENTITY);
            }
            trust::render::DisplayCommand::Image { rect, handle, .. } => {
                let corners = [
                    CssPoint::new(rect.x, rect.y),
                    CssPoint::new(rect.x + rect.width, rect.y),
                    CssPoint::new(rect.x, rect.y + rect.height),
                    CssPoint::new(rect.x + rect.width, rect.y + rect.height),
                ]
                .map(|point| transform.map_point(point));
                let left = corners
                    .iter()
                    .map(|point| point.x)
                    .fold(f32::INFINITY, f32::min);
                let right = corners
                    .iter()
                    .map(|point| point.x)
                    .fold(f32::NEG_INFINITY, f32::max);
                let top = corners
                    .iter()
                    .map(|point| point.y)
                    .fold(f32::INFINITY, f32::min);
                let bottom = corners
                    .iter()
                    .map(|point| point.y)
                    .fold(f32::NEG_INFINITY, f32::max);
                if left < band.x + band.width
                    && right > band.x
                    && top < band.y + band.height
                    && bottom > band.y
                {
                    visible.insert(*handle);
                }
            }
            _ => {}
        }
    }
}

struct TerminalSession {
    id: u64,
    forwarder: tokio::task::AbortHandle,
    address: String,
    view: trust::terminal_view::TerminalView,
    handle: trust::telnet::Handle,
    cols: u16,
    rows: u16,
    connected: bool,
    line_editor: TextEditor,
    line_input: trust::terminal_view::TerminalInputView,
    mouse_button: Option<u8>,
    last_mouse_cell: Option<(u16, u16)>,
    wheel_remainder: f32,
}

impl TerminalSession {
    fn char_mode(&self) -> bool {
        self.view.terminal.char_mode(self.connected)
    }

    fn edit_line_navigation(&mut self, input: &KeyInput) -> bool {
        self.connected
            && !self.char_mode()
            && matches!(input.key, Key::Home | Key::End)
            && self.line_editor.handle_key(input)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.forwarder.abort();
    }
}

impl TerminalSession {
    fn receive(&mut self, id: u64, events: Vec<trust::telnet::Event>) -> Option<String> {
        if self.id != id {
            return None;
        }
        let mut status = None;
        for event in events {
            self.view.terminal.observe(&event);
            match event {
                trust::telnet::Event::Connected { peer, tls } => {
                    self.connected = true;
                    status = Some(format!(
                        "Connected to {peer}{} · Ctrl-] for COMMAND",
                        if tls { " over TLS" } else { "" }
                    ));
                }
                trust::telnet::Event::Data(data) => {
                    for reply in self.view.process(&data) {
                        if let Err(error) = self
                            .handle
                            .commands
                            .try_send(trust::telnet::Command::Send(reply))
                        {
                            status = Some(error.to_string());
                        }
                    }
                }
                trust::telnet::Event::Closed(reason) => {
                    self.connected = false;
                    status = Some(reason.map_or_else(
                        || "Connection closed. COMMAND: reconnect".into(),
                        |error| format!("Telnet: {error}"),
                    ));
                }
                trust::telnet::Event::Charset(encoding) => {
                    status = Some(format!(
                        "Server negotiated the {} character set",
                        match encoding {
                            trust::terminal::Encoding::Utf8 => "UTF-8",
                            trust::terminal::Encoding::Cp437 => "CP437",
                        }
                    ));
                }
                _ => {}
            }
        }
        status
    }

    fn send_input(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        if !self.connected {
            return Err("Telnet connection is closed".into());
        }
        if let Some(signal) = self.view.terminal.signal(&bytes) {
            return self
                .handle
                .commands
                .try_send(trust::telnet::Command::SendIac(signal))
                .map_err(|error| error.to_string());
        }
        let echo = (!self.view.terminal.remote_echo()).then(|| bytes.clone());
        self.handle
            .commands
            .try_send(trust::telnet::Command::Send(bytes))
            .map_err(|error| error.to_string())?;
        self.view.terminal.screen_mut().set_scrollback(0);
        if let Some(bytes) = echo {
            self.view.terminal.echo_input(&bytes);
        }
        Ok(())
    }

    fn submit_line(&mut self, history: &mut trust::command::History) -> Result<(), String> {
        self.send_input(
            self.view
                .terminal
                .encode_line(self.line_editor.raw_text())?,
        )?;
        // RFC 1184 §§2.2, 5.1: keep ordinary local input ready to resend,
        // but clear submitted secrets before local echo resumes.
        if self.view.terminal.remote_echo() {
            self.line_editor.set_text("");
            history.detach();
        } else {
            history.push(self.line_editor.raw_text());
            self.line_editor.select_all();
        }
        Ok(())
    }

    fn recall_line(&mut self, older: bool, history: &mut trust::command::History) {
        // RFC 1184 §2.2: history belongs to local EDIT, and a secret draft
        // must never be stashed by history navigation while ECHO is remote.
        if !self.connected || self.char_mode() || self.view.terminal.remote_echo() {
            return;
        }
        let recalled = if older {
            history.up(self.line_editor.raw_text())
        } else {
            history.down()
        };
        if let Some(text) = recalled {
            self.line_editor.set_text(&text);
        }
    }

    fn paste(&mut self, text: &str, history: &mut trust::command::History) -> Result<(), String> {
        if !self.connected {
            return Err("Telnet connection is not ready. COMMAND: status / reconnect".into());
        }
        if self.char_mode() {
            self.send_input(self.view.terminal.encode_paste(text)?)
        } else {
            let paste = self.view.terminal.line_paste(
                &self.line_editor.text(),
                self.line_editor.selection(),
                text,
            )?;
            if !paste.bytes.is_empty() {
                self.send_input(paste.bytes)?;
            }
            if !self.view.terminal.remote_echo() {
                for line in paste.completed.lines() {
                    history.push(line);
                }
            }
            history.detach();
            self.line_editor.set_text(&paste.draft);
            Ok(())
        }
    }
}

struct CpuDesktopRenderer {
    raster: Box<VelloCpuRenderer>,
    retained: Vec<u32>,
    size: PhysicalSize,
    valid: bool,
}

impl CpuDesktopRenderer {
    fn new() -> Self {
        Self {
            raster: Box::new(VelloCpuRenderer::new()),
            retained: Vec::new(),
            size: PhysicalSize::new(0, 0),
            valid: false,
        }
    }

    fn render(&mut self, scene: &Scene, damage: Option<CssRect>) -> Result<&[u32], String> {
        let size = scene.viewport.physical;
        if self.size != size {
            self.size = size;
            self.retained
                .resize(size.width as usize * size.height as usize, 0);
            self.valid = false;
        }
        if self.valid
            && let Some(damage) = damage.and_then(|rect| raster_damage(scene, rect))
        {
            let frame = self.raster.render(&damage.scene)?;
            let source_width = frame.size.width as usize;
            let target_width = size.width as usize;
            let start_x = damage.x as usize;
            let start_y = damage.y as usize;
            for row in 0..frame.size.height as usize {
                let source = row * source_width..(row + 1) * source_width;
                let target_start = (start_y + row) * target_width + start_x;
                self.retained[target_start..target_start + source_width]
                    .copy_from_slice(&frame.pixels[source]);
            }
        } else {
            let frame = self.raster.render(scene)?;
            self.retained.copy_from_slice(frame.pixels);
            self.valid = true;
        }
        Ok(&self.retained)
    }
}

enum DesktopRenderer {
    Cpu(CpuDesktopRenderer),
    Hybrid(Box<VelloHybridRenderer>),
}

impl DesktopRenderer {
    fn kind(&self) -> RendererKind {
        match self {
            Self::Cpu(_) => RendererKind::Cpu,
            Self::Hybrid(renderer) => renderer.kind(),
        }
    }
}

struct NativePointerLock {
    generation: u64,
    position: CssPoint,
    confined: bool,
}

/// The most option rows a select's drop-down box shows before it scrolls.
const SELECT_POPUP_MAX_ROWS: usize = 20;
/// How long typed characters accumulate into one typeahead search.
const SELECT_TYPEAHEAD_TIMEOUT: Duration = Duration::from_millis(1000);

/// A row of a select's drop-down box: an optgroup's label, or an option of
/// the select's list of options (HTML #the-optgroup-element).
#[derive(Clone, Debug, PartialEq)]
enum SelectPopupRow {
    Group(String),
    Option(usize),
}

/// Where the drop-down box was last painted, for hit testing.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SelectPopupGeometry {
    rect: CssRect,
    row_height: f32,
    visible: usize,
}

/// HTML #the-select-element: the desktop's drop-down box of a select (a
/// list box whose options toggle, for `multiple`), which the presentation
/// layer paints above the page. Pointer, keyboard and typeahead choose an
/// option; picking one runs the page's #concept-select-pick (toggling runs
/// #concept-select-toggle) through the controller, or updates a static
/// form's model. While it is shown, the page's `:open` matches the select
/// (#selector-open, `PageCmd::PickerOpen`).
#[derive(Debug)]
struct SelectPopup {
    form: usize,
    field: usize,
    /// The select element in the living page.
    node: Option<usize>,
    control: trust::doc::SelectControl,
    rows: Vec<SelectPopupRow>,
    /// The highlighted option.
    highlight: Option<usize>,
    /// The first row shown.
    scroll: usize,
    typeahead: String,
    typeahead_at: Option<Instant>,
    painted: Option<SelectPopupGeometry>,
    /// The option a pointer press inside the box landed on.
    pressed: Option<usize>,
}

impl SelectPopup {
    fn new(
        form: usize,
        field: usize,
        node: Option<usize>,
        control: trust::doc::SelectControl,
    ) -> Self {
        let mut rows = Vec::new();
        let mut group: Option<&str> = None;
        for (index, option) in control.options.iter().enumerate() {
            if option.group.as_deref() != group {
                group = option.group.as_deref();
                if let Some(label) = group {
                    rows.push(SelectPopupRow::Group(label.to_string()));
                }
            }
            rows.push(SelectPopupRow::Option(index));
        }
        let highlight = control
            .selected_index()
            .filter(|&index| !control.options[index].disabled)
            .or_else(|| control.options.iter().position(|option| !option.disabled));
        let mut popup = Self {
            form,
            field,
            node,
            control,
            rows,
            highlight,
            scroll: 0,
            typeahead: String::new(),
            typeahead_at: None,
            painted: None,
            pressed: None,
        };
        popup.reveal_highlight(SELECT_POPUP_MAX_ROWS);
        popup
    }

    fn row_of(&self, option: usize) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| *row == SelectPopupRow::Option(option))
    }

    /// Scroll so the highlighted option's row is among `visible` rows.
    fn reveal_highlight(&mut self, visible: usize) {
        let Some(row) = self.highlight.and_then(|option| self.row_of(option)) else {
            return;
        };
        let visible = visible.max(1);
        if row < self.scroll {
            self.scroll = row;
        } else if row >= self.scroll + visible {
            self.scroll = row + 1 - visible;
        }
    }

    fn visible_rows(&self) -> usize {
        self.painted
            .map_or(SELECT_POPUP_MAX_ROWS, |geometry| geometry.visible)
    }

    /// The enabled option `steps` options away from the highlight (from the
    /// first or last option without one), stopping at the ends.
    fn step(&self, steps: isize) -> Option<usize> {
        let enabled: Vec<usize> = (0..self.control.options.len())
            .filter(|&index| !self.control.options[index].disabled)
            .collect();
        if enabled.is_empty() {
            return None;
        }
        let current = self
            .highlight
            .and_then(|option| enabled.iter().position(|&index| index == option));
        let target = match current {
            Some(position) => (position as isize + steps).clamp(0, enabled.len() as isize - 1),
            None if steps < 0 => enabled.len() as isize - 1,
            None => 0,
        };
        enabled.get(target as usize).copied()
    }

    /// HTML leaves typeahead to the user agent: the next enabled option
    /// after the highlight whose label starts with the typed text (ASCII
    /// case-insensitively); repeating one character cycles through the
    /// options it starts.
    fn typeahead(&mut self, text: &str, now: Instant) -> Option<usize> {
        if self
            .typeahead_at
            .is_none_or(|at| now.duration_since(at) > SELECT_TYPEAHEAD_TIMEOUT)
        {
            self.typeahead.clear();
        }
        self.typeahead_at = Some(now);
        self.typeahead.push_str(&text.to_lowercase());
        let first = self.typeahead.chars().next()?;
        let repeated = self.typeahead.chars().all(|c| c == first);
        let needle = if repeated {
            first.to_string()
        } else {
            self.typeahead.clone()
        };
        let count = self.control.options.len();
        let start = self.highlight.map_or(0, |index| {
            if repeated || self.typeahead.chars().count() == 1 {
                index + 1
            } else {
                index
            }
        });
        (0..count)
            .map(|offset| (start + offset) % count)
            .find(|&index| {
                let option = &self.control.options[index];
                !option.disabled
                    && option
                        .label
                        .trim_start()
                        .to_lowercase()
                        .starts_with(&needle)
            })
    }

    /// The option under `point`, in the painted box.
    fn option_at(&self, point: CssPoint) -> Option<Option<usize>> {
        let geometry = self.painted?;
        let rect = geometry.rect;
        if point.x < rect.x
            || point.y < rect.y
            || point.x >= rect.x + rect.width
            || point.y >= rect.y + rect.height
        {
            return None;
        }
        let row = self.scroll + ((point.y - rect.y - 1.0).max(0.0) / geometry.row_height) as usize;
        Some(match self.rows.get(row) {
            Some(SelectPopupRow::Option(index)) => Some(*index),
            _ => None,
        })
    }
}

/// The document that owns the one native file dialog in a window.
#[derive(Clone, Copy)]
struct FileDialogOwner {
    tab: tabs::TabId,
    generation: u64,
}

struct DesktopWindow {
    /// The tab shown in the window. Every other tab is in `tabs`.
    tab: Box<tabs::Tab>,
    tabs: tabs::TabSet,
    /// The tab strip's interaction state.
    strip: window_chrome::StripUi,
    /// Only the tab strip needs repainting (`draw_partial`), and where its
    /// commands lie in the retained scene.
    strip_redraw_pending: bool,
    strip_range: std::ops::Range<usize>,
    /// Since when a background tab has been loading, which the strip's
    /// loading jewels pulse from while the shown tab is not loading.
    background_loading_since: Option<Instant>,
    strip_tick_scheduled: bool,
    /// The title last given to the native window.
    window_title: String,
    /// Keys whose press was a browser shortcut: their release is the
    /// browser's too.
    swallowed_keys: HashSet<winit::keyboard::PhysicalKey>,
    /// The hyperlink the middle button was pressed on.
    aux_press_link: Option<String>,
    /// When background tabs next need an eligibility check.
    sleep_check_scheduled: Option<Instant>,
    /// The page waiting for the native file dialog, if one is open.
    file_dialog: Option<FileDialogOwner>,
    file_drag: Option<NativeFileDrag>,
    next_file_drag: u64,
    renderer: Option<DesktopRenderer>,
    renderer_preference: RendererPreference,
    /// The GPU device every window's Hybrid renderer shares (`windowing`).
    shared_gpu: std::rc::Rc<std::cell::RefCell<Option<trust::render::vello_hybrid::HybridDevice>>>,
    surface: Option<Surface<OwnedDisplayHandle, Arc<Window>>>,
    context: Option<Context<OwnedDisplayHandle>>,
    window: Option<Arc<Window>>,
    accessibility: Option<AccessAdapter>,
    metrics: ViewportMetrics,
    scene: Option<Scene>,
    /// Selection already baked into the retained scene. The live selection
    /// can change before the old scene is replaced by the next draw.
    scene_has_page_selection: bool,
    /// The retained scene has preview glyphs without canonical DOM offsets.
    /// Recompose the page's real text before pointer selection hit-testing.
    scene_has_speculative_editor_text: bool,
    pointer: CssPoint,
    pointer_inside: bool,
    /// Pointer hover owns line-page selection until the next keyboard input.
    /// Re-hit-testing a scene must not undo keyboard navigation under a still mouse.
    protocol_pointer_selection: bool,
    cursor_icon: CursorIcon,
    cursor_custom: Option<(ImageHandle, u16, u16)>,
    cursor_visible: bool,
    pointer_lock: Option<NativePointerLock>,
    /// Fullscreen API: the window shows the live page fullscreen at its
    /// request (borderless, browse chrome hidden).
    page_fullscreen: bool,
    /// A fullscreen request answered once the resized viewport reached the
    /// page, or at the deadline if the window manager never resizes.
    fullscreen_reply: Option<(u64, std::time::Instant)>,
    custom_cursors: HashMap<(ImageHandle, u16, u16), CustomCursor>,
    cursor_hotspots: HashMap<ImageHandle, (u16, u16)>,
    modifiers: ModifiersState,
    screen_origin: (i32, i32),
    page_pointer_buttons: u16,
    range_drag: Option<range::RangeDrag>,
    range_drag_serial: u32,
    touches: touch::TouchState,
    command_history: trust::command::History,
    downloads_in_flight: usize,
    composing: bool,
    /// Last scoped editable caret sent to the window manager. The tab and
    /// document identity prevent an equal rectangle in another page from
    /// suppressing its initial IME update.
    scoped_ime_cursor: Option<(tabs::TabId, u64, CssRect)>,
    runtime: Handle,
    /// This window's events go through it (`windowing`).
    event_proxy: WindowProxy,
    image_store: ImageStore,
    animations: AnimationPlayer,
    window_focused: bool,
    /// Native visibility belongs to the window, not to the selected tab.
    window_occluded: bool,
    /// The page's context menu, while it shows (`context_menu`).
    context_menu: Option<context_menu::PageContextMenu>,
    /// A secondary click or the menu key asked a live page whether the
    /// context menu shows (it fires `contextmenu`): where to show it.
    context_menu_request: Option<(CssPoint, bool)>,
    /// The button whose press closed the context menu; its release is
    /// consumed with it.
    context_menu_swallow: Option<MouseButton>,
    /// Only the overlay needs repainting (`draw_partial`).
    overlay_redraw_pending: bool,
    /// A video the retained scene shows has a new frame (`draw_partial`).
    video_redraw_pending: bool,
    /// Where the overlay's commands start in the retained scene, and the
    /// rectangle they painted.
    overlay_start: usize,
    overlay_damage: Option<CssRect>,
    /// A page's request that the user confirm leaving it, while it shows
    /// (`unload_prompt`), and the requests waiting behind it.
    unload_prompt: Option<unload_prompt::UnloadPromptUi>,
    queued_unload_prompts: VecDeque<(tabs::TabId, trust::js::UnloadPrompt)>,
    /// Tabs whose pages were asked whether they may be left, and why.
    leaving: HashMap<tabs::TabId, (u64, unload_prompt::Leaving)>,
    /// Quitting waits for the pages' answers.
    quitting: Option<unload_prompt::Quitting>,
    clipboard: Option<arboard::Clipboard>,
    /// The window closed: its pages unloaded, and `DesktopApp` drops it.
    closed: bool,
    /// What this window asked of the application (`windowing`).
    app_requests: Vec<AppRequest>,
    /// Ctrl+N's new windows waiting for their activation tokens, with the
    /// size each takes.
    pending_new_windows: Vec<(winit::event_loop::AsyncRequestSerial, Option<(f64, f64)>)>,
    /// The native window opens with this activation token and logical size.
    activation_token: Option<String>,
    initial_size: Option<(f64, f64)>,
    bookmarks: Option<trust::bookmarks::Worker>,
    pressed_control: Option<ControlId>,
    chrome_tick: FrameWake,
    /// winit/Softbuffer may deliver platform exposure/redraw notifications
    /// after a present. Only browser/UI invalidation is allowed to consume CPU
    /// and build a new frame; this latch prevents an idle presentation loop.
    redraw_pending: bool,
    /// ImageStore is shared by old/new scenes. Snapshot visible resource
    /// identities at presentation time to bound decoded/animated pixel damage.
    presented_image_revisions: HashMap<ImageHandle, Option<u64>>,
    /// Native surface recreation/exposure can require a present even when the
    /// renderer-neutral scene is byte-identical to the last one.
    force_full_raster: bool,
}

/// Native page wheel sensitivity is a UA choice (Pointer Events 4
/// #events-wheelevents, local 49c398264c8d). Use 120 CSS pixels per discrete
/// wheel unit, preserving fractional units. Touchpad pixel deltas are already
/// distances and only need device-to-CSS conversion.
fn page_wheel_delta(delta: MouseScrollDelta, scale: ScaleFactor) -> CssPoint {
    match delta {
        MouseScrollDelta::LineDelta(x, y) => CssPoint::new(-x * 120.0, -y * 120.0),
        MouseScrollDelta::PixelDelta(position) => CssPoint::new(
            (-position.x / scale.get()) as f32,
            (-position.y / scale.get()) as f32,
        ),
    }
}

/// Apply a wheel delta to the deepest scroll container and return the portion
/// that could not be consumed. CSS Overflow 3 §2.3 allows that residual to
/// continue to an ancestor scrollport (the default `overscroll-behavior:auto`);
/// this matters for auto-height `overflow:auto` wrappers whose scroll range is
/// zero even though their computed overflow makes them discoverable.
fn scroll_container_delta(container: &ScrollContainer, delta: CssPoint) -> (CssPoint, CssPoint) {
    // The value or CSS dimensions can change between an optimistic native
    // request and the actor's revised scrollport. Consume only this input
    // delta, even when the previous request lies outside the new range.
    let current = if container.textarea.is_some() {
        container.clamp_offset(container.offset)
    } else {
        container.offset
    };
    let mut next = current;
    let mut residual = delta;
    let target = container.clamp_offset(CssPoint::new(current.x + delta.x, current.y + delta.y));
    if container.horizontal {
        next.x = target.x;
        residual.x = delta.x - (next.x - current.x);
        if container.contain_overscroll[0] {
            residual.x = 0.;
        }
    }
    if container.vertical {
        next.y = target.y;
        residual.y = delta.y - (next.y - current.y);
        if container.contain_overscroll[1] {
            residual.y = 0.;
        }
    }
    (next, residual)
}

/// Browser-page navigation keys use the same retained CSS-pixel scroll state
/// as wheel and scrollbar input. A page step leaves a small visual overlap so
/// readers retain context; arrow keys use the controller's ordinary 40px line
/// step, and Home/End select the scrolling area's vertical extremes.
fn viewport_scroll_key_target(
    key: &Key,
    current: CssPoint,
    viewport: CssSize,
    page: CssSize,
) -> Option<CssPoint> {
    let max_x = (page.width - viewport.width).max(0.0);
    let max_y = (page.height - viewport.height).max(0.0);
    let x = current.x.clamp(0.0, max_x);
    let y = current.y.clamp(0.0, max_y);
    let line_step = 40.0;
    let page_step = viewport.height.max(1.0) * 0.9;
    let target = match key {
        Key::ArrowUp => CssPoint::new(x, (y - line_step).max(0.0)),
        Key::ArrowDown => CssPoint::new(x, (y + line_step).min(max_y)),
        Key::ArrowLeft => CssPoint::new((x - line_step).max(0.0), y),
        Key::ArrowRight => CssPoint::new((x + line_step).min(max_x), y),
        Key::PageUp => CssPoint::new(x, (y - page_step).max(0.0)),
        Key::PageDown => CssPoint::new(x, (y + page_step).min(max_y)),
        Key::Home => CssPoint::new(x, 0.0),
        Key::End => CssPoint::new(x, max_y),
        _ => return None,
    };
    Some(target)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CssCursorFallback {
    Automatic,
    Hidden,
    Icon(CursorIcon),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CssCursorImage {
    source: String,
    hotspot: Option<(u16, u16)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CssCursorSpec {
    images: Vec<CssCursorImage>,
    fallback: CssCursorFallback,
}

fn parse_css_cursor(value: &str) -> Option<CssCursorSpec> {
    let parts = split_css_cursor_list(value);
    let fallback = css_cursor_fallback(parts.last()?.trim())?;
    let images = parts[..parts.len().saturating_sub(1)]
        .iter()
        .map(|part| parse_css_cursor_image(part))
        .collect::<Option<Vec<_>>>()?;
    Some(CssCursorSpec { images, fallback })
}

fn split_css_cursor_list(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut quote = None;
    let mut escaped = false;
    let mut start = 0usize;
    for (index, ch) in value.char_indices() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == active {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                parts.push(&value[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&value[start..]);
    parts
}

fn parse_css_cursor_image(value: &str) -> Option<CssCursorImage> {
    // CSS UI 4 #cursor: `<url> [<x> <y>]?`; the URL's CSS escapes are resolved.
    let (source, rest) = trust::dom::css_url_prefix(value)?;
    if source.is_empty() {
        return None;
    }
    let coordinate_tokens = rest.split_whitespace().collect::<Vec<_>>();
    let hotspot = match coordinate_tokens.as_slice() {
        [] => None,
        [x, y] => {
            let x = x.parse::<f32>().ok()?.round().clamp(0.0, u16::MAX as f32) as u16;
            let y = y.parse::<f32>().ok()?.round().clamp(0.0, u16::MAX as f32) as u16;
            Some((x, y))
        }
        _ => return None,
    };
    Some(CssCursorImage { source, hotspot })
}

fn css_cursor_fallback(value: &str) -> Option<CssCursorFallback> {
    let icon = match value.trim().to_ascii_lowercase().as_str() {
        "auto" => return Some(CssCursorFallback::Automatic),
        "none" => return Some(CssCursorFallback::Hidden),
        "default" => CursorIcon::Default,
        "context-menu" => CursorIcon::ContextMenu,
        "help" => CursorIcon::Help,
        "pointer" => CursorIcon::Pointer,
        "progress" => CursorIcon::Progress,
        "wait" => CursorIcon::Wait,
        "cell" => CursorIcon::Cell,
        "crosshair" => CursorIcon::Crosshair,
        "text" => CursorIcon::Text,
        "vertical-text" => CursorIcon::VerticalText,
        "alias" => CursorIcon::Alias,
        "copy" => CursorIcon::Copy,
        "move" => CursorIcon::Move,
        "no-drop" => CursorIcon::NoDrop,
        "not-allowed" => CursorIcon::NotAllowed,
        "grab" => CursorIcon::Grab,
        "grabbing" => CursorIcon::Grabbing,
        "e-resize" => CursorIcon::EResize,
        "n-resize" => CursorIcon::NResize,
        "ne-resize" => CursorIcon::NeResize,
        "nw-resize" => CursorIcon::NwResize,
        "s-resize" => CursorIcon::SResize,
        "se-resize" => CursorIcon::SeResize,
        "sw-resize" => CursorIcon::SwResize,
        "w-resize" => CursorIcon::WResize,
        "ew-resize" => CursorIcon::EwResize,
        "ns-resize" => CursorIcon::NsResize,
        "nesw-resize" => CursorIcon::NeswResize,
        "nwse-resize" => CursorIcon::NwseResize,
        "col-resize" => CursorIcon::ColResize,
        "row-resize" => CursorIcon::RowResize,
        "all-scroll" => CursorIcon::AllScroll,
        "zoom-in" => CursorIcon::ZoomIn,
        "zoom-out" => CursorIcon::ZoomOut,
        _ => return None,
    };
    Some(CssCursorFallback::Icon(icon))
}

fn resolve_cursor_source(base: &url::Url, source: &str) -> Option<String> {
    if source.starts_with("data:") || source.starts_with("blob:") {
        Some(source.to_string())
    } else {
        base.join(source).ok().map(|url| url.to_string())
    }
}

fn native_cursor_pixels(
    image: &trust::render::ImageResource,
    hotspot: (u16, u16),
) -> Option<(Vec<u8>, u16, u16, u16, u16)> {
    let (width, height) = (image.width, image.height);
    if width == 0 || height == 0 {
        return None;
    }
    let max = u32::from(winit::window::MAX_CURSOR_SIZE);
    let scale = (max as f64 / width as f64)
        .min(max as f64 / height as f64)
        .min(1.0);
    let out_width = ((width as f64 * scale).round() as u32).max(1);
    let out_height = ((height as f64 * scale).round() as u32).max(1);
    let rgba = if out_width == width && out_height == height {
        image.rgba.to_vec()
    } else {
        let source = image::RgbaImage::from_raw(width, height, image.rgba.to_vec())?;
        image::imageops::resize(
            &source,
            out_width,
            out_height,
            image::imageops::FilterType::Lanczos3,
        )
        .into_raw()
    };
    let hotspot_x = ((u32::from(hotspot.0).min(width - 1) as f64 * scale).round() as u32)
        .min(out_width - 1) as u16;
    let hotspot_y = ((u32::from(hotspot.1).min(height - 1) as f64 * scale).round() as u32)
        .min(out_height - 1) as u16;
    Some((
        rgba,
        out_width as u16,
        out_height as u16,
        hotspot_x,
        hotspot_y,
    ))
}

impl DesktopWindow {
    fn new(
        runtime: Handle,
        event_proxy: WindowProxy,
        renderer_preference: RendererPreference,
        initial_navigation: Option<String>,
    ) -> Self {
        let mut tabs = tabs::TabSet::default();
        let first = tabs.allocate_id();
        let browser = tabs::new_controller(&runtime, &event_proxy, first);
        Self::with_first_tab(
            tabs,
            first,
            browser,
            runtime,
            event_proxy,
            renderer_preference,
            initial_navigation,
        )
    }

    fn with_first_tab(
        tabs: tabs::TabSet,
        first: tabs::TabId,
        mut browser: BrowserController,
        runtime: Handle,
        event_proxy: WindowProxy,
        renderer_preference: RendererPreference,
        initial_navigation: Option<String>,
    ) -> Self {
        let clipboard = arboard::Clipboard::new().ok();
        browser.set_clipboard_available(clipboard.is_some());
        let image_store = ImageStore::default();
        if let Err(error) = ensure_embedded_heart_assets(&image_store) {
            eprintln!("trust-desktop: heart assets unavailable: {error}");
        }
        let animations = AnimationPlayer::new(event_proxy.clone());
        let mut tabs = tabs;
        tabs.order.push(first);
        Self {
            tab: Box::new(tabs::Tab::new(first, browser, initial_navigation)),
            tabs,
            strip: Default::default(),
            strip_redraw_pending: false,
            strip_range: 0..0,
            background_loading_since: None,
            strip_tick_scheduled: false,
            window_title: String::new(),
            swallowed_keys: HashSet::new(),
            aux_press_link: None,
            sleep_check_scheduled: None,
            file_dialog: None,
            file_drag: None,
            next_file_drag: 1,
            renderer: None,
            renderer_preference,
            shared_gpu: Default::default(),
            surface: None,
            context: None,
            window: None,
            accessibility: None,
            metrics: ViewportMetrics::from_physical(
                PhysicalSize::new(960, 640),
                ScaleFactor::default(),
            ),
            scene: None,
            scene_has_page_selection: false,
            scene_has_speculative_editor_text: false,
            pointer: CssPoint::default(),
            pointer_inside: false,
            protocol_pointer_selection: false,
            cursor_icon: CursorIcon::Default,
            cursor_custom: None,
            cursor_visible: true,
            pointer_lock: None,
            page_fullscreen: false,
            fullscreen_reply: None,
            custom_cursors: HashMap::new(),
            cursor_hotspots: HashMap::new(),
            modifiers: ModifiersState::empty(),
            screen_origin: (0, 0),
            page_pointer_buttons: 0,
            range_drag: None,
            range_drag_serial: 0,
            touches: Default::default(),
            command_history: trust::command::History::default(),
            downloads_in_flight: 0,
            composing: false,
            scoped_ime_cursor: None,
            runtime,
            event_proxy,
            image_store,
            animations,
            window_focused: true,
            window_occluded: false,
            context_menu: None,
            context_menu_request: None,
            context_menu_swallow: None,
            overlay_redraw_pending: false,
            video_redraw_pending: false,
            overlay_start: 0,
            overlay_damage: None,
            unload_prompt: None,
            queued_unload_prompts: VecDeque::new(),
            leaving: HashMap::new(),
            quitting: None,
            clipboard,
            closed: false,
            app_requests: Vec::new(),
            pending_new_windows: Vec::new(),
            activation_token: None,
            initial_size: None,
            bookmarks: None,
            pressed_control: None,
            chrome_tick: FrameWake::default(),
            redraw_pending: false,
            presented_image_revisions: HashMap::new(),
            force_full_raster: true,
        }
    }

    fn request_page_images(
        &mut self,
        generation: u64,
        page: &url::Url,
        requests: &[trust::render::ImageRequest],
        visible_retries: &HashSet<ImageHandle>,
    ) {
        self.sync_image_document(generation, page);
        if self.tab.image_loads.retired {
            return;
        }
        let image_epoch = self.tab.image_loads.epoch();
        for request in requests {
            if self.tab.image_loads.completed.contains(&request.handle)
                && self.image_store.contains(request.handle)
            {
                if visible_retries.contains(&request.handle) {
                    let _ = self.image_store.get(request.handle);
                }
                continue;
            }
            if let Some(image) = self.image_store.get(request.handle) {
                if self.tab.image_loads.mark_cached(request.handle)
                    && self.tab.image_sizes.get(&request.source)
                        != Some(&(image.width, image.height))
                {
                    self.tab
                        .image_sizes
                        .insert(request.source.clone(), (image.width, image.height));
                    self.tab.decoded_images_pending_layout = true;
                }
                continue;
            }
            let known_size = self.tab.image_sizes.get(&request.source).copied();
            if !self.tab.image_loads.begin_decode(
                request.handle,
                known_size.is_some(),
                visible_retries.contains(&request.handle),
            ) {
                continue;
            }
            if let Some(result) = self.tab.image_loads.prepare_svg_data(
                request,
                &self.image_store,
                &mut self.tab.image_sizes,
            ) {
                match result {
                    Ok(evicted) => {
                        self.handle_decoded_image_evictions(evicted);
                        self.tab.decoded_images_pending_layout |=
                            known_size != self.tab.image_sizes.get(&request.source).copied();
                    }
                    Err(error) => {
                        self.tab.decoded_images_pending_layout = true;
                        if std::env::var_os("TRUST_DESKTOP_TRACE").is_some() {
                            eprintln!("desktop: inline SVG failed: {error}");
                        }
                    }
                }
                continue;
            }
            self.tab.image_loads.enqueue(request.clone());
        }
        self.pump_image_loads(generation, image_epoch, page);
        if self.tab.decoded_images_pending_layout {
            self.flush_images_when_settled(generation, image_epoch);
        }
    }

    fn sync_image_document(&mut self, generation: u64, page: &url::Url) {
        if !self.tab.image_loads.reset(generation, page) {
            return;
        }
        // Decoded pixels belong to one foreground document. Compressed HTTP
        // cache entries remain reusable, but retaining the previous page's
        // full decoded gallery would pin its high-water after navigation.
        self.image_store.clear();
        self.tab.image_sizes.clear();
        self.custom_cursors.clear();
        self.cursor_hotspots.clear();
        self.tab.image_sizes_sent = 0;
        self.tab.animation_sources.clear();
        self.tab.active_animations.clear();
        self.tab.image_schedule_key = None;
        self.animations
            .reset(generation, self.tab.image_loads.epoch());
        for (_, task) in self.tab.image_tasks.drain() {
            task.abort();
        }
        self.tab.image_flush_scheduled = false;
        self.tab.decoded_images_pending_layout = false;
    }

    fn current_page_blobs(&self) -> Option<trust::js::BlobMap> {
        self.tab
            .browser
            .current_page()
            .and_then(|page| match &page.document {
                FetchedDocument::Http(response) => response.blobs.clone(),
                _ => None,
            })
    }

    /// Stop all unfinished work owned by the displayed document while keeping
    /// its completed layout and decoded pixels available as a frozen snapshot.
    /// HTML §7.5.11's abort-a-document algorithm cancels document fetches and
    /// discards their queued tasks; the epoch makes already-queued native
    /// completion events equally inert.
    fn retire_page_loading(&mut self) {
        self.scoped_ime_cursor = None;
        if let Some(cache) = &mut self.tab.page_layout {
            cache.frozen = true;
        }
        if !self.tab.image_loads.retire() {
            return;
        }
        for (_, task) in self.tab.image_tasks.drain() {
            task.abort();
        }
        self.tab.image_flush_scheduled = false;
        self.tab.decoded_images_pending_layout = false;
        self.tab.animation_sources.clear();
        self.tab.active_animations.clear();
        self.tab.image_schedule_key = None;
        self.animations.reset(
            self.tab.browser.document_generation(),
            self.tab.image_loads.epoch(),
        );
    }

    fn pump_image_loads(&mut self, generation: u64, image_epoch: u64, page: &url::Url) {
        let slots = IMAGE_FETCH_CONCURRENCY.saturating_sub(self.tab.image_tasks.len());
        let blobs = self.current_page_blobs();
        // HTML #updating-the-image-data: the live document requests its own
        // images; present those responses instead of fetching again.
        let images = self
            .tab
            .browser
            .current_page()
            .and_then(|page| match &page.document {
                FetchedDocument::Http(response) => response.images.clone(),
                _ => None,
            });
        // Fetch #main-fetch step 7: the Document's policy container's policy.
        let referrer_policy =
            self.tab
                .browser
                .current_page()
                .map_or_else(Default::default, |page| match &page.document {
                    FetchedDocument::Http(response) => {
                        trust::http::response_referrer_policy(response)
                    }
                    _ => Default::default(),
                });
        // The native look-ahead can lead HTML's lazy observer. Waiting
        // for those resumption steps inside the fetch pool can occupy all
        // eight slots indefinitely, even with ready responses behind them.
        let mut resumed = None;
        let ready = self.tab.image_loads.take_ready(slots, |request| {
            if let Some(wake) = images
                .as_ref()
                .and_then(|images| images.deferred_presentation(&request.source))
            {
                resumed.get_or_insert(wake);
                true
            } else {
                false
            }
        });
        if self.tab.image_loads.lazy_wake.is_none()
            && let Some(wake) = resumed
        {
            let tab = self.tab.id;
            let proxy = self.event_proxy.clone();
            self.tab.image_loads.lazy_wake = Some(self.runtime.spawn(async move {
                wake.await;
                let _ = proxy.send_to_tab(
                    tab,
                    DesktopEvent::LazyImagesResumed {
                        generation,
                        image_epoch,
                    },
                );
            }));
        }
        for request in ready {
            let proxy = self.event_proxy.clone();
            let tab = self.tab.id;
            let page = page.clone();
            let source = request.source.clone();
            let handle = request.handle;
            let blobs = blobs.clone();
            let images = images.clone();
            let restricted = self
                .tab
                .browser
                .current_page()
                .and_then(|page| page.rendered_page())
                .is_some_and(|page| page.cookie_restricted_images.contains(&source));
            let task = self.runtime.spawn(async move {
                let result = match trust::http::fetch_presentation_image(
                    &page,
                    &source,
                    blobs.as_ref(),
                    images.as_deref(),
                    restricted,
                    referrer_policy,
                )
                .await
                {
                    Ok(bytes) => {
                        let decode_source = source.clone();
                        tokio::task::spawn_blocking(move || {
                            trust::img::decode_graphical_image_for_source(&decode_source, bytes)
                        })
                        .await
                        .map_err(|error| format!("image decode task failed: {error}"))
                        .and_then(|result| result)
                    }
                    Err(error) => Err(error),
                };
                let _ = proxy.send_to_tab(
                    tab,
                    DesktopEvent::ImageLoaded {
                        generation,
                        image_epoch,
                        handle,
                        source,
                        result,
                    },
                );
            });
            self.tab.image_tasks.insert(handle, task);
        }
    }

    fn schedule_image_flush(&mut self, generation: u64, image_epoch: u64) {
        if self.tab.image_flush_scheduled {
            return;
        }
        self.tab.image_flush_scheduled = true;
        let tab = self.tab.id;
        let proxy = self.event_proxy.clone();
        self.runtime.spawn(async move {
            tokio::time::sleep(IMAGE_PROGRESS_RELAYOUT_DELAY).await;
            let _ = proxy.send_to_tab(
                tab,
                DesktopEvent::ImagesReady {
                    generation,
                    image_epoch,
                },
            );
        });
    }

    fn flush_images_when_settled(&mut self, generation: u64, image_epoch: u64) {
        if self.tab.image_loads.pending.is_empty() {
            // Do not make a fast gallery wait for the progressive-load timer.
            // A previously armed timer is harmless: after this event drains the
            // dirty flag, the delayed event becomes a no-op.
            let _ = self.event_proxy.send_to_tab(
                self.tab.id,
                DesktopEvent::ImagesReady {
                    generation,
                    image_epoch,
                },
            );
        } else {
            self.schedule_image_flush(generation, image_epoch);
        }
    }

    fn request_redraw(&mut self) {
        self.redraw_pending = true;
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Whether a video this window last presented has shown a frame since:
    /// players wake every window, and only those showing the video redraw.
    fn shows_new_video_frame(&self) -> bool {
        !self.new_video_frames().is_empty()
    }

    /// The visible videos whose players have shown a frame since this window
    /// last presented them, with their frames' serials.
    fn new_video_frames(&self) -> HashMap<ImageHandle, Option<u64>> {
        self.presented_image_revisions
            .iter()
            .filter(|(handle, _)| handle.video_surface().is_some())
            .map(|(&handle, &presented)| {
                (handle, presented, trust::render::video_frame_serial(handle))
            })
            .filter(|(_, presented, current)| presented != current)
            .map(|(handle, _, current)| (handle, current))
            .collect()
    }

    fn set_active_animations(&mut self, handles: HashSet<ImageHandle>) {
        if self.tab.active_animations == handles {
            return;
        }
        self.tab.active_animations = handles.clone();
        self.animations.set_active(
            self.tab.browser.document_generation(),
            self.tab.image_loads.epoch(),
            handles,
        );
    }

    fn handle_decoded_image_evictions(&mut self, evicted: Vec<ImageHandle>) {
        if evicted.is_empty() {
            return;
        }
        self.tab.image_schedule_key = None;
        for handle in evicted {
            if self.tab.animation_sources.remove(handle).is_some() {
                self.animations.unregister(handle);
            }
            self.tab.image_loads.retry_evicted(handle);
            self.tab.active_animations.remove(&handle);
        }
    }

    fn chrome_loading(&self, snapshot: &trust::core::BrowserSnapshot) -> bool {
        snapshot.loading
            || !self.tab.image_loads.pending.is_empty()
            || !self.tab.image_tasks.is_empty()
            || self.tab.image_flush_scheduled
            || self.downloads_in_flight > 0
    }

    fn schedule_chrome_tick(&mut self, delay: Duration) {
        self.chrome_tick.schedule(Instant::now() + delay);
    }

    fn service_chrome_tick(&mut self) {
        if !self.chrome_tick.take_due(Instant::now()) {
            return;
        }
        let snapshot = self.tab.browser.snapshot();
        let css_wake = self.css_animation_wake();
        if self.chrome_loading(&snapshot)
            || self.tab.heart_glide.is_some()
            || css_wake.is_some_and(|wake| wake <= CSS_ANIMATION_FRAME_DELAY)
            || (self.window_focused
                && self
                    .tab
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| terminal.view.animation_delay().is_some()))
        {
            self.request_redraw();
        } else if let Some(wake) = css_wake {
            self.schedule_chrome_tick(wake);
        }
    }

    /// When the page's CSS animations next change what it paints: zero while
    /// one is in play, the remaining delay of one that has yet to start, and
    /// `None` once every animation is paused or finished. Composition then
    /// stops sampling the timeline instead of presenting identical frames.
    fn css_animation_wake(&mut self) -> Option<Duration> {
        if !self.window_focused || self.tab.page_layout.is_none() {
            return None;
        }
        let elapsed = self.css_animation_elapsed();
        let wake = self
            .tab
            .page_layout
            .as_ref()?
            .layout
            .paint
            .css_animation_wake(elapsed)?;
        Duration::try_from_secs_f32(wake.clamp(0.0, 86_400.0)).ok()
    }

    fn css_animation_elapsed(&mut self) -> f32 {
        // Web Animations #document-timelines: focus affects frame scheduling,
        // not the document's monotonically increasing timeline. A redraw on
        // blur must not rewind filled animations to their first keyframe.
        let generation = self.tab.browser.document_generation();
        if self.tab.css_animation_generation != generation {
            self.tab.css_animation_generation = generation;
            self.tab.css_animation_started = Instant::now();
        }
        // A page actor's paint carries the document timeline its animation
        // start times are measured on; a script-free document's timeline
        // starts when this frontend first presents it.
        self.tab
            .page_layout
            .as_ref()
            .and_then(|page| page.layout.paint.timeline_seconds())
            .unwrap_or_else(|| self.tab.css_animation_started.elapsed().as_secs_f32())
    }

    fn cancel_heart_glide(&mut self) {
        self.tab.heart_glide = None;
    }

    fn heart_visual(
        &mut self,
        scene: &Scene,
        snapshot: &trust::core::BrowserSnapshot,
    ) -> HeartVisual {
        let now = Instant::now();
        let loading = self.chrome_loading(snapshot);
        match (loading, self.tab.loading_started) {
            (true, None) => self.tab.loading_started = Some(now),
            (false, Some(_)) => self.tab.loading_started = None,
            _ => {}
        }
        let energy = self
            .tab
            .loading_started
            .map_or(0.0, |started| heartbeat_energy(now.duration_since(started)));
        let actual_vertical = scene
            .vertical_heart_fraction(self.tab.browser.interaction().scroll.y)
            .or_else(|| (scene.page_size.height > 0.0 || loading).then_some(0.0));
        let actual_horizontal = scrollbar_fraction(
            self.tab.browser.interaction().scroll.x,
            scene.page_size.width,
            scene.content_viewport.width,
        );
        let generation = self.tab.browser.document_generation();
        if self.tab.last_document_generation == 0 {
            self.tab.last_document_generation = generation;
        } else if generation != self.tab.last_document_generation {
            let from = self
                .tab
                .last_vertical_heart_fraction
                .or(actual_vertical)
                .unwrap_or(0.0);
            let to = actual_vertical.unwrap_or(0.0);
            self.tab.heart_glide = ((from - to).abs() > 0.001).then_some(HeartGlide {
                from,
                to,
                started: now,
            });
            self.tab.last_document_generation = generation;
        }
        if let Some(glide) = &mut self.tab.heart_glide {
            // Fragment navigation and history restoration can establish their
            // authoritative offset just after document commit. The decoration
            // follows that actual offset; it never delays or rewrites it.
            glide.to = actual_vertical.unwrap_or(0.0);
        }
        let vertical_fraction = match self.tab.heart_glide {
            Some(glide) => {
                let (position, finished) =
                    heart_glide_position(glide.from, glide.to, now.duration_since(glide.started));
                if finished {
                    self.tab.heart_glide = None;
                    actual_vertical
                } else {
                    Some(position)
                }
            }
            None => actual_vertical,
        };
        self.tab.last_vertical_heart_fraction = vertical_fraction;
        HeartVisual {
            vertical_visible: scene.page_size.height > 0.0 || loading,
            vertical_fraction,
            horizontal_fraction: actual_horizontal,
            energy,
            vertical_engaged: self.tab.heart_hover == Some(ScrollbarAxis::Vertical),
            horizontal_engaged: self.tab.heart_hover == Some(ScrollbarAxis::Horizontal),
            dragging: self.tab.heart_drag.map(|drag| drag.axis),
        }
    }

    fn dispatch(&mut self, action: UserAction) {
        if matches!(action, UserAction::Back)
            && self.tab.bookmark_terminal.is_some()
            && self.tab.browser.snapshot().address == "about:bookmarks"
        {
            self.tab.terminal = self.tab.bookmark_terminal.take();
            let address = self.tab.terminal.as_ref().unwrap().address.clone();
            self.tab.browser.open_external_session(address);
            self.tab.protocol_page = None;
            self.set_focus(FocusTarget::Page);
            self.request_redraw();
            return;
        }

        let leaves_terminal = matches!(
            &action,
            UserAction::Back
                | UserAction::Forward
                | UserAction::Navigate(_)
                | UserAction::Activate(
                    Link::Gopher(_)
                        | Link::Gemini(_)
                        | Link::Http(_)
                        | Link::OneShot(_)
                        | Link::Dict(_)
                )
        );
        let leaves_keyboard_target = matches!(
            &action,
            UserAction::Back
                | UserAction::Forward
                | UserAction::Reload
                | UserAction::Navigate(_)
                | UserAction::Activate(_)
        );
        if leaves_terminal && let Some(session) = self.tab.terminal.take() {
            let _ = session
                .handle
                .commands
                .try_send(trust::telnet::Command::Close);
        }
        if leaves_keyboard_target {
            self.cancel_touches();
            self.cancel_range_drag();
            self.tab.keyboard_target = None;
            self.tab.pending_page_keys.clear();
            self.tab.queued_form_input.clear();
        }
        let outcome = self.tab.browser.handle_action(action);
        self.sync_pointer_lock();
        self.sync_page_fullscreen();
        self.sync_close_requests();
        self.sync_clipboard_writes();
        self.sync_file_pickers();
        self.launch_external_media_requests();
        if outcome.loading_retired {
            self.retire_page_loading();
        }
        // A download navigation retires the old page actor before its response
        // is classified. If the user activates another page link while the
        // prompt is visible, that navigation clears the offer synchronously;
        // do not leave the desktop stuck in the download-only focus/viewport.
        if self.tab.focus == FocusTarget::Download && self.tab.browser.download_offer().is_none() {
            self.set_focus(FocusTarget::Page);
        }
        if outcome.invalidated {
            self.request_redraw();
        }
    }

    fn launch_external_media_requests(&mut self) {
        while let Some((url, referrer)) = self.tab.browser.take_external_media() {
            match trust::media::launch_mpv(url.as_str(), referrer.as_ref()) {
                Ok(()) => self.tab.browser.set_status(format!("▶ mpv {url}")),
                Err(error) => self.tab.browser.set_status(error),
            }
        }
    }

    /// The user agent's "stop loading" (HTML #nav-stop): the controller
    /// cancels the navigation and the document's fetches; the frontend stops
    /// its own image loads. A live page and its scripts keep running, so its
    /// layout stays live; without one, the stopped document is frozen.
    fn stop_current_page(&mut self) {
        let was_loading = self.chrome_loading(&self.tab.browser.snapshot());
        let live = self.tab.browser.page_is_live();
        self.dispatch(UserAction::Stop);
        if live && self.tab.browser.page_is_live() {
            self.stop_frontend_image_loads();
        } else {
            // Image fetch/decode is frontend-owned, while the document fetch
            // is controller-owned; both halves share one abort boundary.
            self.retire_page_loading();
        }
        if was_loading && !self.tab.browser.snapshot().status.starts_with("Stopped") {
            self.tab
                .browser
                .set_status("Stopped loading page resources.");
        }
        self.request_redraw();
    }

    /// The `kill` command: drop the live page and stop its scripts, retiring
    /// every load of the document (what Escape did before close requests).
    fn kill_current_page(&mut self) {
        self.dispatch(UserAction::Kill);
        self.retire_page_loading();
        self.request_redraw();
    }

    /// Stop the frontend's image loads for a document that stays live: the
    /// requests in flight become broken, later requests may start.
    fn stop_frontend_image_loads(&mut self) {
        if self.tab.image_loads.stop_pending() {
            for (_, task) in self.tab.image_tasks.drain() {
                task.abort();
            }
            self.tab.image_flush_scheduled = false;
        }
    }

    /// HTML #close-requests "alternative processing" happened in the
    /// controller (it stopped loading); stop the frontend's half as well.
    fn sync_close_requests(&mut self) {
        while let Some(consumed) = self.tab.browser.take_close_request_result() {
            if !consumed {
                self.stop_frontend_image_loads();
                self.request_redraw();
            }
        }
    }

    /// Fullscreen API: present the live page's top-level viewport fullscreen
    /// as a borderless fullscreen window, and restore it on exit.
    fn sync_page_fullscreen(&mut self) {
        while let Some(change) = self.tab.browser.take_fullscreen_change() {
            match change {
                FullscreenChange::Enter(request) => {
                    let Some(window) = &self.window else {
                        self.tab
                            .browser
                            .handle_action(UserAction::FullscreenResult { request, ok: false });
                        continue;
                    };
                    self.page_fullscreen = true;
                    if window.fullscreen().is_some() {
                        self.tab
                            .browser
                            .handle_action(UserAction::FullscreenResult { request, ok: true });
                        continue;
                    }
                    window.set_fullscreen(Some(Fullscreen::Borderless(None)));
                    self.fullscreen_reply = Some((request, std::time::Instant::now()));
                }
                FullscreenChange::Exit(reply) => {
                    if let Some((request, _)) = self.fullscreen_reply.take() {
                        self.tab
                            .browser
                            .handle_action(UserAction::FullscreenResult { request, ok: true });
                    }
                    let restored = std::mem::take(&mut self.page_fullscreen)
                        && self.window.as_ref().is_some_and(|window| {
                            let fullscreen = window.fullscreen().is_some();
                            window.set_fullscreen(None);
                            fullscreen
                        });
                    if let Some(request) = reply {
                        if restored {
                            // Answered once the restored size reached the page.
                            self.fullscreen_reply = Some((request, std::time::Instant::now()));
                        } else {
                            self.tab
                                .browser
                                .handle_action(UserAction::FullscreenResult { request, ok: true });
                        }
                    }
                }
            }
            self.request_redraw();
        }
    }

    /// Answer a pending fullscreen request: after the resize reached the page,
    /// or once the deadline passed without one.
    fn answer_fullscreen_request(&mut self, resized: bool) {
        let Some((request, since)) = self.fullscreen_reply else {
            return;
        };
        if !resized && since.elapsed() < FULLSCREEN_REPLY_DEADLINE {
            return;
        }
        self.fullscreen_reply = None;
        // An enter succeeded when the window is fullscreen; an exit always.
        let ok = !self.page_fullscreen
            || self
                .window
                .as_ref()
                .is_some_and(|window| window.fullscreen().is_some());
        if !ok {
            self.page_fullscreen = false;
        }
        self.tab
            .browser
            .handle_action(UserAction::FullscreenResult { request, ok });
    }

    /// Apply the user-agent default for a live-page key after its cancelable
    /// keydown/keypress sequence has completed in the resident actor. HTML
    /// Editing APIs leave editing-host insertion to the user agent;
    /// HTML §4.10.22.2 defines Enter submission for single-line text controls.
    fn apply_page_key_defaults(&mut self) {
        while let Some((prevented, state)) = self.tab.browser.take_page_key_result() {
            // A keyboard handler can change which controls precede a form
            // editor. Refresh the layout while the key is still in the queue
            // so both it and the focused editor follow the same DOM node.
            if self.tab.pending_page_keys.front().is_some_and(|key| {
                !key.actor_default
                    && key.clipboard.is_none()
                    && key.input.state == KeyState::Pressed
                    && key.form.is_some_and(|(form, field)| {
                        self.tab.focus == (FocusTarget::Form { form, field })
                    })
            }) {
                self.ensure_page_layout(self.browser_viewport());
            }
            let Some(pending) = self.tab.pending_page_keys.pop_front() else {
                continue;
            };
            if let Some(action) = pending.clipboard {
                if !prevented && self.live_page_has_clipboard_focus() {
                    match action {
                        ClipboardDefault::Copy => self.copy(false),
                        ClipboardDefault::Paste => self.paste(),
                    }
                }
                continue;
            }
            if std::env::var_os("TRUST_DESKTOP_TRACE").is_some() {
                eprintln!(
                    "desktop: key default key={:?} state={:?} prevented={prevented} form={:?} focus={:?}",
                    pending.input.key, pending.input.state, pending.form, self.tab.focus
                );
            }
            let Some((form, field)) = pending.form else {
                if !prevented
                    && self.tab.focus == FocusTarget::Page
                    && pending.input.state == KeyState::Pressed
                    && !self.handle_http_scroll_key(&pending.input)
                    && pending.input.key == Key::Enter
                    && let Some(target) = self.tab.keyboard_target.clone()
                {
                    self.activate_page_hit(target);
                }
                continue;
            };
            if self.tab.focus == (FocusTarget::Form { form, field }) {
                if !pending.actor_default && pending.input.state == KeyState::Pressed {
                    // A native glyph default accepts the keyboard handlers'
                    // canonical selection before replaying later feedback.
                    self.sync_focused_form();
                }
                if let Some(state) = state
                    && let Some(editor) = &mut self.tab.form_editor
                {
                    reconcile_text_preview(
                        editor,
                        &state,
                        self.tab
                            .pending_page_keys
                            .iter()
                            .chain(self.tab.queued_form_input.iter().filter_map(FormInput::key))
                            .filter(|_| prevented || pending.input.state == KeyState::Released),
                        (form, field),
                    );
                    self.request_redraw();
                }
            }
            if prevented
                || self.tab.focus != (FocusTarget::Form { form, field })
                || pending.input.state != KeyState::Pressed
            {
                continue;
            }
            let kind = self
                .tab
                .page_layout
                .as_ref()
                .and_then(|page| page.document.forms.get(form))
                .and_then(|form| form.fields.get(field))
                .map(|field| field.kind.clone());
            match kind {
                Some(FieldKind::Select(_)) => {
                    self.select_key_default(form, field, &pending.input);
                }
                Some(
                    FieldKind::Range(_)
                    | FieldKind::Textarea
                    | FieldKind::Text
                    | FieldKind::Password
                    | FieldKind::Number,
                ) if pending.input.key == Key::Tab
                    && !pending.input.modifiers.control
                    && !pending.input.modifiers.meta =>
                {
                    self.focus_next(pending.input.modifiers.shift);
                }
                Some(FieldKind::Number)
                    if matches!(pending.input.key, Key::ArrowUp | Key::ArrowDown) =>
                {
                    self.step_number_control(
                        form,
                        field,
                        if pending.input.key == Key::ArrowUp {
                            1
                        } else {
                            -1
                        },
                    );
                }
                Some(FieldKind::Text | FieldKind::Number | FieldKind::Password)
                    if pending.input.key == Key::Enter =>
                {
                    self.finish_text_edit();
                    self.submit_form_default(form);
                }
                _ => {
                    if let Some(editor) = &mut self.tab.form_editor {
                        apply_editor_key(editor, &pending.input, pending.text.as_deref());
                        self.finish_text_edit_as(
                            match pending.input.key {
                                Key::Backspace => Some("deleteContentBackward"),
                                Key::Delete => Some("deleteContentForward"),
                                Key::Enter => Some("insertLineBreak"),
                                _ => None,
                            },
                            pending.input.composing,
                        );
                        self.request_redraw();
                    }
                }
            }
            if self.tab.focus == (FocusTarget::Form { form, field })
                && let Some(editor) = &mut self.tab.form_editor
            {
                replay_text_feedback(
                    editor,
                    self.tab
                        .pending_page_keys
                        .iter()
                        .chain(self.tab.queued_form_input.iter().filter_map(FormInput::key)),
                    (form, field),
                );
            }
        }
        self.dispatch_next_form_input();
    }

    /// Activate a form's HTML default button for an un-canceled Enter on a
    /// single-line live text control. A live submit button is clicked so its
    /// page handlers and `SubmitEvent.submitter` observe the standard default
    /// action; static forms retain the existing native submission path.
    fn submit_form_default(&mut self, form_index: usize) {
        let Some(form) = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form_index))
            .cloned()
        else {
            return;
        };
        let submitter = form
            .fields
            .iter()
            .position(|field| field.kind == FieldKind::Submit);
        if let Some(field) = submitter
            .and_then(|index| form.fields.get(index))
            .and_then(|field| field.live_node)
        {
            self.dispatch(UserAction::Activate(Link::JsClick {
                node: field,
                href: String::new(),
            }));
        } else {
            self.dispatch(UserAction::SubmitForm { form, submitter });
        }
        self.set_focus(FocusTarget::Page);
    }

    /// Drain the shared controller and then release any native key defaults
    /// that the resident actor returned. A navigation retires the old key
    /// queue along with the old page.
    fn process_browser_events(&mut self) -> trust::core::ActionOutcome {
        let outcome = self.tab.browser.process_async_events();
        self.sync_drag_feedback();
        self.sync_context_menu_requests();
        self.sync_actor_focus();
        self.sync_pointer_lock();
        self.sync_page_fullscreen();
        self.sync_close_requests();
        self.sync_clipboard_writes();
        self.sync_file_pickers();
        self.launch_external_media_requests();
        if self.tab.browser.download_offer().is_some()
            && !matches!(self.tab.focus, FocusTarget::Command | FocusTarget::Download)
        {
            self.tab.file_action_selected = 0;
            self.set_focus(FocusTarget::Download);
        }
        if outcome.loading_retired {
            let had_pending_key = !self.tab.pending_page_keys.is_empty();
            self.tab.pending_page_keys.clear();
            self.tab.queued_form_input.clear();
            if had_pending_key {
                self.set_focus(FocusTarget::Page);
            }
            self.retire_page_loading();
        }
        if self.tab.focus == FocusTarget::Download && self.tab.browser.download_offer().is_none() {
            self.set_focus(FocusTarget::Page);
        }
        if let Some(prompt) = self.tab.browser.prompt()
            && !self.tab.gemini_input
        {
            let initial = prompt.initial.clone();
            self.tab.gopher_query = None;
            self.tab.gemini_input = true;
            self.tab.command.set_text(&initial);
            self.set_focus(FocusTarget::Command);
        } else if self.tab.browser.prompt().is_none() && self.tab.gemini_input {
            self.tab.gemini_input = false;
            self.tab.command.set_text("");
            self.set_focus(FocusTarget::Page);
        }
        self.apply_page_key_defaults();
        // Last: a tab the page opens in front becomes the shown tab, and a
        // page's question about leaving it may show another tab.
        let shown = self.tab.id;
        self.open_requested_traversables(shown);
        self.collect_unload_requests(shown);
        self.service_traversable_requests(shown);
        outcome
    }

    fn sync_actor_focus(&mut self) {
        let Some(node) = self.tab.browser.take_page_focus() else {
            return;
        };
        if !self.tab.browser.page_is_live()
            || self.tab.terminal.is_some()
            || matches!(
                self.tab.focus,
                FocusTarget::Command | FocusTarget::Find | FocusTarget::Download
            )
        {
            return;
        }
        self.ensure_page_layout(self.browser_viewport());
        let target = node.and_then(|node| {
            self.tab
                .page_layout
                .as_ref()
                .and_then(|page| page.document.controls.get(&node).copied())
        });
        if let Some((form, field)) = target {
            // HTML focus updates are actor decisions, not a request to commit
            // the old native draft or send a new focusing command back.
            self.present_form_focus(form, field);
        } else if matches!(self.tab.focus, FocusTarget::Form { .. }) {
            self.tab.form_editor = None;
            self.set_focus(FocusTarget::Page);
        }
    }

    fn navigate(&mut self, address: String) {
        // Navigations the window runs itself leave a live page only once it
        // allowed that (HTML #checking-if-unloading-is-canceled); the
        // controller's own navigations ask it themselves.
        let runs_itself = parse_telnet_target(&address).is_some()
            || address.eq_ignore_ascii_case("about:gemini")
            || address.eq_ignore_ascii_case("about:bookmarks")
            || trust::gopher::GopherUrl::parse(&address)
                .is_some_and(|url| url.needs_query() || url.item_type == '8' || url.is_download());
        if runs_itself && !self.may_leave_now(&address) {
            return;
        }
        self.navigate_now(address);
    }

    fn navigate_now(&mut self, address: String) {
        if let Some(url) = trust::gopher::GopherUrl::parse(&address)
            && (url.needs_query() || url.item_type == '8' || url.is_download())
        {
            self.activate_link(Link::Gopher(url));
            return;
        }
        if address.eq_ignore_ascii_case("about:gemini") {
            self.open_internal_page("about:gemini", trust::gemini::HELP.as_bytes().to_vec());
            return;
        }
        if address.eq_ignore_ascii_case("about:bookmarks") {
            self.bookmark_command("bookmarks");
            return;
        }
        if let Some((host, port, tls)) = parse_telnet_target(&address) {
            self.start_terminal(host, port, tls, address);
        } else {
            if let Some(session) = self.tab.terminal.take() {
                let _ = session
                    .handle
                    .commands
                    .try_send(trust::telnet::Command::Close);
            }
            self.dispatch(UserAction::Navigate(address));
        }
    }

    fn start_terminal(&mut self, host: String, port: u16, tls: bool, address: String) {
        if let Some(session) = self.tab.bookmark_terminal.take() {
            let _ = session
                .handle
                .commands
                .try_send(trust::telnet::Command::Close);
        }
        if let Some(session) = self.tab.terminal.take() {
            let _ = session
                .handle
                .commands
                .try_send(trust::telnet::Command::Close);
        }
        static NEXT_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT_SESSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut view = trust::terminal_view::TerminalView::new(24, 80);
        let (cols, rows) = view.size_for_viewport(self.browser_viewport());
        view.resize(cols, rows);
        let _runtime = self.runtime.enter();
        let (handle, mut events) =
            trust::telnet::connect(host, port, (cols, rows), tls, view.terminal.encoding);
        drop(_runtime);
        let proxy = self.event_proxy.clone();
        let tab = self.tab.id;
        let forwarder = self
            .runtime
            .spawn(async move {
                while let Some(event) = events.recv().await {
                    let mut batch = vec![event];
                    let mut bytes = 0;
                    while batch.len() < 32 && bytes < 32 * 1024 {
                        let Ok(event) = events.try_recv() else {
                            break;
                        };
                        if let trust::telnet::Event::Data(data) = &event {
                            bytes += data.len();
                        }
                        batch.push(event);
                    }
                    let (acknowledged, done) = tokio::sync::oneshot::channel();
                    if !proxy.send_to_tab(
                        tab,
                        DesktopEvent::Telnet {
                            session: id,
                            events: batch,
                            acknowledged,
                        },
                    ) {
                        break;
                    }
                    // At most one batch enters winit's unbounded user-event queue.
                    if done.await.is_err() {
                        break;
                    }
                }
            })
            .abort_handle();
        self.tab.browser.open_external_session(address.clone());
        self.retire_page_loading();
        self.image_store.clear();
        self.tab.image_sizes.clear();
        self.tab.image_sizes_sent = 0;
        self.tab.page_layout = None;
        self.tab.protocol_page = None;
        self.tab.session_history.detach();
        self.tab.terminal = Some(TerminalSession {
            id,
            forwarder,
            address,
            view,
            handle,
            cols,
            rows,
            connected: false,
            line_editor: TextEditor::new("", &terminal_text_style(), 700.0, false),
            line_input: Default::default(),
            mouse_button: None,
            last_mouse_cell: None,
            wheel_remainder: 0.0,
        });
        self.set_focus(FocusTarget::Page);
    }

    fn update_metrics(&mut self, scale_factor: Option<f64>) {
        self.scoped_ime_cursor = None;
        let Some(window) = &self.window else { return };
        let size = window.inner_size();
        let scale = ScaleFactor::new(scale_factor.unwrap_or_else(|| window.scale_factor()));
        self.metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(size.width, size.height), scale);
        self.dispatch(UserAction::DevicePixelRatio(
            self.metrics.scale_factor.get() as f32,
        ));
        self.dispatch(UserAction::Resize(self.browser_viewport()));
        self.update_screen_position();
        self.present_background_tabs();
    }

    fn update_screen_position(&mut self) {
        let position = self
            .window
            .as_ref()
            .and_then(|window| {
                // Winit exposes physical client-area coordinates on platforms
                // that permit them. Wayland deliberately does not; CSSOM View
                // specifies zero when there is no exposed client-window origin.
                window.inner_position().ok().map(|position| {
                    let logical = position.to_logical::<f64>(window.scale_factor());
                    (logical.x.round() as i32, logical.y.round() as i32)
                })
            })
            .unwrap_or((0, 0));
        self.screen_origin = position;
        self.dispatch(UserAction::ScreenPosition(position.0, position.1));
    }

    fn pointer_metadata(&self) -> trust::js::PointerMetadata {
        self.pointer_metadata_at(self.pointer)
    }

    fn pointer_metadata_at(&self, point: CssPoint) -> trust::js::PointerMetadata {
        // CursorMoved and the cached client-window origin are already in CSS
        // pixels. Keep chrome in screen coordinates, but not page client ones.
        trust::js::PointerMetadata {
            screen: Some((
                f64::from(self.screen_origin.0) + f64::from(point.x),
                f64::from(self.screen_origin.1) + f64::from(point.y),
            )),
            modifiers: translate_modifiers(self.modifiers),
            ..Default::default()
        }
    }

    fn browser_viewport(&self) -> CssSize {
        self.viewport_for(self.tab.focus)
    }

    fn editor_visual(editor: &mut TextEditor, password: bool) -> EditorVisual {
        let (selection, caret, _) = editor.geometry();
        EditorVisual {
            text: if password {
                "•".repeat(editor.text().chars().count())
            } else {
                editor.raw_text().to_string()
            },
            selection: selection
                .into_iter()
                .map(|rect| CssRect::new(rect.x, rect.y, rect.width, rect.height))
                .collect(),
            caret: caret.map(|rect| CssRect::new(rect.x, rect.y, rect.width, rect.height)),
        }
    }

    fn chrome_model(&mut self, snapshot: &trust::core::BrowserSnapshot) -> ChromeModel {
        if self.tab.focus == FocusTarget::Command {
            self.tab
                .command
                .set_width(CommandPanelGeometry::new(self.metrics.css).editor.width);
        }
        self.tab
            .find
            .set_width((self.metrics.css.width - 160.0).max(1.0));
        let find = (self.tab.focus == FocusTarget::Find)
            .then(|| Self::editor_visual(&mut self.tab.find, false));
        let command = (self.tab.focus == FocusTarget::Command).then(|| {
            Self::editor_visual(
                &mut self.tab.command,
                self.tab.browser.prompt().is_some_and(|p| p.sensitive),
            )
        });
        let download = (self.tab.focus == FocusTarget::Download)
            .then(|| {
                self.tab
                    .browser
                    .download_offer()
                    .map(|offer| DownloadVisual {
                        summary: offer.summary(),
                        origin: offer.url[..url::Position::BeforePath].to_string(),
                        selected: self.tab.file_action_selected,
                    })
            })
            .flatten();
        ChromeModel {
            command,
            response: (self.tab.focus == FocusTarget::Command)
                .then(|| {
                    self.tab
                        .browser
                        .current_page()
                        .and_then(|page| match &page.document {
                            FetchedDocument::Http(response) => Some(CommandResponse {
                                status: response.status,
                                content_type: response.content_type.clone(),
                                bytes: response.body.len(),
                            }),
                            _ => None,
                        })
                })
                .flatten(),
            download,
            status: self
                .tab
                .browser
                .prompt()
                .filter(|p| p.is_protocol_handler())
                .map_or_else(|| snapshot.status.clone(), trust::prompt::Prompt::label),
            status_label: self.status_label(snapshot),
            link_preview: self.tab.link_preview.clone(),
            terminal_session: self.tab.terminal.is_some(),
            terminal_input_top: None,
            find,
            find_count: (!self.tab.find_matches.is_empty())
                .then_some((self.tab.find_index + 1, self.tab.find_matches.len())),
            heart: HeartVisual::default(),
            page_fullscreen: self.page_fullscreen,
            tab_strip_height: self.strip_height(),
        }
    }

    fn status_label(&self, snapshot: &trust::core::BrowserSnapshot) -> String {
        if let Some(prompt) = self.tab.browser.prompt() {
            return prompt.tag().into();
        }
        if self.tab.terminal.is_some() {
            return if snapshot.loading {
                String::from("LINK:OPENING")
            } else {
                String::from("TELNET")
            };
        }
        match self.tab.browser.current_page().map(|page| &page.document) {
            Some(FetchedDocument::Http(response))
                if trust::gopher::is_scheme(response.url.scheme()) =>
            {
                response.url.scheme().to_ascii_uppercase()
            }
            Some(FetchedDocument::Http(response)) if response.url.scheme() == "file" => {
                format!("FILE:{}", response.status)
            }
            Some(FetchedDocument::Http(response)) => format!("HTTP:{}", response.status),
            Some(FetchedDocument::Gemini(response))
                if matches!(
                    response.view.security,
                    Some(trust::gemini::security::Security::Changed(_))
                ) =>
            {
                String::from("GEMINI:CERT CHANGED")
            }
            Some(FetchedDocument::Gemini(response)) => format!("GEMINI:{}", response.status),
            Some(FetchedDocument::Gopher(_)) => {
                String::from(if snapshot.address.starts_with("gophers:") {
                    "GOPHERS"
                } else {
                    "GOPHER"
                })
            }
            Some(FetchedDocument::OneShot(_)) => String::from("QUERY"),
            Some(FetchedDocument::Finger(_)) => String::from("FINGER"),
            Some(FetchedDocument::Whois(_)) => String::from("WHOIS"),
            Some(FetchedDocument::Rdap(_)) => String::from("RDAP"),
            Some(FetchedDocument::Dict(_)) => String::from("DICT"),
            Some(FetchedDocument::Internal(_)) => String::from("TRUST:LOCAL"),
            None if snapshot.loading => String::from("LINK:OPENING"),
            None => String::from("LINK:DOWN"),
        }
    }

    /// Ensure the retained graphical page matches the actor. `true` means this
    /// draw changed only independently spliceable paint segments and is
    /// therefore eligible for renderer-neutral damage comparison.
    fn ensure_page_layout(&mut self, viewport: CssSize) -> bool {
        let generation = self.tab.browser.document_generation();
        let device_pixel_ratio = self.metrics.scale_factor.get() as f32;
        let navigation_pending = self.tab.browser.snapshot().loading;
        let (revision, rendered_revision) = self
            .tab
            .browser
            .current_page()
            .map_or((0, 0), |page| (page.revision(), page.rendered_revision()));
        let page_is_live = self.tab.browser.page_is_live();

        // A viewport or image-size command can be in flight while the actor's
        // last typed render is still current. Keep those known-good pixels for
        // that brief interval; never rebuild them from response HTML.
        if let Some(cache) = &mut self.tab.page_layout
            && may_reuse_page_layout(
                cache.generation,
                generation,
                cache.rendered_revision,
                rendered_revision,
                cache.viewport,
                viewport,
                cache.device_pixel_ratio,
                device_pixel_ratio,
                page_is_live,
                navigation_pending,
                cache.frozen,
            )
        {
            cache.scroll_offsets.extend(
                self.tab
                    .browser
                    .interaction()
                    .nested_scroll
                    .iter()
                    .map(|(node, offset)| (*node, *offset)),
            );
            // WHATWG HTML §7.4 keeps showing the active document while the
            // replacement is fetched and only changes it when the new history
            // entry becomes active. `begin_fetch` deliberately retires the old
            // actor, so its last complete pixels are the only authoritative
            // presentation during this interval. A viewport change must not
            // rebuild those pixels from the response's pre-script source.
            if navigation_pending || cache.frozen {
                return false;
            }
            cache.revision = revision;
            cache.viewport = viewport;
            cache.device_pixel_ratio = device_pixel_ratio;
            return false;
        }

        let seed = self
            .tab
            .page_layout
            .as_ref()
            .filter(|cache| cache.generation == generation)
            .map(|cache| cache.document.forms.clone());
        let static_inputs_changed = self.tab.page_layout.as_ref().is_some_and(|cache| {
            cache.generation == generation && cache.rendered_revision == u64::MAX
        });
        let typed = self.tab.browser.current_page().and_then(|page| {
            let FetchedDocument::Http(response) = &page.document else {
                return None;
            };
            let mut rendered = page.rendered_page()?.clone();
            // The actor's final typed render still represents the document
            // after it retires. A new revision alone is a new payload, not
            // a request to reparse the static source and lose live styling.
            // CSSOM View #resizing-viewports: real environment changes still
            // need layout against the new viewport or device-pixel density.
            if !page_is_live
                && (static_inputs_changed
                    || page.static_render_invalidated()
                    || rendered.viewport.width != viewport.width
                    || rendered.viewport.height != viewport.height
                    || rendered.device_pixel_ratio != device_pixel_ratio)
            {
                let image_sizes = image_sizes_for_layout(
                    &self.tab.image_sizes,
                    &self.tab.image_loads.failed,
                    &rendered.image_urls,
                );
                rendered = trust::http::render_html_for_environment(
                    response,
                    trust::layout2::Viewport::new(viewport.width, viewport.height),
                    device_pixel_ratio,
                    seed.as_deref(),
                    &image_sizes,
                )?;
            }
            Some((response.url.clone(), rendered))
        });
        let mut scroll_offsets = self
            .tab
            .page_layout
            .as_ref()
            .filter(|cache| cache.generation == generation)
            .map(|cache| cache.scroll_offsets.clone())
            .unwrap_or_default();
        scroll_offsets.extend(
            self.tab
                .browser
                .interaction()
                .nested_scroll
                .iter()
                .map(|(node, offset)| (*node, *offset)),
        );
        self.tab.page_layout = typed.map(|(base, rendered)| {
            self.sync_image_document(generation, &base);
            let requests = rendered
                .eager_image_urls
                .iter()
                .map(|source| trust::render::ImageRequest {
                    handle: ImageHandle::for_source(source),
                    source: source.clone(),
                })
                .collect::<Vec<_>>();
            self.request_page_images(generation, &base, &requests, &HashSet::new());
            let (document, layout) = DesktopPageAdapter::from_rendered(base, rendered);
            PageLayoutCache {
                generation,
                revision,
                rendered_revision,
                viewport,
                device_pixel_ratio,
                frozen: false,
                document,
                layout,
                scroll_offsets,
            }
        });
        if page_is_live && let Some(old) = seed.as_deref() {
            let new = self
                .tab
                .page_layout
                .as_ref()
                .map_or(&[][..], |page| page.document.forms.as_slice());
            // HTML #focus-fixup-rule / UI Events keyboard targets: focus is
            // attached to a DOM node, never to an extraction-vector index.
            // Inserting a tool dialog before the composer must not retarget it.
            let next_focus = if let FocusTarget::Form { form, field } = self.tab.focus {
                remap_form_index(old, new, (form, field)).map_or(
                    FocusTarget::Page,
                    |(form, field)| FocusTarget::Form { form, field },
                )
            } else {
                self.tab.focus
            };
            for pending in self.tab.pending_page_keys.iter_mut().chain(
                self.tab
                    .queued_form_input
                    .iter_mut()
                    .filter_map(FormInput::key_mut),
            ) {
                if let Some(indices) = pending.form {
                    // Keep the FIFO acknowledgement slot if its target was
                    // removed, but prevent its default from reaching a new field.
                    pending.form = Some(
                        remap_form_index(old, new, indices).unwrap_or((usize::MAX, usize::MAX)),
                    );
                }
            }
            if next_focus != self.tab.focus {
                if next_focus == FocusTarget::Page {
                    self.tab.form_editor = None;
                }
                self.set_focus(next_focus);
            }
        }
        if let Some(cache) = &self.tab.page_layout {
            let live = graphical_live_boundaries(&cache.layout);
            self.tab.browser.set_live_layout_boundaries(live.0, live.1);
        }

        if self.tab.page_layout.is_none() {
            let fresh = self.tab.protocol_page.as_ref().is_some_and(|cache| {
                cache.generation == generation
                    && cache.revision == revision
                    && cache.viewport == viewport
            });
            if !fresh {
                let mut anchored_y = None;
                let carried_selection = self
                    .tab
                    .protocol_page
                    .as_ref()
                    .filter(|cache| cache.generation == generation)
                    .and_then(|cache| {
                        cache.selected.and_then(|index| {
                            cache
                                .document
                                .lines
                                .get(index)
                                .map(|line| (index, line.link.clone()))
                        })
                    });
                self.tab.protocol_page = self.tab.browser.current_page().and_then(|page| {
                    let document =
                        trust::render::documents::document_for_viewport(page, viewport.width)?;
                    let mut selected = carried_selection.and_then(|(index, target)| {
                        if document.text_view().is_some() {
                            target.and_then(|target| {
                                document
                                    .lines
                                    .iter()
                                    .position(|line| line.link.as_ref() == Some(&target))
                            })
                        } else {
                            document
                                .lines
                                .get(index)
                                .filter(|line| line.link.is_some())
                                .map(|_| index)
                        }
                    });
                    let mut layout = trust::render::documents::paint_doc_selected(
                        &document,
                        viewport.width,
                        selected,
                    );
                    if let Some(old) = &self.tab.protocol_page
                        && old.generation == generation
                        && (old.document.registration_section().is_some()
                            || old.document.dict.is_some())
                        && old
                            .document
                            .dict
                            .as_ref()
                            .map(|p| (p.section, p.selected, &p.filter))
                            == document
                                .dict
                                .as_ref()
                                .map(|p| (p.section, p.selected, &p.filter))
                        && old.document.registration_section() == document.registration_section()
                        && self.tab.browser.interaction().scroll.y > 0.0
                    {
                        let y = self.tab.browser.interaction().scroll.y;
                        if let Some(row) = old
                            .layout
                            .lines
                            .iter()
                            .position(|line| line.rect.y + line.rect.height > y)
                            && let Some(next) = trust::registration::anchor(
                                &old.document.lines,
                                &document.lines,
                                row,
                            )
                            && let Some(next) = layout.lines.get(next)
                        {
                            anchored_y =
                                Some((next.rect.y + y - old.layout.lines[row].rect.y).max(0.0));
                        }
                    }
                    if selected.is_none() {
                        selected = gopherus_visible_links(&layout.lines, 0.0, viewport.height)
                            .first()
                            .copied();
                        if selected.is_some() {
                            trust::render::documents::select(&mut layout, &document, selected);
                        }
                    }
                    Some(ProtocolPageCache {
                        generation,
                        revision,
                        viewport,
                        document,
                        layout,
                        selected,
                    })
                });
                self.tab.link_preview = self
                    .tab
                    .protocol_page
                    .as_ref()
                    .and_then(|cache| cache.selected.map(|line| (&cache.document, line)))
                    .and_then(|(document, line)| document.lines.get(line))
                    .and_then(|line| line.link.as_ref())
                    .map(ToString::to_string)
                    .unwrap_or_default();
                if let Some(cache) = &self.tab.protocol_page
                    && cache.document.text_view().is_some()
                {
                    let scroll = self.tab.browser.interaction().scroll;
                    let clamped = CssPoint::new(
                        scroll
                            .x
                            .min((cache.layout.paint.width - viewport.width).max(0.0)),
                        anchored_y
                            .unwrap_or(scroll.y)
                            .min((cache.layout.paint.height - viewport.height).max(0.0)),
                    );
                    if clamped != scroll {
                        self.tab
                            .browser
                            .handle_action(UserAction::SetViewportScroll(clamped));
                    }
                }
            }
        } else {
            self.tab.protocol_page = None;
        }
        false
    }

    fn relayout_cached_page(&mut self) {
        // A live layout is actor-owned and arrives asynchronously. Static HTML
        // has no resident engine; invalidate its cache so the next draw runs
        // the shared transient DOM→PixelLayout routine with current form/image
        // inputs. Either way desktop itself never owns a DOM.
        if !self.tab.browser.page_is_live()
            && let Some(cache) = &mut self.tab.page_layout
        {
            cache.rendered_revision = u64::MAX;
        }
    }

    fn initialize_renderer(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        if self.renderer.is_some() {
            return Ok(());
        }
        let window = self
            .window
            .as_ref()
            .cloned()
            .ok_or_else(|| String::from("desktop window is unavailable"))?;
        match self.renderer_preference {
            RendererPreference::Cpu => {
                self.renderer = Some(DesktopRenderer::Cpu(CpuDesktopRenderer::new()));
                self.ensure_software_surface()?;
            }
            RendererPreference::Hybrid | RendererPreference::Auto => {
                // The browser's other windows' device, when it can present
                // here; else a device of this window's own, shared from now.
                let shared = self.shared_gpu.borrow().clone();
                let renderer = shared
                    .and_then(|gpu| {
                        VelloHybridRenderer::new_window_on(&gpu, Arc::clone(&window)).ok()
                    })
                    .map_or_else(
                        || {
                            self.runtime
                                .block_on(VelloHybridRenderer::new_window_with_display(
                                    window,
                                    event_loop.owned_display_handle(),
                                ))
                        },
                        Ok,
                    );
                match renderer {
                    Ok(renderer) => {
                        eprintln!(
                            "trust-desktop: renderer=hybrid adapter={}",
                            renderer.adapter_name()
                        );
                        *self.shared_gpu.borrow_mut() = Some(renderer.device());
                        self.renderer = Some(DesktopRenderer::Hybrid(Box::new(renderer)));
                    }
                    Err(error) if self.renderer_preference == RendererPreference::Auto => {
                        eprintln!("trust-desktop: Hybrid unavailable ({error}); using Vello CPU");
                        self.renderer = Some(DesktopRenderer::Cpu(CpuDesktopRenderer::new()));
                        self.ensure_software_surface()?;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    fn ensure_software_surface(&mut self) -> Result<(), String> {
        if self.surface.is_some() {
            return Ok(());
        }
        let context = self
            .context
            .as_ref()
            .ok_or_else(|| String::from("software display context is unavailable"))?;
        let window = self
            .window
            .as_ref()
            .cloned()
            .ok_or_else(|| String::from("desktop window is unavailable"))?;
        self.surface = Some(Surface::new(context, window).map_err(|error| error.to_string())?);
        Ok(())
    }

    fn present_scene(&mut self, scene: &Scene, damage: Option<CssRect>) -> Result<bool, String> {
        let hybrid_result = match self.renderer.as_mut() {
            Some(DesktopRenderer::Hybrid(renderer)) => Some(renderer.present_damage(scene, damage)),
            Some(DesktopRenderer::Cpu(_)) => None,
            None => return Err(String::from("desktop renderer is not initialized")),
        };
        if let Some(result) = hybrid_result {
            match result {
                Ok(PresentOutcome::Presented) => return Ok(true),
                Ok(PresentOutcome::Skipped) => return Ok(false),
                Err(error) => {
                    // A malformed resource, device loss, or evolving Hybrid
                    // implementation must not tear down the browser. Drop all
                    // GPU-owned state and repaint this same display list using
                    // the independent CPU reference backend.
                    eprintln!("trust-desktop: Hybrid failed ({error}); switching to Vello CPU");
                    self.renderer = Some(DesktopRenderer::Cpu(CpuDesktopRenderer::new()));
                    self.ensure_software_surface()?;
                }
            }
        }

        self.ensure_software_surface()?;
        let (renderer, surface) = (&mut self.renderer, &mut self.surface);
        let Some(DesktopRenderer::Cpu(renderer)) = renderer else {
            return Err(String::from("software fallback renderer is unavailable"));
        };
        let pixels = renderer.render(scene, damage)?;
        let surface = surface
            .as_mut()
            .ok_or_else(|| String::from("desktop software surface is not available"))?;
        let width = NonZeroU32::new(scene.viewport.physical.width)
            .ok_or_else(|| String::from("zero-width desktop surface"))?;
        let height = NonZeroU32::new(scene.viewport.physical.height)
            .ok_or_else(|| String::from("zero-height desktop surface"))?;
        surface
            .resize(width, height)
            .map_err(|error| error.to_string())?;
        let mut buffer = surface.buffer_mut().map_err(|error| error.to_string())?;
        if buffer.len() != pixels.len() {
            return Err(format!(
                "presentation buffer has {} pixels, renderer produced {}",
                buffer.len(),
                pixels.len()
            ));
        }
        buffer.copy_from_slice(pixels);
        // Honor the same Wayland frame-pacing contract as the GPU presenter.
        // Do not arm a callback on an unchanged/skipped frame with no commit.
        if let Some(window) = &self.window {
            window.pre_present_notify();
        }
        buffer
            .present()
            .map(|()| true)
            .map_err(|error| error.to_string())
    }

    fn draw(&mut self) -> Result<(), String> {
        if self.metrics.physical.is_empty() {
            return Ok(());
        }
        let trace = std::env::var_os("TRUST_DESKTOP_TRACE").is_some();
        let frame_started = std::time::Instant::now();
        let snapshot = self.tab.browser.snapshot();
        if self.tab.text_selection.document_generation != self.tab.browser.document_generation() {
            // A new document: the context menu acted on the old one.
            self.context_menu = None;
            self.context_menu_request = None;
            self.refresh_page_bookmark();
        }
        self.sync_page_selection();
        let initial_chrome = self.chrome_model(&snapshot);
        let initial_scene = desktop_chrome(self.metrics, &snapshot, &initial_chrome);
        let page_viewport = CssSize::new(
            initial_scene.content_viewport.width,
            initial_scene.content_viewport.height,
        );
        let layout_patch = if self.tab.terminal.is_none() {
            let eligible = self.ensure_page_layout(page_viewport);
            self.sync_focused_form();
            // A fragment request can arrive before the matching layout exists.
            // Apply it now that the committed document's boxes are available.
            self.scroll_to_fragment();
            eligible
        } else {
            false
        };
        if trace {
            eprintln!("desktop: layout + chrome {:?}", frame_started.elapsed());
        }
        // Image discovery/layout can update browser-owned state, so rebuild the
        // cheap overlay model immediately before composing it over the page.
        let mut chrome = self.chrome_model(&snapshot);
        let mut scene = desktop_chrome(self.metrics, &snapshot, &chrome);
        // Page galleries share the bounded decoded store and may evict old
        // entries. The two tiny UI images remain decoded once in HEART_ASSETS;
        // restoring an evicted entry is only an Arc clone, never a PNG decode.
        let _ = ensure_embedded_heart_assets(&self.image_store);
        scene.image_store = self.image_store.clone();

        let generation = self.tab.browser.document_generation();
        // The actor owns the canonical layout, so decoded native pixels become
        // paintable at the actor's next geometry pass. `BrowserController`
        // accepts the nonblocking handoff into its bounded queue and waits
        // for actor capacity without repeatedly waking the native renderer.
        if self.tab.browser.page_is_live() && self.tab.image_sizes.len() > self.tab.image_sizes_sent
        {
            if self.tab.browser.send_image_sizes(&self.tab.image_sizes) {
                self.tab.image_sizes_sent = self.tab.image_sizes.len();
            } else {
                self.request_redraw();
            }
        }
        let css_animation_elapsed = self.css_animation_elapsed();
        if let Some(terminal) = &mut self.tab.terminal {
            let line_mode = terminal.connected && !terminal.char_mode();
            let terminal_viewport = CssSize::new(
                page_viewport.width,
                (page_viewport.height - if line_mode { 32.0 } else { 0.0 }).max(1.0),
            );
            let (cols, rows) = terminal.view.size_for_viewport(terminal_viewport);
            if (cols, rows) != (terminal.cols, terminal.rows) {
                terminal.cols = cols;
                terminal.rows = rows;
                terminal.view.resize(cols, rows);
                let _ = terminal
                    .handle
                    .commands
                    .try_send(trust::telnet::Command::Resize { cols, rows });
            }
            terminal.view.set_cursor_active(
                terminal.connected && terminal.char_mode() && self.tab.focus == FocusTarget::Page,
            );
            scene.append_page(terminal.view.paint(), CssPoint::default());
            if line_mode {
                let input_rect = trust::terminal_view::terminal_input_rect(scene.content_viewport);
                chrome.terminal_input_top = Some(input_rect.y);
                terminal.line_input.update(
                    &mut terminal.line_editor,
                    input_rect,
                    terminal.view.terminal.remote_echo(),
                );
                terminal.line_input.paint(
                    &mut scene.primitives,
                    self.tab.focus == FocusTarget::Page && self.window_focused,
                );
                scene.controls.push(trust::render::ControlRegion {
                    id: ControlId::TerminalInput,
                    rect: input_rect,
                    enabled: true,
                });
            } else {
                terminal.line_input.selecting = false;
            }
        } else if let Some(page) = &self.tab.page_layout {
            scene.append_page_with_selection(
                &page.layout.paint,
                self.tab.browser.interaction().scroll,
                css_animation_elapsed,
                &page.scroll_offsets,
                self.tab.text_selection.paint.as_ref(),
            );
        } else if let Some(page) = &self.tab.protocol_page {
            scene.append_page_with_selection(
                &page.layout.paint,
                self.tab.browser.interaction().scroll,
                0.0,
                &HashMap::new(),
                self.tab.text_selection.paint.as_ref(),
            );
        }

        if let Some(page) = &self.tab.page_layout {
            let key = ImageScheduleKey {
                generation,
                revision: page.revision,
                scroll: self.tab.browser.interaction().scroll,
                viewport: page_viewport,
            };
            if self.tab.image_schedule_key != Some(key) {
                let base = page.document.base.clone();
                let (requests, visible_retries) =
                    scheduled_page_images(page, key.scroll, page_viewport, Some(&scene));
                self.request_page_images(generation, &base, &requests, &visible_retries);
                self.tab.image_schedule_key = Some(key);
            }
        } else {
            self.set_active_animations(HashSet::new());
            self.tab.image_schedule_key = None;
        }

        let query = self.tab.find.text();
        let changed = self.tab.find_query != query;
        if changed {
            self.tab.find_query.clone_from(&query);
            self.tab.find_index = 0;
        }
        let skipped = self
            .tab
            .browser
            .current_page()
            .and_then(|p| p.rendered_page())
            .map(|p| &p.find_content);
        self.tab.find_matches = desktop_find_targets(&scene, &query, skipped);
        if !self.tab.find_matches.is_empty() {
            self.tab.find_index = self.tab.find_index.min(self.tab.find_matches.len() - 1);
            // Schedule a reveal once per user selection. A beforematch
            // listener can cancel it by changing state. Repainting must
            // never start a fresh reveal in response.
            if changed && let FindTarget::Reveal(node) = self.tab.find_matches[self.tab.find_index]
            {
                self.tab.browser.reveal_find_match(node);
            }
            scene.append_text_highlights(self.tab.find_matches.iter().enumerate().filter_map(
                |(index, found)| {
                    let FindTarget::Text(range) = *found else {
                        return None;
                    };
                    let color = if index == self.tab.find_index {
                        PaintColor::Rgba(255, 166, 32, 125)
                    } else {
                        PaintColor::Rgba(255, 226, 64, 80)
                    };
                    Some((range, color))
                },
            ));
        }
        self.scene_has_speculative_editor_text = false;
        let scoped_editor_caret = self.paint_focused_form(&mut scene);
        if let Some(page) = &self.tab.page_layout {
            scene.append_browser_media_with_scroll_offsets(
                &page.layout.paint,
                self.tab.browser.interaction().scroll,
                css_animation_elapsed,
                &page.scroll_offsets,
            );
        }
        self.paint_keyboard_focus(&mut scene);
        // The strip covers the top of the window, above anything the page
        // painted beyond its viewport.
        self.paint_tab_strip(&mut scene);
        if let (Some(preview), Some(feedback)) =
            (&self.tab.drag_preview, self.tab.browser.drag_feedback())
        {
            preview.paint(&mut scene, self.pointer, feedback);
        }
        self.paint_select_popup(&mut scene);
        if let Some(dialog) = self.tab.input_dialog.as_mut() {
            dialog.paint(&mut scene);
        }
        chrome.heart = self.heart_visual(&scene, &snapshot);
        paint_desktop_overlay(&mut scene, &snapshot, &chrome);
        if self.tab.focus == FocusTarget::Command
            && let Some(report) = self
                .tab
                .terminal
                .as_ref()
                .and_then(|terminal| terminal.view.terminal.report.as_ref())
        {
            let style = terminal_text_style();
            let metrics = trust::text::shape("0", &style);
            let line_height = metrics.line_height.max(18.0);
            let rect = CssRect::new(
                scene.content_viewport.x + 12.0,
                scene.content_viewport.y + 12.0,
                (scene.content_viewport.width - 24.0).clamp(1.0, 720.0),
                ((report.lines().count() + 1) as f32 * line_height)
                    .min((scene.content_viewport.height - 100.0).max(1.0)),
            );
            scene.primitives.push(DisplayCommand::FillRect {
                rect,
                color: PaintColor::Rgba(15, 20, 28, 255),
            });
            for (index, line) in report.lines().enumerate() {
                let y = rect.y + 8.0 + index as f32 * line_height;
                if y + line_height > rect.y + rect.height {
                    break;
                }
                scene.primitives.push(DisplayCommand::GlyphRun {
                    origin: CssPoint::new(rect.x + 10.0, y),
                    shaped: trust::text::shape(line, &style),
                    color: PaintColor::Rgba(220, 232, 245, 255),
                    decoration: trust::render::TextDecorationPaint {
                        color: PaintColor::Rgba(220, 232, 245, 255),
                        style: trust::render::DecorationStyle::Solid,
                        thickness: None,
                        underline_offset: None,
                    },
                    shadows: Vec::new(),
                    clip: Some(rect),
                    node: 0,
                    link: None,
                    selection: Default::default(),
                });
            }
        }
        // The context menu is the topmost chrome, last in the scene, so an
        // overlay-only repaint can replace it alone.
        self.paint_page_context_menu(&mut scene);

        if trace {
            eprintln!(
                "desktop: scene {} commands {:?}",
                scene.primitives.len(),
                frame_started.elapsed()
            );
        }

        // Animation decoding follows actual composed visibility. The lazy
        // fetch band spans several screens and must not keep all of those
        // offscreen decoders and redraws running.
        let image_revisions = scene.visible_image_revisions();
        let active_animations =
            if self.window_focused && !self.tab.animation_sources.entries.is_empty() {
                let visible = image_revisions.keys().copied().collect();
                self.tab.animation_sources.touch_visible(&visible);
                self.tab
                    .animation_sources
                    .bounded_active_handles(&visible, &self.image_store)
            } else {
                HashSet::new()
            };
        self.set_active_animations(active_animations);
        let changed_images = image_revisions
            .iter()
            .filter(|(handle, revision)| {
                self.presented_image_revisions.get(handle) != Some(revision)
            })
            .map(|(handle, _)| *handle)
            .chain(
                self.presented_image_revisions
                    .keys()
                    .filter(|handle| !image_revisions.contains_key(handle))
                    .copied(),
            )
            .collect();
        let damage = if !self.force_full_raster
            && let Some(previous) = &self.scene
        {
            scene_damage_with_image_changes(previous, &scene, &changed_images)
        } else {
            SceneDamage::Full
        };
        let presented = match damage {
            SceneDamage::Unchanged => true,
            SceneDamage::Partial(rect) => self.present_scene(&scene, Some(rect))?,
            SceneDamage::Full => self.present_scene(&scene, None)?,
        };
        self.force_full_raster = !presented;
        self.presented_image_revisions = image_revisions;
        if trace {
            let renderer = self
                .renderer
                .as_ref()
                .map(|renderer| renderer.kind().name())
                .unwrap_or("uninitialized");
            eprintln!(
                "desktop: raster ({renderer}) {:?} layout_patch={layout_patch} damage={damage:?}",
                frame_started.elapsed()
            );
        }
        if let Some(window) = &self.window {
            // The system knows the window by the shown tab (its task bar
            // and window switcher still show titles).
            let tab = tabs::tab_title(&self.tab);
            let title = if snapshot.address.is_empty() && self.tab.terminal.is_none() {
                String::from("TRust")
            } else {
                format!("{tab} — TRust")
            };
            if self.window_title != title {
                window.set_title(&title);
                self.window_title = title;
            }
        }
        let css_wake = self.css_animation_wake();
        let loading = self.chrome_loading(&snapshot);
        if loading || self.tab.heart_glide.is_some() || css_wake.is_some() {
            // Glides and CSS animations in play need every frame; a delayed
            // animation needs the frame at which it starts. The loading heart
            // needs every frame only while it beats; between beats a slower
            // tick still keeps the other loading chrome current.
            let delay = if self.tab.heart_glide.is_some() {
                CSS_ANIMATION_FRAME_DELAY
            } else {
                let loading_delay = loading.then(|| {
                    self.tab
                        .loading_started
                        .map_or(LOADING_TICK_DELAY, |started| {
                            heartbeat_tick_delay(started.elapsed())
                        })
                });
                let css_delay = css_wake.map(|wake| wake.max(CSS_ANIMATION_FRAME_DELAY));
                loading_delay
                    .into_iter()
                    .chain(css_delay)
                    .min()
                    .unwrap_or(CSS_ANIMATION_FRAME_DELAY)
            };
            self.schedule_chrome_tick(delay);
        }
        if self.window_focused
            && let Some(delay) = self
                .tab
                .terminal
                .as_ref()
                .and_then(|terminal| terminal.view.animation_delay())
        {
            self.schedule_chrome_tick(delay);
        }
        self.scene_has_page_selection =
            self.tab.terminal.is_none() && self.tab.text_selection.selects();
        self.scene = Some(scene);
        if let Some(caret) = scoped_editor_caret {
            self.update_scoped_ime_cursor_area(caret);
        } else if self.tab.terminal.is_some() && self.tab.focus == FocusTarget::Page {
            self.update_ime_cursor_area();
        } else {
            self.scoped_ime_cursor = None;
        }
        // UI Events `mouseout`/`mouseover` target the element currently under
        // the pointing device, not the element that occupied that coordinate
        // at the last native motion report. DOM/layout mutations can move or
        // remove a hovered target under a stationary cursor, so re-hit-test
        // every newly committed scene. Also clear actor identity at a document
        // boundary: arena ids are document-local and may be numerically reused.
        if self.pointer_inside {
            let generation = self.tab.browser.document_generation();
            if generation != self.tab.hover_document_generation {
                self.tab.hover_document_generation = generation;
                self.tab.hovered_actor = None;
                self.tab.hovered_slider_part = None;
            }
            self.pointer_moved(None, self.pointer);
        }
        self.update_accessibility(false);
        if trace {
            eprintln!("desktop: frame complete {:?}", frame_started.elapsed());
        }
        Ok(())
    }

    fn paint_focused_form(&mut self, scene: &mut Scene) -> Option<CssRect> {
        let FocusTarget::Form { form, field } = self.tab.focus else {
            return None;
        };
        let cache = self.tab.page_layout.as_ref()?;
        let (&node, _) = cache
            .document
            .controls
            .iter()
            .find(|(_, indices)| **indices == (form, field))?;
        let bounds = cache.layout.boxes.get(&node)?;
        let rect = CssRect::new(
            scene.content_viewport.x + bounds.left as f32 - self.tab.browser.interaction().scroll.x,
            scene.content_viewport.y + bounds.top as f32 - self.tab.browser.interaction().scroll.y,
            bounds.width as f32,
            bounds.height.max(26.0) as f32,
        );
        if let Some(presentation) = cache.document.rich_editors.get(&node) {
            if presentation.contents_skipped {
                return None;
            }
            if let Some(editor) = &mut self.tab.form_editor {
                let control = &cache.document.forms[form].fields[field];
                // CSS and the page's font environment can change while the
                // editing host stays focused. Keep its selection and any IME
                // composition while updating the geometry used for painting.
                editor.set_style(&presentation.style);
                // Follow the page layout's CSS-pixel line metrics when
                // reconstructing a caret or replacement for authored text.
                editor.set_quantize(
                    !presentation.style.css_line_metrics
                        && control.kind == FieldKind::Textarea
                        && control.selection.is_none(),
                );
                if let Some(textarea) = &presentation.textarea {
                    editor.set_line_breaks(presentation.width, textarea.breaks);
                } else {
                    editor.set_width(presentation.width);
                }
                if presentation.native_input.is_some() {
                    let password =
                        cache.document.forms[form].fields[field].kind == FieldKind::Password;
                    let line = editor.line_layout(password);
                    trust::render::paint_native_input(
                        &mut scene.primitives,
                        &line,
                        presentation,
                        &mut self.tab.form_scroll_x,
                    );
                    return None;
                }
                if let Some(textarea) = &presentation.textarea {
                    let visual = Self::editor_visual(editor, false);
                    // Key feedback and actor acknowledgements can both precede
                    // the frame containing those edits. The textarea's painted
                    // API value tells us which glyphs belong with this caret.
                    let replace_text = presentation
                        .pending_text
                        .as_ref()
                        .is_some_and(|painted| painted.text != visual.text);
                    let painted_caret = trust::render::paint_textarea(
                        &mut scene.primitives,
                        node,
                        &visual,
                        presentation,
                        replace_text,
                    );
                    let size = CssSize::new(presentation.width, textarea.content_height);
                    let reveal = (editor.generation(), size.height);
                    if let (Some(caret), Some(actor)) = (visual.caret, control.live_node)
                        && self.tab.browser.page_is_live()
                        && self.tab.textarea_reveal != Some(reveal)
                        && !replace_text
                    {
                        self.tab.textarea_reveal = Some(reveal);
                        let top = if textarea.scroll_axes[1] {
                            textarea_reveal_scroll_axis(
                                caret.y,
                                caret.height,
                                textarea.scroll.y,
                                size.height,
                            )
                        } else {
                            textarea.scroll.y
                        };
                        let left =
                            if textarea.scroll_axes[0] && !textarea.breaks.wrap && !textarea.rtl {
                                textarea_reveal_scroll_axis(
                                    caret.x,
                                    caret.width,
                                    textarea.scroll.x,
                                    size.width,
                                )
                            } else {
                                textarea.scroll.x
                            };
                        if top != textarea.scroll.y || left != textarea.scroll.x {
                            self.dispatch(UserAction::SetNestedScroll {
                                actor: Some(actor),
                                top,
                                left,
                            });
                        }
                    }
                    return painted_caret;
                }
                if self.tab.text_selection.selects() {
                    // The page's highlight is already in the composed scene,
                    // including author ::selection colors. Replacing its
                    // glyph or adding a native selection would leave stale or
                    // duplicate highlight paint behind.
                    return None;
                }
                let state = canonical_editor_state(&self.tab.browser, control);
                if !self.composing
                    && editor.has_style(&presentation.style)
                    && editor.is_quantized()
                    && !self
                        .tab
                        .queued_form_input
                        .iter()
                        .any(|action| matches!(action, FormInput::Ime(_)))
                    && let Some(state) = state
                    && !self.tab.browser.form_value_pending(state.node)
                {
                    preview_queued_contenteditable_keys(
                        editor,
                        state,
                        self.tab.pending_page_keys.iter_mut().chain(
                            self.tab
                                .queued_form_input
                                .iter_mut()
                                .filter_map(FormInput::key_mut),
                        ),
                        (form, field),
                        &scene.primitives,
                        node,
                        presentation,
                    );
                }
                let visual = Self::editor_visual(editor, false);
                let previewed_key = self
                    .tab
                    .pending_page_keys
                    .iter()
                    .chain(self.tab.queued_form_input.iter().filter_map(FormInput::key))
                    .any(|key| key.previewed && key.form == Some((form, field)));
                let actor_ahead_of_paint = state
                    .zip(presentation.pending_text.as_ref())
                    // A contenteditable's Selection model includes line
                    // breaks from <br>, while textContent does not. A
                    // structural line-break change waits for its real paint;
                    // don't leave a synthetic overlay permanently active.
                    .is_some_and(|(state, painted)| {
                        editor_state_ahead_of_paint(&state.text, &painted.text)
                    });
                let replace_text = previewed_key
                    || actor_ahead_of_paint
                    || control
                        .live_node
                        .is_some_and(|actor| self.tab.browser.form_value_pending(actor));
                if editor.selection().is_empty()
                    && editor.has_style(&presentation.style)
                    && editor.is_quantized()
                    && let Some(scoped) = trust::render::paint_scoped_editor(
                        &mut scene.primitives,
                        node,
                        &visual,
                        presentation,
                        replace_text,
                    )
                {
                    self.scene_has_speculative_editor_text = replace_text;
                    return scoped.caret;
                }
                if replace_text {
                    // The scene cannot place the pending text in its original
                    // scope. Keep canonical text until the actor renders it,
                    // rather than paint a caret ahead of those glyphs.
                    return None;
                }
                trust::render::paint_rich_editor_overlay(
                    &mut scene.primitives,
                    &visual,
                    rect,
                    presentation,
                );
            }
            return None;
        }
        if let Some(editor) = &mut self.tab.form_editor {
            let control = cache
                .document
                .forms
                .get(form)
                .and_then(|form| form.fields.get(field));
            let password = control.is_some_and(|field| field.kind == FieldKind::Password);
            let mut edit_rect = rect;
            if control
                .and_then(|f| f.number.as_ref())
                .is_some_and(|n| n.spin_buttons)
            {
                edit_rect.width = (rect.width - rect.width.clamp(8.0, 18.0)).max(0.0);
            }
            let visual = Self::editor_visual(editor, password);
            scene.primitives.push(DisplayCommand::FillRect {
                rect: edit_rect,
                color: PaintColor::Rgba(250, 252, 255, 255),
            });
            paint_text_editor(
                &mut scene.primitives,
                &visual,
                edit_rect,
                PaintColor::Rgba(25, 31, 39, 255),
            );
        }
        // Focus decoration is part of the page's computed style. The
        // frontend contributes only editing feedback, leaving both the
        // UA focus-visible outline and author focus styles in page paint.
        None
    }

    /// Preview glyphs intentionally have no selectable DOM offsets. Restore
    /// a scene composed from the actor's retained paint before routing real
    /// pointer input, so a drag cannot resolve to unrelated nearby text.
    fn rollback_editor_preview_for_pointer(&mut self) {
        if !self.scene_has_speculative_editor_text {
            return;
        }
        self.scene_has_speculative_editor_text = false;
        let snapshot = self.tab.browser.snapshot();
        let mut chrome = self.chrome_model(&snapshot);
        let mut scene = desktop_chrome(self.metrics, &snapshot, &chrome);
        scene.image_store = self.image_store.clone();
        let elapsed = self.css_animation_elapsed();
        if let Some(page) = &self.tab.page_layout {
            scene.append_page_with_selection(
                &page.layout.paint,
                self.tab.browser.interaction().scroll,
                elapsed,
                &page.scroll_offsets,
                self.tab.text_selection.paint.as_ref(),
            );
            scene.append_browser_media_with_scroll_offsets(
                &page.layout.paint,
                self.tab.browser.interaction().scroll,
                elapsed,
                &page.scroll_offsets,
            );
        }
        self.paint_keyboard_focus(&mut scene);
        self.paint_tab_strip(&mut scene);
        if let (Some(preview), Some(feedback)) =
            (&self.tab.drag_preview, self.tab.browser.drag_feedback())
        {
            preview.paint(&mut scene, self.pointer, feedback);
        }
        self.paint_select_popup(&mut scene);
        if let Some(dialog) = self.tab.input_dialog.as_mut() {
            dialog.paint(&mut scene);
        }
        chrome.heart = self.heart_visual(&scene, &snapshot);
        paint_desktop_overlay(&mut scene, &snapshot, &chrome);
        self.paint_page_context_menu(&mut scene);
        self.scene_has_page_selection = self.tab.text_selection.selects();
        self.scene = Some(scene);
        // The retained scene changed without being presented. Compare the
        // next frame against the actual window pixels with a full repaint.
        self.force_full_raster = true;
        self.request_redraw();
    }

    fn paint_keyboard_focus(&self, scene: &mut Scene) {
        let Some(target) = &self.tab.keyboard_target else {
            return;
        };
        let rect = scene
            .interactive_hits()
            .into_iter()
            .rev()
            .find(|candidate| same_page_target(candidate, target))
            .map(|candidate| candidate.rect)
            .unwrap_or(target.rect);
        scene.primitives.push(DisplayCommand::Stroke {
            shape: PaintShape::Rect(rect),
            brush: PaintBrush::Solid(PaintColor::Accent),
            style: StrokeStyle::solid(2.0),
        });
    }

    fn clear_gemini_input(&mut self) {
        if self.tab.gemini_input {
            self.tab.gemini_input = false;
            self.tab.command.set_text("");
            self.composing = false;
            self.tab.browser.cancel_prompt();
        }
    }

    fn set_focus(&mut self, focus: FocusTarget) {
        if focus != self.tab.focus {
            self.scoped_ime_cursor = None;
        }
        if matches!(
            focus,
            FocusTarget::Command | FocusTarget::Find | FocusTarget::Download
        ) {
            self.cancel_range_drag();
        }
        // The drop-down box belongs to its focused select (closes on blur).
        if self.tab.select_popup.as_ref().is_some_and(|popup| {
            focus
                != (FocusTarget::Form {
                    form: popup.form,
                    field: popup.field,
                })
        }) {
            self.close_select_popup();
        }
        if focus != FocusTarget::Page {
            self.release_native_pointer_lock(true);
        }
        if focus != FocusTarget::Command {
            self.clear_gemini_input();
        }
        let old_viewport = self.browser_viewport();
        self.tab.focus = focus;
        if focus != FocusTarget::Page {
            self.tab.keyboard_target = None;
            if let Some(terminal) = &mut self.tab.terminal {
                terminal.line_input.selecting = false;
            }
        }
        let editable = match focus {
            FocusTarget::Find | FocusTarget::Command => true,
            FocusTarget::Download => false,
            FocusTarget::Form { form, field } => self
                .tab
                .page_layout
                .as_ref()
                .and_then(|page| page.document.forms.get(form))
                .and_then(|form| form.fields.get(field))
                .is_some_and(|field| {
                    matches!(
                        field.kind,
                        FieldKind::Text
                            | FieldKind::Number
                            | FieldKind::Password
                            | FieldKind::Textarea
                    )
                }),
            FocusTarget::Page => self
                .tab
                .terminal
                .as_ref()
                .is_some_and(|terminal| terminal.connected),
        };
        if let Some(window) = &self.window {
            window.set_ime_allowed(
                editable && !self.tab.browser.prompt().is_some_and(|p| p.sensitive),
            );
        }
        let new_viewport = self.browser_viewport();
        if new_viewport != old_viewport {
            self.dispatch(UserAction::Resize(new_viewport));
        }
        self.composing = false;
        self.request_redraw();
    }

    fn open_command(&mut self, replace_with_address: bool) {
        self.clear_gemini_input();
        self.tab.gopher_query = None;
        if self.tab.focus == FocusTarget::Download {
            self.tab.browser.dismiss_download_offer();
        }
        if replace_with_address || self.tab.command.text().is_empty() {
            let address = self.tab.browser.snapshot().address;
            self.tab.command.set_text(&address);
        }
        self.tab.command.select_all();
        self.set_focus(FocusTarget::Command);
    }

    /// Close COMMAND when it has focus, otherwise open it.
    fn toggle_command(&mut self, replace_with_address: bool) {
        if self.tab.focus == FocusTarget::Command {
            self.close_command();
        } else {
            self.open_command(replace_with_address);
        }
    }

    fn close_command(&mut self) {
        self.tab.gopher_query = None;
        self.set_focus(if self.tab.browser.download_offer().is_some() {
            FocusTarget::Download
        } else {
            FocusTarget::Page
        });
    }

    fn activate_file_action(&mut self, action: usize) {
        if action >= 2 {
            self.tab.browser.dismiss_download_offer();
            self.tab.browser.set_status("File action cancelled.");
            self.set_focus(FocusTarget::Page);
            return;
        }
        let Some(offer) = self.tab.browser.take_download_offer() else {
            self.set_focus(FocusTarget::Page);
            return;
        };
        let open = action == 1;
        let destination = if open {
            trust::download::open_destination(&offer.suggested_filename)
        } else {
            trust::download::save_destination(&offer.suggested_filename)
        };
        let destination = match destination {
            Ok(path) => path,
            Err(error) => {
                self.tab
                    .browser
                    .set_status(format!("Download failed: {error}"));
                self.set_focus(FocusTarget::Page);
                return;
            }
        };
        self.downloads_in_flight = self.downloads_in_flight.saturating_add(1);
        self.tab.browser.set_status(format!(
            "Downloading {} in background…",
            offer.suggested_filename
        ));
        self.set_focus(FocusTarget::Page);
        let proxy = self.event_proxy.clone();
        self.runtime.spawn(async move {
            let result = trust::download::save(&offer, &destination).await;
            let _ = proxy.send_event(DesktopEvent::DownloadFinished {
                path: destination,
                result,
                open,
            });
        });
    }

    fn finish_download(
        &mut self,
        path: std::path::PathBuf,
        result: Result<u64, String>,
        open: bool,
    ) {
        self.downloads_in_flight = self.downloads_in_flight.saturating_sub(1);
        match result {
            Ok(bytes) if open => match trust::download::open_external(&path) {
                Ok(()) => self.tab.browser.set_status(format!(
                    "Opened {} ({}).",
                    path.display(),
                    trust::download::human_bytes(bytes)
                )),
                Err(error) => self.tab.browser.set_status(error),
            },
            Ok(bytes) => self.tab.browser.set_status(format!(
                "Saved {} ({}).",
                path.display(),
                trust::download::human_bytes(bytes)
            )),
            Err(error) => self
                .tab
                .browser
                .set_status(format!("Download failed: {error}")),
        }
        self.request_redraw();
    }

    fn activate_control(&mut self, control: ControlId) {
        match control {
            ControlId::TerminalInput => self.set_focus(FocusTarget::Page),
            ControlId::CommandPanel => {}
            ControlId::Find => self.focus_chrome_editor(FocusTarget::Find, control),
            ControlId::Command => self.focus_chrome_editor(FocusTarget::Command, control),
            ControlId::FileSave => self.activate_file_action(0),
            ControlId::FileOpen => self.activate_file_action(1),
            ControlId::FileCancel => self.activate_file_action(2),
            ControlId::VerticalRail
            | ControlId::HorizontalRail
            | ControlId::VerticalHeart
            | ControlId::HorizontalHeart => {}
        }
    }

    fn focus_chrome_editor(&mut self, focus: FocusTarget, control: ControlId) {
        let rect = self.scene.as_ref().and_then(|scene| {
            scene
                .controls
                .iter()
                .find(|region| region.id == control)
                .map(|region| region.rect)
        });
        self.set_focus(focus);
        if let Some(rect) = rect {
            let point = self.pointer;
            let command_origin = CommandPanelGeometry::new(self.metrics.css).editor;
            if let Some(editor) = self.active_editor_mut() {
                let editor_x = match focus {
                    FocusTarget::Command => command_origin.x,
                    FocusTarget::Find => 76.0,
                    _ => rect.x + 6.0,
                };
                let editor_y = match focus {
                    FocusTarget::Command => command_origin.y,
                    FocusTarget::Find => rect.y + 6.0,
                    _ => rect.y + 5.0,
                };
                editor.move_to_point(
                    (point.x - editor_x).max(0.0),
                    (point.y - editor_y).max(0.0),
                    false,
                );
            }
        }
    }

    fn advance_find(&mut self, forward: bool) {
        if self.tab.find_matches.is_empty() {
            return;
        }
        self.tab.find_index = if forward {
            (self.tab.find_index + 1) % self.tab.find_matches.len()
        } else {
            (self.tab.find_index + self.tab.find_matches.len() - 1) % self.tab.find_matches.len()
        };
        let target = self.tab.find_matches[self.tab.find_index];
        if let FindTarget::Reveal(node) = target {
            self.tab.browser.reveal_find_match(node);
        } else if let FindTarget::Text(found) = target
            && let Some(scene) = &self.scene
            && let Some(rect) = scene.selection_rects(found).first()
        {
            let y = (self.tab.browser.interaction().scroll.y + rect.y
                - scene.content_viewport.y
                - 24.0)
                .max(0.0);
            self.dispatch(UserAction::SetViewportScroll(CssPoint::new(
                self.tab.browser.interaction().scroll.x,
                y,
            )));
        }
        self.request_redraw();
    }

    fn active_editor_mut(&mut self) -> Option<&mut TextEditor> {
        match self.tab.focus {
            FocusTarget::Find => Some(&mut self.tab.find),
            FocusTarget::Command => Some(&mut self.tab.command),
            FocusTarget::Download => None,
            FocusTarget::Form { .. } => self.tab.form_editor.as_mut(),
            FocusTarget::Page => self
                .tab
                .terminal
                .as_mut()
                .filter(|terminal| terminal.connected && !terminal.char_mode())
                .map(|terminal| &mut terminal.line_editor),
        }
    }

    fn finish_text_edit(&mut self) {
        if let FocusTarget::Form { form, field } = self.tab.focus
            && self
                .tab
                .pending_page_keys
                .iter()
                .chain(self.tab.queued_form_input.iter().filter_map(FormInput::key))
                .any(|key| key.previewed && key.form == Some((form, field)))
        {
            // The queued key tasks already own these edits. Blurring must not
            // submit native feedback as an additional whole-value edit.
            return;
        }
        self.finish_text_edit_as(None, self.composing);
    }

    fn finish_text_edit_as(&mut self, input_type: Option<&str>, composing: bool) {
        if self.tab.focus == FocusTarget::Page && self.tab.terminal.is_some() {
            self.tab.session_history.detach();
        }
        let FocusTarget::Form { form, field } = self.tab.focus else {
            return;
        };
        let Some(value) = self.tab.form_editor.as_ref().map(TextEditor::text) else {
            return;
        };
        let selection = self
            .tab
            .form_editor
            .as_ref()
            .map(TextEditor::control_selection);
        let Some(cache) = &mut self.tab.page_layout else {
            return;
        };
        let Some(control) = cache
            .document
            .forms
            .get_mut(form)
            .and_then(|form| form.fields.get_mut(field))
        else {
            return;
        };
        if control.disabled
            || control.number.as_ref().is_some_and(|n| !n.mutable)
            || control.read_only && value != control.editing_value()
        {
            if let Some(editor) = self.tab.form_editor.as_mut() {
                editor.set_text(control.editing_value());
            }
            return;
        }
        let editable = control.kind == FieldKind::Textarea && control.selection.is_none();
        let state = canonical_editor_state(&self.tab.browser, control);
        let previous = state.map_or_else(|| control.editing_value(), |state| state.text.as_str());
        let previous_selection = state.map_or(control.selection, |state| Some(state.selection));
        let selection = if editable {
            selection
        } else {
            control.selection.and(selection)
        };
        if previous == value && previous_selection == selection {
            return;
        }
        let mut prefix = 0;
        for (a, b) in previous.chars().zip(value.chars()) {
            if a != b {
                break;
            }
            prefix += a.len_utf8();
        }
        let mut new_end = value.len();
        for (a, b) in previous[prefix..]
            .chars()
            .rev()
            .zip(value[prefix..].chars().rev())
        {
            if a != b {
                break;
            }
            new_end -= b.len_utf8();
        }
        let data = (new_end > prefix).then(|| value[prefix..new_end].to_owned());
        let inferred = if previous == value {
            ""
        } else if data.is_some() {
            "insertText"
        } else if selection
            .zip(previous_selection)
            .is_some_and(|(now, before)| now.start >= before.start)
        {
            "deleteContentForward"
        } else {
            "deleteContentBackward"
        };
        let edit = trust::js::TextEdit {
            input_type: input_type.unwrap_or(inferred).to_owned(),
            data,
            selection,
            composing,
        };
        control.set_editing_value(value.clone());
        if !editable {
            control.selection = selection;
        }
        let actor = control.live_node;
        let _ = control;
        if let Some(node) = actor {
            self.dispatch(UserAction::EditFormText { node, value, edit });
        }
        self.relayout_cached_page();
    }

    /// HTML textarea.value and DOM textContent/replace-all change the actual
    /// editor contents. The native editor is only a presentation adapter. Wait
    /// for outstanding input tasks, then accept script edits (including an
    /// empty composer after submission) even if no new layout was needed.
    fn sync_focused_form(&mut self) {
        let FocusTarget::Form { form, field } = self.tab.focus else {
            return;
        };
        if self
            .tab
            .pending_page_keys
            .iter()
            .chain(self.tab.queued_form_input.iter().filter_map(FormInput::key))
            .any(|key| key.previewed && key.form == Some((form, field)))
        {
            return;
        }
        let Some(control) = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form))
            .and_then(|form| form.fields.get(field))
        else {
            return;
        };
        if self.tab.browser.page_is_live()
            && !control
                .live_node
                .is_some_and(|node| self.tab.browser.form_value_pending(node))
            && let Some(editor) = self.tab.form_editor.as_mut()
        {
            let state = canonical_editor_state(&self.tab.browser, control);
            sync_editor_value(
                editor,
                state.map_or_else(|| control.editing_value(), |state| state.text.as_str()),
            );
            if let Some(selection) = state.map_or(control.selection, |state| Some(state.selection))
                && editor.control_selection() != selection
            {
                editor.set_control_selection(selection);
            }
        }
    }

    /// CSS changes need not change the focused control or its value. Refresh
    /// the editor's metrics in place before native input or IME geometry uses
    /// them, without disturbing the live selection or composition.
    fn sync_focused_form_style(&mut self) {
        let FocusTarget::Form { form, field } = self.tab.focus else {
            return;
        };
        let Some(page) = &self.tab.page_layout else {
            return;
        };
        let Some(control) = page
            .document
            .forms
            .get(form)
            .and_then(|form| form.fields.get(field))
        else {
            return;
        };
        let Some(node) = control.live_node else {
            return;
        };
        if let (Some(editor), Some(presentation)) = (
            self.tab.form_editor.as_mut(),
            page.document.rich_editors.get(&node),
        ) {
            editor.set_style(&presentation.style);
            editor.set_quantize(
                !presentation.style.css_line_metrics
                    && control.kind == FieldKind::Textarea
                    && control.selection.is_none(),
            );
            if let Some(textarea) = &presentation.textarea {
                editor.set_line_breaks(presentation.width, textarea.breaks);
            } else {
                editor.set_width(presentation.width);
            }
        }
    }

    fn copy(&mut self, cut: bool) {
        if self.tab.gemini_input && self.tab.browser.prompt().is_some_and(|p| p.sensitive) {
            return;
        }
        if self.tab.focus == FocusTarget::Page
            && self.tab.terminal.as_ref().is_some_and(|terminal| {
                !terminal.char_mode() && terminal.view.terminal.remote_echo()
            })
        {
            return;
        }
        if !cut && self.live_page_has_clipboard_focus() {
            let action = self
                .clipboard_editor_state()
                .map_or(UserAction::Copy, |editor| UserAction::CopyWithEditor {
                    editor,
                });
            self.dispatch(action);
            return;
        }
        let selected = self
            .active_editor_mut()
            .and_then(|editor| editor.selected_text().map(str::to_string))
            .filter(|text| !text.is_empty());
        if let Some(text) = selected {
            if let Some(clipboard) = &mut self.clipboard {
                let _ = clipboard.set_text(text);
                if cut && let Some(editor) = self.active_editor_mut() {
                    editor.delete_selection();
                    self.finish_text_edit_as(Some("deleteByCut"), self.composing);
                    self.request_redraw();
                }
            }
            return;
        }
        // The page's selection is document text: it copies, but cutting it
        // is no edit (Clipboard API #cut-action needs an editable context).
        if !cut {
            self.copy_page_selection();
        }
    }

    fn live_page_has_clipboard_focus(&self) -> bool {
        matches!(self.tab.focus, FocusTarget::Page | FocusTarget::Form { .. })
            && self.tab.terminal.is_none()
            && self.pointer_lock.is_none()
            && self.tab.browser.page_is_live()
    }

    fn clipboard_editor_state(&self) -> Option<trust::js::EditableState> {
        let FocusTarget::Form { form, field } = self.tab.focus else {
            return None;
        };
        let control = self
            .tab
            .page_layout
            .as_ref()?
            .document
            .forms
            .get(form)?
            .fields
            .get(field)?;
        if control.selection.is_some()
            || !matches!(control.kind, FieldKind::Text | FieldKind::Number)
        {
            return None;
        }
        let editor = self.tab.form_editor.as_ref()?;
        Some(trust::js::EditableState {
            node: control.live_node?,
            text: editor.text(),
            selection: editor.control_selection(),
        })
    }

    fn paste(&mut self) {
        let text = self
            .clipboard
            .as_mut()
            .and_then(|clipboard| clipboard.get_text().ok());
        if self.live_page_has_clipboard_focus() {
            let editor = self.clipboard_editor_state();
            self.dispatch(UserAction::Paste { text, editor });
            return;
        }
        let Some(text) = text else {
            return;
        };
        if self.tab.focus == FocusTarget::Page
            && let Some(terminal) = &mut self.tab.terminal
        {
            if let Err(error) = terminal.paste(&text, &mut self.tab.session_history) {
                self.tab.browser.set_status(error);
            }
            self.request_redraw();
            return;
        }
        if let Some(editor) = self.active_editor_mut() {
            editor.replace_selection(&text);
            self.finish_text_edit_as(Some("insertFromPaste"), self.composing);
            self.request_redraw();
        }
    }

    fn handle_gopherus_key(&mut self, input: &KeyInput) -> bool {
        if input.state != KeyState::Pressed
            || input.modifiers.control
            || input.modifiers.meta
            || input.modifiers.alt
        {
            return false;
        }
        let Some(cache) = &self.tab.protocol_page else {
            return false;
        };
        self.protocol_pointer_selection = false;
        if cache.document.text_view().is_some() {
            if let Key::Character(key) = &input.key {
                if cache.document.gopher.is_some() && key.eq_ignore_ascii_case("i") {
                    self.gopher_information(false);
                    return true;
                }
                if cache.document.gopher.is_some() && key.eq_ignore_ascii_case("e") {
                    self.tab.browser.gopher_encoding();
                    self.request_redraw();
                    return true;
                }
                if cache.document.whois.is_some() && key.eq_ignore_ascii_case("e") {
                    self.tab.browser.whois_encoding(None);
                    self.request_redraw();
                    return true;
                }
                if (cache.document.registration_section().is_some()
                    || cache.document.dict.is_some()
                    || cache.document.gopher.is_some()
                    || cache.document.gemini.is_some())
                    && key.eq_ignore_ascii_case("s")
                {
                    self.tab.browser.offer_whois_export(None);
                    if self.tab.browser.download_offer().is_some() {
                        self.set_focus(FocusTarget::Download);
                    }
                    self.request_redraw();
                    return true;
                }
                let action = if key.eq_ignore_ascii_case("w") {
                    Some("wrap")
                } else if key.eq_ignore_ascii_case("d") {
                    Some("changes")
                } else {
                    None
                };
                if let Some(action) = action {
                    self.tab.browser.reply_view_action(action, None);
                    self.request_redraw();
                    return true;
                }
            }
            if input.modifiers.shift && matches!(input.key, Key::ArrowLeft | Key::ArrowRight) {
                let mut scroll = self.tab.browser.interaction().scroll;
                let max = (cache.layout.paint.width - cache.viewport.width).max(0.0);
                scroll.x = (scroll.x
                    + if input.key == Key::ArrowLeft {
                        -64.0
                    } else {
                        64.0
                    })
                .clamp(0.0, max);
                self.dispatch(UserAction::SetViewportScroll(scroll));
                return true;
            }
        }

        match &input.key {
            Key::ArrowLeft => {
                self.dispatch(UserAction::Back);
                true
            }
            Key::ArrowRight | Key::Enter => {
                let link = cache
                    .selected
                    .and_then(|line| cache.document.lines.get(line))
                    .and_then(|line| line.link.clone());
                if let Some(link) = link {
                    self.activate_link(link);
                }
                true
            }
            Key::ArrowUp | Key::ArrowDown => {
                let direction = if input.key == Key::ArrowDown { 1 } else { -1 };
                let position = gopherus_arrow(
                    &cache.layout.lines,
                    cache.selected,
                    self.tab.browser.interaction().scroll.y,
                    cache.viewport.height,
                    cache.layout.paint.height,
                    direction,
                );
                self.apply_gopherus_position(position);
                true
            }
            Key::PageUp | Key::PageDown | Key::Home | Key::End => {
                let current = self.tab.browser.interaction().scroll.y;
                let max_scroll = (cache.layout.paint.height - cache.viewport.height).max(0.0);
                let (target, direction) = match &input.key {
                    Key::PageUp => ((current - cache.viewport.height * 0.9).max(0.0), -1),
                    Key::PageDown => ((current + cache.viewport.height * 0.9).min(max_scroll), 1),
                    Key::Home => (0.0, -1),
                    Key::End => (max_scroll, 1),
                    _ => unreachable!(),
                };
                let selected = gopherus_retarget(
                    &cache.layout.lines,
                    cache.selected,
                    target,
                    cache.viewport.height,
                    direction,
                );
                self.apply_gopherus_position(GopherusPosition {
                    selected,
                    scroll: target,
                });
                true
            }
            _ => false,
        }
    }

    fn handle_http_scroll_key(&mut self, input: &KeyInput) -> bool {
        if input.state != KeyState::Pressed
            || input.modifiers.control
            || input.modifiers.meta
            || input.modifiers.alt
            || self.tab.page_layout.is_none()
        {
            return false;
        }
        let Some(scene) = &self.scene else {
            return false;
        };
        let Some(target) = viewport_scroll_key_target(
            &input.key,
            self.tab.browser.interaction().scroll,
            CssSize::new(scene.content_viewport.width, scene.content_viewport.height),
            scene.page_size,
        ) else {
            return false;
        };
        self.cancel_heart_glide();
        self.tab.keyboard_target = None;
        self.dispatch(UserAction::SetViewportScroll(target));
        true
    }

    /// UI Events #events-keyboard-event-order: run each key's default before
    /// dispatching later keyboard events. Actor-owned edits and key releases
    /// can be queued together. A default that needs the native editor waits
    /// for its acknowledgement before dispatching later events.
    fn dispatch_live_form_key(&mut self, input: &KeyInput, text: Option<String>) -> bool {
        if !self.tab.browser.page_is_live() {
            return false;
        }
        let FocusTarget::Form { form, field } = self.tab.focus else {
            return false;
        };
        let control = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form))
            .and_then(|form| form.fields.get(field))
            .cloned();
        let Some(control) = control else {
            return false;
        };
        if control.live_node.is_none() {
            return false;
        }
        if !self.can_queue_form_input() {
            self.stop_current_page();
            return true;
        }
        if matches!(control.kind, FieldKind::Range(_) | FieldKind::Picker) {
            // A slider or specialized picker has no text editor or frontend keyboard default. Let
            // the actor target current focus and apply an uncanceled key
            // against the live range, without waiting on a paint acknowledgement.
            let pending = PendingPageKey {
                form: Some((form, field)),
                input: input.clone(),
                text: None,
                actor_default: true,
                previewed: false,
                clipboard: None,
            };
            if self.clipboard_key_pending() || !self.tab.queued_form_input.is_empty() {
                self.tab
                    .queued_form_input
                    .push_back(FormInput::Key(pending));
                self.dispatch_next_form_input();
            } else {
                self.tab.pending_page_keys.push_back(pending);
                self.dispatch(UserAction::Key(input.clone()));
            }
            return true;
        }
        self.sync_focused_form_style();
        let actor_default = actor_text_key(input, text.as_deref(), &control);
        let plain_contenteditable =
            native_contenteditable_feedback_key(input, text.as_deref())
                && control.kind == FieldKind::Textarea
                && control.selection.is_none()
                && !self.tab.text_selection.selects()
                && !self.scene_has_page_selection
                && canonical_editor_state(&self.tab.browser, &control).is_some_and(|state| {
                    state.text.is_ascii() && state.selection.start == state.selection.end
                })
                && !self
                    .tab
                    .pending_page_keys
                    .iter()
                    .chain(self.tab.queued_form_input.iter().filter_map(FormInput::key))
                    .any(|key| {
                        key.form == Some((form, field))
                            && key.input.state == KeyState::Pressed
                            && !key.previewed
                    })
                && self
                    .tab
                    .form_editor
                    .as_ref()
                    .zip(self.scene.as_ref())
                    .zip(self.tab.page_layout.as_ref())
                    .is_some_and(|((editor, scene), page)| {
                        let selection = editor.selection();
                        if !selection.is_empty() {
                            return false;
                        }
                        let Some(before) = editor.raw_text().get(..selection.start) else {
                            return false;
                        };
                        let Some(after) = editor.raw_text().get(selection.end..) else {
                            return false;
                        };
                        let Some(text) = text.as_deref() else {
                            return false;
                        };
                        let prospective = [before, text, after].concat();
                        page.document.controls.iter().any(|(node, indices)| {
                            *indices == (form, field)
                                && page.document.rich_editors.get(node).is_some_and(
                                    |presentation| {
                                        editor.has_style(&presentation.style)
                                            && editor.is_quantized()
                                            && trust::render::can_paint_scoped_editor(
                                                &scene.primitives,
                                                *node,
                                                presentation,
                                                editor.raw_text(),
                                                &prospective,
                                            )
                                    },
                                )
                        })
                    });
        let previewed = (native_text_feedback_key(input, text.as_deref(), &control)
            || plain_contenteditable)
            && self.tab.form_editor.is_some()
            && !self.clipboard_key_pending()
            && !self
                .tab
                .queued_form_input
                .iter()
                .any(|action| match action {
                    FormInput::Ime(_) => true,
                    FormInput::Key(key) => key.clipboard.is_some(),
                });
        if previewed {
            apply_editor_key(
                self.tab.form_editor.as_mut().unwrap(),
                input,
                text.as_deref(),
            );
            self.request_redraw();
        }
        self.tab
            .queued_form_input
            .push_back(FormInput::Key(PendingPageKey {
                form: Some((form, field)),
                input: input.clone(),
                text,
                actor_default,
                previewed,
                clipboard: None,
            }));
        self.dispatch_next_form_input();
        true
    }

    fn can_queue_form_input(&self) -> bool {
        self.tab.queued_form_input.len() + self.tab.pending_page_keys.len() < 4096
    }

    fn clipboard_key_pending(&self) -> bool {
        self.tab
            .pending_page_keys
            .back()
            .is_some_and(|key| key.clipboard.is_some())
    }

    fn dispatch_next_form_input(&mut self) {
        if self
            .tab
            .pending_page_keys
            .iter()
            .any(|key| key.input.state == KeyState::Pressed && !key.actor_default)
        {
            return;
        }
        // UI Events #events-keyboard-event-order requires the previous edit
        // and its input checkpoint before the next key. Actor-owned
        // insertions and releases share the FIFO lane. A native default waits
        // for earlier acknowledgements because its editor may have changed
        // in a previous key handler. IME edits wait for the same canonical
        // text and selection. Later keys wait for that native default.
        while let Some(action) = self.tab.queued_form_input.pop_front() {
            let mut pending = match action {
                FormInput::Key(pending) => pending,
                FormInput::Ime(ime) => {
                    if !self.tab.pending_page_keys.is_empty() {
                        self.tab.queued_form_input.push_front(FormInput::Ime(ime));
                        break;
                    }
                    if matches!(self.tab.focus, FocusTarget::Form { .. }) {
                        self.apply_ime_action(ime);
                    }
                    continue;
                }
            };
            if !pending.actor_default {
                if !self.tab.pending_page_keys.is_empty() {
                    self.tab
                        .queued_form_input
                        .push_front(FormInput::Key(pending));
                    break;
                }
                let target = match self.tab.focus {
                    FocusTarget::Form { form, field } => Some((form, field)),
                    _ => None,
                };
                if pending.form != target {
                    pending.form = target;
                    pending.previewed = false;
                }
            }
            if let Some(clipboard) = pending.clipboard {
                let input = pending.input.clone();
                self.tab.pending_page_keys.push_back(pending);
                // Resolve keydown in the actor's focused realm. As with an
                // actor-owned edit, there is no paint dependency, but the
                // frontend holds later keys until this default is known.
                self.dispatch(match clipboard {
                    ClipboardDefault::Copy => UserAction::PageCopyKey(input),
                    ClipboardDefault::Paste => UserAction::PagePasteKey(input),
                });
                break;
            }
            let node = pending.form.and_then(|(form, field)| {
                self.tab
                    .page_layout
                    .as_ref()?
                    .document
                    .forms
                    .get(form)?
                    .fields
                    .get(field)?
                    .live_node
            });
            let input = pending.input.clone();
            if pending.actor_default {
                // The originating field identifies the preview. Keydown and
                // keyup resolve live focus in the actor, including when an
                // earlier key moved focus or removed the originating editor.
                let text = (input.state == KeyState::Pressed)
                    .then(|| pending.text.clone())
                    .flatten();
                self.tab.pending_page_keys.push_back(pending);
                self.dispatch(UserAction::PageEditKey { node, input, text });
            } else {
                self.tab.pending_page_keys.push_back(pending);
                self.dispatch(match node {
                    Some(node) => UserAction::PageKey { node, input },
                    None => UserAction::Key(input),
                });
                break;
            }
        }
    }

    fn apply_gopherus_position(&mut self, position: GopherusPosition) {
        self.protocol_pointer_selection = false;
        self.cancel_heart_glide();
        let old_scroll = self.tab.browser.interaction().scroll;
        let (selection_changed, preview) = {
            let Some(cache) = &mut self.tab.protocol_page else {
                return;
            };
            let changed = cache.select(position.selected);
            let preview = cache
                .selected_link()
                .map(ToString::to_string)
                .unwrap_or_default();
            (changed, preview)
        };
        self.tab.keyboard_target = None;
        self.tab.link_preview = preview;
        if (old_scroll.y - position.scroll).abs() > f32::EPSILON {
            self.dispatch(UserAction::SetViewportScroll(CssPoint::new(
                old_scroll.x,
                position.scroll,
            )));
        }
        if selection_changed {
            self.request_redraw();
        }
    }

    fn handle_keyboard(&mut self, event: winit::event::KeyEvent) {
        let pressed = event.state == ElementState::Pressed;
        if pressed
            && event.logical_key == WinitKey::Named(NamedKey::Escape)
            && self.cancel_strip_drag()
        {
            self.swallowed_keys.insert(event.physical_key);
            return;
        }
        if self.pointer_lock.is_some() && event.logical_key == WinitKey::Named(NamedKey::Escape) {
            if pressed {
                self.release_native_pointer_lock(true);
            }
            return;
        }
        if self.tab.browser.drag_feedback().is_some() {
            if pressed && event.logical_key == WinitKey::Named(NamedKey::Escape) {
                self.swallowed_keys.insert(event.physical_key);
                self.dispatch(UserAction::Key(KeyInput {
                    key: Key::Escape,
                    code: "Escape".into(),
                    location: 0,
                    state: KeyState::Pressed,
                    modifiers: translate_modifiers(self.modifiers),
                    repeat: false,
                    composing: false,
                }));
            }
            return;
        }
        // The page's question whether to leave it takes every key.
        if self.unload_prompt.is_some() {
            self.unload_prompt_key(&KeyInput {
                key: translate_key(&event.logical_key),
                code: String::new(),
                location: 0,
                state: if pressed {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                },
                modifiers: translate_modifiers(self.modifiers),
                repeat: event.repeat,
                composing: false,
            });
            return;
        }
        // Every key belongs to the context menu while it shows.
        if self.context_menu.is_some() {
            self.context_menu_key(&KeyInput {
                key: translate_key(&event.logical_key),
                code: String::new(),
                location: 0,
                state: if pressed {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                },
                modifiers: translate_modifiers(self.modifiers),
                repeat: event.repeat,
                composing: false,
            });
            return;
        }
        if pressed {
            self.protocol_pointer_selection = false;
        }
        // Tab shortcuts belong to the browser, so neither their presses nor
        // their releases reach a page. A Telnet session in character mode
        // receives every key while it has the keyboard.
        if !pressed && self.swallowed_keys.remove(&event.physical_key) {
            return;
        }
        if self.input_picker_key(&event) {
            return;
        }
        if pressed
            && let FocusTarget::Form { form, field } = self.tab.focus
            && (event.logical_key == WinitKey::Named(NamedKey::F4)
                || (event.logical_key == WinitKey::Named(NamedKey::ArrowDown)
                    && self.modifiers.alt_key()))
            && self.static_input_picker(form, field, true)
        {
            self.swallowed_keys.insert(event.physical_key);
            return;
        }

        if pressed
            && !(self.tab.focus == FocusTarget::Page
                && self
                    .tab
                    .terminal
                    .as_ref()
                    .is_some_and(TerminalSession::char_mode))
            && let Some(shortcut) = tabs::TabShortcut::of(&event.logical_key, self.modifiers)
        {
            self.swallowed_keys.insert(event.physical_key);
            if !event.repeat || shortcut.repeats() {
                self.run_tab_shortcut(shortcut);
            }
            return;
        }
        // The platform's context menu keys (the menu key, Shift+F10): a live
        // page fires `contextmenu` at its focused element as the key's
        // default action, which decides whether the menu shows.
        let menu_key = event.logical_key == WinitKey::Named(NamedKey::ContextMenu)
            || (event.logical_key == WinitKey::Named(NamedKey::F10)
                && self.modifiers.shift_key()
                && !self.modifiers.control_key()
                && !self.modifiers.alt_key());
        if pressed
            && !event.repeat
            && menu_key
            && matches!(self.tab.focus, FocusTarget::Page | FocusTarget::Form { .. })
            && self.context_menu_available()
        {
            self.request_page_context_menu(false, true);
            if self.context_menu.is_some() {
                return;
            }
        }
        if pressed
            && self.tab.terminal.is_none()
            && !self.modifiers.super_key()
            && let WinitKey::Character(character) = &event.logical_key
            && character.eq_ignore_ascii_case("b")
        {
            if self.modifiers.control_key() && !self.modifiers.alt_key() {
                self.bookmark_command("bookmark");
                return;
            }
            // Alt+Shift+B belongs to HTML access keys on a live page.
            if self.modifiers.alt_key()
                && !self.modifiers.control_key()
                && !(self.modifiers.shift_key()
                    && self.tab.browser.page_is_live()
                    && matches!(self.tab.focus, FocusTarget::Page | FocusTarget::Form { .. }))
            {
                self.bookmark_command("bookmarks");
                return;
            }
        }
        let remote_focus = self.tab.focus == FocusTarget::Page && self.tab.terminal.is_some();
        let command = self.modifiers.control_key() || self.modifiers.super_key();
        let local_shortcut =
            !remote_focus || self.modifiers.super_key() || self.modifiers.shift_key();
        if pressed
            && local_shortcut
            && command
            && let WinitKey::Character(character) = &event.logical_key
        {
            // Ctrl+L toggles COMMAND, as Tab and Ctrl+] do; opening it
            // shows the address.
            if character.eq_ignore_ascii_case("l") {
                self.toggle_command(true);
                return;
            }
            if character.eq_ignore_ascii_case("f") {
                if let Some(terminal) = &self.tab.terminal {
                    self.tab
                        .command
                        .set_text(&format!("find {}", terminal.view.terminal.search));
                    self.set_focus(FocusTarget::Command);
                    return;
                }
                self.tab.find.select_all();
                self.set_focus(FocusTarget::Find);
                return;
            }
            if character.eq_ignore_ascii_case("r") {
                self.dispatch(UserAction::Reload);
                return;
            }
            // Select-all of a page without a live Document; a live page
            // selects its own as the key's default action.
            if character.eq_ignore_ascii_case("a")
                && self.tab.focus == FocusTarget::Page
                && self.tab.terminal.is_none()
                && self.select_all_page_text()
            {
                return;
            }
            if character.eq_ignore_ascii_case("x") {
                self.copy(true);
                return;
            }
        }
        if pressed && !remote_focus {
            match (&event.logical_key, self.modifiers.alt_key()) {
                (WinitKey::Named(NamedKey::ArrowLeft), true) => {
                    self.dispatch(UserAction::Back);
                    return;
                }
                (WinitKey::Named(NamedKey::ArrowRight), true) => {
                    self.dispatch(UserAction::Forward);
                    return;
                }
                _ => {}
            }
        }

        let input = KeyInput {
            key: translate_key(&event.logical_key),
            code: match event.physical_key {
                winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::SuperLeft) => {
                    String::from("MetaLeft")
                }
                winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::SuperRight) => {
                    String::from("MetaRight")
                }
                winit::keyboard::PhysicalKey::Code(code) => format!("{code:?}"),
                _ => String::new(),
            },
            location: match event.location {
                winit::keyboard::KeyLocation::Standard => 0,
                winit::keyboard::KeyLocation::Left => 1,
                winit::keyboard::KeyLocation::Right => 2,
                winit::keyboard::KeyLocation::Numpad => 3,
            },
            state: if pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            },
            modifiers: translate_modifiers(self.modifiers),
            repeat: event.repeat,
            composing: self.composing,
        };
        let clipboard = if pressed && local_shortcut && command {
            match &input.key {
                Key::Character(key) if key.eq_ignore_ascii_case("c") => {
                    Some(ClipboardDefault::Copy)
                }
                Key::Character(key) if key.eq_ignore_ascii_case("v") => {
                    Some(ClipboardDefault::Paste)
                }
                _ => None,
            }
        } else {
            None
        };
        if let Some(action) = clipboard {
            if !self.live_page_has_clipboard_focus() {
                match action {
                    ClipboardDefault::Copy => self.copy(false),
                    ClipboardDefault::Paste => self.paste(),
                }
            } else if self.can_queue_form_input() {
                self.tab
                    .queued_form_input
                    .push_back(FormInput::Key(PendingPageKey {
                        form: None,
                        input,
                        text: None,
                        actor_default: false,
                        previewed: false,
                        clipboard: Some(action),
                    }));
                self.dispatch_next_form_input();
            } else {
                self.stop_current_page();
            }
            return;
        }
        if self.pointer_lock.is_some() {
            self.dispatch(UserAction::Key(input));
            return;
        }
        if self.tab.select_popup.is_some() && self.select_popup_key(&input, event.text.as_deref()) {
            return;
        }
        if pressed
            && !remote_focus
            && input.key == Key::Tab
            && !input.modifiers.control
            && !input.modifiers.meta
        {
            self.handle_tab_press(&input);
            return;
        }
        if pressed
            && input.modifiers.control
            && matches!(&input.key, Key::Character(text) if text == "]")
        {
            self.toggle_command(false);
            return;
        }
        if pressed && self.tab.focus == FocusTarget::Download {
            match &input.key {
                Key::ArrowLeft | Key::ArrowUp => {
                    self.tab.file_action_selected = (self.tab.file_action_selected + 2) % 3;
                    self.request_redraw();
                    return;
                }
                Key::ArrowRight | Key::ArrowDown => {
                    self.tab.file_action_selected = (self.tab.file_action_selected + 1) % 3;
                    self.request_redraw();
                    return;
                }
                Key::Enter => {
                    self.activate_file_action(self.tab.file_action_selected);
                    return;
                }
                Key::Character(text) if text.eq_ignore_ascii_case("s") => {
                    self.activate_file_action(0);
                    return;
                }
                Key::Character(text) if text.eq_ignore_ascii_case("o") => {
                    self.activate_file_action(1);
                    return;
                }
                Key::Character(text) if text.eq_ignore_ascii_case("c") => {
                    self.activate_file_action(2);
                    return;
                }
                Key::Escape => {
                    self.activate_file_action(2);
                    return;
                }
                _ => {}
            }
        }
        // HTML #close-requests: Escape is the close request. On a live page
        // the page runs the close request steps first (exiting fullscreen,
        // the Escape keydown, then its close watchers). When nothing there
        // consumes it the controller stops loading and keeps the page and its
        // scripts (`sync_close_requests`). Elsewhere, and in COMMAND or Find,
        // Escape stops loading; it never dismisses COMMAND. `kill` drops the
        // page. The Escape release still reaches the page as its keyup.
        if pressed && input.key == Key::Escape && self.tab.terminal.is_none() {
            if matches!(self.tab.focus, FocusTarget::Page | FocusTarget::Form { .. })
                && self.tab.browser.page_is_live()
                && !input.composing
            {
                self.dispatch(UserAction::CloseRequest(input.modifiers));
            } else {
                self.stop_current_page();
            }
            return;
        }
        if self.tab.focus == FocusTarget::Page
            && self.tab.terminal.is_none()
            && self.handle_gopherus_key(&input)
        {
            return;
        }
        if self.tab.focus == FocusTarget::Page
            && self.tab.terminal.is_none()
            && self.tab.browser.page_is_live()
        {
            // UI Events keydown/keyup target live DOM focus. Wait for cancellation before
            // running page scrolling/activation defaults; UA shortcuts above remain native.
            let pending = PendingPageKey {
                form: None,
                input: input.clone(),
                text: None,
                actor_default: false,
                previewed: false,
                clipboard: None,
            };
            if !self.tab.queued_form_input.is_empty() || self.clipboard_key_pending() {
                if self.can_queue_form_input() {
                    self.tab
                        .queued_form_input
                        .push_back(FormInput::Key(pending));
                    self.dispatch_next_form_input();
                } else {
                    self.stop_current_page();
                }
            } else {
                self.tab.pending_page_keys.push_back(pending);
                self.dispatch(UserAction::Key(input));
            }
            return;
        }
        if self.tab.focus == FocusTarget::Page
            && self.tab.terminal.is_none()
            && self.handle_http_scroll_key(&input)
        {
            return;
        }
        let edit_text = (pressed && !input.composing && !command && !input.modifiers.alt)
            .then(|| {
                event
                    .text
                    .as_ref()
                    .map(|s| s.chars().filter(|c| !c.is_control()).collect::<String>())
            })
            .flatten()
            .filter(|s| !s.is_empty());
        if self.dispatch_live_form_key(&input, edit_text) {
            return;
        }
        if pressed {
            let focus = self.tab.focus;
            match (focus, &input.key) {
                (FocusTarget::Find, Key::Enter) => {
                    self.advance_find(!input.modifiers.shift);
                    return;
                }
                (FocusTarget::Command, Key::Enter) => {
                    self.execute_command();
                    return;
                }
                (FocusTarget::Command, Key::ArrowUp | Key::ArrowDown) => {
                    if self.tab.gemini_input {
                        return;
                    }
                    let current = self.tab.command.text();
                    let recalled = if input.key == Key::ArrowUp {
                        self.command_history.up(&current)
                    } else {
                        self.command_history.down()
                    };
                    if let Some(recalled) = recalled {
                        self.tab.command.set_text(&recalled);
                    }
                    self.request_redraw();
                    return;
                }
                (FocusTarget::Form { form, field }, _)
                    if self
                        .tab
                        .page_layout
                        .as_ref()
                        .and_then(|page| page.document.forms.get(form))
                        .and_then(|form| form.fields.get(field))
                        .is_some_and(|control| matches!(control.kind, FieldKind::Select(_))) =>
                {
                    if self.select_key_default(form, field, &input) {
                        return;
                    }
                }
                (FocusTarget::Form { form, field }, _)
                    if self.tab.page_layout.as_ref().is_some_and(|page| {
                        page.document
                            .forms
                            .get(form)
                            .and_then(|form| form.fields.get(field))
                            .is_some_and(|control| matches!(control.kind, FieldKind::Range(_)))
                    }) =>
                {
                    self.static_range_key(form, field, &input);
                    return;
                }
                (FocusTarget::Form { form, field }, Key::ArrowUp | Key::ArrowDown)
                    if self
                        .tab
                        .page_layout
                        .as_ref()
                        .and_then(|page| page.document.forms.get(form))
                        .and_then(|form| form.fields.get(field))
                        .is_some_and(|control| control.kind == FieldKind::Number) =>
                {
                    self.step_number_control(
                        form,
                        field,
                        if input.key == Key::ArrowUp { 1 } else { -1 },
                    );
                    return;
                }
                (FocusTarget::Form { form, field }, Key::Enter) => {
                    let kind = self
                        .tab
                        .page_layout
                        .as_ref()
                        .and_then(|page| page.document.forms.get(form))
                        .and_then(|form| form.fields.get(field))
                        .map(|field| field.kind.clone());
                    match kind {
                        Some(FieldKind::Textarea) => {}
                        Some(FieldKind::Text | FieldKind::Number | FieldKind::Password) => {
                            self.finish_text_edit();
                            let submitter = self
                                .tab
                                .page_layout
                                .as_ref()
                                .and_then(|page| page.document.forms.get(form))
                                .and_then(|form| {
                                    form.fields
                                        .iter()
                                        .position(|field| field.kind == FieldKind::Submit)
                                });
                            self.submit_form(form, submitter);
                            return;
                        }
                        Some(_) => {
                            self.activate_form_control(form, field);
                            return;
                        }
                        None => {}
                    }
                }
                (FocusTarget::Form { form, field }, Key::Character(text)) if text == " " => {
                    let editable = self
                        .tab
                        .page_layout
                        .as_ref()
                        .and_then(|page| page.document.forms.get(form))
                        .and_then(|form| form.fields.get(field))
                        .is_some_and(|field| {
                            matches!(
                                field.kind,
                                FieldKind::Text
                                    | FieldKind::Number
                                    | FieldKind::Password
                                    | FieldKind::Textarea
                            )
                        });
                    if !editable {
                        self.activate_form_control(form, field);
                        return;
                    }
                }
                (FocusTarget::Page, Key::Enter) if self.tab.terminal.is_none() => {
                    if let Some(target) = self.tab.keyboard_target.clone() {
                        self.activate_page_hit(target);
                        return;
                    }
                }
                (_, Key::Escape)
                    if self
                        .tab
                        .terminal
                        .as_ref()
                        .is_some_and(|terminal| !terminal.char_mode()) =>
                {
                    self.open_command(false);
                    return;
                }
                // ESC is meaningful terminal input; leave it for the VT
                // keyboard encoder below.
                (_, Key::Escape) => {}
                _ => {}
            }
        }
        if remote_focus && let Some(terminal) = &mut self.tab.terminal {
            if input.composing {
                return;
            }
            if terminal
                .view
                .terminal
                .scroll_key(&input, terminal.connected)
            {
                self.request_redraw();
                return;
            }
            if !terminal.connected {
                self.tab
                    .browser
                    .set_status("Telnet connection is not ready. COMMAND: status / reconnect");
                return;
            }
            if terminal.char_mode() {
                let result = terminal.view.terminal.encode_key(&input).and_then(|bytes| {
                    if let Some(bytes) = bytes {
                        terminal.send_input(bytes)
                    } else {
                        Ok(())
                    }
                });
                if let Err(error) = result {
                    self.tab.browser.set_status(error);
                }
                self.request_redraw();
                return;
            }
            if terminal.edit_line_navigation(&input) {
                self.request_redraw();
                return;
            }
            if input.modifiers.control || input.key == Key::Tab || input.key == Key::Backspace {
                use trust::terminal::LineControl;
                let encoded = if input.key == Key::Tab && !input.modifiers.shift {
                    Ok(Some(vec![9]))
                } else {
                    terminal.view.terminal.encode_key(&input)
                };
                let result = encoded.and_then(|bytes| {
                    if let Some(bytes) = bytes {
                        match terminal.view.terminal.line_control(bytes) {
                            LineControl::EraseCharacter => {
                                let selection = terminal.line_editor.selection();
                                if selection.is_empty() {
                                    let start = trust::terminal::Terminal::previous_grapheme(
                                        &terminal.line_editor.text(),
                                        selection.end,
                                    );
                                    terminal.line_editor.select_byte_range(start, selection.end);
                                }
                                terminal.line_editor.delete_selection();
                            }
                            LineControl::EraseLine => terminal.line_editor.set_text(""),
                            LineControl::EraseWord => {
                                let text = terminal.line_editor.text();
                                let cursor = terminal.line_editor.selection().end;
                                let start = text[..cursor]
                                    .trim_end()
                                    .rfind(char::is_whitespace)
                                    .map_or(0, |byte| byte + 1);
                                terminal.line_editor.select_byte_range(start, cursor);
                                terminal.line_editor.delete_selection();
                            }
                            LineControl::Insert(text) => {
                                terminal.line_editor.replace_selection(&text)
                            }
                            LineControl::Send(bytes) => return terminal.send_input(bytes),
                        }
                        self.tab.session_history.detach();
                    }
                    Ok(())
                });
                if let Err(error) = result {
                    self.tab.browser.set_status(error);
                }
                self.request_redraw();
                return;
            }
            if pressed && !input.composing && matches!(input.key, Key::ArrowUp | Key::ArrowDown) {
                terminal.recall_line(input.key == Key::ArrowUp, &mut self.tab.session_history);
                self.request_redraw();
                return;
            }
        }
        let consumed = self
            .active_editor_mut()
            .is_some_and(|editor| editor.handle_key(&input));
        if consumed {
            if self.tab.focus == FocusTarget::Command {
                self.command_history.detach();
            }
            self.finish_text_edit();
            self.request_redraw();
            return;
        }
        if self.tab.focus == FocusTarget::Page
            && let Some(terminal) = &mut self.tab.terminal
            && pressed
            && input.key == Key::Enter
        {
            if let Err(error) = terminal.submit_line(&mut self.tab.session_history) {
                self.tab.browser.set_status(error);
            }
            self.request_redraw();
            return;
        }

        if pressed
            && !self.composing
            && !command
            && !self.modifiers.alt_key()
            && let Some(text) = &event.text
        {
            let text: String = text
                .chars()
                .filter(|character| !character.is_control())
                .collect();
            if !text.is_empty()
                && let Some(editor) = self.active_editor_mut()
            {
                editor.replace_selection(&text);
                if self.tab.focus == FocusTarget::Command {
                    self.command_history.detach();
                }
                self.finish_text_edit();
                self.request_redraw();
                return;
            }
        }
        // Keys consumed by browser chrome must not leak into the underlying document.
        if self.tab.focus == FocusTarget::Page && self.tab.terminal.is_none() {
            self.dispatch(UserAction::Key(input));
        }
    }

    fn handle_ime(&mut self, event: Ime) {
        if let Some(dialog) = self.tab.input_dialog.as_mut() {
            if let Ime::Commit(text) = event {
                self.composing = false;
                dialog.insert(&text);
                self.request_redraw();
            } else if matches!(event, Ime::Disabled) {
                self.composing = false;
            }
            return;
        }
        let action = match event {
            Ime::Enabled => {
                self.composing = false;
                ImeAction::Enabled
            }
            Ime::Preedit(text, cursor) => {
                self.composing = !text.is_empty();
                ImeAction::Preedit { text, cursor }
            }
            Ime::Commit(text) => {
                self.composing = false;
                ImeAction::Commit(text)
            }
            Ime::Disabled => {
                self.composing = false;
                ImeAction::Disabled
            }
        };
        if self.tab.browser.page_is_live()
            && matches!(self.tab.focus, FocusTarget::Form { .. })
            && self.tab.form_editor.is_some()
        {
            if !self.can_queue_form_input() {
                self.stop_current_page();
                return;
            }
            // Input Events 2 #input-event-order-during-composition. Process
            // the IME update after earlier edits have reconciled their native
            // preview. A whole-value edit from that preview could discard the
            // IME commit or overwrite script changes to the earlier keystrokes.
            self.tab.queued_form_input.push_back(FormInput::Ime(action));
            self.dispatch_next_form_input();
        } else {
            self.apply_ime_action(action);
        }
    }

    fn apply_ime_action(&mut self, action: ImeAction) {
        if let Some(editor) = self.active_editor_mut() {
            if editor.handle_ime(&action) {
                let composing = editor.is_composing();
                self.finish_text_edit_as(None, composing);
            }
        } else if let ImeAction::Commit(text) = &action
            && self.tab.focus == FocusTarget::Page
            && let Some(terminal) = &mut self.tab.terminal
        {
            let result = terminal
                .view
                .terminal
                .encoding
                .encode(text)
                .and_then(|bytes| terminal.send_input(bytes));
            if let Err(error) = result {
                self.tab.browser.set_status(error);
            }
        }
        if self.tab.terminal.is_none() || self.tab.focus != FocusTarget::Page {
            self.dispatch(UserAction::Ime(action));
        }
        self.update_ime_cursor_area();
        self.request_redraw();
    }

    /// Publish the editor caret after scene composition. The scoped painter
    /// already resolved the page's transforms, scroll offsets and clips, so
    /// this needs no second layout or shaping pass.
    fn update_scoped_ime_cursor_area(&mut self, area: CssRect) {
        let key = (self.tab.id, self.tab.browser.document_generation(), area);
        if self.scoped_ime_cursor != Some(key)
            && let Some(window) = &self.window
        {
            window.set_ime_cursor_area(
                LogicalPosition::new(f64::from(area.x), f64::from(area.y)),
                LogicalSize::new(
                    f64::from(area.width.max(1.0)),
                    f64::from(area.height.max(1.0)),
                ),
            );
            self.scoped_ime_cursor = Some(key);
        }
    }

    fn update_ime_cursor_area(&mut self) {
        // This fallback can publish a different rectangle; the next scoped
        // paint must republish its own caret even when its geometry is equal.
        self.scoped_ime_cursor = None;
        self.sync_focused_form_style();
        if self.tab.focus == FocusTarget::Page
            && let Some(terminal) = &mut self.tab.terminal
            && terminal.connected
            && !terminal.char_mode()
            && let Some(scene) = &self.scene
        {
            terminal.line_input.update(
                &mut terminal.line_editor,
                trust::terminal_view::terminal_input_rect(scene.content_viewport),
                terminal.view.terminal.remote_echo(),
            );
            if let (Some(window), Some(area)) = (&self.window, terminal.line_input.ime_area()) {
                window.set_ime_cursor_area(
                    LogicalPosition::new(f64::from(area.x), f64::from(area.y)),
                    LogicalSize::new(f64::from(area.width), f64::from(area.height)),
                );
            }
            return;
        }
        if let FocusTarget::Form { form, field } = self.tab.focus
            && let (Some(page), Some(scene), Some(editor), Some(window)) = (
                &self.tab.page_layout,
                &self.scene,
                &mut self.tab.form_editor,
                &self.window,
            )
            && let Some((&node, _)) = page
                .document
                .controls
                .iter()
                .find(|(_, indices)| **indices == (form, field))
            && let (Some(bounds), Some(presentation)) = (
                page.layout.boxes.get(&node),
                page.document.rich_editors.get(&node),
            )
            && presentation.native_input.is_some()
        {
            let line = editor
                .line_layout(page.document.forms[form].fields[field].kind == FieldKind::Password);
            let area = line.caret.unwrap_or(line.ime);
            if let Some(rect) = trust::render::input_editor_ime_area(&scene.primitives, node, area)
            {
                window.set_ime_cursor_area(
                    LogicalPosition::new(f64::from(rect.x), f64::from(rect.y)),
                    LogicalSize::new(f64::from(rect.width), f64::from(rect.height)),
                );
                return;
            }

            window.set_ime_cursor_area(
                LogicalPosition::new(
                    f64::from(
                        scene.content_viewport.x
                            + bounds.left as f32
                            + presentation.origin.x
                            + area.x
                            - self.tab.browser.interaction().scroll.x
                            - self.tab.form_scroll_x,
                    ),
                    f64::from(
                        scene.content_viewport.y
                            + bounds.top as f32
                            + presentation.origin.y
                            + area.y
                            - self.tab.browser.interaction().scroll.y,
                    ),
                ),
                LogicalSize::new(f64::from(area.width), f64::from(area.height)),
            );
            return;
        }
        let focus = self.tab.focus;
        let Some(editor) = self.active_editor_mut() else {
            return;
        };
        let (_, caret, ime) = editor.geometry();
        let area = caret.unwrap_or(ime);
        let origin = match focus {
            FocusTarget::Command => {
                let editor = CommandPanelGeometry::new(self.metrics.css).editor;
                CssPoint::new(editor.x, editor.y)
            }
            FocusTarget::Find => self
                .scene
                .as_ref()
                .map(|scene| {
                    CssPoint::new(
                        76.0,
                        scene.content_viewport.y + scene.content_viewport.height + 13.0,
                    )
                })
                .unwrap_or_default(),
            FocusTarget::Download => CssPoint::default(),
            FocusTarget::Form { form, field } => self
                .tab
                .page_layout
                .as_ref()
                .and_then(|page| {
                    page.document
                        .controls
                        .iter()
                        .find_map(|(node, indices)| (*indices == (form, field)).then_some(node))
                        .and_then(|node| {
                            let bounds = page.layout.boxes.get(node)?;
                            let inset = page
                                .document
                                .rich_editors
                                .get(node)
                                .filter(|p| p.textarea.is_some())
                                .map_or(CssPoint::default(), |p| p.painted_origin());
                            Some((bounds, inset))
                        })
                })
                .and_then(|(bounds, inset)| {
                    self.scene.as_ref().map(|scene| {
                        CssPoint::new(
                            scene.content_viewport.x + bounds.left as f32 + inset.x
                                - self.tab.browser.interaction().scroll.x,
                            scene.content_viewport.y + bounds.top as f32 + inset.y
                                - self.tab.browser.interaction().scroll.y,
                        )
                    })
                })
                .unwrap_or(self.pointer),
            FocusTarget::Page => self
                .scene
                .as_ref()
                .map(|scene| {
                    CssPoint::new(
                        scene.content_viewport.x + 8.0,
                        scene.content_viewport.y + scene.content_viewport.height - 30.0,
                    )
                })
                .unwrap_or_default(),
        };
        if let Some(window) = &self.window {
            window.set_ime_cursor_area(
                LogicalPosition::new(f64::from(origin.x + area.x), f64::from(origin.y + area.y)),
                LogicalSize::new(
                    f64::from(area.width.max(1.0)),
                    f64::from(area.height.max(1.0)),
                ),
            );
        }
    }

    fn gopher_information(&mut self, page: bool) {
        let selected = self
            .tab
            .protocol_page
            .as_ref()
            .and_then(ProtocolPageCache::selected_link);
        let current = self.tab.browser.current_page().map(|page| page.target());
        match trust::gopher::information_target(selected, current, page) {
            Ok(link) => {
                self.close_command();
                self.activate_link(link);
            }
            Err(error) => self.tab.browser.set_status(error),
        }
        self.request_redraw();
    }

    fn bookmark_command(&mut self, command: &str) {
        let current = if let Some(terminal) = &self.tab.terminal {
            trust::gopher::absolute_link(&terminal.address)
                .map(|link| (link, terminal.address.clone()))
        } else {
            self.tab.browser.current_page().map(|page| {
                let title = self
                    .tab
                    .protocol_page
                    .as_ref()
                    .map(|cache| trust::bookmarks::suggested_title(&cache.document))
                    .unwrap_or_else(|| page.target().to_string());
                (page.target().clone(), title)
            })
        };
        let selected = self
            .tab
            .protocol_page
            .as_ref()
            .and_then(|cache| {
                cache.selected_link().map(|link| {
                    let title = cache
                        .selected
                        .and_then(|i| cache.document.lines.get(i))
                        .map(|l| l.text.clone())
                        .unwrap_or_else(|| link.to_string());
                    (link.clone(), title)
                })
            })
            .or_else(|| {
                trust::gopher::absolute_link(&self.tab.link_preview).map(|link| {
                    let title = link.to_string();
                    (link, title)
                })
            });
        let context = trust::bookmarks::Context { current, selected };
        let result = trust::bookmarks::operation(command, &context).and_then(|operation| {
            if let trust::bookmarks::Operation::List(filter) = &operation {
                self.tab.bookmark_filter = filter.clone();
            }
            if self.bookmarks.is_none() {
                let proxy = self.event_proxy.clone();
                self.bookmarks = Some(trust::bookmarks::Worker::start(
                    &self.runtime,
                    move |completion| {
                        let _ = proxy.send_event(DesktopEvent::Bookmarks(completion));
                    },
                ));
            }
            self.bookmarks.as_ref().unwrap().submit(operation)
        });
        self.tab.browser.set_status(match result {
            Ok(()) => "Updating bookmarks…".into(),
            Err(e) => e,
        });
        self.request_redraw();
    }

    fn on_bookmark(&mut self, completion: trust::bookmarks::Completion) {
        match completion.result {
            // The store's answer for the context menu: no status message.
            Ok(trust::bookmarks::Outcome {
                lookup: Some((address, ids)),
                ..
            }) => {
                self.page_bookmark_answer(address, ids);
                return;
            }
            Ok(outcome) => {
                // A change: what the menu offers for the page may follow.
                self.refresh_page_bookmark();
                if let Some(source) = outcome.listing {
                    if self.tab.terminal.is_some() {
                        self.tab.bookmark_terminal = self.tab.terminal.take();
                    }
                    self.open_internal_page("about:bookmarks", source.into_bytes());
                    self.close_command();
                } else if self.tab.browser.snapshot().address == "about:bookmarks"
                    && let Some(worker) = &self.bookmarks
                {
                    let _ = worker.submit(trust::bookmarks::Operation::List(
                        self.tab.bookmark_filter.clone(),
                    ));
                }
                self.tab.browser.set_status(outcome.message);
            }
            Err(error) => self.tab.browser.set_status(error),
        }
        self.request_redraw();
    }

    fn gemini_heading(&mut self, which: &str) {
        self.tab.browser.reply_view_action("outline", Some(false));
        let Some(page) = self.tab.browser.current_page() else {
            return;
        };
        let Some(doc) = trust::render::documents::document(page) else {
            return;
        };
        let Some(view) = &doc.gemini else {
            self.tab
                .browser
                .set_status("Heading navigation applies to Gemini.");
            return;
        };
        let layout =
            trust::render::documents::paint_doc_selected(&doc, self.browser_viewport().width, None);
        let current = layout
            .lines
            .iter()
            .rposition(|l| l.rect.y <= self.tab.browser.interaction().scroll.y + 1.0)
            .unwrap_or(0);
        match trust::gemini::heading_row(view, current, which) {
            Ok(row) => {
                if let Some(line) = layout.lines.get(row) {
                    self.dispatch(UserAction::SetViewportScroll(CssPoint::new(
                        0.0,
                        line.rect.y,
                    )));
                }
            }
            Err(error) => self.tab.browser.set_status(error),
        }
        self.request_redraw();
    }

    fn execute_command(&mut self) {
        let line = self.tab.command.text();
        if self.tab.gemini_input {
            self.tab.command.set_text("");
            let asked = self.tab.browser.prompt().cloned();
            self.tab.browser.submit_prompt(&line);
            if let Some(prompt) = self.tab.browser.prompt() {
                // The next question starts from its own prefill; a refused
                // answer stays for correction, unless it was a secret.
                if Some(prompt) != asked.as_ref() {
                    let initial = prompt.initial.clone();
                    self.tab.command.set_text(&initial);
                } else if !prompt.sensitive {
                    self.tab.command.set_text(&line);
                }
            }
            if self.tab.browser.prompt().is_none() {
                self.tab.gemini_input = false;
                self.set_focus(FocusTarget::Page);
            }
            self.request_redraw();
            return;
        }
        if let Some(base) = self.tab.gopher_query.take() {
            match base.with_query(&line) {
                Ok(url) => {
                    self.close_command();
                    self.navigate(url.to_string());
                }
                Err(error) => self.tab.browser.set_status(error),
            }
            return;
        }
        let command = line.trim();
        self.command_history.push(command);
        if let Some(terminal) = &mut self.tab.terminal {
            terminal.view.terminal.report = None;
            if let Some(result) = terminal.view.terminal.control(command, terminal.connected) {
                match result {
                    Err(error) => self.tab.browser.set_status(error),
                    Ok(trust::terminal::Control::Message(message)) => {
                        self.tab.browser.set_status(message)
                    }
                    Ok(trust::terminal::Control::Send(command, message)) => {
                        self.tab.browser.set_status(
                            terminal
                                .handle
                                .commands
                                .try_send(command)
                                .map_or_else(|error| error.to_string(), |_| message),
                        );
                    }
                    Ok(trust::terminal::Control::Copy(text)) => {
                        self.tab.browser.set_status(match self.clipboard.as_mut() {
                            Some(clipboard) => clipboard.set_text(text).map_or_else(
                                |error| format!("Clipboard: {error}"),
                                |_| "Terminal text copied".into(),
                            ),
                            None => "Clipboard unavailable".into(),
                        });
                    }
                    Ok(trust::terminal::Control::Reconnect) => {
                        let address = terminal.address.clone();
                        let draft = terminal.line_editor.text();
                        let encoding = terminal.view.terminal.encoding;
                        let input_mode = terminal.view.terminal.input_mode;
                        let crlf = terminal.view.terminal.crlf;
                        self.navigate(address);
                        if let Some(terminal) = &mut self.tab.terminal {
                            terminal.line_editor.set_text(&draft);
                            terminal.view.terminal.encoding = encoding;
                            terminal.view.terminal.input_mode = input_mode;
                            terminal.view.terminal.crlf = crlf;
                        }
                    }
                    Ok(trust::terminal::Control::Close) => {
                        let _ = terminal
                            .handle
                            .commands
                            .try_send(trust::telnet::Command::Close);
                        terminal.connected = false;
                        terminal.view.terminal.reset_negotiation();
                        self.tab
                            .browser
                            .set_status("Connection closed. COMMAND: reconnect");
                    }
                }
                if self
                    .tab
                    .terminal
                    .as_ref()
                    .is_none_or(|terminal| terminal.view.terminal.report.is_none())
                {
                    self.close_command();
                }
                self.request_redraw();
                return;
            }
        }
        let mut parts = command.split_whitespace();
        let verb = parts.next().unwrap_or("").to_ascii_lowercase();
        match verb.as_str() {
            "" => self.close_command(),
            "bookmark" | "bookmarks" => {
                self.bookmark_command(command);
                self.close_command();
            }
            "q" | "quit" | "exit" => self.app_requests.push(AppRequest::Quit),
            "back" => {
                self.close_command();
                self.dispatch(UserAction::Back);
            }
            "forward" => {
                self.close_command();
                self.dispatch(UserAction::Forward);
            }
            "reload" => {
                self.close_command();
                self.dispatch(UserAction::Reload);
            }
            "stop" => self.stop_current_page(),
            "kill" => self.kill_current_page(),
            "close" | "c" => {
                if let Some(terminal) = self.tab.terminal.take() {
                    let _ = terminal
                        .handle
                        .commands
                        .try_send(trust::telnet::Command::Close);
                    self.tab.browser.set_status("Terminal connection closed.");
                } else {
                    self.tab
                        .browser
                        .set_status("No terminal connection to close.");
                }
            }
            "open" | "o" => {
                let rest = command
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, rest)| rest.trim_start());
                if self.navigate_local_input(rest) {
                    return;
                }
                let Some(target) = parts.next() else {
                    self.tab.browser.set_status("usage: open <host|url> [port]");
                    return;
                };
                let port = match parts.next() {
                    Some(value) => match trust::command::parse_port(value) {
                        Some(port) => Some(port),
                        None => {
                            self.tab
                                .browser
                                .set_status(format!("bad port or service name: {value}"));
                            return;
                        }
                    },
                    None => None,
                };
                let target = command_target(target, port);
                self.close_command();
                self.navigate(target);
            }
            "post" => {
                let Some(target) = parts.next() else {
                    self.tab.browser.set_status("usage: post <url> [body]");
                    return;
                };
                let Some(url) = trust::http::parse_url(target) else {
                    self.tab.browser.set_status("post needs an http(s):// URL");
                    return;
                };
                let body = parts.collect::<Vec<_>>().join(" ");
                self.close_command();
                let outcome = self.tab.browser.post(url, body);
                if outcome.loading_retired {
                    self.retire_page_loading();
                }
                self.tab.keyboard_target = None;
                self.request_redraw();
            }
            "find" => {
                self.tab.find.set_text(&parts.collect::<Vec<_>>().join(" "));
                self.tab.find.select_all();
                self.set_focus(FocusTarget::Find);
            }
            "set" => match (parts.next(), parts.next()) {
                (Some("encoding"), Some("cp437")) => {
                    if let Some(terminal) = &mut self.tab.terminal {
                        terminal.view.terminal.encoding = trust::terminal_view::Encoding::Cp437;
                        self.tab.browser.set_status("Terminal encoding: CP437");
                    } else {
                        self.tab
                            .browser
                            .set_status("CP437 applies to a Telnet session.");
                    }
                }
                (Some("encoding"), Some("utf8" | "utf-8")) => {
                    if let Some(terminal) = &mut self.tab.terminal {
                        terminal.view.terminal.encoding = trust::terminal_view::Encoding::Utf8;
                        self.tab.browser.set_status("Terminal encoding: UTF-8");
                    } else {
                        self.tab
                            .browser
                            .set_status("UTF-8 is already the page encoding path.");
                    }
                }
                (Some("referrer"), value) => {
                    self.tab.browser.set_status(trust::command::set_referrer_limit(value));
                }
                (Some("cookies"), Some("on")) => {
                    self.tab.browser.set_cookies_enabled(true);
                }
                (Some("cookies"), Some("off")) => {
                    self.tab.browser.set_cookies_enabled(false);
                }
                (Some("borders"), Some("on")) => {
                    trust::layout2::set_borders_enabled(true);
                    self.relayout_cached_page();
                    self.tab.browser.set_status("CSS borders enabled.");
                }
                (Some("borders"), Some("off")) => {
                    trust::layout2::set_borders_enabled(false);
                    self.relayout_cached_page();
                    self.tab.browser.set_status("CSS borders disabled.");
                }
                _ => self.tab.browser.set_status(
                    "usage: set encoding cp437|utf8 · set cookies on|off · set referrer standard|strict|same-origin|off · set borders on|off",
                ),
            },
            "status" | "st" => {
                let report = self.desktop_status_page();
                self.close_command();
                self.open_internal_page("about:status", report);
            }
            "help" | "?" => {
                self.close_command();
                self.open_internal_page(
                    "about:help",
                    trust::command::HELP_PAGE.as_bytes().to_vec(),
                );
            }
            "gemini-help" => {
                self.close_command();
                self.open_internal_page("about:gemini", trust::gemini::HELP.as_bytes().to_vec());
            }
            "certificates" | "identities" => {
                self.close_command();
                self.tab
                    .browser
                    .open_certificates(trust::gemini::security::MANAGER);
                self.request_redraw();
            }
            "dict-auth" => {
                let arguments = command
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, s)| s);
                self.close_command();
                self.tab.browser.dict_auth_command(arguments);
                self.request_redraw();
            }
            "identity" => {
                let arguments = command
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, s)| s);
                self.close_command();
                self.tab.browser.identity_command(arguments);
                self.request_redraw();
            }
            "outline" => {
                self.close_command();
                self.tab.browser.reply_view_action("outline", None);
                self.request_redraw();
            }
            "heading" => {
                self.close_command();
                self.gemini_heading(parts.next().unwrap_or("next"));
            }
            "gemini-width" => {
                self.close_command();
                self.tab
                    .browser
                    .gemini_width(parts.next().and_then(|v| v.parse().ok()).unwrap_or(0));
                self.request_redraw();
            }
            "gemini-alt" => {
                let value = match parts.next() {
                    None => None,
                    Some("on") => Some(true),
                    Some("off") => Some(false),
                    _ => {
                        self.tab.browser.set_status("usage: gemini-alt [on|off]");
                        return;
                    }
                };
                self.close_command();
                self.tab.browser.reply_view_action("alt", value);
                self.request_redraw();
            }
            "gopher-info" => match (parts.next(), parts.next()) {
                (None, None) => self.gopher_information(false),
                (Some("page"), None) => self.gopher_information(true),
                _ => self.tab.browser.set_status("usage: gopher-info [page]"),
            },
            "wrap" | "changes" => {
                let action = verb.as_str();
                let enabled = match parts.next() {
                    None => None,
                    Some("on") => Some(true),
                    Some("off") => Some(false),
                    _ => {
                        self.tab
                            .browser
                            .set_status(format!("usage: {action} [on|off]"));
                        return;
                    }
                };
                self.close_command();
                if !self.tab.browser.reply_view_action(action, enabled) {
                    self.tab.browser
                        .set_status("Wrap applies to Finger, WHOIS, RDAP and DICT; changes applies to Finger and WHOIS.");
                }
                self.request_redraw();
            }
            "rdap" => {
                let current =
                    self.tab
                        .browser
                        .current_page()
                        .and_then(|page| match page.target() {
                            Link::OneShot(url) if url.scheme == trust::oneshot::Scheme::Whois => {
                                Some(url.query.as_str())
                            }
                            _ => None,
                        });
                match trust::rdap::command_target(
                    command.trim_start().get(4..).unwrap_or(""),
                    current,
                ) {
                    Ok(link) => {
                        self.close_command();
                        self.activate_link(link);
                    }
                    Err(error) => self.tab.browser.set_status(error),
                }
            }
            "encoding" => {
                let encoding = match parts.next() {
                    None => None,
                    Some(value) => match trust::whois::Encoding::parse(value) {
                        Some(encoding) => Some(encoding),
                        None => {
                            self.tab
                                .browser
                                .set_status("usage: encoding [auto|utf8|latin1]");
                            return;
                        }
                    },
                };
                self.close_command();
                if !self.tab.browser.whois_encoding(encoding) {
                    self.tab
                        .browser
                        .set_status("Encoding controls apply to WHOIS replies.");
                }
                self.request_redraw();
            }
            "save" => {
                let server = match parts.next() {
                    None => None,
                    Some(value) => match value.parse::<usize>() {
                        Ok(index) => Some(index),
                        Err(_) => {
                            self.tab.browser.set_status("usage: save [server-number]");
                            return;
                        }
                    },
                };
                self.close_command();
                if !self.tab.browser.offer_whois_export(server) {
                    self.tab
                        .browser
                        .set_status("Save applies to WHOIS, RDAP and DICT replies.");
                }
                if self.tab.browser.download_offer().is_some() {
                    self.set_focus(FocusTarget::Download);
                }
                self.request_redraw();
            }
            "finger" | "f" => {
                let Some(url) = parts.next().and_then(trust::finger::command_target) else {
                    self.tab
                        .browser
                        .set_status("usage: finger [user]@<host>[:port]");
                    return;
                };
                self.close_command();
                self.navigate(url.to_string());
            }
            "whois" => {
                match trust::whois::command_target(command.trim_start().get(5..).unwrap_or("")) {
                    Ok(url) => {
                        self.close_command();
                        self.navigate(url.to_string());
                    }
                    Err(error) => self.tab.browser.set_status(error),
                }
            }
            "dict" | "define" => {
                let arguments = command
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, s)| s);
                match trust::dict::command_target(arguments) {
                    Ok(target) => {
                        self.close_command();
                        self.navigate(target.to_string());
                    }
                    Err(error) => self.tab.browser.set_status(error),
                }
            }
            "dict-filter" => {
                let filter = command
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, s)| s);
                if !self.tab.browser.dict_filter(filter) {
                    self.tab
                        .browser
                        .set_status("Filter applies to dictionary pages.");
                }
                self.close_command();
                self.request_redraw();
            }
            _ if trust::command::looks_like_address(&verb) => {
                if self.navigate_local_input(command) {
                    return;
                }
                let target = match parts.next() {
                    Some(value) => match trust::command::parse_port(value) {
                        Some(port) => command_target(&verb, Some(port)),
                        None => {
                            self.tab
                                .browser
                                .set_status(format!("bad port or service name: {value}"));
                            return;
                        }
                    },
                    None => command.to_string(),
                };
                self.close_command();
                self.navigate(target);
            }
            _ => {
                if self.navigate_local_input(command) {
                    return;
                }
                let target = trust::command::search_url(command);
                self.close_command();
                self.navigate(target);
            }
        }
    }

    fn navigate_local_input(&mut self, input: &str) -> bool {
        match trust::file::url_from_input(input) {
            Ok(Some(url)) => {
                self.close_command();
                self.navigate(url.to_string());
            }
            Ok(None) => return false,
            Err(error) => self.tab.browser.set_status(error),
        }
        true
    }

    fn open_internal_page(&mut self, address: &str, source: Vec<u8>) {
        let outcome = self
            .tab
            .browser
            .open_internal_gemtext(address.to_string(), source);
        if outcome.loading_retired {
            self.retire_page_loading();
        }
        self.tab.keyboard_target = None;
        self.request_redraw();
    }

    fn desktop_status_page(&self) -> Vec<u8> {
        let snapshot = self.tab.browser.snapshot();
        let renderer = self
            .renderer
            .as_ref()
            .map(|renderer| renderer.kind().name())
            .unwrap_or("uninitialized");
        format!(
            "# TRust status\n\n```\nAddress: {address}\nState: {status}\nRenderer: {renderer}\nViewport: {vw:.0} × {vh:.0} CSS px\nDevice scale: {scale:.2}\nScroll: {sx:.0}, {sy:.0} CSS px\n{privacy}\n{paths}\n```\n",
            privacy = trust::command::privacy_status(),
            paths = trust::storage::Paths::discover().map(|p| p.report()).unwrap_or_else(|e| e),
            address = snapshot.address,
            status = snapshot.status,
            vw = self.browser_viewport().width,
            vh = self.browser_viewport().height,
            scale = self.metrics.scale_factor.get(),
            sx = self.tab.browser.interaction().scroll.x,
            sy = self.tab.browser.interaction().scroll.y,
        )
        .into_bytes()
    }

    // UI Events #event-type-keydown (8c1b809, sections/event-keyboardevent.txt:
    // 708–720) makes focus transfer the cancelable default of Tab. Give live
    // editors the same opportunity to handle it as sliders. HTML §6.6.5
    // permits focus to enter UA controls, which TRust uses for COMMAND.
    fn handle_tab_press(&mut self, input: &KeyInput) {
        if self.tab.focus == FocusTarget::Command {
            self.close_command();
        } else if self.focused_range()
            || tab_keeps_document_focus(self.tab.focus, self.tab.form_editor.is_some())
        {
            if !self.dispatch_live_form_key(input, None) {
                self.focus_next(input.modifiers.shift);
            }
        } else {
            self.open_command(false);
        }
    }

    fn focus_next(&mut self, reverse: bool) {
        let Some(scene) = &self.scene else {
            self.set_focus(FocusTarget::Page);
            return;
        };
        let mut controls = self.tab.page_layout.as_ref().map_or_else(Vec::new, |page| {
            scene.ordered_focus_hits(&page.document.focus_order)
        });
        if self
            .tab
            .page_layout
            .as_ref()
            .is_some_and(|page| page.document.direct_actor_nodes)
        {
            for target in &mut controls {
                target.actor = Some(target.node);
            }
        }
        if reverse {
            controls.reverse();
        }
        if controls.is_empty() {
            self.finish_text_edit();
            self.set_focus(FocusTarget::Page);
            return;
        }
        let current = self
            .tab
            .keyboard_target
            .as_ref()
            .and_then(|current| {
                // One area may have several shapes on different images.
                // Prefer the current occurrence before falling back to the
                // DOM identity after a layout change.
                controls
                    .iter()
                    .position(|candidate| {
                        candidate.rect == current.rect && same_page_target(candidate, current)
                    })
                    .or_else(|| {
                        controls
                            .iter()
                            .position(|candidate| same_page_target(candidate, current))
                    })
            })
            .or_else(|| {
                let FocusTarget::Form { form, field } = self.tab.focus else {
                    return None;
                };
                controls.iter().position(|candidate| {
                    self.form_target_for_hit(candidate) == Some((form, field))
                })
            })
            .map_or(0, |index| index + 1);
        let target = controls[current % controls.len()].clone();
        if let Some((form, field)) = self.form_target_for_hit(&target) {
            self.tab.keyboard_target = None;
            // Sequential navigation indicates the control's focus.
            let actor = self
                .tab
                .page_layout
                .as_ref()
                .and_then(|page| page.document.forms.get(form))
                .and_then(|form| form.fields.get(field))
                .and_then(|control| control.live_node);
            if actor.is_some() && self.tab.focus != (FocusTarget::Form { form, field }) {
                self.tab
                    .browser
                    .handle_action(UserAction::KeyboardFocus { actor });
            }
            self.focus_form(form, field);
            return;
        }
        self.finish_text_edit();
        self.set_focus(FocusTarget::Page);
        self.scroll_page_target_into_view(target.node, target.rect);
        self.tab.link_preview = target
            .link
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        self.tab.browser.handle_action(UserAction::KeyboardFocus {
            actor: target.actor,
        });
        self.tab.keyboard_target = Some(target);
        self.request_redraw();
    }

    /// Resolve a graphical hit to the nearest native form control. A real
    /// control may produce both a border-box hit and an inline label/glyph
    /// hit; either must enter the same form interaction path. The terminal
    /// adapter already carries `Link::Form` on its item, while the graphical
    /// border-box hit intentionally carries only the canonical actor node.
    fn form_target_for_hit(&self, hit: &trust::render::PageHit) -> Option<(usize, usize)> {
        let page = self.tab.page_layout.as_ref()?;
        form_target_for_node(hit.node, &page.document.controls, &page.document.parents)
    }

    fn scroll_page_target_into_view(&mut self, node: usize, rect: CssRect) {
        self.cancel_heart_glide();
        let Some(scene) = &self.scene else { return };
        let nested = scene
            .page_scroll_containers
            .iter()
            .rev()
            .find(|container| {
                if container.node == node
                    || !self.tab.page_layout.as_ref().is_some_and(|page| {
                        page.layout.boxes.contains_key(&node)
                            && page.document.is_inclusive_ancestor(container.node, node)
                    })
                {
                    return false;
                }
                let x = rect.x - container.viewport.x + container.offset.x;
                let y = rect.y - container.viewport.y + container.offset.y;
                x + rect.width > 0.0
                    && y + rect.height > 0.0
                    && x < container.content.width
                    && y < container.content.height
            })
            .cloned();
        if let Some(container) = &nested {
            let mut top = container.offset.y;
            let mut left = container.offset.x;
            if rect.y < container.viewport.y {
                top -= container.viewport.y - rect.y;
            } else if rect.y + rect.height > container.viewport.y + container.viewport.height {
                top += rect.y + rect.height - container.viewport.y - container.viewport.height;
            }
            if rect.x < container.viewport.x {
                left -= container.viewport.x - rect.x;
            } else if rect.x + rect.width > container.viewport.x + container.viewport.width {
                left += rect.x + rect.width - container.viewport.x - container.viewport.width;
            }
            let clamped = container.clamp_offset(CssPoint::new(left, top));
            top = clamped.y;
            left = clamped.x;
            if (top - container.offset.y).abs() > f32::EPSILON
                || (left - container.offset.x).abs() > f32::EPSILON
            {
                self.dispatch(UserAction::SetNestedScroll {
                    actor: container.actor,
                    top,
                    left,
                });
                self.relayout_cached_page();
            }
        }
        let rect = nested.map_or(rect, |container| container.viewport);
        let Some(scene) = &self.scene else { return };
        let viewport = scene.content_viewport;
        let current = self.tab.browser.interaction().scroll;
        let y = if rect.y < viewport.y {
            current.y - (viewport.y - rect.y)
        } else if rect.y + rect.height > viewport.y + viewport.height {
            current.y + (rect.y + rect.height - viewport.y - viewport.height)
        } else {
            current.y
        };
        if (y - current.y).abs() > f32::EPSILON {
            self.dispatch(UserAction::SetViewportScroll(CssPoint::new(
                current.x,
                y.max(0.0),
            )));
        }
    }

    fn focus_form(&mut self, form: usize, field: usize) {
        if self.tab.focus == (FocusTarget::Form { form, field }) && self.tab.form_editor.is_some() {
            return;
        }
        self.finish_text_edit();
        let actor = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form))
            .and_then(|form| form.fields.get(field))
            .and_then(|control| control.live_node);
        self.dispatch(UserAction::PageFocus { actor });
        self.present_form_focus(form, field);
    }

    fn present_form_focus(&mut self, form: usize, field: usize) {
        if self.tab.focus == (FocusTarget::Form { form, field }) && self.tab.form_editor.is_some() {
            return;
        }
        let Some(control) = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form))
            .and_then(|form| form.fields.get(field))
            .cloned()
        else {
            return;
        };
        let presentation = self.tab.page_layout.as_ref().and_then(|page| {
            page.document.controls.iter().find_map(|(node, indices)| {
                (*indices == (form, field))
                    .then(|| page.document.rich_editors.get(node))
                    .flatten()
            })
        });
        self.tab.form_editor = match control.kind {
            FieldKind::Text | FieldKind::Number | FieldKind::Password | FieldKind::Textarea => {
                Some(TextEditor::new(
                    control.editing_value(),
                    &presentation.map_or_else(TextStyle::default, |p| p.style.clone()),
                    presentation.map_or(360.0, |p| p.width),
                    control.kind == FieldKind::Textarea,
                ))
            }
            _ => None,
        };
        self.tab.form_scroll_x = 0.0;
        self.tab.textarea_reveal = None;
        self.set_focus(FocusTarget::Form { form, field });
        self.sync_focused_form();
        self.scroll_control_into_view(form, field);
    }

    fn activate_form_control(&mut self, form: usize, field: usize) {
        if self.static_input_picker(form, field, false) {
            return;
        }
        let Some(control) = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form))
            .and_then(|form| form.fields.get(field))
            .filter(|control| !control.disabled)
            .cloned()
        else {
            return;
        };
        if !matches!(
            control.kind,
            FieldKind::Text
                | FieldKind::Number
                | FieldKind::Password
                | FieldKind::Textarea
                | FieldKind::Range(_)
                | FieldKind::Hidden
        ) {
            self.tab.form_editor = None;
            self.set_focus(FocusTarget::Form { form, field });
        }
        // DOM #dispatching-events / HTML #the-input-element: native checkbox
        // and radio activation is a click, with tentative checkedness and
        // cancellation handled by the page actor. SetValue is an edit command;
        // using it here lost pointer coordinates/trust and ignored cancellation.
        if matches!(control.kind, FieldKind::Checkbox | FieldKind::Radio)
            && self.tab.browser.page_is_live()
            && let Some(node) = control.live_node
        {
            self.dispatch(UserAction::Activate(Link::JsClick {
                node,
                href: String::new(),
            }));
            return;
        }
        match control.kind {
            FieldKind::Text | FieldKind::Number | FieldKind::Password | FieldKind::Textarea => {
                self.focus_form(form, field);
                self.position_form_caret(form, field);
            }
            FieldKind::Picker => {
                if let Some(node) = control.live_node
                    && self.tab.browser.page_is_live()
                {
                    self.dispatch(UserAction::Activate(Link::JsClick {
                        node,
                        href: String::new(),
                    }));
                }
            }
            FieldKind::Checkbox => self.toggle_check(form, field, !control.checked),
            FieldKind::Radio => self.toggle_radio(form, field),
            // HTML #the-select-element: a live select receives the click of
            // its activation, and the drop-down box shows its options.
            FieldKind::Select(_) => {
                if self.tab.browser.page_is_live()
                    && let Some(node) = control.live_node
                {
                    self.dispatch(UserAction::Activate(Link::JsClick {
                        node,
                        href: String::new(),
                    }));
                }
                self.open_select_popup(form, field);
            }
            FieldKind::Range(_) => {
                if !control.disabled {
                    self.focus_form(form, field);
                }
            }
            FieldKind::Submit => self.submit_form(form, Some(field)),
            FieldKind::Button => {
                if let Some(actor) = control.live_node {
                    self.dispatch(UserAction::Activate(Link::JsClick {
                        node: actor,
                        href: String::new(),
                    }));
                }
            }
            FieldKind::Reset => {
                // The button actually activated is the click target. Its
                // listener can cancel the reset or change the form owner.
                if let Some(node) = control.live_node
                    && self.tab.browser.page_is_live()
                {
                    self.dispatch(UserAction::Activate(Link::JsClick {
                        node,
                        href: String::new(),
                    }));
                } else if let Some(target) = self
                    .tab
                    .page_layout
                    .as_mut()
                    .and_then(|page| page.document.forms.get_mut(form))
                {
                    target.reset_static();
                    self.relayout_cached_page();
                }
            }
            // HTML #file-upload-state-(type=file): the page's activation
            // behavior shows the picker, which needs this click's transient
            // activation.
            FieldKind::File(_) => {
                if let Some(actor) = control.live_node
                    && self.tab.browser.page_is_live()
                {
                    self.dispatch(UserAction::Activate(Link::JsClick {
                        node: actor,
                        href: String::new(),
                    }));
                }
            }
            FieldKind::Hidden => {}
        }
    }

    fn select_anchor(&self, scene: &Scene, form: usize, field: usize) -> Option<CssRect> {
        let page = self.tab.page_layout.as_ref()?;
        let (&node, _) = page
            .document
            .controls
            .iter()
            .find(|(_, indices)| **indices == (form, field))?;
        scene.control_border_rect(node)
    }

    /// Show a select's drop-down box below (or above) it. A disabled select
    /// is not mutable and shows none.
    fn open_select_popup(&mut self, form: usize, field: usize) {
        let Some((control, node)) = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form))
            .and_then(|form| form.fields.get(field))
            .and_then(|field| Some((field.select.as_deref()?.clone(), field.live_node)))
        else {
            return;
        };
        if control.disabled || control.options.is_empty() || control.custom_picker {
            return;
        }
        if self
            .scene
            .as_ref()
            .and_then(|scene| self.select_anchor(scene, form, field))
            .is_none()
        {
            return;
        }
        self.close_select_popup();
        self.tab.select_popup = Some(SelectPopup::new(form, field, node, control));
        self.cancel_touches();
        // HTML #selector-open: the select's picker is showing.
        if self.tab.browser.page_is_live()
            && let Some(node) = node
        {
            self.dispatch(UserAction::PickerOpen { node, open: true });
        }
        self.request_redraw();
    }

    fn close_select_popup(&mut self) {
        let Some(popup) = self.tab.select_popup.take() else {
            return;
        };
        if self.tab.browser.page_is_live()
            && let Some(node) = popup.node
        {
            self.dispatch(UserAction::PickerOpen { node, open: false });
        }
        self.request_redraw();
    }

    /// The user picked `option` in the open drop-down box: a single select
    /// selects it and closes; a multiple select toggles it and stays open.
    fn select_popup_pick(&mut self, option: usize) {
        let Some(popup) = self.tab.select_popup.as_mut() else {
            return;
        };
        if popup.control.pick(option).is_none() {
            return;
        }
        popup.highlight = Some(option);
        let (form, field, node, control) =
            (popup.form, popup.field, popup.node, popup.control.clone());
        let multiple = control.multiple;
        self.apply_select_pick(form, field, node, option, control);
        if !multiple {
            self.close_select_popup();
        }
        self.request_redraw();
    }

    /// Apply a pick of `option` (already applied to `control`) to the page:
    /// a living page's select runs #concept-select-pick or
    /// #concept-select-toggle in the page actor, which then lays the page out
    /// again; a static form's model takes the new selection at once.
    fn apply_select_pick(
        &mut self,
        form: usize,
        field: usize,
        node: Option<usize>,
        option: usize,
        control: trust::doc::SelectControl,
    ) {
        let option_node = control.options.get(option).and_then(|o| o.live_node);
        let toggle = control.multiple;
        let value = control
            .selected_index()
            .map(|index| control.options[index].value.clone())
            .unwrap_or_default();
        if let Some(page) = &mut self.tab.page_layout
            && let Some(control_field) = page
                .document
                .forms
                .get_mut(form)
                .and_then(|form| form.fields.get_mut(field))
        {
            control_field.value = value;
            control_field.select = Some(Box::new(control));
        }
        if self.tab.browser.page_is_live() {
            if let (Some(select), Some(option)) = (node, option_node) {
                self.dispatch(UserAction::PickSelectOption {
                    select,
                    option,
                    toggle,
                });
            }
        } else {
            self.relayout_cached_page();
        }
    }

    /// Keys at a focused select whose drop-down box is closed: Enter, Space,
    /// F4 or Alt+ArrowDown/Up show it; the arrows, Home and End pick the
    /// adjacent, first or last enabled option of a single select directly.
    fn select_key_default(&mut self, form: usize, field: usize, input: &KeyInput) -> bool {
        let opens = match &input.key {
            Key::Enter => true,
            Key::Character(text) => text == " ",
            Key::Other(name) => name == "F4",
            Key::ArrowDown | Key::ArrowUp => input.modifiers.alt,
            _ => false,
        };
        if opens {
            self.open_select_popup(form, field);
            return true;
        }
        let steps: isize = match &input.key {
            Key::ArrowUp => -1,
            Key::ArrowDown => 1,
            Key::Home => isize::MIN / 2,
            Key::End => isize::MAX / 2,
            _ => return false,
        };
        let Some((mut control, node)) = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form))
            .and_then(|form| form.fields.get(field))
            .and_then(|field| Some((field.select.as_deref()?.clone(), field.live_node)))
        else {
            return false;
        };
        if control.multiple || control.disabled || control.custom_picker {
            return true;
        }
        let probe = SelectPopup::new(form, field, node, control.clone());
        let Some(option) = probe.step(steps) else {
            return true;
        };
        if control.selected_index() == Some(option) || control.pick(option).is_none() {
            return true;
        }
        self.apply_select_pick(form, field, node, option, control);
        self.request_redraw();
        true
    }

    /// Keys while the drop-down box is open; true when consumed.
    fn select_popup_key(&mut self, input: &KeyInput, text: Option<&str>) -> bool {
        let Some(popup) = self.tab.select_popup.as_mut() else {
            return false;
        };
        if input.state != KeyState::Pressed {
            return true;
        }
        let visible = popup.visible_rows() as isize;
        let typing = popup
            .typeahead_at
            .is_some_and(|at| at.elapsed() <= SELECT_TYPEAHEAD_TIMEOUT)
            && !popup.typeahead.is_empty();
        let mut highlight = None;
        let mut pick = None;
        match &input.key {
            Key::Escape => {
                self.close_select_popup();
                return true;
            }
            // Focus navigation closes the box and moves on.
            Key::Tab => {
                self.close_select_popup();
                return false;
            }
            Key::ArrowUp | Key::ArrowDown if input.modifiers.alt => {
                self.close_select_popup();
                return true;
            }
            Key::ArrowUp => highlight = popup.step(-1),
            Key::ArrowDown => highlight = popup.step(1),
            Key::PageUp => highlight = popup.step(-(visible - 1).max(1)),
            Key::PageDown => highlight = popup.step((visible - 1).max(1)),
            Key::Home => highlight = popup.step(isize::MIN / 2),
            Key::End => highlight = popup.step(isize::MAX / 2),
            Key::Enter => {
                if popup.control.multiple {
                    self.close_select_popup();
                    return true;
                }
                pick = popup.highlight;
            }
            Key::Character(space) if space == " " && !typing => pick = popup.highlight,
            Key::Character(_)
                if !input.modifiers.control && !input.modifiers.meta && !input.composing =>
            {
                if let Some(typed) = text.filter(|typed| !typed.is_empty()) {
                    highlight = popup.typeahead(typed, Instant::now());
                }
            }
            _ => {}
        }
        if let Some(option) = highlight {
            popup.highlight = Some(option);
            popup.reveal_highlight(visible as usize);
            self.request_redraw();
        }
        if let Some(option) = pick {
            self.select_popup_pick(option);
        }
        true
    }

    /// A pointer button while the drop-down box is open; true when consumed.
    /// A press inside it picks the option under it on release; a press
    /// elsewhere (the select included) closes it, and its release is
    /// consumed too.
    fn select_popup_pointer_button(&mut self, pressed: bool, primary: bool) -> bool {
        if !pressed && std::mem::take(&mut self.tab.select_popup_swallow_release) {
            return true;
        }
        let point = self.pointer;
        let Some(popup) = self.tab.select_popup.as_mut() else {
            return false;
        };
        match popup.option_at(point) {
            Some(option) => {
                if pressed {
                    popup.pressed = option.filter(|_| primary);
                } else if primary
                    && let Some(chosen) = popup.pressed.take()
                    && option == Some(chosen)
                {
                    self.select_popup_pick(chosen);
                }
                true
            }
            None => {
                if pressed {
                    self.close_select_popup();
                    self.tab.select_popup_swallow_release = true;
                }
                true
            }
        }
    }

    /// The pointer moved over the open drop-down box: highlight the enabled
    /// option under it. True when the box owns the pointer.
    fn select_popup_hover(&mut self, point: CssPoint) -> bool {
        let Some(popup) = self.tab.select_popup.as_mut() else {
            return false;
        };
        let Some(option) = popup.option_at(point) else {
            return false;
        };
        if let Some(option) = option
            && !popup.control.options[option].disabled
            && popup.highlight != Some(option)
        {
            popup.highlight = Some(option);
            self.request_redraw();
        }
        self.apply_cursor_icon(CursorIcon::Default);
        true
    }

    /// A wheel over the open drop-down box scrolls its rows; elsewhere it
    /// closes the box. True when consumed.
    fn select_popup_scroll(&mut self, delta: MouseScrollDelta) -> bool {
        let point = self.pointer;
        let Some(popup) = self.tab.select_popup.as_mut() else {
            return false;
        };
        if popup.option_at(point).is_none() {
            self.close_select_popup();
            return false;
        }
        let row_height = popup.painted.map_or(20.0, |geometry| geometry.row_height);
        let rows = match delta {
            MouseScrollDelta::LineDelta(_, y) => -(y * 3.0),
            MouseScrollDelta::PixelDelta(position) => {
                -(position.y / self.metrics.scale_factor.get()) as f32 / row_height
            }
        }
        .round() as isize;
        let visible = popup.visible_rows();
        let max = popup.rows.len().saturating_sub(visible) as isize;
        popup.scroll = (popup.scroll as isize + rows).clamp(0, max.max(0)) as usize;
        self.request_redraw();
        true
    }

    /// Paint the open drop-down box above the page: the option rows with
    /// their optgroup labels, the highlight, a check beside each selected
    /// option, dimmed disabled options, and a scroll indicator. A box whose
    /// select left the presentation closes.
    fn paint_select_popup(&mut self, scene: &mut Scene) {
        let Some(popup) = &self.tab.select_popup else {
            return;
        };
        let present = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(popup.form))
            .and_then(|form| form.fields.get(popup.field))
            .is_some_and(|field| field.select.is_some() && field.live_node == popup.node);
        if !present {
            self.close_select_popup();
            return;
        }
        // Anchor this frame's picker to this frame's control, including any
        // ancestor scroll or transform applied since the previous paint.
        let Some(anchor) = self.select_anchor(scene, popup.form, popup.field) else {
            self.close_select_popup();
            return;
        };
        let viewport = scene.content_viewport;
        let style = TextStyle {
            size: 14.0,
            ..TextStyle::default()
        };
        let group_style = TextStyle {
            weight: 700.0,
            ..style.clone()
        };
        let line_height = trust::text::shape("Xg", &style).line_height.max(14.0);
        let row_height = line_height + 6.0;
        let Some(popup) = self.tab.select_popup.as_mut() else {
            return;
        };
        let rows = popup.rows.len();
        let fit = |space: f32| ((space - 2.0) / row_height).floor().max(0.0) as usize;
        let wanted = rows.clamp(1, SELECT_POPUP_MAX_ROWS);
        let below = viewport.y + viewport.height - (anchor.y + anchor.height);
        let above = anchor.y - viewport.y;
        let (visible, top) = if fit(below) >= wanted || fit(below) >= fit(above) {
            let visible = wanted.min(fit(below).max(1));
            (visible, anchor.y + anchor.height)
        } else {
            let visible = wanted.min(fit(above).max(1));
            (visible, anchor.y - visible as f32 * row_height - 2.0)
        };
        let check = 18.0;
        let label_width = popup
            .control
            .options
            .iter()
            .map(|option| trust::text::shape(&option.label, &style).advance)
            .chain(popup.rows.iter().filter_map(|row| match row {
                SelectPopupRow::Group(label) => {
                    Some(trust::text::shape(label, &group_style).advance)
                }
                SelectPopupRow::Option(_) => None,
            }))
            .fold(0.0_f32, f32::max);
        let width = (label_width + check + 24.0)
            .max(anchor.width)
            .min(viewport.width.max(1.0));
        let x = anchor
            .x
            .min(viewport.x + viewport.width - width)
            .max(viewport.x);
        let rect = CssRect::new(x, top, width, visible as f32 * row_height + 2.0);
        popup.scroll = popup.scroll.min(rows.saturating_sub(visible));
        popup.painted = Some(SelectPopupGeometry {
            rect,
            row_height,
            visible,
        });
        let text =
            |origin: CssPoint, label: &str, style: &TextStyle, color: PaintColor, clip: CssRect| {
                DisplayCommand::GlyphRun {
                    origin,
                    shaped: trust::text::shape(label, style),
                    color,
                    decoration: trust::render::TextDecorationPaint {
                        color,
                        style: trust::render::DecorationStyle::Solid,
                        thickness: None,
                        underline_offset: None,
                    },
                    shadows: Vec::new(),
                    clip: Some(clip),
                    node: 0,
                    link: None,
                    selection: Default::default(),
                }
            };
        scene.primitives.push(DisplayCommand::FillRect {
            rect,
            color: PaintColor::Rgba(255, 255, 255, 255),
        });
        for (slot, row) in popup
            .rows
            .iter()
            .skip(popup.scroll)
            .take(visible)
            .enumerate()
        {
            let row_rect = CssRect::new(
                rect.x + 1.0,
                rect.y + 1.0 + slot as f32 * row_height,
                rect.width - 2.0,
                row_height,
            );
            let baseline = CssPoint::new(row_rect.x + check, row_rect.y + 3.0);
            match row {
                SelectPopupRow::Group(label) => scene.primitives.push(text(
                    CssPoint::new(row_rect.x + 6.0, row_rect.y + 3.0),
                    label,
                    &group_style,
                    PaintColor::Rgba(70, 70, 70, 255),
                    row_rect,
                )),
                SelectPopupRow::Option(index) => {
                    let option = &popup.control.options[*index];
                    let highlighted = popup.highlight == Some(*index);
                    if highlighted {
                        scene.primitives.push(DisplayCommand::FillRect {
                            rect: row_rect,
                            color: PaintColor::Accent,
                        });
                    }
                    let color = if option.disabled {
                        PaintColor::Rgba(150, 150, 150, 255)
                    } else if highlighted {
                        PaintColor::Rgba(255, 255, 255, 255)
                    } else {
                        PaintColor::Rgba(20, 20, 20, 255)
                    };
                    if option.selected {
                        scene.primitives.push(text(
                            CssPoint::new(row_rect.x + 4.0, row_rect.y + 3.0),
                            "\u{2713}",
                            &style,
                            color,
                            row_rect,
                        ));
                    }
                    let indent = if option.group.is_some() { 10.0 } else { 0.0 };
                    scene.primitives.push(text(
                        CssPoint::new(baseline.x + indent, baseline.y),
                        &option.label,
                        &style,
                        color,
                        row_rect,
                    ));
                }
            }
        }
        if rows > visible {
            let track = rect.height - 2.0;
            let thumb = (track * visible as f32 / rows as f32).max(12.0);
            let offset = (track - thumb) * popup.scroll as f32 / (rows - visible) as f32;
            scene.primitives.push(DisplayCommand::FillRect {
                rect: CssRect::new(rect.x + rect.width - 5.0, rect.y + 1.0 + offset, 4.0, thumb),
                color: PaintColor::Rgba(160, 160, 160, 255),
            });
        }
        scene.primitives.push(DisplayCommand::Stroke {
            shape: PaintShape::Rect(rect),
            brush: PaintBrush::Solid(PaintColor::Rgba(118, 118, 118, 255)),
            style: StrokeStyle::solid(1.0),
        });
    }

    fn position_form_caret(&mut self, form: usize, field: usize) {
        let point = self.tab.page_layout.as_ref().and_then(|page| {
            page.document.controls.iter().find_map(|(node, indices)| {
                if *indices != (form, field) {
                    return None;
                }
                let scene = self.scene.as_ref()?;
                let presentation = page.document.rich_editors.get(node);
                if presentation.is_some_and(|p| p.textarea.is_some()) {
                    return trust::render::textarea_editor_point(
                        &scene.primitives,
                        *node,
                        self.pointer,
                    );
                }
                if presentation.is_some_and(|p| p.native_input.is_some())
                    && let Some(point) =
                        trust::render::input_editor_point(&scene.primitives, *node, self.pointer)
                {
                    return Some(point);
                }
                let bounds = page.layout.boxes.get(node)?;
                let inset = presentation.map_or(CssPoint::new(6.0, 5.0), |p| p.origin);
                Some(CssPoint::new(
                    self.pointer.x
                        - (scene.content_viewport.x + bounds.left as f32 + inset.x
                            - self.tab.browser.interaction().scroll.x
                            - self.tab.form_scroll_x),
                    self.pointer.y
                        - (scene.content_viewport.y + bounds.top as f32 + inset.y
                            - self.tab.browser.interaction().scroll.y),
                ))
            })
        });
        if let Some(point) = point {
            let password = self
                .tab
                .page_layout
                .as_ref()
                .and_then(|page| page.document.forms.get(form))
                .and_then(|form| form.fields.get(field))
                .is_some_and(|field| field.kind == FieldKind::Password);
            if let Some(editor) = &mut self.tab.form_editor {
                editor.move_to_line_point(point.x.max(0.0), point.y.max(0.0), false, password);
            }
            self.finish_text_edit();
        }
    }

    fn scroll_control_into_view(&mut self, form: usize, field: usize) {
        self.cancel_heart_glide();
        let Some(page) = &self.tab.page_layout else {
            return;
        };
        let Some((&node, rect)) = page.document.controls.iter().find_map(|(node, indices)| {
            (*indices == (form, field))
                .then(|| page.layout.boxes.get(node))
                .flatten()
                .map(|rect| (node, rect))
        }) else {
            return;
        };
        if page
            .document
            .forms
            .get(form)
            .and_then(|form| form.fields.get(field))
            .is_some_and(|control| matches!(control.kind, FieldKind::Range(_)))
            && let Some(rect) = self
                .scene
                .as_ref()
                .and_then(|scene| scene.control_border_rect(node))
        {
            self.scroll_page_target_into_view(node, rect);
            return;
        }
        let current = self.tab.browser.interaction().scroll;
        let mut y = current.y;
        if (rect.top as f32) < current.y {
            y = rect.top as f32;
        } else if (rect.top + rect.height) as f32 > current.y + page.viewport.height {
            y = ((rect.top + rect.height) as f32 - page.viewport.height).max(0.0);
        }
        if y != current.y {
            self.dispatch(UserAction::SetViewportScroll(CssPoint::new(current.x, y)));
        }
    }

    fn toggle_check(&mut self, form: usize, field: usize, checked: bool) {
        let value = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form))
            .and_then(|form| form.fields.get(field))
            .map(|field| field.value.clone())
            .unwrap_or_default();
        self.set_field_value(form, field, value, Some(checked));
    }

    fn toggle_radio(&mut self, form: usize, field: usize) {
        let Some(page) = &mut self.tab.page_layout else {
            return;
        };
        let Some(target) = page
            .document
            .forms
            .get(form)
            .and_then(|form| form.fields.get(field))
            .cloned()
        else {
            return;
        };
        if let Some(fields) = page
            .document
            .forms
            .get_mut(form)
            .map(|form| &mut form.fields)
        {
            for candidate in fields.iter_mut() {
                if candidate.kind == FieldKind::Radio
                    && !target.name.is_empty()
                    && candidate.name == target.name
                {
                    candidate.checked = false;
                }
            }
        }
        self.set_field_value(form, field, target.value, Some(true));
    }

    fn set_field_value(&mut self, form: usize, field: usize, value: String, checked: Option<bool>) {
        let Some(page) = &mut self.tab.page_layout else {
            return;
        };
        let Some(control) = page
            .document
            .forms
            .get_mut(form)
            .and_then(|form| form.fields.get_mut(field))
        else {
            return;
        };
        control.set_editing_value(value.clone());
        if let Some(checked) = checked {
            control.checked = checked;
        }
        let actor = control.live_node;
        self.dispatch(UserAction::SetFormValue {
            actor,
            value,
            checked,
        });
        self.relayout_cached_page();
    }

    fn step_number_control(&mut self, form: usize, field: usize, direction: i8) {
        if self.tab.browser.page_is_live()
            && let Some(node) = self
                .tab
                .page_layout
                .as_ref()
                .and_then(|p| p.document.forms.get(form))
                .and_then(|f| f.fields.get(field))
                .and_then(|f| f.live_node)
        {
            self.dispatch(UserAction::StepNumber {
                node,
                direction,
                click: false,
            });
            return;
        }
        let next = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form))
            .and_then(|form| form.fields.get(field))
            .filter(|control| control.kind == FieldKind::Number)
            .and_then(|control| {
                control
                    .number
                    .as_ref()?
                    .stepped_value(&control.value, direction)
            });
        let Some(next) = next else {
            return;
        };
        if self.tab.focus == (FocusTarget::Form { form, field })
            && let Some(editor) = self.tab.form_editor.as_mut()
        {
            editor.set_text(&next);
        }
        self.set_field_value(form, field, next, None);
    }

    fn submit_form(&mut self, form: usize, submitter: Option<usize>) {
        let index = form;
        let Some(form) = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form))
            .cloned()
        else {
            return;
        };
        // HTML #form-submission-algorithm for a static form: unless the
        // submitter's no-validate state (formnovalidate, else novalidate) is
        // true, an invalid form is not submitted and the first invalid
        // control's problem is reported (#interactively-validate-the-constraints).
        if !self.tab.browser.page_is_live()
            && form
                .submission(submitter)
                .is_some_and(|submission| !submission.no_validate)
            && let Some((field, message)) = self.tab.page_layout.as_ref().and_then(|layout| {
                let page = self.tab.browser.current_page()?;
                let FetchedDocument::Http(response) = &page.document else {
                    return None;
                };
                trust::form_validation::first_invalid_control(
                    &response.url,
                    &response.content_type,
                    &response.body,
                    &layout.document.forms,
                    index,
                )
            })
        {
            self.set_focus(FocusTarget::Form { form: index, field });
            self.scroll_control_into_view(index, field);
            self.tab.browser.set_status(message);
            self.request_redraw();
            return;
        }
        // HTML #form-submission-algorithm's dialog method for a static form:
        // #close-the-dialog removes its nearest ancestor dialog's `open`
        // attribute (nothing happens without one), and it never navigates.
        // The static presentation keeps the dialog closed across re-layouts.
        if !self.tab.browser.page_is_live()
            && form
                .submission(submitter)
                .is_some_and(|submission| submission.method == trust::doc::FormMethod::Dialog)
        {
            if form.dialog.is_some()
                && let Some(page) = &mut self.tab.page_layout
                && let Some(form) = page.document.forms.get_mut(index)
            {
                form.dialog_closed = true;
                self.relayout_cached_page();
            }
            self.set_focus(FocusTarget::Page);
            return;
        }
        self.dispatch(UserAction::SubmitForm { form, submitter });
        self.set_focus(FocusTarget::Page);
    }

    fn activate_link(&mut self, link: Link) {
        if let Link::Gopher(url) = &link {
            if url.needs_query() {
                self.tab.gopher_query = Some(url.clone());
                self.tab.command.set_text("");
                self.set_focus(FocusTarget::Command);
                self.tab
                    .browser
                    .set_status("Gopher search: enter a query, then Enter");
                return;
            }
            if url.item_type == '8' && !url.is_metadata() {
                self.start_terminal(
                    url.host.clone(),
                    url.port,
                    false,
                    Link::Telnet {
                        host: url.host.clone(),
                        port: url.port,
                        tls: false,
                    }
                    .to_string(),
                );
                // RFC 1436 §3.8: the selector names the account to log in as.
                let hint = String::from_utf8_lossy(&url.selector).into_owned();
                if !hint.is_empty() {
                    self.tab
                        .browser
                        .set_status(format!("Telnet login hint: {hint}"));
                }
                return;
            }
            if url.is_download() {
                self.tab.browser.offer_gopher_download(url);
                self.set_focus(FocusTarget::Download);
                self.request_redraw();
                return;
            }
        }
        if let Some(action) = trust::dict::Action::from_link(&link)
            && let Some(FetchedDocument::Dict(page)) =
                self.tab.browser.current_page().map(|p| &p.document)
        {
            if let Some(command) = page.command_for(&action) {
                self.tab.command.set_text(&command);
                self.set_focus(FocusTarget::Command);
                self.request_redraw();
                return;
            }
            if action == trust::dict::Action::Save {
                self.tab.browser.offer_whois_export(None);
                self.set_focus(FocusTarget::Download);
                self.request_redraw();
                return;
            }
        }
        // HTML §6.5 activation behavior still applies to page links. The
        // prompt is a browser chrome affordance, not a modal document dialog;
        // keep the retained page usable when the user chooses another link.
        if self.tab.focus == FocusTarget::Download {
            self.tab.browser.dismiss_download_offer();
            self.set_focus(FocusTarget::Page);
        }
        match link {
            Link::JsClick { href, .. } if !self.tab.browser.page_is_live() => {
                // Download prompts retire the resident actor while retaining
                // the last complete page pixels. Listener-wrapped anchors
                // still carry their real href, so progressive enhancement can
                // follow that URL even though there is no actor left to click.
                if let Some(target) = self.dead_page_href(&href) {
                    self.activate_link(target);
                } else {
                    self.tab
                        .browser
                        .set_status("This page link needs the page engine; reload to use it.");
                }
            }
            Link::Form { form, field } => self.activate_form_control(form, field),
            Link::External(target) if parse_telnet_target(&target).is_some() => {
                self.navigate(target)
            }
            Link::Telnet { host, port, tls } => {
                let address = format!("{}://{host}:{port}", if tls { "telnets" } else { "telnet" });
                self.start_terminal(host, port, tls, address);
            }
            link => self.dispatch(UserAction::Activate(link)),
        }
    }

    fn dead_page_href(&self, href: &str) -> Option<Link> {
        let base = self
            .tab
            .browser
            .current_page()
            .and_then(|page| match page.target() {
                Link::Http(url) => Some(url),
                _ => None,
            })?;
        resolve_dead_page_href(base, href)
    }

    fn activate_page_hit(&mut self, target: PageHit) {
        if let Some((form, field)) = self.form_target_for_hit(&target) {
            self.activate_form_control(form, field);
            return;
        }
        if let Some(activation) = page_hit_activation(&target, self.tab.browser.page_is_live()) {
            self.activate_link(activation);
        }
    }

    /// The frontend's part of a primary click on a live page, whose actor
    /// dispatches the click itself: number spin buttons, the native editor's
    /// focus and caret, and a select's drop-down box. Every other activation
    /// behavior (links, checkboxes, buttons, submission, reset, file
    /// prompts, media controls) is the actor's.
    fn native_pointer_activation(&mut self, target: PageHit) {
        if self.step_number_from_pointer(&target) {
            return;
        }
        let Some((form, field)) = self.form_target_for_hit(&target) else {
            return;
        };
        let Some(kind) = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form))
            .and_then(|form| form.fields.get(field))
            .map(|control| control.kind.clone())
        else {
            return;
        };
        match kind {
            FieldKind::Text | FieldKind::Number | FieldKind::Password | FieldKind::Textarea => {
                self.focus_form(form, field);
                self.position_form_caret(form, field);
            }
            FieldKind::Select(_) => {
                self.tab.form_editor = None;
                if self
                    .tab
                    .page_layout
                    .as_ref()
                    .and_then(|page| page.document.forms.get(form))
                    .and_then(|form| form.fields.get(field))
                    .and_then(|field| field.select.as_deref())
                    .is_some_and(|control| control.custom_picker)
                {
                    // The live page has already focused the option or
                    // opened the picker from the uncanceled mousedown.
                    return;
                }
                self.set_focus(FocusTarget::Form { form, field });
                self.open_select_popup(form, field);
            }
            // The actor accepts range focus after cancelable pointer defaults.
            FieldKind::Range(_) => {}
            FieldKind::Hidden => {}
            _ => {
                self.tab.form_editor = None;
                self.set_focus(FocusTarget::Form { form, field });
            }
        }
    }

    fn step_number_from_pointer(&mut self, target: &PageHit) -> bool {
        let Some((form, field)) = self.form_target_for_hit(target) else {
            return false;
        };
        let is_number = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form))
            .and_then(|form| form.fields.get(field))
            .is_some_and(|control| {
                control.kind == FieldKind::Number
                    && control
                        .number
                        .as_ref()
                        .is_some_and(|n| n.spin_buttons && n.mutable)
            });
        if !is_number || target.rect.width < 8.0 || target.rect.height < 8.0 {
            return false;
        }
        let rail = target.rect.width.clamp(8.0, 18.0);
        if self.pointer.x < target.rect.x + target.rect.width - rail {
            return false;
        }
        let direction = if self.pointer.y < target.rect.y + target.rect.height * 0.5 {
            1
        } else {
            -1
        };
        self.focus_form(form, field);
        if self.tab.browser.page_is_live()
            && let Some(node) = self
                .tab
                .page_layout
                .as_ref()
                .and_then(|p| p.document.forms.get(form))
                .and_then(|f| f.fields.get(field))
                .and_then(|f| f.live_node)
        {
            // The actor dispatched this pointer click itself.
            self.dispatch(UserAction::StepNumber {
                node,
                direction,
                click: false,
            });
        } else {
            self.step_number_control(form, field, direction);
        }
        true
    }

    /// Accepted Clipboard API writes go to the native system clipboard, with
    /// all supplied text representations published as one clipboard offer.
    fn sync_clipboard_writes(&mut self) {
        while let Some((request, contents)) = self.tab.browser.take_clipboard_write_formats() {
            let ok = self.clipboard.as_mut().is_some_and(|clipboard| {
                match (contents.text, contents.html) {
                    (None, Some(html)) => Self::write_html_clipboard(clipboard, html),
                    (Some(text), Some(html)) => clipboard.set_html(html, Some(text)).is_ok(),
                    (Some(text), None) => clipboard.set_text(text).is_ok(),
                    (None, None) => clipboard.clear().is_ok(),
                }
            });
            self.tab
                .browser
                .handle_action(UserAction::ClipboardResult { request, ok });
        }
    }

    fn write_html_clipboard(clipboard: &mut arboard::Clipboard, html: String) -> bool {
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            use wl_clipboard_rs::copy::{Error, MimeType, Options, Source};
            // Clipboard API #writing-to-clipboard: arboard's Wayland
            // defaults would advertise text/plain with the raw HTML bytes
            // when there is no authored plain text alternate.
            let mut options = Options::new();
            options.omit_additional_text_mime_types(true);
            match options.copy(
                Source::Bytes(Box::from(html.as_bytes())),
                MimeType::Specific(String::from("text/html")),
            ) {
                Ok(()) => return true,
                // As when arboard initializes, give X11 a chance when
                // Wayland data control isn't available.
                Err(
                    Error::WaylandConnection(_) | Error::MissingProtocol { .. } | Error::NoSeats,
                ) => {}
                Err(_) => return false,
            }
        }
        clipboard.set_html(html, None).is_ok()
    }

    /// HTML #show-the-picker,-if-applicable: show a page's file prompt in the native dialog
    /// (the XDG Desktop Portal's FileChooser on Linux, IFileOpenDialog on Windows). The dialog
    /// runs on the tokio runtime, so the event loop keeps rendering; its answer returns as
    /// `DesktopEvent::FilesPicked`. Prompts are shown one at a time.
    fn sync_file_pickers(&mut self) {
        self.sync_input_picker();
        if self.file_dialog.is_some() {
            return;
        }
        let Some(request) = self.tab.browser.take_file_picker() else {
            return;
        };
        self.close_input_picker();
        self.file_dialog = Some(FileDialogOwner {
            tab: self.tab.id,
            generation: self.tab.browser.document_generation(),
        });
        let mut dialog = rfd::AsyncFileDialog::new().set_title(if request.directory {
            "Choose a folder"
        } else if request.multiple {
            "Choose files"
        } else {
            "Choose a file"
        });
        // HTML #attr-input-accept: the accepted types are the dialog's
        // default filter; "All files" stays available, as for any picker.
        let accept = trust::file_select::AcceptFilter::parse(&request.accept);
        if !request.directory
            && let Some(extensions) = accept.extensions()
        {
            dialog = dialog
                .add_filter(accept.source().trim(), extensions.as_slice())
                .add_filter("All files", &["*"]);
        }
        if let Some(window) = &self.window {
            dialog = dialog.set_parent(window.as_ref());
        }
        let proxy = self.event_proxy.clone();
        let id = request.request;
        self.runtime.spawn(async move {
            let files = if request.directory {
                dialog
                    .pick_folder()
                    .await
                    .map(|folder| vec![folder.path().to_path_buf()])
            } else if request.multiple {
                dialog.pick_files().await.map(|files| {
                    files
                        .into_iter()
                        .map(|file| file.path().to_path_buf())
                        .collect()
                })
            } else {
                dialog
                    .pick_file()
                    .await
                    .map(|file| vec![file.path().to_path_buf()])
            };
            let _ = proxy.send_event(DesktopEvent::FilesPicked { request: id, files });
        });
    }

    /// The window's point under the pointer during a native drag, in CSS pixels.
    fn native_drag_point(&mut self) -> CssPoint {
        if let Some(window) = &self.window
            && let Some((x, y)) = native_pointer::query(window)
        {
            self.pointer = self.metrics.physical_to_css(x, y);
        }
        self.pointer
    }

    /// The page node a native drag points at, and the point in viewport coordinates.
    fn native_drag_target(&mut self) -> (Option<usize>, CssPoint, trust::js::PointerMetadata) {
        let point = self.native_drag_point();
        let hit = self
            .scene
            .as_ref()
            .filter(|scene| scene.control_at(point).is_none())
            .and_then(|scene| scene.page_hit_at(point));
        let node = hit.as_ref().and_then(|hit| {
            hit.actor.or(match &hit.link {
                Some(Link::JsClick { node, .. }) => Some(*node),
                Some(Link::Form { form, field }) => self
                    .tab
                    .page_layout
                    .as_ref()
                    .and_then(|page| page.document.forms.get(*form))
                    .and_then(|form| form.fields.get(*field))
                    .and_then(|field| field.live_node),
                _ => None,
            })
        });
        let viewport = self.scene.as_ref().map_or(point, |scene| {
            CssPoint::new(
                point.x - scene.content_viewport.x,
                point.y - scene.content_viewport.y,
            )
        });
        (node, viewport, self.pointer_metadata())
    }

    /// Run the pending steps of a native file drag: its start (the drag data store's item
    /// types), an iteration at the pointer, or the drop with its files.
    fn service_file_drag(&mut self) {
        let Some(drag) = &mut self.file_drag else {
            return;
        };
        let session = drag.session;
        if let Some(files) = drag.dropped.take() {
            let entered = drag.entered;
            let types = trust::js::FileDrag::item_types(&files);
            self.file_drag = None;
            if !entered {
                self.dispatch(UserAction::FileDrag(trust::js::FileDrag::Enter { types }));
            }
            let (node, position, metadata) = self.native_drag_target();
            self.dispatch(UserAction::FileDrag(trust::js::FileDrag::Drop {
                node,
                x: f64::from(position.x),
                y: f64::from(position.y),
                metadata,
                files,
            }));
            native_pointer::release();
            self.request_redraw();
            return;
        }
        if drag.entered {
            return;
        }
        drag.entered = true;
        let types = trust::js::FileDrag::item_types(&drag.hovered);
        self.dispatch(UserAction::FileDrag(trust::js::FileDrag::Enter { types }));
        self.file_drag_iteration(session);
    }

    fn file_drag_iteration(&mut self, session: u64) {
        if self
            .file_drag
            .as_ref()
            .is_none_or(|drag| drag.session != session || !drag.entered)
        {
            return;
        }
        let (node, position, metadata) = self.native_drag_target();
        self.dispatch(UserAction::FileDrag(trust::js::FileDrag::Over {
            node,
            x: f64::from(position.x),
            y: f64::from(position.y),
            metadata,
        }));
        let proxy = self.event_proxy.clone();
        self.runtime.spawn(async move {
            tokio::time::sleep(FILE_DRAG_ITERATION).await;
            let _ = proxy.send_event(DesktopEvent::FileDragTick { session });
        });
        self.request_redraw();
    }

    /// Pointer Lock 2.0: capture must succeed before acknowledging the page.
    fn sync_pointer_lock(&mut self) {
        if self.pointer_lock.as_ref().is_some_and(|lock| {
            lock.generation != self.tab.browser.document_generation()
                || !self.tab.browser.page_is_live()
        }) {
            self.release_native_pointer_lock(false);
        }
        while let Some((request, node, _unadjusted)) = self.tab.browser.take_pointer_lock_request()
        {
            if node.is_none() {
                self.release_native_pointer_lock(false);
                continue;
            }
            let error = if !self.window_focused || self.tab.focus != FocusTarget::Page {
                Some(String::from("WrongDocumentError"))
            } else if let Some(window) = &self.window {
                let grab = window
                    .set_cursor_grab(CursorGrabMode::Locked)
                    .map(|()| false)
                    .or_else(|_| {
                        window
                            .set_cursor_grab(CursorGrabMode::Confined)
                            .map(|()| true)
                    });
                match grab {
                    Ok(confined) => {
                        if self.pointer_lock.is_none() {
                            self.pointer_lock = Some(NativePointerLock {
                                generation: self.tab.browser.document_generation(),
                                position: self.pointer,
                                confined,
                            });
                        }
                        window.set_cursor_visible(false);
                        self.cursor_visible = false;
                        self.cancel_range_drag();
                        self.tab.text_selection.gesture = None;
                        self.close_context_menu();
                        self.tab.pressed_hit = None;
                        self.pressed_control = None;
                        self.tab
                            .browser
                            .set_status("Mouse captured · Esc to release");
                        None
                    }
                    Err(_) => Some(String::from("NotSupportedError")),
                }
            } else {
                Some(String::from("NotSupportedError"))
            };
            self.tab
                .browser
                .handle_action(UserAction::PointerLockResult { request, error });
        }
    }

    fn release_native_pointer_lock(&mut self, notify_page: bool) {
        if let Some(lock) = self.pointer_lock.take() {
            if let Some(window) = &self.window {
                // Wayland accepts the position hint only while still locked.
                let _ = window
                    .set_cursor_position(LogicalPosition::new(lock.position.x, lock.position.y));
                let _ = window.set_cursor_grab(CursorGrabMode::None);
                window.set_cursor_visible(true);
            }
            self.pointer = lock.position;
            self.cursor_visible = true;
            if lock.generation == self.tab.browser.document_generation()
                && self.tab.browser.page_is_live()
            {
                self.tab.browser.set_status("Mouse released");
            }
            self.request_redraw();
        }
        if notify_page {
            self.tab
                .browser
                .handle_action(UserAction::ReleasePointerLock);
        }
    }

    fn sync_drag_feedback(&mut self) {
        use trust::js::DragOperation;
        let Some(feedback) = self.tab.browser.drag_feedback() else {
            if self.tab.drag_preview.take().is_some() {
                self.apply_cursor_icon(CursorIcon::Default);
                self.request_redraw();
            }
            return;
        };
        if self
            .tab
            .drag_preview
            .as_ref()
            .is_none_or(|preview| preview.source != feedback.node)
            && let Some(scene) = &self.scene
        {
            self.tab.drag_preview = Some(trust::render::drag::DragPreview::capture(
                scene,
                feedback.node,
            ));
            self.tab.text_selection.gesture = None;
            self.tab.pressed_hit = None;
            self.request_redraw();
        }
        self.apply_cursor_icon(match feedback.operation {
            DragOperation::None => CursorIcon::NotAllowed,
            DragOperation::Copy => CursorIcon::Copy,
            DragOperation::Link => CursorIcon::Alias,
            DragOperation::Move => CursorIcon::Move,
        });
    }

    fn apply_cursor_icon(&mut self, icon: CursorIcon) {
        if self.pointer_lock.is_some() {
            return;
        }
        let changed =
            !self.cursor_visible || self.cursor_custom.is_some() || self.cursor_icon != icon;
        self.cursor_visible = true;
        self.cursor_custom = None;
        self.cursor_icon = icon;
        if changed && let Some(window) = &self.window {
            window.set_cursor_visible(true);
            window.set_cursor(icon);
        }
    }

    fn apply_hidden_cursor(&mut self) {
        if self.cursor_visible {
            self.cursor_visible = false;
            self.cursor_custom = None;
            if let Some(window) = &self.window {
                window.set_cursor_visible(false);
            }
        }
    }

    fn apply_pointer_cursor(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        authored: Option<&str>,
        automatic: CursorIcon,
    ) {
        let Some(spec) = authored.and_then(parse_css_cursor) else {
            self.apply_cursor_icon(automatic);
            return;
        };
        let base = self
            .tab
            .page_layout
            .as_ref()
            .map(|page| page.document.base.clone());
        if let Some(base) = base {
            for candidate in &spec.images {
                let Some(source) = resolve_cursor_source(&base, &candidate.source) else {
                    continue;
                };
                let handle = ImageHandle::for_source(&source);
                let Some(image) = self.image_store.get(handle) else {
                    continue;
                };
                let hotspot = candidate.hotspot.unwrap_or_else(|| {
                    self.cursor_hotspots.get(&handle).copied().unwrap_or((0, 0))
                });
                let Some((rgba, width, height, hotspot_x, hotspot_y)) =
                    native_cursor_pixels(&image, hotspot)
                else {
                    continue;
                };
                let key = (handle, hotspot_x, hotspot_y);
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    self.custom_cursors.entry(key)
                {
                    let Some(event_loop) = event_loop else {
                        continue;
                    };
                    let Ok(source) = winit::window::CustomCursor::from_rgba(
                        rgba, width, height, hotspot_x, hotspot_y,
                    ) else {
                        continue;
                    };
                    entry.insert(event_loop.create_custom_cursor(source));
                }
                let changed = !self.cursor_visible || self.cursor_custom != Some(key);
                self.cursor_visible = true;
                self.cursor_custom = Some(key);
                if changed
                    && let (Some(window), Some(cursor)) =
                        (&self.window, self.custom_cursors.get(&key))
                {
                    window.set_cursor_visible(true);
                    window.set_cursor(cursor.clone());
                }
                return;
            }
        }
        match spec.fallback {
            CssCursorFallback::Automatic => self.apply_cursor_icon(automatic),
            CssCursorFallback::Hidden => self.apply_hidden_cursor(),
            CssCursorFallback::Icon(icon) => self.apply_cursor_icon(icon),
        }
    }

    fn terminal_mouse(&mut self, action: trust::terminal::MouseAction) -> bool {
        let captured_release = matches!(action, trust::terminal::MouseAction::Release(button)
            if self.tab.terminal.as_ref().is_some_and(|terminal| terminal.mouse_button == Some(button)));
        if !captured_release && (self.tab.focus != FocusTarget::Page || self.modifiers.shift_key())
        {
            return false;
        }
        let Some(scene) = &self.scene else {
            return false;
        };
        if !captured_release
            && (!scene.content_viewport.contains(self.pointer)
                || scene.control_at(self.pointer).is_some())
        {
            return false;
        }
        let Some(terminal) = &mut self.tab.terminal else {
            return false;
        };
        if !terminal.connected
            || terminal.view.terminal.screen().scrollback() > 0
            || terminal.view.terminal.screen().mouse_protocol_mode()
                == vt100::MouseProtocolMode::None
        {
            return false;
        }
        let (width, height) = terminal.view.cell_size();
        let col = (((self.pointer.x - scene.content_viewport.x) / width)
            .floor()
            .max(0.0) as u16)
            .min(terminal.cols - 1);
        let row = (((self.pointer.y - scene.content_viewport.y) / height)
            .floor()
            .max(0.0) as u16)
            .min(terminal.rows - 1);
        let action = match action {
            trust::terminal::MouseAction::Motion(_) => {
                if terminal.last_mouse_cell == Some((row, col)) {
                    return true;
                }
                trust::terminal::MouseAction::Motion(terminal.mouse_button)
            }
            action => action,
        };
        terminal.last_mouse_cell = Some((row, col));
        if let trust::terminal::MouseAction::Press(button) = action {
            terminal.mouse_button = Some(button);
        }
        if let trust::terminal::MouseAction::Release(_) = action {
            terminal.mouse_button = None;
        }
        let mut modifiers = translate_modifiers(self.modifiers);
        if captured_release {
            modifiers.shift = false;
        }
        if let Some(bytes) = terminal
            .view
            .terminal
            .encode_mouse(row, col, action, modifiers)
            && let Err(error) = terminal
                .handle
                .commands
                .try_send(trust::telnet::Command::Send(bytes))
        {
            self.tab.browser.set_status(error.to_string());
        }
        true
    }

    fn over_terminal_input(&self) -> bool {
        self.scene
            .as_ref()
            .and_then(|scene| scene.control_at(self.pointer))
            == Some(ControlId::TerminalInput)
            && self
                .tab
                .terminal
                .as_ref()
                .is_some_and(|terminal| terminal.connected && !terminal.char_mode())
    }

    fn move_terminal_input_pointer(&mut self, extend: bool) {
        if let Some(terminal) = &mut self.tab.terminal {
            terminal
                .line_input
                .move_to_point(&mut terminal.line_editor, self.pointer, extend);
        }
        self.update_ime_cursor_area();
        self.request_redraw();
    }

    fn pointer_moved(&mut self, event_loop: Option<&ActiveEventLoop>, point: CssPoint) {
        if self.pointer_lock.is_some() {
            return;
        }
        if event_loop.is_some() {
            self.protocol_pointer_selection = true;
        }
        self.pointer = point;
        if self.tab.input_dialog.is_some() && self.unload_prompt.is_none() {
            return;
        }
        if self.select_popup_hover(point) {
            return;
        }
        // The unload prompt and the context menu hold the pointer while they
        // show: the page sees no motion or hover until they close.
        if self.unload_prompt.is_some() && self.unload_prompt_pointer_moved() {
            return;
        }
        if self.context_menu.is_some() {
            self.context_menu_pointer_moved();
            return;
        }
        if self.pointer_lock.is_none() && self.chrome_pointer_moved(point) {
            return;
        }
        if event_loop.is_some() {
            self.rollback_editor_preview_for_pointer();
        }
        let dragging_input = self
            .tab
            .terminal
            .as_ref()
            .is_some_and(|terminal| terminal.line_input.selecting);
        if dragging_input || self.over_terminal_input() {
            // Scene re-hit-testing must not extend a selection again: only a
            // real pointer motion sample changes the draft's selection.
            if dragging_input && event_loop.is_some() {
                self.move_terminal_input_pointer(true);
            }
            self.apply_cursor_icon(CursorIcon::Text);
            return;
        }
        if self.terminal_mouse(trust::terminal::MouseAction::Motion(None)) {
            return;
        }
        let chrome_owned = self.tab.heart_drag.is_some()
            || self
                .scene
                .as_ref()
                .and_then(|scene| scene.control_at(point))
                .is_some();
        if !chrome_owned {
            self.dispatch(UserAction::PointerMove(point));
        }
        let mut visual_changed = false;
        if let Some(drag) = self.tab.heart_drag {
            self.seek_heart_drag(drag, point);
            self.apply_cursor_icon(CursorIcon::Grabbing);
            return;
        }
        let heart_hover = self.scene.as_ref().and_then(|scene| {
            let content = scene.content_viewport;
            let has_vertical = scene
                .controls
                .iter()
                .any(|control| control.id == ControlId::VerticalHeart);
            let vertical = has_vertical
                && point.y >= content.y
                && point.y < content.y + content.height
                && point.x >= content.x + content.width - 28.0;
            let has_horizontal = scene
                .controls
                .iter()
                .any(|control| control.id == ControlId::HorizontalHeart);
            let horizontal = has_horizontal
                && point.x >= content.x
                && point.x < content.x + content.width
                && point.y >= content.y + content.height - 28.0;
            if matches!(
                scene.control_at(point),
                Some(ControlId::HorizontalHeart | ControlId::HorizontalRail)
            ) || horizontal
            {
                Some(ScrollbarAxis::Horizontal)
            } else if matches!(
                scene.control_at(point),
                Some(ControlId::VerticalHeart | ControlId::VerticalRail)
            ) || vertical
            {
                Some(ScrollbarAxis::Vertical)
            } else {
                None
            }
        });
        if heart_hover != self.tab.heart_hover {
            self.tab.heart_hover = heart_hover;
            visual_changed = true;
        }
        // Selection API §2: motion with the primary button held extends the
        // selection gesture; a live page hears of it with the motion. A
        // re-hit-test after a new scene is no motion of the user's.
        let range_motion = event_loop
            .is_some()
            .then(|| self.range_pointer_move(point))
            .flatten();
        let selection_motion = (event_loop.is_some() && self.range_drag.is_none())
            .then(|| self.extend_selection_gesture())
            .flatten();
        let over_chrome = self
            .scene
            .as_ref()
            .and_then(|scene| scene.control_at(point))
            .is_some();
        let hit = (!over_chrome)
            .then(|| {
                self.scene
                    .as_ref()
                    .and_then(|scene| scene.page_hit_at(point))
            })
            .flatten();
        let actor = hit.as_ref().and_then(|hit| hit.actor).or_else(|| {
            hit.as_ref().and_then(|hit| match &hit.link {
                Some(Link::JsClick { node, .. }) => Some(*node),
                _ => None,
            })
        });
        let actor_changed = actor != self.tab.hovered_actor;
        if actor_changed {
            self.tab.hovered_actor = actor;
            visual_changed = true;
        }
        let slider_part = actor.zip(hit.as_ref()).and_then(|(_, hit)| {
            let page = self.tab.page_layout.as_ref()?;
            let &(form, field) = page.document.controls.get(&hit.node)?;
            if !matches!(
                page.document.forms.get(form)?.fields.get(field)?.kind,
                FieldKind::Range(_)
            ) {
                return None;
            }
            let control = self.scene.as_ref()?.range_control(hit.node)?;
            if control.is_on_thumb(point) {
                Some(trust::dom::PseudoEl::SliderThumb)
            } else if control.is_on_fill(point) {
                Some(trust::dom::PseudoEl::SliderFill)
            } else if control.is_on_track(point) {
                Some(trust::dom::PseudoEl::SliderTrack)
            } else {
                None
            }
        });
        let part_changed = slider_part != self.tab.hovered_slider_part;
        self.tab.hovered_slider_part = slider_part;
        // A native motion sample remains observable as pointermove/mousemove
        // even when hit testing stays on the same element. Scene-commit
        // re-hit-tests pass no ActiveEventLoop and only synthesize boundary
        // transitions, so DOM movement under a stationary pointer does not
        // manufacture a movement event.
        if actor_changed || part_changed || event_loop.is_some() {
            let viewport = self.scene.as_ref().map_or(point, |scene| {
                CssPoint::new(
                    point.x - scene.content_viewport.x,
                    point.y - scene.content_viewport.y,
                )
            });
            let mut metadata = self.pointer_metadata();
            metadata.selection = selection_motion;
            metadata.slider_part = slider_part;
            metadata.hover_rehit = event_loop.is_none();
            metadata.range = range_motion;
            self.dispatch(UserAction::PageHover {
                actor,
                position: viewport,
                metadata,
            });
        }
        if self.tab.browser.drag_feedback().is_some() {
            if event_loop.is_some() {
                self.request_redraw();
            }
            return;
        }
        let selecting = self.tab.text_selection.gesture.is_some();
        if let Some(cache) = &mut self.tab.protocol_page
            && cache.hover(hit.as_ref(), self.protocol_pointer_selection && !selecting)
        {
            self.tab.keyboard_target = None;
            visual_changed = true;
        }
        let preview = if !self.protocol_pointer_selection && self.tab.protocol_page.is_some() {
            self.tab
                .protocol_page
                .as_ref()
                .and_then(ProtocolPageCache::selected_link)
        } else {
            hit.as_ref().and_then(|hit| hit.link.as_ref())
        };
        let link_preview = preview.map(ToString::to_string).unwrap_or_default();
        if link_preview != self.tab.link_preview {
            self.tab.link_preview = link_preview;
            visual_changed = true;
        }
        let cursor = if self.tab.heart_hover.is_some() {
            CursorIcon::Grab
        } else if self
            .tab
            .text_selection
            .gesture
            .is_some_and(|gesture| gesture.drag)
            && self.page_pointer_buttons & 1 != 0
        {
            CursorIcon::Text
        } else if matches!(
            self.scene
                .as_ref()
                .and_then(|scene| scene.control_at(point)),
            Some(ControlId::FileSave | ControlId::FileOpen | ControlId::FileCancel)
        ) {
            CursorIcon::Pointer
        } else if matches!(
            self.scene
                .as_ref()
                .and_then(|scene| scene.control_at(point)),
            Some(ControlId::Command | ControlId::Find)
        ) {
            CursorIcon::Text
        } else {
            match hit.as_ref().and_then(|hit| hit.link.as_ref()) {
                Some(Link::Form { form, field })
                    if self
                        .tab
                        .page_layout
                        .as_ref()
                        .and_then(|page| page.document.forms.get(*form))
                        .and_then(|form| form.fields.get(*field))
                        .is_some_and(|field| {
                            matches!(
                                field.kind,
                                FieldKind::Text
                                    | FieldKind::Number
                                    | FieldKind::Password
                                    | FieldKind::Textarea
                            )
                        }) =>
                {
                    CursorIcon::Text
                }
                Some(_) => CursorIcon::Pointer,
                None if self
                    .scene
                    .as_ref()
                    .is_some_and(|scene| scene.selectable_text_at(point)) =>
                {
                    CursorIcon::Text
                }
                _ => CursorIcon::Default,
            }
        };
        self.apply_pointer_cursor(
            event_loop,
            hit.as_ref().and_then(|hit| hit.cursor.as_deref()),
            cursor,
        );
        // Plain motion over the same semantic target only updates the core's
        // pointer coordinates and platform cursor. JS/DOM mutations wake us
        // through BrowserWake; there is no reason to rebuild and rasterize an
        // identical full page at the mouse-reporting rate.
        if visual_changed {
            self.request_redraw();
        }
    }

    fn handle_pointer_button(&mut self, state: ElementState, button: MouseButton) {
        if self.unload_prompt.is_none() && self.input_picker_button(state, button) {
            return;
        }
        if (self.tab.select_popup.is_some() || self.tab.select_popup_swallow_release)
            && self.select_popup_pointer_button(
                state == ElementState::Pressed,
                button == MouseButton::Left,
            )
        {
            self.cancel_range_drag();
            return;
        }
        if self.unload_prompt_pointer_button(state, button) {
            self.cancel_range_drag();
            return;
        }
        if self.context_menu_pointer_button(state, button) {
            self.cancel_range_drag();
            return;
        }
        if self.pointer_lock.is_none() && self.chrome_pointer_button(state, button) {
            return;
        }
        if self.pointer_lock.is_some() {
            let button = match button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
                MouseButton::Back => 3,
                MouseButton::Forward => 4,
                MouseButton::Other(n) => n as i16,
            };
            self.dispatch(UserAction::LockedPointerButton {
                button,
                pressed: state == ElementState::Pressed,
            });
            return;
        }
        self.rollback_editor_preview_for_pointer();
        let dragging_input = self
            .tab
            .terminal
            .as_ref()
            .is_some_and(|terminal| terminal.line_input.selecting);
        if (dragging_input || self.over_terminal_input())
            && !(state == ElementState::Released
                && self
                    .tab
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| terminal.mouse_button.is_some()))
        {
            if button == MouseButton::Left {
                if state == ElementState::Pressed {
                    if self.tab.focus != FocusTarget::Page {
                        self.set_focus(FocusTarget::Page);
                    }
                    self.clear_text_selection();
                    self.pressed_control = None;
                    self.tab.pressed_hit = None;
                    self.move_terminal_input_pointer(self.modifiers.shift_key());
                }
                if let Some(terminal) = &mut self.tab.terminal {
                    terminal.line_input.selecting = state == ElementState::Pressed;
                }
            }
            return;
        }
        let terminal_button = match button {
            MouseButton::Left => Some(0),
            MouseButton::Middle => Some(1),
            MouseButton::Right => Some(2),
            _ => None,
        };
        if let Some(button) = terminal_button {
            let action = if state == ElementState::Pressed {
                trust::terminal::MouseAction::Press(button)
            } else {
                trust::terminal::MouseAction::Release(button)
            };
            if self.terminal_mouse(action) {
                return;
            }
        }
        let button = translate_button(button);
        let button_id = match button {
            PointerButton::Primary => 0,
            PointerButton::Auxiliary => 1,
            PointerButton::Secondary => 2,
            PointerButton::Back => 3,
            PointerButton::Forward => 4,
            PointerButton::Other(n) => n as i16,
        };
        let button_mask = 1_u16.checked_shl(button_id as u32).unwrap_or(0);
        let chrome_owned = self.tab.heart_drag.is_some()
            || self
                .scene
                .as_ref()
                .and_then(|scene| scene.control_at(self.pointer))
                .is_some();
        // A page-owned drag must receive its release even over browser chrome.
        // The actor resolves DOM pointer capture against its canonical tree.
        if !chrome_owned
            || (state == ElementState::Released && self.page_pointer_buttons & button_mask != 0)
        {
            if state == ElementState::Pressed {
                self.page_pointer_buttons |= button_mask;
            } else {
                self.page_pointer_buttons &= !button_mask;
            }
            {
                let hit = self
                    .scene
                    .as_ref()
                    .and_then(|scene| scene.page_hit_at(self.pointer));
                let actor = hit.as_ref().and_then(|hit| hit.actor);
                let position = self.scene.as_ref().map_or(self.pointer, |scene| {
                    CssPoint::new(
                        self.pointer.x - scene.content_viewport.x,
                        self.pointer.y - scene.content_viewport.y,
                    )
                });
                let pressed = state == ElementState::Pressed;
                let mut metadata = self.pointer_metadata();
                let was_range_drag = self.range_drag.is_some();
                if button_id == 0 {
                    metadata.range = self.range_pointer_button(hit.as_ref(), pressed);
                }
                // Selection API §2: the primary press and release carry the
                // selection gesture; a secondary release asks the page
                // whether the context menu shows, unless Shift bypasses it.
                metadata.selection = match (button_id, pressed) {
                    (0, true) if self.range_drag.is_none() => {
                        self.page_press_selection(hit.as_ref())
                    }
                    (0, false) if !was_range_drag => self.end_selection_gesture(),
                    (2, false) if self.context_menu_available() => Some(
                        trust::js::PointerSelection::new(None, self.tab.text_selection.serial),
                    ),
                    _ => None,
                };
                metadata.bypass_context_menu = button_id == 2 && self.modifiers.shift_key();
                self.dispatch(UserAction::PagePointerButton {
                    actor,
                    position,
                    pressed,
                    button: button_id,
                    metadata,
                });
            }
            self.dispatch(UserAction::PointerButton {
                position: self.pointer,
                button,
                state: if state == ElementState::Pressed {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                },
            });
        }
        if state == ElementState::Released {
            self.tab.text_selection.gesture = None;
            if self.tab.browser.drag_feedback().is_some() {
                self.tab.pressed_hit = None;
                return;
            }
            if self.tab.heart_drag.take().is_some() {
                self.request_redraw();
                return;
            }
            match button {
                PointerButton::Back => self.dispatch(UserAction::Back),
                PointerButton::Forward => self.dispatch(UserAction::Forward),
                PointerButton::Secondary if !chrome_owned => {
                    self.request_page_context_menu(self.modifiers.shift_key(), false);
                }
                PointerButton::Primary => {
                    let control = self
                        .scene
                        .as_ref()
                        .and_then(|scene| scene.control_at(self.pointer));
                    if let Some(control) = control
                        && self.pressed_control.take() == Some(control)
                    {
                        self.activate_control(control);
                        self.tab.pressed_hit = None;
                        return;
                    }
                    let released = self
                        .scene
                        .as_ref()
                        .and_then(|scene| scene.page_hit_at(self.pointer))
                        .filter(|hit| hit.link.is_some() || hit.actor.is_some());
                    if std::env::var_os("TRUST_DESKTOP_TRACE").is_some() {
                        eprintln!(
                            "desktop: primary release pressed={:?} released={released:?}",
                            self.tab.pressed_hit
                        );
                    }
                    let click_target = self.tab.pressed_hit.take().zip(released).and_then(
                        |(pressed, released)| {
                            let parents = self
                                .tab
                                .page_layout
                                .as_ref()
                                .map(|page| &page.document.parents);
                            click_target_for_hits(&pressed, &released, parents)
                        },
                    );
                    if std::env::var_os("TRUST_DESKTOP_TRACE").is_some() {
                        eprintln!("desktop: primary click target={click_target:?}");
                    }
                    // UI Events #handle-native-mouse-click: a live page's
                    // actor decides from its own hit tests whether the release
                    // generates a click and runs it with its activation
                    // behavior. The frontend keeps only its native control
                    // duties; a static page has no actor, so it activates here.
                    if let Some(target) = click_target {
                        if self.tab.browser.page_is_live() {
                            self.native_pointer_activation(target);
                        } else if (self.modifiers.control_key()
                            || self.modifiers.super_key()
                            || self.modifiers.shift_key())
                            && let Some((link, _)) = self.hyperlink_at(self.pointer, false)
                        {
                            // The user's preference to follow the hyperlink
                            // in a new top-level traversable (HTML
                            // #following-hyperlinks-2), as a live page's
                            // actor reads it: Ctrl (or Meta) for a tab in the
                            // background, with Shift (or Shift alone) one in
                            // front.
                            self.open_link_in_new_tab(link, self.modifiers.shift_key());
                        } else if !self.step_number_from_pointer(&target) {
                            self.activate_page_hit(target);
                        }
                    }
                }
                PointerButton::Auxiliary if !chrome_owned => {
                    // A static page has no actor to fire `auxclick`; its
                    // hyperlinks follow the middle button into a new tab.
                    let pressed = self.aux_press_link.take();
                    if !self.tab.browser.page_is_live()
                        && let Some((link, address)) = self.hyperlink_at(self.pointer, false)
                        && pressed.as_deref() == Some(address.as_str())
                    {
                        self.open_link_in_new_tab(link, self.modifiers.shift_key());
                    }
                }
                _ => {}
            }
            self.pressed_control = None;
            self.tab.pressed_hit = None;
            return;
        }
        if button == PointerButton::Auxiliary && !chrome_owned {
            self.aux_press_link = self
                .hyperlink_at(self.pointer, false)
                .map(|(_, address)| address);
        }
        if button != PointerButton::Primary {
            return;
        }
        let scrollbar_press = self.scene.as_ref().and_then(|scene| {
            HeartDrag::begin(
                scene,
                scene.control_at(self.pointer)?,
                self.pointer,
                self.tab.browser.document_generation(),
            )
        });
        if let Some((drag, on_rail)) = scrollbar_press {
            self.cancel_heart_glide();
            self.tab.heart_drag = Some(drag);
            if on_rail {
                // A rail press is an instant user scroll to that track
                // fraction. Keeping the drag capture makes press-and-scrub a
                // natural extension of the same CSSOM View scroll operation.
                self.seek_heart_drag(drag, self.pointer);
            }
            self.apply_cursor_icon(CursorIcon::Grabbing);
            self.request_redraw();
            return;
        }
        self.pressed_control = self
            .scene
            .as_ref()
            .and_then(|scene| scene.control_at(self.pointer));
        if self.pressed_control.is_some() {
            return;
        }
        self.tab.pressed_hit = self
            .scene
            .as_ref()
            .and_then(|scene| scene.page_hit_at(self.pointer))
            .filter(|hit| hit.link.is_some() || hit.actor.is_some());
        let clicked_form = self
            .tab
            .pressed_hit
            .as_ref()
            .and_then(|hit| self.form_target_for_hit(hit));
        let keeps_editor = matches!(self.tab.focus, FocusTarget::Form { form, field }
            if clicked_form == Some((form, field)));
        if !keeps_editor {
            // All page hits can end editing, including plain DOM text with an
            // actor but no activation behavior. Commit before blur handlers or
            // the following click can read/submit the field's value.
            self.finish_text_edit();
            self.tab.form_editor = None;
            self.tab.keyboard_target = None;
            self.set_focus(FocusTarget::Page);
        }
        // A live page's pointerdown/mousedown task performs focusing only if
        // its default was not canceled. Static pages have no DOM focus task;
        // the selection gesture began with the page's press above.
    }

    fn handle_scroll(&mut self, delta: MouseScrollDelta, phase: TouchPhase) {
        if self.tab.browser.drag_feedback().is_some() {
            return;
        }
        if self.pointer_lock.is_some() {
            let (dx, dy) = match delta {
                MouseScrollDelta::LineDelta(x, y) => (-f64::from(x) * 40.0, -f64::from(y) * 40.0),
                MouseScrollDelta::PixelDelta(p) => (
                    -p.x / self.metrics.scale_factor.get(),
                    -p.y / self.metrics.scale_factor.get(),
                ),
            };
            self.dispatch(UserAction::LockedWheel { dx, dy });
            return;
        }
        if self.input_picker_scroll(delta) {
            return;
        }
        if self.chrome_scroll(delta) {
            return;
        }
        if self.select_popup_scroll(delta) {
            return;
        }
        // Scrolling dismisses the context menu, as a platform menu's
        // outside interaction does.
        if self.context_menu.is_some() {
            self.close_context_menu();
            return;
        }
        if self
            .scene
            .as_ref()
            .and_then(|scene| scene.control_at(self.pointer))
            .is_some_and(|control| matches!(control, ControlId::Command | ControlId::CommandPanel))
        {
            return;
        }
        self.cancel_heart_glide();
        let dy = match delta {
            MouseScrollDelta::LineDelta(_, y) => -y * 40.0,
            MouseScrollDelta::PixelDelta(position) => {
                (-position.y / self.metrics.scale_factor.get()) as f32
            }
        };
        if dy != 0.0 && self.terminal_mouse(trust::terminal::MouseAction::Wheel(dy < 0.0)) {
            return;
        }
        if let Some(terminal) = &mut self.tab.terminal {
            let (_, height) = terminal.view.cell_size();
            terminal.wheel_remainder -= dy / height;
            let lines = terminal.wheel_remainder.trunc() as i32;
            terminal.wheel_remainder -= lines as f32;
            terminal.view.scroll(lines);
            self.request_redraw();
            return;
        }
        let mut remaining = page_wheel_delta(delta, self.metrics.scale_factor);
        let (target_hint, chain) = self
            .scene
            .as_ref()
            .map(|scene| scene.wheel_target_at(self.pointer))
            .unwrap_or_default();
        if self.tab.browser.page_is_live() {
            let Some(scene) = &self.scene else { return };
            if !scene.content_viewport.contains(self.pointer) {
                return;
            }
            let actor_default = self.tab.browser.wheel_needs_actor_default();
            let input = trust::js::WheelInput {
                target_hint,
                position: CssPoint::new(
                    self.pointer.x - scene.content_viewport.x,
                    self.pointer.y - scene.content_viewport.y,
                ),
                delta: remaining,
                metadata: self.pointer_metadata(),
                at: std::time::Instant::now(),
                begins: phase == TouchPhase::Started,
                ends: matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled),
                frontend_default: !actor_default,
                chain: chain
                    .iter()
                    .filter_map(|container| {
                        Some(trust::js::WheelScrollport {
                            node: container.actor?,
                            axes: [container.horizontal, container.vertical],
                            contain_overscroll: container.contain_overscroll,
                        })
                    })
                    .collect(),
            };
            // A proven uncancelable event still runs in the actor's input
            // order ahead of the canonical scroll positions. The existing
            // retained default can update pixels without waiting for JS.
            self.dispatch(UserAction::PageWheel(input));
            if actor_default {
                return;
            }
        }
        for mut container in chain {
            // Accumulate wheel samples even before their first redraw, including
            // static documents which have no actor.
            let key = container.actor.unwrap_or(container.node);
            let committed = container
                .actor
                .and_then(|id| self.tab.browser.interaction().nested_scroll.get(&id));
            if let Some(offset) = committed.or_else(|| {
                self.tab
                    .page_layout
                    .as_ref()
                    .and_then(|cache| cache.scroll_offsets.get(&key))
            }) {
                container.offset = *offset;
            }
            let (next, residual) = scroll_container_delta(&container, remaining);
            if next != container.offset {
                self.set_nested_scroll_offset(container.node, container.actor, next);
            }
            // CSS Overflow 3 §2.3 and CSSOM View's scrolling model allow a
            // user scroll to continue to the ancestor scrollport when the
            // targeted overflow:auto box reaches an edge. This is essential
            // for auto-height wrappers such as Erome's #main: it is reported
            // as a scroll container, but its own range is zero.
            remaining = residual;
            if remaining.x.abs() <= f32::EPSILON && remaining.y.abs() <= f32::EPSILON {
                return;
            }
        }
        let Some(scene) = &self.scene else { return };
        let max_x = (scene.page_size.width - scene.content_viewport.width).max(0.0);
        let max_y = (scene.page_size.height - scene.content_viewport.height).max(0.0);
        let current = self.tab.browser.interaction().scroll;
        self.dispatch(UserAction::SetViewportScroll(CssPoint::new(
            (current.x + remaining.x).clamp(0.0, max_x),
            (current.y + remaining.y).clamp(0.0, max_y),
        )));
    }

    fn seek_heart_drag(&mut self, drag: HeartDrag, point: CssPoint) {
        if drag.generation != self.tab.browser.document_generation() {
            return;
        }
        let Some(scene) = &self.scene else { return };
        let content = scene.content_viewport;
        let current = self.tab.browser.interaction().scroll;
        let target = match drag.axis {
            ScrollbarAxis::Vertical => {
                let reserve_corner =
                    scene.page_size.width > scene.content_viewport.width + f32::EPSILON;
                let (start, end) = vertical_heart_track(content, reserve_corner);
                let fraction = scrollbar_track_fraction(point.y - drag.pointer_offset, start, end);
                let principal = scene.principal_scrollport();
                if principal.map(|container| container.node) != drag.scrollport {
                    return;
                }
                if let Some(container) = principal {
                    let [_, (min, max)] = container.scroll_limits();
                    let actor = container.actor;
                    let node = container.node;
                    let key = actor.unwrap_or(node);
                    let offset = actor
                        .and_then(|actor| self.tab.browser.interaction().nested_scroll.get(&actor))
                        .or_else(|| self.tab.page_layout.as_ref()?.scroll_offsets.get(&key))
                        .copied()
                        .unwrap_or(container.offset);
                    let next = CssPoint::new(offset.x, min + fraction * (max - min));
                    if next != offset {
                        self.set_nested_scroll_offset(node, actor, next);
                    }
                    return;
                }
                CssPoint::new(
                    current.x,
                    scrollbar_position(fraction, scene.page_size.height, content.height),
                )
            }
            ScrollbarAxis::Horizontal => {
                let reserve_corner = scene.page_size.height > 0.0;
                let (start, end) = horizontal_heart_track(content, reserve_corner);
                let fraction = scrollbar_track_fraction(point.x - drag.pointer_offset, start, end);
                CssPoint::new(
                    scrollbar_position(fraction, scene.page_size.width, content.width),
                    current.y,
                )
            }
        };
        self.dispatch(UserAction::SetViewportScroll(target));
    }

    fn set_nested_scroll_offset(&mut self, node: usize, actor: Option<usize>, offset: CssPoint) {
        if let Some(cache) = &mut self.tab.page_layout {
            cache.scroll_offsets.insert(actor.unwrap_or(node), offset);
        }
        self.tab.image_schedule_key = None;
        self.dispatch(UserAction::SetNestedScroll {
            actor,
            top: offset.y,
            left: offset.x,
        });
    }

    fn scroll_to_fragment(&mut self) {
        let Some(page) = &self.tab.page_layout else {
            return;
        };
        if page.generation != self.tab.browser.document_generation() {
            return;
        }
        if self
            .tab
            .browser
            .current_page()
            .is_some_and(|current| current.revision() != page.revision)
        {
            return;
        }
        let Some(fragment) = self.tab.browser.take_fragment_request() else {
            return;
        };
        let target =
            trust::fragment::position(&fragment, &page.document.fragment_y, Some(0.0)).flatten();
        if let Some(y) = target {
            let max_y =
                (page.layout.paint.height - self.tab.browser.snapshot().viewport.height).max(0.0);
            self.dispatch(UserAction::SetViewportScroll(CssPoint::new(
                self.tab.browser.interaction().scroll.x,
                y.clamp(0.0, max_y),
            )));
        }
    }

    fn update_accessibility(&mut self, initial: bool) {
        let viewport = self
            .scene
            .as_ref()
            .map(|scene| scene.content_viewport)
            .unwrap_or(CssRect::new(0.0, 0.0, self.metrics.css.width, 0.0));
        let scroll = self.tab.browser.interaction().scroll;
        let tab_strip = self.access_tab_strip();
        let Some(adapter) = &mut self.accessibility else {
            return;
        };
        adapter.update_if_active(|| {
            build_accessibility_update(
                AccessibilityFrame {
                    metrics: self.metrics,
                    page: self.tab.page_layout.as_ref(),
                    focus: self.tab.focus,
                    content_viewport: viewport,
                    scroll,
                    keyboard_node: self.tab.keyboard_target.as_ref().map(|target| target.node),
                    command_prompt: self.tab.browser.prompt(),
                    command_value: (self.tab.focus == FocusTarget::Command).then(|| {
                        if self.tab.browser.prompt().is_some_and(|p| p.sensitive) {
                            "Sensitive input"
                        } else {
                            self.tab.command.raw_text()
                        }
                    }),
                    find_value: (self.tab.focus == FocusTarget::Find)
                        .then(|| self.tab.find.raw_text()),
                    terminal_text: self
                        .tab
                        .terminal
                        .as_ref()
                        .map(|terminal| terminal.view.terminal.visible_text()),
                    terminal_input: self
                        .tab
                        .terminal
                        .as_ref()
                        .filter(|terminal| terminal.connected && !terminal.char_mode())
                        .map(|terminal| {
                            (
                                terminal.line_editor.text(),
                                terminal.view.terminal.remote_echo(),
                            )
                        }),
                    context_menu: self.context_menu.as_ref(),
                    unload_prompt: self.unload_prompt.as_ref(),
                    tab_strip,
                },
                initial,
            )
        });
    }

    fn handle_access_action(&mut self, request: ActionRequest) {
        if self.unload_prompt_access_action(&request) {
            return;
        }
        // The prompt is modal: nothing else acts while it shows.
        if self.unload_prompt.is_some() {
            return;
        }
        if self.tab_strip_access_action(&request) {
            return;
        }
        match request.target_node {
            AccessNodeId(id)
                if id >= ACCESS_CONTEXT_MENU_ITEMS
                    && self.context_menu.as_ref().is_some_and(|menu| {
                        ((id - ACCESS_CONTEXT_MENU_ITEMS) as usize) < menu.items.len()
                    }) =>
            {
                let index = (id - ACCESS_CONTEXT_MENU_ITEMS) as usize;
                match request.action {
                    AccessAction::Click => self.activate_context_menu_item(index),
                    AccessAction::Focus => {
                        if let Some(menu) = &mut self.context_menu
                            && menu.items[index].enabled
                        {
                            menu.highlighted = Some(index);
                            self.request_overlay_redraw();
                        }
                    }
                    _ => {}
                }
            }
            ACCESS_TERMINAL | ACCESS_TERMINAL_INPUT if request.action == AccessAction::Focus => {
                self.set_focus(FocusTarget::Page)
            }
            ACCESS_COMMAND => match request.action {
                AccessAction::Focus | AccessAction::Click => {
                    if self.tab.gemini_input {
                        self.set_focus(FocusTarget::Command);
                    } else {
                        self.open_command(false);
                    }
                }
                AccessAction::SetValue | AccessAction::ReplaceSelectedText => {
                    if let Some(ActionData::Value(value)) = request.data {
                        self.tab.command.set_text(&value);
                        self.set_focus(FocusTarget::Command);
                    }
                }
                _ => {}
            },
            ACCESS_FIND => match request.action {
                AccessAction::Focus | AccessAction::Click => self.set_focus(FocusTarget::Find),
                AccessAction::SetValue | AccessAction::ReplaceSelectedText => {
                    if let Some(ActionData::Value(value)) = request.data {
                        self.tab.find.set_text(&value);
                        self.set_focus(FocusTarget::Find);
                    }
                }
                _ => {}
            },
            AccessNodeId(id) if id >= PAGE_ACCESS_BASE + SemanticTree::DOM_BASE => {
                let semantic = id - PAGE_ACCESS_BASE;
                let (node, occurrence) = if semantic >= SemanticTree::EXTRA_AREA_BASE {
                    let Some(page) = &self.tab.page_layout else {
                        return;
                    };
                    let nodes = &page.document.semantics.nodes;
                    let index = (semantic - SemanticTree::EXTRA_AREA_BASE) as usize;
                    let Some(node) = nodes
                        .get(index)
                        .filter(|n| n.id == semantic)
                        .and_then(|n| n.dom_node)
                    else {
                        return;
                    };
                    (
                        node,
                        nodes[..index]
                            .iter()
                            .filter(|n| n.dom_node == Some(node))
                            .count(),
                    )
                } else {
                    ((semantic - SemanticTree::DOM_BASE) as usize, 0)
                };
                // HTML custom option boxes take focus and activate
                // through their own nodes. Resolving the hit up to its
                // form field would activate the parent select again.
                if matches!(request.action, AccessAction::Click | AccessAction::Focus)
                    && self.tab.browser.page_is_live()
                    && self.tab.page_layout.as_ref().is_some_and(|page| {
                        page.document.semantics.nodes.iter().any(|entry| {
                            entry.id == semantic
                                && entry.role == SemanticRole::Option
                                && !entry.disabled
                        }) && page
                            .document
                            .forms
                            .iter()
                            .flat_map(|form| &form.fields)
                            .filter_map(|field| field.select.as_deref())
                            .any(|control| {
                                control.custom_picker
                                    && control
                                        .options
                                        .iter()
                                        .any(|option| option.live_node == Some(node))
                            })
                    })
                {
                    if request.action == AccessAction::Focus {
                        self.dispatch(UserAction::PageFocus { actor: Some(node) });
                    } else {
                        self.dispatch(UserAction::Activate(Link::JsClick {
                            node,
                            href: String::new(),
                        }));
                    }
                    return;
                }
                let control = self
                    .tab
                    .page_layout
                    .as_ref()
                    .and_then(|page| page.document.controls.get(&node).copied());
                if let Some((form, field)) = control {
                    if self.range_accessibility_action(form, field, &request) {
                        return;
                    }
                    if matches!(
                        request.action,
                        AccessAction::Increment | AccessAction::Decrement
                    ) {
                        self.step_number_control(
                            form,
                            field,
                            if request.action == AccessAction::Increment {
                                1
                            } else {
                                -1
                            },
                        );
                    } else if let Some(ActionData::Value(value)) = request.data {
                        self.set_field_value(form, field, value.into(), None);
                    } else if request.action == AccessAction::Click {
                        self.activate_form_control(form, field);
                    } else {
                        self.focus_form(form, field);
                    }
                } else {
                    let target = self.scene.as_ref().and_then(|scene| {
                        scene
                            .interactive_hits()
                            .into_iter()
                            .filter(|target| target.node == node)
                            .nth(occurrence)
                    });
                    if let Some(target) = target {
                        if request.action == AccessAction::Click {
                            self.activate_page_hit(target);
                        } else if matches!(
                            request.action,
                            AccessAction::Focus | AccessAction::ScrollIntoView
                        ) {
                            self.scroll_page_target_into_view(target.node, target.rect);
                            self.tab.keyboard_target = Some(target);
                            self.set_focus(FocusTarget::Page);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// The window's share of the event loop's turns, which `DesktopApp`
/// (`windowing`) routes to it.
impl DesktopWindow {
    /// The loop is about to wait: when this window needs it to wake.
    fn about_to_wait(&mut self) -> Option<Instant> {
        if self.closed {
            return None;
        }
        self.service_file_drag();
        if std::mem::take(&mut self.tab.browser_events_pending) {
            let outcome = self.process_browser_events();
            if outcome.invalidated {
                self.scroll_to_fragment();
                self.request_redraw();
            }
        }
        // Background pages keep running; their events are drained after
        // the shown tab's, so the actor channels never back up.
        self.service_background_tabs();
        if self.closed {
            return None;
        }
        // A fullscreen request the window manager never resized for is
        // answered at its deadline.
        self.answer_fullscreen_request(false);
        self.service_chrome_tick();
        self.service_sleep_check();
        let texture_retirement = match &self.renderer {
            Some(DesktopRenderer::Hybrid(renderer)) => {
                renderer.poll_texture_retirement(Instant::now())
            }
            _ => None,
        };
        self.fullscreen_reply
            .map(|(_, since)| since + FULLSCREEN_REPLY_DEADLINE)
            .into_iter()
            .chain(self.chrome_tick.deadline)
            .chain(self.sleep_check_scheduled)
            .chain(texture_retirement)
            .min()
    }

    /// The event loop resumed, or this window was just opened: create its
    /// native window, surface and renderer. A window that cannot present
    /// closes.
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.closed {
            return;
        }
        self.force_full_raster = true;
        self.window_focused = true;
        self.tab.image_schedule_key = None;
        if self.window.is_none() {
            let attributes = self.native_window_attributes();
            match event_loop.create_window(attributes) {
                Ok(window) => {
                    let window = Arc::new(window);
                    self.accessibility = Some(AccessAdapter::with_event_loop_proxy(
                        event_loop,
                        &window,
                        self.event_proxy.event_loop().clone(),
                    ));
                    window.set_visible(true);
                    self.window = Some(window);
                }
                Err(error) => {
                    eprintln!("trust-desktop: could not create window: {error}");
                    self.close_now();
                    return;
                }
            }
        }
        if self.context.is_none() {
            match Context::new(event_loop.owned_display_handle()) {
                Ok(context) => self.context = Some(context),
                Err(error) => {
                    eprintln!("trust-desktop: could not create software context: {error}");
                    self.close_now();
                    return;
                }
            }
        }
        if let Some(address) = self.tab.initial_navigation.take() {
            // Use the native viewport for the initial navigation (HTML
            // #navigate). Its fetch can overlap adapter and surface setup.
            self.update_metrics(None);
            self.navigate(address);
        }
        if self.renderer.is_none() {
            if let Err(error) = self.initialize_renderer(event_loop) {
                eprintln!("trust-desktop: could not initialize renderer: {error}");
                self.close_now();
                return;
            }
        } else if let Some(DesktopRenderer::Hybrid(renderer)) = &mut self.renderer {
            let Some(window) = &self.window else { return };
            if let Err(error) = renderer.resume(Arc::clone(window)) {
                eprintln!(
                    "trust-desktop: could not resume Hybrid ({error}); switching to Vello CPU"
                );
                self.renderer = Some(DesktopRenderer::Cpu(CpuDesktopRenderer::new()));
                if let Err(error) = self.ensure_software_surface() {
                    eprintln!("trust-desktop: CPU fallback unavailable: {error}");
                    self.close_now();
                    return;
                }
            }
        } else if let Err(error) = self.ensure_software_surface() {
            eprintln!("trust-desktop: could not resume software surface: {error}");
            self.close_now();
            return;
        }
        // The compositor may have configured the window during setup. The
        // controller coalesces equal dimensions on this and later resumes.
        self.update_metrics(None);
        self.set_focus(self.tab.focus);
        let _outcome = self.process_browser_events();
        self.request_redraw();
    }

    fn suspended(&mut self) {
        self.clear_strip_press();
        self.scoped_ime_cursor = None;
        self.cancel_range_drag();
        self.release_native_pointer_lock(true);
        self.force_full_raster = true;
        self.window_focused = false;
        self.set_active_animations(HashSet::new());
        if let Some(DesktopRenderer::Hybrid(renderer)) = &mut self.renderer {
            renderer.suspend();
        }
        self.surface = None;
    }

    fn device_event(&mut self, event: &DeviceEvent) {
        if !self.window_focused {
            return;
        }
        let Some(lock) = self.pointer_lock.as_ref() else {
            return;
        };
        if let &DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            if !dx.is_finite() || !dy.is_finite() {
                return;
            }
            if lock.confined
                && let Some(window) = &self.window
            {
                // X11 offers confinement rather than a stationary cursor.
                // Raw device deltas remain authoritative; ignore warp-generated
                // CursorMoved events and keep the hidden cursor off the edges.
                let _ = window.set_cursor_position(LogicalPosition::new(
                    self.metrics.css.width / 2.0,
                    self.metrics.css.height / 2.0,
                ));
            }
            self.dispatch(UserAction::PointerMotion { dx, dy });
        }
    }

    fn user_event(&mut self, event: DesktopEvent) {
        match event {
            DesktopEvent::Bookmarks(completion) => self.on_bookmark(completion),
            DesktopEvent::BrowserWake => {
                // Native key/pointer events in this turn get first service.
                // A wake must not drain a continuously refilled page queue
                // ahead of window input.
                self.tab.browser_events_pending = true;
            }
            DesktopEvent::StripTick => {
                self.strip_tick_scheduled = false;
                self.schedule_strip_tick();
                if self.background_loading_since.is_some() {
                    self.request_strip_redraw();
                }
            }
            DesktopEvent::DownloadFinished { path, result, open } => {
                self.finish_download(path, result, open);
            }
            DesktopEvent::FilesPicked { request, files } => {
                // HTML #show-the-picker,-if-applicable: the selection or
                // cancellation belongs to the element that opened the picker.
                // Generations are local to a controller, so identify the tab as
                // well as its document, including while that tab is hidden.
                if let Some(owner) = self.file_dialog.take() {
                    if owner.tab == self.tab.id
                        && owner.generation == self.tab.browser.document_generation()
                    {
                        self.dispatch(UserAction::FilePickerResult { request, files });
                    } else if let Some(tab) = self.tabs.awake_mut(owner.tab)
                        && owner.generation == tab.browser.document_generation()
                    {
                        tab.browser
                            .handle_action(UserAction::FilePickerResult { request, files });
                    }
                }
                self.sync_file_pickers();
                self.request_redraw();
            }
            DesktopEvent::FileDragTick { session } => self.file_drag_iteration(session),
            DesktopEvent::SelectionAutoscroll => self.selection_autoscroll_tick(),
            DesktopEvent::NewWindowDue(serial) => self.open_pending_new_window(serial, None),
            DesktopEvent::ImageLoaded {
                generation,
                image_epoch,
                handle,
                source,
                result,
            } => {
                if generation != self.tab.browser.document_generation()
                    || !self.tab.image_loads.accepts(generation, image_epoch)
                {
                    return;
                }
                let success = result.is_ok();
                if !self.tab.image_loads.finish(handle, success) {
                    return;
                }
                self.tab.image_tasks.remove(&handle);
                match result {
                    Ok(decoded) => {
                        let trust::img::DecodedGraphicalImage {
                            image,
                            animation,
                            cursor_hotspot,
                        } = decoded;
                        if let Some(hotspot) = cursor_hotspot {
                            self.cursor_hotspots.insert(handle, hotspot);
                        }
                        let size = (image.width, image.height);
                        self.tab.decoded_images_pending_layout |=
                            self.tab.image_sizes.insert(source, size) != Some(size);
                        let evicted = self.image_store.insert(handle, image);
                        self.handle_decoded_image_evictions(evicted);
                        let mut animation_registered = false;
                        if let Some(animation) = animation
                            && self.image_store.contains(handle)
                        {
                            let worker_source = animation.clone();
                            let evicted = self.tab.animation_sources.insert(handle, animation);
                            for old in evicted {
                                self.animations.unregister(old);
                                self.image_store.remove(old);
                                self.tab.image_loads.retry_evicted(old);
                                self.tab.active_animations.remove(&old);
                                self.tab.image_schedule_key = None;
                            }
                            if self.tab.animation_sources.contains(handle) {
                                self.animations.register(
                                    generation,
                                    image_epoch,
                                    handle,
                                    worker_source,
                                );
                                animation_registered = true;
                            }
                        }
                        // An existing image command can use the new pixels
                        // immediately. Keep intrinsic-size relayout batched,
                        // including when unrelated requests are still pending.
                        if self.presented_image_revisions.contains_key(&handle) {
                            self.request_redraw();
                        }
                        if animation_registered {
                            // The visibility schedule may already have been
                            // cached while this handle was still a pending
                            // static image. Recompute it immediately so a
                            // visible animation becomes active without waiting
                            // for the gallery relayout timer or another scroll.
                            self.tab.image_schedule_key = None;
                            self.request_redraw();
                        }
                    }
                    Err(error) => {
                        if std::env::var_os("TRUST_DESKTOP_TRACE").is_some() {
                            eprintln!("desktop: image {source} failed: {error}");
                        }
                        // A pending image was represented by the CSS default
                        // object size. Relayout once it becomes broken so the
                        // HTML alt-text rendering path replaces that box.
                        self.tab.decoded_images_pending_layout = true;
                    }
                }
                if let Some(page) = self
                    .tab
                    .page_layout
                    .as_ref()
                    .map(|page| page.document.base.clone())
                {
                    self.pump_image_loads(generation, image_epoch, &page);
                }
                self.flush_images_when_settled(generation, image_epoch);
            }
            DesktopEvent::LazyImagesResumed {
                generation,
                image_epoch,
            } => {
                if generation == self.tab.browser.document_generation()
                    && self.tab.image_loads.accepts(generation, image_epoch)
                {
                    self.tab.image_loads.lazy_wake = None;
                    self.tab.image_schedule_key = None;
                    self.request_redraw();
                }
            }
            DesktopEvent::ImagesReady {
                generation,
                image_epoch,
            } => {
                if std::env::var_os("TRUST_DESKTOP_TRACE").is_some() {
                    eprintln!(
                        "desktop: images-ready dirty={} pending={}",
                        self.tab.decoded_images_pending_layout,
                        self.tab.image_loads.pending.len()
                    );
                }
                if generation != self.tab.browser.document_generation()
                    || !self.tab.image_loads.accepts(generation, image_epoch)
                {
                    return;
                }
                self.tab.image_flush_scheduled = false;
                if !self.tab.decoded_images_pending_layout {
                    return;
                }
                self.tab.decoded_images_pending_layout = false;
                if self.tab.browser.page_is_live()
                    && self.tab.image_sizes.len() > self.tab.image_sizes_sent
                    && !self.tab.browser.send_image_sizes(&self.tab.image_sizes)
                {
                    // The controller could not retain the handoff and retired
                    // the actor. Keep the dirty bit for the next static draw.
                    self.tab.decoded_images_pending_layout = true;
                    self.request_redraw();
                    return;
                }
                self.tab.image_sizes_sent = self.tab.image_sizes.len();
                self.relayout_cached_page();
                self.tab.image_schedule_key = None;
                self.request_redraw();
            }
            DesktopEvent::AnimationWake => {
                let mut redraw = false;
                for update in self.animations.drain() {
                    if update.generation != self.tab.browser.document_generation()
                        || !self
                            .tab
                            .image_loads
                            .accepts(update.generation, update.image_epoch)
                        || !self.tab.animation_sources.contains(update.handle)
                    {
                        continue;
                    }
                    match update.result {
                        Ok(image) if self.image_store.contains(update.handle) => {
                            let evicted = self.image_store.insert(update.handle, image);
                            self.handle_decoded_image_evictions(evicted);
                            redraw = true;
                        }
                        Ok(_) => {
                            // The decoded-frame LRU evicted this image. Stop
                            // producing invisible frames; the ordinary visible
                            // retry path can fetch/decode it again if needed.
                            self.tab.animation_sources.remove(update.handle);
                            self.animations.unregister(update.handle);
                            self.tab.image_loads.retry_evicted(update.handle);
                            self.tab.image_schedule_key = None;
                            redraw = true;
                        }
                        Err(error) => {
                            if std::env::var_os("TRUST_DESKTOP_TRACE").is_some() {
                                eprintln!("desktop: animation frame failed: {error}");
                            }
                            // Graceful degradation: retain the last complete
                            // canvas as a static image and release source data.
                            self.tab.animation_sources.remove(update.handle);
                            self.animations.unregister(update.handle);
                        }
                    }
                }
                if redraw {
                    self.request_redraw();
                }
            }
            DesktopEvent::MediaFrame => {
                if self.shows_new_video_frame() {
                    self.video_redraw_pending = true;
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            DesktopEvent::Access(event) => match event.window_event {
                accesskit_winit::WindowEvent::InitialTreeRequested => {
                    self.update_accessibility(true)
                }
                accesskit_winit::WindowEvent::ActionRequested(request) => {
                    self.handle_access_action(request)
                }
                accesskit_winit::WindowEvent::AccessibilityDeactivated => {}
            },
            DesktopEvent::Telnet {
                session,
                events,
                acknowledged,
            } => {
                let visible = self
                    .tab
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| terminal.id == session);
                if let Some(terminal) = self
                    .tab
                    .terminal
                    .as_mut()
                    .filter(|terminal| terminal.id == session)
                    .or_else(|| {
                        self.tab
                            .bookmark_terminal
                            .as_mut()
                            .filter(|terminal| terminal.id == session)
                    })
                {
                    let bells_before = terminal.view.terminal.callbacks().bells;
                    let input_before = (terminal.connected, terminal.char_mode());
                    let status = terminal.receive(session, events);
                    let input_changed = input_before != (terminal.connected, terminal.char_mode());
                    if visible {
                        if terminal.view.terminal.callbacks().bells != bells_before
                            && !self.window_focused
                            && let Some(window) = &self.window
                        {
                            window.request_user_attention(Some(
                                winit::window::UserAttentionType::Informational,
                            ));
                        }
                        if let Some(status) = status {
                            self.tab.browser.set_status(status);
                        }
                        if input_changed && self.tab.focus == FocusTarget::Page {
                            self.set_focus(FocusTarget::Page);
                        }
                        self.request_redraw();
                    }
                } else if let Some(tab) = self.tabs.awake_tabs_mut().find(|tab| {
                    tab.terminal
                        .as_ref()
                        .or(tab.bookmark_terminal.as_ref())
                        .is_some_and(|terminal| terminal.id == session)
                }) {
                    // A background tab's session keeps running: Telnet tabs
                    // never sleep, and their output is ready when shown.
                    let terminal = tab
                        .terminal
                        .as_mut()
                        .filter(|terminal| terminal.id == session)
                        .or(tab.bookmark_terminal.as_mut())
                        .expect("the session was found in this tab");
                    let bells_before = terminal.view.terminal.callbacks().bells;
                    let status = terminal.receive(session, events);
                    let rang = terminal.view.terminal.callbacks().bells != bells_before;
                    if let Some(status) = status {
                        tab.browser.set_status(status);
                    }
                    if rang && let Some(window) = &self.window {
                        window.request_user_attention(Some(
                            winit::window::UserAttentionType::Informational,
                        ));
                    }
                }
                let _ = acknowledged.send(());
            }
        }
    }

    /// Keep the native window's visibility independent of whichever tab is
    /// selected. A background tab picks up this state before it is shown.
    fn set_window_occluded(&mut self, occluded: bool) {
        self.window_occluded = occluded;
        self.dispatch(UserAction::Occluded(occluded));
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        if self.closed {
            return;
        }
        if let (Some(adapter), Some(window)) = (&mut self.accessibility, &self.window) {
            adapter.process_event(window, &event);
        }
        match event {
            WindowEvent::CloseRequested => {
                self.release_native_pointer_lock(false);
                // The pages decide first (HTML
                // #definitely-close-a-top-level-traversable).
                self.request_quit(false);
            }
            WindowEvent::Destroyed => {
                self.surface = None;
                self.renderer = None;
                self.window = None;
                self.close_now();
            }
            WindowEvent::ActivationTokenDone { serial, token } => {
                self.activation_token_done(serial, token);
            }
            WindowEvent::Resized(_) => {
                if std::env::var_os("TRUST_DESKTOP_TRACE").is_some() {
                    eprintln!("desktop: window resized");
                }
                self.close_context_menu();
                self.update_metrics(None);
                // The resized viewport went to the page first, on the same
                // channel, so its fullscreenchange observes the new size.
                self.answer_fullscreen_request(true);
                // Fullscreen API #ui: the window left fullscreen on its own.
                if self.page_fullscreen
                    && self.fullscreen_reply.is_none()
                    && self
                        .window
                        .as_ref()
                        .is_some_and(|window| window.fullscreen().is_none())
                {
                    self.page_fullscreen = false;
                    self.dispatch(UserAction::ExitFullscreen);
                }
                self.request_redraw();
            }
            WindowEvent::Moved(_) => {
                self.update_screen_position();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.update_metrics(Some(scale_factor));
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                let overlay = std::mem::take(&mut self.overlay_redraw_pending);
                let strip = std::mem::take(&mut self.strip_redraw_pending);
                let video = std::mem::take(&mut self.video_redraw_pending);
                let result = if consume_pending_redraw(&mut self.redraw_pending) {
                    self.draw()
                } else if overlay || strip || video {
                    // Only the tab strip, the overlays or video frames
                    // changed: repaint them over the retained composition.
                    self.draw_partial(strip, overlay, video)
                } else {
                    return;
                };
                if let Err(error) = result {
                    eprintln!("trust-desktop: draw failed: {error}");
                }
            }
            WindowEvent::Focused(focused) => {
                self.scoped_ime_cursor = None;
                self.window_focused = focused;
                if !focused {
                    self.clear_strip_press();
                    self.cancel_touches();
                    self.cancel_range_drag();
                    self.close_select_popup();
                    self.close_input_picker();
                    self.tab.input_picker_button = None;
                    self.close_context_menu();
                    self.release_native_pointer_lock(true);
                    self.page_pointer_buttons = 0;
                    self.composing = false;
                    self.tab.text_selection.gesture = None;
                    if let Some(terminal) = &mut self.tab.terminal {
                        terminal.line_input.selecting = false;
                    }
                    self.set_active_animations(HashSet::new());
                } else {
                    self.tab.image_schedule_key = None;
                }
                self.request_redraw();
                self.dispatch(UserAction::Focus(focused));
            }
            WindowEvent::Occluded(occluded) => {
                // Paint-only CSS animations stop requesting actor frames
                // while the window cannot be seen.
                self.set_window_occluded(occluded);
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
                self.dispatch(UserAction::InputModifiers(translate_modifiers(
                    self.modifiers,
                )));
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => self.handle_keyboard(event),
            WindowEvent::Ime(event) => self.handle_ime(event),
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer_inside = true;
                self.pointer_moved(
                    Some(event_loop),
                    self.metrics.physical_to_css(position.x, position.y),
                );
            }
            WindowEvent::CursorEntered { .. } => {
                self.pointer_inside = true;
                self.pointer_moved(Some(event_loop), self.pointer);
            }
            WindowEvent::CursorLeft { .. } => {
                if self.pointer_lock.is_some() {
                    return;
                }
                self.clear_strip_hover();
                self.pointer_inside = false;
                self.protocol_pointer_selection = false;
                self.tab.hovered_actor = None;
                self.tab.hovered_slider_part = None;
                self.tab.link_preview.clear();
                self.tab.heart_hover = None;
                self.dispatch(UserAction::PageHover {
                    actor: None,
                    position: CssPoint::default(),
                    metadata: self.pointer_metadata(),
                });
                self.request_redraw();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.handle_pointer_button(state, button)
            }
            // HTML #drag-and-drop-processing-model for files dragged in from
            // another application; see `NativeFileDrag`.
            WindowEvent::HoveredFile(path) => {
                NativeFileDrag::hover(&mut self.file_drag, &mut self.next_file_drag, path);
            }
            WindowEvent::DroppedFile(path) => NativeFileDrag::drop_file(&mut self.file_drag, path),
            WindowEvent::HoveredFileCancelled => {
                if let Some(drag) = self.file_drag.take()
                    && drag.entered
                {
                    self.dispatch(UserAction::FileDrag(trust::js::FileDrag::Leave));
                    self.request_redraw();
                }
                native_pointer::release();
            }
            WindowEvent::MouseWheel { delta, phase, .. } => self.handle_scroll(delta, phase),
            WindowEvent::Touch(touch) => {
                self.rollback_editor_preview_for_pointer();
                self.handle_touch(touch);
            }
            _ => {}
        }
    }
}

struct AccessibilityFrame<'a> {
    metrics: ViewportMetrics,
    page: Option<&'a PageLayoutCache>,
    focus: FocusTarget,
    content_viewport: CssRect,
    scroll: CssPoint,
    keyboard_node: Option<usize>,
    command_value: Option<&'a str>,
    command_prompt: Option<&'a trust::prompt::Prompt>,
    find_value: Option<&'a str>,
    terminal_text: Option<String>,
    terminal_input: Option<(String, bool)>,
    context_menu: Option<&'a context_menu::PageContextMenu>,
    unload_prompt: Option<&'a unload_prompt::UnloadPromptUi>,
    tab_strip: Option<window_chrome::AccessTabStrip>,
}

fn build_accessibility_update(frame: AccessibilityFrame<'_>, initial: bool) -> TreeUpdate {
    let AccessibilityFrame {
        metrics,
        page,
        focus,
        content_viewport,
        scroll,
        keyboard_node,
        command_value,
        command_prompt,
        find_value,
        terminal_text,
        terminal_input,
        context_menu,
        unload_prompt,
        tab_strip,
    } = frame;
    let mut nodes = Vec::new();
    let mut root = AccessNode::new(AccessRole::Window);
    root.set_label("TRust Desktop");
    root.set_bounds(AccessRect::new(
        0.0,
        0.0,
        f64::from(metrics.css.width),
        f64::from(metrics.css.height),
    ));
    root.set_transform(
        Affine::translate(AccessVec2::ZERO) * Affine::scale(metrics.scale_factor.get()),
    );
    let mut children = Vec::new();
    if let Some(strip) = &tab_strip {
        window_chrome::tab_strip_access_nodes(strip, &mut nodes, &mut children);
    }
    if let Some(value) = command_value {
        let mut command = AccessNode::new(if command_prompt.is_some_and(|p| p.sensitive) {
            AccessRole::PasswordInput
        } else {
            AccessRole::TextInput
        });
        command.set_label(command_prompt.map_or_else(|| "TRust COMMAND".into(), |p| p.label()));
        command.set_value(if command_prompt.is_some_and(|p| p.sensitive) {
            ""
        } else {
            value
        });
        let input = CommandPanelGeometry::new(metrics.css).input;
        command.set_bounds(AccessRect::new(
            f64::from(input.x),
            f64::from(input.y),
            f64::from(input.x + input.width),
            f64::from(input.y + input.height),
        ));
        command.add_action(AccessAction::Focus);
        command.add_action(AccessAction::SetValue);
        command.add_action(AccessAction::ReplaceSelectedText);
        children.push(ACCESS_COMMAND);
        nodes.push((ACCESS_COMMAND, command));
    } else if let Some(value) = find_value {
        let mut find = AccessNode::new(AccessRole::TextInput);
        find.set_label("Find in page");
        find.set_value(value);
        find.set_bounds(AccessRect::new(
            14.0,
            f64::from(content_viewport.y + content_viewport.height + 7.0),
            f64::from(metrics.css.width - 14.0),
            f64::from(content_viewport.y + content_viewport.height + 38.0),
        ));
        find.add_action(AccessAction::Focus);
        find.add_action(AccessAction::SetValue);
        find.add_action(AccessAction::ReplaceSelectedText);
        children.push(ACCESS_FIND);
        nodes.push((ACCESS_FIND, find));
    }

    if let Some(page) = page {
        let semantic = &page.document.semantics;
        children.push(AccessNodeId(PAGE_ACCESS_BASE + semantic.root));
        for semantic_node in &semantic.nodes {
            let id = AccessNodeId(PAGE_ACCESS_BASE + semantic_node.id);
            let field = semantic_node
                .dom_node
                .and_then(|n| page.document.controls.get(&n))
                .and_then(|&(form, field)| page.document.forms.get(form)?.fields.get(field));
            let mut node = access_web_node(semantic_node, field);
            node.set_bounds(AccessRect::new(
                f64::from(content_viewport.x + semantic_node.bounds.x - scroll.x),
                f64::from(content_viewport.y + semantic_node.bounds.y - scroll.y),
                f64::from(
                    content_viewport.x + semantic_node.bounds.x + semantic_node.bounds.width
                        - scroll.x,
                ),
                f64::from(
                    content_viewport.y + semantic_node.bounds.y + semantic_node.bounds.height
                        - scroll.y,
                ),
            ));
            nodes.push((id, node));
        }
    }
    let has_terminal = terminal_text.is_some();
    if let Some(text) = terminal_text {
        // AccessKit's native Terminal role preserves the distinction between
        // a live terminal and a document. Use polite updates (ARIA's log/live
        // region model); actual announcement granularity depends on the AT.
        let mut terminal = AccessNode::new(AccessRole::Terminal);
        terminal.set_label("Telnet session");
        terminal.set_value(text);
        terminal.set_live(accesskit::Live::Polite);
        terminal.set_bounds(AccessRect::new(
            f64::from(content_viewport.x),
            f64::from(content_viewport.y),
            f64::from(content_viewport.x + content_viewport.width),
            f64::from(content_viewport.y + content_viewport.height),
        ));
        terminal.add_action(AccessAction::Focus);
        children.push(ACCESS_TERMINAL);
        nodes.push((ACCESS_TERMINAL, terminal));
    }
    let has_terminal_input = terminal_input.is_some();
    if let Some((text, masked)) = terminal_input {
        let mut input = AccessNode::new(if masked {
            AccessRole::PasswordInput
        } else {
            AccessRole::TextInput
        });
        input.set_label("Telnet input");
        input.set_value(if masked { String::new() } else { text });
        let rect = trust::terminal_view::terminal_input_rect(content_viewport);
        input.set_bounds(AccessRect::new(
            f64::from(rect.x),
            f64::from(rect.y),
            f64::from(rect.x + rect.width),
            f64::from(rect.y + rect.height),
        ));
        input.add_action(AccessAction::Focus);
        children.push(ACCESS_TERMINAL_INPUT);
        nodes.push((ACCESS_TERMINAL_INPUT, input));
    }
    // The context menu is a menu of menu items over the page (ARIA's menu
    // pattern), focused on its highlighted item while it shows.
    let access_rect = |rect: CssRect| {
        AccessRect::new(
            f64::from(rect.x),
            f64::from(rect.y),
            f64::from(rect.x + rect.width),
            f64::from(rect.y + rect.height),
        )
    };
    let menu_focus = context_menu.map(|menu| {
        let mut node = AccessNode::new(AccessRole::Menu);
        node.set_label("Page menu");
        node.set_bounds(access_rect(menu.geometry.panel));
        let items: Vec<AccessNodeId> = (0..menu.items.len() as u64)
            .map(|index| AccessNodeId(ACCESS_CONTEXT_MENU_ITEMS + index))
            .collect();
        node.set_children(items.clone());
        for ((item, row), id) in menu.items.iter().zip(&menu.geometry.rows).zip(&items) {
            let mut child = AccessNode::new(AccessRole::MenuItem);
            child.set_label(item.label.as_str());
            if let Some(shortcut) = item.shortcut {
                child.set_keyboard_shortcut(shortcut);
            }
            child.set_bounds(access_rect(*row));
            if item.enabled {
                child.add_action(AccessAction::Click);
                child.add_action(AccessAction::Focus);
            } else {
                child.set_disabled();
            }
            nodes.push((*id, child));
        }
        children.push(ACCESS_CONTEXT_MENU);
        nodes.push((ACCESS_CONTEXT_MENU, node));
        menu.highlighted.map_or(ACCESS_CONTEXT_MENU, |index| {
            AccessNodeId(ACCESS_CONTEXT_MENU_ITEMS + index as u64)
        })
    });
    // A page's question whether to leave it is modal over everything.
    let prompt_focus = unload_prompt
        .map(|ui| unload_prompt::unload_prompt_access_nodes(ui, &mut nodes, &mut children));
    root.set_children(children);
    nodes.push((ACCESS_ROOT, root));
    let focus = match focus {
        _ if let Some(prompt) = prompt_focus => prompt,
        _ if let Some(menu) = menu_focus => menu,
        FocusTarget::Find => ACCESS_FIND,
        FocusTarget::Command => ACCESS_COMMAND,
        FocusTarget::Download => ACCESS_ROOT,
        FocusTarget::Form { form, field } => page
            .and_then(|page| {
                page.document
                    .controls
                    .iter()
                    .find_map(|(node, indices)| (*indices == (form, field)).then_some(*node))
            })
            .map(|node| AccessNodeId(PAGE_ACCESS_BASE + SemanticTree::DOM_BASE + node as u64))
            .unwrap_or(ACCESS_ROOT),
        FocusTarget::Page if has_terminal_input => ACCESS_TERMINAL_INPUT,
        FocusTarget::Page if has_terminal => ACCESS_TERMINAL,
        FocusTarget::Page => keyboard_node
            .map(|node| AccessNodeId(PAGE_ACCESS_BASE + SemanticTree::DOM_BASE + node as u64))
            .unwrap_or(ACCESS_ROOT),
    };
    // An excluded or removed control no longer has an AccessKit id.
    // Preserve the actual Document focus if the native cursor is absent.
    let focus = if focus == ACCESS_ROOT || !nodes.iter().any(|(id, _)| *id == focus) {
        page.filter(|page| page.document.semantics.focus != SemanticTree::ROOT)
            .map_or(ACCESS_ROOT, |page| {
                AccessNodeId(PAGE_ACCESS_BASE + page.document.semantics.focus)
            })
    } else {
        focus
    };
    TreeUpdate {
        nodes,
        tree: initial.then(|| TreeInfo::new(ACCESS_ROOT)),
        tree_id: TreeId::ROOT,
        focus,
    }
}

fn same_page_target(left: &PageHit, right: &PageHit) -> bool {
    match (left.actor, right.actor) {
        (Some(left), Some(right)) => left == right,
        (Some(_), None) | (None, Some(_)) => false,
        (None, None) => {
            left.node == right.node
                || (left.link == right.link
                    && (left.rect.x - right.rect.x).abs() < 1.0
                    && (left.rect.y - right.rect.y).abs() < 1.0)
        }
    }
}

/// Choose the activation sent across the renderer/controller boundary.
/// HTML links in a live document must first dispatch `click` in that document;
/// only its uncancelled default action may choose a named navigable. The URL is
/// retained solely as the dead-actor fallback used by the controller's
/// navigation-priority lane.
fn page_hit_activation(hit: &PageHit, page_live: bool) -> Option<Link> {
    if page_live && let Some(node) = hit.actor {
        let href = match hit.link.as_ref() {
            Some(Link::JsClick { href, .. }) => href.clone(),
            Some(Link::Form { .. }) | None => String::new(),
            Some(link) => link.to_string(),
        };
        return Some(Link::JsClick { node, href });
    }
    hit.link.clone().or_else(|| {
        hit.actor.map(|node| Link::JsClick {
            node,
            href: String::new(),
        })
    })
}

/// Resolve a listener-wrapped anchor after its page actor has been retired.
/// The retained hit region still has the anchor's real href, so following that
/// href preserves ordinary hyperlink navigation while script-only controls
/// remain unavailable until the page is reloaded.
fn resolve_dead_page_href(base: &url::Url, href: &str) -> Option<Link> {
    let href = href.trim();
    if href.is_empty() {
        return None;
    }
    let target = url::Url::parse(href).or_else(|_| base.join(href)).ok()?;
    trust::core::parse_navigation_target(target.as_str())
        .map(|(target, _)| target)
        .ok()
        .or_else(|| Some(Link::External(target.to_string())))
}

/// Pointer Events "click, auxclick, and contextmenu events" dispatch requires
/// a click whose down/up targets differ to target their nearest common
/// inclusive ancestor. SVG controls routinely paint the
/// down and up coordinates as different graphical descendants (`line`,
/// `polyline`, or the containing `svg`); exact-leaf equality incorrectly
/// cancelled those clicks before DOM dispatch.
/// Protocol rows have no DOM parent map; matching down/up on the same row
/// still activates its link, including across wrapped fragments. Pointer
/// Events local snapshot 49c398264c8d, "Event dispatch" (2026-09-06).
fn click_target_for_hits(
    pressed: &PageHit,
    released: &PageHit,
    parents: Option<&HashMap<usize, usize>>,
) -> Option<PageHit> {
    match (pressed.actor, released.actor) {
        (Some(pressed_actor), Some(released_actor)) => {
            let node = nearest_common_inclusive_ancestor(pressed_actor, released_actor, parents?)?;
            Some(PageHit {
                rect: released.rect,
                node,
                actor: Some(node),
                link: (pressed.link == released.link)
                    .then(|| released.link.clone())
                    .flatten(),
                cursor: released.cursor.clone(),
            })
        }
        (None, None) if pressed.link == released.link => {
            let node = if pressed.node == released.node {
                pressed.node
            } else {
                nearest_common_inclusive_ancestor(pressed.node, released.node, parents?)?
            };
            Some(PageHit {
                rect: released.rect,
                node,
                actor: None,
                link: released.link.clone(),
                cursor: released.cursor.clone(),
            })
        }
        _ => None,
    }
}

fn nearest_common_inclusive_ancestor(
    left: usize,
    right: usize,
    parents: &HashMap<usize, usize>,
) -> Option<usize> {
    let mut right_ancestors = HashSet::new();
    let mut node = right;
    loop {
        if !right_ancestors.insert(node) {
            break;
        }
        let Some(parent) = parents.get(&node).copied() else {
            break;
        };
        node = parent;
    }

    let mut seen = HashSet::new();
    node = left;
    loop {
        if right_ancestors.contains(&node) {
            return Some(node);
        }
        if !seen.insert(node) {
            return None;
        }
        node = parents.get(&node).copied()?;
    }
}

/// HTML-AAM and Core-AAM, w3c/aria 90cf7d99e51d. Native form editing can
/// have advanced beyond the most recent semantic snapshot. Project the
/// current field without cloning the page's tree on every update.
fn access_web_node(
    semantic: &trust::accessibility::SemanticNode,
    field: Option<&trust::doc::Field>,
) -> AccessNode {
    use trust::accessibility::{Action, TableLocation};
    let role = semantic.role;
    let mut node = AccessNode::new(access_role(role));
    if semantic.disabled || field.is_some_and(|f| f.disabled) {
        node.set_disabled();
    }
    if semantic.read_only {
        node.set_read_only();
    }
    if semantic.modal {
        node.set_modal();
    }
    if semantic.required {
        node.set_required();
    }
    if let Some(level) = semantic.level {
        node.set_level(level as usize);
    }
    if let Some(state) = semantic.expanded {
        node.set_expanded(state);
    }
    if let Some(state) = semantic.selected {
        node.set_selected(state);
    }
    if let Some(description) = semantic.description.as_deref() {
        node.set_description(description);
    }
    if role == SemanticRole::Text {
        node.set_value(semantic.name.as_str());
    } else if !semantic.name.is_empty() {
        node.set_label(semantic.name.as_str());
    }
    match role {
        SemanticRole::Alert => node.set_live(accesskit::Live::Assertive),
        SemanticRole::Status | SemanticRole::Log => node.set_live(accesskit::Live::Polite),
        _ => {}
    }
    let mut text = semantic.value.as_deref();
    let selected_labels = field.and_then(|control| {
        control
            .select
            .as_deref()
            .map(|select| select.selected_labels(&control.value))
    });
    let mut number = semantic.numeric_value;
    let mut checked = semantic.checked;
    if let Some(field) = field {
        match field.kind {
            FieldKind::Checkbox | FieldKind::Radio => checked = Some(field.checked),
            FieldKind::Range(_) => {}
            FieldKind::Number => text = Some(field.editing_value()),
            FieldKind::Hidden => text = None,
            FieldKind::Password => text = Some(""),
            FieldKind::File(_) => text = Some(&field.label),
            FieldKind::Select(_) => text = selected_labels.as_deref().or(text),
            _ => text = Some(&field.value),
        }
        if matches!(field.kind, FieldKind::Number | FieldKind::Range(_)) {
            number = field.value.parse::<f64>().ok().filter(|n| n.is_finite());
        }
    }
    if semantic.mixed {
        node.set_toggled(accesskit::Toggled::Mixed);
    } else if let Some(value) = checked {
        node.set_toggled(value.into());
    }
    if let Some(text) = text {
        if role == SemanticRole::Link {
            node.set_url(text);
        } else {
            node.set_value(text);
        }
    }
    if let Some(n) = number {
        node.set_numeric_value(n);
    }
    if let Some(n) = semantic.numeric_min {
        node.set_min_numeric_value(n);
    }
    if let Some(n) = semantic.numeric_max {
        node.set_max_numeric_value(n);
    }
    if let Some(table) = semantic.table.as_deref() {
        match table {
            TableLocation::Table { rows, columns } => {
                node.set_row_count(*rows);
                node.set_column_count(*columns);
            }
            TableLocation::Row(row) => node.set_row_index(*row),
            TableLocation::Cell {
                row,
                column,
                row_span,
                column_span,
                headers,
            } => {
                node.set_row_index(*row);
                node.set_column_index(*column);
                node.set_row_span(*row_span);
                node.set_column_span(*column_span);
                // AccessKit 0.25 has header roles and cell coordinates but
                // no dedicated list of assigned headers. Preserve links to
                // structured header content without replacing a cell's name.
                for &header in headers {
                    node.push_detail(AccessNodeId(PAGE_ACCESS_BASE + header));
                }
            }
        }
    }
    for child in &semantic.children {
        node.push_child(AccessNodeId(PAGE_ACCESS_BASE + child));
    }
    for &action in &semantic.actions {
        node.add_action(match action {
            Action::Focus => AccessAction::Focus,
            Action::Activate => AccessAction::Click,
            Action::SetValue => AccessAction::SetValue,
            Action::Increment => AccessAction::Increment,
            Action::Decrement => AccessAction::Decrement,
            Action::SetSelection => AccessAction::SetTextSelection,
            Action::ScrollIntoView => AccessAction::ScrollIntoView,
        });
    }
    node
}

fn access_role(role: SemanticRole) -> AccessRole {
    match role {
        SemanticRole::Document => AccessRole::RootWebArea,
        SemanticRole::Generic => AccessRole::GenericContainer,
        SemanticRole::Presentation => AccessRole::GenericContainer,
        SemanticRole::Text => AccessRole::Label,
        SemanticRole::Heading => AccessRole::Heading,
        SemanticRole::Paragraph => AccessRole::Paragraph,
        SemanticRole::Link => AccessRole::Link,
        SemanticRole::Button => AccessRole::Button,
        SemanticRole::TextInput => AccessRole::TextInput,
        SemanticRole::SpinButton => AccessRole::SpinButton,
        SemanticRole::Slider => AccessRole::Slider,
        SemanticRole::PasswordInput => AccessRole::PasswordInput,
        SemanticRole::Textarea => AccessRole::MultilineTextInput,
        SemanticRole::SearchInput => AccessRole::SearchInput,
        SemanticRole::Checkbox => AccessRole::CheckBox,
        SemanticRole::Switch => AccessRole::Switch,
        SemanticRole::Radio => AccessRole::RadioButton,
        SemanticRole::Select => AccessRole::ComboBox,
        SemanticRole::ListBox => AccessRole::ListBox,
        SemanticRole::Option => AccessRole::ListBoxOption,
        SemanticRole::Image => AccessRole::Image,
        SemanticRole::List => AccessRole::List,
        SemanticRole::ListItem => AccessRole::ListItem,
        SemanticRole::Table => AccessRole::Table,
        SemanticRole::Grid => AccessRole::Grid,
        SemanticRole::GridCell => AccessRole::GridCell,
        SemanticRole::Row => AccessRole::Row,
        SemanticRole::RowGroup => AccessRole::RowGroup,
        SemanticRole::Cell => AccessRole::Cell,
        SemanticRole::RowHeader => AccessRole::RowHeader,
        SemanticRole::ColumnHeader => AccessRole::ColumnHeader,
        SemanticRole::Navigation => AccessRole::Navigation,
        SemanticRole::Main => AccessRole::Main,
        SemanticRole::Complementary => AccessRole::Complementary,
        SemanticRole::Region => AccessRole::Region,
        SemanticRole::Search => AccessRole::Search,
        SemanticRole::Banner => AccessRole::Banner,
        SemanticRole::ContentInfo => AccessRole::ContentInfo,
        SemanticRole::SectionHeader => AccessRole::SectionHeader,
        SemanticRole::SectionFooter => AccessRole::SectionFooter,
        SemanticRole::Form => AccessRole::Form,
        SemanticRole::Article => AccessRole::Article,
        SemanticRole::Dialog => AccessRole::Dialog,
        SemanticRole::AlertDialog => AccessRole::AlertDialog,
        SemanticRole::ProgressBar => AccessRole::ProgressIndicator,
        SemanticRole::Meter => AccessRole::Meter,
        SemanticRole::Group => AccessRole::Group,
        SemanticRole::Details => AccessRole::Details,
        SemanticRole::Summary => AccessRole::DisclosureTriangle,
        SemanticRole::Status => AccessRole::Status,
        SemanticRole::Alert => AccessRole::Alert,
        SemanticRole::Log => AccessRole::Log,
        SemanticRole::Figure => AccessRole::Figure,
        SemanticRole::Caption => AccessRole::Caption,
        SemanticRole::Frame => AccessRole::Iframe,
        SemanticRole::Menu => AccessRole::Menu,
        SemanticRole::MenuBar => AccessRole::MenuBar,
        SemanticRole::MenuItem => AccessRole::MenuItem,
        SemanticRole::MenuItemCheckbox => AccessRole::MenuItemCheckBox,
        SemanticRole::MenuItemRadio => AccessRole::MenuItemRadio,
        SemanticRole::RadioGroup => AccessRole::RadioGroup,
        SemanticRole::ScrollBar => AccessRole::ScrollBar,
        SemanticRole::Separator => AccessRole::Splitter,
        SemanticRole::Tab => AccessRole::Tab,
        SemanticRole::TabList => AccessRole::TabList,
        SemanticRole::TabPanel => AccessRole::TabPanel,
        SemanticRole::Toolbar => AccessRole::Toolbar,
        SemanticRole::Tooltip => AccessRole::Tooltip,
        SemanticRole::Tree => AccessRole::Tree,
        SemanticRole::TreeItem => AccessRole::TreeItem,
        SemanticRole::TreeGrid => AccessRole::TreeGrid,
        SemanticRole::Math => AccessRole::Math,
        SemanticRole::Definition => AccessRole::Definition,
        SemanticRole::Term => AccessRole::Term,
        SemanticRole::Note => AccessRole::Note,
        SemanticRole::Code => AccessRole::Code,
        SemanticRole::Strong => AccessRole::Strong,
        SemanticRole::Emphasis => AccessRole::Emphasis,
        SemanticRole::Blockquote => AccessRole::Blockquote,
        SemanticRole::Time => AccessRole::Time,
        SemanticRole::Insertion => AccessRole::ContentInsertion,
        SemanticRole::Deletion => AccessRole::ContentDeletion,
        SemanticRole::DescriptionList => AccessRole::DescriptionList,
        SemanticRole::Video => AccessRole::Video,
        SemanticRole::Audio => AccessRole::Audio,
        SemanticRole::Canvas => AccessRole::Canvas,
        SemanticRole::EmbeddedObject => AccessRole::EmbeddedObject,
        SemanticRole::Application => AccessRole::Application,
        SemanticRole::Feed => AccessRole::Feed,
        SemanticRole::Timer => AccessRole::Timer,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct GopherusPosition {
    selected: Option<usize>,
    scroll: f32,
}

fn gopherus_arrow(
    lines: &[trust::render::documents::ProtocolLine],
    selected: Option<usize>,
    scroll: f32,
    viewport_height: f32,
    page_height: f32,
    direction: i32,
) -> GopherusPosition {
    debug_assert!(direction == -1 || direction == 1);
    let max_scroll = (page_height - viewport_height).max(0.0);

    // Gopherus first hands the highlight directly to an adjacent link.
    if let Some(current) = selected {
        let next = current as i64 + i64::from(direction);
        if next >= 0
            && lines
                .get(next as usize)
                .is_some_and(|line| line.link.is_some())
        {
            let next = next as usize;
            let line = &lines[next];
            let center = scroll + viewport_height / 2.0;
            let line_center = line.rect.y + line.rect.height / 2.0;
            let scroll = if direction > 0 && line_center > center {
                (scroll + line.rect.height.max(1.0)).min(max_scroll)
            } else if direction < 0 && line_center < center {
                (scroll - line.rect.height.max(1.0)).max(0.0)
            } else {
                scroll
            };
            return GopherusPosition {
                selected: Some(next),
                scroll,
            };
        }
    }

    let step = lines
        .iter()
        .find(|line| {
            line.rect.y + line.rect.height > scroll
                && line.rect.y < scroll + viewport_height.max(1.0)
        })
        .map_or(trust::theme::TERMINAL_FONT_SIZE_CSS_PX * 1.2, |line| {
            line.rect.height.max(1.0)
        });
    let target = (scroll + direction as f32 * step).clamp(0.0, max_scroll);
    let selected = if (target - scroll).abs() > f32::EPSILON {
        gopherus_retarget(lines, selected, target, viewport_height, direction)
    } else {
        gopherus_walk(lines, selected, scroll, viewport_height, direction)
    };
    GopherusPosition {
        selected,
        scroll: target,
    }
}

fn gopherus_retarget(
    lines: &[trust::render::documents::ProtocolLine],
    selected: Option<usize>,
    scroll: f32,
    viewport_height: f32,
    direction: i32,
) -> Option<usize> {
    let links = gopherus_visible_links(lines, scroll, viewport_height);
    let (&first, rest) = links.split_first()?;
    let last = *rest.last().unwrap_or(&first);
    let center = scroll + viewport_height / 2.0;
    let distance = |line: usize| {
        let rect = lines[line].rect;
        (rect.y + rect.height / 2.0 - center).abs()
    };
    match selected {
        Some(current)
            if lines.get(current).is_some_and(|line| {
                line.rect.y + line.rect.height > scroll && line.rect.y < scroll + viewport_height
            }) =>
        {
            let next = if direction > 0 {
                links.iter().copied().find(|&line| line > current)
            } else {
                links.iter().rev().copied().find(|&line| line < current)
            };
            next.filter(|&line| distance(line) < distance(current))
                .or(Some(current))
        }
        _ => Some(if direction > 0 { first } else { last }),
    }
}

fn gopherus_walk(
    lines: &[trust::render::documents::ProtocolLine],
    selected: Option<usize>,
    scroll: f32,
    viewport_height: f32,
    direction: i32,
) -> Option<usize> {
    let links = gopherus_visible_links(lines, scroll, viewport_height);
    match (selected, links.as_slice()) {
        (_, []) => None,
        (None, links) => Some(if direction > 0 {
            links[0]
        } else {
            *links.last().unwrap()
        }),
        (Some(current), links) if direction > 0 => links
            .iter()
            .copied()
            .find(|&line| line > current)
            .or(Some(current)),
        (Some(current), links) => links
            .iter()
            .rev()
            .copied()
            .find(|&line| line < current)
            .or(Some(current)),
    }
}

fn gopherus_visible_links(
    lines: &[trust::render::documents::ProtocolLine],
    scroll: f32,
    viewport_height: f32,
) -> Vec<usize> {
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| {
            line.link.is_some()
                && line.rect.y + line.rect.height > scroll
                && line.rect.y < scroll + viewport_height
        })
        .map(|(index, _)| index)
        .collect()
}

fn chrome_text_style() -> TextStyle {
    terminal_text_style()
}

fn terminal_text_style() -> TextStyle {
    trust::terminal_view::terminal_text_style()
}

fn parse_telnet_target(address: &str) -> Option<(String, u16, bool)> {
    trust::command::telnet_target(address)
}

/// Translate the established `open host [service]` form into the graphical
/// controller's URL-shaped navigation target.
fn command_target(target: &str, port: Option<u16>) -> String {
    if target.contains("://") {
        return target.to_string();
    }
    match port {
        None => target.to_string(),
        Some(443) => format!("https://{target}"),
        Some(80) => format!("http://{target}"),
        Some(70) => format!("gopher://{target}"),
        Some(79) => format!("finger://{target}"),
        Some(1965) => format!("gemini://{target}"),
        Some(992) => format!("telnets://{target}:992"),
        Some(port) => format!("telnet://{target}:{port}"),
    }
}

/// Two restrained jewel-like impulses with a long quiet tail. Sampling stops
/// entirely when loading does, so idle chrome has no animation clock.
/// One heartbeat: a "lub" pulse centred at 0.10 s, a "dub" at 0.32 s, and a
/// rest until the next beat. The pulses end by `HEARTBEAT_ACTIVE` seconds.
const HEARTBEAT_PERIOD: f32 = 1.35;
const HEARTBEAT_ACTIVE: f32 = 0.40;
/// Chrome refresh while loading with nothing else animating.
const LOADING_TICK_DELAY: Duration = Duration::from_millis(120);

fn heartbeat_energy(elapsed: Duration) -> f32 {
    fn pulse(phase: f32, center: f32, half_width: f32) -> f32 {
        (1.0 - (phase - center).abs() / half_width).clamp(0.0, 1.0)
    }
    let phase = elapsed.as_secs_f32() % HEARTBEAT_PERIOD;
    pulse(phase, 0.10, 0.09).max(pulse(phase, 0.32, 0.075))
}

/// When the loading heart next needs a frame. Each pulse lasts under 200 ms,
/// so the slow loading tick alone samples one or both of them only at their
/// edges and the double beat reads as a single flash. Draw every frame while
/// the beat runs, and sleep until the next beat (at most the loading tick)
/// during the rest.
fn heartbeat_tick_delay(elapsed: Duration) -> Duration {
    let phase = elapsed.as_secs_f32() % HEARTBEAT_PERIOD;
    if phase < HEARTBEAT_ACTIVE {
        CSS_ANIMATION_FRAME_DELAY
    } else {
        Duration::from_secs_f32(HEARTBEAT_PERIOD - phase)
            .clamp(CSS_ANIMATION_FRAME_DELAY, LOADING_TICK_DELAY)
    }
}

fn heart_glide_position(from: f32, to: f32, elapsed: Duration) -> (f32, bool) {
    let progress = (elapsed.as_secs_f32() / 0.5).clamp(0.0, 1.0);
    let eased = 1.0 - (1.0 - progress).powi(3);
    (from + (to - from) * eased, progress >= 1.0)
}

fn translate_modifiers(modifiers: ModifiersState) -> Modifiers {
    Modifiers {
        shift: modifiers.shift_key(),
        control: modifiers.control_key(),
        alt: modifiers.alt_key(),
        meta: modifiers.super_key(),
    }
}

fn translate_button(button: MouseButton) -> PointerButton {
    match button {
        MouseButton::Left => PointerButton::Primary,
        MouseButton::Middle => PointerButton::Auxiliary,
        MouseButton::Right => PointerButton::Secondary,
        MouseButton::Back => PointerButton::Back,
        MouseButton::Forward => PointerButton::Forward,
        MouseButton::Other(button) => PointerButton::Other(button),
    }
}

fn translate_key(key: &WinitKey) -> Key {
    match key {
        WinitKey::Character(character) => Key::Character(character.to_string()),
        WinitKey::Named(NamedKey::Enter) => Key::Enter,
        WinitKey::Named(NamedKey::Escape) => Key::Escape,
        WinitKey::Named(NamedKey::Backspace) => Key::Backspace,
        WinitKey::Named(NamedKey::Delete) => Key::Delete,
        WinitKey::Named(NamedKey::Tab) => Key::Tab,
        WinitKey::Named(NamedKey::ArrowLeft) => Key::ArrowLeft,
        WinitKey::Named(NamedKey::ArrowRight) => Key::ArrowRight,
        WinitKey::Named(NamedKey::ArrowUp) => Key::ArrowUp,
        WinitKey::Named(NamedKey::ArrowDown) => Key::ArrowDown,
        WinitKey::Named(NamedKey::Home) => Key::Home,
        WinitKey::Named(NamedKey::End) => Key::End,
        WinitKey::Named(NamedKey::PageUp) => Key::PageUp,
        WinitKey::Named(NamedKey::PageDown) => Key::PageDown,
        WinitKey::Named(NamedKey::Space) => Key::Character(String::from(" ")),
        WinitKey::Named(NamedKey::Super) => Key::Other(String::from("Meta")),
        WinitKey::Named(named) => Key::Other(format!("{named:?}")),
        WinitKey::Dead(_) => Key::Other(String::from("Dead")),
        WinitKey::Unidentified(_) => Key::Other(String::from("Unidentified")),
    }
}

fn consume_pending_redraw(pending: &mut bool) -> bool {
    std::mem::take(pending)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct DesktopOptions {
    renderer: RendererPreference,
    address: Option<String>,
    /// Run a browser of its own rather than open a window in the running
    /// one (`single_instance`).
    new_instance: bool,
    help: bool,
}

impl DesktopOptions {
    fn may_need_page_engine(&self) -> bool {
        self.address
            .as_deref()
            .is_some_and(trust::js::start_address_may_use_page_engine)
    }
}

fn parse_desktop_args(args: impl IntoIterator<Item = String>) -> Result<DesktopOptions, String> {
    let mut options = DesktopOptions::default();
    let mut args = args.into_iter();
    while let Some(argument) = args.next() {
        if argument == "-h" || argument == "--help" {
            options.help = true;
        } else if argument == "--new-instance" {
            options.new_instance = true;
        } else if let Some(renderer) = argument.strip_prefix("--renderer=") {
            options.renderer = renderer.parse()?;
        } else if argument == "--renderer" {
            let renderer = args
                .next()
                .ok_or_else(|| String::from("--renderer requires cpu, hybrid, or auto"))?;
            options.renderer = renderer.parse()?;
        } else if argument.starts_with('-') {
            return Err(format!("unknown option {argument:?}"));
        } else if options.address.replace(argument).is_some() {
            return Err(String::from(
                "trust-desktop accepts at most one initial URL or file path",
            ));
        }
    }
    Ok(options)
}

fn main() -> Result<(), Box<dyn Error>> {
    // SAFETY: first in `main`, before any thread exists.
    let activation_token = unsafe { windowing::take_activation_token() };
    // Unlike a terminal grid, the graphical desktop animates smoothly, and
    // its user has stated no motion preference.
    trust::dom::set_prefers_reduced_motion(false);
    trust::dom::set_grid_output(false);
    let options = parse_desktop_args(std::env::args().skip(1))
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    if options.help {
        println!(
            "Usage: {} [--renderer=auto|cpu|hybrid] [--new-instance] [URL|FILE]\n\n\
             A browser already running opens the window instead, unless \
             --new-instance is given.",
            env!("CARGO_BIN_NAME")
        );
        return Ok(());
    }
    // A browser already running (same executable, profile and display)
    // opens this launch's window and this process ends.
    let mut instance = None;
    if !options.new_instance {
        let launch = NewWindow {
            address: single_instance::absolute_address(options.address.clone()),
            activation_token: activation_token.clone(),
            size: None,
        };
        match single_instance::claim(&launch) {
            Ok(single_instance::Claim::HandedOff) => return Ok(()),
            Ok(single_instance::Claim::Primary(server)) => instance = Some(server),
            Err(error) => eprintln!("trust-desktop: {error}; running a separate browser"),
        }
    }
    if let Err(error) = trust::site_storage::initialize() {
        eprintln!("trust: {error}; using temporary site storage");
    }
    // A scripted startup document can use a spare while the window and first
    // fetch start. An empty launch waits until its first page actor renders.
    if trust::js::enable_spare_page_engine(true) && options.may_need_page_engine() {
        trust::js::prewarm_page_engine();
    }
    let event_loop = EventLoop::<AppEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    install_media_frame_waker(proxy.clone());
    trust::site_storage::set_wake(move || {
        let _ = proxy.send_event(AppEvent::ServicesWake);
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("trust-desktop-net")
        .build()?;
    if let Some(server) = &mut instance {
        let proxy = Mutex::new(event_loop.create_proxy());
        server.serve(
            runtime.handle(),
            Arc::new(move |window| {
                proxy
                    .lock()
                    .is_ok_and(|proxy| proxy.send_event(AppEvent::Launch(window)).is_ok())
            }),
        );
    }
    let mut app = DesktopApp::new(
        runtime.handle().clone(),
        event_loop.create_proxy(),
        options.renderer,
        NewWindow {
            address: options.address,
            activation_token,
            size: None,
        },
    );
    let result = event_loop.run_app(&mut app);
    drop(app);
    // Later launches start a browser of their own from here on.
    drop(instance);
    // The pages unloaded as the browser ended: let their unload handlers
    // and beacons finish.
    trust::js::shutdown_page_threads_after(trust::js::PAGE_END_GRACE);
    if let Err(error) = trust::site_storage::shutdown() {
        eprintln!("trust: {error}");
    }
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    impl DesktopWindow {
        /// An app whose first tab uses `browser`, as a test configured it.
        fn for_test(
            browser: BrowserController,
            runtime: Handle,
            event_proxy: EventLoopProxy<AppEvent>,
            renderer_preference: RendererPreference,
            initial_navigation: Option<String>,
        ) -> Self {
            let mut tabs = tabs::TabSet::default();
            let first = tabs.allocate_id();
            Self::with_first_tab(
                tabs,
                first,
                browser,
                runtime,
                WindowProxy::for_test(event_proxy),
                renderer_preference,
                initial_navigation,
            )
        }
    }
    use trust::render::UnloadPromptButton;
    use trust::render::scene_damage;
    use trust::render::{ContextMenuGeometry, ContextMenuIcon, ContextMenuItem};

    fn select_option(
        label: &str,
        group: Option<&str>,
        disabled: bool,
        selected: bool,
    ) -> trust::doc::SelectOption {
        trust::doc::SelectOption {
            label: label.into(),
            value: label.to_lowercase(),
            disabled,
            selected,
            initially_selected: selected,
            group: group.map(str::to_owned),
            live_node: None,
        }
    }

    #[test]
    fn select_popup_rows_navigation_and_typeahead() {
        // HTML #the-select-element and #the-optgroup-element: optgroup labels head their
        // options; navigation and typeahead skip disabled options (#concept-option-disabled).
        let control = trust::doc::SelectControl {
            custom_picker: false,
            multiple: false,
            size: 1,
            disabled: false,
            options: vec![
                select_option("Apple", None, false, false),
                select_option("Avocado", Some("Green"), true, false),
                select_option("Asparagus", Some("Green"), false, true),
                select_option("Banana", Some("Yellow"), false, false),
                select_option("Blueberry", None, false, false),
            ],
        };
        let mut popup = SelectPopup::new(0, 0, None, control);
        assert_eq!(
            popup.rows,
            [
                SelectPopupRow::Option(0),
                SelectPopupRow::Group("Green".into()),
                SelectPopupRow::Option(1),
                SelectPopupRow::Option(2),
                SelectPopupRow::Group("Yellow".into()),
                SelectPopupRow::Option(3),
                SelectPopupRow::Option(4),
            ]
        );
        // The selected option is highlighted; steps skip the disabled one.
        assert_eq!(popup.highlight, Some(2));
        assert_eq!(popup.step(-1), Some(0));
        assert_eq!(popup.step(1), Some(3));
        assert_eq!(popup.step(isize::MAX / 2), Some(4));
        assert_eq!(popup.step(isize::MIN / 2), Some(0));
        // Typeahead: one repeated letter cycles, more letters search.
        let now = Instant::now();
        popup.highlight = Some(0);
        assert_eq!(popup.typeahead("a", now), Some(2));
        popup.highlight = Some(2);
        assert_eq!(popup.typeahead("a", now), Some(0));
        popup.highlight = Some(0);
        popup.typeahead.clear();
        assert_eq!(popup.typeahead("b", now), Some(3));
        popup.highlight = Some(3);
        assert_eq!(popup.typeahead("l", now), Some(4));
        assert_eq!(
            popup.typeahead("z", now + SELECT_TYPEAHEAD_TIMEOUT * 2),
            None
        );
        // Hit testing follows the painted rows and the scroll position.
        popup.painted = Some(SelectPopupGeometry {
            rect: CssRect::new(10., 30., 100., 62.),
            row_height: 20.,
            visible: 3,
        });
        popup.scroll = 1;
        assert_eq!(popup.option_at(CssPoint::new(20., 35.)), Some(None));
        assert_eq!(popup.option_at(CssPoint::new(20., 55.)), Some(Some(1)));
        assert_eq!(popup.option_at(CssPoint::new(20., 75.)), Some(Some(2)));
        assert_eq!(popup.option_at(CssPoint::new(5., 75.)), None);
        popup.highlight = Some(4);
        popup.reveal_highlight(3);
        assert_eq!(popup.scroll, 4);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Wayland for the native event-loop proxy; creates no window"]
    async fn select_picker_anchors_to_the_full_control_in_the_current_frame() {
        use winit::platform::wayland::EventLoopBuilderExtWayland;
        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true).with_wayland();
        let event_loop = builder.build().unwrap();
        for style in ["display:inline-block", "display:block;pointer-events:none"] {
            let html = format!("<!doctype html><style>body {{margin:0}}</style>
                <div style='height:160px;width:500px;overflow:auto;transform:translateX(12px)'>
                <div style='height:52px'></div><select style='appearance:none;{style};
                width:380px;height:42px;box-sizing:border-box;padding:8px 12px;border:1px solid'>
                <option>A</option><option>B</option></select><div style='height:500px'></div></div>");
            let mut app = static_page_app(&event_loop, &html);
            let page = app.tab.page_layout.as_ref().unwrap();
            let (&node, &(form, field)) = page.document.controls.iter().next().unwrap();
            let bounds = page.layout.boxes[&node];
            let outer = page
                .layout
                .paint
                .scroll_containers
                .iter()
                .find(|container| container.vertical)
                .unwrap()
                .node;
            app.open_select_popup(form, field);
            assert!(app.tab.select_popup.is_some());
            // The previous scene is still on screen while we compose this frame
            // with a new nested offset. The picker follows its anchor in this frame.
            let mut scene = desktop_chrome(
                app.metrics,
                &app.tab.browser.snapshot(),
                &ChromeModel::default(),
            );
            let view = scene.content_viewport;
            let page = app.tab.page_layout.as_ref().unwrap();
            scene.append_page_with_scroll_offsets(
                &page.layout.paint,
                CssPoint::default(),
                0.0,
                &HashMap::from([(outer, CssPoint::new(0.0, 20.0))]),
            );
            app.paint_select_popup(&mut scene);
            let popup = app.tab.select_popup.as_ref().unwrap();
            let geometry = popup.painted.unwrap();
            assert!(
                (geometry.rect.width - 380.0).abs() < 0.01,
                "{style}: {geometry:?}"
            );
            assert!((geometry.rect.x - (view.x + bounds.left as f32)).abs() < 0.01);
            assert!(
                (geometry.rect.y - (view.y + (bounds.top + bounds.height) as f32 - 20.0)).abs()
                    < 0.01
            );
            assert_eq!(
                popup.option_at(CssPoint::new(
                    geometry.rect.x + 376.0,
                    geometry.rect.y + 1.0 + 1.5 * geometry.row_height
                )),
                Some(Some(1))
            );
        }
    }

    #[test]
    fn find_in_page_desktop_interleaves_reveal_targets_with_painted_highlights() {
        let mut dom = trust::dom::Dom::parse_document(
            "<p>Target</p><details><summary>Caption</summary>Target</details><p>Target</p>",
        );
        dom.set_render_clickables(Default::default(), true);
        let url = url::Url::parse("https://example.test/").unwrap();
        let page = trust::http::render_arena(
            &dom,
            &url,
            trust::layout2::Viewport::new(640., 480.),
            1.,
            None,
            &Default::default(),
        );
        let scene = Scene {
            viewport: ViewportMetrics::from_physical(
                PhysicalSize::new(640, 480),
                ScaleFactor::default(),
            ),
            primitives: page.layout.paint.primitives.clone(),
            controls: vec![],
            content_viewport: CssRect::new(0., 0., 640., 480.),
            image_store: ImageStore::default(),
            canvas_images: Default::default(),
            page_scroll_containers: vec![],
            page_size: CssSize::new(640., 480.),
        };
        let targets = desktop_find_targets(&scene, "Target", Some(&page.find_content));
        let [
            FindTarget::Text(first),
            FindTarget::Reveal(node),
            FindTarget::Text(last),
        ] = targets.as_slice()
        else {
            panic!("{targets:?}")
        };
        assert_eq!(dom.text_content(*node), "Target");
        assert!(!scene.selection_rects(*first).is_empty());
        assert!(!scene.selection_rects(*last).is_empty());
    }

    #[test]
    fn native_file_drag_events_collect_one_burst_per_drag() {
        // winit reports one HoveredFile/DroppedFile per file; the processing
        // model starts once with every hovered file and drops them together.
        let (mut slot, mut next) = (None, 1);
        NativeFileDrag::hover(&mut slot, &mut next, "/a".into());
        NativeFileDrag::hover(&mut slot, &mut next, "/b".into());
        let drag = slot.as_mut().unwrap();
        assert_eq!((drag.session, drag.hovered.len(), next), (1, 2, 2));
        drag.entered = true;
        NativeFileDrag::hover(&mut slot, &mut next, "/c".into());
        assert_eq!(
            slot.as_ref().unwrap().hovered.len(),
            2,
            "a started drag keeps its items"
        );
        NativeFileDrag::drop_file(&mut slot, "/a".into());
        NativeFileDrag::drop_file(&mut slot, "/b".into());
        assert_eq!(slot.as_ref().unwrap().dropped.as_ref().unwrap().len(), 2);
        let mut fresh = None;
        NativeFileDrag::drop_file(&mut fresh, "/d".into());
        assert!(!fresh.as_ref().unwrap().entered);
        assert_eq!(
            trust::js::FileDrag::item_types(&[
                std::path::PathBuf::from("/x/photo.JPG"),
                "/x/data.unknownext".into()
            ]),
            ["image/jpeg", "application/octet-stream"]
        );
    }

    #[test]
    fn tab_opens_command_except_from_an_active_text_editor() {
        assert!(!tab_keeps_document_focus(FocusTarget::Page, false));
        assert!(!tab_keeps_document_focus(FocusTarget::Page, true));
        assert!(!tab_keeps_document_focus(
            FocusTarget::Form { form: 0, field: 0 },
            false
        ));
        assert!(tab_keeps_document_focus(
            FocusTarget::Form { form: 0, field: 0 },
            true
        ));
    }

    #[test]
    fn plain_contenteditable_feedback_is_limited_to_unmodified_insertions() {
        let mut input = KeyInput {
            key: Key::Character("a".into()),
            code: "KeyA".into(),
            location: 0,
            state: KeyState::Pressed,
            modifiers: Default::default(),
            repeat: false,
            composing: false,
        };
        assert!(native_contenteditable_feedback_key(&input, Some("a")));
        input.modifiers.shift = true;
        input.key = Key::Character("A".into());
        assert!(native_contenteditable_feedback_key(&input, Some("A")));
        assert!(!native_contenteditable_feedback_key(&input, Some("a")));
        input.modifiers.control = true;
        assert!(!native_contenteditable_feedback_key(&input, Some("A")));
        input.modifiers.control = false;
        input.composing = true;
        assert!(!native_contenteditable_feedback_key(&input, Some("A")));
        input.composing = false;
        input.state = KeyState::Released;
        assert!(!native_contenteditable_feedback_key(&input, Some("A")));
        input.state = KeyState::Pressed;
        input.key = Key::Backspace;
        assert!(!native_contenteditable_feedback_key(&input, None));
        input.key = Key::Character("é".into());
        assert!(!native_contenteditable_feedback_key(&input, Some("é")));
        input.key = Key::Character("👩‍👩‍👧‍👦".into());
        assert!(!native_contenteditable_feedback_key(&input, Some("👩‍👩‍👧‍👦")));
    }

    #[test]
    fn queued_contenteditable_feedback_can_start_after_the_first_canonical_run() {
        let target = (0, 0);
        let key = |key, text: Option<&str>, state| PendingPageKey {
            form: Some(target),
            input: KeyInput {
                key,
                code: String::new(),
                location: 0,
                state,
                modifiers: Default::default(),
                repeat: false,
                composing: false,
            },
            text: text.map(str::to_owned),
            actor_default: text.is_some() || state == KeyState::Released,
            previewed: false,
            clipboard: None,
        };
        let keys = || {
            [
                key(Key::Character("a".into()), Some("a"), KeyState::Pressed),
                key(Key::Character("a".into()), None, KeyState::Released),
                key(Key::Character("b".into()), Some("b"), KeyState::Pressed),
                key(Key::Backspace, None, KeyState::Pressed),
                key(Key::Character("c".into()), Some("c"), KeyState::Pressed),
            ]
        };
        let render = |html| {
            let mut dom = trust::dom::Dom::parse_document(&format!(
                "<!doctype html><style>
                 #editor {{width:300px; font:16px/24px monospace}}
                 p {{margin:0; position:relative; white-space:pre}}
                 p[data-placeholder]::before {{position:absolute; content:attr(data-placeholder)}}
                 </style><div id=editor contenteditable>{html}</div>"
            ));
            let node = dom.get_by_id("editor").unwrap();
            dom.set_render_clickables([node].into_iter().collect(), true);
            let page = trust::http::render_arena(
                &dom,
                &"http://127.0.0.1/".parse().unwrap(),
                trust::layout2::Viewport::new(400.0, 300.0),
                1.0,
                None,
                &Default::default(),
            );
            let scene = trust::render::chromeless_scene(
                &page.layout.paint,
                CssSize::new(400.0, 300.0),
                CssPoint::default(),
            );
            (node, page.rich_editors[&node].clone(), scene)
        };
        let mut pending = keys();
        for (html, value) in [
            ("<p data-placeholder='Prompt'><br></p>", ""),
            ("<p data-placeholder='Prompt'>old</p>", "old"),
            ("<p><strong>old</strong></p>", "old"),
        ] {
            let (node, presentation, scene) = render(html);
            let state = trust::js::EditableState {
                node,
                text: value.into(),
                selection: trust::doc::ControlSelection {
                    start: value.len() as u32,
                    end: value.len() as u32,
                    direction: 0,
                },
            };
            let mut editor = TextEditor::new(value, &presentation.style, 300.0, true);
            preview_queued_contenteditable_keys(
                &mut editor,
                &state,
                pending.iter_mut(),
                target,
                &scene.primitives,
                node,
                &presentation,
            );
            assert_eq!(editor.raw_text(), value, "{html}");
            assert!(pending.iter().all(|key| !key.previewed), "{html}");
        }

        let (node, presentation, scene) = render("<p>old</p>");
        let mut editor = TextEditor::new("old", &presentation.style, 300.0, true);
        let mut state = trust::js::EditableState {
            node,
            text: "old".into(),
            selection: trust::doc::ControlSelection {
                start: 1,
                end: 3,
                direction: 1,
            },
        };
        let preview = |editor: &mut TextEditor,
                       state: &trust::js::EditableState,
                       pending: &mut [PendingPageKey]| {
            preview_queued_contenteditable_keys(
                editor,
                state,
                pending.iter_mut(),
                target,
                &scene.primitives,
                node,
                &presentation,
            );
        };
        editor.set_control_selection(state.selection);
        preview(&mut editor, &state, &mut pending);
        assert_eq!(editor.raw_text(), "old");
        assert!(pending.iter().all(|key| !key.previewed));

        state.selection.start = 3;
        state.selection.direction = 0;
        editor.set_control_selection(state.selection);
        editor.handle_ime(&ImeAction::Preedit {
            text: "ni".into(),
            cursor: Some((2, 2)),
        });
        assert!(editor.is_composing());
        preview(&mut editor, &state, &mut pending);
        assert!(pending.iter().all(|key| !key.previewed));
        editor.handle_ime(&ImeAction::Disabled);

        preview(&mut editor, &state, &mut pending);
        assert_eq!(editor.raw_text(), "oldab");
        assert_eq!(
            pending.each_ref().map(|key| key.previewed),
            [true, false, true, false, false]
        );
        preview(&mut editor, &state, &mut pending);
        assert_eq!(
            editor.raw_text(),
            "oldab",
            "already previewed insertions stay singular"
        );

        // The actor canceled `a` and moved the caret before acknowledging it.
        // Only the unacknowledged insertion is replayed at the new caret.
        state.selection.start = 1;
        state.selection.end = 1;
        reconcile_text_preview(&mut editor, &state, pending[1..].iter(), target);
        assert_eq!(editor.raw_text(), "obld");
        reconcile_text_preview(&mut editor, &state, pending[3..].iter(), target);
        assert_eq!(editor.raw_text(), "old");
        assert_eq!(editor.control_selection(), state.selection);
    }

    #[test]
    fn editor_paint_ahead_accounts_for_contenteditable_breaks() {
        assert!(!editor_state_ahead_of_paint("hello", "hello"));
        assert!(editor_state_ahead_of_paint("hello!", "hello"));
        assert!(!editor_state_ahead_of_paint("a\nb", "ab"));
        assert!(editor_state_ahead_of_paint("a\nbc", "ab"));
    }

    #[test]
    fn text_feedback_rebases_unacknowledged_keys_after_cancellation_and_script_edits() {
        let mut editor = TextEditor::new("old", &TextStyle::default(), 300., false);
        editor.set_control_selection(trust::doc::ControlSelection {
            start: 3,
            end: 3,
            direction: 0,
        });
        let keys: Vec<_> = ["a", "b", "🦀"]
            .into_iter()
            .map(|text| PendingPageKey {
                form: Some((0, 0)),
                input: KeyInput {
                    key: Key::Character(text.into()),
                    code: String::new(),
                    location: 0,
                    state: KeyState::Pressed,
                    modifiers: Default::default(),
                    repeat: false,
                    composing: false,
                },
                text: Some(text.into()),
                actor_default: true,
                previewed: true,
                clipboard: None,
            })
            .collect();
        // No actor/task/paint acknowledgement is needed to show this burst.
        for key in &keys {
            editor.replace_selection(key.text.as_deref().unwrap());
        }
        assert_eq!(editor.text(), "oldab🦀");
        let mut state = trust::js::EditableState {
            node: 7,
            text: "Q🙂Z".into(),
            selection: trust::doc::ControlSelection {
                start: 1,
                end: 3,
                direction: -1,
            },
        };
        // The first key was canceled after script changed the selection.
        reconcile_text_preview(&mut editor, &state, keys[1..].iter(), (0, 0));
        assert_eq!(editor.text(), "Qb🦀Z");
        // The next input handler transformed the value before acknowledging.
        state.text = "[QBZ]".into();
        state.selection = trust::doc::ControlSelection {
            start: 2,
            end: 2,
            direction: 0,
        };
        reconcile_text_preview(&mut editor, &state, keys[2..].iter(), (0, 0));
        assert_eq!(editor.text(), "[Q🦀BZ]");
        assert_eq!(editor.control_selection().start, 4);
        // The last beforeinput is canceled. Roll back exactly that feedback.
        reconcile_text_preview(&mut editor, &state, keys[3..].iter(), (0, 0));
        assert_eq!(editor.text(), "[QBZ]");
        assert_eq!(editor.control_selection(), state.selection);
        let mut deletion = keys[0].clone();
        deletion.input.key = Key::Backspace;
        deletion.text = None;
        deletion.actor_default = false;
        let replacement = [deletion, keys[1].clone()];
        reconcile_text_preview(&mut editor, &state, replacement.iter(), (0, 0));
        assert_eq!(
            editor.text(),
            "[bBZ]",
            "typing must stay visible behind a native deletion barrier"
        );
        // Canceling the deletion restores the character, while the later b
        // remains pending and is replayed at the canonical caret.
        reconcile_text_preview(&mut editor, &state, replacement[1..].iter(), (0, 0));
        assert_eq!(editor.text(), "[QbBZ]");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Wayland for the native event-loop proxy; creates no window"]
    async fn range_native_gestures_and_keys_keep_the_live_value_and_commit_order() {
        use winit::dpi::PhysicalPosition;
        use winit::platform::wayland::EventLoopBuilderExtWayland;

        fn value(app: &DesktopWindow, name: &str) -> Option<String> {
            let forms = app
                .tab
                .browser
                .current_page()
                .and_then(|page| page.rendered_page())
                .map(|page| page.forms.as_slice())
                .or_else(|| {
                    app.tab
                        .page_layout
                        .as_ref()
                        .map(|page| page.document.forms.as_slice())
                })?;
            forms
                .iter()
                .flat_map(|form| &form.fields)
                .find(|field| field.name == name)
                .map(|field| field.value.clone())
        }

        fn target(app: &DesktopWindow, name: &str) -> (usize, (usize, usize), CssRect) {
            let page = app.tab.page_layout.as_ref().unwrap();
            let (&node, &(form, field)) = page
                .document
                .controls
                .iter()
                .find(|(_, (form, field))| page.document.forms[*form].fields[*field].name == name)
                .unwrap();
            let rect = app
                .scene
                .as_ref()
                .unwrap()
                .control_border_rect(node)
                .unwrap();
            (node, (form, field), rect)
        }

        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true).with_wayland();
        let event_loop = builder.build().unwrap();
        let mut app = static_page_app(
            &event_loop,
            "<input type=range name=static min=10 max=20 step=2 value=14 style='width:180px'>",
        );
        let (node, (form, field), rect) = target(&app, "static");
        let geometry = app.scene.as_ref().unwrap().range_control(node).unwrap();
        let y = rect.y + rect.height / 2.0;
        app.pointer = (0..rect.width as u32)
            .map(|x| CssPoint::new(rect.x + x as f32, y))
            .find(|point| geometry.is_on_thumb(*point))
            .unwrap();
        app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        app.handle_pointer_button(ElementState::Released, MouseButton::Left);
        assert_eq!(value(&app, "static").as_deref(), Some("14"));
        app.pointer = CssPoint::new(rect.x + rect.width - 2.0, rect.y + rect.height / 2.0);
        app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        app.handle_pointer_button(ElementState::Released, MouseButton::Left);
        assert_eq!(value(&app, "static").as_deref(), Some("20"));
        let key = |key| KeyInput {
            key,
            code: String::new(),
            location: 0,
            state: KeyState::Pressed,
            modifiers: Default::default(),
            repeat: false,
            composing: false,
        };
        app.static_range_key(form, field, &key(Key::ArrowLeft));
        assert_eq!(value(&app, "static").as_deref(), Some("18"));

        const PAGE: &str = r#"<!doctype html><style>
            input[type=range] {width:180px; transform:translateX(80px)}
            </style><form><input id=slider name=slider type=range min=0 max=100 step=5 value=25>
            <input name=disabled type=range min=0 max=100 value=60 disabled><br>
            <input id=status name=status readonly></form>
            <script>
            const slider = document.getElementById('slider');
            const events = document.getElementById('status');
            let cancel = true;
            slider.addEventListener('mousedown', event => {
                if (cancel) { cancel = false; event.preventDefault(); events.value += 'x '; }
            });
            slider.addEventListener('keydown', event => {
                if (event.key === 'PageUp') { event.preventDefault(); events.value += 'k '; }
            });
            for (const event of ['input', 'change']) {
                slider.addEventListener(event, e => {
                    if (e.isTrusted && e.bubbles && e.composed === (event === 'input')) {
                        events.value += `${event[0]}${slider.value} `;
                    }
                });
            }
            events.value = 'ready ';
            </script>"#;
        static PAGES: [(&str, &str); 1] = [("/slider", PAGE)];
        let (base, _) = serve_pages(&PAGES).await;
        app.tab.page_layout = None;
        app.scene = None;
        app.navigate(format!("{base}/slider"));
        wait_for_app(&mut app, "the live range control", |app| {
            app.tab.browser.page_is_live() && value(app, "status").as_deref() == Some("ready ")
        })
        .await;
        app.ensure_page_layout(app.browser_viewport());
        recompose(&mut app);
        let (node, (form, field), rect) = target(&app, "slider");
        let track = CssPoint::new(rect.x + rect.width * 0.75, rect.y + rect.height * 0.5);
        app.pointer = track;
        app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        app.handle_pointer_button(ElementState::Released, MouseButton::Left);
        wait_for_app(&mut app, "cancelable range press", |app| {
            value(app, "status").as_deref() == Some("ready x ")
        })
        .await;
        assert_eq!(value(&app, "slider").as_deref(), Some("25"));

        app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        wait_for_app(&mut app, "uncommitted pointer value", |app| {
            value(app, "slider").is_some_and(|value| value != "25")
        })
        .await;
        assert!(value(&app, "status").unwrap().starts_with("ready x i"));
        assert!(!value(&app, "status").unwrap().contains("c"));
        assert_eq!(app.tab.focus, FocusTarget::Form { form, field });
        assert!(app.tab.form_editor.is_none());
        app.pointer.x = rect.x + rect.width + 500.0;
        let point = app.pointer;
        // A final position can remain in the coalescible lane until release.
        // The release carries that sample even when no hover ran first.
        assert!(
            matches!(app.range_pointer_move(point), Some(trust::js::RangePointer::Move {
            node: owner, fraction: 1.0, ..
        }) if owner == node)
        );
        app.handle_pointer_button(ElementState::Released, MouseButton::Left);
        wait_for_app(&mut app, "committing a drag beyond the slider", |app| {
            value(app, "status").is_some_and(|value| value.ends_with("i100 c100 "))
        })
        .await;
        assert_eq!(value(&app, "slider").as_deref(), Some("100"));
        assert!(app.range_drag.is_none());

        assert!(app.dispatch_live_form_key(&key(Key::ArrowLeft), None));
        assert!(app.dispatch_live_form_key(&key(Key::PageUp), None));
        wait_for_app(&mut app, "keyboard range input and cancellation", |app| {
            value(app, "status").is_some_and(|value| value.ends_with("i95 k "))
        })
        .await;
        assert_eq!(value(&app, "slider").as_deref(), Some("95"));
        assert!(app.dispatch_live_form_key(&key(Key::Tab), None));
        wait_for_app(
            &mut app,
            "keyboard range commit on sequential focus transfer",
            |app| value(app, "status").is_some_and(|value| value.ends_with("i95 k c95 ")),
        )
        .await;

        app.ensure_page_layout(app.browser_viewport());
        recompose(&mut app);
        let (_, _, disabled) = target(&app, "disabled");
        app.pointer = CssPoint::new(disabled.x + 2.0, disabled.y + disabled.height * 0.5);
        app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        assert!(app.range_drag.is_none());
        app.handle_pointer_button(ElementState::Released, MouseButton::Left);
        assert_eq!(value(&app, "disabled").as_deref(), Some("60"));

        for (phase, x) in [
            (TouchPhase::Started, track.x),
            (TouchPhase::Moved, 1.0),
            (TouchPhase::Ended, 1.0),
        ] {
            app.handle_touch(winit::event::Touch {
                device_id: DeviceId::dummy(),
                phase,
                force: None,
                id: 42,
                location: PhysicalPosition::new(f64::from(x), f64::from(track.y)),
            });
        }
        wait_for_app(&mut app, "committing the captured touch", |app| {
            value(app, "status").is_some_and(|value| value.ends_with("i0 c0 "))
        })
        .await;
        assert_eq!(value(&app, "slider").as_deref(), Some("0"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Wayland for the native event-loop proxy; creates no window"]
    async fn textarea_preserves_edits_and_caret_across_native_keys_and_script() {
        use winit::platform::wayland::EventLoopBuilderExtWayland;

        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true).with_wayland();
        let event_loop = builder.build().unwrap();
        const PAGE: &str = r#"<!doctype html><meta charset=utf-8>
            <textarea id=prompt rows=2 cols=20 placeholder="Describe your image"
                style="font:16px/20px monospace"></textarea>
            <script>
            const prompt = document.getElementById('prompt');
            prompt.addEventListener('keydown', event => {
                if (event.key === 'F8') {
                    event.preventDefault();
                    prompt.scrollTop = 0;
                }
            });
            prompt.addEventListener('beforeinput', event => {
                if (event.data === '!') event.preventDefault();
            });
            prompt.addEventListener('input', event => {
                if (event.data !== '@') return;
                queueMicrotask(() => {
                    prompt.value = 'A🦀Z\r\nsecond';
                    prompt.defaultValue = 'new default';
                    prompt.setSelectionRange(1, 3, 'backward');
                });
            });
            </script>"#;
        static PAGES: [(&str, &str); 1] = [("/textarea", PAGE)];
        let (base, _requests) = serve_pages(&PAGES).await;
        let mut app = static_page_app(&event_loop, "<p>Before</p>");
        app.tab.page_layout = None;
        app.scene = None;
        app.navigate(format!("{base}/textarea"));
        wait_for_app(&mut app, "the live textarea", |app| {
            app.tab.browser.page_is_live() && app.tab.browser.current_page().is_some()
        })
        .await;
        app.ensure_page_layout(app.browser_viewport());
        let (node, form, field) = {
            let page = app.tab.page_layout.as_ref().unwrap();
            page.document
                .controls
                .iter()
                .find_map(|(&node, &(form, field))| {
                    let control = &page.document.forms[form].fields[field];
                    (control.kind == FieldKind::Textarea && control.selection.is_some())
                        .then_some((node, form, field))
                })
                .expect("the textarea is an actor-owned text control")
        };
        app.focus_form(form, field);

        let key = |app: &mut DesktopWindow, key: Key, text: Option<&str>| {
            for state in [KeyState::Pressed, KeyState::Released] {
                assert!(
                    app.dispatch_live_form_key(
                        &KeyInput {
                            key: key.clone(),
                            code: String::new(),
                            location: 0,
                            state,
                            modifiers: Default::default(),
                            repeat: false,
                            composing: false,
                        },
                        text.filter(|_| state == KeyState::Pressed)
                            .map(str::to_owned),
                    )
                );
            }
        };
        let type_text = |app: &mut DesktopWindow, text: &str| {
            for ch in text.chars() {
                let text = ch.to_string();
                key(app, Key::Character(text.clone()), Some(&text));
            }
        };
        let acknowledged = |app: &DesktopWindow| {
            app.tab.pending_page_keys.is_empty()
                && app.tab.queued_form_input.is_empty()
                && !app.tab.browser.form_value_pending(node)
        };
        let check_editor = |app: &DesktopWindow, value, selection| {
            let editor = app.tab.form_editor.as_ref().unwrap();
            assert_eq!(editor.raw_text(), value);
            assert_eq!(editor.control_selection(), selection);
        };
        let caret = |offset| trust::doc::ControlSelection {
            start: offset,
            end: offset,
            direction: 0,
        };

        // HTML #the-textarea-element and #textFieldSelection: the actor's
        // acknowledgement uses the dirty value and its UTF-16 offsets.
        let first = "Paint a forest 🦀 at sunset";
        type_text(&mut app, "P");
        // A native frame may be drawn before the actor processes the key.
        // Its placeholder, glyphs and caret must all depict the same value.
        recompose(&mut app);
        let mut preview = app.scene.as_ref().unwrap().clone();
        assert!(app.paint_focused_form(&mut preview).is_some());
        assert!(preview.primitives.iter().any(|command| matches!(command,
            DisplayCommand::GlyphRun { node: owner, shaped, .. } if *owner == node && shaped.text == "P")));
        assert!(!preview.primitives.iter().any(|command| matches!(command,
            DisplayCommand::GlyphRun { node: owner, shaped, .. } if *owner == node && shaped.text.contains("Describe your image"))));
        type_text(&mut app, first.strip_prefix('P').unwrap());
        wait_for_app(&mut app, "the first key burst", acknowledged).await;
        check_editor(&app, first, caret(first.encode_utf16().count() as u32));
        key(&mut app, Key::Enter, None);
        type_text(&mut app, "end.");
        key(&mut app, Key::ArrowLeft, None);
        type_text(&mut app, "!s");
        wait_for_app(
            &mut app,
            "native line break and caret movement",
            acknowledged,
        )
        .await;
        let multiline = "Paint a forest 🦀 at sunset\nends.";
        check_editor(
            &app,
            multiline,
            caret(multiline.encode_utf16().count() as u32 - 1),
        );
        // A script can set the value and selection during the input task.
        // The next ordinary key must replace the selected emoji, including
        // when its UTF-16 length differs from the inserted text's length.
        type_text(&mut app, "@");
        wait_for_app(&mut app, "script's textarea rewrite", acknowledged).await;
        check_editor(
            &app,
            "A🦀Z\nsecond",
            trust::doc::ControlSelection {
                start: 1,
                end: 3,
                direction: -1,
            },
        );
        type_text(&mut app, "Ω");
        wait_for_app(&mut app, "the replacement's rendered value", |app| {
            acknowledged(app)
                && app
                    .tab
                    .browser
                    .current_page()
                    .and_then(|page| page.rendered_page())
                    .is_some_and(|page| page.forms[form].fields[field].value == "AΩZ\nsecond")
        })
        .await;
        check_editor(&app, "AΩZ\nsecond", caret(2));
        app.ensure_page_layout(app.browser_viewport());
        app.sync_focused_form();
        check_editor(&app, "AΩZ\nsecond", caret(2));
        let page = app.tab.page_layout.as_ref().unwrap();
        assert_eq!(
            page.document.rich_editors[&node]
                .pending_text
                .as_ref()
                .unwrap()
                .text,
            "AΩZ\nsecond"
        );
        assert!(page.layout.paint.primitives.iter().any(|primitive| {
            matches!(primitive, DisplayCommand::GlyphRun { node: owner, shaped, .. }
                if *owner == node && shaped.text == "second")
        }));

        // CSS Overflow 3 #scrolling: a long native edit moves the value and
        // its insertion point inside the same stationary textarea scrollport.
        let long = "line one\nline two\nline three\nline four\nline five\nline six";
        let editor = app.tab.form_editor.as_mut().unwrap();
        editor.select_all();
        editor.replace_selection(long);
        app.finish_text_edit_as(Some("insertFromPaste"), false);
        fn rendered(app: &DesktopWindow) -> Option<&trust::http::RenderedPage> {
            app.tab
                .browser
                .current_page()
                .and_then(|page| page.rendered_page())
        }
        wait_for_app(&mut app, "the pasted textarea value", |app| {
            acknowledged(app)
                && rendered(app).is_some_and(|page| page.forms[form].fields[field].value == long)
        })
        .await;
        let paint_edit = |app: &mut DesktopWindow| {
            app.ensure_page_layout(app.browser_viewport());
            app.sync_focused_form();
            recompose(app);
            let mut scene = app.scene.as_ref().unwrap().clone();
            app.paint_focused_form(&mut scene)
        };
        let scroll_top = |app: &DesktopWindow| {
            rendered(app).and_then(|page| {
                page.rich_editors
                    .get(&node)?
                    .textarea
                    .as_ref()
                    .map(|view| view.scroll.y)
            })
        };
        paint_edit(&mut app);
        wait_for_app(&mut app, "the textarea's caret reveal", |app| {
            scroll_top(app).is_some_and(|top| top > 60.0)
        })
        .await;
        assert!(paint_edit(&mut app).is_some(), "the final caret is visible");
        let page = app.tab.page_layout.as_ref().unwrap();
        let presentation = &page.document.rich_editors[&node];
        let bounds = page.layout.boxes[&node];
        assert!(page.layout.paint.primitives.iter().any(|primitive| {
            matches!(primitive, DisplayCommand::GlyphRun { node: owner, shaped, .. }
                if *owner == node && shaped.text == "line six")
        }));
        let viewport = app.scene.as_ref().unwrap().content_viewport;
        app.pointer = CssPoint::new(
            viewport.x + bounds.left as f32 + presentation.origin.x,
            viewport.y + bounds.top as f32 + presentation.origin.y + 10.0,
        );
        app.position_form_caret(form, field);
        wait_for_app(&mut app, "the clicked scrolled line", acknowledged).await;
        check_editor(&app, long, caret(long.find("line five").unwrap() as u32));
        assert!(paint_edit(&mut app).is_some());

        key(&mut app, Key::Other("F8".into()), None);
        wait_for_app(&mut app, "script scrolling up", |app| {
            acknowledged(app) && scroll_top(app) == Some(0.0)
        })
        .await;
        assert!(paint_edit(&mut app).is_none());
        assert_eq!(app.tab.browser.interaction().nested_scroll[&node].y, 0.0);

        key(&mut app, Key::ArrowDown, None);
        wait_for_app(&mut app, "the moved caret", acknowledged).await;
        paint_edit(&mut app);
        wait_for_app(&mut app, "revealing the moved caret", |app| {
            scroll_top(app).is_some_and(|top| top > 60.0)
        })
        .await;
        app.tab.form_editor.as_mut().unwrap().select_all();
        app.tab.form_editor.as_mut().unwrap().replace_selection("");
        app.finish_text_edit_as(Some("deleteContentBackward"), false);
        wait_for_app(&mut app, "clearing the scrolled textarea", |app| {
            acknowledged(app)
                && scroll_top(app) == Some(0.0)
                && rendered(app).is_some_and(|page| page.forms[form].fields[field].value.is_empty())
        })
        .await;
        assert!(paint_edit(&mut app).is_some());
        assert!(
            app.tab
                .page_layout
                .as_ref()
                .unwrap()
                .layout
                .paint
                .primitives
                .iter()
                .any(|primitive| {
                    matches!(primitive, DisplayCommand::GlyphRun { node: owner, shaped, .. }
                if *owner == node && shaped.text.contains("Describe your image"))
                })
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Wayland for the native event-loop proxy; creates no window"]
    async fn live_editor_tab_waits_for_cancellation_before_focus_transfer() {
        use winit::platform::wayland::EventLoopBuilderExtWayland;
        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true).with_wayland();
        let event_loop = builder.build().unwrap();
        static PAGES: [(&str, &str); 1] = [(
            "/tab",
            r#"<textarea id=term>first</textarea><input value=second><input value=third>
            <script>
            const term = document.getElementById('term');
            term.focus();
            let seen = false;
            term.addEventListener('keydown', e => {
                if (e.key === 'Tab' && !seen) {
                    seen = true;
                    e.preventDefault();
                    document.title = "completed";
                }
            });
            </script>"#,
        )];
        let (base, _requests) = serve_pages(&PAGES).await;
        let mut app = static_page_app(&event_loop, "<p>Before</p>");
        app.tab.page_layout = None;
        app.scene = None;
        app.navigate(format!("{base}/tab"));
        let focused = |app: &DesktopWindow, text: &str| {
            app.tab
                .form_editor
                .as_ref()
                .is_some_and(|editor| editor.text() == text)
        };
        wait_for_app(&mut app, "the live textarea", |app| focused(app, "first")).await;
        for (shift, expected) in [(false, "first"), (false, "second"), (true, "first")] {
            app.ensure_page_layout(app.browser_viewport());
            recompose(&mut app);
            let mut input = KeyInput {
                key: Key::Tab,
                code: "Tab".into(),
                location: 0,
                state: KeyState::Pressed,
                modifiers: Default::default(),
                repeat: false,
                composing: false,
            };
            input.modifiers.shift = shift;
            app.handle_tab_press(&input);
            input.state = KeyState::Released;
            assert!(app.dispatch_live_form_key(&input, None));
            wait_for_app(&mut app, "keydown and focus default", |app| {
                app.tab.pending_page_keys.is_empty()
                    && app.tab.queued_form_input.is_empty()
                    && app.tab.browser.page_title() == Some("completed")
                    && focused(app, expected)
            })
            .await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Wayland for the native event-loop proxy; creates no window"]
    async fn mixed_editor_keys_wait_for_live_focus_and_native_default() {
        use winit::platform::wayland::EventLoopBuilderExtWayland;
        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true).with_wayland();
        let event_loop = builder.build().unwrap();
        static PAGES: [(&str, &str); 1] = [(
            "/editor",
            r#"<div id=editor contenteditable><p>left</p></div><textarea id=next>right</textarea>
            <script>
            const editor = document.getElementById('editor'), next = document.getElementById('next');
            editor.focus();
            getSelection().collapse(editor.firstChild.firstChild,4);
            editor.oninput=()=>queueMicrotask(()=>{
                next.focus();
                next.setSelectionRange(0,2,'forward');
            });
            next.onkeydown=e=>{if(e.key==='Backspace') editor.remove()};
            const trace=[];
            document.addEventListener('keydown', e=>trace.push(e.target.id+':'+e.key));
            document.addEventListener('input', e=>trace.push(e.target.id+':'+e.inputType));
            document.addEventListener('keyup', e=>{
                trace.push(e.target.id+':up');
                if(e.key==='z'||e.key==='n') document.title=trace.join(' ')+' '+editor.textContent+' '+next.value;
            });
            </script>"#,
        )];
        let (base, _requests) = serve_pages(&PAGES).await;
        let mut app = static_page_app(&event_loop, "<p>Before</p>");
        app.tab.page_layout = None;
        app.scene = None;
        app.navigate(format!("{base}/editor"));
        wait_for_app(&mut app, "the live contenteditable", |app| {
            matches!(app.tab.focus, FocusTarget::Form { .. })
                && app
                    .tab
                    .form_editor
                    .as_ref()
                    .is_some_and(|editor| editor.text() == "left")
        })
        .await;
        let send_key = |app: &mut DesktopWindow, key: Key, text: Option<&str>| {
            for state in [KeyState::Pressed, KeyState::Released] {
                assert!(
                    app.dispatch_live_form_key(
                        &KeyInput {
                            key: key.clone(),
                            code: String::new(),
                            location: 0,
                            state,
                            modifiers: Default::default(),
                            repeat: false,
                            composing: false,
                        },
                        text.filter(|_| state == KeyState::Pressed)
                            .map(str::to_owned),
                    )
                );
            }
        };
        for (key, text) in [
            (Key::Character("a".into()), Some("a")),
            (Key::Backspace, None),
            (Key::Character("z".into()), Some("z")),
        ] {
            send_key(&mut app, key, text);
        }
        assert_eq!(app.tab.pending_page_keys.len(), 2);
        assert_eq!(app.tab.queued_form_input.len(), 4);
        wait_for_app(&mut app, "the complete mixed key burst", |app| {
            app.tab.pending_page_keys.is_empty()
                && app.tab.queued_form_input.is_empty()
                && app.tab.browser.page_title().is_some()
        })
        .await;
        assert_eq!(
            app.tab.browser.page_title(),
            Some(concat!(
                "editor:a editor:insertText next:up ",
                "next:Backspace next:deleteContentBackward next:up ",
                "next:z next:insertText next:up lefta zght"
            ))
        );
        send_key(&mut app, Key::Character("v".into()), Some("v"));
        assert!(app.tab.pending_page_keys.iter().any(|key| key.previewed));
        app.handle_ime(Ime::Enabled);
        app.handle_ime(Ime::Preedit("ni".into(), Some((2, 2))));
        app.handle_ime(Ime::Commit("你".into()));
        send_key(&mut app, Key::Character("n".into()), Some("n"));
        wait_for_app(&mut app, "the text and IME burst", |app| {
            app.tab
                .browser
                .page_title()
                .is_some_and(|title| title.contains("next:n "))
        })
        .await;
        let title = app.tab.browser.page_title().unwrap();
        assert!(title.ends_with(" lefta zv你nght"), "{title}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Wayland for the native event-loop proxy; creates no window"]
    async fn plain_contenteditable_preview_reconciles_cancellation_and_selection() {
        use winit::platform::wayland::EventLoopBuilderExtWayland;
        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true).with_wayland();
        let event_loop = builder.build().unwrap();
        // Input Events 2: beforeinput can cancel or move Selection before the
        // DOM edit. Native feedback is reversible and never edits the DOM.
        const PAGE: &str = r#"<style>
          #editor { width: 240px; min-height: 36px; color: #123456; }
          #editor p { margin: 0; white-space: pre-wrap; }
          #editor p:empty:before { content: 'Placeholder'; color: gray; }
          #editor p::selection { background: #ff00aa; color: #ffdd33; }
          </style><div id=rich contenteditable><p><strong>Styled</strong></p></div>
          <div id=empty contenteditable><p></p></div>
          <div id=editor contenteditable><p>old</p></div>
          <script>
          const editor = document.getElementById('editor');
          editor.addEventListener('beforeinput', e => {
            if (e.data === 'x') e.preventDefault();
            if (e.data === 'b') getSelection().collapse(editor.firstChild.firstChild, 0);
            if (e.data === 's') {
              e.preventDefault();
              const text = editor.firstChild.firstChild;
              getSelection().setBaseAndExtent(text, 0, text, text.length);
            }
          });
          editor.addEventListener('input', () => {
            document.title = editor.textContent;
            if (editor.textContent === 'bolda') editor.style.fontSize = '32px';
          });
          </script>"#;
        static PAGES: [(&str, &str); 1] = [("/editor", PAGE)];
        let (base, _requests) = serve_pages(&PAGES).await;
        let mut app = static_page_app(&event_loop, "<p>Before</p>");
        // The static helper fabricates generation 1 without committing it to
        // BrowserController. Discard that synthetic cache before the first
        // real navigation also commits generation 1.
        app.tab.page_layout = None;
        app.scene = None;
        app.navigate(format!("{base}/editor"));
        wait_for_app(&mut app, "the editor's first render", |app| {
            app.tab.browser.page_is_live()
                && app
                    .tab
                    .browser
                    .current_page()
                    .and_then(|page| page.rendered_page())
                    .is_some_and(|page| {
                        page.controls.iter().any(|(_, &(form, field))| {
                            let control = &page.forms[form].fields[field];
                            control.kind == FieldKind::Textarea
                                && control.selection.is_none()
                                && control.editing_value() == "old"
                        })
                    })
        })
        .await;
        app.ensure_page_layout(app.browser_viewport());
        let (node, form, field) = {
            let page = app.tab.page_layout.as_ref().unwrap();
            page.document
                .controls
                .iter()
                .find_map(|(&node, &(form, field))| {
                    let control = &page.document.forms[form].fields[field];
                    (control.kind == FieldKind::Textarea
                        && control.selection.is_none()
                        && control.editing_value() == "old")
                        .then_some((node, form, field))
                })
                .unwrap()
        };
        assert!(
            app.tab.page_layout.as_ref().unwrap().document.rich_editors[&node]
                .pending_text
                .is_some(),
            "the unformatted editor must have a pending-text presentation"
        );
        app.focus_form(form, field);
        wait_for_app(&mut app, "the canonical editing selection", |app| {
            app.tab.browser.page_editable_state(node).is_some()
        })
        .await;
        recompose(&mut app);
        let editor_text_node = app.tab.page_layout.as_ref().unwrap().document.rich_editors[&node]
            .pending_text
            .as_ref()
            .unwrap()
            .text_nodes[0];
        let pointer_on_editor = text_at(&app, "old", 1);

        for text in ["a", "b", "x"] {
            let input = KeyInput {
                key: Key::Character(text.into()),
                code: String::new(),
                location: 0,
                state: KeyState::Pressed,
                modifiers: Default::default(),
                repeat: false,
                composing: false,
            };
            assert!(app.dispatch_live_form_key(&input, Some(text.into())));
        }
        assert_eq!(app.tab.form_editor.as_ref().unwrap().text(), "oldabx");
        assert_eq!(app.tab.pending_page_keys.len(), 3);
        assert!(app.tab.queued_form_input.is_empty());
        // The existing CSS surface is kept while both text and caret use the
        // same immediate native preview, before any actor acknowledgement.
        let mut scene = desktop_chrome(
            app.metrics,
            &app.tab.browser.snapshot(),
            &ChromeModel {
                tab_strip_height: app.strip_height(),
                ..ChromeModel::default()
            },
        );
        let page = app.tab.page_layout.as_ref().unwrap();
        scene.append_page(&page.layout.paint, CssPoint::default());
        let scoped_caret = app.paint_focused_form(&mut scene);
        assert!(scoped_caret.is_some(), "the preview has a scoped caret");
        assert!(scene.primitives.iter().any(|command| matches!(command,
            DisplayCommand::GlyphRun { shaped, .. } if shaped.text == "oldabx")));
        assert!(!scene.primitives.iter().any(|command| matches!(command,
            DisplayCommand::GlyphRun { shaped, .. } if shaped.text.contains("Placeholder"))));
        // A preview has no selectable DOM offsets. Real pointer input first
        // restores the retained canonical scene so selection targets this
        // editor's Text node instead of unrelated nearby text.
        app.scene = Some(scene);
        app.pointer = pointer_on_editor;
        assert!(app.scene_has_speculative_editor_text);
        app.rollback_editor_preview_for_pointer();
        let point = app.begin_selection_gesture(false).unwrap().point().unwrap();
        assert_eq!(point.node, editor_text_node);
        assert!(!app.scene_has_speculative_editor_text);
        assert!(app.force_full_raster);
        app.clear_text_selection();
        app.tab.text_selection.serial = 0;

        wait_for_app(&mut app, "the cancelled and retargeted keys", |app| {
            app.tab.pending_page_keys.is_empty()
                && app.tab.queued_form_input.is_empty()
                && app
                    .tab
                    .browser
                    .page_editable_state(node)
                    .is_some_and(|state| state.text == "bolda")
                && app.tab.browser.page_title() == Some("bolda")
        })
        .await;
        let editor = app.tab.form_editor.as_ref().unwrap();
        assert_eq!(editor.text(), "bolda");
        assert_eq!(editor.control_selection().start, 1);
        assert_eq!(editor.control_selection().end, 1);
        assert_eq!(app.tab.browser.page_title(), Some("bolda"));

        // A focused editor must follow an authored font change without
        // changing its live selection. Compare its caret with the canonical
        // glyph cluster, not only with a second native-editor calculation.
        wait_for_app(&mut app, "the focused editor's new CSS font size", |app| {
            app.tab
                .browser
                .current_page()
                .and_then(|page| page.rendered_page())
                .and_then(|page| page.rich_editors.get(&node))
                .is_some_and(|presentation| presentation.style.size == 32.0)
        })
        .await;
        app.ensure_page_layout(app.browser_viewport());
        let mut scene = desktop_chrome(
            app.metrics,
            &app.tab.browser.snapshot(),
            &ChromeModel {
                tab_strip_height: app.strip_height(),
                ..ChromeModel::default()
            },
        );
        let page = app.tab.page_layout.as_ref().unwrap();
        scene.append_page(&page.layout.paint, CssPoint::default());
        let canonical_caret_x = scene
            .primitives
            .iter()
            .find_map(|command| match command {
                DisplayCommand::GlyphRun { shaped, .. } if shaped.text == "bolda" => shaped
                    .clusters
                    .iter()
                    .find(|cluster| cluster.text_range.start == 1)
                    .map(|cluster| cluster.x),
                _ => None,
            })
            .expect("the changed font has a canonical glyph cluster");
        assert!(app.paint_focused_form(&mut scene).is_some());
        let editor = app.tab.form_editor.as_mut().unwrap();
        let (_, caret, _) = editor.geometry();
        assert_eq!(editor.control_selection().start, 1);
        assert_eq!(editor.control_selection().end, 1);
        assert!(
            (caret.unwrap().x - canonical_caret_x).abs() < 1.0,
            "the focused caret must use the changed glyph metrics"
        );

        // beforeinput can select the entire editing host. Its authored
        // ::selection background and foreground remain canonical while the
        // replacement key awaits the actor, including when an old selected
        // scene survives a later collapsed selection report.
        let input = |text: &str| KeyInput {
            key: Key::Character(text.into()),
            code: String::new(),
            location: 0,
            state: KeyState::Pressed,
            modifiers: Default::default(),
            repeat: false,
            composing: false,
        };
        assert!(app.dispatch_live_form_key(&input("s"), Some("s".into())));
        wait_for_app(&mut app, "the script-selected editor text", |app| {
            app.tab.pending_page_keys.is_empty()
                && app.tab.queued_form_input.is_empty()
                && app
                    .tab
                    .browser
                    .page_editable_state(node)
                    .is_some_and(|state| {
                        state.text == "bolda"
                            && state.selection.start == 0
                            && state.selection.end == 5
                    })
                && app
                    .tab
                    .browser
                    .page_selection()
                    .1
                    .is_some_and(|report| !report.segments.is_empty())
        })
        .await;
        app.sync_page_selection();
        app.sync_page_selection();
        assert!(app.tab.text_selection.selects());
        app.ensure_page_layout(app.browser_viewport());
        recompose(&mut app);
        assert!(app.scene_has_page_selection);
        let mut selected_scene = app.scene.as_ref().unwrap().clone();
        assert!(selected_scene.primitives.iter().any(|command| matches!(
            command,
            DisplayCommand::FillRect {
                color: PaintColor::Rgba(255, 0, 170, 255),
                ..
            }
        )));
        let selected_paint = selected_scene.primitives.clone();
        assert!(app.paint_focused_form(&mut selected_scene).is_none());
        assert_eq!(selected_scene.primitives, selected_paint);
        assert!(app.dispatch_live_form_key(&input("z"), Some("z".into())));
        assert!(!app.tab.pending_page_keys.back().unwrap().previewed);
        assert_eq!(app.tab.form_editor.as_ref().unwrap().text(), "bolda");
        wait_for_app(&mut app, "the selected text replacement", |app| {
            app.tab.pending_page_keys.is_empty()
                && app.tab.queued_form_input.is_empty()
                && app
                    .tab
                    .browser
                    .page_editable_state(node)
                    .is_some_and(|state| state.text == "z")
                && app
                    .tab
                    .browser
                    .page_selection()
                    .1
                    .is_some_and(|report| report.segments.is_empty())
        })
        .await;
        app.sync_page_selection();
        assert!(!app.tab.text_selection.selects());
        assert!(
            app.scene_has_page_selection,
            "the retained scene is still selected"
        );
        assert!(app.dispatch_live_form_key(&input("q"), Some("q".into())));
        assert!(!app.tab.pending_page_keys.back().unwrap().previewed);
        wait_for_app(&mut app, "the key behind a stale selected scene", |app| {
            app.tab.pending_page_keys.is_empty()
                && app.tab.queued_form_input.is_empty()
                && app
                    .tab
                    .browser
                    .page_editable_state(node)
                    .is_some_and(|state| state.text == "zq")
        })
        .await;

        let (rich_node, rich_form, rich_field) = {
            let page = app.tab.page_layout.as_ref().unwrap();
            page.document
                .controls
                .iter()
                .find_map(|(&node, &(form, field))| {
                    page.document
                        .rich_editors
                        .get(&node)
                        .is_some_and(|presentation| presentation.pending_text.is_none())
                        .then_some((node, form, field))
                })
                .unwrap()
        };
        app.focus_form(rich_form, rich_field);
        wait_for_app(&mut app, "the rich editor's selection", |app| {
            app.tab.browser.page_editable_state(rich_node).is_some()
        })
        .await;
        let input = KeyInput {
            key: Key::Character("z".into()),
            code: String::new(),
            location: 0,
            state: KeyState::Pressed,
            modifiers: Default::default(),
            repeat: false,
            composing: false,
        };
        assert!(app.dispatch_live_form_key(&input, Some("z".into())));
        assert_eq!(app.tab.form_editor.as_ref().unwrap().text(), "Styled");
        assert!(!app.tab.pending_page_keys.back().unwrap().previewed);
        wait_for_app(&mut app, "the rich editor's key", |app| {
            app.tab.pending_page_keys.is_empty() && app.tab.queued_form_input.is_empty()
        })
        .await;

        app.ensure_page_layout(app.browser_viewport());
        let (empty_node, empty_form, empty_field) = {
            let page = app.tab.page_layout.as_ref().unwrap();
            page.document
                .controls
                .iter()
                .find_map(|(&node, &(form, field))| {
                    let control = &page.document.forms[form].fields[field];
                    (control.kind == FieldKind::Textarea
                        && control.selection.is_none()
                        && control.editing_value().is_empty())
                    .then_some((node, form, field))
                })
                .unwrap()
        };
        app.focus_form(empty_form, empty_field);
        wait_for_app(&mut app, "the empty editor's selection", |app| {
            app.tab.browser.page_editable_state(empty_node).is_some()
        })
        .await;
        recompose(&mut app);
        assert!(app.dispatch_live_form_key(&input, Some("z".into())));
        assert_eq!(app.tab.form_editor.as_ref().unwrap().text(), "");
        assert!(!app.tab.pending_page_keys.back().unwrap().previewed);

        // A reused screen rectangle is not proof that a new focus, scale or
        // document kept the window manager's previous IME state.
        let cached = (
            app.tab.id,
            app.tab.browser.document_generation(),
            CssRect::new(20.0, 30.0, 1.0, 18.0),
        );
        app.scoped_ime_cursor = Some(cached);
        app.set_focus(FocusTarget::Page);
        assert!(app.scoped_ime_cursor.is_none());
        app.scoped_ime_cursor = Some(cached);
        app.update_metrics(None);
        assert!(app.scoped_ime_cursor.is_none());
        app.scoped_ime_cursor = Some(cached);
        app.retire_page_loading();
        assert!(app.scoped_ime_cursor.is_none());
    }

    /// A desktop app showing `html` as a static page (no live Document),
    /// composed as `draw` composes it.
    fn static_page_app(event_loop: &EventLoop<AppEvent>, html: &str) -> DesktopWindow {
        let browser = BrowserController::new(Handle::current(), || {}, CssSize::new(640.0, 480.0));
        let mut app = DesktopWindow::for_test(
            browser,
            Handle::current(),
            event_loop.create_proxy(),
            RendererPreference::Cpu,
            None,
        );
        app.clipboard = None;
        app.metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(640, 480), ScaleFactor::new(1.0));
        let response = trust::http::Response {
            internal: None,
            service_client: None,
            url: url::Url::parse("https://example.test/page").unwrap(),
            status: 200,
            status_text: String::new(),
            content_type: "text/html".into(),
            headers: Vec::new(),
            body: html.as_bytes().to_vec(),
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
            trust::layout2::Viewport::new(640.0, 400.0),
            1.0,
            None,
            &Default::default(),
        )
        .unwrap();
        let (document, layout) = DesktopPageAdapter::from_rendered(response.url, rendered);
        app.tab.page_layout = Some(PageLayoutCache {
            generation: 1,
            revision: 1,
            rendered_revision: 1,
            viewport: CssSize::new(640.0, 400.0),
            device_pixel_ratio: 1.0,
            frozen: false,
            document,
            layout,
            scroll_offsets: HashMap::new(),
        });
        app.tab.text_selection.document_generation = app.tab.browser.document_generation();
        recompose(&mut app);
        app.set_focus(FocusTarget::Page);
        app
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Wayland for the native event-loop proxy; creates no window"]
    async fn static_actor_handoff_adopts_pixels_and_reflows_changed_inputs() {
        use winit::platform::wayland::EventLoopBuilderExtWayland;
        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true).with_wayland();
        let event_loop = builder.build().unwrap();
        let mut app = static_page_app(&event_loop, "<p>Before</p>");
        app.tab.page_layout = None;
        app.scene = None;
        const PAGE: &str = r#"<!doctype html>
            <div id=probe style="width:25vw;height:30px;background:#156b48">Before</div>
            <script>
            const probe = document.getElementById('probe');
            probe.addEventListener('click', () => { probe.textContent = 'Settled'; }, { once:true });
            </script>"#;
        static PAGES: [(&str, &str); 1] = [("/retire", PAGE)];
        let (base, requests) = serve_pages(&PAGES).await;
        let viewport = app.browser_viewport();
        app.tab.browser.handle_action(UserAction::Resize(viewport));
        app.navigate(format!("{base}/retire"));
        wait_for_app(&mut app, "the resident page", |app| {
            app.tab.browser.page_is_live()
                && app
                    .tab
                    .browser
                    .current_page()
                    .and_then(|page| page.rendered_page())
                    .is_some()
        })
        .await;
        app.ensure_page_layout(viewport);
        let generation = app.tab.browser.document_generation();
        let cached = app.tab.page_layout.as_ref().unwrap();
        let before = cached.layout.clone();
        let activation = before
            .paint
            .primitives
            .iter()
            .find_map(|command| {
                let DisplayCommand::HitRegion(region) = command else {
                    return None;
                };
                region
                    .link
                    .as_ref()
                    .filter(|link| matches!(link, Link::JsClick { .. }))
                    .cloned()
            })
            .unwrap();
        app.tab
            .browser
            .handle_action(UserAction::Activate(activation));
        wait_for_app(&mut app, "the final actor handoff", |app| {
            !app.tab.browser.page_is_live() && app.tab.browser.page_render_is_final()
        })
        .await;
        let final_page = app
            .tab
            .browser
            .current_page()
            .unwrap()
            .rendered_page()
            .unwrap();
        assert_eq!(final_page.viewport.width, viewport.width);
        assert_eq!(final_page.viewport.height, viewport.height);
        let final_layout = final_page.layout.clone();
        assert!(!Arc::ptr_eq(&before, &final_layout));
        assert!(final_layout.paint.primitives.iter().any(|command| {
            matches!(command, DisplayCommand::GlyphRun {shaped, ..} if shaped.text == "Settled")
        }));
        app.ensure_page_layout(viewport);
        assert!(Arc::ptr_eq(
            &app.tab.page_layout.as_ref().unwrap().layout,
            &final_layout
        ));

        app.relayout_cached_page();
        app.ensure_page_layout(viewport);
        let input_relayout = app.tab.page_layout.as_ref().unwrap().layout.clone();
        assert!(!Arc::ptr_eq(&input_relayout, &final_layout));

        // A same-document fragment updates the static source URL even at the
        // same viewport. That stale presentation must be rebuilt.
        app.tab
            .browser
            .handle_action(UserAction::Navigate(format!("{base}/retire#probe")));
        assert_eq!(app.tab.browser.document_generation(), generation);
        app.ensure_page_layout(viewport);
        let fragment_page = app.tab.page_layout.as_ref().unwrap();
        assert_eq!(fragment_page.document.base.fragment(), Some("probe"));
        assert!(!Arc::ptr_eq(&fragment_page.layout, &input_relayout));

        let resized = CssSize::new(viewport.width / 2.0, viewport.height);
        app.tab.browser.handle_action(UserAction::Resize(resized));
        app.ensure_page_layout(resized);
        let rebuilt = app.tab.page_layout.as_ref().unwrap();
        assert_eq!(rebuilt.viewport, resized);
        assert!(rebuilt.layout.paint.primitives.iter().any(|command| {
            matches!(command, DisplayCommand::Fill {
                shape: PaintShape::Rect(rect),
                brush: PaintBrush::Solid(PaintColor::Rgba(21, 107, 72, 255)),
            } if (rect.width - resized.width / 4.0).abs() < 0.01)
        }));
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    fn recompose(app: &mut DesktopWindow) {
        let mut scene = desktop_chrome(
            app.metrics,
            &app.tab.browser.snapshot(),
            &ChromeModel {
                tab_strip_height: app.strip_height(),
                ..ChromeModel::default()
            },
        );
        let page = app.tab.page_layout.as_ref().unwrap();
        scene.append_page_with_selection(
            &page.layout.paint,
            CssPoint::default(),
            0.0,
            &HashMap::new(),
            app.tab.text_selection.paint.as_ref(),
        );
        app.paint_tab_strip(&mut scene);
        app.paint_page_context_menu(&mut scene);
        app.scene_has_page_selection =
            app.tab.terminal.is_none() && app.tab.text_selection.selects();
        app.scene_has_speculative_editor_text = false;
        app.scene = Some(scene);
    }

    /// The window point of byte `byte` of the run laying out `text`, at
    /// its vertical middle.
    fn text_at(app: &DesktopWindow, text: &str, byte: usize) -> CssPoint {
        let scene = app.scene.as_ref().unwrap();
        let content = scene.content_viewport;
        scene
            .primitives
            .iter()
            .find_map(|command| match command {
                DisplayCommand::GlyphRun { origin, shaped, .. } if shaped.text == text => {
                    let x = shaped
                        .clusters
                        .iter()
                        .find(|cluster| cluster.text_range.start == byte)
                        .map_or(shaped.advance, |cluster| cluster.x + 0.5);
                    Some(CssPoint::new(
                        content.x + origin.x + x,
                        content.y + origin.y + shaped.line_height / 2.0,
                    ))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no run {text:?}"))
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Wayland for the native event-loop proxy; creates no window"]
    async fn native_vertical_heart_drags_the_principal_scrollport() {
        use winit::platform::wayland::EventLoopBuilderExtWayland;
        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true).with_wayland();
        let event_loop = builder.build().unwrap();
        let mut app = static_page_app(
            &event_loop,
            r#"<!doctype html><style>
               html{overflow:hidden} body{margin:0}
               #reading{height:200px;overflow:auto}
               </style><header style='height:40px'>Header</header>
               <main><div id=reading><div style='height:800px'>Reading</div></div></main>"#,
        );
        let mut scene = app.scene.take().unwrap();
        let node = scene.principal_scrollport().unwrap().node;
        let [_, (_, bottom)] = scene.principal_scrollport().unwrap().scroll_limits();
        let snapshot = app.tab.browser.snapshot();
        let chrome = ChromeModel {
            heart: app.heart_visual(&scene, &snapshot),
            ..ChromeModel::default()
        };
        paint_desktop_overlay(&mut scene, &snapshot, &chrome);
        let thumb = scene
            .controls
            .iter()
            .find(|control| control.id == ControlId::VerticalHeart)
            .unwrap()
            .rect;
        let x = thumb.x + thumb.width / 2.0;
        let (start, end) = vertical_heart_track(scene.content_viewport, false);
        app.scene = Some(scene);
        let offset =
            |app: &DesktopWindow| app.tab.page_layout.as_ref().unwrap().scroll_offsets[&node];

        app.pointer = CssPoint::new(x, start + 5.0);
        app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        app.pointer_moved(None, CssPoint::new(x, end + 5.0));
        app.handle_pointer_button(ElementState::Released, MouseButton::Left);
        assert_eq!(offset(&app), CssPoint::new(0.0, bottom));
        assert_eq!(app.tab.browser.interaction().scroll, CssPoint::default());

        let touch = |app: &mut DesktopWindow, phase, y| {
            app.handle_touch(winit::event::Touch {
                device_id: DeviceId::dummy(),
                phase,
                location: winit::dpi::PhysicalPosition::new(f64::from(x), f64::from(y)),
                force: None,
                id: 123,
            });
        };
        touch(&mut app, TouchPhase::Started, (start + end) / 2.0);
        assert_eq!(offset(&app), CssPoint::new(0.0, bottom / 2.0));
        touch(&mut app, TouchPhase::Moved, start);
        touch(&mut app, TouchPhase::Ended, start);
        assert_eq!(offset(&app), CssPoint::default());
        assert_eq!(app.tab.browser.interaction().scroll, CssPoint::default());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Wayland for the native event-loop proxy; creates no window"]
    async fn native_touch_panning_latches_policy_and_preserves_mouse_position() {
        use winit::platform::wayland::EventLoopBuilderExtWayland;
        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true).with_wayland();
        let event_loop = builder.build().unwrap();
        for (action, expected) in [
            ("none", 0.0),
            ("pan-x", 0.0),
            ("pan-y", 50.0),
            ("pan-down", 50.0),
            ("pan-up", 0.0),
        ] {
            let mut app = static_page_app(
                &event_loop,
                &format!(
                    "<style>body{{margin:0}}#sc{{width:180px;height:140px;overflow:auto}}\
                 #target{{height:600px;touch-action:{action}}}</style><div id=sc><div id=target></div></div>"
                ),
            );
            let content = app.scene.as_ref().unwrap().content_viewport;
            let node = app.scene.as_ref().unwrap().page_scroll_containers[0].node;
            let original_mouse = CssPoint::new(500.0, 400.0);
            app.pointer = original_mouse;
            let send = |app: &mut DesktopWindow, phase, x, y| {
                app.handle_touch(winit::event::Touch {
                    device_id: DeviceId::dummy(),
                    phase,
                    location: winit::dpi::PhysicalPosition::new(
                        f64::from(content.x + x),
                        f64::from(content.y + y),
                    ),
                    force: None,
                    id: 123,
                })
            };
            send(&mut app, TouchPhase::Started, 40.0, 100.0);
            send(&mut app, TouchPhase::Moved, 42.0, 60.0);
            send(&mut app, TouchPhase::Moved, 60.0, 50.0);
            send(&mut app, TouchPhase::Ended, 60.0, 50.0);
            let offset = app
                .tab
                .page_layout
                .as_ref()
                .unwrap()
                .scroll_offsets
                .get(&node)
                .copied()
                .unwrap_or_default();
            assert_eq!(offset, CssPoint::new(0.0, expected), "{action}");
            assert_eq!(
                app.pointer, original_mouse,
                "touch keeps the physical mouse position"
            );
            // A canceled contact cannot resume on a later movement sample.
            send(&mut app, TouchPhase::Started, 40.0, 100.0);
            app.cancel_touches();
            send(&mut app, TouchPhase::Moved, 40.0, 50.0);
            send(&mut app, TouchPhase::Ended, 40.0, 50.0);
            assert_eq!(
                app.tab
                    .page_layout
                    .as_ref()
                    .unwrap()
                    .scroll_offsets
                    .get(&node)
                    .copied()
                    .unwrap_or_default(),
                offset
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Wayland for the native event-loop proxy; creates no window"]
    async fn desktop_page_selection_and_context_menu() {
        // winit allows one event loop per process: the scenarios share it.
        use winit::platform::wayland::EventLoopBuilderExtWayland;
        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true).with_wayland();
        let event_loop = builder.build().unwrap();
        static_page_text_selection_gestures_and_copy(&event_loop);
        the_context_menu_offers_page_actions_and_takes_keys_and_pointer(&event_loop);
        the_context_menu_repaints_only_itself(&event_loop);
        the_strip_repaints_only_itself(&event_loop);
        tabs_open_switch_close_and_reopen(&event_loop);
        background_tab_work_sleep_and_shared_images(&event_loop);
        the_strip_switches_closes_and_reorders_tabs(&event_loop);
        drag_live_tabs_between_windows(&event_loop).await;
        strip_release_keeps_its_target_and_only_repaints_chrome(&event_loop);
        links_open_in_new_tabs(&event_loop);
        occlusion_follows_the_window_across_tab_switches(&event_loop).await;
        file_picker_results_stay_with_their_document(&event_loop).await;
        pages_open_tabs_for_new_targets(&event_loop).await;
        pages_that_ask_keep_their_tab_or_the_browser_open(&event_loop).await;
        windows_open_and_the_browser_quits_with_all_of_them(&event_loop).await;
        popups_are_tabs_of_their_openers_group(&event_loop).await;
        media_offers_the_external_player_in_its_context_menu(&event_loop);
        // Last: it plays the rest of the process's audio silently.
        the_sound_indicator_mutes_its_tab_in_place(&event_loop).await;
    }

    fn media_offers_the_external_player_in_its_context_menu(event_loop: &EventLoop<AppEvent>) {
        // HTML #attr-media-controls: user agent features such as playing
        // the media elsewhere go in "the media element's context menu", and
        // "should not interfere with the page's normal rendering". Nothing
        // paints over the player, and the menu finds the video under the
        // poster copy its player layers over it.
        let mut app = static_page_app(
            event_loop,
            "<body style='margin:0'><div style='position:relative;width:320px;height:180px'>\
             <video src='clip.mp4' poster='poster.jpg' style='position:absolute;inset:0;\
             width:100%;height:100%'></video><img src='poster.jpg' style='position:absolute;\
             inset:0;width:100%;height:100%'></div><p style='margin:40px 0'>Text</p></body>",
        );
        recompose(&mut app);
        let scene = app.scene.as_ref().unwrap();
        assert!(
            !scene.primitives.iter().any(|command| matches!(command,
                DisplayCommand::GlyphRun { shaped, .. } if shaped.text.contains("mpv"))),
            "no button over the page"
        );
        let content = scene.content_viewport;
        click(
            &mut app,
            CssPoint::new(content.x + 160.0, content.y + 90.0),
            MouseButton::Right,
        );
        let menu = app.context_menu.as_ref().expect("a context menu");
        assert_eq!(menu.items[0].label, "Open in mpv");
        assert!(
            menu.items[1].separated && menu.items[1].label == "Reload",
            "the page's own items follow, apart"
        );
        assert_eq!(
            menu.media.as_ref().map(url::Url::as_str),
            Some("https://example.test/clip.mp4")
        );
        app.close_context_menu();
        let text = text_at(&app, "Text", 1);
        click(&mut app, text, MouseButton::Right);
        let menu = app.context_menu.as_ref().expect("a context menu");
        assert!(menu.media.is_none());
        assert!(menu.items.iter().all(|item| item.label != "Open in mpv"));
        app.close_context_menu();
    }

    async fn the_sound_indicator_mutes_its_tab_in_place(event_loop: &EventLoop<AppEvent>) {
        // A live page's player offers mpv in its context menu, as a static
        // page's does. A tab playing sound shows its indicator in the strip;
        // pressing it mutes the tab (HTML #effective-media-volume: the user
        // overrides its volume) without showing it, and again unmutes it.
        trust::media::audio::disable_device_output();
        const PAGE: &str = "<body style='margin:0'><video src='/clip.mp4' \
             style='display:block;width:320px;height:180px'></video>\
             <p style='height:200px'>Sound</p><script>\
             addEventListener('click', () => { const context = new AudioContext();\
             const tone = context.createOscillator(); tone.connect(context.destination);\
             tone.start(); }, {once: true}); setInterval(() => {}, 1000);</script>";
        static PAGES: [(&str, &str); 1] = [("/page", PAGE)];
        let (base, _log) = serve_pages(&PAGES).await;
        let browser = tabs::new_controller(
            &Handle::current(),
            &WindowProxy::for_test(event_loop.create_proxy()),
            tabs::TabId(950),
        );
        let mut app = DesktopWindow::for_test(
            browser,
            Handle::current(),
            event_loop.create_proxy(),
            RendererPreference::Cpu,
            None,
        );
        app.clipboard = None;
        app.metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(640, 480), ScaleFactor::new(1.0));
        app.set_focus(FocusTarget::Page);
        let playing = app.tab.id;
        app.navigate(format!("{base}/page"));
        wait_for_app(&mut app, "the live page", |app| {
            app.tab.browser.page_is_live()
                && app
                    .tab
                    .browser
                    .current_page()
                    .is_some_and(|page| page.rendered_page().is_some())
        })
        .await;
        app.ensure_page_layout(app.viewport_for(FocusTarget::Page));
        recompose(&mut app);
        let content = app.scene.as_ref().unwrap().content_viewport;
        // The page decides whether the menu shows (`contextmenu`); it does.
        click(
            &mut app,
            CssPoint::new(content.x + 160.0, content.y + 90.0),
            MouseButton::Right,
        );
        wait_for_app(&mut app, "the context menu", |app| {
            app.context_menu.is_some()
        })
        .await;
        let menu = app.context_menu.as_ref().unwrap();
        assert_eq!(menu.items[0].label, "Open in mpv");
        assert_eq!(
            menu.media.as_ref().map(url::Url::to_string),
            Some(format!("{base}/clip.mp4"))
        );
        app.close_context_menu();
        for pressed in [true, false] {
            app.dispatch(UserAction::PagePointerButton {
                actor: None,
                position: CssPoint::new(10.0, 300.0),
                pressed,
                button: 0,
                metadata: Default::default(),
            });
        }
        wait_for_app(&mut app, "the sound", |app| app.tab.browser.is_audible()).await;
        app.open_blank_tab();
        let shown = app.tab.id;
        let index = app.tabs.index_of(playing).unwrap();
        let geometry = app.strip_geometry();
        assert!(geometry.sound[index], "the indicator shows");
        let indicator = center(geometry.sound_button(index).unwrap());
        app.pointer_moved(None, indicator);
        assert_eq!(
            app.strip.hovered,
            Some(trust::render::TabStripPart::Sound(index))
        );
        let muted = |app: &DesktopWindow| match app.tabs.hidden(playing) {
            Some(tabs::Hidden::Awake(tab)) => tab.browser.is_audio_muted(),
            _ => panic!("the playing tab stays awake"),
        };
        click(&mut app, indicator, MouseButton::Left);
        assert!(muted(&app));
        assert_eq!(app.tab.id, shown, "muting does not show the tab");
        assert!(app.strip_tabs()[index].muted);
        assert!(
            app.strip_geometry().sound[index],
            "a muted tab keeps its indicator to unmute it"
        );
        click(&mut app, indicator, MouseButton::Left);
        assert!(!muted(&app));
        assert_eq!(app.tab.id, shown);
    }

    async fn popups_are_tabs_of_their_openers_group(event_loop: &EventLoop<AppEvent>) {
        // HTML #window-open-steps in a user agent with tabs: the popup is a
        // tab of its own in front, whose Documents run in its opener's page
        // engine, its next one from the network included
        // (`js::spawn_page_in`); it reaches its opener (#dom-opener), keeps
        // its target name, and its window.close() closes its tab
        // (#definitely-close-a-top-level-traversable), showing the opener's.
        const PAGE: &str = "<button id=go style='position:fixed;left:0;top:0;width:200px;\
             height:40px'>Go</button><script>\
             document.getElementById('go').onclick = () => window.open('/login', 'login', 'popup');\
             window.addEventListener('message', e => { document.title = 'got ' + e.data; });\
             setInterval(() => {}, 1000);</script>";
        const LOGIN: &str = "<title>Login</title><script>\
             opener.postMessage('token ' + window.name + ' ' + locationbar.visible, '*');\
             setTimeout(() => window.close(), 400);</script>";
        static PAGES: [(&str, &str); 2] = [("/page", PAGE), ("/login", LOGIN)];
        let (base, log) = serve_pages(&PAGES).await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(640.0, 480.0));
        browser.set_new_traversables_available(true);
        let mut app = DesktopWindow::for_test(
            browser,
            Handle::current(),
            event_loop.create_proxy(),
            RendererPreference::Cpu,
            None,
        );
        app.clipboard = None;
        app.metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(640, 480), ScaleFactor::new(1.0));
        app.set_focus(FocusTarget::Page);
        let source = app.tab.id;
        app.navigate(format!("{base}/page"));
        wait_for_app(&mut app, "the live page", |app| {
            app.tab.browser.page_is_live()
        })
        .await;
        for pressed in [true, false] {
            app.dispatch(UserAction::PagePointerButton {
                actor: None,
                position: CssPoint::new(10.0, 10.0),
                pressed,
                button: 0,
                metadata: Default::default(),
            });
        }
        wait_for_app(&mut app, "the popup's tab", |app| app.tabs.order.len() == 2).await;
        let popup = app.tab.id;
        assert_ne!(popup, source, "the popup is in front");
        wait_for_app(&mut app, "the popup's Document", |app| {
            app.tab.browser.title().as_deref() == Some("Login")
        })
        .await;
        assert_eq!(app.tab.browser.address(), format!("{base}/login"));
        assert!(
            app.tab.browser.in_shared_group(),
            "the popup shares its opener's group"
        );
        let referer = log
            .lock()
            .unwrap()
            .iter()
            .find(|(path, _)| path == "/login")
            .map(|(_, referer)| referer.clone());
        assert_eq!(referer, Some(Some(format!("{base}/page"))));
        wait_for_app(&mut app, "the opener's message", |app| {
            match app.tabs.hidden(source) {
                Some(tabs::Hidden::Awake(tab)) => {
                    tab.browser.title().as_deref() == Some("got token login false")
                }
                _ => false,
            }
        })
        .await;
        wait_for_app(&mut app, "the popup's window.close()", |app| {
            app.tabs.order.len() == 1
        })
        .await;
        assert_eq!(app.tab.id, source, "the opener's tab is shown again");
        assert!(
            app.tab.browser.page_is_live(),
            "the opener keeps its Document"
        );
    }

    async fn pages_that_ask_keep_their_tab_or_the_browser_open(event_loop: &EventLoop<AppEvent>) {
        // HTML #definitely-close-a-top-level-traversable and
        // #steps-to-fire-beforeunload: closing a tab, or quitting, first asks
        // a page that listens for beforeunload; one the user has used asks
        // the user, in front, and staying keeps it open. Leaving unloads it.
        const PAGE: &str = "<button id=b style='position:fixed;left:0;top:0;width:200px;\
             height:40px'>Edit</button><script>\
             addEventListener('beforeunload', e => e.preventDefault());\
             addEventListener('unload', () => navigator.sendBeacon('/unloaded'));\
             </script>";
        static PAGES: [(&str, &str); 2] = [("/page", PAGE), ("/unloaded", "")];
        let (base, log) = serve_pages(&PAGES).await;
        let browser = tabs::new_controller(
            &Handle::current(),
            &WindowProxy::for_test(event_loop.create_proxy()),
            tabs::TabId(900),
        );
        let mut app = DesktopWindow::for_test(
            browser,
            Handle::current(),
            event_loop.create_proxy(),
            RendererPreference::Cpu,
            None,
        );
        app.clipboard = None;
        app.metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(640, 480), ScaleFactor::new(1.0));
        app.set_focus(FocusTarget::Page);
        let asking = app.tab.id;
        app.navigate(format!("{base}/page"));
        wait_for_app(&mut app, "the live page", |app| {
            app.tab.browser.unload_needs_check()
        })
        .await;
        // The user uses the page: it has sticky activation.
        for pressed in [true, false] {
            app.dispatch(UserAction::PagePointerButton {
                actor: None,
                position: CssPoint::new(10.0, 10.0),
                pressed,
                button: 0,
                metadata: Default::default(),
            });
        }
        app.open_blank_tab();
        assert_ne!(app.tab.id, asking);
        let key = |key: Key| KeyInput {
            key,
            code: String::new(),
            location: 0,
            state: KeyState::Pressed,
            modifiers: Default::default(),
            repeat: false,
            composing: false,
        };

        // Closing the background tab brings it to the front with the question.
        app.close_tab(asking);
        wait_for_app(&mut app, "the question", |app| app.unload_prompt.is_some()).await;
        assert_eq!(app.tab.id, asking, "the page that asks is shown");
        assert!(app.unload_prompt_key(&key(Key::Escape)));
        wait_for_app(&mut app, "the answer", |app| app.leaving.is_empty()).await;
        assert_eq!(app.tabs.order.len(), 2, "staying keeps the tab");
        assert!(app.unload_prompt.is_none());

        // Quitting asks again; staying cancels it.
        app.request_quit(false);
        wait_for_app(&mut app, "the question", |app| app.unload_prompt.is_some()).await;
        let stay = center(app.unload_prompt.as_ref().unwrap().geometry.stay);
        click(&mut app, stay, MouseButton::Left);
        wait_for_app(&mut app, "the quit to end", |app| app.quitting.is_none()).await;
        assert!(!app.closed);

        // Closing it and leaving closes the tab, and the page unloads.
        app.close_tab(asking);
        wait_for_app(&mut app, "the question", |app| app.unload_prompt.is_some()).await;
        assert_eq!(
            app.unload_prompt.as_ref().unwrap().state.focused,
            UnloadPromptButton::Leave
        );
        app.unload_prompt_key(&key(Key::Enter));
        wait_for_app(&mut app, "the tab to close", |app| {
            app.tabs.order.len() == 1
        })
        .await;
        assert!(app.tabs.order.iter().all(|&id| id != asking));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !log
            .lock()
            .unwrap()
            .iter()
            .any(|(path, _)| path == "/unloaded")
        {
            assert!(Instant::now() < deadline, "the page never unloaded");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The last tab, without a page that asks, quits at once.
        app.close_tab(app.tab.id);
        assert!(app.closed);
    }

    async fn windows_open_and_the_browser_quits_with_all_of_them(event_loop: &EventLoop<AppEvent>) {
        // HTML #nav-traversal-ui: Ctrl+N creates a fresh top-level
        // traversable in a new window. Quitting asks every window's pages
        // (#definitely-close-a-top-level-traversable): a page that keeps
        // the user keeps every window, and otherwise all close together.
        const PAGE: &str = "<script>addEventListener('beforeunload', e => e.preventDefault());\
             setInterval(() => {}, 1000);</script>";
        static PAGES: [(&str, &str); 1] = [("/page", PAGE)];
        let (base, _log) = serve_pages(&PAGES).await;
        let window = |browser| {
            let mut window = DesktopWindow::for_test(
                browser,
                Handle::current(),
                event_loop.create_proxy(),
                RendererPreference::Cpu,
                None,
            );
            window.clipboard = None;
            window.metrics =
                ViewportMetrics::from_physical(PhysicalSize::new(640, 480), ScaleFactor::new(1.0));
            window
        };
        let mut asking = window(tabs::new_controller(
            &Handle::current(),
            &WindowProxy::for_test(event_loop.create_proxy()),
            tabs::TabId(970),
        ));
        asking.set_focus(FocusTarget::Page);
        asking.navigate(format!("{base}/page"));
        wait_for_app(&mut asking, "the live page", |window| {
            window.tab.browser.unload_needs_check()
        })
        .await;
        for pressed in [true, false] {
            asking.dispatch(UserAction::PagePointerButton {
                actor: None,
                position: CssPoint::new(10.0, 10.0),
                pressed,
                button: 0,
                metadata: Default::default(),
            });
        }
        let quiet = window(BrowserController::new(
            Handle::current(),
            || {},
            CssSize::new(640.0, 480.0),
        ));
        let mut app = DesktopApp::for_test(
            Handle::current(),
            event_loop.create_proxy(),
            vec![asking, quiet],
        );

        // Ctrl+N: a third window, with COMMAND open for an address as in a
        // new tab; its tab ids are its own.
        app.windows()[1].run_tab_shortcut(tabs::TabShortcut::NewWindow);
        app.serve();
        assert_eq!(app.windows().len(), 3);
        let tab_ids: HashSet<tabs::TabId> =
            app.windows().iter().map(|window| window.tab.id).collect();
        assert_eq!(tab_ids.len(), 3, "tab ids are unique across windows");
        assert_eq!(app.windows()[2].tab.focus, FocusTarget::Command);

        // Closing one window closes it alone.
        app.windows()[2].request_quit(false);
        app.serve();
        assert_eq!(app.windows().len(), 2);

        // Ctrl+Q asks every window; the page asks its user, and the other
        // window waits rather than closing.
        app.windows()[1].run_tab_shortcut(tabs::TabShortcut::Quit);
        app.serve();
        assert!(app.quitting());
        wait_for_app(&mut app.windows()[0], "the question", |window| {
            window.unload_prompt.is_some()
        })
        .await;
        app.serve();
        assert_eq!(app.windows().len(), 2, "no window closes while a page asks");
        assert!(app.windows().iter().all(DesktopWindow::quitting_browser));
        // Staying keeps every window open.
        let key = |key: Key| KeyInput {
            key,
            code: String::new(),
            location: 0,
            state: KeyState::Pressed,
            modifiers: Default::default(),
            repeat: false,
            composing: false,
        };
        assert!(app.windows()[0].unload_prompt_key(&key(Key::Escape)));
        wait_for_app(&mut app.windows()[0], "the answer", |window| {
            window.quitting.is_none()
        })
        .await;
        app.serve();
        assert!(!app.quitting());
        assert_eq!(app.windows().len(), 2);
        assert!(app.windows().iter().all(|window| window.quitting.is_none()));

        // Quitting again and leaving closes them all.
        app.windows()[0].run_tab_shortcut(tabs::TabShortcut::Quit);
        app.serve();
        wait_for_app(&mut app.windows()[0], "the question", |window| {
            window.unload_prompt.is_some()
        })
        .await;
        app.windows()[0].unload_prompt_key(&key(Key::Enter));
        wait_for_app(&mut app.windows()[0], "the answer", |window| {
            window.quit_allowed()
        })
        .await;
        app.serve();
        assert!(app.windows().is_empty(), "the browser quit");
    }

    /// Each request a test server answered: its path and Referer.
    type RequestLog = Arc<Mutex<Vec<(String, Option<String>)>>>;

    /// Serve `pages` (path, HTML) over HTTP/1.1 on loopback, recording each
    /// request's path and `Referer`.
    async fn serve_pages(pages: &'static [(&'static str, &'static str)]) -> (String, RequestLog) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let log: RequestLog = Arc::default();
        let record = log.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let record = record.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut bytes = [0; 4096];
                    while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                        match stream.read(&mut bytes).await {
                            Ok(0) | Err(_) => return,
                            Ok(count) => request.extend_from_slice(&bytes[..count]),
                        }
                    }
                    let head = String::from_utf8_lossy(&request).into_owned();
                    let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                    let referer = head.lines().find_map(|line| {
                        line.split_once(':')
                            .filter(|(name, _)| name.eq_ignore_ascii_case("referer"))
                            .map(|(_, value)| value.trim().to_string())
                    });
                    record.lock().unwrap().push((path.clone(), referer));
                    let body = pages
                        .iter()
                        .find(|(page, _)| *page == path)
                        .map_or("", |(_, body)| body);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
                         Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        (base, log)
    }

    /// Process `app`'s browser events, every tab's, until `done` holds.
    async fn wait_for_app(
        app: &mut DesktopWindow,
        what: &str,
        done: impl Fn(&DesktopWindow) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done(app) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
            app.process_browser_events();
            // No event loop runs to deliver the tabs' wakes.
            for id in app.tabs.order.clone() {
                app.tabs.wake(id);
            }
            app.service_background_tabs();
        }
    }

    async fn pages_open_tabs_for_new_targets(event_loop: &EventLoop<AppEvent>) {
        // HTML #the-rules-for-choosing-a-navigable in a user agent that
        // creates new top-level traversables: an activated `_blank`
        // hyperlink opens a tab in front, after the page's own, navigated
        // from the page's Document; the page's tab keeps its Document.
        const PAGE: &str = "<a id=go href='/next' target=_blank style='position:fixed;\
             left:0;top:0;width:200px;height:40px;display:block'>Go</a>\
             <script>setInterval(() => {}, 1000);</script>";
        static PAGES: [(&str, &str); 2] = [("/page", PAGE), ("/next", "<title>Next</title>")];
        let (base, log) = serve_pages(&PAGES).await;
        let mut browser =
            BrowserController::new(Handle::current(), || {}, CssSize::new(640.0, 480.0));
        browser.set_new_traversables_available(true);
        let mut app = DesktopWindow::for_test(
            browser,
            Handle::current(),
            event_loop.create_proxy(),
            RendererPreference::Cpu,
            None,
        );
        app.clipboard = None;
        app.metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(640, 480), ScaleFactor::new(1.0));
        app.set_focus(FocusTarget::Page);
        let source = app.tab.id;
        app.navigate(format!("{base}/page"));
        wait_for_app(&mut app, "the live page", |app| {
            app.tab.browser.page_is_live()
        })
        .await;
        for pressed in [true, false] {
            app.dispatch(UserAction::PagePointerButton {
                actor: None,
                position: CssPoint::new(10.0, 10.0),
                pressed,
                button: 0,
                metadata: Default::default(),
            });
        }
        wait_for_app(&mut app, "the new tab", |app| app.tabs.order.len() == 2).await;
        assert_ne!(app.tab.id, source, "the new tab is in front");
        assert_eq!(app.tabs.order, [source, app.tab.id]);
        wait_for_app(&mut app, "the target's title", |app| {
            app.tab.browser.title().as_deref() == Some("Next")
        })
        .await;
        assert_eq!(app.tab.browser.address(), format!("{base}/next"));
        let referer = log
            .lock()
            .unwrap()
            .iter()
            .find(|(path, _)| path == "/next")
            .map(|(_, referer)| referer.clone());
        assert_eq!(referer, Some(Some(format!("{base}/page"))));
        match app.tabs.hidden(source) {
            Some(tabs::Hidden::Awake(tab)) => {
                assert_eq!(tab.browser.address(), format!("{base}/page"));
                assert!(tab.browser.page_is_live(), "the opener keeps its Document");
            }
            _ => panic!("the source tab is awake in the background"),
        }
    }

    /// The window's chrome over a page-less tab, composed as `draw` would.
    fn recompose_chrome(app: &mut DesktopWindow) {
        let mut scene = desktop_chrome(
            app.metrics,
            &app.tab.browser.snapshot(),
            &ChromeModel {
                tab_strip_height: app.strip_height(),
                ..ChromeModel::default()
            },
        );
        if let Some(page) = &app.tab.page_layout {
            scene.append_page(&page.layout.paint, CssPoint::default());
        }
        app.paint_tab_strip(&mut scene);
        app.paint_page_context_menu(&mut scene);
        app.scene = Some(scene);
    }

    fn center(rect: CssRect) -> CssPoint {
        CssPoint::new(rect.x + rect.width / 2.0, rect.y + rect.height / 2.0)
    }

    fn click(app: &mut DesktopWindow, at: CssPoint, button: MouseButton) {
        app.pointer = at;
        app.handle_pointer_button(ElementState::Pressed, button);
        app.handle_pointer_button(ElementState::Released, button);
    }

    fn tabs_open_switch_close_and_reopen(event_loop: &EventLoop<AppEvent>) {
        let mut app = static_page_app(event_loop, "<p>First tab</p>");
        let first = app.tab.id;
        assert_eq!(app.tabs.order, vec![first]);
        // Ctrl+T: a blank tab at the end of the strip, shown, with COMMAND
        // open for its address.
        app.run_tab_shortcut(tabs::TabShortcut::New);
        let second = app.tab.id;
        assert_ne!(second, first);
        assert_eq!(app.tabs.order, vec![first, second]);
        assert_eq!(app.tab.focus, FocusTarget::Command);
        // The first tab waits in the background without its presentation.
        assert!(matches!(
            app.tabs.hidden(first),
            Some(tabs::Hidden::Awake(tab)) if tab.page_layout.is_none()
        ));
        // Ctrl+Tab and Ctrl+Shift+Tab wrap around the strip.
        app.run_tab_shortcut(tabs::TabShortcut::Next);
        assert_eq!(app.tab.id, first);
        assert_eq!(app.tab.focus, FocusTarget::Page, "each tab keeps its focus");
        app.run_tab_shortcut(tabs::TabShortcut::Previous);
        assert_eq!(app.tab.id, second);
        app.run_tab_shortcut(tabs::TabShortcut::Select(0));
        assert_eq!(app.tab.id, first);
        app.run_tab_shortcut(tabs::TabShortcut::Last);
        assert_eq!(app.tab.id, second);
        // Ctrl+W shows the closed tab's neighbor; Ctrl+Shift+T reopens it
        // where it was.
        app.run_tab_shortcut(tabs::TabShortcut::Close);
        assert_eq!(app.tabs.order, vec![first]);
        assert_eq!(app.tab.id, first);
        app.run_tab_shortcut(tabs::TabShortcut::Reopen);
        assert_eq!(app.tabs.order.len(), 2);
        assert_eq!(app.tabs.order[1], app.tab.id);
        // Closing the last tab ends the browser.
        app.close_tab(app.tab.id);
        assert!(!app.closed);
        app.close_tab(app.tab.id);
        assert!(app.closed);
    }

    fn background_tab_work_sleep_and_shared_images(event_loop: &EventLoop<AppEvent>) {
        let mut app = static_page_app(event_loop, "<p>Tab</p>");
        let first = app.tab.id;
        // A BrowserWake delivered before a switch belongs to the old tab.
        app.tab.browser_events_pending = true;
        app.open_blank_tab();
        assert!(app.tabs.wake_pending(first));
        assert!(app.sleep_check_scheduled.is_some());

        // The event loop retains one earliest check; a later request must
        // not postpone it and an earlier one replaces it.
        let sooner = Instant::now() + Duration::from_secs(20);
        app.schedule_sleep_check(sooner);
        app.schedule_sleep_check(sooner + Duration::from_secs(20));
        assert_eq!(app.sleep_check_scheduled, Some(sooner));
        app.service_sleep_check();
        assert_eq!(app.sleep_check_scheduled, Some(sooner));

        // An early check after 15 minutes must keep the tab awake and
        // retain the original 30-minute deadline, measured from hiding it.
        let hidden_at = Instant::now() - Duration::from_secs(15 * 60);
        app.tabs.awake_mut(first).unwrap().last_shown = hidden_at;
        app.sleep_check_scheduled = Some(Instant::now());
        app.service_sleep_check();
        assert!(app.tabs.awake_mut(first).is_some());
        assert_eq!(
            app.sleep_check_scheduled,
            Some(hidden_at + Duration::from_secs(30 * 60))
        );

        let second = app.tab.id;
        app.open_blank_tab();
        let shared = ImageHandle::for_source("https://example.test/shared.png");
        let exclusive = ImageHandle::for_source("https://example.test/only-first.png");
        let image = ImageResource {
            svg_source: None,
            width: 1,
            height: 1,
            rgba: Arc::from([255, 0, 0, 255]),
            has_alpha: false,
        };
        app.image_store.insert(shared, image.clone());
        app.image_store.insert(exclusive, image);
        let first_tab = app.tabs.awake_mut(first).unwrap();
        first_tab.image_loads.completed.extend([shared, exclusive]);
        first_tab.last_shown = Instant::now() - tabs::SLEEP_AFTER - Duration::from_secs(1);
        let generation = first_tab.browser.document_generation();
        app.tabs
            .awake_mut(second)
            .unwrap()
            .image_loads
            .completed
            .insert(shared);

        // A dialog keeps the document that opened it in memory, even when
        // a sleep check finds the tab old enough to discard.
        app.file_dialog = Some(FileDialogOwner {
            tab: first,
            generation,
        });
        app.sleep_check_scheduled = Some(Instant::now());
        app.service_sleep_check();
        assert!(matches!(
            app.tabs.hidden(first),
            Some(tabs::Hidden::Awake(_))
        ));
        assert!(app.image_store.contains(exclusive));
        assert!(app.sleep_check_scheduled.is_some());

        app.file_dialog = None;
        app.sleep_check_scheduled = Some(Instant::now());
        app.service_sleep_check();
        assert!(matches!(
            app.tabs.hidden(first),
            Some(tabs::Hidden::Asleep(_))
        ));
        assert!(matches!(
            app.tabs.hidden(second),
            Some(tabs::Hidden::Awake(_))
        ));
        assert!(
            app.image_store.contains(shared),
            "the other tab still uses it"
        );
        assert!(!app.image_store.contains(exclusive));

        // Opening directly into the background also arms a sleep check.
        let mut app = static_page_app(event_loop, "<p>Tab</p>");
        assert!(app.sleep_check_scheduled.is_none());
        app.open_link_in_new_tab(
            Link::Http(url::Url::parse("https://example.test/background").unwrap()),
            false,
        );
        assert!(app.sleep_check_scheduled.is_some());
        assert!(app.background_loading_since.is_some());
        let background = app.tabs.order[1];
        app.finish_close_tab(background);
        assert!(app.background_loading_since.is_none());
    }

    fn strip_release_keeps_its_target_and_only_repaints_chrome(event_loop: &EventLoop<AppEvent>) {
        let mut app = static_page_app(event_loop, "<p>Tab</p>");
        app.open_blank_tab();
        let active_index = app.tabs.index_of(app.tab.id).unwrap();
        let tab = app.strip_geometry().tabs[active_index];
        app.pointer = center(tab);
        app.redraw_pending = false;
        app.strip_redraw_pending = false;
        assert!(app.chrome_pointer_button(ElementState::Pressed, MouseButton::Left));
        assert!(app.chrome_pointer_button(ElementState::Released, MouseButton::Left));
        assert!(app.strip_redraw_pending);
        assert!(
            !app.redraw_pending,
            "release of an unchanged tab does not repaint its page"
        );

        // While a close button is held, a background change can put a
        // different tab in its slot. The release must not close that tab.
        let close = app.strip_geometry().close_button(0).unwrap();
        app.pointer = center(close);
        assert!(app.chrome_pointer_button(ElementState::Pressed, MouseButton::Left));
        app.tabs.order.swap(0, 1);
        assert!(app.chrome_pointer_button(ElementState::Released, MouseButton::Left));
        assert_eq!(app.tabs.order.len(), 2);
    }

    async fn occlusion_follows_the_window_across_tab_switches(event_loop: &EventLoop<AppEvent>) {
        // HTML #page-visibility: window occlusion and background selection
        // both make a document hidden. Record each transition so that an
        // incorrectly exposed tab cannot hide again before the assertion.
        const PAGE: &str = r#"<title>starting</title><script>
            let states = [];
            function record() {
                states.push(document.visibilityState);
                document.title = states.join(',');
            }
            document.addEventListener('visibilitychange', record);
            record(); setInterval(() => {}, 1000);
            </script>"#;
        static PAGES: [(&str, &str); 1] = [("/visibility", PAGE)];
        let (base, _log) = serve_pages(&PAGES).await;
        let mut app = static_page_app(event_loop, "<p>Before</p>");
        app.navigate(format!("{base}/visibility"));
        wait_for_app(&mut app, "the visible first page", |app| {
            app.tab.browser.title().as_deref() == Some("visible")
        })
        .await;
        let first = app.tab.id;
        app.set_window_occluded(true);
        wait_for_app(&mut app, "the occluded first page", |app| {
            app.tab.browser.title().as_deref() == Some("visible,hidden")
        })
        .await;

        app.open_blank_tab();
        app.navigate(format!("{base}/visibility"));
        wait_for_app(&mut app, "the second page, opened occluded", |app| {
            app.tab.browser.title().as_deref() == Some("hidden")
        })
        .await;
        let second = app.tab.id;
        app.set_window_occluded(false);
        wait_for_app(&mut app, "the restored second page", |app| {
            app.tab.browser.title().as_deref() == Some("hidden,visible")
        })
        .await;
        app.activate_tab(first);
        wait_for_app(&mut app, "the restored first page", |app| {
            app.tab.browser.title().as_deref() == Some("visible,hidden,visible")
        })
        .await;
        wait_for_app(&mut app, "the background second page", |app| {
            matches!(app.tabs.hidden(second), Some(tabs::Hidden::Awake(tab))
                if tab.browser.title().as_deref() == Some("hidden,visible,hidden"))
        })
        .await;

        app.set_window_occluded(true);
        wait_for_app(&mut app, "the first page hidden again", |app| {
            app.tab.browser.title().as_deref() == Some("visible,hidden,visible,hidden")
        })
        .await;
        app.activate_tab(second);
        app.set_window_occluded(false);
        wait_for_app(
            &mut app,
            "the second page shown only after restoration",
            |app| app.tab.browser.title().as_deref() == Some("hidden,visible,hidden,visible"),
        )
        .await;
    }

    async fn file_picker_results_stay_with_their_document(event_loop: &EventLoop<AppEvent>) {
        // HTML #show-the-picker,-if-applicable queues the selection/cancel
        // for the originating element. Both actors here issue request 1 and
        // have equal per-controller document generations.
        const PAGE: &str = r#"<title>waiting</title><form><input id=up type=file></form>
            <script>const up = document.getElementById('up');
            up.addEventListener('cancel', () => document.title = 'cancelled');
            up.addEventListener('change', () => document.title = 'selected');
            setInterval(() => {}, 1000);</script>"#;
        static PAGES: [(&str, &str); 1] = [("/file", PAGE)];
        let (base, _log) = serve_pages(&PAGES).await;
        let mut app = static_page_app(event_loop, "<p>Before</p>");
        app.tab.browser.set_file_picker_available(true);
        app.navigate(format!("{base}/file"));
        wait_for_app(&mut app, "the first file page", |app| {
            app.tab.browser.page_is_live()
                && app
                    .tab
                    .browser
                    .current_page()
                    .and_then(|page| page.rendered_page())
                    .is_some_and(|rendered| !rendered.controls.is_empty())
        })
        .await;

        async fn pick_without_native_dialog(app: &mut DesktopWindow) -> u64 {
            let rendered = app
                .tab
                .browser
                .current_page()
                .unwrap()
                .rendered_page()
                .unwrap();
            let node = *rendered
                .controls
                .iter()
                .find_map(|(node, &(form, field))| {
                    matches!(rendered.forms[form].fields[field].kind, FieldKind::File(_))
                        .then_some(node)
                })
                .unwrap();
            app.tab
                .browser
                .handle_action(UserAction::Activate(Link::JsClick {
                    node,
                    href: String::new(),
                }));
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for file picker"
                );
                // Consume the prompt ourselves so the test opens no native dialog.
                app.tab.browser.process_async_events();
                if let Some(request) = app.tab.browser.take_file_picker() {
                    return request.request;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        let first = app.tab.id;
        let first_generation = app.tab.browser.document_generation();
        let first_request = pick_without_native_dialog(&mut app).await;
        app.file_dialog = Some(FileDialogOwner {
            tab: first,
            generation: first_generation,
        });
        app.open_blank_tab();
        app.navigate(format!("{base}/file"));
        wait_for_app(&mut app, "the second file page", |app| {
            app.tab.browser.page_is_live()
                && app
                    .tab
                    .browser
                    .current_page()
                    .and_then(|page| page.rendered_page())
                    .is_some_and(|rendered| !rendered.controls.is_empty())
        })
        .await;
        let second = app.tab.id;
        let second_generation = app.tab.browser.document_generation();
        let second_request = pick_without_native_dialog(&mut app).await;
        assert_eq!(first_generation, second_generation);
        assert_eq!(first_request, second_request);

        app.user_event(DesktopEvent::FilesPicked {
            request: first_request,
            files: None,
        });
        wait_for_app(&mut app, "the hidden page's cancel event", |app| {
            matches!(app.tabs.hidden(first), Some(tabs::Hidden::Awake(tab))
                if tab.browser.title().as_deref() == Some("cancelled"))
        })
        .await;
        assert_eq!(app.tab.id, second);
        assert_eq!(app.tab.browser.title().as_deref(), Some("waiting"));

        // The shown tab navigates while its old dialog is still open. A
        // later document can reuse request 1, but cannot receive that old
        // dialog's answer either.
        app.file_dialog = Some(FileDialogOwner {
            tab: second,
            generation: second_generation,
        });
        app.navigate(format!("{base}/file"));
        wait_for_app(&mut app, "the replacement file page", |app| {
            app.tab.browser.document_generation() != second_generation
                && app.tab.browser.page_is_live()
                && app
                    .tab
                    .browser
                    .current_page()
                    .and_then(|page| page.rendered_page())
                    .is_some_and(|rendered| !rendered.controls.is_empty())
        })
        .await;
        let replacement_generation = app.tab.browser.document_generation();
        let replacement_request = pick_without_native_dialog(&mut app).await;
        assert_eq!(replacement_request, second_request);
        app.user_event(DesktopEvent::FilesPicked {
            request: second_request,
            files: None,
        });

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("picked.txt");
        std::fs::write(&path, b"file").unwrap();
        app.file_dialog = Some(FileDialogOwner {
            tab: second,
            generation: replacement_generation,
        });
        app.user_event(DesktopEvent::FilesPicked {
            request: replacement_request,
            files: Some(vec![path]),
        });
        wait_for_app(&mut app, "the shown page's change event", |app| {
            app.tab.browser.title().as_deref() == Some("selected")
        })
        .await;
    }

    async fn drag_live_tabs_between_windows(event_loop: &EventLoop<AppEvent>) {
        // HTML #top-level-traversable-set and #page-visibility. A transfer
        // between visible surfaces leaves the same live document visible.
        const PAGE: &str = r#"<title>live</title><script>
            addEventListener('beforeunload', e => e.preventDefault());
            document.addEventListener('visibilitychange', () => document.title = 'hidden');
            setInterval(() => {}, 1000);
            </script>"#;
        static PAGES: [(&str, &str); 1] = [("/move", PAGE)];
        let (base, requests) = serve_pages(&PAGES).await;
        let mut source = static_page_app(event_loop, "<p>Source</p>");
        let first = source.tab.id;
        source.open_blank_tab();
        source.set_focus(FocusTarget::Page);
        source.navigate(format!("{base}/move"));
        wait_for_app(&mut source, "live movable tab", |w| {
            w.tab.browser.page_is_live()
                && w.tab.browser.unload_needs_check()
                && w.tab.browser.title().as_deref() == Some("live")
        })
        .await;
        source.tab.command.set_text("unfinished draft");
        source.tab.browser.set_audio_muted(true);
        let handle = ImageHandle::for_source("https://example.test/move.png");
        source.image_store.insert(
            handle,
            ImageResource {
                width: 1,
                height: 1,
                rgba: Arc::from([0, 0, 255, 255]),
                has_alpha: false,
                svg_source: None,
            },
        );
        source.tab.image_loads.completed.insert(handle);
        let moving = source.tab.id;
        let controller = std::ptr::from_ref(&source.tab.browser);
        let other = static_page_app(event_loop, "<p>Target</p>");
        let second = other.tab.id;
        let mut app = DesktopApp::for_test(
            Handle::current(),
            event_loop.create_proxy(),
            vec![source, other],
        );

        let start = CssPoint::new(12.0, 12.0);
        app.drag_for_test(0, Some((1, start)), true);
        assert_eq!(app.windows()[0].tabs.order, [first, moving]);
        assert_eq!(app.windows()[1].tabs.order, [second]);
        // A modal target cannot be displaced. Returning to the original
        // strip is a reorder, including the old slot in the hit test.
        app.windows()[1].file_dialog = Some(FileDialogOwner {
            tab: second,
            generation: 1,
        });
        app.drag_for_test(0, Some((1, start)), false);
        assert_eq!(app.windows().len(), 2);
        assert_eq!(app.windows()[1].tab.id, second);
        app.windows()[1].file_dialog = None;
        app.drag_for_test(0, Some((0, start)), false);
        assert_eq!(app.windows()[0].tabs.order, [moving, first]);

        app.drag_for_test(0, None, false);
        assert_eq!(app.windows().len(), 3);
        assert_eq!(app.windows()[0].tabs.order, [first]);
        assert_eq!(app.windows()[0].tab.id, first);
        assert!(!app.windows()[0].image_store.contains(handle));
        assert!(app.windows()[2].image_store.contains(handle));
        app.windows()[0].reopen_closed_tab();
        assert_eq!(
            app.windows()[0].tabs.order,
            [first],
            "a move is not a close"
        );
        assert_eq!(app.windows()[2].tabs.order, [moving]);
        app.drag_for_test(2, None, false);
        assert_eq!(app.windows().len(), 3, "already in its own window");

        // The sole tab of the new window joins an existing strip. Its
        // controller and queued wakes follow it after the shell goes away.
        app.drag_for_test(2, Some((1, start)), false);
        assert_eq!(app.windows().len(), 2);
        assert_eq!(app.windows()[1].tabs.order, [moving, second]);
        app.windows()[1].tab.browser_events_pending = false;
        app.deliver_tab_wake_for_test(moving);
        assert!(app.windows()[1].tab.browser_events_pending);
        assert_eq!(
            app.windows()[1].tab.browser.snapshot().viewport,
            app.windows()[1].browser_viewport()
        );

        // Move directly from one populated window to another, this time
        // appending after the last tab.
        app.drag_for_test(1, Some((0, CssPoint::new(400.0, 12.0))), false);
        assert_eq!(app.windows()[1].tabs.order, [second]);
        assert_eq!(app.windows()[1].tab.id, second);
        let window = &mut app.windows()[0];
        assert_eq!(window.tabs.order, [first, moving]);
        assert_eq!(window.tab.id, moving);
        assert_eq!(controller, std::ptr::from_ref(&window.tab.browser));
        assert!(window.tab.browser.is_audio_muted());
        assert!(window.image_store.contains(handle));
        assert_eq!(window.tab.command.text(), "unfinished draft");
        assert!(window.tab.browser.page_is_live());
        window.process_browser_events();
        assert_eq!(window.tab.browser.title().as_deref(), Some("live"));
        assert_eq!(
            requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(path, _)| path == "/move")
                .count(),
            1
        );

        window.activate_tab(first);
        window.service_background_tabs();
        app.deliver_tab_wake_for_test(moving);
        assert!(app.windows()[0].tabs.wake_pending(moving));
    }

    fn the_strip_switches_closes_and_reorders_tabs(event_loop: &EventLoop<AppEvent>) {
        let mut app = static_page_app(event_loop, "<p>Strip</p>");
        app.open_blank_tab();
        app.open_blank_tab();
        let order = app.tabs.order.clone();
        recompose_chrome(&mut app);
        let geometry = app.strip_geometry();
        // A press shows a tab.
        click(&mut app, center(geometry.tabs[0]), MouseButton::Left);
        assert_eq!(app.tab.id, order[0]);
        // Dragged past its neighbor's middle, a tab takes its place.
        app.pointer = center(geometry.tabs[0]);
        app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        let mut at = app.pointer;
        for _ in 0..12 {
            at.x += geometry.tabs[0].width / 10.0;
            app.pointer_moved(None, at);
        }
        app.handle_pointer_button(ElementState::Released, MouseButton::Left);
        assert_eq!(app.tabs.order, vec![order[1], order[0], order[2]]);
        assert_eq!(app.tab.id, order[0], "a dragged tab stays shown");
        // The middle button closes a tab; the close button does too.
        let geometry = app.strip_geometry();
        click(&mut app, center(geometry.tabs[2]), MouseButton::Middle);
        assert_eq!(app.tabs.order, vec![order[1], order[0]]);
        let close = app.strip_geometry().close_button(0).unwrap();
        click(&mut app, center(close), MouseButton::Left);
        assert_eq!(app.tabs.order, vec![order[0]]);
        // The new-tab button opens a blank tab.
        let new_tab = center(app.strip_geometry().new_tab);
        click(&mut app, new_tab, MouseButton::Left);
        assert_eq!(app.tabs.order.len(), 2);
        assert_eq!(app.tab.focus, FocusTarget::Command);
        // A press on the window buttons acts only on its release over them.
        app.pointer = center(app.strip_geometry().close);
        app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        app.pointer = center(app.strip_geometry().new_tab);
        app.handle_pointer_button(ElementState::Released, MouseButton::Left);
        assert!(!app.closed);
        let close_window = center(app.strip_geometry().close);
        click(&mut app, close_window, MouseButton::Left);
        assert!(app.closed, "the window's close button ends the browser");
        // `TRUST_DESKTOP_TABS_PREVIEW=DIR` writes the composed frame.
        if let Some(dir) = std::env::var_os("TRUST_DESKTOP_TABS_PREVIEW") {
            app.tabs.order.insert(0, order[1]);
            recompose_chrome(&mut app);
            let frame = trust::render::vello_cpu::VelloCpuRenderer::new()
                .render_rgba(app.scene.as_ref().unwrap())
                .unwrap();
            trust::render::headless::write_png(
                &frame,
                std::path::Path::new(&dir).join("desktop-tabs.png"),
            )
            .unwrap();
        }
    }

    fn links_open_in_new_tabs(event_loop: &EventLoop<AppEvent>) {
        let mut app = static_page_app(
            event_loop,
            "<body style='margin:8px;font:16px/20px monospace'>\
             <p><a href='https://example.test/next'>Next page</a></p></body>",
        );
        let first = app.tab.id;
        let link = text_at(&app, "Next page", 2);
        // The context menu on a link offers to open or copy it.
        click(&mut app, link, MouseButton::Right);
        let menu = app.context_menu.as_ref().expect("a context menu");
        assert_eq!(menu.items[0].label, "Open in New Tab");
        assert_eq!(menu.items[1].label, "Copy Link");
        assert_eq!(
            menu.link.as_ref().map(|(_, address)| address.as_str()),
            Some("https://example.test/next")
        );
        app.activate_context_menu_item(0);
        assert_eq!(app.tabs.order.len(), 2);
        assert_eq!(app.tab.id, first, "a link opens in a background tab");
        let opened = app.tabs.order[1];
        let address = match app.tabs.hidden(opened) {
            Some(tabs::Hidden::Awake(tab)) => tab.browser.address(),
            _ => panic!("the new tab is awake"),
        };
        assert_eq!(address, "https://example.test/next");
        // Ctrl+click and the middle button open further tabs after it, in
        // the order they were opened.
        recompose(&mut app);
        app.modifiers = ModifiersState::CONTROL;
        click(&mut app, link, MouseButton::Left);
        app.modifiers = ModifiersState::empty();
        assert_eq!(app.tab.id, first);
        assert_eq!(app.tabs.order.len(), 3);
        click(&mut app, link, MouseButton::Middle);
        assert_eq!(app.tabs.order.len(), 4);
        assert_eq!(app.tabs.order[0], first);
        assert_eq!(app.tabs.order[1], opened);
        // Ctrl+Shift+click opens the link in front.
        app.modifiers = ModifiersState::CONTROL | ModifiersState::SHIFT;
        click(&mut app, link, MouseButton::Left);
        app.modifiers = ModifiersState::empty();
        assert_eq!(app.tabs.order.len(), 5);
        assert_ne!(app.tab.id, first);
        assert_eq!(
            app.tabs.order[4], app.tab.id,
            "after the tabs opened before it"
        );
    }

    fn static_page_text_selection_gestures_and_copy(event_loop: &EventLoop<AppEvent>) {
        // Selection API §2 user interactions on a page without a live
        // Document: drag, double/triple click, Shift+click, select-all; the
        // copied text follows the rendered lines.
        let mut app = static_page_app(
            event_loop,
            "<body style='margin:8px;font:16px/20px monospace'><p id=p>Hello brave world</p>\
             <p>Second paragraph</p><p style='user-select:none'>Not this</p></body>",
        );
        let press = |app: &mut DesktopWindow, at: CssPoint| {
            app.pointer = at;
            app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        };
        let release = |app: &mut DesktopWindow| {
            app.handle_pointer_button(ElementState::Released, MouseButton::Left);
            recompose(app);
        };
        // Drag from "brave" to the middle of the next paragraph.
        let at = text_at(&app, "Hello brave world", 6);
        press(&mut app, at);
        assert!(!app.tab.text_selection.selects(), "a press only collapses");
        app.pointer = text_at(&app, "Second paragraph", 6);
        assert!(app.extend_selection_gesture().is_some());
        release(&mut app);
        assert_eq!(
            app.selected_page_text().as_deref(),
            Some("brave world\n\nSecond")
        );
        // A double click selects the word, a triple click the paragraph.
        let world = text_at(&app, "Hello brave world", 13);
        press(&mut app, world);
        release(&mut app);
        press(&mut app, world);
        assert_eq!(app.selected_page_text().as_deref(), Some("world"));
        release(&mut app);
        press(&mut app, world);
        assert_eq!(
            app.selected_page_text().as_deref(),
            Some("Hello brave world")
        );
        release(&mut app);
        // Shift+click moves the focus from the same anchor.
        app.tab.text_selection.clicks = None;
        app.modifiers = ModifiersState::SHIFT;
        let at = text_at(&app, "Second paragraph", 6);
        press(&mut app, at);
        app.modifiers = ModifiersState::empty();
        release(&mut app);
        assert_eq!(
            app.selected_page_text().as_deref(),
            Some("Hello brave world\n\nSecond")
        );
        // A press in user-select:none text leaves the selection alone.
        app.tab.text_selection.clicks = None;
        let at = text_at(&app, "Not this", 2);
        press(&mut app, at);
        release(&mut app);
        assert_eq!(
            app.selected_page_text().as_deref(),
            Some("Hello brave world\n\nSecond")
        );
        // Select-all takes every selectable run, and the menu offers Copy.
        assert!(app.select_all_page_text());
        recompose(&mut app);
        assert_eq!(
            app.selected_page_text().as_deref(),
            Some("Hello brave world\n\nSecond paragraph")
        );
        app.open_context_menu(CssPoint::new(100.0, 100.0), false);
        let menu = app.context_menu.as_ref().unwrap();
        assert_eq!(menu.actions.first(), Some(&context_menu::MenuAction::Copy));
    }

    fn the_context_menu_offers_page_actions_and_takes_keys_and_pointer(
        event_loop: &EventLoop<AppEvent>,
    ) {
        let mut app = static_page_app(event_loop, "<p>Just a page</p>");
        // The browser's current page gives the bookmark item its address.
        app.tab
            .browser
            .open_internal_gemtext("gemini://example.test/page", b"# Page".to_vec());
        app.pointer = CssPoint::new(120.0, 150.0);
        // Without a live page, the secondary click shows the menu at once.
        app.handle_pointer_button(ElementState::Pressed, MouseButton::Right);
        app.handle_pointer_button(ElementState::Released, MouseButton::Right);
        let labels = |app: &DesktopWindow| {
            app.context_menu
                .as_ref()
                .unwrap()
                .items
                .iter()
                .map(|item| (item.label.clone(), item.enabled))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            labels(&app),
            vec![
                ("Reload".into(), true),
                ("Open COMMAND".into(), true),
                ("Kill Page".into(), false),
                ("Add Bookmark".into(), true),
            ]
        );
        // COMMAND's own key, as everywhere else in the desktop.
        assert_eq!(
            app.context_menu.as_ref().unwrap().items[1].shortcut,
            Some("Tab")
        );
        // The bookmark store's answer turns the item into a removal.
        let address = app.page_bookmark_address().unwrap();
        app.page_bookmark_answer(address, vec![4]);
        assert_eq!(labels(&app)[3], ("Remove Bookmark".into(), true));
        let key = |name: Key| KeyInput {
            key: name,
            code: String::new(),
            location: 0,
            state: KeyState::Pressed,
            modifiers: Default::default(),
            repeat: false,
            composing: false,
        };
        assert!(app.context_menu_key(&key(Key::ArrowDown)));
        assert_eq!(app.context_menu.as_ref().unwrap().highlighted, Some(0));
        app.context_menu_key(&key(Key::ArrowDown));
        app.context_menu_key(&key(Key::ArrowDown));
        assert_eq!(
            app.context_menu.as_ref().unwrap().highlighted,
            Some(3),
            "the disabled Kill Page is skipped"
        );
        app.context_menu_key(&key(Key::Home));
        app.context_menu_key(&key(Key::ArrowUp));
        assert_eq!(app.context_menu.as_ref().unwrap().highlighted, Some(3));
        app.context_menu_key(&key(Key::Escape));
        assert!(app.context_menu.is_none());
        // Pointer: a press outside closes it and is consumed with its
        // release; an item's press and release activate it.
        app.open_context_menu(CssPoint::new(120.0, 150.0), false);
        app.pointer = CssPoint::new(600.0, 450.0);
        assert!(app.context_menu_pointer_button(ElementState::Pressed, MouseButton::Left));
        assert!(app.context_menu.is_none());
        assert!(app.context_menu_pointer_button(ElementState::Released, MouseButton::Left));
        assert!(!app.context_menu_pointer_button(ElementState::Released, MouseButton::Left));
        app.open_context_menu(CssPoint::new(120.0, 150.0), false);
        let row = app.context_menu.as_ref().unwrap().geometry.rows[1];
        app.pointer = CssPoint::new(row.x + 20.0, row.y + 10.0);
        assert!(app.context_menu_pointer_moved());
        assert_eq!(app.context_menu.as_ref().unwrap().highlighted, Some(1));
        app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        app.handle_pointer_button(ElementState::Released, MouseButton::Left);
        assert!(app.context_menu.is_none());
        assert_eq!(app.tab.focus, FocusTarget::Command, "Open COMMAND");
        // Ctrl+L toggles COMMAND as Tab does: closing, then opening on the
        // page's address.
        app.toggle_command(true);
        assert_eq!(app.tab.focus, FocusTarget::Page);
        app.tab.command.set_text("draft");
        app.toggle_command(true);
        assert_eq!(app.tab.focus, FocusTarget::Command);
        assert_eq!(app.tab.command.text(), app.tab.browser.snapshot().address);
    }

    fn the_context_menu_repaints_only_itself(event_loop: &EventLoop<AppEvent>) {
        // Showing and highlighting the menu change only the scene's last
        // commands; the damage is the menu's rectangle, never the page.
        let mut app = static_page_app(event_loop, "<p>Just a page</p>");
        let before = app.scene.clone().unwrap();
        app.open_context_menu(CssPoint::new(200.0, 160.0), false);
        let start = app.overlay_start;
        let mut scene = app.scene.take().unwrap();
        scene.primitives.truncate(start);
        app.paint_page_context_menu(&mut scene);
        let menu = app.context_menu.as_ref().unwrap().geometry.damage();
        match scene_damage(&before, &scene) {
            SceneDamage::Partial(rect) => assert!(
                rect.x >= menu.x - 2.0
                    && rect.y >= menu.y - 2.0
                    && rect.x + rect.width <= menu.x + menu.width + 2.0
                    && rect.y + rect.height <= menu.y + menu.height + 2.0,
                "{rect:?} beyond {menu:?}"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(app.overlay_damage, Some(menu));
        let shown = scene.clone();
        app.context_menu.as_mut().unwrap().highlighted = Some(1);
        scene.primitives.truncate(start);
        app.paint_page_context_menu(&mut scene);
        assert!(matches!(
            scene_damage(&shown, &scene),
            SceneDamage::Partial(_)
        ));
    }

    fn the_strip_repaints_only_itself(event_loop: &EventLoop<AppEvent>) {
        // Hovering the strip's controls touches only the strip's commands;
        // the overlay painted after it keeps its place.
        let mut app = static_page_app(event_loop, "<p>Just a page</p>");
        app.open_blank_tab();
        recompose_chrome(&mut app);
        app.open_context_menu(CssPoint::new(200.0, 160.0), false);
        recompose_chrome(&mut app);
        let before = app.scene.clone().unwrap();
        let overlay_len = before.primitives.len() - app.overlay_start;
        let strip = app.strip_geometry();
        app.pointer = center(strip.minimize);
        app.redraw_pending = false;
        app.strip_redraw_pending = false;
        assert!(app.chrome_pointer_moved(app.pointer));
        assert!(app.strip_redraw_pending && !app.redraw_pending);
        let mut scene = app.scene.take().unwrap();
        let rect = app.repaint_strip_in(&mut scene);
        assert!(rect.height >= app.strip_height());
        match scene_damage(&before, &scene) {
            SceneDamage::Partial(damage) => assert!(
                damage.y >= rect.y && damage.y + damage.height <= rect.y + rect.height,
                "{damage:?} beyond the strip's damage {rect:?}"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(scene.primitives.len() - app.overlay_start, overlay_len);
        assert_eq!(
            &scene.primitives[app.overlay_start..],
            &before.primitives[before.primitives.len() - overlay_len..]
        );
    }

    #[test]
    fn accesskit_preserves_document_roles_and_native_states() {
        use trust::accessibility::{SemanticNode, TableLocation};
        let entry = SemanticNode {
            role: SemanticRole::ColumnHeader,
            name: "Balance".into(),
            description: Some("USD".into()),
            level: Some(2),
            expanded: Some(false),
            disabled: true,
            read_only: true,
            mixed: true,
            table: Some(Box::new(TableLocation::Cell {
                row: 2,
                column: 1,
                row_span: 2,
                column_span: 1,
                headers: vec![1011],
            })),
            ..Default::default()
        };
        let node = access_web_node(&entry, None);
        assert_eq!(node.role(), AccessRole::ColumnHeader);
        assert_eq!(node.label(), Some("Balance"));
        assert_eq!(node.description(), Some("USD"));
        assert!(node.is_read_only() && node.is_disabled());
        assert_eq!(node.is_expanded(), Some(false));
        assert_eq!(node.toggled(), Some(accesskit::Toggled::Mixed));
        assert_eq!(node.row_index(), Some(2));
        assert_eq!(node.column_index(), Some(1));
        assert_eq!(node.row_span(), Some(2));
        assert_eq!(node.details(), &[AccessNodeId(PAGE_ACCESS_BASE + 1011)]);
        assert_eq!(node.level(), Some(2));
        assert_eq!(
            access_role(SemanticRole::Navigation),
            AccessRole::Navigation
        );
        assert_eq!(
            access_role(SemanticRole::ProgressBar),
            AccessRole::ProgressIndicator
        );
        assert_eq!(access_role(SemanticRole::Meter), AccessRole::Meter);
    }

    #[test]
    fn the_context_menu_is_an_accessible_menu() {
        let items = vec![
            ContextMenuItem {
                label: "Reload".into(),
                shortcut: Some("Ctrl+R"),
                icon: ContextMenuIcon::Reload,
                enabled: true,
                separated: false,
                caution: false,
            },
            ContextMenuItem {
                label: "Kill Page".into(),
                shortcut: None,
                icon: ContextMenuIcon::Kill,
                enabled: false,
                separated: false,
                caution: true,
            },
        ];
        let geometry = ContextMenuGeometry::new(
            CssPoint::new(50.0, 50.0),
            CssRect::new(0.0, 40.0, 800.0, 560.0),
            &items,
        );
        let menu = context_menu::PageContextMenu {
            actions: vec![
                context_menu::MenuAction::Reload,
                context_menu::MenuAction::KillPage,
            ],
            items,
            geometry,
            highlighted: Some(0),
            pressed: None,
            title: "HTTPS  /  example.test".into(),
            link: None,
            media: None,
        };
        let update = build_accessibility_update(
            AccessibilityFrame {
                metrics: ViewportMetrics::from_physical(
                    PhysicalSize::new(800, 600),
                    ScaleFactor::new(1.0),
                ),
                page: None,
                focus: FocusTarget::Page,
                content_viewport: CssRect::new(0.0, 40.0, 800.0, 560.0),
                scroll: CssPoint::default(),
                keyboard_node: None,
                command_value: None,
                command_prompt: None,
                find_value: None,
                terminal_text: None,
                terminal_input: None,
                context_menu: Some(&menu),
                unload_prompt: None,
                tab_strip: None,
            },
            true,
        );
        assert_eq!(update.focus, AccessNodeId(ACCESS_CONTEXT_MENU_ITEMS));
        let node = |id: AccessNodeId| &update.nodes.iter().find(|(node, _)| *node == id).unwrap().1;
        assert_eq!(node(ACCESS_CONTEXT_MENU).role(), AccessRole::Menu);
        let reload = node(AccessNodeId(ACCESS_CONTEXT_MENU_ITEMS));
        assert_eq!(reload.role(), AccessRole::MenuItem);
        assert_eq!(reload.label(), Some("Reload"));
        assert!(node(AccessNodeId(ACCESS_CONTEXT_MENU_ITEMS + 1)).is_disabled());
        assert_eq!(
            context_menu::endpoint_title("https://example.test:8443/x"),
            "HTTPS  /  example.test:8443"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Wayland for the native event-loop proxy; creates no window"]
    async fn verification_input_can_take_pointer_focus() {
        // Pointer Events §4.1.3.2: the visible control's hit targets it.
        use winit::platform::wayland::EventLoopBuilderExtWayland;
        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true).with_wayland();
        let event_loop = builder.build().unwrap();
        let browser = BrowserController::new(Handle::current(), || {}, CssSize::new(558.0, 625.0));
        let mut app = DesktopWindow::for_test(
            browser,
            Handle::current(),
            event_loop.create_proxy(),
            RendererPreference::Cpu,
            None,
        );
        app.metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(558, 625), ScaleFactor::new(1.0));
        let response = trust::http::Response {
            internal: None,
            service_client: None,
            url: url::Url::parse("https://example.test/email-verification").unwrap(),
            status: 200,
            status_text: String::new(),
            content_type: "text/html".into(),
            headers: Vec::new(),
            body: br#"<!doctype html><style>
                html,body{margin:0;background:#222;color:white;font:16px sans-serif}
                form{width:340px;margin:65px auto}
                input{box-sizing:border-box;width:340px;height:52px;margin-top:80px;
                  border:1px solid #444;border-radius:26px;padding:0 20px;
                  background:#222;color:white}
                button{display:block;margin-top:24px;width:340px;height:52px}
                </style><form><h1>Check your inbox</h1>
                <input name=code placeholder=Code autocomplete=one-time-code>
                <button>Continue</button><input name=next></form>"#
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
            trust::layout2::Viewport::new(558.0, 625.0),
            1.0,
            None,
            &Default::default(),
        )
        .unwrap();
        let input = rendered
            .controls
            .iter()
            .find_map(|(node, &(form, field))| {
                (rendered.forms[form].fields[field].name == "code").then_some(*node)
            })
            .unwrap();
        let bounds = *rendered.layout.boxes.get(&input).unwrap();
        let (document, layout) = DesktopPageAdapter::from_rendered(response.url, rendered);
        let mut scene = desktop_chrome(
            app.metrics,
            &app.tab.browser.snapshot(),
            &ChromeModel::default(),
        );
        scene.append_page(&layout.paint, CssPoint::default());
        app.tab.page_layout = Some(PageLayoutCache {
            generation: 1,
            revision: 1,
            rendered_revision: 1,
            viewport: CssSize::new(558.0, 625.0),
            device_pixel_ratio: 1.0,
            frozen: false,
            document,
            layout,
            scroll_offsets: HashMap::new(),
        });
        app.scene = Some(scene);
        app.set_focus(FocusTarget::Page);
        app.pointer = CssPoint::new(
            bounds.left as f32 + bounds.width as f32 / 2.0,
            bounds.top as f32 + bounds.height as f32 / 2.0,
        );
        app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        app.handle_pointer_button(ElementState::Released, MouseButton::Left);
        assert!(matches!(app.tab.focus, FocusTarget::Form { .. }));
        // A script can clear this field and focus the next one while the
        // native editor still shows its old draft. Presenting actor focus
        // must never send that stale draft back to the document.
        let FocusTarget::Form { form, field } = app.tab.focus else {
            unreachable!()
        };
        app.tab
            .form_editor
            .as_mut()
            .unwrap()
            .set_text("stale draft");
        app.tab.page_layout.as_mut().unwrap().document.forms[form].fields[field]
            .value
            .clear();
        let next = app.tab.page_layout.as_ref().unwrap().document.forms[form]
            .fields
            .iter()
            .position(|control| control.name == "next")
            .unwrap();
        app.present_form_focus(form, next);
        assert_eq!(
            app.tab.page_layout.as_ref().unwrap().document.forms[form].fields[field].value,
            ""
        );
        assert_eq!(app.tab.focus, FocusTarget::Form { form, field: next });
    }

    #[test]
    fn graphical_form_hit_walks_from_border_or_label_to_control() {
        let controls = HashMap::from([(7usize, (2usize, 3usize))]);
        let parents = HashMap::from([(42usize, 7usize), (7usize, 1usize)]);
        assert_eq!(form_target_for_node(42, &controls, &parents), Some((2, 3)));
        assert_eq!(form_target_for_node(99, &controls, &parents), None);
    }

    #[test]
    fn css_cursor_parser_keeps_order_hotspots_and_mandatory_fallback() {
        let parsed =
            parse_css_cursor("url('first.cur') 2 3, url(data:image/png;base64,AAAA), pointer")
                .unwrap();
        assert_eq!(
            parsed.images,
            vec![
                CssCursorImage {
                    source: "first.cur".into(),
                    hotspot: Some((2, 3)),
                },
                CssCursorImage {
                    source: "data:image/png;base64,AAAA".into(),
                    hotspot: None,
                },
            ]
        );
        assert_eq!(
            parsed.fallback,
            CssCursorFallback::Icon(CursorIcon::Pointer)
        );
        assert!(parse_css_cursor("url(first.cur)").is_none());
    }

    #[test]
    fn native_cursor_clamps_hotspot_to_the_decoded_bitmap() {
        let image = ImageResource {
            svg_source: None,
            width: 2,
            height: 2,
            rgba: Arc::from(vec![255; 16]),
            has_alpha: false,
        };
        let (rgba, width, height, x, y) = native_cursor_pixels(&image, (99, 80)).unwrap();
        assert_eq!((width, height), (2, 2));
        assert_eq!((x, y), (1, 1));
        assert_eq!(rgba.len(), 16);
    }

    #[test]
    fn image_animation_frame_rate_has_an_explicit_ceiling() {
        assert_eq!(MAX_IMAGE_ANIMATION_FPS, 100);
        assert_eq!(
            animation_frame_delay(Duration::from_nanos(1)),
            Duration::from_millis(10)
        );
    }

    #[test]
    fn click_uses_common_ancestor_of_svg_graphics() {
        let parents = HashMap::from([
            (101usize, 10usize),
            (102usize, 10usize),
            (10usize, 7usize),
            (7usize, 1usize),
        ]);
        let hit = |node| PageHit {
            rect: CssRect::new(1.0, 2.0, 3.0, 4.0),
            node,
            actor: Some(node),
            link: None,
            cursor: None,
        };
        let target = click_target_for_hits(&hit(101), &hit(102), Some(&parents)).unwrap();
        assert_eq!(target.node, 10);
        assert_eq!(target.actor, Some(10));

        let exact = click_target_for_hits(&hit(101), &hit(101), Some(&parents)).unwrap();
        assert_eq!(exact.actor, Some(101));
    }

    #[test]
    fn live_link_hit_dispatches_dom_activation_before_static_url_fallback() {
        let target = PageHit {
            rect: CssRect::new(0.0, 0.0, 20.0, 20.0),
            node: 9,
            actor: Some(42),
            link: Some(Link::Http(
                url::Url::parse("https://example.test/inside").unwrap(),
            )),
            cursor: None,
        };
        assert_eq!(
            page_hit_activation(&target, true),
            Some(Link::JsClick {
                node: 42,
                href: "https://example.test/inside".into(),
            })
        );
        assert_eq!(page_hit_activation(&target, false), target.link);
    }

    #[test]
    fn retired_page_anchor_follows_its_href_without_the_js_actor() {
        let base = url::Url::parse("https://archive.org/download/item/").unwrap();
        assert_eq!(
            resolve_dead_page_href(&base, "../details/item#files"),
            Some(Link::Http(
                url::Url::parse("https://archive.org/download/details/item#files").unwrap()
            ))
        );
        assert_eq!(
            resolve_dead_page_href(&base, "https://archive.org/download/item/file.pdf"),
            Some(Link::Http(
                url::Url::parse("https://archive.org/download/item/file.pdf").unwrap()
            ))
        );
        assert_eq!(resolve_dead_page_href(&base, ""), None);
    }

    #[test]
    fn cpu_separated_text_and_caret_damage_matches_full_frames() {
        for scale in [1.0, 1.5, 2.0] {
            let viewport = ViewportMetrics::from_physical(
                PhysicalSize::new((192.0 * scale) as u32, (120.0 * scale) as u32),
                ScaleFactor::new(scale),
            );
            let clip = CssRect::new(10.0, 10.0, 150.0, 40.0);
            let style = trust::text::TextStyle::default();
            let old = Scene {
                viewport,
                primitives: vec![
                    DisplayCommand::FillRect {
                        rect: CssRect::new(0.0, 0.0, 192.0, 120.0),
                        color: PaintColor::Window,
                    },
                    DisplayCommand::PushClip(trust::render::PaintShape::RoundedRect {
                        rect: clip,
                        radii: trust::render::CornerRadii {
                            corners: [(5.0, 5.0); 4],
                        },
                    }),
                    DisplayCommand::PushTransform(trust::render::Affine2d::translate(0.25, 0.5)),
                    DisplayCommand::GlyphRun {
                        origin: CssPoint::new(20.0, 16.0),
                        shaped: trust::text::shape("ty", &style),
                        color: PaintColor::Rgba(20, 30, 40, 255),
                        decoration: trust::render::TextDecorationPaint {
                            color: PaintColor::Rgba(20, 30, 40, 255),
                            style: trust::render::DecorationStyle::Solid,
                            thickness: None,
                            underline_offset: None,
                        },
                        shadows: Vec::new(),
                        clip: Some(clip),
                        node: 1,
                        link: None,
                        selection: Default::default(),
                    },
                    DisplayCommand::PopTransform,
                    DisplayCommand::PopClip,
                    DisplayCommand::PushClip(trust::render::PaintShape::Rect(CssRect::new(
                        0.0, 80.0, 192.0, 40.0,
                    ))),
                    DisplayCommand::FillRect {
                        rect: CssRect::new(0.0, 80.0, 192.0, 40.0),
                        color: PaintColor::Rgba(20, 150, 80, 255),
                    },
                    DisplayCommand::PopClip,
                    DisplayCommand::PushLayer(trust::render::CompositingLayer::new(
                        0.75,
                        trust::render::BlendMode::Multiply,
                        Default::default(),
                    )),
                    DisplayCommand::FillRect {
                        rect: CssRect::new(42.0, 16.0, 1.0, 19.0),
                        color: PaintColor::Rgba(20, 30, 40, 255),
                    },
                    DisplayCommand::PopLayer,
                ],
                controls: Vec::new(),
                content_viewport: CssRect::new(0.0, 0.0, 192.0, 120.0),
                image_store: ImageStore::default(),
                canvas_images: Default::default(),
                page_scroll_containers: Vec::new(),
                page_size: CssSize::new(192.0, 120.0),
            };
            let mut new = old.clone();
            if let DisplayCommand::GlyphRun { shaped, .. } = &mut new.primitives[3] {
                *shaped = trust::text::shape("type", &style);
            }
            if let DisplayCommand::FillRect { rect, .. } = &mut new.primitives[10] {
                rect.x = 60.0;
            }
            let SceneDamage::Partial(damage) = scene_damage(&old, &new) else {
                panic!("separated text/caret changes must retain unchanged scopes")
            };
            assert!(
                damage.y + damage.height < 80.0,
                "unchanged panel was damaged"
            );
            let mut retained = CpuDesktopRenderer::new();
            retained.render(&old, None).unwrap();
            for scene in [&new, &old] {
                let partial = retained.render(scene, Some(damage)).unwrap().to_vec();
                let full = CpuDesktopRenderer::new()
                    .render(scene, None)
                    .unwrap()
                    .to_vec();
                assert_eq!(partial, full, "scale={scale}");
            }
        }
    }

    #[test]
    fn cpu_damage_raster_matches_a_fresh_full_frame() {
        let viewport =
            ViewportMetrics::from_physical(PhysicalSize::new(160, 100), ScaleFactor::default());
        let old = Scene {
            viewport,
            primitives: vec![
                DisplayCommand::FillRect {
                    rect: CssRect::new(0.0, 0.0, 160.0, 100.0),
                    color: PaintColor::Window,
                },
                DisplayCommand::FillRect {
                    rect: CssRect::new(20.0, 20.0, 40.0, 30.0),
                    color: PaintColor::Rgba(200, 10, 10, 255),
                },
            ],
            controls: Vec::new(),
            content_viewport: CssRect::new(0.0, 0.0, 160.0, 100.0),
            image_store: ImageStore::default(),
            canvas_images: Default::default(),
            page_scroll_containers: Vec::new(),
            page_size: CssSize::new(160.0, 100.0),
        };
        let mut new = old.clone();
        let DisplayCommand::FillRect { color, .. } = &mut new.primitives[1] else {
            unreachable!()
        };
        *color = PaintColor::Rgba(10, 10, 200, 255);
        let SceneDamage::Partial(damage) = scene_damage(&old, &new) else {
            panic!("leaf fill must be damage eligible")
        };

        let mut retained = CpuDesktopRenderer::new();
        retained.render(&old, None).unwrap();
        let partial = retained.render(&new, Some(damage)).unwrap().to_vec();
        let mut reference = CpuDesktopRenderer::new();
        let full = reference.render(&new, None).unwrap().to_vec();
        assert_eq!(partial, full);
    }

    fn protocol_line(y: f32, linked: bool) -> trust::render::documents::ProtocolLine {
        trust::render::documents::ProtocolLine {
            rect: CssRect::new(0.0, y, 100.0, 20.0),
            link: linked.then(|| Link::External(format!("test:{y}"))),
        }
    }

    #[test]
    fn desktop_cli_selects_renderer_without_stealing_initial_url() {
        assert_eq!(
            parse_desktop_args([
                String::from("--renderer=hybrid"),
                String::from("https://example.test/")
            ])
            .unwrap(),
            DesktopOptions {
                renderer: RendererPreference::Hybrid,
                address: Some(String::from("https://example.test/")),
                new_instance: false,
                help: false,
            }
        );
        assert_eq!(
            parse_desktop_args([String::from("--renderer"), String::from("cpu")])
                .unwrap()
                .renderer,
            RendererPreference::Cpu
        );
        assert!(parse_desktop_args([String::from("--renderer=nope")]).is_err());
        // A browser of its own rather than a window in the running one.
        let options =
            parse_desktop_args([String::from("--new-instance"), String::from("page.html")])
                .unwrap();
        assert!(options.new_instance);
        assert_eq!(options.address.as_deref(), Some("page.html"));
    }

    #[test]
    fn frame_wake_coalesces_loading_animation_and_terminal_deadlines() {
        let now = Instant::now();
        let loading = now + Duration::from_millis(250);
        let animation = now + Duration::from_millis(16);
        let terminal = now + Duration::from_millis(8);
        let mut wake = FrameWake::default();
        assert!(!wake.take_due(now));
        wake.schedule(loading);
        wake.schedule(animation);
        wake.schedule(loading);
        assert_eq!(wake.deadline, Some(animation));
        // Terminal blink uses the same earliest-deadline rule, even while
        // loading chrome or a delayed CSS animation already has a wake.
        wake.schedule(terminal);
        assert!(!wake.take_due(terminal - Duration::from_nanos(1)));
        assert!(wake.take_due(terminal));
        assert_eq!(wake.deadline, None);
        // The superseded loading timer cannot fire later and create another
        // frame stream. An idle page has no task left to wake it.
        assert!(!wake.take_due(loading));
        wake.schedule(loading + Duration::from_secs(1));
        assert!(!wake.take_due(loading));
        assert!(wake.take_due(loading + Duration::from_secs(2)));
        assert!(!wake.take_due(loading + Duration::from_secs(2)));
    }

    #[test]
    fn platform_redraw_without_trust_invalidation_is_ignored() {
        let mut pending = false;
        assert!(!consume_pending_redraw(&mut pending));
        pending = true;
        assert!(consume_pending_redraw(&mut pending));
        assert!(!consume_pending_redraw(&mut pending));
    }

    #[test]
    fn inserting_and_removing_dialog_fields_preserves_composer_identity() {
        let forms = |html| {
            let dom = trust::dom::Dom::parse_document(html);
            trust::http::extract_forms_arena(
                &dom,
                &url::Url::parse("https://example.test/").unwrap(),
                None,
            )
            .0
        };
        let old = forms("<form><textarea data-trust-node=42>draft</textarea></form>");
        let dialog = forms(
            "<form><input data-trust-node=81><input data-trust-node=82></form><form><textarea data-trust-node=42>draft</textarea></form>",
        );
        assert_eq!(remap_form_index(&old, &dialog, (0, 0)), Some((1, 0)));
        assert_eq!(remap_form_index(&dialog, &old, (1, 0)), Some((0, 0)));
        assert_eq!(
            remap_form_index(&dialog, &old, (0, 1)),
            None,
            "removed dialog cannot retarget to the composer"
        );
        assert_eq!(
            remap_form_index(
                &old,
                &forms("<form><input data-trust-node=99></form>"),
                (0, 0)
            ),
            None
        );
    }

    #[test]
    fn native_keyboard_names_preserve_modifier_and_character_identity() {
        assert_eq!(
            translate_key(&WinitKey::Named(NamedKey::Super)),
            Key::Other("Meta".into())
        );
        assert_eq!(
            translate_key(&WinitKey::Named(NamedKey::Shift)),
            Key::Other("Shift".into())
        );
        assert_eq!(
            translate_key(&WinitKey::Named(NamedKey::F12)),
            Key::Other("F12".into())
        );
        assert_eq!(
            translate_key(&WinitKey::Named(NamedKey::Space)),
            Key::Character(" ".into())
        );
        assert_eq!(
            translate_key(&WinitKey::Dead(Some('^'))),
            Key::Other("Dead".into())
        );
        assert_eq!(
            translate_key(&WinitKey::Character("é".into())),
            Key::Character("é".into())
        );
    }

    #[test]
    fn desktop_startup_focus_tracks_the_initial_address() {
        for (args, expected) in [
            (vec![], FocusTarget::Command),
            (vec!["--renderer=cpu"], FocusTarget::Command),
            (vec!["https://example.test/"], FocusTarget::Page),
            (
                vec!["--renderer", "hybrid", "gopher://example.test/"],
                FocusTarget::Page,
            ),
        ] {
            let options = parse_desktop_args(args.iter().map(|arg| arg.to_string())).unwrap();
            assert_eq!(
                FocusTarget::for_startup(options.address.as_deref()),
                expected
            );
        }
    }

    #[test]
    fn desktop_startup_only_prewarms_for_addresses_that_can_run_scripts() {
        for (address, warm) in [
            (None, false),
            (Some("about:gemini"), false),
            (Some("gopher://example.test/1/menu"), false),
            (Some("example.test:70"), false),
            (Some("https://example.test/"), true),
            (Some("gopher://example.test/h/document.html"), true),
        ] {
            let options = parse_desktop_args(address.into_iter().map(str::to_owned)).unwrap();
            assert_eq!(options.may_need_page_engine(), warm, "{address:?}");
        }
    }

    #[test]
    fn command_focus_preserves_the_browser_viewport() {
        for size in [CssSize::new(960.0, 640.0), CssSize::new(480.0, 320.0)] {
            assert_eq!(
                FocusTarget::Command.viewport(size),
                FocusTarget::Page.viewport(size)
            );
            assert_eq!(FocusTarget::Command.viewport(size), size);
        }
    }

    async fn terminal_line_test_session() -> (
        TerminalSession,
        tokio::net::TcpStream,
        tokio::sync::mpsc::Receiver<trust::telnet::Event>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (handle, mut events) = trust::telnet::connect(
            "127.0.0.1".into(),
            port,
            (80, 24),
            false,
            trust::terminal::Encoding::Utf8,
        );
        let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let connected = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(connected, trust::telnet::Event::Connected { .. }));
        let mut terminal = TerminalSession {
            id: 1,
            forwarder: tokio::spawn(std::future::pending::<()>()).abort_handle(),
            address: format!("telnet://127.0.0.1:{port}"),
            view: trust::terminal_view::TerminalView::new(24, 80),
            handle,
            cols: 80,
            rows: 24,
            connected: false,
            line_editor: TextEditor::new("", &terminal_text_style(), 700.0, false),
            line_input: Default::default(),
            mouse_button: None,
            last_mouse_cell: None,
            wheel_remainder: 0.0,
        };
        terminal.receive(1, vec![connected]);
        (terminal, stream, events)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Wayland for the native event-loop proxy; creates no window"]
    async fn terminal_line_pointer_native_hit_testing() {
        use winit::platform::wayland::EventLoopBuilderExtWayland;
        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true).with_wayland();
        let event_loop = builder.build().unwrap();
        let (mut terminal, _remote, _events) = terminal_line_test_session().await;
        terminal.line_editor.set_text("@ ab  more text");
        terminal.view.process(b"\x1b[?1000h");
        let browser = BrowserController::new(Handle::current(), || {}, CssSize::new(960.0, 600.0));
        let mut app = DesktopWindow::for_test(
            browser,
            Handle::current(),
            event_loop.create_proxy(),
            RendererPreference::Cpu,
            None,
        );
        app.clipboard = None;
        app.metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(960, 600), ScaleFactor::new(1.0));
        app.tab.focus = FocusTarget::Page;
        let mut scene = desktop_chrome(
            app.metrics,
            &app.tab.browser.snapshot(),
            &ChromeModel {
                tab_strip_height: app.strip_height(),
                ..ChromeModel::default()
            },
        );
        let rect = trust::terminal_view::terminal_input_rect(scene.content_viewport);
        terminal
            .line_input
            .update(&mut terminal.line_editor, rect, false);
        terminal.line_input.paint(&mut scene.primitives, true);
        scene.controls.push(trust::render::ControlRegion {
            id: ControlId::TerminalInput,
            rect,
            enabled: true,
        });
        let cell = terminal.view.cell_size().0;
        app.tab.terminal = Some(terminal);
        app.scene = Some(scene);
        app.pointer = CssPoint::new(rect.x + 8.0 + cell * 3.0, rect.y + rect.height / 2.0);
        app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        assert_eq!(
            app.tab.terminal.as_ref().unwrap().line_editor.selection(),
            3..3
        );
        assert!(app.tab.terminal.as_ref().unwrap().line_input.selecting);
        assert!(app.tab.terminal.as_ref().unwrap().mouse_button.is_none());
        app.pointer.x += cell * 4.0;
        app.move_terminal_input_pointer(true);
        assert_eq!(
            app.tab.terminal.as_ref().unwrap().line_editor.selection(),
            3..7
        );
        app.handle_pointer_button(ElementState::Released, MouseButton::Left);
        assert!(!app.tab.terminal.as_ref().unwrap().line_input.selecting);

        // A remote drag that ends over the entry field must still send its
        // release, rather than leave the remote application holding a button.
        app.tab.terminal.as_mut().unwrap().mouse_button = Some(0);
        app.handle_pointer_button(ElementState::Released, MouseButton::Left);
        assert!(app.tab.terminal.as_ref().unwrap().mouse_button.is_none());
        assert_eq!(
            app.tab.terminal.as_ref().unwrap().line_editor.selection(),
            3..7
        );
    }

    #[tokio::test]
    async fn terminal_line_home_end_edit_and_select_before_protocol_key_handling() {
        let (mut terminal, _remote, _events) = terminal_line_test_session().await;
        terminal.view.terminal.input_mode = Some(trust::terminal::InputMode::Line);
        terminal
            .view
            .process("old output\r\n".repeat(100).as_bytes());
        let text = "@ a  界e\u{301}";
        terminal.line_editor.set_text(text);
        for control in [false, true] {
            for (key, shift, selection) in [
                (Key::Home, false, 0..0),
                (Key::End, true, 0..text.len()),
                (Key::Home, false, 0..0),
                (Key::End, false, text.len()..text.len()),
                (Key::Home, true, 0..text.len()),
                (Key::End, false, text.len()..text.len()),
            ] {
                let input = KeyInput {
                    key,
                    code: String::new(),
                    location: 0,
                    state: KeyState::Pressed,
                    modifiers: trust::core::Modifiers {
                        shift,
                        control,
                        ..Default::default()
                    },
                    repeat: false,
                    composing: false,
                };
                assert!(!terminal.view.terminal.scroll_key(&input, true));
                assert!(terminal.edit_line_navigation(&input));
                assert_eq!(terminal.line_editor.selection(), selection);
                assert_eq!(terminal.line_editor.raw_text(), text);
                assert_eq!(terminal.view.terminal.screen().scrollback(), 0);
            }
        }
        terminal.view.terminal.input_mode = Some(trust::terminal::InputMode::Character);
        let input = KeyInput {
            key: Key::Home,
            code: String::new(),
            location: 0,
            state: KeyState::Pressed,
            modifiers: Default::default(),
            repeat: false,
            composing: false,
        };
        assert!(!terminal.edit_line_navigation(&input));
        assert_eq!(
            terminal.view.terminal.encode_key(&input).unwrap().unwrap(),
            b"\x1b[H"
        );
    }

    #[tokio::test]
    async fn terminal_line_history_recalls_restores_drafts_and_records_pastes() {
        let (mut terminal, _remote, _events) = terminal_line_test_session().await;
        let mut history = trust::command::History::default();
        for text in ["north", "south", "south", ""] {
            terminal.line_editor.set_text(text);
            terminal.submit_line(&mut history).unwrap();
        }
        terminal.line_editor.set_text("unfinished 界");
        for (older, expected) in [
            (true, "south"),
            (true, "north"),
            (true, "north"),
            (false, "south"),
            (false, "unfinished 界"),
            (false, "unfinished 界"),
        ] {
            terminal.recall_line(older, &mut history);
            assert_eq!(terminal.line_editor.raw_text(), expected);
            assert_eq!(
                terminal.line_editor.selection(),
                expected.len()..expected.len()
            );
        }
        terminal.recall_line(true, &mut history);
        terminal.paste("!", &mut history).unwrap();
        terminal.recall_line(true, &mut history);
        assert_eq!(terminal.line_editor.raw_text(), "south");
        terminal.recall_line(false, &mut history);
        assert_eq!(terminal.line_editor.raw_text(), "south!");

        terminal.line_editor.set_text("say ");
        terminal
            .paste("é界\r\none\ttwo\rtail", &mut history)
            .unwrap();
        assert_eq!(terminal.line_editor.raw_text(), "tail");
        terminal.recall_line(true, &mut history);
        assert_eq!(terminal.line_editor.raw_text(), "one\ttwo");
        terminal.recall_line(true, &mut history);
        assert_eq!(terminal.line_editor.raw_text(), "say é界");
        terminal.recall_line(false, &mut history);
        terminal.recall_line(false, &mut history);
        assert_eq!(terminal.line_editor.raw_text(), "tail");

        terminal.view.terminal.input_mode = Some(trust::terminal::InputMode::Character);
        terminal.recall_line(true, &mut history);
        assert_eq!(terminal.line_editor.raw_text(), "tail");
    }

    #[tokio::test]
    async fn terminal_line_submission_retains_selects_resends_and_replaces_text() {
        use tokio::io::AsyncReadExt;
        let (mut terminal, mut remote, _events) = terminal_line_test_session().await;
        let mut history = trust::command::History::default();
        let text = "say e\u{301}界👩‍💻";
        terminal.line_editor.set_text(text);
        for _ in 0..3 {
            terminal.submit_line(&mut history).unwrap();
            assert_eq!(terminal.line_editor.raw_text(), text);
            assert_eq!(terminal.line_editor.selection(), 0..text.len());
        }
        let visual = DesktopWindow::editor_visual(&mut terminal.line_editor, false);
        assert_eq!(visual.text, text);
        assert!(!visual.selection.is_empty());
        assert!(visual.selection.iter().all(|rect| rect.width > 0.0));
        terminal.line_editor.replace_selection("n");
        assert_eq!(terminal.line_editor.raw_text(), "n");
        terminal.submit_line(&mut history).unwrap();
        terminal.paste("south\nwest", &mut history).unwrap();
        assert_eq!(terminal.line_editor.raw_text(), "west");
        assert!(terminal.line_editor.selection().is_empty());
        terminal.submit_line(&mut history).unwrap();
        terminal.paste("look", &mut history).unwrap();
        assert_eq!(terminal.line_editor.raw_text(), "look");
        assert!(terminal.line_editor.selection().is_empty());
        terminal.submit_line(&mut history).unwrap();
        terminal.line_editor.delete_selection();
        assert!(terminal.line_editor.raw_text().is_empty());
        terminal.submit_line(&mut history).unwrap();
        assert!(terminal.line_editor.selection().is_empty());
        let expected = format!(
            "{}n\r\nsouth\r\nwest\r\nlook\r\n\r\n",
            format!("{text}\r\n").repeat(3)
        );
        let mut received = vec![0; expected.len()];
        tokio::time::timeout(Duration::from_secs(5), remote.read_exact(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, expected.as_bytes());
        for expected in ["look", "west", "south", "n", text] {
            assert_eq!(history.up("").as_deref(), Some(expected));
        }
        assert_eq!(history.up(""), None);
    }

    #[tokio::test]
    async fn terminal_line_submission_clears_passwords() {
        use tokio::io::AsyncReadExt;
        use trust::telnet::{Event, op_command, op_option};
        let (mut terminal, mut remote, _events) = terminal_line_test_session().await;
        let mut history = trust::command::History::default();
        terminal.receive(
            1,
            vec![
                Event::LineMode {
                    active: true,
                    mode: 1,
                },
                Event::Negotiation {
                    command: op_command::WILL,
                    option: op_option::ECHO,
                },
            ],
        );
        assert!(!terminal.char_mode());
        history.push("look");
        terminal.line_editor.set_text("private value");
        for older in [true, false] {
            terminal.recall_line(older, &mut history);
            assert_eq!(terminal.line_editor.raw_text(), "private value");
        }
        terminal.submit_line(&mut history).unwrap();
        assert!(terminal.line_editor.raw_text().is_empty());
        assert!(terminal.line_editor.selection().is_empty());
        assert!(
            !terminal
                .view
                .terminal
                .transcript()
                .contains("private value")
        );
        terminal.paste("pasted secret\n", &mut history).unwrap();
        terminal.receive(
            1,
            vec![Event::Negotiation {
                command: op_command::WONT,
                option: op_option::ECHO,
            }],
        );
        assert!(terminal.line_editor.raw_text().is_empty());
        let mut received = [0; 30];
        tokio::time::timeout(Duration::from_secs(5), remote.read_exact(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&received, b"private value\r\npasted secret\r\n");
        terminal.recall_line(true, &mut history);
        assert_eq!(terminal.line_editor.raw_text(), "look");
        terminal.recall_line(false, &mut history);
        assert!(terminal.line_editor.raw_text().is_empty());
    }

    #[tokio::test]
    async fn terminal_line_submission_failure_preserves_the_draft_and_selection() {
        let (mut terminal, _remote, _events) = terminal_line_test_session().await;
        let mut history = trust::command::History::default();
        terminal.line_editor.set_text("say 👩‍💻");
        terminal.line_editor.select_byte_range(1, 3);
        terminal.view.terminal.encoding = trust::terminal::Encoding::Cp437;
        assert!(
            terminal
                .submit_line(&mut history)
                .unwrap_err()
                .contains("CP437")
        );
        assert_eq!(terminal.line_editor.raw_text(), "say 👩‍💻");
        assert_eq!(terminal.line_editor.selection(), 1..3);
        terminal.view.terminal.encoding = trust::terminal::Encoding::Utf8;
        // The single-threaded runtime cannot drain these until we yield.
        for _ in 0..1024 {
            terminal
                .handle
                .commands
                .try_send(trust::telnet::Command::Send(Vec::new()))
                .unwrap();
        }
        assert!(
            terminal
                .submit_line(&mut history)
                .unwrap_err()
                .contains("not sent")
        );
        assert!(
            terminal
                .paste("\nsecond\nthird", &mut history)
                .unwrap_err()
                .contains("not sent")
        );
        assert_eq!(terminal.line_editor.raw_text(), "say 👩‍💻");
        assert_eq!(terminal.line_editor.selection(), 1..3);
        assert!(terminal.view.terminal.transcript().is_empty());
        assert!(history.up("").is_none());
    }

    #[test]
    fn terminal_accessibility_exposes_output_and_masks_remote_echo_input() {
        for masked in [false, true] {
            let update = build_accessibility_update(
                AccessibilityFrame {
                    metrics: ViewportMetrics::from_physical(
                        PhysicalSize::new(800, 600),
                        ScaleFactor::new(1.0),
                    ),
                    page: None,
                    focus: FocusTarget::Page,
                    content_viewport: CssRect::new(0.0, 0.0, 800.0, 600.0),
                    scroll: CssPoint::default(),
                    keyboard_node: None,
                    command_value: None,
                    command_prompt: None,
                    find_value: None,
                    terminal_text: Some("Welcome\nLogin:".into()),
                    terminal_input: Some(("private draft".into(), masked)),
                    context_menu: None,
                    unload_prompt: None,
                    tab_strip: None,
                },
                true,
            );
            assert_eq!(update.focus, ACCESS_TERMINAL_INPUT);
            let output = &update
                .nodes
                .iter()
                .find(|(id, _)| *id == ACCESS_TERMINAL)
                .unwrap()
                .1;
            assert_eq!(output.role(), AccessRole::Terminal);
            assert_eq!(output.value(), Some("Welcome\nLogin:"));
            let input = &update
                .nodes
                .iter()
                .find(|(id, _)| *id == ACCESS_TERMINAL_INPUT)
                .unwrap()
                .1;
            assert_eq!(
                input.role(),
                if masked {
                    AccessRole::PasswordInput
                } else {
                    AccessRole::TextInput
                }
            );
            assert_eq!(
                input.value(),
                Some(if masked { "" } else { "private draft" })
            );
        }
    }

    #[tokio::test]
    async fn terminal_retired_session_events_cannot_change_the_current_session() {
        use trust::telnet::{Event, op_command, op_option};
        let (handle, _events) = trust::telnet::connect(
            "127.0.0.1".into(),
            0,
            (80, 24),
            false,
            trust::terminal::Encoding::Utf8,
        );
        let mut terminal = TerminalSession {
            id: 2,
            forwarder: tokio::spawn(std::future::pending::<()>()).abort_handle(),
            address: "telnet://127.0.0.1:23".into(),
            view: trust::terminal_view::TerminalView::new(24, 80),
            handle,
            cols: 80,
            rows: 24,
            connected: true,
            line_editor: TextEditor::new("draft", &terminal_text_style(), 700.0, false),
            line_input: Default::default(),
            mouse_button: None,
            last_mouse_cell: None,
            wheel_remainder: 0.0,
        };
        terminal.view.process(b"current");
        assert!(
            terminal
                .receive(
                    1,
                    vec![
                        Event::Data(b"stale".to_vec()),
                        Event::Negotiation {
                            command: op_command::WILL,
                            option: op_option::ECHO
                        },
                        Event::Closed(Some("old failure".into()))
                    ]
                )
                .is_none()
        );
        assert!(terminal.connected);
        assert_eq!(terminal.view.terminal.visible_text(), "current");
        assert!(!terminal.view.terminal.remote_echo());
        terminal.receive(
            2,
            vec![Event::Data(b" session".to_vec()), Event::Closed(None)],
        );
        assert!(!terminal.connected);
        assert_eq!(terminal.view.terminal.visible_text(), "current session");
        assert_eq!(terminal.line_editor.text(), "draft");
    }

    #[test]
    fn gemini_sensitive_prompt_masks_visual_and_accessibility_values() {
        let prompt = trust::prompt::Prompt::gemini_input(&trust::gemini::Response::new(
            trust::gemini::GeminiUrl::new("example.org", 1965, "/login"),
            11,
            "Password".into(),
        ))
        .unwrap();
        let mut editor = TextEditor::new("private value", &TextStyle::default(), 640.0, false);
        let visual = DesktopWindow::editor_visual(&mut editor, true);
        assert_eq!(visual.text, "•".repeat(13));
        let metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(800, 600), ScaleFactor::new(1.0));
        let update = build_accessibility_update(
            AccessibilityFrame {
                metrics,
                page: None,
                focus: FocusTarget::Command,
                content_viewport: CssRect::new(0.0, 0.0, 800.0, 600.0),
                scroll: CssPoint::default(),
                keyboard_node: None,
                command_value: Some("private value"),
                command_prompt: Some(&prompt),
                find_value: None,
                terminal_text: None,
                terminal_input: None,
                context_menu: None,
                unload_prompt: None,
                tab_strip: None,
            },
            true,
        );
        let node = &update
            .nodes
            .iter()
            .find(|(id, _)| *id == ACCESS_COMMAND)
            .unwrap()
            .1;
        assert_eq!(node.role(), AccessRole::PasswordInput);
        assert_eq!(node.value(), Some(""));
        assert_eq!(node.label(), Some("Password"));
        editor.set_text("");
        assert!(editor.text().is_empty());
    }

    #[test]
    fn command_accessibility_bounds_match_the_visible_editor_at_device_scale() {
        let metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(1200, 800), ScaleFactor::new(1.25));
        let update = build_accessibility_update(
            AccessibilityFrame {
                metrics,
                page: None,
                focus: FocusTarget::Command,
                content_viewport: CssRect::new(0.0, 0.0, 960.0, 640.0),
                scroll: CssPoint::default(),
                keyboard_node: None,
                command_value: Some("https://example.test/"),
                command_prompt: None,
                find_value: None,
                terminal_text: None,
                terminal_input: None,
                context_menu: None,
                unload_prompt: None,
                tab_strip: None,
            },
            true,
        );
        let node = &update
            .nodes
            .iter()
            .find(|(id, _)| *id == ACCESS_COMMAND)
            .unwrap()
            .1;
        let input = CommandPanelGeometry::new(metrics.css).input;
        assert_eq!(
            node.bounds(),
            Some(AccessRect::new(
                input.x as f64,
                input.y as f64,
                (input.x + input.width) as f64,
                (input.y + input.height) as f64
            ))
        );
        assert_eq!(update.focus, ACCESS_COMMAND);
    }

    #[test]
    fn page_wheel_keeps_fractional_units_and_exact_touchpad_pixels() {
        for scale in [1., 2.] {
            assert_eq!(
                page_wheel_delta(
                    MouseScrollDelta::LineDelta(-0.25, -1.),
                    ScaleFactor::new(scale)
                ),
                CssPoint::new(30., 120.),
                "wheel distance is in CSS pixels at every display scale"
            );
        }
        assert_eq!(
            page_wheel_delta(
                MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(-1.5, 17.)),
                ScaleFactor::new(2.)
            ),
            CssPoint::new(0.75, -8.5),
            "touchpad input retains its distance, precision, and direction"
        );
    }

    #[test]
    fn http_page_navigation_keys_target_the_retained_viewport_scroll() {
        let viewport = CssSize::new(800.0, 100.0);
        let page = CssSize::new(1_000.0, 500.0);
        let current = CssPoint::new(25.0, 200.0);
        assert_eq!(
            viewport_scroll_key_target(&Key::PageUp, current, viewport, page),
            Some(CssPoint::new(25.0, 110.0))
        );
        assert_eq!(
            viewport_scroll_key_target(&Key::PageDown, current, viewport, page),
            Some(CssPoint::new(25.0, 290.0))
        );
        assert_eq!(
            viewport_scroll_key_target(&Key::Home, current, viewport, page),
            Some(CssPoint::new(25.0, 0.0))
        );
        assert_eq!(
            viewport_scroll_key_target(&Key::End, current, viewport, page),
            Some(CssPoint::new(25.0, 400.0))
        );
        assert_eq!(
            viewport_scroll_key_target(&Key::ArrowUp, current, viewport, page),
            Some(CssPoint::new(25.0, 160.0))
        );
        assert_eq!(
            viewport_scroll_key_target(&Key::ArrowDown, current, viewport, page),
            Some(CssPoint::new(25.0, 240.0))
        );
        assert_eq!(
            viewport_scroll_key_target(&Key::ArrowLeft, current, viewport, page),
            Some(CssPoint::new(0.0, 200.0))
        );
        assert_eq!(
            viewport_scroll_key_target(&Key::ArrowRight, current, viewport, page),
            Some(CssPoint::new(65.0, 200.0))
        );
        assert_eq!(
            viewport_scroll_key_target(&Key::Enter, current, viewport, page),
            None
        );

        // Every direction clamps at its corresponding scroll boundary.
        assert_eq!(
            viewport_scroll_key_target(&Key::ArrowLeft, CssPoint::new(0.0, 0.0), viewport, page,),
            Some(CssPoint::new(0.0, 0.0))
        );
        assert_eq!(
            viewport_scroll_key_target(
                &Key::ArrowRight,
                CssPoint::new(200.0, 400.0),
                viewport,
                page,
            ),
            Some(CssPoint::new(200.0, 400.0))
        );
    }

    #[test]
    fn canonical_empty_value_clears_the_native_editor_and_preserves_unchanged_selection() {
        let mut editor = TextEditor::new("sent message", &TextStyle::default(), 300., true);
        editor.select_all();
        sync_editor_value(&mut editor, "sent message");
        assert_eq!(editor.selected_text(), Some("sent message"));
        sync_editor_value(&mut editor, "");
        assert_eq!(editor.text(), "");
        assert_eq!(editor.selected_text(), None);
        sync_editor_value(&mut editor, "next message");
        assert_eq!(editor.text(), "next message");
    }

    #[test]
    fn contained_overscroll_stops_only_the_selected_axis_even_at_zero_range() {
        let container = ScrollContainer {
            horizontal: true,
            vertical: true,
            contain_overscroll: [false, true],
            ..Default::default()
        };
        let (_, remaining) = scroll_container_delta(&container, CssPoint::new(40., 120.));
        assert_eq!(remaining, CssPoint::new(40., 0.));
    }

    #[test]
    fn reverse_scroll_ranges_retain_negative_offsets_and_chain_only_the_residual() {
        let container = ScrollContainer {
            viewport: CssRect::new(0., 0., 100., 80.),
            content: CssSize::new(400., 500.),
            offset: CssPoint::new(-35., -50.),
            reverse: [true; 2],
            horizontal: true,
            vertical: true,
            ..Default::default()
        };
        let (next, residual) = scroll_container_delta(&container, CssPoint::new(-500., -500.));
        assert_eq!(next, CssPoint::new(-300., -420.));
        assert_eq!(residual, CssPoint::new(-235., -130.));
        let (next, residual) = scroll_container_delta(&container, CssPoint::new(100., 100.));
        assert_eq!(next, CssPoint::new(0., 0.));
        assert_eq!(residual, CssPoint::new(65., 50.));
    }

    #[test]
    fn zero_range_auto_scroll_container_passes_wheel_to_viewport() {
        let container = ScrollContainer {
            node: 1,
            actor: None,
            viewport: CssRect::new(0.0, 0.0, 800.0, 600.0),
            content: CssSize::new(800.0, 600.0),
            offset: CssPoint::default(),
            horizontal: true,
            vertical: true,
            ..Default::default()
        };
        let (next, residual) = scroll_container_delta(&container, CssPoint::new(0.0, 120.0));
        assert_eq!(next, CssPoint::default());
        assert_eq!(residual, CssPoint::new(0.0, 120.0));
    }

    #[test]
    fn wheel_chaining_preserves_unconsumed_axis_at_inner_edge() {
        let container = ScrollContainer {
            node: 1,
            actor: None,
            viewport: CssRect::new(0.0, 0.0, 800.0, 600.0),
            content: CssSize::new(1_200.0, 900.0),
            offset: CssPoint::new(200.0, 300.0),
            horizontal: true,
            vertical: true,
            ..Default::default()
        };
        let (next, residual) = scroll_container_delta(&container, CssPoint::new(80.0, 700.0));
        assert_eq!(next, CssPoint::new(280.0, 300.0));
        assert_eq!(residual, CssPoint::new(0.0, 700.0));
    }

    #[test]
    fn textarea_wheel_scrolls_the_value_before_its_ancestor() {
        let size = CssSize::new(400.0, 300.0);
        let base = url::Url::parse("https://example.test/").unwrap();
        for (style, max, contained) in [
            ("", 120.0, false),
            ("transform:translateX(160px)", 120.0, false),
            ("display:block;overscroll-behavior-y:contain", 120.0, true),
            ("overflow-y:hidden", 0.0, false),
            ("overflow-y:clip", 0.0, false),
        ] {
            let mut dom = trust::dom::Dom::parse_document(&format!(
                "<!doctype html><body style=margin:0>\
                 <div id=parent style='position:relative;width:360px;height:90px;overflow:auto'>\
                 <div style='height:20px'></div><textarea id=prompt \
                 style='width:120px;height:40px;padding:4px;border:2px solid;\
                 font:16px/20px monospace;{style}'>one\ntwo\nthree\nfour\nfive\nsix\nseven\neight</textarea>\
                 <div style='height:400px'></div></div></body>"
            ));
            dom.set_render_clickables(Default::default(), true);
            let node = dom.get_by_id("prompt").unwrap();
            let parent = dom.get_by_id("parent").unwrap();
            let rendered = trust::http::render_arena(
                &dom,
                &base,
                trust::layout2::Viewport::new(size.width, size.height),
                1.0,
                None,
                &Default::default(),
            );
            let metrics = ViewportMetrics::from_physical(
                PhysicalSize::new(size.width as u32, size.height as u32),
                ScaleFactor::default(),
            );
            let mut scene = Scene {
                viewport: metrics,
                primitives: Vec::new(),
                controls: Vec::new(),
                content_viewport: CssRect::new(0.0, 0.0, size.width, size.height),
                image_store: ImageStore::default(),
                canvas_images: Default::default(),
                page_scroll_containers: Vec::new(),
                page_size: CssSize::default(),
            };
            let bounds = rendered.layout.boxes[&node];
            let paint = &rendered.layout.paint;
            // The parent has already moved 8px, which also moves the
            // control's hit region. The control has its own scrollport.
            scene.append_page_with_scroll_offsets(
                paint,
                CssPoint::default(),
                0.0,
                &HashMap::from([(parent, CssPoint::new(0.0, 8.0))]),
            );
            let at = CssPoint::new(bounds.left as f32 + 6.0, bounds.top as f32 - 2.0);
            let mut chain = scene.scroll_chain_at(at);
            let ids: Vec<_> = chain.iter().map(|container| container.node).collect();
            assert_eq!(ids, vec![node, parent], "{style}");
            assert_eq!(chain[0].actor, Some(node), "{style}");
            let motion = CssPoint::new(0.0, 30.0);
            let (offset, remaining) = scroll_container_delta(&chain[0], motion);
            assert_eq!(offset.y, motion.y.min(max), "{style}");
            assert_eq!(remaining.y, (motion.y - max).max(0.0), "{style}");
            chain[0].offset = CssPoint::new(0.0, (max - 10.0).max(0.0));
            let (offset, remaining) = scroll_container_delta(&chain[0], motion);
            assert_eq!(offset.y, max, "{style}");
            let (outer_offset, parent_motion) = scroll_container_delta(&chain[1], remaining);
            assert_eq!(parent_motion.y, 0.0, "{style}");
            let chained = if contained {
                0.0
            } else {
                motion.y - max.min(10.0)
            };
            assert_eq!(outer_offset.y, 8.0 + chained, "{style}");
            chain[0].offset.y = 1_000.0;
            let (_, remaining) = scroll_container_delta(&chain[0], motion);
            assert_eq!(
                remaining.y,
                if contained { 0.0 } else { motion.y },
                "{style}"
            );
            assert!(
                !paint.primitives.iter().any(|primitive| {
                    matches!(primitive, DisplayCommand::BeginScroll(owner) if *owner == node)
                }),
                "the actor already positions the value's painted glyphs: {style}"
            );
        }
    }

    #[test]
    fn embedded_heart_states_decode_once_into_retained_rgba_images() {
        let store = ImageStore::default();
        ensure_embedded_heart_assets(&store).unwrap();
        assert_ne!(
            desktop_heart_image_handle(false),
            desktop_heart_image_handle(true)
        );
        for active in [false, true] {
            let image = store
                .get(desktop_heart_image_handle(active))
                .expect("embedded heart is installed");
            assert_eq!((image.width, image.height), (30, 30));
            assert!(image.has_alpha);
            assert_eq!(image.rgba.len(), 30 * 30 * 4);
        }
        ensure_embedded_heart_assets(&store).unwrap();
        assert_eq!(store.len(), 2, "restoring assets does not duplicate them");
    }

    #[test]
    fn command_targets_preserve_urls_and_map_service_ports() {
        assert_eq!(command_target("example.com", None), "example.com");
        assert_eq!(
            command_target("example.com", Some(1965)),
            "gemini://example.com"
        );
        assert_eq!(
            command_target("https://example.com/path", Some(23)),
            "https://example.com/path"
        );
    }

    #[test]
    fn heartbeat_is_bounded_and_has_a_quiet_tail() {
        for millis in 0..2_000 {
            let energy = heartbeat_energy(Duration::from_millis(millis));
            assert!((0.0..=1.0).contains(&energy));
        }
        assert_eq!(heartbeat_energy(Duration::from_millis(800)), 0.0);
    }

    #[test]
    fn loading_ticks_show_both_heartbeat_pulses() {
        // Follow the scheduled ticks (plus a few ms of frame work) for three
        // cycles: each "lub" and "dub" must be drawn near full energy, and
        // the rest must use the slow tick.
        let mut elapsed = Duration::ZERO;
        let mut peaks = [[0.0f32; 2]; 3];
        let mut frames = 0;
        while elapsed < Duration::from_secs_f32(3.0 * HEARTBEAT_PERIOD) {
            let phase = elapsed.as_secs_f32() % HEARTBEAT_PERIOD;
            let cycle = (elapsed.as_secs_f32() / HEARTBEAT_PERIOD) as usize;
            let pulse = usize::from(phase > 0.21);
            if phase < HEARTBEAT_ACTIVE {
                let peak = &mut peaks[cycle][pulse];
                *peak = peak.max(heartbeat_energy(elapsed));
            }
            frames += 1;
            elapsed += heartbeat_tick_delay(elapsed) + Duration::from_millis(3);
        }
        for cycle in peaks {
            assert!(cycle[0] > 0.85 && cycle[1] > 0.85, "{cycle:?}");
        }
        // About 20 frames per beat and about 8 per rest.
        assert!(frames < 3 * 35, "{frames} frames");
        assert_eq!(
            heartbeat_tick_delay(Duration::from_millis(800)),
            LOADING_TICK_DELAY
        );
    }

    #[test]
    fn navigation_heart_glide_finishes_in_half_a_second() {
        assert_eq!(heart_glide_position(0.8, 0.0, Duration::ZERO), (0.8, false));
        let (middle, finished) = heart_glide_position(0.8, 0.0, Duration::from_millis(250));
        assert!(!finished);
        assert!(middle > 0.0 && middle < 0.4, "ease-out moves early");
        assert_eq!(
            heart_glide_position(0.8, 0.0, Duration::from_millis(500)),
            (0.0, true)
        );
    }

    #[test]
    fn gopherus_arrows_transition_adjacent_links_before_scrolling() {
        let lines = vec![
            protocol_line(0.0, true),
            protocol_line(20.0, true),
            protocol_line(40.0, false),
            protocol_line(60.0, true),
        ];
        assert_eq!(
            gopherus_arrow(&lines, Some(0), 0.0, 60.0, 100.0, 1),
            GopherusPosition {
                selected: Some(1),
                scroll: 0.0,
            }
        );
    }

    #[test]
    fn gopherus_scroll_retargets_to_the_nearest_link_without_skipping() {
        let lines = vec![
            protocol_line(0.0, true),
            protocol_line(20.0, false),
            protocol_line(40.0, true),
            protocol_line(60.0, true),
            protocol_line(80.0, false),
        ];
        assert_eq!(
            gopherus_arrow(&lines, Some(0), 0.0, 60.0, 100.0, 1),
            GopherusPosition {
                selected: Some(2),
                scroll: 20.0,
            }
        );
        // At a pinned document edge, arrows walk the visible links instead.
        assert_eq!(
            gopherus_arrow(&lines[..3], Some(0), 0.0, 60.0, 60.0, 1).selected,
            Some(2)
        );
    }

    fn protocol_pointer_documents() -> Vec<trust::doc::Doc> {
        let gemtext = b"=> finger://example.test/alice First link with enough text to wrap across several graphical lines\n=> finger://example.test/bob Second link\n";
        vec![
            trust::oneshot::parse(
                &trust::finger::parse_url("finger://example.test/reader").unwrap(),
                b"finger://example.test/alice\r\nfinger://example.test/bob\r\n".to_vec(), 80,
            ),
            trust::gopher::parse(
                &trust::gopher::GopherUrl::parse("gopher://example.test/1/").unwrap(),
                b"hFirst link with enough text to wrap across several graphical lines\tURL:finger://example.test/alice\texample.test\t70\r\nhSecond link\tURL:finger://example.test/bob\texample.test\t70\r\n.\r\n".to_vec(),
                false, usize::MAX / 4,
            ),
            trust::gemini::parse(
                &trust::gemini::GeminiUrl::parse("gemini://example.test/").unwrap(),
                "text/gemini", gemtext, usize::MAX / 4,
            ),
            trust::doc::Doc::from_lines(
                Link::External("about:pointer-test".into()),
                trust::gemini::parse_gemtext(gemtext, usize::MAX / 4, &|target| trust::gemini::absolute_link(target).unwrap()),
                gemtext.to_vec(), 80, false, None,
            ),
            {
                let url = trust::whois::server_target("example.test", "bob").unwrap();
                let mut page = trust::whois::Page::new(trust::whois::Reply::from_bytes(url.clone(), b"Domain name: bob\r\nurl: finger://example.test/alice finger://example.test/bob\r\n".to_vec()));
                page.section = trust::registration::Section::Raw;
                trust::whois::render(&url, page, usize::MAX / 4)
            },
        ]
    }

    fn protocol_pointer_cache(document: trust::doc::Doc) -> ProtocolPageCache {
        let selected = document.lines.iter().position(|line| line.link.is_some());
        ProtocolPageCache {
            generation: 1,
            revision: 1,
            viewport: CssSize::new(200.0, 400.0),
            layout: trust::render::documents::paint_doc_selected(&document, 200.0, selected),
            document,
            selected,
        }
    }

    fn protocol_pointer_scene(cache: &ProtocolPageCache) -> Scene {
        let mut scene = Scene {
            viewport: ViewportMetrics::from_physical(
                PhysicalSize::new(200, 400),
                ScaleFactor::default(),
            ),
            primitives: Vec::new(),
            controls: Vec::new(),
            content_viewport: CssRect::new(0.0, 0.0, 200.0, 400.0),
            image_store: ImageStore::default(),
            canvas_images: Default::default(),
            page_scroll_containers: Vec::new(),
            page_size: CssSize::default(),
        };
        scene.append_page(&cache.layout.paint, CssPoint::default());
        scene
    }

    fn protocol_pointer_hits(cache: &ProtocolPageCache) -> Vec<PageHit> {
        let scene = protocol_pointer_scene(cache);
        cache
            .layout
            .paint
            .primitives
            .iter()
            .filter_map(|primitive| {
                let DisplayCommand::HitRegion(region) = primitive else {
                    return None;
                };
                region.link.as_ref()?;
                scene.page_hit_at(CssPoint::new(region.rect.x + 2.0, region.rect.y + 2.0))
            })
            .collect()
    }

    #[test]
    fn gopherus_pointer_hover_selects_painted_links_without_repeated_relayout() {
        for doc in protocol_pointer_documents() {
            let mut cache = protocol_pointer_cache(doc);
            let hits = protocol_pointer_hits(&cache);
            let second = hits.iter().find(|hit| hit.node != hits[0].node).unwrap();
            assert!(cache.hover(Some(second), true), "{}", cache.document.url);
            assert_eq!(cache.selected, Some(second.node - 1));
            assert_eq!(cache.selected_link(), second.link.as_ref());
            assert!(
                cache
                    .layout
                    .paint
                    .primitives
                    .iter()
                    .any(|primitive| matches!(primitive,
                        DisplayCommand::GlyphRun { node, color: PaintColor::Rgba(r, g, b, _), .. }
                            if *node == second.node && [*r, *g, *b] == trust::theme::BG
                    )),
                "the hovered link must actually paint in reverse video"
            );
            assert!(
                !cache.hover(Some(second), true),
                "same-row motion is a no-op"
            );
            cache.select(Some(hits[0].node - 1));
            assert!(
                !cache.hover(Some(second), false),
                "stationary mouse must not undo keyboard selection"
            );
            assert_eq!(cache.selected, Some(hits[0].node - 1));
            assert!(
                cache.hover(Some(second), true),
                "mouse movement takes selection back"
            );
            assert!(
                !cache.hover(None, true),
                "blank space keeps the last selected link"
            );
        }
    }

    #[test]
    fn gopherus_pointer_clicks_work_without_dom_parents_and_across_wrapped_fragments() {
        for doc in protocol_pointer_documents() {
            let cache = protocol_pointer_cache(doc);
            let hits = protocol_pointer_hits(&cache);
            let first = &hits[0];
            let last_fragment = hits
                .iter()
                .rev()
                .find(|hit| hit.node == first.node)
                .unwrap();
            let target = click_target_for_hits(first, last_fragment, None).unwrap();
            assert_eq!(page_hit_activation(&target, false), first.link);
            let second = hits.iter().find(|hit| hit.node != first.node).unwrap();
            assert!(
                click_target_for_hits(first, second, None).is_none(),
                "dragging to another link is not activation"
            );
        }
    }

    #[test]
    fn gopherus_pointer_duplicate_urls_keep_distinct_row_identities() {
        let mut doc = protocol_pointer_documents().remove(0);
        doc.lines[1] = doc.lines[0].clone();
        let mut cache = protocol_pointer_cache(doc);
        let hits = protocol_pointer_hits(&cache);
        assert_eq!(hits[0].link, hits[1].link);
        assert!(cache.hover(Some(&hits[1]), true));
        assert_eq!(cache.selected, Some(1));
        assert!(click_target_for_hits(&hits[0], &hits[1], None).is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires a private Wayland compositor for the native event-loop proxy"]
    async fn gopherus_pointer_native_hover_and_click_navigation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use winit::platform::wayland::EventLoopBuilderExtWayland;
        let mut builder = EventLoop::<AppEvent>::with_user_event();
        builder.with_any_thread(true);
        let event_loop = builder.build().unwrap();
        for mut document in protocol_pointer_documents() {
            // This case exercises outgoing Finger links through native input.
            // Local registration view controls have separate controller tests.
            document.lines.retain(|line| matches!(&line.link, Some(Link::OneShot(url)) if url.scheme == trust::oneshot::Scheme::Finger));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            for line in &mut document.lines {
                if let Some(Link::OneShot(url)) = &mut line.link {
                    url.host = "127.0.0.1".into();
                    url.port = listener.local_addr().unwrap().port();
                }
            }
            let browser =
                BrowserController::new(Handle::current(), || {}, CssSize::new(200.0, 400.0));
            let mut app = DesktopWindow::for_test(
                browser,
                Handle::current(),
                event_loop.create_proxy(),
                RendererPreference::Cpu,
                None,
            );
            app.tab
                .browser
                .open_internal_gemtext("about:pointer-test", b"Initial page".to_vec());
            app.tab.focus = FocusTarget::Page;
            let cache = protocol_pointer_cache(document);
            let hits: Vec<_> = protocol_pointer_hits(&cache).into_iter().filter(|hit| matches!(&hit.link, Some(Link::OneShot(url)) if url.scheme == trust::oneshot::Scheme::Finger)).collect();
            let first = &hits[0];
            let second = hits.iter().find(|hit| hit.node != first.node).unwrap();
            let point = CssPoint::new(second.rect.x + 2.0, second.rect.y + 2.0);
            app.scene = Some(protocol_pointer_scene(&cache));
            app.tab.protocol_page = Some(cache);

            // Exercise the same handler used by native motion and scene commits.
            app.protocol_pointer_selection = true;
            app.pointer_moved(None, point);
            assert_eq!(
                app.tab.protocol_page.as_ref().unwrap().selected,
                Some(second.node - 1)
            );
            assert_eq!(
                app.tab.link_preview,
                second.link.as_ref().unwrap().to_string()
            );
            assert!(app.handle_gopherus_key(&KeyInput {
                key: Key::ArrowUp,
                code: "ArrowUp".into(),
                location: 0,
                state: KeyState::Pressed,
                modifiers: Default::default(),
                repeat: false,
                composing: false,
            }));
            app.pointer_moved(None, point);
            assert_eq!(
                app.tab.protocol_page.as_ref().unwrap().selected,
                Some(first.node - 1)
            );
            assert_eq!(
                app.tab.link_preview,
                first.link.as_ref().unwrap().to_string()
            );

            app.protocol_pointer_selection = true;
            app.pointer_moved(None, CssPoint::new(first.rect.x + 2.0, first.rect.y + 2.0));
            app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
            app.pointer_moved(None, point);
            app.handle_pointer_button(ElementState::Released, MouseButton::Left);
            assert!(
                !app.tab.browser.snapshot().loading,
                "release on another row must not navigate"
            );

            app.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
            assert!(
                !app.tab.browser.snapshot().loading,
                "press alone must not navigate"
            );
            app.handle_pointer_button(ElementState::Released, MouseButton::Left);
            assert!(
                app.tab.browser.snapshot().loading,
                "native click must start the request without an HTML layout"
            );
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut query = [0; 5];
            tokio::time::timeout(Duration::from_secs(2), socket.read_exact(&mut query))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&query, b"bob\r\n");
            socket.write_all(b"Arrived\r\n").await.unwrap();
            socket.shutdown().await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while app.tab.browser.snapshot().loading {
                    app.tab.browser.process_async_events();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                app.tab.browser.current_page().unwrap().target(),
                second.link.as_ref().unwrap()
            );
        }
    }

    fn image_request(index: usize) -> trust::render::ImageRequest {
        let source = format!("https://images.example/{index}.png");
        trust::render::ImageRequest {
            handle: ImageHandle::for_source(&source),
            source,
        }
    }

    fn animated_gif_source(repeat: image::codecs::gif::Repeat) -> trust::img::GraphicalAnimation {
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new_with_speed(&mut bytes, 30);
            encoder.set_repeat(repeat).unwrap();
            for (color, delay) in [([255, 0, 0, 255], 20), ([0, 0, 255, 255], 30)] {
                encoder
                    .encode_frame(image::Frame::from_parts(
                        image::RgbaImage::from_pixel(1, 1, image::Rgba(color)),
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(delay, 1),
                    ))
                    .unwrap();
            }
        }
        trust::img::decode_graphical_image_for_source("https://e.test/a.gif", bytes)
            .unwrap()
            .animation
            .unwrap()
    }

    #[test]
    fn animation_player_obeys_frame_deadlines_and_stops_on_the_final_finite_frame() {
        let source = animated_gif_source(image::codecs::gif::Repeat::Finite(2));
        let mut animation = WorkerAnimation::new(source);
        let started = Instant::now();
        assert!(animation.activate(started).unwrap().is_none());
        assert_eq!(
            animation.deadline,
            Some(started + Duration::from_millis(20))
        );

        let second = animation
            .advance(started + Duration::from_millis(20))
            .unwrap()
            .unwrap();
        assert_eq!(&second.rgba[..4], &[0, 0, 255, 255]);
        assert_eq!(
            animation.deadline,
            Some(started + Duration::from_millis(50))
        );

        let restarted = animation
            .advance(started + Duration::from_millis(50))
            .unwrap()
            .unwrap();
        assert_eq!(&restarted.rgba[..4], &[255, 0, 0, 255]);
        animation
            .advance(started + Duration::from_millis(70))
            .unwrap()
            .unwrap();
        assert!(
            animation
                .advance(started + Duration::from_millis(100))
                .unwrap()
                .is_none()
        );
        assert!(animation.finished);
        assert!(animation.deadline.is_none());
    }

    #[test]
    fn inactive_animations_release_decoder_canvases_and_zero_delays_are_bounded() {
        let source = animated_gif_source(image::codecs::gif::Repeat::Finite(1));
        let mut animation = WorkerAnimation::new(source);
        animation.activate(Instant::now()).unwrap();
        assert!(animation.decoder.is_some());
        animation.deactivate();
        assert!(animation.decoder.is_none());
        assert!(animation.deadline.is_none());
        let restarted = animation.activate(Instant::now()).unwrap().unwrap();
        assert_eq!(&restarted.rgba[..4], &[255, 0, 0, 255]);
        assert!(animation.advance(Instant::now()).unwrap().is_some());
        assert!(animation.advance(Instant::now()).unwrap().is_none());
        assert!(
            animation.finished,
            "an aborted play must not consume the loop"
        );
        assert_eq!(
            animation_frame_delay(Duration::ZERO),
            MIN_ANIMATION_FRAME_DELAY
        );
        assert_eq!(
            animation_frame_delay(Duration::from_millis(125)),
            Duration::from_millis(125)
        );
    }

    #[test]
    fn compressed_animation_sources_have_a_bounded_lru() {
        let source = animated_gif_source(image::codecs::gif::Repeat::Infinite);
        let mut store = AnimationSourceStore::default();
        let mut evicted = Vec::new();
        for index in 0..=MAX_ANIMATION_SOURCES {
            evicted.extend(store.insert(ImageHandle(index as u64), source.clone()));
        }
        assert_eq!(store.entries.len(), MAX_ANIMATION_SOURCES);
        assert_eq!(evicted, vec![ImageHandle(0)]);
        assert!(!store.contains(ImageHandle(0)));
        assert!(store.contains(ImageHandle(MAX_ANIMATION_SOURCES as u64)));

        let images = ImageStore::default();
        let visible: HashSet<_> = (1..=MAX_ACTIVE_ANIMATIONS + 1)
            .map(|index| ImageHandle(index as u64))
            .collect();
        for handle in &visible {
            images.insert(
                *handle,
                ImageResource {
                    svg_source: None,
                    width: 1,
                    height: 1,
                    rgba: Arc::from([0, 0, 0, 255]),
                    has_alpha: false,
                },
            );
        }
        store.touch_visible(&visible);
        assert_eq!(
            store.bounded_active_handles(&visible, &images).len(),
            MAX_ACTIVE_ANIMATIONS
        );
    }

    #[test]
    fn desktop_image_scheduler_bounds_deduplicates_and_resets_requests() {
        let page = url::Url::parse("https://example.com/gallery").unwrap();
        let mut scheduler = ImageLoadScheduler::default();
        assert!(scheduler.reset(7, &page));
        let first_epoch = scheduler.epoch();
        for index in 0..20 {
            scheduler.enqueue(image_request(index));
            scheduler.enqueue(image_request(index));
        }

        let first = scheduler.take_ready(IMAGE_FETCH_CONCURRENCY, |_| false);
        assert_eq!(first.len(), IMAGE_FETCH_CONCURRENCY);
        assert_eq!(scheduler.pending.len(), 20, "queued and active are pending");
        assert!(scheduler.finish(first[0].handle, true));
        assert!(!scheduler.finish(first[0].handle, true));
        assert_eq!(scheduler.take_ready(1, |_| false).len(), 1);
        scheduler.enqueue(first[0].clone());
        assert_eq!(
            scheduler.pending.len(),
            19,
            "available images are not restarted"
        );

        let next = url::Url::parse("https://example.com/next").unwrap();
        assert!(scheduler.reset(7, &next));
        assert_ne!(scheduler.epoch(), first_epoch);
        assert!(scheduler.pending.is_empty());
        assert!(scheduler.failed.is_empty());
        assert!(scheduler.completed.is_empty());
    }

    #[test]
    fn evicted_images_wait_for_visibility_even_after_the_resident_set_forgets_them() {
        let mut scheduler = ImageLoadScheduler::default();
        let request = image_request(1);
        let handle = request.handle;
        assert!(scheduler.begin_decode(handle, false, false), "first load");
        scheduler.mark_cached(handle);
        scheduler.retry_evicted(handle);
        assert!(!scheduler.completed.contains(&handle));
        assert!(!scheduler.begin_decode(handle, true, false));
        assert!(scheduler.begin_decode(handle, true, true));
        scheduler.enqueue(request.clone());
        assert!(!scheduler.begin_decode(handle, true, true));
        assert!(scheduler.finish(handle, true));
        // Another tab can evict the pixels without changing this scheduler.
        assert!(!scheduler.begin_decode(handle, true, false));
        assert!(scheduler.begin_decode(handle, true, true));
        scheduler.enqueue(request);
        assert_eq!(scheduler.pending.len(), 1);
    }

    #[test]
    fn unstarted_lazy_images_leave_slots_for_ready_images() {
        let mut scheduler = ImageLoadScheduler::default();
        let deferred: HashSet<_> = (0..IMAGE_FETCH_CONCURRENCY)
            .map(|index| image_request(index).handle)
            .collect();
        for i in 0..2 * IMAGE_FETCH_CONCURRENCY {
            scheduler.enqueue(image_request(i));
        }
        let ready = scheduler.take_ready(IMAGE_FETCH_CONCURRENCY, |r| deferred.contains(&r.handle));
        assert_eq!(ready.len(), IMAGE_FETCH_CONCURRENCY);
        assert!(ready.iter().all(|r| !deferred.contains(&r.handle)));
        for request in ready {
            assert!(scheduler.finish(request.handle, true));
        }
        assert!(scheduler.pending.is_empty());
        scheduler.enqueue(image_request(0));
        assert_eq!(
            scheduler.take_ready(1, |_| false)[0].handle,
            image_request(0).handle
        );
    }

    #[test]
    fn retiring_a_document_stops_requests_without_erasing_available_images() {
        let page = url::Url::parse("https://example.com/gallery").unwrap();
        let mut scheduler = ImageLoadScheduler::default();
        assert!(scheduler.reset(7, &page));
        let available = image_request(1);
        let pending = image_request(2);
        scheduler.mark_cached(available.handle);
        scheduler.enqueue(pending.clone());
        let active_epoch = scheduler.epoch();

        assert!(scheduler.retire());
        assert_ne!(scheduler.epoch(), active_epoch);
        assert!(scheduler.pending.is_empty());
        assert!(scheduler.completed.contains(&available.handle));
        scheduler.enqueue(pending);
        assert!(scheduler.take_ready(1, |_| false).is_empty());
        assert!(
            !scheduler.reset(7, &page),
            "painting the frozen document must not reactivate its scheduler"
        );

        let next = url::Url::parse("https://example.com/next").unwrap();
        assert!(scheduler.reset(8, &next));
        scheduler.enqueue(image_request(3));
        assert_eq!(scheduler.take_ready(1, |_| false).len(), 1);
    }

    #[test]
    fn pending_navigation_keeps_the_last_complete_page_pixels() {
        let old = CssSize::new(800.0, 600.0);
        let resized = CssSize::new(1200.0, 700.0);
        assert!(may_reuse_page_layout(
            9, 9, 4, 5, old, resized, 1.0, 2.0, false, true, false,
        ));
        assert!(
            !may_reuse_page_layout(9, 10, 4, 5, old, resized, 1.0, 2.0, false, true, false),
            "a committed replacement has a new document identity"
        );
        assert!(
            may_reuse_page_layout(9, 9, 4, 5, old, resized, 1.0, 2.0, false, false, true),
            "a failed or stopped navigation keeps the retired page frozen"
        );
        assert!(
            !may_reuse_page_layout(9, 9, 4, 5, old, resized, 1.0, 2.0, false, false, false),
            "outside navigation, a stale static layout must reflow"
        );
    }

    #[test]
    fn cached_image_enters_available_state_only_once() {
        let page = url::Url::parse("https://example.com/").unwrap();
        let mut scheduler = ImageLoadScheduler::default();
        scheduler.reset(1, &page);
        let handle = image_request(1).handle;
        assert!(scheduler.mark_cached(handle));
        assert!(!scheduler.mark_cached(handle));
        scheduler.enqueue(image_request(1));
        assert!(scheduler.take_ready(1, |_| false).is_empty());
    }

    #[test]
    fn inline_svg_animation_is_available_in_each_presented_frame() {
        let mut scheduler = ImageLoadScheduler::default();
        let store = ImageStore::default();
        let mut sizes = trust::layout2::ImageSizes::new();
        let mut renderer = trust::render::vello_cpu::VelloCpuRenderer::new();
        for width in [4, 8, 12, 16, 20, 24, 28, 24, 20, 16, 12, 8, 4] {
            // Model path changes made by rAF: every snapshot gets a distinct
            // data URL but must paint its geometry immediately, with no
            // intermediate placeholder or delayed ImageLoaded event.
            let source = format!(
                "data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' width='32' height='16'><path d='M0 0H{width}V16H0Z' fill='blue'/></svg>"
            );
            let handle = ImageHandle::for_source(&source);
            let request = trust::render::ImageRequest { handle, source };
            scheduler
                .prepare_svg_data(&request, &store, &mut sizes)
                .unwrap()
                .unwrap();
            assert!(scheduler.completed.contains(&handle));
            assert!(scheduler.pending.is_empty());
            assert!(scheduler.take_ready(1, |_| false).is_empty());
            assert_eq!(sizes[&request.source], (32, 16));
            let scene = Scene {
                viewport: ViewportMetrics::from_physical(
                    PhysicalSize::new(32, 16),
                    ScaleFactor::default(),
                ),
                primitives: vec![DisplayCommand::Image {
                    rect: CssRect::new(0., 0., 32., 16.),
                    handle,
                    source_rect: None,
                    fit: trust::render::ImageFit::Fill,
                    sampling: trust::render::ImageSampling::Nearest,
                    clip: None,
                    node: 0,
                    link: None,
                }],
                controls: Vec::new(),
                content_viewport: CssRect::new(0., 0., 32., 16.),
                image_store: store.clone(),
                canvas_images: Default::default(),
                page_scroll_containers: Vec::new(),
                page_size: CssSize::new(32., 16.),
            };
            let frame = renderer.render_rgba(&scene).unwrap();
            for x in 0..32 {
                let expected = if x < width {
                    [0, 0, 255, 255]
                } else {
                    [0, 0, 0, 0]
                };
                assert_eq!(
                    &frame.pixels[(8 * 32 + x) * 4..][..4],
                    &expected,
                    "current SVG geometry must be ready before presenting width {width}"
                );
            }
        }
        let external = image_request(1);
        assert!(
            scheduler
                .prepare_svg_data(&external, &store, &mut sizes)
                .is_none()
        );
        scheduler.enqueue(external);
        assert_eq!(
            scheduler.take_ready(1, |_| false).len(),
            1,
            "network images stay asynchronous"
        );
        let broken = trust::render::ImageRequest {
            handle: ImageHandle(123),
            source: "data:image/svg+xml,<svg>".into(),
        };
        assert!(
            scheduler
                .prepare_svg_data(&broken, &store, &mut sizes)
                .unwrap()
                .is_err()
        );
        assert!(scheduler.failed.contains(&broken.handle));
        assert!(!store.contains(broken.handle));
    }

    #[test]
    fn pending_images_keep_replaced_geometry_until_available_or_broken() {
        let pending = image_request(1);
        let available = image_request(2);
        let broken = image_request(3);
        let mut decoded = trust::layout2::ImageSizes::new();
        decoded.insert(available.source.clone(), (640, 480));
        let failed = HashSet::from([broken.handle]);
        let sources = vec![
            pending.source.clone(),
            available.source.clone(),
            broken.source.clone(),
        ];

        let sizes = image_sizes_for_layout(&decoded, &failed, &sources);

        assert_eq!(sizes.get(&pending.source), Some(&PENDING_IMAGE_SIZE));
        assert_eq!(sizes.get(&available.source), Some(&(640, 480)));
        assert_eq!(sizes.get(&broken.source), None);
    }

    #[test]
    fn lazy_images_without_decoded_dimensions_load_when_near_the_viewport() {
        // HTML #lazy-loading-attributes observes the element, including its
        // alt-text fallback box; a painted image is not a prerequisite.
        let base = url::Url::parse("https://example.test/gallery").unwrap();
        let mut dom = trust::dom::Dom::parse_document(
            r#"<style>body { margin: 0 } img { display: block }</style>
            <img loading="lazy" src="near.jpg" alt="Near image">
            <img loading="lazy" src="near.jpg" alt="Same source">
            <div style="height: 5000px"></div>
            <img loading="lazy" src="far.jpg" alt="Far image">
            <img loading="lazy" src="fixed.jpg" alt="Fixed image"
                 style="position: fixed; top: 0; left: 0">"#,
        );
        dom.set_doc_url(Some(base.clone()));
        dom.set_viewport_px(800.0, 600.0);
        let rendered = trust::http::render_arena(
            &dom,
            &base,
            trust::layout2::Viewport::new(800.0, 600.0),
            1.0,
            None,
            &Default::default(),
        );
        assert_eq!(rendered.deferred_images.len(), 4);
        let near = ImageHandle::for_source("https://example.test/near.jpg");
        let mut painted = HashSet::new();
        collect_visible_image_handles(
            &rendered.layout.paint.primitives,
            CssRect::new(0.0, 0.0, 800.0, 600.0),
            &mut painted,
        );
        assert!(
            !painted.contains(&near),
            "the pending image paints alt text"
        );
        let (document, layout) = DesktopPageAdapter::from_rendered(base, rendered);
        let viewport = CssSize::new(800.0, 600.0);
        let page = PageLayoutCache {
            generation: 1,
            revision: 1,
            rendered_revision: 1,
            viewport,
            device_pixel_ratio: 1.0,
            frozen: false,
            document,
            layout,
            scroll_offsets: HashMap::new(),
        };
        for (scroll, expected) in [
            (0.0, vec!["fixed.jpg", "near.jpg"]),
            (4800.0, vec!["far.jpg", "fixed.jpg"]),
        ] {
            let (requests, visible) =
                scheduled_page_images(&page, CssPoint::new(0.0, scroll), viewport, None);
            let mut sources: Vec<_> = requests
                .iter()
                .map(|request| request.source.rsplit('/').next().unwrap())
                .collect();
            sources.sort_unstable();
            assert_eq!(sources, expected);
            assert_eq!(visible.len(), expected.len());
            assert!(
                requests
                    .iter()
                    .all(|request| visible.contains(&request.handle))
            );
        }
    }

    #[test]
    fn lazy_visibility_applies_nested_transforms_and_skips_far_images() {
        let near = image_request(1).handle;
        let far = image_request(2).handle;
        let commands = vec![
            trust::render::DisplayCommand::PushTransform(trust::render::Affine2d::translate(
                0.0, -800.0,
            )),
            trust::render::DisplayCommand::Image {
                rect: CssRect::new(0.0, 900.0, 100.0, 100.0),
                handle: near,
                source_rect: None,
                fit: trust::render::ImageFit::Contain,
                sampling: trust::render::ImageSampling::Smooth,
                clip: None,
                node: 1,
                link: None,
            },
            trust::render::DisplayCommand::PopTransform,
            trust::render::DisplayCommand::Image {
                rect: CssRect::new(0.0, 5_000.0, 100.0, 100.0),
                handle: far,
                source_rect: None,
                fit: trust::render::ImageFit::Contain,
                sampling: trust::render::ImageSampling::Smooth,
                clip: None,
                node: 2,
                link: None,
            },
        ];
        let mut visible = HashSet::new();
        collect_visible_image_handles(
            &commands,
            CssRect::new(0.0, 0.0, 800.0, 1_800.0),
            &mut visible,
        );
        assert!(visible.contains(&near));
        assert!(!visible.contains(&far));
    }
}
