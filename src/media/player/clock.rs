//! The media clock: the current playback position (HTML #current-playback-position)
//! as the sinks see it.
//!
//! With audio the clock follows what has been heard (Firefox's
//! AudioSinkWrapper: never lead the audible audio, never run backwards);
//! without audio it follows the system's monotonic clock scaled by the
//! playback rate.

use std::sync::Mutex;
use std::time::Instant;

use super::audio_sink::AudioSink;
use crate::media::Micros;

enum Source {
    /// Media time from heard audio.
    Audio(std::sync::Arc<AudioSink>),
    /// Media time `media` at `instant`, advancing at `rate`.
    System { instant: Instant, media: Micros },
}

struct State {
    source: Source,
    rate: f64,
    running: bool,
    /// The last value reported, for monotonicity until the next reset.
    last: Micros,
    /// The last position reachable without new data.
    limit: Option<Micros>,
}

pub(crate) struct Clock {
    state: Mutex<State>,
}

impl Clock {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                source: Source::System {
                    instant: Instant::now(),
                    media: 0,
                },
                rate: 1.0,
                running: false,
                last: 0,
                limit: None,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Follow `sink` from now on.
    pub(crate) fn use_audio(&self, sink: std::sync::Arc<AudioSink>) {
        let mut state = self.lock();
        state.source = Source::Audio(sink);
    }

    /// Follow the system clock from now on.
    pub(crate) fn use_system(&self) {
        let mut state = self.lock();
        let media = state.last;
        state.source = Source::System {
            instant: Instant::now(),
            media,
        };
    }

    fn raw(state: &State, now: Instant) -> Micros {
        if !state.running {
            return state.last;
        }
        let value = match &state.source {
            Source::Audio(sink) => sink.media_time(now).unwrap_or(state.last),
            Source::System { instant, media } => {
                let elapsed = now.saturating_duration_since(*instant).as_secs_f64();
                media.saturating_add((elapsed * state.rate * 1_000_000.0) as Micros)
            }
        };
        value.min(state.limit.unwrap_or(Micros::MAX))
    }

    /// The current playback position.
    pub(crate) fn now(&self) -> Micros {
        let mut state = self.lock();
        let value = Self::raw(&state, Instant::now());
        // Never run backwards between resets.
        if value > state.last {
            state.last = value;
        }
        state.last
    }

    /// Start or stop the clock (the sinks start and stop their output).
    pub(crate) fn set_running(&self, running: bool) {
        let mut state = self.lock();
        if state.running == running {
            return;
        }
        let now = Instant::now();
        let value = Self::raw(&state, now).max(state.last);
        state.last = value;
        if let Source::System { instant, media } = &mut state.source {
            *instant = now;
            *media = value;
        }
        state.running = running;
    }

    pub(crate) fn running(&self) -> bool {
        self.lock().running
    }

    /// Stop exactly at the end of the buffered interval, even between
    /// control-thread wakeups. When extending that interval discard any
    /// wall time spent waiting for the next frame.
    pub(crate) fn set_limit(&self, limit: Option<Micros>) {
        let mut state = self.lock();
        if state.limit == limit {
            return;
        }
        if state.limit.is_some() {
            let now = Instant::now();
            let value = Self::raw(&state, now).max(state.last);
            state.last = value;
            if let Source::System { instant, media } = &mut state.source {
                *instant = now;
                *media = value;
            }
        }
        state.limit = limit;
    }

    pub(crate) fn set_rate(&self, rate: f64) {
        let mut state = self.lock();
        let now = Instant::now();
        let value = Self::raw(&state, now).max(state.last);
        state.last = value;
        if let Source::System { instant, media } = &mut state.source {
            *instant = now;
            *media = value;
        }
        state.rate = rate;
    }

    pub(crate) fn rate(&self) -> f64 {
        self.lock().rate
    }

    /// Jump to `time` (a completed seek, or the start of playback).
    pub(crate) fn reset(&self, time: Micros) {
        let mut state = self.lock();
        state.last = time;
        if let Source::System { instant, media } = &mut state.source {
            *instant = Instant::now();
            *media = time;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_clock_extreme_rate_saturates_and_can_seek_back() {
        let clock = Clock::new();
        clock.reset(50);
        clock.set_rate(f64::MAX);
        clock.set_running(true);
        let state = clock.lock();
        assert_eq!(
            Clock::raw(&state, Instant::now() + std::time::Duration::from_secs(1)),
            Micros::MAX
        );
        drop(state);
        clock.set_running(false);
        clock.set_rate(1.);
        clock.reset(100);
        assert_eq!(clock.now(), 100);
    }

    #[test]
    fn system_clock_runs_scales_and_resets() {
        let clock = Clock::new();
        assert_eq!(clock.now(), 0);
        clock.set_running(true);
        std::thread::sleep(std::time::Duration::from_millis(50));
        let first = clock.now();
        assert!((40_000..200_000).contains(&first), "{first}");
        clock.set_rate(2.0);
        std::thread::sleep(std::time::Duration::from_millis(50));
        let second = clock.now();
        assert!(second - first >= 80_000, "{first} {second}");
        clock.set_running(false);
        let paused = clock.now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(clock.now(), paused);
        clock.reset(5_000_000);
        assert_eq!(clock.now(), 5_000_000);
        clock.set_limit(Some(5_000_000));
        clock.set_running(true);
        let stalled = clock.now();
        assert!(stalled - 5_000_000 < 5_000);
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(clock.now(), stalled);
        clock.set_limit(None);
        let state = clock.lock();
        let Source::System { instant, .. } = state.source else {
            unreachable!()
        };
        let resumed = Clock::raw(&state, instant + std::time::Duration::from_millis(10));
        assert_eq!(resumed - stalled, 20_000);
    }
}
