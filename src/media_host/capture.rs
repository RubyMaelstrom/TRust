//! W3C Media Capture from DOM Elements (c69833453). Keep a single immutable
//! sample per capture track. Canvas captures share straight-alpha paint
//! pixels, decoded video shares its original frame until it is replaced.
//! Never alias a live decoder surface into a consumer: a subsequent range
//! response can change its response taint, and a paused consumer must hold
//! only its last permitted frame.
use super::*;
use crate::media::audio::stream as audio;
use crate::media::frame::VideoFrame;
use crate::media::player::VideoSurface;
use crate::render::{CanvasImage, ImageHandle, ImageResource};
use std::sync::atomic::{AtomicBool, Ordering};
use trust_js::embed::WeakHandle;

#[derive(Clone)]
enum Frame {
    Canvas(Arc<CanvasImage>),
    Video(Arc<VideoFrame>),
    Black(u32, u32, Arc<CanvasImage>),
}

impl Frame {
    fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Canvas(c) => (c.image.width, c.image.height),
            Self::Video(v) => (v.display_width, v.display_height),
            Self::Black(w, h, _) => (*w, *h),
        }
    }

    fn black(&self) -> Self {
        let (w, h) = self.dimensions();
        let image = ImageResource {
            svg_source: None,
            width: 1,
            height: 1,
            has_alpha: false,
            rgba: Arc::from([0, 0, 0, 255]),
        };
        Self::Black(
            w,
            h,
            Arc::new(CanvasImage::new(ImageHandle::for_canvas(), 0, image)),
        )
    }

    fn bitmap(&self, raw: bool) -> Option<crate::canvas::Bitmap> {
        use crate::canvas::{Bitmap, Format};
        match self {
            Self::Canvas(c) => Bitmap::from_samples(
                c.image.width,
                c.image.height,
                Format::default(),
                c.image.rgba.to_vec(),
                false,
            ),
            Self::Video(v) => super::super::image_bitmap_host::video(v, raw),
            Self::Black(w, h, _) => Bitmap::new(*w, *h, Format::default(), false),
        }
    }
}

struct Track {
    owner: WeakHandle,
    node: usize,
    previous: Option<(u64, u64)>,
    sample: Option<Frame>,
}
struct View {
    frame: Frame,
    surface: Option<Arc<VideoSurface>>,
    revision: u64,
}

#[derive(Default)]
pub(super) struct Capture {
    audio: HashMap<u64, (WeakHandle, audio::Track)>,
    outputs: HashMap<usize, audio::Output>,
    tracks: HashMap<u64, Track>,
    views: HashMap<usize, View>,
    next: u64,
    revision: u64,
}

impl Capture {
    #[cfg(test)]
    pub(super) fn track_count(&self) -> usize {
        self.tracks.len() + self.audio.len()
    }

    pub(super) fn audio(&self, id: u64) -> Option<audio::Track> {
        self.audio.get(&id).map(|(_, track)| track.clone())
    }
    pub(super) fn redirect(&mut self, node: usize, tap: &crate::media::audio::Tap) {
        if let Some(output) = self.outputs.get_mut(&node) {
            output.redirect(tap);
        }
    }
    pub(super) fn apply_mutes(&self, muted: &impl Fn(usize, u64) -> bool) {
        for (&node, output) in &self.outputs {
            output.mute.set(muted(node, output.context));
        }
    }
    pub(super) fn sweep(&mut self) {
        self.audio.retain(|_, (token, track)| {
            if !token.is_cleared() {
                return true;
            }
            track.update(false, true);
            false
        });
        self.tracks.retain(|_, t| !t.owner.is_cleared());
    }
    pub(super) fn release(&mut self, gone: &impl Fn(usize) -> bool) {
        self.outputs.retain(|&node, _| !gone(node));
        self.tracks.retain(|_, t| !gone(t.node));
        self.views.retain(|&node, _| !gone(node));
    }
    pub(super) fn active(&self) -> bool {
        !self.tracks.is_empty() || !self.views.is_empty() || !self.outputs.is_empty()
    }
    pub(super) fn bitmap(&self, node: usize, raw: bool) -> Option<crate::canvas::Bitmap> {
        self.views.get(&node)?.frame.bitmap(raw)
    }

