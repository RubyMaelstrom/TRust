//! Media resource fetching against a local HTTP/1.1 server.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::media::demux::ByteSource;

/// Serve `body` with or without range support; count requests.
async fn serve(body: Arc<Vec<u8>>, ranges: bool, requests: Arc<AtomicUsize>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let body = body.clone();
            let requests = requests.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(byte[0]);
                }
                requests.fetch_add(1, Ordering::SeqCst);
                let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
                let range = head
                    .lines()
                    .find_map(|line| line.strip_prefix("range: bytes="))
                    .and_then(|value| value.split('-').next())
                    .and_then(|start| start.trim().parse::<usize>().ok());
                let response = match (ranges, range) {
                    (true, Some(start)) if start < body.len() => {
                        let mut out = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            body.len() - start,
                            start,
                            body.len() - 1,
                            body.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(&body[start..]);
                        out
                    }
                    _ => {
                        let mut out = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(&body);
                        out
                    }
                };
                let _ = socket.write_all(&response).await;
            });
        }
    });
    port
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/fixtures/media")
            .join(name),
    )
    .unwrap()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn source(runtime: &tokio::runtime::Runtime, port: u16) -> HttpSource {
    let url = url::Url::parse(&format!("http://127.0.0.1:{port}/clip.mp4")).unwrap();
    let request = crate::http::Request::get(url);
    HttpSource::new(request, runtime.handle().clone(), Arc::new(|_| {}))
}

#[test]
fn opaque_ranges_cannot_mix_response_origins() {
    let a = url::Url::parse("https://a.test:443/one").unwrap().origin();
    let b = url::Url::parse("https://a.test:8443/two").unwrap().origin();
    let mut origin = RangeOrigin::default();
    assert!(origin.accept(&a, true));
    assert!(origin.accept(&a, true));
    assert!(!origin.accept(&b, true));
    assert!(origin.accept(&a, false));
    assert!(origin.accept(&b, false));
    assert!(!origin.accept(&a, true));
    assert!(!origin.accept(&b, true));
    assert!(origin.accept(&a, false));
}

#[test]
fn media_redirect_to_same_origin_retains_opaque_status_and_can_still_play() {
    let runtime = runtime();
    let bytes = Arc::new(b"one range".to_vec());
    let port = runtime.block_on(serve(bytes.clone(), true, Arc::new(AtomicUsize::new(0))));
    let same = url::Url::parse(&format!("http://127.0.0.1:{port}/doc")).unwrap();
    let target = same.join("/clip.mp4").unwrap();
    let redirect = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let url = url::Url::parse(&format!("http://{}/go", redirect.local_addr().unwrap())).unwrap();
    runtime.spawn(async move {
        for _ in 0..2 {
            let (mut socket,_)=redirect.accept().await.unwrap();
            let mut head=Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            let redirect=format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            socket.write_all(redirect.as_bytes()).await.unwrap();
        }
    });
    for destination in ["audio", "video"] {
        let url = url.clone();
        let mut request = crate::http::Request::get(url);
        crate::http::set_fetch_metadata(&mut request, &same, destination, "no-cors");
        let mut source = HttpSource::new(request, runtime.handle().clone(), Arc::new(|_| {}));
        let opaque = source.response_taint();
        assert!(opaque.load(Ordering::Acquire));
        assert_eq!(source.read_exact_at(0, bytes.len()).unwrap(), *bytes);
        assert!(opaque.load(Ordering::Acquire));
        assert_eq!(source.response_origins().get(), [same.origin()]);
    }
    let mut source = source(&runtime, port);
    let opaque = source.response_taint();
    assert!(opaque.load(Ordering::Acquire));
    assert_eq!(source.read_exact_at(0, bytes.len()).unwrap(), *bytes);
    assert!(!opaque.load(Ordering::Acquire));
}

#[test]
fn seek_wait_is_signalled_only_on_a_real_cache_miss() {
    let runtime = runtime();
    let bytes = Arc::new(b"a small resource".to_vec());
    let port = runtime.block_on(serve(bytes.clone(), true, Arc::new(AtomicUsize::new(0))));
    let mut source = source(&runtime, port);
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    source.set_wait_callback(Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
        true
    }));
    assert_eq!(source.read_exact_at(0, bytes.len()).unwrap(), *bytes);
    let fills = hits.load(Ordering::SeqCst);
    assert!(fills >= 1);
    assert_eq!(source.read_exact_at(2, 4).unwrap(), bytes[2..6]);
    assert_eq!(source.read_at(bytes.len() as u64, &mut [0]).unwrap(), 0);
    assert_eq!(hits.load(Ordering::SeqCst), fills);
}

