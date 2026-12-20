//! Playback scenarios over the media fixtures with silent audio output.

use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use super::*;
use crate::media::demux::MemorySource;

fn fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/fixtures/media")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn open(name: &str) -> (Player, Receiver<Event>) {
    let (sender, receiver) = channel();
    let sender = std::sync::Mutex::new(sender);
    let player = Player::new(
        Input::Resource {
            source: Box::new(MemorySource::new(fixture(name))),
            hint: None,
        },
        Options {
            audio: AudioMode::Silent,
        },
        move |event| {
            let _ = sender.lock().unwrap().send(event);
        },
    );
    (player, receiver)
}

/// Wait for the first event matching `predicate`, collecting the others.
fn wait_for(
    events: &Receiver<Event>,
    seen: &mut Vec<Event>,
    timeout: Duration,
    predicate: impl Fn(&Event) -> bool,
) -> Event {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(remaining) {
            Ok(event) if predicate(&event) => return event,
            Ok(event) => seen.push(event),
            Err(_) => panic!("timed out; saw {seen:?}"),
        }
    }
}

#[test]
fn loads_metadata_and_shows_the_first_frame_paused() {
    let (player, events) = open("av1_mp3.mp4");
    let mut seen = Vec::new();
    let metadata = wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
        matches!(e, Event::Metadata { .. })
    });
    let Event::Metadata {
        duration,
        seekable,
        tracks,
        video_size,
    } = metadata
    else {
        unreachable!()
    };
    assert_eq!(duration, Some(1_000_000));
    assert!(seekable);
    assert_eq!(video_size, Some((96, 64)));
    assert_eq!(tracks.len(), 2);
    assert!(tracks.iter().all(|t| t.active));
    wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
        *e == Event::ReadyState(ReadyState::EnoughData)
    });
    let (frame, _) = player
        .surface()
        .current()
        .expect("first frame shown while paused");
    assert_eq!(frame.pts, 0);
    assert_eq!(player.current_time(), 0);
}

#[test]
fn plays_to_the_end_in_real_time() {
    let (player, events) = open("av1_mp3.mp4");
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
        *e == Event::ReadyState(ReadyState::EnoughData)
    });
    let started = Instant::now();
    player.play();
    wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
        *e == Event::Ended
    });
    let elapsed = started.elapsed();
    // One second of media, played in real time.
    assert!(
        elapsed >= Duration::from_millis(850) && elapsed < Duration::from_millis(2500),
        "{elapsed:?}"
    );
    let time = player.current_time();
    assert!((950_000..=1_100_000).contains(&time), "{time}");
    let (frame, _) = player.surface().current().unwrap();
    assert_eq!(frame.pts, 900_000);
    let quality = player.quality();
    assert!(quality.presented >= 8, "{quality:?}");
}

#[test]
fn seeks_land_accurately() {
    let (player, events) = open("av1_mp3.mp4");
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
        *e == Event::ReadyState(ReadyState::EnoughData)
    });
    player.seek(750_000, false);
    let done = wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
        matches!(e, Event::SeekDone(_))
    });
    assert_eq!(done, Event::SeekDone(750_000));
    // The frame at 0.75 s is the one presented from 0.7 s.
    let (frame, _) = player.surface().current().unwrap();
    assert_eq!(frame.pts, 700_000);
    assert_eq!(player.current_time(), 750_000);
    // A fast seek lands on the keyframe at or before the target.
    player.seek(800_000, true);
    let done = wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
        matches!(e, Event::SeekDone(_))
    });
    assert_eq!(done, Event::SeekDone(500_000));
}

#[test]
fn playing_audio_can_loop_after_a_seek_to_the_end() {
    use crate::media::container::Capabilities;
    for name in ["vorbis.ogg", "opus.ogg"] {
        // Vorbis is bundled. Opus depends on an available OS decoder.
        if name == "opus.ogg"
            && !Registry::get().decodes(&crate::media::codec::parse("opus").unwrap())
        {
            continue;
        }
        let (player, events) = open(name);
        let mut seen = Vec::new();
        wait_for(&events, &mut seen, Duration::from_secs(6), |e| {
            *e == Event::ReadyState(ReadyState::EnoughData)
        });
        let end = player.duration().unwrap();
        player.play();
        player.seek(end, false);
        wait_for(&events, &mut seen, Duration::from_secs(6), |e| {
            *e == Event::Ended
        });
        assert!(seen.contains(&Event::SeekDone(end)), "{name}: {seen:?}");
        assert_eq!(player.current_time(), end);
        player.seek(0, false);
        wait_for(&events, &mut seen, Duration::from_secs(6), |e| {
            *e == Event::SeekDone(0)
        });
        wait_for(
            &events,
            &mut seen,
            Duration::from_secs(6),
            |e| matches!(e, Event::Time(t) if *t > 0 && *t < end),
        );
        assert!(
            !seen.iter().any(|e| matches!(e, Event::Error(..))),
            "{name}: {seen:?}"
        );
    }
}

