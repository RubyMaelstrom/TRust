//! The video half of playback: decoded frames wait in a short queue and a
//! presenter thread publishes each one to the element's [`VideoSurface`]
//! when the clock reaches it, dropping frames that are already late (HTML
//! #playing-the-media-resource; the counts feed
//! `getVideoPlaybackQuality()`). Firefox's VideoSink works the same way.
//!
//! Frontends read surfaces at paint time: a surface holds the frame to show
//! now, with a serial that changes whenever the frame does, and a waker
//! asks the frontend to repaint.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::Duration;

use super::clock::Clock;
use crate::media::Micros;
use crate::media::frame::VideoFrame;

/// The frame a video element shows now.
pub struct VideoSurface {
    id: u64,
    state: Mutex<SurfaceState>,
    capture: OnceLock<Mutex<Option<FrameListener>>>,
}

#[derive(Default)]
struct SurfaceState {
    frame: Option<Arc<VideoFrame>>,
    serial: u64,
}

type FrameListener = Arc<dyn Fn() + Send + Sync>;
type Waker = Arc<dyn Fn(u64) + Send + Sync>;

fn registry() -> &'static Mutex<HashMap<u64, Weak<VideoSurface>>> {
    static SURFACES: OnceLock<Mutex<HashMap<u64, Weak<VideoSurface>>>> = OnceLock::new();
    SURFACES.get_or_init(Default::default)
}

fn waker() -> &'static Mutex<Option<Waker>> {
    static WAKER: OnceLock<Mutex<Option<Waker>>> = OnceLock::new();
    WAKER.get_or_init(Default::default)
}

/// Install the frontend's repaint request, called with a surface id
/// whenever that surface shows a new frame (from a media thread).
pub fn set_frame_waker(waker_fn: impl Fn(u64) + Send + Sync + 'static) {
    *waker().lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(waker_fn));
}

/// The surface with `id`, while its player exists.
pub fn surface(id: u64) -> Option<Arc<VideoSurface>> {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .and_then(Weak::upgrade)
}

impl VideoSurface {
    pub(crate) fn new() -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let surface = Arc::new(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            state: Mutex::default(),
            capture: OnceLock::new(),
        });
        let mut surfaces = registry().lock().unwrap_or_else(|e| e.into_inner());
        surfaces.retain(|_, weak| weak.strong_count() > 0);
        surfaces.insert(surface.id, Arc::downgrade(&surface));
        surface
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// The frame to show and its serial.
    pub fn current(&self) -> Option<(Arc<VideoFrame>, u64)> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.frame.clone().map(|frame| (frame, state.serial))
    }

    pub fn serial(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).serial
    }

    /// Notify an observing media stream only when a new picture is
    /// published. Ordinary players do not acquire another mutex.
    pub(crate) fn watch_capture(&self, listener: Option<FrameListener>) {
        *self
            .capture
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = listener;
    }

    pub(crate) fn show_capture(&self, frame: Arc<VideoFrame>) {
        self.publish(frame);
        self.notify();
    }

    /// Show `frame` as a player would (tests of the presentation paths).
    #[cfg(test)]
    pub(crate) fn show_for_test(&self, frame: VideoFrame) {
        self.publish(Arc::new(frame));
        self.notify();
    }

    // Publish the frame and update its timing under the same queue
    // lock. Wake arbitrary frontend code only after releasing that lock.
    fn publish(&self, frame: Arc<VideoFrame>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.frame = Some(frame);
        state.serial += 1;
    }

    fn notify(&self) {
        if let Some(watch) = self.capture.get() {
            let notify = watch.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(notify) = notify {
                notify();
            }
        }
        let waker = waker().lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(waker) = waker {
            waker(self.id);
        }
    }

    /// Show nothing (a new load: HTML shows the poster or nothing until
    /// the first frame of the new resource).
    pub(crate) fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.frame.take().is_some() {
            state.serial += 1;
        }
    }
}

impl Drop for VideoSurface {
    fn drop(&mut self) {
        let mut surfaces = registry().lock().unwrap_or_else(|e| e.into_inner());
        if surfaces
            .get(&self.id)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            surfaces.remove(&self.id);
        }
    }
}

struct Queue {
    frames: VecDeque<Arc<VideoFrame>>,
    /// Seeking: the latest frame at or before the target so far.
    seek_target: Option<Micros>,
    seek_candidate: Option<Arc<VideoFrame>>,
    /// The frame for the seek target has been found and shown.
    seek_ready: bool,
    end_of_stream: bool,
    /// The end of the last frame shown (its pts plus duration).
    presented_until: Option<Micros>,
    /// No frame has been shown since the last flush.
    first_pending: bool,
    capacity: usize,
}