#[test]
fn reads_out_of_order_with_range_requests() {
    let runtime = runtime();
    let body: Arc<Vec<u8>> = Arc::new((0..300_000u32).map(|i| (i % 251) as u8).collect());
    let requests = Arc::new(AtomicUsize::new(0));
    let port = runtime.block_on(serve(body.clone(), true, requests.clone()));
    let mut source = source(&runtime, port);
    assert_eq!(source.read_exact_at(0, 100).unwrap(), body[..100]);
    assert_eq!(source.len(), Some(300_000));
    assert!(source.seekable());
    // A jump far ahead starts a second request.
    assert_eq!(
        source.read_exact_at(290_000, 10_000).unwrap(),
        body[290_000..]
    );
    assert_eq!(source.read_up_to(299_990, 100).unwrap(), body[299_990..]);
    assert_eq!(source.read_up_to(300_000, 10).unwrap(), Vec::<u8>::new());
    // Bytes already cached need no request.
    let before = requests.load(Ordering::SeqCst);
    assert_eq!(source.read_exact_at(50, 50).unwrap(), body[50..100]);
    assert_eq!(requests.load(Ordering::SeqCst), before);
}

#[test]
fn servers_without_ranges_stream_from_the_start() {
    let runtime = runtime();
    let body: Arc<Vec<u8>> = Arc::new((0..100_000u32).map(|i| (i % 13) as u8).collect());
    let port = runtime.block_on(serve(body.clone(), false, Arc::new(AtomicUsize::new(0))));
    let mut source = source(&runtime, port);
    assert_eq!(source.read_exact_at(0, 10).unwrap(), body[..10]);
    assert_eq!(source.ranges_supported(), Some(false));
    // Reading forward works through the single stream.
    assert_eq!(
        source.read_exact_at(90_000, 10).unwrap(),
        body[90_000..90_010]
    );
}

#[test]
fn abort_interrupts_a_blocked_read() {
    let runtime = runtime();
    // A server that accepts and never answers.
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let port = listener.local_addr().unwrap().port();
    runtime.spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    let mut source = source(&runtime, port);
    let abort = source.abort_handle();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        abort.abort();
    });
    let error = source.read_exact_at(0, 10).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
}

#[test]
fn replacing_a_stalled_player_cancels_the_transfer_and_releases_the_reader() {
    use crate::media::player::{AudioMode, Input, Options, Player};

    for with_headers in [false, true] {
        let runtime = runtime();
        let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (started, ready) = std::sync::mpsc::channel();
        let (closed, disconnected) = std::sync::mpsc::channel();
        runtime.spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            if with_headers {
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n").await.unwrap();
            }
            started.send(()).unwrap();
            assert!(!matches!(socket.read(&mut [0; 1]).await, Ok(1)));
            closed.send(()).unwrap();
        });
        let source = source(&runtime, port);
        let shared = Arc::downgrade(&source.shared);
        let (events, reports) = std::sync::mpsc::channel();
        let player = Player::new(
            Input::Resource {
                source: Box::new(source),
                hint: None,
            },
            Options {
                audio: AudioMode::Silent,
            },
            move |event| {
                let _ = events.send(event);
            },
        );
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(player);
        // Neither the control thread nor the socket waits for a media
        // stall timer, a response, or a general network timeout.
        assert_eq!(
            reports.recv_timeout(Duration::from_secs(2)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
        disconnected.recv_timeout(Duration::from_secs(2)).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        while shared.strong_count() > 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(shared.strong_count(), 0);
    }
}

#[test]
fn a_new_seek_can_leave_a_blocked_http_range_without_losing_the_cached_start() {
    use crate::media::player::{AudioMode, Event, Input, Options, Player, ReadyState};

    let runtime = runtime();
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (asked, request) = std::sync::mpsc::channel();
    runtime.spawn(async move {
        // 100 seconds of mono 8 kHz PCM. Only the initial part is sent,
        // and no bytes arrive on the range request for the later seek.
        let mut wav = fixture("pcm.wav");
        let data = wav.windows(4).position(|s| s == b"data").unwrap();
        const AUDIO: u32 = 1_600_000;
        let length = data + 8 + AUDIO as usize;
        wav[4..8].copy_from_slice(&((length - 8) as u32).to_le_bytes());
        wav[data+4..data+8].copy_from_slice(&AUDIO.to_le_bytes());
        wav.resize(256 * 1024, 0);
        let mut held = Vec::new();
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
            let start: usize = head.lines().find_map(|s| s.strip_prefix("range: bytes="))
                .and_then(|s| s.split_once('-')).unwrap().0.parse().unwrap();
            let response = format!("HTTP/1.1 206 Partial Content\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n", length-start, start, length-1, length);
            socket.write_all(response.as_bytes()).await.unwrap();
            if start < wav.len() {
                socket.write_all(&wav[start..]).await.unwrap();
            } else {
                let _ = asked.send(start);
            }
            held.push(socket);
        }
    });
    let (events, reports) = std::sync::mpsc::channel();
    let player = Player::new(
        Input::Resource {
            source: Box::new(source(&runtime, port)),
            hint: None,
        },
        Options {
            audio: AudioMode::Silent,
        },
        move |event| {
            let _ = events.send(event);
        },
    );
    let next = || reports.recv_timeout(Duration::from_secs(5)).unwrap();
    while !matches!(
        next(),
        Event::ReadyState(ReadyState::FutureData | ReadyState::EnoughData)
    ) {}
    player.set_rate(0., true);
    player.play();
    player.seek(80_000_000, false);
    assert!(request.recv_timeout(Duration::from_secs(5)).unwrap() > 1_000_000);
    while !matches!(next(), Event::ReadyState(ReadyState::Metadata)) {}
    assert_eq!(next(), Event::Waiting);
    player.seek(100_000, false);
    loop {
        match next() {
            Event::SeekDone(100_000) => break,
            e @ (Event::SeekDone(_) | Event::Ended | Event::Error(..)) => panic!("{e:?}"),
            _ => {}
        }
    }
    assert_eq!(player.current_time(), 100_000);
}

