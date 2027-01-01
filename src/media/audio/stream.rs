//! Media Capture from DOM Elements §captureStream and Web Audio
//! §MediaStreamAudioDestinationNode. One producer, independent readers.
//! Capture after rate processing, before element volume or local mute.
//! A slow reader skips to recent data. Neither a slow reader nor a
//! suspended context can make a real-time producer wait for space.

use super::Format;
use crate::webaudio::bus::Bus;
use crate::webaudio::resample::Stream;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Samples {
    data: VecDeque<f32>,
    written: u64,
    format: Option<Format>,
    generation: u64,
}

struct Source {
    samples: Mutex<Samples>,
    // The same flag used by the player for later range responses.
    opaque: Arc<AtomicBool>,
    protected: AtomicBool,
}

#[derive(Clone)]
pub(crate) struct Feed(Arc<Source>);

impl Feed {
    pub(crate) fn new(opaque: Arc<AtomicBool>) -> Self {
        Self(Arc::new(Source {
            samples: Mutex::default(),
            opaque,
            protected: AtomicBool::new(false),
        }))
    }

    pub(crate) fn push(&self, format: Format, values: &[f32]) {
        if Arc::strong_count(&self.0) == 1
            || !(1..=768_000).contains(&format.rate)
            || !(1..=32).contains(&format.channels)
        {
            return;
        }
        let Ok(mut ring) = self.0.samples.try_lock() else {
            return;
        };
        if ring.format != Some(format) {
            ring.generation = ring.generation.wrapping_add(1);
            ring.data.clear();
            ring.format = Some(format);
        }
        let channels = usize::from(format.channels);
        // Bound scheduling skew to 100ms and absolute frame storage to
        // 16k frames. Every update ends on a complete channel group.
        let capacity = (format.rate as usize / 10).clamp(256, 16_384) * channels;
        let n = values.len() / channels * channels;
        ring.written = ring.written.wrapping_add(n as u64);
        let n_kept = n.min(capacity);
        let discard = (ring.data.len() + n_kept).saturating_sub(capacity);
        ring.data.drain(..discard);
        if self.0.opaque.load(Ordering::Acquire) || self.0.protected.load(Ordering::Acquire) {
            let len = ring.data.len() + n_kept;
            ring.data.resize(len, 0.);
        } else {
            ring.data.extend(&values[n - n_kept..n]);
        }
    }

    pub(crate) fn reset(&self) {
        let mut ring = self.0.samples.lock().unwrap_or_else(|e| e.into_inner());
        ring.data.clear();
        ring.generation = ring.generation.wrapping_add(1);
    }

    #[cfg(linux_cdm_host)]
    pub(crate) fn protect(&self) {
        self.0.protected.store(true, Ordering::Release);
    }
}

// Both states stop active processing. A muted or disabled track can
// become active again. Ending a track is permanent.
const SILENT: u64 = 1;
const ENDED: u64 = 2;

#[derive(Clone)]
pub(crate) struct Track {
    pub(crate) feed: Feed,
    gate: Arc<AtomicU64>,
}

impl Track {
    pub(crate) fn new(feed: Feed) -> Self {
        Self {
            feed,
            gate: Arc::default(),
        }
    }

    pub(crate) fn update(&self, enabled: bool, ended: bool) {
        let flags = if ended {
            ENDED
        } else if !enabled {
            SILENT
        } else {
            0
        };
        let previous = self.gate.load(Ordering::Acquire);
        if previous & 3 != flags && previous & ENDED == 0 {
            self.gate
                .store((previous & !3).wrapping_add(4) | flags, Ordering::Release);
        }
    }

    pub(crate) fn format(&self) -> Option<Format> {
        self.feed.0.samples.lock().ok()?.format
    }
}

pub(crate) struct Reader {
    track: Track,
    cursor: u64,
    generation: u64,
    gate: u64,
    samples: Vec<f32>,
    converter: Option<Stream>,
    target_rate: f32,
    reserve_seconds: f32,
    wait_seconds: f32,
}

impl Reader {
    pub(crate) fn new(track: Track) -> Self {
        let ring = track
            .feed
            .0
            .samples
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cursor = ring.written;
        let generation = ring.generation;
        drop(ring);
        let gate = track.gate.load(Ordering::Acquire);
        Self {
            track,
            cursor,
            generation,
            gate,
            samples: Vec::new(),
            converter: None,
            target_rate: 0.,
            reserve_seconds: 0.,
            wait_seconds: 0.,
        }
    }