#[test]
fn paused_seek_reaches_end_without_playing_audio_padding() {
    for name in ["av1_mp3.mp4", "av1.mp4"] {
        let (player, events) = open(name);
        let mut seen = Vec::new();
        wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
            *e == Event::ReadyState(ReadyState::EnoughData)
        });
        let end = player.duration().unwrap();
        player.seek(end, false);
        wait_for(&events, &mut seen, Duration::from_secs(6), |e| {
            *e == Event::Ended
        });
        assert!(seen.contains(&Event::SeekDone(end)));
        assert_eq!(player.current_time(), end);
        assert_eq!(player.ready_state(), ReadyState::CurrentData);
        player.seek(200_000, false);
        wait_for(&events, &mut seen, Duration::from_secs(6), |e| {
            matches!(
                e,
                Event::ReadyState(ReadyState::FutureData | ReadyState::EnoughData)
            )
        });
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(player.current_time(), 200_000);
        assert!(!seen.contains(&Event::Waiting));
    }
}

#[test]
fn double_rate_plays_twice_as_fast() {
    let (player, events) = open("av1_mp3.mp4");
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
        *e == Event::ReadyState(ReadyState::EnoughData)
    });
    player.set_rate(2.0, true);
    let started = Instant::now();
    player.play();
    wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
        *e == Event::Ended
    });
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(400) && elapsed < Duration::from_millis(1400),
        "{elapsed:?}"
    );
}

#[test]
fn audio_only_and_video_only_resources_play() {
    for name in ["sine.mp3", "av1.mp4"] {
        let (player, events) = open(name);
        let mut seen = Vec::new();
        wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
            matches!(e, Event::ReadyState(ReadyState::EnoughData))
        });
        player.play();
        wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
            *e == Event::Ended
        });
        let time = player.current_time();
        assert!((900_000..=1_200_000).contains(&time), "{name}: {time}");
    }
}

#[test]
fn unusable_resources_report_src_not_supported() {
    let (sender, receiver) = channel();
    let sender = std::sync::Mutex::new(sender);
    let _player = Player::new(
        Input::Resource {
            source: Box::new(MemorySource::new(b"<html>not media</html>".to_vec())),
            hint: None,
        },
        Options {
            audio: AudioMode::Silent,
        },
        move |event| {
            let _ = sender.lock().unwrap().send(event);
        },
    );
    let mut seen = Vec::new();
    let error = wait_for(&receiver, &mut seen, Duration::from_secs(5), |e| {
        matches!(e, Event::Error(..))
    });
    assert!(matches!(error, Event::Error(ErrorKind::SrcNotSupported, _)));
}