#[test]
fn plays_a_resource_over_http() {
    use crate::media::player::{AudioMode, Event, Input, Options, Player};
    let runtime = runtime();
    let body = Arc::new(fixture("av1_mp3.mp4"));
    let port = runtime.block_on(serve(body, true, Arc::new(AtomicUsize::new(0))));
    let (sender, receiver) = std::sync::mpsc::channel();
    let sender = Mutex::new(sender);
    let player = Player::new(
        Input::Resource {
            source: Box::new(source(&runtime, port)),
            hint: None,
        },
        Options {
            audio: AudioMode::Silent,
        },
        move |event| {
            let _ = sender.lock().unwrap().send(event);
        },
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut played = false;
    loop {
        let event = receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("events");
        match event {
            Event::ReadyState(crate::media::player::ReadyState::EnoughData) if !played => {
                played = true;
                player.play();
            }
            Event::Ended => break,
            Event::Error(kind, message) => panic!("{kind:?}: {message}"),
            _ => {}
        }
    }
    assert!(player.current_time() >= 950_000);
}

#[test]
fn a_response_including_an_earlier_prefix_uses_its_actual_offsets() {
    // HTML #verify-a-media-response validates the returned interval,
    // which need not start at the requested offset.
    let runtime = runtime();
    let server = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let port = server.local_addr().unwrap().port();
    let served=runtime.spawn(async move {
        let (mut socket,_)=server.accept().await.unwrap();
        let mut head=Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(socket.read_u8().await.unwrap());
        }
        assert!(String::from_utf8(head).unwrap().to_ascii_lowercase().contains("range: bytes=3-"));
        socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Length: 7\r\nContent-Range: bytes 1-7/8\r\nConnection: close\r\n\r\nbcdefgh").await.unwrap();
    });
    let mut source = source(&runtime, port);
    assert_eq!(source.read_exact_at(3, 5).unwrap(), b"defgh");
    assert_eq!(source.len(), Some(8));
    assert!(source.seekable());
    runtime.block_on(served).unwrap();
}

#[test]
fn content_ranges_and_single_ranges() {
    assert_eq!(
        parse_content_range("bytes 0-99/1000"),
        Some((0, 100, Some(1000)))
    );
    assert_eq!(
        parse_content_range("bytes 500-999/*"),
        Some((500, 1000, None))
    );
    assert_eq!(parse_content_range("bytes 9-1/10"), None);
    assert_eq!(parse_content_range("items 0-1/2"), None);
    for invalid in [
        "bytes 0-2/2",
        "bytes +0-1/2",
        "bytes 0 -1/2",
        "bytes 0-1/ 2",
        "bytes 0-18446744073709551615/*",
        "bytes 0-1/2, bytes 0-1/2",
    ] {
        assert_eq!(parse_content_range(invalid), None, "{invalid}");
    }
    assert_eq!(parse_content_range("Bytes 1-2/*"), Some((1, 3, None)));
    let mut skip = 5;
    assert_eq!(range_piece(b"abc", &mut skip, 3), b"");
    assert_eq!(range_piece(b"defghij", &mut skip, 3), b"fgh");
    assert_eq!(skip, 0);
    let mut skip = u64::MAX;
    assert_eq!(range_piece(b"x", &mut skip, 1), b"");
    assert_eq!(skip, u64::MAX - 1);
    use crate::http::parse_single_range;
    assert_eq!(parse_single_range("bytes=0-"), Some((Some(0), None)));
    assert_eq!(parse_single_range("bytes=5-10"), Some((Some(5), Some(10))));
    assert_eq!(parse_single_range("bytes=-500"), Some((None, Some(500))));
    assert_eq!(parse_single_range("bytes=10-5"), None);
    assert_eq!(parse_single_range("bytes= 0-"), None);
    assert_eq!(parse_single_range("bytes=0-1,3-4"), None);
}