    // Media devices and audio contexts run on independent clocks and
    // commonly wake in 10 ms bursts. A synchronous caller needs no lead.
    pub(crate) fn realtime(track: Track) -> Self {
        Self {
            reserve_seconds: 0.015,
            ..Self::new(track)
        }
    }

    pub(crate) fn render(&mut self, rate: f32, frames: usize, out: &mut Bus) -> bool {
        let gate = self.track.gate.load(Ordering::Acquire);
        // Web Audio §AudioNode, actively processing. The distinction
        // matters to downstream processors: an inactive source supplies
        // no input channels to an AudioWorklet, even with buffered data.
        if gate & (ENDED | SILENT) != 0 {
            out.reset(1, frames);
            return false;
        }
        let source = &self.track.feed.0;
        let Ok(ring) = source.samples.try_lock() else {
            out.reset(1, frames);
            return true;
        };
        let Some(format) = ring.format else {
            out.reset(1, frames);
            return true;
        };
        let channels = usize::from(format.channels);
        out.reset(channels, frames);
        if gate != self.gate || source.opaque.load(Ordering::Acquire) {
            self.gate = gate;
            self.cursor = ring.written;
            self.converter = None;
            self.target_rate = 0.;
            return true;
        }
        let first = ring.written.saturating_sub(ring.data.len() as u64);
        if self.cursor < first || self.generation != ring.generation || self.target_rate != rate {
            self.cursor = self.cursor.max(first);
            self.generation = ring.generation;
            self.target_rate = rate;
            self.wait_seconds = self.reserve_seconds;
            self.converter = (format.rate as f32 != rate)
                .then(|| Stream::new(f64::from(format.rate), f64::from(rate), channels));
        }
        let mut count = self.converter.as_ref().map_or(frames, |c| c.needed(frames)) * channels;
        let available = ring.written.saturating_sub(self.cursor) as usize;
        let reserve = ((format.rate as f32 * self.reserve_seconds) as usize) * channels;
        // Keep a small lead on the consumer's clock. Limit the wait as
        // well as the sample count so even a short sound is delivered.
        if self.wait_seconds > 0. && available < count + reserve {
            if available != 0 {
                self.wait_seconds -= frames as f32 / rate;
            }
            return true;
        }
        self.wait_seconds = 0.;
        // Jump to recent data after a long pause. Retain the same lead
        // across an overrun instead of immediately underrunning again.
        if available > (count + reserve).saturating_mul(2).max(channels * 2048) {
            if let Some(c) = &mut self.converter {
                *c = Stream::new(f64::from(format.rate), f64::from(rate), channels);
                count = c.needed(frames) * channels;
            }
            self.cursor = ring
                .written
                .saturating_sub((count + reserve) as u64)
                .max(first);
        }
        let take = (ring.written - self.cursor).min(count as u64) as usize;
        let index = (self.cursor - first) as usize;
        self.samples.clear();
        self.samples
            .extend(ring.data.range(index..index + take).copied());
        self.samples.resize(count, 0.);
        self.cursor += take as u64;
        drop(ring);
        if let Some(c) = &mut self.converter {
            c.push(&self.samples);
            c.produce(out);
        } else {
            for ch in 0..channels {
                for (dest, src) in out
                    .channel_mut(ch)
                    .iter_mut()
                    .zip(self.samples.iter().skip(ch).step_by(channels))
                {
                    *dest = *src;
                }
            }
        }
        // A completely empty quantum drains the filter. Prime again
        // after a suspension instead of emitting alternating gaps.
        if take == 0 && count > 0 && self.reserve_seconds > 0. {
            self.target_rate = 0.;
            self.converter = None;
        }
        // Also gate after processing, including the resampler tail.
        let current = self.track.gate.load(Ordering::Acquire);
        if current != gate || source.opaque.load(Ordering::Acquire) {
            out.reset(channels, frames);
            self.converter = None;
            self.target_rate = 0.;
            if current & (ENDED | SILENT) != 0 {
                out.reset(1, frames);
                return false;
            }
        }
        true
    }
}

// HTML's live MediaStream output. Each element has a cursor of its own,
// with independent gain. Device setup is off the page actor. A headless
// page with no Web Audio tap needs no output thread.
const OUTPUT: Format = Format {
    rate: 48_000,
    channels: 2,
};

struct Mix {
    tracks: Vec<Reader>,
    item: Bus,
    sum: Bus,
}