#[test]
fn frames_and_ends_from_before_a_seek_do_not_stand_for_it() {
    // HTML #seeking: the frame shown when a seek completes is the one for
    // the new position. Decoders with frame threads still hold frames of
    // the old position when it starts, and the old stream's end may be
    // reported after it; neither may satisfy the seek.
    use crate::media::frame::{Layout, Plane, VideoFrame};
    use crate::media::track::ColorInfo;
    let frame = |pts| VideoFrame {
        pts,
        duration: 100_000,
        width: 2,
        height: 2,
        display_width: 2,
        display_height: 2,
        bit_depth: 8,
        layout: Layout::Monochrome,
        color: ColorInfo {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            full_range: false,
        },
        planes: vec![Plane::u8(vec![16; 4], 2, 2, 2)],
    };
    let surface = VideoSurface::new();
    let sink = VideoSink::new(
        Arc::new(Clock::new()),
        Arc::clone(&surface),
        Arc::new((Mutex::new(false), Condvar::new())),
        (Arc::default(), Arc::default()),
    );
    let generation = AtomicU64::new(1);
    sink.flush(Some(750_000));
    // The old stream's last frame and end arrive after the seek started.
    assert!(
        !sink.push(frame(800_000), &generation, 0),
        "a stale frame is refused"
    );
    sink.set_end_of_stream(&generation, 0);
    assert!(!sink.seek_ready(), "a stale end does not finish the seek");
    // The new stream decodes from the keyframe before the target.
    for pts in [500_000, 600_000, 700_000, 800_000] {
        assert!(sink.push(frame(pts), &generation, 1));
    }
    assert!(sink.seek_ready());
    assert_eq!(surface.current().unwrap().0.pts, 700_000);
    // An exact coded frame boundary belongs to the following picture.
    // Its duration is the original packet's even when output is delayed.
    let mut timings = FrameDurations::default();
    timings.remember(200_000, 80_000);
    timings.remember(140_000, 60_000);
    sink.flush(Some(200_000));
    assert!(sink.push(timings.apply(frame(140_000)), &generation, 1));
    assert!(!sink.seek_ready());
    assert!(sink.push(timings.apply(frame(200_000)), &generation, 1));
    assert!(sink.seek_ready());
    assert_eq!(surface.current().unwrap().0.pts, 200_000);
    assert_eq!(sink.buffer(230_000).boundary, Some(280_000));
    sink.flush(Some(299_999));
    assert!(sink.push(frame(200_000), &generation, 1));
    assert!(sink.seek_ready(), "a covering frame needs no successor");
    // The displayed frame is still usable even when there is no
    // queued successor. Only its boundary can cause an underflow.
    sink.flush(Some(0));
    assert!(sink.push(frame(10_000), &generation, 1));
    assert_eq!(sink.buffer(90_000).state, ReadyState::FutureData);
    let last = sink.buffer(110_000);
    assert_eq!(last.boundary, Some(110_000));
    assert_eq!(last.state, ReadyState::CurrentData);
    // No transient waiting event while a known successor is still
    // being decoded. A dropped packet cannot invent future data.
    assert_eq!(last.readiness(true, 210_000), ReadyState::FutureData);
    assert_eq!(last.readiness(true, 110_000), ReadyState::CurrentData);
    assert_eq!(last.readiness(false, 210_000), ReadyState::CurrentData);
    assert_eq!(last.boundary, Some(110_000));
    assert!(sink.push(frame(110_000), &generation, 1));
    assert_eq!(sink.buffer(110_000).state, ReadyState::FutureData);
    assert!(sink.buffer(110_000).boundary.is_none());
}

#[test]
fn cue_deadline_waits_for_playback_then_fires_once_and_can_be_replaced() {
    let (player, events) = open("av1_mp3.mp4");
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
        *e == Event::ReadyState(ReadyState::EnoughData)
    });
    player.set_cue_deadline(Some(0));
    player.set_cue_deadline(Some(40_000));
    player.set_cue_deadline(None);
    player.set_cue_deadline(Some(90_000));
    player.play();
    wait_for(&events, &mut seen, Duration::from_secs(10), |e| {
        *e == Event::Ended
    });
    let times: Vec<_> = seen
        .iter()
        .filter_map(|e| match e {
            Event::Cue(t) => Some(*t),
            _ => None,
        })
        .collect();
    assert!(matches!(&times[..], [t] if *t >= 90_000), "{times:?}");
}

#[test]
fn paused_video_only_seek_prerolls_more_than_one_packet_queue() {
    // One small independently-decodable frame repeated on a longer
    // timeline. The demuxer always seeks to the first frame. The decoder
    // consumes several queues of packets with no presentation to wake
    // the control loop. No audio sink, playback timer or interaction.
    let (player, receiver) =
        synthetic_video(2_000_000, 20_000, Arc::new(AtomicUsize::new(usize::MAX)));
    let mut seen = Vec::new();
    wait_for(&receiver, &mut seen, Duration::from_secs(10), |e| {
        matches!(
            e,
            Event::ReadyState(ReadyState::FutureData | ReadyState::EnoughData)
        )
    });
    for target in [1_605_000, 825_000, 1_905_000] {
        player.seek(target, false);
        wait_for(&receiver, &mut seen, Duration::from_secs(10), |e| {
            *e == Event::SeekDone(target)
        });
        let frame = player.surface().current().unwrap().0;
        assert_eq!(frame.pts, target / 20_000 * 20_000);
    }
}