    fn present(&mut self, dom: &mut crate::dom::Dom, node: usize, frame: Frame, poster: bool) {
        let mut p = dom.media_presentation(node).unwrap_or(MediaPresentation {
            natural: None,
            surface: 0,
            show_poster: poster,
            controls: None,
        });
        p.natural = Some(frame.dimensions());
        p.show_poster = poster;
        let old = self.views.remove(&node);
        let surface = match &frame {
            Frame::Canvas(canvas) | Frame::Black(_, _, canvas) => {
                dom.set_stream_canvas(node, Some(canvas));
                p.surface = 0;
                None
            }
            Frame::Video(picture) => {
                dom.set_stream_canvas(node, None);
                let surface = old
                    .and_then(|v| v.surface)
                    .unwrap_or_else(VideoSurface::new);
                surface.show_capture(picture.clone());
                p.surface = surface.id();
                Some(surface)
            }
        };
        self.revision = self.revision.wrapping_add(1);
        self.views.insert(
            node,
            View {
                frame,
                surface,
                revision: self.revision,
            },
        );
        dom.set_media_presentation(node, Some(p));
    }
}

pub(super) struct Watch {
    sender: Arc<std::sync::Mutex<TrustJsTaskSender>>,
    pending: Arc<AtomicBool>,
    enabled: bool,
}

impl Watch {
    pub(super) fn new(sender: Arc<std::sync::Mutex<TrustJsTaskSender>>) -> Self {
        Self {
            sender,
            pending: Arc::default(),
            enabled: false,
        }
    }
    pub(super) fn acknowledge(&self) {
        self.pending.store(false, Ordering::Release);
    }
    fn set(&mut self, id: u64, player: &Player, enabled: bool) {
        if enabled == self.enabled {
            return;
        }
        self.enabled = enabled;
        let surface = player.surface();
        if !enabled {
            surface.watch_capture(None);
            return;
        }
        // One outstanding host task per element, regardless of how many
        // outputs share this stream or frames the decoder presents.
        let sender = self.sender.clone();
        let pending = self.pending.clone();
        surface.watch_capture(Some(Arc::new(move || {
            if !pending.swap(true, Ordering::AcqRel)
                && let Ok(sender) = sender.lock()
            {
                let _ = sender.send(TrustJsHostTask::Media {
                    id,
                    task: MediaTask::Frame,
                });
            }
        })));
    }
}

pub(super) fn output<'s>(ctx: &mut Ctx<'s>, node: usize, ids: &str, gain: f64) {
    let dom = host_dom(ctx);
    let dom = dom.borrow();
    if !dom.is_media_element(node) {
        return;
    }
    let Some(state) = ctx.host_mut::<HostState>() else {
        return;
    };
    if ids.is_empty() {
        state.media.capture.outputs.remove(&node);
        return;
    }
    let ids: Vec<u64> = ids.split(',').filter_map(|s| s.parse().ok()).collect();
    let context = super::super::node_window_context(state, &dom, node).unwrap_or(0);
    let muted = state.audio_muted_at(node, context);
    let host = &mut state.media;
    let tap = host.taps.get(&node);
    let capture = &mut host.capture;
    let output = capture.outputs.entry(node).or_insert_with(|| {
        audio::Output::new(
            context,
            crate::media::audio::Mute::new(muted),
            tap,
            host.silent,
        )
    });
    output.configure(ids, gain as f32, |id| {
        capture.audio.get(&id).map(|(_, t)| t.clone())
    });
}