pub(super) struct VideoBuffer {
    pub state: super::ReadyState,
    pub drained: bool,
    /// Without a queued successor the system clock must stop at the
    /// end of the current frame until the decoder reports data or EOF.
    pub boundary: Option<Micros>,
}

impl VideoBuffer {
    /// HTML #ready-states. Do not report a network underflow for the
    /// handoff of an already buffered successor to the decoder. Keep the
    /// clock limit at the displayed picture until that handoff completes.
    pub(super) fn readiness(&self, pending: bool, submitted_until: Micros) -> super::ReadyState {
        use super::ReadyState::*;
        if self.state == CurrentData
            && pending
            && self.boundary.is_some_and(|end| submitted_until > end)
        {
            FutureData
        } else {
            self.state
        }
    }
}

pub(crate) struct VideoSink {
    queue: Mutex<Queue>,
    changed: Condvar,
    pub(crate) surface: Arc<VideoSurface>,
    clock: Arc<Clock>,
    stop: AtomicBool,
    presented: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
    need_data: Arc<(Mutex<bool>, Condvar)>,
}

impl VideoSink {
    /// `counters` are the presented and dropped frame counts the player
    /// reports (HTML getVideoPlaybackQuality).
    pub(crate) fn new(
        clock: Arc<Clock>,
        surface: Arc<VideoSurface>,
        need_data: Arc<(Mutex<bool>, Condvar)>,
        counters: (Arc<AtomicU64>, Arc<AtomicU64>),
    ) -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(Queue {
                frames: VecDeque::new(),
                seek_target: None,
                seek_candidate: None,
                seek_ready: false,
                end_of_stream: false,
                presented_until: None,
                first_pending: true,
                capacity: 6,
            }),
            changed: Condvar::new(),
            surface,
            clock,
            stop: AtomicBool::new(false),
            presented: counters.0,
            dropped: counters.1,
            need_data,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wake the presenter (clock started, stopped or jumped).
    pub(crate) fn poke(&self) {
        self.changed.notify_all();
    }

    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.changed.notify_all();
    }

    pub(super) fn wake_control(&self) {
        let (flag, condvar) = &*self.need_data;
        *flag.lock().unwrap_or_else(|e| e.into_inner()) = true;
        condvar.notify_all();
    }

    /// Queue a decoded frame, waiting while the queue is full. Returns
    /// false when the sink stopped or `generation` became stale.
    pub(crate) fn push(&self, frame: VideoFrame, generation: &AtomicU64, expected: u64) -> bool {
        let frame = Arc::new(frame);
        let mut queue = self.lock();
        // A frame decoded before a seek (decoders with frame threads or
        // reordering still hold some when it starts) must neither stand for
        // the seek's target nor play after it. The control thread advances
        // the generation before `flush`, so under the lock this is final.
        if generation.load(Ordering::Acquire) != expected {
            return false;
        }
        // Large pictures get a shorter queue.
        queue.capacity = if u64::from(frame.width) * u64::from(frame.height) > 1920 * 1088 {
            3
        } else {
            6
        };
        if let Some(target) = queue.seek_target {
            // HTML #seeking and MSE "presentation interval": a coded
            // frame covers [pts, pts + duration). Commit that picture
            // now, even if the next segment has not arrived. Keep a
            // candidate for unknown durations and gaps between frames.
            let shown = if frame.pts <= target {
                if frame.pts.saturating_add(frame.duration.max(1)) <= target {
                    queue.seek_candidate = Some(frame);
                    return true;
                }
                queue.seek_candidate = None;
                frame.clone()
            } else {
                queue.seek_candidate.take().unwrap_or_else(|| frame.clone())
            };
            // The first successor belongs to the same transaction.
            // A wakeup between showing the candidate and enqueuing that
            // successor would transiently expose a gap on a sparse track.
            if !Arc::ptr_eq(&shown, &frame) {
                queue.frames.push_back(frame);
            }
            queue.seek_target = None;
            queue.seek_ready = true;
            queue.presented_until = Some(shown.pts.saturating_add(shown.duration.max(1)));
            queue.first_pending = false;
            self.surface.publish(shown);
            self.presented.fetch_add(1, Ordering::Relaxed);
            drop(queue);
            self.surface.notify();
            self.changed.notify_all();
            self.wake_control();
            return true;
        }
        while queue.frames.len() >= queue.capacity {
            if self.stop.load(Ordering::Acquire) || generation.load(Ordering::Acquire) != expected {
                return false;
            }
            queue = self
                .changed
                .wait_timeout(queue, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if generation.load(Ordering::Acquire) != expected {
            return false;
        }
        queue.frames.push_back(frame);
        drop(queue);
        self.changed.notify_all();
        // The control thread re-evaluates the ready state as frames arrive.
        self.wake_control();
        true
    }

    /// The decoder delivered everything of generation `expected`; an end
    /// reached before a seek says nothing about the stream after it.
    pub(crate) fn set_end_of_stream(&self, generation: &AtomicU64, expected: u64) {
        let mut queue = self.lock();
        if generation.load(Ordering::Acquire) != expected {
            return;
        }
        queue.end_of_stream = true;
        // A seek at or beyond the final frame shows its last candidate.
        let mut notify = false;
        if queue.seek_target.take().is_some() {
            if let Some(candidate) = queue.seek_candidate.take() {
                queue.presented_until =
                    Some(candidate.pts.saturating_add(candidate.duration.max(1)));
                queue.first_pending = false;
                self.surface.publish(candidate);
                self.presented.fetch_add(1, Ordering::Relaxed);
                notify = true;
            }
            queue.seek_ready = true;
        }
        drop(queue);
        if notify {
            self.surface.notify();
        }
        self.changed.notify_all();
        self.wake_control();
    }

    /// Start a seek (or a fresh start) at `target`: drop queued frames and
    /// keep the frame for the target when it is decoded.
    pub(crate) fn flush(&self, target: Option<Micros>) {
        let mut queue = self.lock();
        queue.frames.clear();
        queue.seek_target = target;
        queue.seek_candidate = None;
        queue.seek_ready = target.is_none();
        queue.end_of_stream = false;
        queue.presented_until = None;
        queue.first_pending = true;
        drop(queue);
        self.changed.notify_all();
    }

    /// Whether the frame for the last seek target is showing.
    pub(crate) fn seek_ready(&self) -> bool {
        let queue = self.lock();
        queue.seek_ready
    }

    /// HTML #ready-states. Displaying a frame transfers the unplayed
    /// part of its duration out of the queue. Sample both together, so
    /// that this handoff cannot manufacture a transient underflow.
    pub(super) fn buffer(&self, now: Micros) -> VideoBuffer {
        use super::ReadyState::*;
        let queue = self.lock();
        let empty = queue.frames.is_empty();
        let drained = queue.end_of_stream && empty;
        let boundary = if empty && !drained {
            queue.presented_until
        } else {
            None
        };
        let state = if queue.presented_until.is_none() && !drained {
            Metadata
        } else if queue.end_of_stream || queue.frames.len() + 1 >= queue.capacity {
            EnoughData
        } else if boundary.is_some_and(|until| until <= now) {
            CurrentData
        } else {
            FutureData
        };
        VideoBuffer {
            state,
            drained,
            boundary,
        }
    }

    /// The presenter: publish frames as the clock reaches them.
    pub(crate) fn run(self: Arc<Self>) {
        let mut queue = self.lock();
        loop {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            let running = self.clock.running();
            // Show the first frame of a load or seek at once, even paused
            // (the "first frame" browsers display under preload).
            if queue.first_pending
                && queue.seek_target.is_none()
                && let Some(frame) = queue.frames.pop_front()
            {
                queue.first_pending = false;
                queue.presented_until = Some(frame.pts.saturating_add(frame.duration.max(1)));
                self.surface.publish(frame);
                drop(queue);
                self.surface.notify();
                self.presented.fetch_add(1, Ordering::Relaxed);
                self.wake_control();
                queue = self.lock();
                continue;
            }
            if !running || queue.frames.is_empty() {
                queue = self.changed.wait(queue).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let now = self.clock.now();
            // Drop frames whose successor is already due.
            while queue.frames.len() >= 2 && queue.frames[1].pts <= now {
                queue.frames.pop_front();
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            let next = queue.frames[0].pts;
            if next <= now {
                let frame = queue.frames.pop_front().expect("non-empty");
                queue.presented_until = Some(frame.pts.saturating_add(frame.duration.max(1)));
                let low = queue.frames.len() < queue.capacity / 2 + 1;
                self.surface.publish(frame);
                drop(queue);
                self.surface.notify();
                self.presented.fetch_add(1, Ordering::Relaxed);
                if low {
                    self.wake_control();
                }
                self.changed.notify_all();
                queue = self.lock();
                continue;
            }
            // Sleep until the next frame is due (in real time at the
            // current rate), re-checking at least every 50 ms in case the
            // clock moved.
            let rate = self.clock.rate().max(0.01);
            let wait = Duration::from_micros((next.saturating_sub(now) as f64 / rate) as u64)
                .min(Duration::from_millis(50));
            queue = self
                .changed
                .wait_timeout(queue, wait.max(Duration::from_micros(500)))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}