fn synthetic_video(
    duration: Micros,
    frame_duration: Micros,
    available: Arc<AtomicUsize>,
) -> (Player, Receiver<Event>) {
    struct SyntheticVideo {
        tracks: Vec<TrackInfo>,
        sample: Packet,
        position: Micros,
        duration: Micros,
        frame_duration: Micros,
        available: Arc<AtomicUsize>,
    }
    impl Demuxer for SyntheticVideo {
        fn tracks(&self) -> &[TrackInfo] {
            &self.tracks
        }
        fn duration(&self) -> Option<Micros> {
            Some(self.duration)
        }
        fn seekable(&self) -> bool {
            true
        }
        fn seek(&mut self, time: Micros) -> Result<Micros, demux::Error> {
            if time > self.duration {
                return Err(demux::Error::Malformed("missing seek target".into()));
            }
            self.position = 0;
            Ok(0)
        }
        fn read(&mut self, _: u32) -> Result<Option<Packet>, demux::Error> {
            if self.position >= self.duration {
                return Ok(None);
            }
            if self.position as usize >= self.available.load(Ordering::Acquire) {
                return Err(demux::Error::Pending);
            }
            let mut packet = self.sample.clone();
            packet.pts = self.position;
            packet.dts = self.position;
            packet.duration = self.frame_duration;
            self.position += packet.duration;
            Ok(Some(packet))
        }
    }
    let mut source = demux::open(Box::new(MemorySource::new(fixture("av1.mp4"))), None).unwrap();
    let tracks = source.tracks().to_vec();
    let sample = source.read(tracks[0].id).unwrap().unwrap();
    assert!(sample.keyframe);
    let (sender, receiver) = channel();
    let player = Player::new(
        Input::Demuxer(Box::new(SyntheticVideo {
            tracks,
            sample,
            position: 0,
            duration,
            frame_duration,
            available,
        })),
        Options {
            audio: AudioMode::Silent,
        },
        move |event| {
            let _ = sender.send(event);
        },
    );
    (player, receiver)
}

#[test]
fn a_terminal_seek_error_does_not_also_complete_the_seek() {
    let (player, receiver) =
        synthetic_video(400_000, 400_000, Arc::new(AtomicUsize::new(usize::MAX)));
    let mut seen = Vec::new();
    wait_for(&receiver, &mut seen, Duration::from_secs(6), |e| {
        *e == Event::ReadyState(ReadyState::EnoughData)
    });
    player.seek(400_001, false);
    wait_for(&receiver, &mut seen, Duration::from_secs(6), |e| {
        matches!(e, Event::Error(..))
    });
    assert_eq!(
        receiver.recv_timeout(Duration::from_secs(6)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn a_single_frame_plays_its_full_interval_then_loses_future_data() {
    let (player, receiver) =
        synthetic_video(400_000, 400_000, Arc::new(AtomicUsize::new(usize::MAX)));
    let mut seen = Vec::new();
    player.set_rate(0., true);
    player.play();
    wait_for(&receiver, &mut seen, Duration::from_secs(10), |e| {
        *e == Event::ReadyState(ReadyState::EnoughData)
    });
    assert!(!seen.contains(&Event::Waiting), "{seen:?}");
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(player.current_time(), 0);
    player.set_rate(1., true);
    let start = Instant::now();
    wait_for(&receiver, &mut seen, Duration::from_secs(3), |e| {
        *e == Event::Ended
    });
    assert!(start.elapsed() >= Duration::from_millis(350));
    assert_eq!(player.current_time(), 400_000);
    assert_eq!(player.ready_state(), ReadyState::CurrentData);
    assert!(!seen.contains(&Event::Waiting), "{seen:?}");
}

#[test]
fn video_exhaustion_holds_the_clock_and_resumes_once_on_new_data() {
    let available = Arc::new(AtomicUsize::new(600_000));
    let (player, events) = synthetic_video(1_200_000, 20_000, Arc::clone(&available));
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, Duration::from_secs(6), |e| {
        *e == Event::ReadyState(ReadyState::EnoughData)
    });
    player.play();
    wait_for(&events, &mut seen, Duration::from_secs(4), |e| {
        *e == Event::Waiting
    });
    assert_eq!(player.ready_state(), ReadyState::CurrentData);
    let hold = player.current_time();
    assert!((100_000..=600_000).contains(&hold), "{hold}");
    std::thread::sleep(Duration::from_millis(115));
    assert_eq!(player.current_time(), hold);
    available.store(1_200_000, Ordering::Release);
    wait_for(&events, &mut seen, Duration::from_secs(3), |e| {
        *e == Event::Ended
    });
    assert_eq!(
        seen.iter().filter(|e| **e == Event::Playing).count(),
        1,
        "{seen:?}"
    );
    assert!(!seen.contains(&Event::Waiting), "{seen:?}");
    assert_eq!(player.current_time(), 1_200_000);
}