pub(super) fn control<'s>(
    ctx: &mut Ctx<'s>,
    node: usize,
    id: u64,
    op: &str,
    a: &Value<'s>,
    b: &Value<'s>,
) -> Value<'s> {
    let dom = host_dom(ctx);
    let mut dom = dom.borrow_mut();
    let open = matches!(op, "captureOpen" | "captureAudioOpen");
    let owner = open.then(|| super::super::hold_weakly(ctx, a));
    let Some(state) = ctx.host_mut::<HostState>() else {
        return Value::Undefined;
    };
    let host = &mut state.media;
    if op == "captureAudioOpen" {
        let feed = match b.as_num_opt().unwrap_or(-1.) as i32 {
            1 => host.capture.audio(id).map(|track| track.feed),
            2 => Some(audio::Feed::new(Arc::default())),
            _ => host
                .players
                .get(&id)
                .filter(|entry| entry.node == node)
                .map(|entry| {
                    let taint = match &entry.taint {
                        Taint::Http(flag) => flag.clone(),
                        Taint::Clean => Arc::default(),
                        #[cfg(linux_cdm_host)]
                        Taint::Protected => Arc::new(AtomicBool::new(true)),
                    };
                    entry.player.capture_audio(taint)
                }),
        };
        let Some(feed) = feed else {
            return Value::Num(0.);
        };
        let Some(owner) = owner else {
            return Value::Undefined;
        };
        host.capture.next += 1;
        let key = host.capture.next;
        host.capture
            .audio
            .insert(key, (owner, audio::Track::new(feed)));
        return Value::Num(key as f64);
    }
    if op == "captureAudioState" {
        if let Some(track) = host.capture.audio(id) {
            track.update(
                matches!(a.kind(), ValueKind::Bool(true)),
                matches!(b.kind(), ValueKind::Bool(true)),
            );
        }
        return Value::Undefined;
    }
    if op == "captureAudioSettings" {
        let Some(format) = host.capture.audio(id).and_then(|t| t.format()) else {
            return Value::Undefined;
        };
        drop(dom);
        return ctx.make_array(vec![
            Value::Num(f64::from(format.rate)),
            Value::Num(f64::from(format.channels)),
        ]);
    }
    if op == "captureObserve" {
        if let Some(entry) = host.players.get_mut(&id).filter(|e| e.node == node) {
            entry
                .watch
                .set(id, &entry.player, matches!(a.kind(), ValueKind::Bool(true)));
        }
        return Value::Undefined;
    }
    if op == "captureClean" {
        return Value::Bool(
            host.players
                .get(&id)
                .is_some_and(|e| e.node == node && !e.taint.opaque())
                || host.capture.views.contains_key(&node),
        );
    }
    let capture = &mut host.capture;
    if op == "captureClose" {
        capture.outputs.remove(&node);
        if capture.views.remove(&node).is_some() {
            dom.set_stream_canvas(node, None);
            dom.set_media_presentation(node, None);
        }
        return Value::Undefined;
    }
    if op == "captureShow" {
        if dom.tag_name(node) != Some("video") {
            return Value::Undefined;
        }
        let Some(mut frame) = capture.tracks.get(&id).and_then(|t| t.sample.clone()) else {
            return Value::Undefined;
        };
        if matches!(a.kind(), ValueKind::Bool(true)) {
            frame = frame.black();
        }
        capture.present(
            &mut dom,
            node,
            frame,
            matches!(b.kind(), ValueKind::Bool(true)),
        );
        return Value::Undefined;
    }
    if let Some(owner) = owner {
        let previous = dom.canvases.borrow().get(&node).map(|c| c.capture_key());
        capture.next += 1;
        let id = capture.next;
        capture.tracks.insert(
            id,
            Track {
                owner,
                node,
                previous,
                sample: None,
            },
        );
        return Value::Num(id as f64);
    }
    let Some(t) = capture.tracks.get_mut(&id).filter(|t| t.node == node) else {
        return Value::Undefined;
    };
    if op == "captureStop" {
        capture.tracks.remove(&id);
        return Value::Undefined;
    }
    if op != "captureSample" {
        return Value::Undefined;
    }
    let requested = matches!(a.kind(), ValueKind::Bool(true));
    let sample = if dom.canvas_size(node).is_some() {
        let mut canvases = dom.canvases.borrow_mut();
        let Some(canvas) = canvases.get_mut(&node) else {
            return Value::Num(0.);
        };
        // Test origin cleanliness on every paint, also while manual
        // capture has not requested the next frame.
        let key = canvas.capture_key();
        let changed = t.previous.replace(key) != Some(key);
        if !canvas.origin_clean {
            return Value::Num(-1.);
        }
        if !changed || !requested {
            return Value::Num(0.);
        }
        let Some(c) = canvas.image() else {
            return Value::Num(0.);
        };
        // A source and a frozen first frame must never share the same
        // image handle after the source is repainted.
        Frame::Canvas(Arc::new(CanvasImage::new(
            ImageHandle::for_canvas(),
            c.generation,
            c.image,
        )))
    } else if let Some(entry) = host.players.values().find(|e| e.node == node) {
        let surface = entry.player.surface();
        let Some((frame, serial)) = surface.current() else {
            return Value::Num(0.);
        };
        if entry.taint.opaque() {
            return Value::Num(-1.);
        }
        let key = (surface.id(), serial);
        if !requested || t.previous.replace(key) == Some(key) {
            return Value::Num(0.);
        }
        Frame::Video(frame)
    } else if let Some(v) = capture.views.get(&node) {
        let key = (0, v.revision);
        if !requested || t.previous.replace(key) == Some(key) {
            return Value::Num(0.);
        }
        v.frame.clone()
    } else {
        return Value::Num(0.);
    };
    let (w, h) = sample.dimensions();
    t.sample = Some(sample);
    drop(dom);
    ctx.make_array(vec![Value::Num(w as f64), Value::Num(h as f64)])
}