struct Playout {
    mix: Mutex<Mix>,
    gain: std::sync::atomic::AtomicU32,
}

impl super::Render for Playout {
    fn render(&self, out: &mut [f32]) -> usize {
        let frames = out.len() / 2;
        let gain = f32::from_bits(self.gain.load(Ordering::Acquire));
        out.fill(0.);
        if let Ok(mut mix) = self.mix.try_lock() {
            let Mix { tracks, item, sum } = &mut *mix;
            sum.reset(2, frames);
            for reader in tracks {
                if reader.render(OUTPUT.rate as f32, frames, item) {
                    sum.mix_from(item, crate::webaudio::bus::Interpretation::Speakers);
                }
            }
            for (i, pair) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                pair[0] = sum.channel(0)[i] * gain;
                pair[1] = sum.channel(1)[i] * gain;
            }
        }
        frames
    }
}

pub(crate) struct Output {
    pub(crate) context: u64,
    pub(crate) mute: super::Mute,
    render: Arc<Playout>,
    device: Arc<std::sync::OnceLock<super::Output>>,
    ids: Vec<u64>,
}

impl Output {
    pub(crate) fn new(
        context: u64,
        mute: super::Mute,
        tap: Option<&super::Tap>,
        silent: bool,
    ) -> Self {
        let render = Arc::new(Playout {
            mix: Mutex::new(Mix {
                tracks: Vec::new(),
                item: Bus::default(),
                sum: Bus::default(),
            }),
            gain: Default::default(),
        });
        let mut out = Self {
            context,
            mute,
            render,
            device: Arc::default(),
            ids: Vec::new(),
        };
        if let Some(tap) = tap {
            out.redirect(tap);
        } else if !silent {
            let weak = Arc::downgrade(&out.device);
            let render = out.mute.gate(out.render.clone());
            let _ = std::thread::Builder::new()
                .name("trust-stream-audio".into())
                .spawn(move || {
                    if weak.strong_count() != 0
                        && let Ok(device) = super::Output::open(OUTPUT, render)
                        && let Some(target) = weak.upgrade()
                    {
                        device.set_paused(false);
                        let _ = target.set(device);
                    }
                });
        }
        out
    }
    pub(crate) fn redirect(&mut self, tap: &super::Tap) {
        self.device = Arc::default();
        let output = super::Output::tap(OUTPUT, self.render.clone(), tap, 0);
        output.set_paused(false);
        let _ = self.device.set(output);
    }
    pub(crate) fn configure(
        &mut self,
        ids: Vec<u64>,
        gain: f32,
        lookup: impl Fn(u64) -> Option<Track>,
    ) {
        self.render
            .gain
            .store(gain.clamp(0., 1.).to_bits(), Ordering::Release);
        if self.ids != ids {
            let tracks = ids
                .iter()
                .filter_map(|&id| lookup(id))
                .map(Reader::realtime)
                .collect();
            self.render
                .mix
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .tracks = tracks;
            self.ids = ids;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_capture_readers_do_not_steal_samples_or_replay_muted_data() {
        let opaque = Arc::new(AtomicBool::new(false));
        let feed = Feed::new(opaque.clone());
        let a = Track::new(feed.clone());
        let b = Track::new(feed.clone());
        let mut first = Reader::new(a.clone());
        let mut other = Reader::new(b.clone());
        let mut out = Bus::default();
        let format = Format {
            rate: 48000,
            channels: 2,
        };
        feed.push(format, &[1., -1., 0.5, -0.5]);
        assert!(first.render(48000., 2, &mut out));
        assert_eq!(out.channel(0), &[1., 0.5]);
        assert!(other.render(48000., 2, &mut out));
        assert_eq!(out.channel(1), &[-1., -0.5]);
        a.update(false, false);
        feed.push(format, &[0.6; 4]);
        assert!(!first.render(48000., 2, &mut out));
        assert_eq!(out.channels(), 1);
        assert!(out.is_silent());
        assert!(other.render(48000., 2, &mut out));
        assert_eq!(out.channel(1), &[0.6; 2]);
        a.update(true, false);
        assert!(first.render(48000., 2, &mut out));
        assert!(out.is_silent());
        feed.push(format, &[0.3; 1024]);
        assert!(first.render(44100., 128, &mut out));
        assert!(!out.is_silent());
        opaque.store(true, Ordering::Release);
        assert!(first.render(44100., 128, &mut out));
        assert!(out.is_silent(), "resampler history must also be silenced");
        b.update(false, true);
        assert!(!other.render(48000., 2, &mut out));
        assert_eq!(out.channels(), 1);
        assert!(out.is_silent());
    }

    #[test]
    fn stream_capture_inactive_tracks_release_worklet_inputs_even_without_a_feed_lock() {
        let feed = Feed::new(Arc::default());
        let track = Track::new(feed.clone());
        let mut reader = Reader::new(track.clone());
        let mut out = Bus::default();
        let format = Format {
            rate: 48000,
            channels: 2,
        };
        feed.push(format, &[0.75; 1024]);
        assert!(reader.render(32000., 128, &mut out));
        assert!(!out.is_silent());
        track.update(false, false);
        {
            let _writing = feed.0.samples.lock().unwrap();
            assert!(!reader.render(32000., 128, &mut out));
            assert_eq!(out.channels(), 1);
            assert!(out.is_silent());
        }
        track.update(true, false);
        assert!(reader.render(32000., 128, &mut out));
        assert!(out.is_silent(), "no buffered audio across a disable");
        feed.push(format, &[0.25; 1024]);
        assert!(reader.render(32000., 128, &mut out));
        assert!(!out.is_silent());
        track.update(false, true);
        track.update(true, false);
        assert!(!reader.render(32000., 128, &mut out));
    }

    #[test]
    fn stream_capture_realtime_readers_bridge_clock_skew_and_drain_after_suspension() {
        let format = Format {
            rate: 48_000,
            channels: 2,
        };
        for rate in [32_000, 44_100, 48_000, 96_000] {
            let feed = Feed::new(Arc::default());
            let mut reader = Reader::realtime(Track::new(feed.clone()));
            let mut out = Bus::default();
            let mut started = false;
            let (mut produced, mut rendered) = (0, 0);
            // Independent 10 ms device periods with producer wakes a
            // quantum early or late. The clocks agree in the long run.
            for tick in 0..35 {
                let shift = [0, 128, 0, -128][tick % 4];
                if tick < 30 {
                    while produced < (tick as i32 + 1) * 480 + shift {
                        feed.push(format, &[0.5; 256]);
                        produced += 128;
                    }
                }
                while rendered < (tick + 1) * rate / 100 {
                    assert!(reader.render(rate as f32, 128, &mut out));
                    started |= !out.is_silent();
                    if started && tick < 30 {
                        assert!(out.channel(0).iter().all(|x| *x > 0.1), "gap at {rate}Hz");
                    }
                    rendered += 128;
                }
                if tick == 2 {
                    assert!(started, "delayed start at {rate}Hz");
                }
            }
            assert!(out.is_silent(), "suspended producer at {rate}Hz");
        }
    }

    #[test]
    fn stream_capture_realtime_short_sound_survives_preroll_and_an_idle_source() {
        let feed = Feed::new(Arc::default());
        let mut reader = Reader::realtime(Track::new(feed.clone()));
        let format = Format {
            rate: 48_000,
            channels: 1,
        };
        let mut out = Bus::default();
        for _ in 0..2 {
            feed.push(format, &[0.25; 32]);
            let mut frames = 0;
            for _ in 0..12 {
                reader.render(48_000., 128, &mut out);
                frames += out.channel(0).iter().filter(|f| **f == 0.25).count();
            }
            assert_eq!(frames, 32);
            assert!(out.is_silent());
        }
    }

    #[test]
    fn stream_capture_slow_reader_discards_history_and_survives_format_changes() {
        let feed = Feed::new(Arc::default());
        let mut r = Reader::new(Track::new(feed.clone()));
        let mut out = Bus::default();
        let format = Format {
            rate: 48000,
            channels: 1,
        };
        feed.push(format, &vec![0.1; 48000]);
        feed.push(format, &[0.5; 128]);
        assert!(feed.0.samples.lock().unwrap().data.len() <= 4800);
        r.render(48000., 128, &mut out);
        assert_eq!(out.channel(0), &[0.5; 128]);
        let format = Format {
            rate: 24000,
            channels: 2,
        };
        feed.push(format, &[0.4; 4096]);
        r.render(48000., 128, &mut out);
        assert_eq!(out.channels(), 2);
        assert!(out.channel(1)[100] > 0.35);
        feed.reset();
        r.render(48000., 128, &mut out);
        assert!(out.is_silent());
    }
}
