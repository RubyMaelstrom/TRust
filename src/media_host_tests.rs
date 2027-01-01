//! HTML media elements end to end: the prelude's HTMLMediaElement driving a
//! real player over a local HTTP server, with silent audio (HTML
//! #media-elements; local whatwg/html e5071a2).

use super::tests::{configured_engine_before_prelude, run_microtask_checkpoint, string_value};
use super::*;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// Every request path the fixture servers answered, query included.
static SERVED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn served(query: &str) -> usize {
    SERVED
        .lock()
        .unwrap()
        .iter()
        .filter(|path| path.ends_with(query))
        .count()
}

/// Serve the media fixtures by name (a query string is ignored), honouring
/// single byte ranges.
fn serve(runtime: &tokio::runtime::Runtime) -> String {
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    runtime.spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).to_string();
                let target = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                SERVED.lock().unwrap().push(target.clone());
                let path = target.trim_start_matches('/').split('?').next().unwrap_or("").to_string();
                let lower = head.to_ascii_lowercase();
                let range = lower
                    .lines()
                    .find_map(|line| line.strip_prefix("range: bytes="))
                    .and_then(|value| value.split('-').next())
                    .and_then(|start| start.trim().parse::<usize>().ok());
                let bytes = if path == "captions.webm" {
                    Ok(crate::media::webm::captioned_webm())
                } else {
                    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/fixtures/media").join(&path))
                };
                let Ok(body) = bytes else {
                    let _ = socket
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                };
                let kind = if path.ends_with(".mp4") { "video/mp4" } else if path.ends_with(".webm") { "video/webm" } else { "application/octet-stream" };
                let response = match range {
                    Some(start) if start < body.len() => {
                        let mut out = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{}/{}\r\nConnection: close\r\n\r\n",
                            body.len() - start,
                            body.len() - 1,
                            body.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(&body[start..]);
                        out
                    }
                    _ => {
                        let mut out = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
    base
}

/// A graphical Window realm (inline media) at `page`.
fn page(
    runtime: &tokio::runtime::Runtime,
    page: &str,
) -> (
    trust_js::Engine,
    tokio::sync::mpsc::UnboundedReceiver<TrustJsHostTask>,
) {
    let (task_tx, task_rx) = tokio::sync::mpsc::unbounded_channel();
    let dom = Rc::new(RefCell::new(Dom::parse_document(
        "<!doctype html><body></body>",
    )));
    dom.borrow_mut().set_inline_media(true);
    let mut state = HostState::new(dom, Rc::new(RealmClock::new()));
    state.enable_network(
        url::Url::parse(page).unwrap(),
        runtime.handle().clone(),
        Arc::new(crate::http::PageCache::default()),
        task_tx,
    );
    state.media.silent = true;
    let mut engine = configured_engine_before_prelude(state, page);
    eval(
        &mut engine,
        "globalThis.__trust_cfg.inlineMedia = true;",
        "configuration",
    )
    .unwrap();
    eval_platform_prelude(&mut engine).unwrap();
    eval(&mut engine, "globalThis.log = [];", "log").unwrap();
    (engine, task_rx)
}

fn run_until(
    runtime: &tokio::runtime::Runtime,
    engine: &mut trust_js::Engine,
    tasks: &mut tokio::sync::mpsc::UnboundedReceiver<TrustJsHostTask>,
    condition: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        run_microtask_checkpoint(engine);
        while string_value(engine, "__trust.hasPlatformTask()") == "true" {
            eval(engine, "__trust.runPlatformTask()", "platform task").unwrap();
            run_microtask_checkpoint(engine);
        }
        if string_value(engine, condition) == "true" {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {condition}; log: {}",
            string_value(engine, "log.join('|')")
        );
        eval(engine, "__trust.tickTo(__trust.now() + 25)", "timers").unwrap();
        run_microtask_checkpoint(engine);
        let task = runtime.block_on(async {
            tokio::time::timeout(Duration::from_millis(20), tasks.recv()).await
        });
        if let Ok(Some(task)) = task {
            dispatch_host_task(engine, task).unwrap();
        }
    }
}

const EVENTS: &str = "['loadstart','progress','suspend','abort','error','emptied','stalled','loadedmetadata',\
    'loadeddata','canplay','canplaythrough','playing','waiting','seeking','seeked','ended','durationchange',\
    'timeupdate','play','pause','ratechange','resize','volumechange']";

fn watch(engine: &mut trust_js::Engine, element: &str) {
    eval(
        engine,
        &format!(
            "for (const type of {EVENTS}) {element}.addEventListener(type, () => {{ \
             if (type !== 'timeupdate' && type !== 'progress') log.push(type); }});"
        ),
        "listeners",
    )
    .unwrap();
}

#[test]
fn destroying_an_iframe_retires_only_its_own_media_players() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(&mut engine,&format!(r#"
        globalThis.mainVideo = document.body.appendChild(document.createElement('video'));
        globalThis.mediaFrame = document.body.appendChild(document.createElement('iframe'));
        globalThis.otherVideo = mediaFrame.contentDocument.body.appendChild(mediaFrame.contentDocument.createElement('video'));
        mainVideo.src='{base}/av1_mp3.mp4?main-player';
        otherVideo.src='{base}/av1_mp3.mp4?frame-player';
    "#),"video elements in two Documents").unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "mainVideo.readyState >= 1 && otherVideo.readyState >= 1",
    );
    assert_eq!(
        engine
            .host_mut::<HostState>()
            .unwrap()
            .media
            .player_nodes()
            .count(),
        2
    );
    eval(
        &mut engine,
        "mediaFrame.remove(); mediaFrame=null; otherVideo=null;",
        "destroy child Document",
    )
    .unwrap();
    for _ in 0..3 {
        run_microtask_checkpoint(&mut engine);
        engine.collect_garbage_at_idle();
    }
    assert_eq!(
        engine
            .host_mut::<HostState>()
            .unwrap()
            .media
            .player_nodes()
            .count(),
        1
    );
    // The removal effects for an unrelated node must not walk a retired
    // media identity. Detaching a live player is distinct from teardown.
    assert_eq!(
        string_value(
            &mut engine,
            r#"
        document.body.appendChild(document.createElement('span')).remove();
        mainVideo.remove();
        mainVideo.readyState >= 1
    "#
        ),
        "true"
    );
    assert!(engine.host_mut::<HostState>().unwrap().media.has_players());
}

#[test]
fn ready_reports_cannot_pass_metadata_queued_behind_loadstart() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, _tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        "globalThis.v = document.createElement('video');",
        "video",
    )
    .unwrap();
    watch(&mut engine, "v");
    eval(
        &mut engine,
        "v.src = 'av1_mp3.mp4';",
        "start resource selection",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    // Deliver the fast player's reports directly. The first one arrives
    // before loadstart and the rest just after it, while the queued
    // metadata task still awaits its turn. HTML #queue-a-media-element-task.
    eval(
        &mut engine,
        r#"
        __trust.mediaEvent(1, "metadata", 1, true, '{"width":96,"height":64,"tracks":[]}');
        while (!log.length && __trust.hasPlatformTask()) __trust.runPlatformTask();
        globalThis.initial = [log.join(), v.readyState].join(":");
        for (let next = 1; next <= 4; ++next) __trust.mediaEvent(1, "ready", next);
        while (__trust.hasPlatformTask()) __trust.runPlatformTask();
    "#,
        "interleaved media reports",
    )
    .unwrap();
    assert_eq!(string_value(&mut engine, "initial"), "loadstart:0");
    assert_eq!(string_value(&mut engine, "v.readyState"), "4");
    assert_eq!(
        string_value(&mut engine, "log.join('|')"),
        "loadstart|durationchange|resize|loadedmetadata|loadeddata|canplay|canplaythrough"
    );

    // A new load discards the previous generation's tasks, including
    // reports already received but not yet processed.
    eval(
        &mut engine,
        r#"
        log.length = 0;
        v.load();
    "#,
        "replace source",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    eval(
        &mut engine,
        r#"
        __trust.mediaEvent(2, "metadata", 2, true, '{"width":16,"height":16,"tracks":[]}');
        v.removeAttribute("src");
        v.load();
    "#,
        "abort replacement",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    eval(
        &mut engine,
        "while (__trust.hasPlatformTask()) __trust.runPlatformTask();",
        "drain",
    )
    .unwrap();
    assert_eq!(string_value(&mut engine, "log.join('|')"), "abort|emptied");
    assert_eq!(
        string_value(&mut engine, "[v.readyState,v.videoWidth].join()"),
        "0,0"
    );
}

#[test]
fn an_empty_seekable_range_does_not_rewind_or_request_a_seek() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, _tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        "globalThis.v = document.createElement('video'); v.src = 'av1_mp3.mp4';",
        "video",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    eval(
        &mut engine,
        r#"
        __trust.mediaEvent(1, "metadata", 5, false, '{"width":96,"height":64,"tracks":[]}');
        __trust.mediaEvent(1, "ready", 4);
        while (__trust.hasPlatformTask()) __trust.runPlatformTask();
        v.onseeking = v.onseeked = e => log.push(e.type);
        v.currentTime = 4;
        v.fastSeek(1);
        while (__trust.hasPlatformTask()) __trust.runPlatformTask();
    "#,
        "no seekable position",
    )
    .unwrap();
    assert_eq!(
        string_value(
            &mut engine,
            "[v.currentTime,v.seekable.length,v.seeking,log.length].join()"
        ),
        "0,0,false,0"
    );
}

#[test]
fn a_superseded_seek_cannot_complete_a_new_seek_with_an_old_report() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, _tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        "globalThis.v = document.createElement('video'); v.src = 'av1_mp3.mp4';",
        "video",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    eval(
        &mut engine,
        r#"
        __trust.mediaEvent(1, "metadata", 1, true, '{"width":96,"height":64,"tracks":[]}');
        __trust.mediaEvent(1, "ready", 4);
        while (__trust.hasPlatformTask()) __trust.runPlatformTask();
        v.onseeked = v.onended = v.ontimeupdate = e => log.push(e.type);
        // The first seek's reports reached the page before the second
        // command, but were queued behind its "seeking" task.
        v.currentTime = 1;
        __trust.mediaEvent(1, "seeked", 1, 1);
        __trust.mediaEvent(1, "ended", undefined, 1);
        v.currentTime = 0.35;
        while (__trust.hasPlatformTask()) __trust.runPlatformTask();
        globalThis.pending = [v.currentTime,v.seeking,v.ended,log.length].join();
        __trust.mediaEvent(1, "seeked", 0.35, 2);
        while (__trust.hasPlatformTask()) __trust.runPlatformTask();
        __trust.mediaEvent(1, "ended", undefined, 1);
        while (__trust.hasPlatformTask()) __trust.runPlatformTask();
    "#,
        "overlapping seeks",
    )
    .unwrap();
    assert_eq!(string_value(&mut engine, "pending"), "0.35,true,false,0");
    assert_eq!(
        string_value(
            &mut engine,
            "[v.currentTime,v.seeking,v.ended,log.join()].join()"
        ),
        "0.35,false,false,timeupdate,seeked"
    );
}

#[test]
fn showing_tracks_gate_autoplay_but_leave_explicit_play_and_pause_alone() {
    let runtime = runtime();
    let base = serve(&runtime);
    for (action, expected) in [
        ("t.track.mode = 'disabled'", "false,playing"),
        ("t.remove()", "false,playing"),
        ("v.play().catch(()=>{})", "false,playing"),
        ("v.pause(); t.remove()", "true,"),
        ("v.autoplay=false; t.remove()", "true,"),
    ] {
        let (mut engine, _tasks) = page(&runtime, &format!("{base}/page.html"));
        eval(
            &mut engine,
            r#"
            globalThis.v = document.createElement("audio");
            v.src = "pcm.wav";
            v.muted = v.autoplay = true;
            v.onplaying = () => log.push("playing");
            globalThis.t = document.createElement("track");
            t.default = true;
            t.src = "pending-captions.vtt";
            v.appendChild(t);
        "#,
            "autoplay and a default track",
        )
        .unwrap();
        // Resource selection's stable state occurs before the queued
        // automatic track selection. Hold the HTTP replies while the
        // player reports enough data.
        run_microtask_checkpoint(&mut engine);
        eval(
            &mut engine,
            "while (__trust.hasPlatformTask()) __trust.runPlatformTask();",
            "select track",
        )
        .unwrap();
        run_microtask_checkpoint(&mut engine);
        eval(
            &mut engine,
            r#"
            __trust.mediaEvent(1, "metadata", 1, true, '{"tracks":[]}');
            __trust.mediaEvent(1, "ready", 4);
            while (__trust.hasPlatformTask()) __trust.runPlatformTask();
        "#,
            "sufficient media data",
        )
        .unwrap();
        assert_eq!(
            string_value(
                &mut engine,
                "[v.paused,v.readyState,t.track.mode,t.readyState,log.length].join()"
            ),
            "true,4,showing,1,0",
            "{action}"
        );
        eval(&mut engine, action, "user action").unwrap();
        run_microtask_checkpoint(&mut engine);
        eval(
            &mut engine,
            "while (__trust.hasPlatformTask()) __trust.runPlatformTask();",
            "finish tasks",
        )
        .unwrap();
        assert_eq!(
            string_value(&mut engine, "[v.paused,log.join()].join()"),
            expected,
            "{action}"
        );
    }
}

#[test]
fn stream_capture_tracks_have_real_brands_identity_and_independent_lifetimes() {
    let runtime = runtime();
    let (mut engine, _tasks) = page(&runtime, "https://media.example/page");
    eval(&mut engine,r#"
        const c=document.createElement('canvas');
        const empty = new MediaStream(), s=c.captureStream(0), [t]=s.getTracks();
        const d=new MediaStream([t,t]), same=new MediaStream(s), copy=s.clone(), u=copy.getTracks()[0];
        const attempt=f=>{try{f();return 'allowed'}catch(e){return e.name}};
        log.push([empty.active,empty.getTracks().length,d.getVideoTracks().length,
            same.getTrackById(t.id)===t,t.canvas===c,t.kind,t.enabled,t.readyState,
            t instanceof MediaStreamTrack,t instanceof CanvasCaptureMediaStreamTrack,
            u!==t,u.id!==t.id,u.canvas===c,u.id.length,s.id!==same.id].join());
        log.push([attempt(()=>new MediaStreamTrack()),attempt(()=>new MediaStream([{}])),
            attempt(()=>new MediaStream(null)),attempt(()=>c.captureStream(-1)),
            attempt(()=>c.captureStream(NaN)),attempt(()=>new MediaStreamTrackEvent("x",{})),
            attempt(()=>MediaStream.prototype.getTracks.call({})),
            attempt(()=>CanvasCaptureMediaStreamTrack.prototype.requestFrame.call({}))].join());
        const event=new MediaStreamTrackEvent('test',{track:t,bubbles:true});
        log.push([event.track===t,event.isTrusted,event.bubbles].join());
        const first=s.getTracks(); first.length=0;
        empty.onaddtrack=e=>log.push([e.type,e.track===t,e.isTrusted,empty.active].join());
        empty.onremovetrack=e=>log.push([e.type,e.track===t,e.isTrusted,empty.active].join());
        empty.addTrack(t); empty.addTrack(t); empty.removeTrack(t); empty.removeTrack(t);
        t.onended=()=>log.push("unexpected-event");
        t.stop(); t.stop(); t.enabled=false;
        log.push([s.getTracks().length,s.active,d.active,copy.active,u.enabled,t.readyState,t.enabled,
            t.clone().readyState,Object.keys(t.getSettings()).length].join());
        u.stop();
    "#,"capture identities").unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(&mut engine, "log.join('|')"),
        "false,0,1,true,true,video,true,live,true,true,true,true,true,36,true|\
         TypeError,TypeError,TypeError,NotSupportedError,TypeError,TypeError,TypeError,TypeError|\
         true,false,true|addtrack,true,true,true|removetrack,true,true,false|1,false,false,true,true,ended,false,ended,0"
    );
}

#[test]
fn stream_capture_provider_overrides_restore_attributes_after_detachment() {
    let runtime = runtime();
    let (mut engine, _tasks) = page(&runtime, "https://media.example/page");
    eval(
        &mut engine,
        r#"
        const v=document.createElement('video');
        v.preload='metadata';
        v.defaultPlaybackRate=0.75;
        v.playbackRate=2;
        const s=new MediaStream();
        v.srcObject=s; v.playbackRate=4; v.defaultPlaybackRate=.25; v.currentTime=3; v.fastSeek(1);
        v.preload='auto'; v.loop=true;
    "#,
        "assign stream",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(
            &mut engine,
            "[v.srcObject===s,v.currentSrc,v.currentTime,v.seeking,v.preload,v.playbackRate,v.defaultPlaybackRate,v.loop,v.readyState,v.buffered.length,v.seekable.length,v.played.length,v.played.start(0),v.played.end(0)].join()"
        ),
        "true,,0,false,none,1,1,true,0,0,0,1,0,0"
    );
    assert_eq!(
        string_value(
            &mut engine,
            "v.srcObject=null;[v.preload,v.playbackRate,v.defaultPlaybackRate,v.srcObject===null].join()"
        ),
        "metadata,0.75,0.75,true"
    );
}

#[test]
fn stream_capture_uses_painted_samples_keeps_alpha_and_obeys_manual_requests() {
    let runtime = runtime();
    let (mut engine, mut tasks) = page(&runtime, "https://media.example/page");
    eval(
        &mut engine,
        r#"
        const c=document.createElement('canvas');
        c.width=12; c.height=8;
        const paint=c.getContext('2d'), s=c.captureStream(0), t=s.getTracks()[0];
        const v=document.body.appendChild(document.createElement('video'));
        const out=document.createElement('canvas').getContext('2d',{willReadFrequently:true});
        function pixel(){
            out.clearRect(0,0,12,8);
            out.drawImage(v,0,0);
            return Array.from(out.getImageData(1,1,1,1).data).join();
        }
        function nextPaint(color) {
            paint.clearRect(0,0,12,8);
            paint.fillStyle=color; paint.fillRect(0,0,12,8);
            __trust.runRenderingFrame(__trust.now()+16);
            while (__trust.hasPlatformTask()) __trust.runPlatformTask();
        }
        v.muted=true;
        v.loop=true;
        v.onplaying=()=>log.push("playing");
        v.onended=()=>log.push("ended");
        v.srcObject=s;
        v.play().then(()=>log.push("resolved"),e=>log.push(e.name));
    "#,
        "attach stream",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    eval(
        &mut engine,
        r#"
        paint.getImageData(0,0,1,1);
        __trust.runRenderingFrame(__trust.now()+16);
        while (__trust.hasPlatformTask()) __trust.runPlatformTask();
    "#,
        "readback is not a new paint",
    )
    .unwrap();
    assert_eq!(string_value(&mut engine, "v.readyState"), "0");
    eval(
        &mut engine,
        "nextPaint('rgba(0,255,0,0.5)')",
        "first sampled paint",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(
            &mut engine,
            "[v.readyState,v.videoWidth,v.videoHeight,v.duration,v.videoTracks[0]?.id===t.id,log.join(),pixel()].join()"
        ),
        "4,12,8,Infinity,true,playing,resolved,0,255,0,128"
    );
    assert_eq!(
        string_value(&mut engine, "nextPaint('red');pixel()"),
        "0,255,0,128"
    );
    assert_eq!(
        string_value(&mut engine, "t.requestFrame();nextPaint('blue');pixel()"),
        "0,0,255,255"
    );
    assert_eq!(
        string_value(
            &mut engine,
            "t.enabled=false;while(__trust.hasPlatformTask())__trust.runPlatformTask();pixel()"
        ),
        "0,0,0,255"
    );
    assert_eq!(
        string_value(
            &mut engine,
            "t.enabled=true;while(__trust.hasPlatformTask())__trust.runPlatformTask();pixel()"
        ),
        "0,0,255,255"
    );
    eval(&mut engine, "t.stop()", "end stream").unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('ended')");
    assert_eq!(
        string_value(
            &mut engine,
            "[v.ended,v.paused,v.duration===v.currentTime,s.active,v.loop].join()"
        ),
        "true,true,true,false,true"
    );
}

#[test]
fn stream_capture_event_order_and_new_tracks_after_a_player_restarts() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        r#"
        const v=document.body.appendChild(document.createElement("video"));
        const s=v.captureStream();
        s.onaddtrack=e=>{
            log.push(e.type);
            e.track.onended=()=>log.push("track-end");
        };
        s.onremovetrack=e=>log.push("removed:"+e.track.readyState);
        v.muted=true;
        v.src="av1.mp4"; v.play();
    "#,
        "capture playback",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.includes('removed:ended')",
    );
    assert_eq!(
        string_value(
            &mut engine,
            "[log.join(),v.ended,s.active,s.getTracks().length].join()"
        ),
        "addtrack,track-end,removed:ended,true,false,0"
    );
    eval(&mut engine, "v.play();", "restart").unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "s.active");
    assert_eq!(
        string_value(&mut engine, "[s.getTracks()[0].kind,log.join()].join()"),
        "video,addtrack,track-end,removed:ended,addtrack"
    );
}

#[test]
fn stream_capture_collection_and_taint_do_not_expose_new_pixels() {
    let runtime = runtime();
    let (mut engine, _tasks) = page(&runtime, "https://media.example/page");
    // The collector treats JS values on the native stack as roots.
    // Discard the Script's completion value and return from the scope
    // that allocated the unused tracks before collecting at idle.
    #[inline(never)]
    fn start_tracks(engine: &mut trust_js::Engine) {
        eval(
            engine,
            r#"
            const c=document.createElement("canvas");
            const ctx=c.getContext("2d");
            const sample=c.captureStream(0);
            const t=sample.getVideoTracks()[0];
            t.onmute=()=>log.push('muted');
            t.onunmute=()=>log.push('unmuted');
            for(let i=0;i<5;i++) void c.captureStream(0);
        "#,
            "manual tracks",
        )
        .unwrap();
    }
    start_tracks(&mut engine);
    run_microtask_checkpoint(&mut engine);
    for _ in 0..3 {
        engine.collect_garbage_at_idle();
    }
    let state = engine.host_mut::<HostState>().unwrap();
    assert_eq!(state.media.capture_track_count(), 1);
    {
        let dom = state.dom.borrow();
        let mut canvases = dom.canvases.borrow_mut();
        canvases.values_mut().next().unwrap().origin_clean = false;
    }
    eval(
        &mut engine,
        r#"
        try {c.captureStream();} catch(e) {log.push(e.name);}
        ctx.fillRect(0,0,1,1);
        __trust.runRenderingFrame(__trust.now()+16);
        while (__trust.hasPlatformTask()) __trust.runPlatformTask();
    "#,
        "become tainted without requesting a frame",
    )
    .unwrap();
    assert_eq!(
        string_value(&mut engine, "[log.join(),t.muted].join()"),
        "SecurityError,muted,true"
    );
    eval(
        &mut engine,
        r#"
        c.width=21;
        t.requestFrame();
        ctx.fillRect(0,0,1,1);
        __trust.runRenderingFrame(__trust.now()+16);
        while (__trust.hasPlatformTask()) __trust.runPlatformTask();
    "#,
        "a fresh clean backing store",
    )
    .unwrap();
    assert_eq!(
        string_value(
            &mut engine,
            "[log.join(),t.muted,t.getSettings().width].join()"
        ),
        "SecurityError,muted,unmuted,false,21"
    );
}

#[test]
fn stream_capture_web_audio_nodes_route_samples_and_pin_the_selected_track() {
    let runtime = runtime();
    let (mut engine, mut tasks) = page(&runtime, "https://media.example/page");
    eval(&mut engine,r#"
        __trust.key(document.body.__id,"a","KeyA",false,false,false,false,false,false);
        const context=new AudioContext(), out=context.createMediaStreamDestination();
        const oscillator=context.createOscillator();
        oscillator.connect(out);
        const live=out.stream, [first]=live.getAudioTracks(), second=first.clone();
        const probe=context.createAnalyser();
        const fromStream=context.createMediaStreamSource(live);
        const fromTrack=context.createMediaStreamTrackSource(second);
        const other=context.createAnalyser();
        const samples=new Float32Array(2048);
        function peak(node) {
            node.getFloatTimeDomainData(samples);
            return samples.reduce((m,x)=>Math.max(m,Math.abs(x)),0);
        }
        fromStream.connect(probe);fromTrack.connect(other);
        live.removeTrack(first);
        oscillator.start();
        try {context.createMediaStreamSource(live)} catch(e) {log.push(e.name)}
        try {context.createMediaStreamTrackSource(document.createElement('canvas').captureStream().getTracks()[0])}
        catch(e){log.push(e.name)}
    "#,"Web Audio stream connections").unwrap();
    assert_eq!(
        string_value(
            &mut engine,
            "[log.join(),fromStream.mediaStream===live,out.numberOfInputs,out.numberOfOutputs,out.channelCountMode,first.getSettings().channelCount,first.getSettings().sampleRate===context.sampleRate].join()"
        ),
        "InvalidStateError,InvalidStateError,true,1,0,explicit,2,true"
    );
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "peak(probe)>0.6 && peak(other)>0.6",
    );
    eval(&mut engine, "first.enabled=false;", "disable first track").unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "peak(probe)===0 && peak(other)>0.6",
    );
    eval(
        &mut engine,
        "first.stop();second.stop();oscillator.stop();context.close();",
        "stop Web Audio",
    )
    .unwrap();
}

#[test]
fn stream_capture_web_audio_cannot_read_foreign_audio_or_be_silenced_by_element_mute() {
    let runtime = runtime();
    let base = serve(&runtime);
    let foreign = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        &format!(
            r#"
        __trust.key(document.body.__id,"a","KeyA",false,false,false,false,false,false);
        const ac=new AudioContext();
        const a=document.createElement("audio"), b=document.createElement("audio");
        a.src="{base}/sine.mp3"; b.src="{foreign}/sine.mp3";
        a.loop=b.loop=a.muted=b.muted=true;
        a.volume=0;
        const near=a.captureStream(), far=b.captureStream();
        a.play(); b.play();
        const nearProbe=ac.createAnalyser(), farProbe=ac.createAnalyser();
        const samples=new Float32Array(2048);
        function peak(node) {{
            node.getFloatTimeDomainData(samples);
            return samples.reduce((m,x)=>Math.max(m,Math.abs(x)),0);
        }}
    "#
        ),
        "capture two origins",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "near.active && far.active && a.readyState>=3 && b.readyState>=3",
    );
    eval(&mut engine,"const n=ac.createMediaStreamSource(near), f=ac.createMediaStreamSource(far);n.connect(nearProbe);f.connect(farProbe);","connect analysers").unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "peak(nearProbe)>0.01 && b.currentTime>0.1",
    );
    assert_eq!(
        string_value(
            &mut engine,
            "[near.getAudioTracks()[0].muted,far.getAudioTracks()[0].muted,peak(farProbe)].join()"
        ),
        "false,true,0"
    );
    eval(&mut engine, "a.pause();b.pause();ac.close();", "stop").unwrap();
}

#[test]
fn computed_inline_replaced_sizes_track_box_sizing_and_media_metadata() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        r#"
        document.body.innerHTML = '<video></video><canvas width=32 height=19></canvas><input>';
        globalThis.v = document.querySelector("video");
        globalThis.c = document.querySelector("canvas");
        globalThis.i = document.querySelector("input");
        globalThis.videoStyle = getComputedStyle(v);
        globalThis.autoWidth = document.body.appendChild(document.createElement("video"));
        globalThis.autoHeight = document.body.appendChild(document.createElement("video"));
        autoWidth.height = 100;
        autoHeight.width = 40;
        globalThis.canvasStyle = getComputedStyle(c);
        globalThis.size = s => [s.width, s.height, s.inlineSize, s.blockSize].join();
        c.style.cssText = "padding:1px 3px;border:2px solid;margin:4px;";
        i.style.cssText = "width:48px;height:21px;box-sizing:content-box;border:2px solid;padding:1px;";
        "#,
        "inline replaced boxes",
    )
    .unwrap();
    assert_eq!(
        string_value(&mut engine, "size(videoStyle)"),
        "300px,150px,300px,150px"
    );
    assert_eq!(
        string_value(&mut engine, "size(getComputedStyle(autoWidth))"),
        "300px,100px,300px,100px"
    );
    assert_eq!(
        string_value(&mut engine, "size(getComputedStyle(autoHeight))"),
        "40px,150px,40px,150px"
    );
    assert_eq!(
        string_value(&mut engine, "size(canvasStyle)"),
        "32px,19px,32px,19px"
    );
    assert_eq!(
        string_value(&mut engine, "c.offsetWidth + ',' + c.offsetHeight"),
        "42,25"
    );
    assert_eq!(
        string_value(&mut engine, "size(getComputedStyle(i))"),
        "48px,21px,48px,21px"
    );
    eval(
        &mut engine,
        r#"
        c.style.boxSizing = 'border-box';
        v.onloadedmetadata = () => log.push(size(videoStyle));
        v.src = 'av1_mp3.mp4';
        "#,
        "resize inline media",
    )
    .unwrap();
    assert_eq!(
        string_value(&mut engine, "size(canvasStyle)"),
        "42px,25px,42px,25px"
    );
    run_until(&runtime, &mut engine, &mut tasks, "log.length > 0");
    assert_eq!(string_value(&mut engine, "log[0]"), "96px,64px,96px,64px");
    eval(
        &mut engine,
        "v.removeAttribute('src'); v.load()",
        "remove resource",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(&mut engine, "size(videoStyle)"),
        "300px,150px,300px,150px"
    );
}

#[test]
fn media_removal_before_resource_selection_rejects_pending_play_after_pause() {
    let runtime = runtime();
    let (mut engine, _tasks) = page(&runtime, "https://media.example/test");
    eval(
        &mut engine,
        r#"
        const v=document.body.appendChild(document.createElement("video"));
        v.muted=true;
        v.ontimeupdate=()=>log.push("time");
        v.onpause=()=>log.push("pause");
        v.play().then(()=>log.push("resolved"),e=>log.push(e.name));
    "#,
        "play with no source",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(&mut engine, "[v.networkState,v.paused].join(',')"),
        "0,false"
    );
    eval(
        &mut engine,
        "v.remove();log.push(v.paused);",
        "remove pending player",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(
            &mut engine,
            "[v.paused,v.networkState,log.join()].join(',')"
        ),
        "true,0,false"
    );
    assert_eq!(
        string_value(
            &mut engine,
            "while(__trust.hasPlatformTask())__trust.runPlatformTask();log.join()"
        ),
        "false,time,pause"
    );
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(&mut engine, "log.join()"),
        "false,time,pause,AbortError"
    );
}

#[test]
fn media_removal_snapshots_shadow_descendants_and_skips_reinserted_players() {
    let runtime = runtime();
    let (mut engine, _tasks) = page(&runtime, "https://media.example/test");
    eval(
        &mut engine,
        r#"
        const outer=document.body.appendChild(document.createElement('div'));
        const child=outer.appendChild(document.createElement('div'));
        const root=child.attachShadow({mode:'closed'});
        const shadow=root.appendChild(document.createElement('audio'));
        const video=child.appendChild(document.createElement('video'));
        const keep=child.appendChild(document.createElement('audio'));
        const detached=document.createElement('span');
        for (const [i,element] of [shadow,video,keep].entries()) {
            element.muted=true;
            element.onpause=()=>log.push(i);
            element.play().catch(()=>{});
        }
        child.querySelectorAll=()=>{throw Error('page selector called');};
        Object.defineProperty(video,'isConnected',{value:true});
    "#,
        "no-source players in host and shadow tree",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    eval(
        &mut engine,
        r#"
        outer.replaceChildren();
        // A new detached parent must not hide this removal. Synchronous
        // reinsertion into a connected parent must prevent the pause.
        detached.append(video);
        document.body.append(keep);
    "#,
        "detached subtree mutation and same-turn reinsertion",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(
            &mut engine,
            "[shadow.paused,video.paused,keep.paused].join()"
        ),
        "true,true,false"
    );
    assert_eq!(
        string_value(
            &mut engine,
            "while(__trust.hasPlatformTask())__trust.runPlatformTask();log.join()"
        ),
        "0,1"
    );
}

#[test]
fn media_selectors_follow_play_pause_seek_and_pending_loads() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(&mut engine,r#"
        document.body.innerHTML = '<style>video:playing { opacity:.4 } video:paused { opacity:.6 } main:has(> video:playing) { opacity:.8 }</style><main><video muted></video></main>';
        globalThis.v = document.querySelector("video");
        globalThis.playState = () => [v.matches(':paused'),v.matches(':playing'),getComputedStyle(v).opacity,
            getComputedStyle(v.parentElement).opacity].join();
        globalThis.seeks=[];
        v.onseeking=()=>seeks.push(v.matches(':seeking'));
        v.onseeked=()=>seeks.push(v.matches(':seeking'));
    "#,"setup").unwrap();
    assert_eq!(string_value(&mut engine, "playState()"), "true,false,0.6,1");
    watch(&mut engine, "v");
    eval(&mut engine, &format!("v.src='{base}/av1_mp3.mp4';"), "load").unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "v.readyState===4");
    assert_eq!(
        string_value(&mut engine, "v.play().catch(()=>{});playState()"),
        "false,true,0.4,0.8"
    );
    assert_eq!(
        string_value(&mut engine, "v.pause();playState()"),
        "true,false,0.6,1"
    );
    assert_eq!(
        string_value(
            &mut engine,
            "v.currentTime=0.4;v.matches(':seeking:paused')"
        ),
        "true"
    );
    run_until(&runtime, &mut engine, &mut tasks, "seeks.length===2");
    assert_eq!(string_value(&mut engine, "seeks.join()"), "true,false");
    assert_eq!(
        string_value(&mut engine, "v.play().catch(()=>{});v.load();playState()"),
        "true,false,0.6,1"
    );
}

#[test]
fn media_selectors_and_muted_getter_follow_the_sink_rate_range() {
    let runtime = runtime();
    let (mut engine, _tasks) = page(&runtime, "https://example.test/");
    let result = string_value(
        &mut engine,
        r#"(()=>{
        const v=document.createElement('audio');
        document.body.append(v);
        const out=[];
        for(const rate of [0,0.01,0.25,1,4,4.01,1e100,1]){
            v.playbackRate=rate;
            out.push(+v.muted,+v.matches(':muted'));
        }
        v.defaultMuted=true;
        out.push(+v.muted,+v.matches(':muted'));
        v.playbackRate=10;
        v.muted=false;
        out.push(+v.muted,+v.matches(':muted'));
        v.load();
        out.push(+v.muted,+v.matches(':muted'));
        v.defaultPlaybackRate=0.01;
        v.load();
        out.push(+v.muted,+v.matches(':muted'));
        return out.join('');
    })()"#,
    );
    assert_eq!(result, "111100000011110011110011");
}

#[test]
fn temporal_media_clip_respects_script_start_pauses_once_and_preserves_duration() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        r#"globalThis.v=document.createElement('video');
        document.body.append(v); v.muted=true;"#,
        "setup",
    )
    .unwrap();
    watch(&mut engine, "v");
    eval(
        &mut engine,
        &format!("v.src='{base}/av1_mp3.mp4#t=0.01&%74=npt%3A00%3A00.15%2C0.55';"),
        "load",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.includes('seeked')&&v.readyState>=3",
    );
    assert_eq!(
        string_value(
            &mut engine,
            "[v.currentTime,v.duration,v.paused,v.played.length,v.currentSrc.endsWith('0.55')].join()"
        ),
        "0.15,1,true,0,true"
    );
    eval(&mut engine, "v.play().catch(()=>{})", "play").unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('pause')");
    assert_eq!(
        string_value(
            &mut engine,
            "globalThis.before=v.played;[v.currentTime,v.duration,v.paused,v.ended,before.length,before.start(0),before.end(0)].join()"
        ),
        "0.55,1,true,false,1,0.15,0.55"
    );
    eval(&mut engine, "v.play().catch(()=>{})", "resume").unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('ended')");
    assert_eq!(
        string_value(
            &mut engine,
            "[v.played.length,v.played.start(0),v.played.end(0),before.end(0)].join()"
        ),
        "1,0.15,1,0.55"
    );
    eval(
        &mut engine,
        &format!("log.length=0;v.src='{base}/av1_mp3.mp4#t=0.1';v.currentTime=0.32;"),
        "replace",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('seeked')");
    assert_eq!(
        string_value(&mut engine, "[v.currentTime,v.played.length].join()"),
        "0.32,0"
    );
}

#[test]
fn played_ranges_merge_on_loop_and_live_reads_do_not_mutate_prior_snapshots() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        r#"
        globalThis.v=document.createElement('video'); document.body.append(v);
        v.muted=true; v.loop=true;
        v.onseeked=()=>{globalThis.loopSnapshot=v.played};
    "#,
        "setup",
    )
    .unwrap();
    watch(&mut engine, "v");
    eval(
        &mut engine,
        &format!("v.src='{base}/av1_mp3.mp4'; v.play().catch(()=>{{}});"),
        "play",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "!!globalThis.loopSnapshot",
    );
    assert_eq!(
        string_value(
            &mut engine,
            "[loopSnapshot.length,loopSnapshot.start(0),loopSnapshot.end(0),v.duration,v.ended,v.paused].join()"
        ),
        "1,0,1,1,false,false"
    );
    run_until(&runtime, &mut engine, &mut tasks, "v.currentTime>=0.05");
    assert_eq!(
        string_value(
            &mut engine,
            "[v.played.length,v.played.end(0),v.played!==v.played].join()"
        ),
        "1,1,true"
    );
    eval(
        &mut engine,
        "v.pause(); log.length=0; v.onseeked=null;v.currentTime=0.2;",
        "seek back",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('seeked')");
    assert_eq!(
        string_value(
            &mut engine,
            "[v.played.length,v.played.end(0),loopSnapshot.end(0)].join()"
        ),
        "1,1,1"
    );
}

#[test]
fn play_settlements_survive_replacement_in_task_order_without_stale_events() {
    let runtime = runtime();
    let (mut engine, _tasks) = page(&runtime, "https://media.test/");
    eval(
        &mut engine,
        r#"
        globalThis.v=document.createElement("video");
        document.body.append(v); v.muted=true;
        globalThis.playLog=[];
        v.onpause=v.onplaying=v.onerror=()=>playLog.push("stale");
        for (let i=0;i<3;++i) {
            v.play().then(()=>playLog.push("played"),e=>playLog.push(i+e.name));
            v.pause();
        }
        v.load();
    "#,
        "replace during pause",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(&mut engine, "playLog.join()"),
        "0AbortError,1AbortError,2AbortError"
    );
    eval(
        &mut engine,
        r#"
        playLog.length=0;
        v.src="";
        v.play().then(()=>playLog.push("played"),e=>playLog.push(e.name));
        queueMicrotask(()=>{v.removeAttribute("src");v.load()});
    "#,
        "replace after failed selection",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(&mut engine, "playLog.join()"),
        "NotSupportedError"
    );
    eval(
        &mut engine,
        "while(__trust.hasPlatformTask())__trust.runPlatformTask()",
        "drain stale tasks",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(&mut engine, "playLog.join()"),
        "NotSupportedError"
    );
    let conversion = string_value(
        &mut engine,
        r#"(()=>{
        let count=0;
        for(const key of ["volume","playbackRate","defaultPlaybackRate","currentTime"]){
            for (const n of [1n,Object(1n),{valueOf(){return 1n}}]){
                try{v[key]=n;}catch(e){if(e instanceof TypeError)count++}
            }
        }
        return count;
    })()"#,
    );
    assert_eq!(conversion, "12");
}

#[test]
fn play_settlements_resolve_taken_promises_before_new_load_events() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        &format!(
            r#"
        globalThis.v=document.body.appendChild(document.createElement("video"));
        v.muted=true; v.src="{base}/av1_mp3.mp4";
    "#
        ),
        "prepare",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "v.readyState===4");
    eval(
        &mut engine,
        r#"
        globalThis.result=[];
        v.onplaying=()=>result.push('stale');
        v.play().then(()=>result.push('first'),e=>result.push(e.name));
        v.play().then(()=>result.push('second'),e=>result.push(e.name));
        v.load();
    "#,
        "replace",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(string_value(&mut engine, "result.join()"), "first,second");
}

#[test]
fn a_video_loads_plays_and_ends() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        "globalThis.v = document.createElement('video'); document.body.appendChild(v);",
        "video",
    )
    .unwrap();
    watch(&mut engine, "v");
    eval(
        &mut engine,
        &format!("v.muted = true; v.src = '{base}/av1_mp3.mp4';"),
        "load",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.includes('canplaythrough')",
    );
    // Bare insertion leaves NETWORK_EMPTY. The first src change has no
    // old resource to empty. The volumechange task queued before the
    // load is discarded with the element's other pending
    // tasks (#media-element-load-algorithm). The suspend event is the
    // resource being completely fetched, whenever that happens.
    assert_eq!(
        string_value(&mut engine, "log.filter(t => t !== 'suspend').join('|')"),
        "loadstart|durationchange|resize|loadedmetadata|loadeddata|canplay|canplaythrough"
    );
    assert_eq!(string_value(&mut engine, "v.readyState"), "4");
    assert_eq!(
        string_value(&mut engine, "v.networkState === 1 || v.networkState === 2"),
        "true"
    );
    assert_eq!(string_value(&mut engine, "v.duration"), "1");
    assert_eq!(
        string_value(&mut engine, "[v.videoWidth, v.videoHeight].join()"),
        "96,64"
    );
    assert_eq!(string_value(&mut engine, "v.paused"), "true");
    assert_eq!(
        string_value(&mut engine, "v.currentSrc"),
        format!("{base}/av1_mp3.mp4")
    );
    assert_eq!(
        string_value(
            &mut engine,
            "v.audioTracks.length + ',' + v.videoTracks.length"
        ),
        "1,1"
    );
    assert_eq!(
        string_value(&mut engine, "v.seekable.length && v.seekable.end(0)"),
        "1"
    );
    eval(
        &mut engine,
        "log.length = 0; v.play().then(() => log.push('resolved'));",
        "play",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('ended')");
    assert_eq!(
        string_value(
            &mut engine,
            "log.filter(t => t !== 'canplaythrough' && t !== 'canplay').join('|')"
        ),
        "play|playing|resolved|pause|ended"
    );
    assert_eq!(string_value(&mut engine, "v.paused && v.ended"), "true");
    assert_eq!(string_value(&mut engine, "v.readyState"), "2");
    assert_eq!(string_value(&mut engine, "v.currentTime"), "1");
    assert_eq!(
        string_value(
            &mut engine,
            "v.played.length === 1 && v.played.end(0) === 1"
        ),
        "true"
    );
    assert!(
        string_value(&mut engine, "v.getVideoPlaybackQuality().totalVideoFrames")
            .parse::<u32>()
            .unwrap()
            >= 8
    );
    // Seeking back, accurately.
    eval(&mut engine, "log.length = 0; v.currentTime = 0.25;", "seek").unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.includes('seeked')&&log.includes('canplay')",
    );
    assert_eq!(
        string_value(&mut engine, "log.filter(e=>e!=='canplaythrough').join('|')"),
        "seeking|seeked|canplay"
    );
    assert_eq!(string_value(&mut engine, "v.currentTime"), "0.25");
    assert_eq!(string_value(&mut engine, "v.ended || v.seeking"), "false");
    // Moving away from the end must not restart native playback.
    std::thread::sleep(Duration::from_millis(65));
    assert_eq!(
        string_value(&mut engine, "[v.paused,v.currentTime].join()"),
        "true,0.25"
    );
    // HTML #reaches-the-end also applies to a paused seek.
    eval(
        &mut engine,
        "log.length=0; v.currentTime = v.duration;",
        "seek-end",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('ended')");
    assert_eq!(
        string_value(
            &mut engine,
            "[v.currentTime,v.ended,v.readyState,v.paused,log.includes('waiting')].join()"
        ),
        "1,true,2,true,false"
    );
}

/// HTML #concept-media-load-resource, mode remote: a user agent that will
/// not fetch the resource until the user requests it (the preload
/// attribute's None state) sets networkState to NETWORK_IDLE, fires
/// `suspend` and stops delaying the load event; playback, or a preload
/// state that wants data, resumes the fetch. erome's albums hold sixty-one
/// such videos, which all fetched and decoded at once.
#[test]
fn preload_none_fetches_nothing_until_playback_is_requested() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        &format!(
            "globalThis.v = document.createElement('video'); v.preload = 'none'; v.muted = true; \
             v.src = '{base}/av1_mp3.mp4?play'; document.body.appendChild(v); \
             globalThis.w = document.createElement('video'); w.preload = 'none'; \
             w.src = '{base}/av1_mp3.mp4?preload'; document.body.appendChild(w);"
        ),
        "videos",
    )
    .unwrap();
    watch(&mut engine, "v");
    eval(
        &mut engine,
        "w.addEventListener('suspend', () => log.push('w:suspend')); \
         w.addEventListener('loadedmetadata', () => log.push('w:loadedmetadata'));",
        "listeners",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.includes('suspend') && log.includes('w:suspend')",
    );
    // Give a fetch every chance to start.
    let waited = Instant::now() + Duration::from_millis(300);
    while Instant::now() < waited {
        run_until(&runtime, &mut engine, &mut tasks, "true");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        string_value(&mut engine, "log.join('|')"),
        "loadstart|suspend|w:suspend"
    );
    assert_eq!(
        string_value(
            &mut engine,
            "[v.networkState, v.readyState, w.networkState].join()"
        ),
        "1,0,1"
    );
    assert_eq!(served("?play") + served("?preload"), 0);
    // Script requesting playback is the user agent's event.
    eval(&mut engine, "v.play();", "play").unwrap();
    assert_eq!(string_value(&mut engine, "v.networkState"), "2");
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('playing')");
    assert!(served("?play") > 0);
    assert_eq!(served("?preload"), 0);
    // A preload state other than None wants the data after all.
    eval(&mut engine, "w.preload = 'metadata';", "preload").unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.includes('w:loadedmetadata')",
    );
    assert!(served("?preload") > 0);
}

#[test]
fn unsupported_resources_fail_and_sources_fall_through() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    // A src that is not media: the dedicated media source failure steps.
    eval(
        &mut engine,
        &format!(
            "globalThis.a = document.createElement('video'); document.body.appendChild(a); \
             a.addEventListener('error', () => log.push('error ' + a.error.code + ' ' + a.networkState)); \
             a.src = '{base}/missing.mp4';"
        ),
        "missing",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.length > 0");
    assert_eq!(string_value(&mut engine, "log.join('|')"), "error 4 3");
    eval(
        &mut engine,
        "a.muted = true; a.play().catch(e => log.push(e.name));",
        "play rejected",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.length > 1");
    assert_eq!(string_value(&mut engine, "log[1]"), "NotSupportedError");
    // Source children: a type that cannot play is skipped without a fetch,
    // a missing resource fails with an error at its source, the third plays.
    eval(
        &mut engine,
        &format!(
            "log.length = 0; globalThis.b = document.createElement('audio'); \
             for (const [src, type] of [['x.flv', 'video/x-flv'], ['missing.mp3', ''], ['sine.mp3', 'audio/mpeg']]) {{ \
               const s = document.createElement('source'); s.src = '{base}/' + src; \
               if (type) s.type = type; s.onerror = () => log.push('source error ' + src); b.appendChild(s); }} \
             b.onloadedmetadata = () => log.push('metadata ' + b.currentSrc.split('/').pop()); \
             document.body.appendChild(b);"
        ),
        "sources",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.some(t => t.startsWith('metadata'))",
    );
    assert_eq!(
        string_value(&mut engine, "log.join('|')"),
        "source error x.flv|source error missing.mp3|metadata sine.mp3"
    );
    assert_eq!(string_value(&mut engine, "b.error"), "null");
}

#[test]
fn can_play_type_reports_the_decoders() {
    let runtime = runtime();
    let (mut engine, _tasks) = page(&runtime, "http://127.0.0.1/page.html");
    let answer = |engine: &mut trust_js::Engine, type_: &str| {
        string_value(
            engine,
            &format!("document.createElement('video').canPlayType('{type_}')"),
        )
    };
    assert_eq!(
        answer(&mut engine, "video/mp4; codecs=\"av01.0.04M.08\""),
        "probably"
    );
    assert_eq!(answer(&mut engine, "audio/ogg; codecs=vorbis"), "probably");
    assert_eq!(answer(&mut engine, "video/webm"), "maybe");
    assert_eq!(answer(&mut engine, "video/x-flv"), "");
    assert_eq!(answer(&mut engine, "application/octet-stream"), "");
}

#[test]
fn audible_autoplay_needs_activation_and_muted_autoplay_plays() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        &format!(
            "globalThis.loud = document.createElement('video'); loud.src = '{base}/av1_mp3.mp4'; \
             document.body.appendChild(loud); \
             loud.play().catch(e => log.push('loud ' + e.name)); \
             globalThis.quiet = document.createElement('video'); quiet.muted = true; quiet.autoplay = true; \
             quiet.onplaying = () => log.push('quiet playing'); quiet.src = '{base}/av1_mp3.mp4'; \
             document.body.appendChild(quiet);"
        ),
        "autoplay",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "quiet.readyState===4");
    eval(&mut engine, "__trust.updateIntersections()", "first sample").unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.length >= 2");
    assert_eq!(
        string_value(&mut engine, "log.sort().join('|')"),
        "loud NotAllowedError|quiet playing"
    );
    assert_eq!(string_value(&mut engine, "quiet.paused"), "false");
}

/// HTML #ready-states. Muted autoplay may pause and resume at the
/// viewport boundary, but a manual playback request takes precedence.
#[test]
fn muted_autoplay_respects_the_viewport_and_explicit_playback() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        &format!(
            r#"
        globalThis.v=document.createElement("video");
        v.autoplay=true;
        v.muted=true;
        v.loop=true;
        v.hidden=true;
        v.onplaying=()=>log.push("playing");
        v.onpause=()=>log.push("pause");
        v.src="{base}/av1.mp4";
        document.body.appendChild(v);
        globalThis.sample=hidden=>{{v.hidden=hidden; __trust.updateIntersections();}};
    "#
        ),
        "autoplay",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "v.readyState===4");
    for (action, events, paused) in [
        ("sample(true)", "", true),
        ("sample(false)", "playing", false),
        ("sample(true)", "playing,pause", true),
        ("sample(false)", "playing,pause,playing", false),
        (
            "sample(true);v.pause();sample(false)",
            "playing,pause,playing,pause",
            true,
        ),
        (
            "v.play().catch(()=>{})",
            "playing,pause,playing,pause,playing",
            false,
        ),
        ("sample(true)", "playing,pause,playing,pause,playing", false),
    ] {
        eval(&mut engine, action, "viewport change").unwrap();
        run_until(
            &runtime,
            &mut engine,
            &mut tasks,
            &format!("log.join()==='{events}'"),
        );
        assert_eq!(
            string_value(&mut engine, "v.paused"),
            paused.to_string(),
            "{action}"
        );
    }
    assert_eq!(
        string_value(&mut engine, "__trust.hasIntersectionObserver()"),
        "false"
    );
}

/// A muted tab (HTML #effective-media-volume: the user overrides the
/// volume) silences its players and audio contexts, those it has and those
/// it creates, and unmuting brings them back; the page observes none of it.
#[test]
fn a_muted_traversable_silences_its_players_and_audio_contexts_unobserved() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        &format!(
            "globalThis.v = document.createElement('video'); v.src = '{base}/av1_mp3.mp4'; \
             document.body.appendChild(v); globalThis.context = new AudioContext();"
        ),
        "media",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "v.readyState >= 1");
    let mutes = |engine: &mut trust_js::Engine| {
        let state = engine.host_mut::<HostState>().unwrap();
        (state.media.player_mutes(), state.webaudio.context_mutes())
    };
    let set_muted = |engine: &mut trust_js::Engine, muted: bool| {
        let state = engine.host_mut::<HostState>().unwrap();
        let traversable = state.traversables.selected;
        state.set_traversable_muted(traversable, muted);
    };
    assert_eq!(mutes(&mut engine), (vec![false], vec![false]));
    set_muted(&mut engine, true);
    assert_eq!(mutes(&mut engine), (vec![true], vec![true]));
    // New players and contexts of a muted traversable start muted.
    eval(
        &mut engine,
        &format!(
            "globalThis.w = document.createElement('video'); w.src = '{base}/av1_mp3.mp4'; \
             document.body.appendChild(w); globalThis.later = new AudioContext();"
        ),
        "more media",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "w.readyState >= 1");
    assert_eq!(mutes(&mut engine), (vec![true, true], vec![true, true]));
    assert_eq!(
        string_value(&mut engine, "[v.muted, v.volume, w.muted, w.volume].join()"),
        "false,1,false,1",
        "the user agent's mute is not the element's"
    );
    set_muted(&mut engine, false);
    assert_eq!(mutes(&mut engine), (vec![false, false], vec![false, false]));
}

/// The video element is a 96×64 replaced box (its video's natural size)
/// whose paint is the player's current frame: rendering the live document
/// through the desktop's display list and CPU rasterizer shows the frame.
#[test]
fn a_video_paints_its_frames() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        &format!(
            "document.body.style.margin = '0'; document.body.style.background = 'white'; \
             globalThis.v = document.createElement('video'); v.muted = true; \
             v.oncanplaythrough = () => log.push('ready'); v.src = '{base}/av1.mp4'; \
             document.body.appendChild(v);"
        ),
        "video",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('ready')");
    // HTML #the-video-element: the natural size is the video's.
    let rect = string_value(
        &mut engine,
        "(r => [r.width, r.height].join())(v.getBoundingClientRect())",
    );
    assert_eq!(rect, "96,64");
    let dom = engine.host_mut::<HostState>().unwrap().dom.clone();
    let base_url = url::Url::parse(&base).unwrap();
    let frame = crate::render::headless::render_dom_with_resources(
        &dom.borrow(),
        &base_url,
        crate::core::CssSize::new(160.0, 120.0),
        &[],
        &Default::default(),
        &Default::default(),
        Default::default(),
    )
    .unwrap();
    let pixel = |x: u32, y: u32| {
        let index = ((y * frame.size.width + x) * 4) as usize;
        [
            frame.pixels[index],
            frame.pixels[index + 1],
            frame.pixels[index + 2],
        ]
    };
    // Outside the video: the page background.
    assert_eq!(pixel(140, 100), [255, 255, 255]);
    // Inside: the first frame of testsrc2, which is not a flat white page.
    let inside: Vec<[u8; 3]> = (0..8).map(|i| pixel(6 + i * 11, 30)).collect();
    assert!(inside.iter().any(|p| *p != [255, 255, 255]), "{inside:?}");
    assert!(inside.windows(2).any(|w| w[0] != w[1]), "flat {inside:?}");
}

/// HTML #url-and-history-update-steps: `history.pushState()` sets the
/// Document's URL and nothing else, so a playing video keeps its box (its
/// natural size) and keeps painting its frames. A player that pushes its
/// own `/details/ID/FILE` URL as playback starts (archive.org's JW Player)
/// lost the frame surface when the URL change retired the Document's media
/// state: the video went on playing, drawn nowhere.
#[test]
fn a_video_keeps_painting_after_a_same_document_url_change() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/details/clip"));
    eval(
        &mut engine,
        &format!(
            "document.body.style.margin = '0'; document.body.style.background = 'black'; \
             globalThis.v = document.createElement('video'); v.muted = true; \
             v.oncanplaythrough = () => log.push('ready'); v.src = '{base}/av1.mp4'; \
             document.body.appendChild(v);"
        ),
        "video",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('ready')");
    let dom = engine.host_mut::<HostState>().unwrap().dom.clone();
    let base_url = url::Url::parse(&base).unwrap();
    let paint = |engine: &mut trust_js::Engine| {
        let rect = string_value(
            engine,
            "(r => [r.width, r.height].join())(v.getBoundingClientRect())",
        );
        let frame = crate::render::headless::render_dom_with_resources(
            &dom.borrow(),
            &base_url,
            crate::core::CssSize::new(160.0, 120.0),
            &[],
            &Default::default(),
            &Default::default(),
            Default::default(),
        )
        .unwrap();
        let pixel = |x: u32, y: u32| {
            let index = ((y * frame.size.width + x) * 4) as usize;
            [
                frame.pixels[index],
                frame.pixels[index + 1],
                frame.pixels[index + 2],
            ]
        };
        // Outside the 96x64 video the page is black; inside, the first
        // frame of testsrc2 (colour bars) is not.
        assert_eq!(pixel(140, 100), [0, 0, 0]);
        let inside: Vec<[u8; 3]> = (0..8).map(|i| pixel(6 + i * 11, 30)).collect();
        (rect, inside.iter().any(|p| *p != [0, 0, 0]))
    };
    assert_eq!(paint(&mut engine), ("96,64".to_string(), true));
    // The page's `history.pushState()` updates the arena synchronously.
    eval(
        &mut engine,
        "history.pushState(null, '', '/details/clip/episode.avi');",
        "pushState",
    )
    .unwrap();
    let updates = crate::js::decode_history_updates(&string_value(
        &mut engine,
        "__trust.takeHistoryUpdates()",
    ));
    assert_eq!(updates.len(), 1, "{updates:?}");
    let crate::history::Change::Update { url, .. } = &updates[0] else {
        panic!("expected history update")
    };
    assert!(url.ends_with("/details/clip/episode.avi"));
    assert_eq!(dom.borrow().doc_url().unwrap().as_str(), url);
    assert_eq!(
        paint(&mut engine),
        ("96,64".to_string(), true),
        "the video still shows its frames and its natural size after the push"
    );
}

/// HTML #expose-a-user-interface-to-the-user: the controls attribute shows
/// the user agent's controls over the element; pressing them operates the
/// element through the DOM API and dispatches no page events.
#[test]
fn native_controls_draw_and_operate_the_element() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        &format!(
            "document.body.style.margin = '0'; document.body.style.background = 'white'; \
             globalThis.v = document.createElement('video'); v.controls = true; v.muted = true; \
             v.style.width = '320px'; v.style.height = '180px'; \
             for (const t of ['pointerdown', 'mousedown', 'click', 'play', 'volumechange']) \
               v.addEventListener(t, () => log.push(t)); \
             v.oncanplaythrough = () => log.push('ready'); v.src = '{base}/av1.mp4'; \
             document.body.appendChild(v);"
        ),
        "video",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('ready')");
    let dom = engine.host_mut::<HostState>().unwrap().dom.clone();
    let video = {
        let dom = dom.borrow();
        dom.descendants(crate::dom::DOCUMENT)
            .find(|&node| dom.tag_name(node) == Some("video"))
            .unwrap()
    };
    let controls = dom
        .borrow()
        .media_presentation(video)
        .and_then(|p| p.controls)
        .unwrap();
    assert!(controls.paused && controls.visible && controls.muted);
    assert_eq!(controls.duration, 1.0);
    let frame = crate::render::headless::render_dom_with_resources(
        &dom.borrow(),
        &url::Url::parse(&base).unwrap(),
        crate::core::CssSize::new(400.0, 240.0),
        &[],
        &Default::default(),
        &Default::default(),
        Default::default(),
    )
    .unwrap();
    let pixel = |x: u32, y: u32| {
        let index = ((y * frame.size.width + x) * 4) as usize;
        [
            frame.pixels[index],
            frame.pixels[index + 1],
            frame.pixels[index + 2],
        ]
    };
    // The bar darkens the bottom 36 px of the box; the play triangle is
    // white at its centre.
    let bar = pixel(200, 165);
    assert!(bar.iter().all(|&c| c < 200), "{bar:?}");
    assert_eq!(pixel(19, 162), [255, 255, 255]);
    // Press play: the element plays, and the page sees no pointer events.
    eval(
        &mut engine,
        "log.length = 0; __trust.pointerButton(v.__id, true, 18, 162); __trust.pointerButton(v.__id, false, 18, 162);",
        "press play",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('play')");
    assert_eq!(string_value(&mut engine, "v.paused"), "false");
    assert_eq!(
        string_value(&mut engine, "log.filter(t => t !== 'play').join()"),
        ""
    );
    // Mute toggles through the muted attribute's IDL state.
    eval(
        &mut engine,
        "log.length = 0; __trust.pointerButton(v.__id, true, 54, 162); __trust.pointerButton(v.__id, false, 54, 162);",
        "press mute",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.includes('volumechange')",
    );
    assert_eq!(string_value(&mut engine, "v.muted"), "false");
}

/// Media Source Extensions end to end: a MediaSource object URL attaches,
/// SourceBuffers take fragmented MP4 from fetch(), and the element plays
/// what was appended (local w3c/media-source@8e0611a).
#[test]
fn media_source_extensions_play_appended_media() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        &format!(
            r#"globalThis.v = document.createElement('video'); document.body.appendChild(v);
            globalThis.ms = new MediaSource();
            log.push('supported ' + MediaSource.isTypeSupported('video/mp4; codecs="av01.0.00M.08"')
                + ' ' + MediaSource.isTypeSupported('video/mp4; codecs="bogus"') + ' ' + ms.readyState);
            const append = (sb, bytes) => new Promise(resolve => {{
                sb.addEventListener('updateend', resolve, {{once: true}}); sb.appendBuffer(bytes); }});
            ms.addEventListener('sourceopen', async () => {{
                log.push('sourceopen ' + ms.readyState + ' ' + ms.duration);
                URL.revokeObjectURL(v.src);
                const video = ms.addSourceBuffer('video/mp4; codecs="av01.0.00M.08"');
                const audio = ms.addSourceBuffer('audio/mp4; codecs="flac"');
                for (const sb of [video, audio]) for (const type of ['updatestart', 'update', 'updateend'])
                    sb.addEventListener(type, () => log.push((sb === video ? 'video ' : 'audio ') + type));
                const [vb, ab] = await Promise.all(['mse_video.mp4', 'mse_audio.mp4'].map(
                    name => fetch('{base}/' + name).then(r => r.arrayBuffer())));
                await append(video, vb);
                log.push('video buffered ' + video.buffered.length + ' ' + video.buffered.start(0) + '-' + video.buffered.end(0)
                    + ' tracks ' + video.videoTracks.length + ' ' + v.videoTracks.length + ' ' + (v.videoTracks[0].sourceBuffer === video));
                await append(audio, new Uint8Array(ab));
                log.push('element buffered ' + v.buffered.length + ' ' + v.buffered.end(0) + ' ' + (v.buffered === v.buffered)
                    + ' active ' + ms.activeSourceBuffers.length);
                ms.endOfStream();
                log.push('ended ' + ms.readyState + ' ' + ms.duration + ' ' + v.duration);
            }});
            ms.addEventListener('sourceended', () => log.push('sourceended'));
            for (const type of ['loadedmetadata', 'durationchange', 'canplaythrough', 'ended', 'error'])
                v.addEventListener(type, () => log.push(type + ' ' + v.readyState));
            v.muted = true;
            v.src = URL.createObjectURL(ms);"#
        ),
        "media source",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.some(t => t.startsWith('ended '))",
    );
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.some(t => t.startsWith('canplaythrough'))",
    );
    let log = string_value(&mut engine, "log.join('|')");
    assert!(
        log.starts_with("supported true false closed|sourceopen open NaN|"),
        "{log}"
    );
    // The first initialization segment set the duration (Infinity): its
    // durationchange is queued during the append.
    assert!(
        log.contains("video updatestart|durationchange 0|video update|video updateend|"),
        "{log}"
    );
    assert!(
        log.contains("video buffered 1 0-2 tracks 1 1 true"),
        "{log}"
    );
    assert!(log.contains("element buffered 1 2 true active 2"), "{log}");
    assert!(log.contains("ended ended 2 2"), "{log}");
    // Metadata waited for both initialization segments; endOfStream() set
    // the duration from Infinity to 2.
    assert!(
        log.contains("audio updatestart|loadedmetadata 1|audio update|"),
        "{log}"
    );
    assert!(log.contains("sourceended|durationchange 1|"), "{log}");
    assert_eq!(
        string_value(&mut engine, "v.seekable.length && v.seekable.end(0)"),
        "2"
    );
    eval(&mut engine, "log.length = 0; v.play();", "play").unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.some(t => t.startsWith('ended'))",
    );
    assert_eq!(string_value(&mut engine, "v.currentTime"), "2");
    // A new load detaches the MediaSource.
    eval(&mut engine, "log.length = 0; ms.addEventListener('sourceclose', () => log.push('sourceclose ' + ms.readyState + ' ' + ms.sourceBuffers.length)); v.removeAttribute('src'); v.load();", "detach").unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.some(t => t.startsWith('sourceclose'))",
    );
    assert_eq!(
        string_value(&mut engine, "log.join('|')"),
        "sourceclose closed 0"
    );
    assert_eq!(string_value(&mut engine, "String(ms.duration)"), "NaN");
}

/// MSE's append error: bytes that are not the byte stream format end the
/// stream with a decode error, which fails a media element that has no
/// metadata yet.
#[test]
fn media_source_append_errors_fail_the_element() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        r#"globalThis.v = document.createElement('video'); document.body.appendChild(v);
        globalThis.ms = new MediaSource();
        ms.addEventListener('sourceopen', () => {
            const sb = ms.addSourceBuffer('video/webm; codecs="vp9"');
            for (const type of ['error', 'updateend']) sb.addEventListener(type, () => log.push(type + ' ' + sb.updating));
            // Not an EBML element: no valid element ID starts with 0.
            sb.appendBuffer(new Uint8Array(8));
            try { sb.appendBuffer(new Uint8Array(1)); } catch (e) { log.push(e.name); }
            try { sb.appendBuffer('text'); } catch (e) { log.push(e.name); }
            try { ms.addSourceBuffer('video/x-nope'); } catch (e) { log.push(e.name); }
        });
        ms.addEventListener('sourceended', () => log.push('sourceended ' + ms.readyState));
        v.addEventListener('error', () => log.push('element error ' + v.error.code));
        v.src = URL.createObjectURL(ms);"#,
        "append error",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.some(t => t.startsWith('element error'))",
    );
    assert_eq!(
        string_value(&mut engine, "log.join('|')"),
        "InvalidStateError|TypeError|NotSupportedError|error false|updateend false|sourceended ended|element error 4"
    );
}

/// Media Capabilities (local w3c/media-capabilities@dbc6ff7): decodingInfo()
/// answers from the decoders the host has and rejects invalid
/// configurations.
#[test]
fn media_capabilities_report_the_decoders() {
    // Learn first whether the hardware device decodes AV1, which the
    // answers below depend on, rather than racing the background probe.
    #[cfg(target_os = "linux")]
    if let Some(library) = crate::media::decode::ffmpeg::Library::get() {
        library.hardware_decodes(crate::media::decode::ffmpeg::CodecId::Av1);
    }
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        r#"const mc = navigator.mediaCapabilities;
        log.push(String(mc === navigator.mediaCapabilities && mc instanceof MediaCapabilities));
        const video = (contentType, width = 1280, height = 720) => ({contentType, width, height, bitrate: 2e6, framerate: 30});
        (async () => {
            for (const config of [
                {type: 'media-source', video: video('video/mp4; codecs="av01.0.05M.08"'), audio: {contentType: 'audio/mp4; codecs="flac"'}},
                {type: 'file', audio: {contentType: 'audio/ogg; codecs="vorbis"', channels: '2', samplerate: 44100}},
                {type: 'media-source', audio: {contentType: 'audio/ogg; codecs="vorbis"'}},
                {type: 'webrtc', video: video('video/webm; codecs="vp9"')},
                {type: 'file', video: video('video/mp4; codecs="av01.0.05M.08"', 7680, 4320)},
            ]) {
                const info = await mc.decodingInfo(config);
                log.push([info.supported, info.smooth, info.powerEfficient, info.keySystemAccess, info.configuration.type].join());
            }
            for (const config of [undefined, {type: 'file'}, {type: 'file', video: video('video/mp4')},
                {type: 'file', video: {...video('video/webm; codecs="vp9"'), framerate: 0}},
                {type: 'bogus', audio: {contentType: 'audio/mpeg'}},
                {type: 'file', video: {...video('video/webm; codecs="vp9"'), scalabilityMode: 'L1T1'}}]) {
                try { await mc.decodingInfo(config); log.push('resolved'); } catch (e) { log.push(e.name); }
            }
            const encoding = await mc.encodingInfo({type: 'record', audio: {contentType: 'audio/webm; codecs="opus"'}});
            log.push('encoding ' + encoding.supported + ' ' + Object.keys(encoding).join());
            log.push('done');
        })();"#,
        "media capabilities",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('done')");
    // AV1 is power efficient, and smooth even at 8K, where this machine's
    // GPU decodes it; the answer follows what the registry learned.
    let av1 = crate::media::codec::parse("av01.0.05M.08").unwrap();
    let hardware = crate::media::decode::Registry::get().hardware(&av1);
    assert_eq!(
        string_value(&mut engine, "log.join('|')"),
        format!(
            "true|true,true,{hardware},,media-source|true,true,true,,file|false,false,false,,media-source|\
             false,false,false,,webrtc|true,{hardware},{hardware},,file|TypeError|TypeError|TypeError|TypeError|TypeError|TypeError|\
             encoding false powerEfficient,smooth,supported|done"
        )
    );
}

/// Exercise the installed CDM without contacting a license server or
/// requiring a media account. The PSSH names a synthetic test key ID.
#[test]
fn optional_widevine_session_and_capabilities() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(&mut engine, r#"
        (async () => {
            const name = 'com.widevine.alpha';
            const contentType = 'video/mp4; codecs="av01.0.00M.08"';
            const video = {contentType, width:320, height:180, bitrate:100000, framerate:24};
            const query = {type:'media-source', video, keySystemConfiguration:{keySystem:name, video:{}}};
            const info = await navigator.mediaCapabilities.decodingInfo(query);
            log.push('supported ' + info.supported);
            const config = {initDataTypes:['cenc'],videoCapabilities:[{contentType}]};
            for (const unsupported of [
                {...config, sessionTypes:['persistent-license']},
                {...config, distinctiveIdentifier:'required'},
                {...config, videoCapabilities:[{contentType, robustness:'HW_SECURE_ALL'}]}
            ]) {
                try { await navigator.requestMediaKeySystemAccess(name, [unsupported]); log.push('unexpected access'); }
                catch (e) { if (e.name !== 'NotSupportedError') throw e; }
            }
            const access = await navigator.requestMediaKeySystemAccess(name, [config]);
            log.push(info.keySystemAccess.keySystem);
            const keys = await access.createMediaKeys();
            const element = document.body.appendChild(document.createElement("video"));
            await element.setMediaKeys(keys);
            const other = document.createElement("video");
            try { await other.setMediaKeys(keys); log.push("unexpected attachment"); }
            catch (e) { if (e.name !== "QuotaExceededError") throw e; }
            if (other.mediaKeys !== null || element.mediaKeys !== keys) log.push("changed association");
            const session = keys.createSession();
            const message = new Promise(resolve=>session.addEventListener("message",resolve,{once:true}));
            const pssh='000000327073736800000000edef8ba979d64acea3c827dcd51d21ed00000012121000112233445566778899aabbccddeeff';
            await session.generateRequest('cenc', Uint8Array.from(pssh.match(/../g), pair=>parseInt(pair,16)));
            const event=await message;
            log.push(event.messageType, event.message.byteLength > 0, session.sessionId.length > 0);
            await session.close();
            log.push(await session.closed);
            await element.setMediaKeys(null);
            await other.setMediaKeys(keys);
            await other.setMediaKeys(null);
        })().catch(e=>log.push(e.name)).finally(()=>log.push("done"));
    "#,"optional CDM").unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('done')");
    let result = string_value(&mut engine, "log.join('|')");
    #[cfg(linux_cdm_host)]
    if crate::media::eme::native::capabilities().is_some_and(|caps| caps.contains("\"av01\"")) {
        assert_eq!(
            result,
            "supported true|com.widevine.alpha|license-request|true|true|closed-by-application|done"
        );
        return;
    }
    assert_eq!(result, "supported false|NotSupportedError|done");
}

/// Encrypted Media Extensions with Clear Key end to end (local
/// w3c/encrypted-media@fb9130a): MSE appends CENC-encrypted media, the
/// element fires `encrypted` with the pssh, a session's license request
/// names its key ID, and the JWK license unlocks playback.
#[test]
fn clear_key_unlocks_encrypted_media() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        &format!(
            r#"globalThis.v = document.createElement('video'); document.body.appendChild(v);
            const config = [{{initDataTypes: ['cenc'], videoCapabilities: [{{contentType: 'video/mp4; codecs="av01.0.00M.08"'}}]}}];
            const b64url = bytes => btoa(String.fromCharCode(...new Uint8Array(bytes))).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
            (async () => {{
                try {{ await navigator.requestMediaKeySystemAccess('org.example.unknown', config); }} catch (e) {{ log.push('unknown ' + e.name); }}
                try {{ await navigator.requestMediaKeySystemAccess('org.w3.clearkey', [{{videoCapabilities: [{{contentType: 'video/x-nope'}}]}}]); }}
                catch (e) {{ log.push('unsupported ' + e.name); }}
                const access = await navigator.requestMediaKeySystemAccess('org.w3.clearkey', config);
                const got = access.getConfiguration();
                log.push('access ' + access.keySystem + ' ' + got.initDataTypes.join() + ' ' + got.sessionTypes.join() + ' '
                    + got.distinctiveIdentifier + ' ' + got.videoCapabilities[0].encryptionScheme);
                const keys = await access.createMediaKeys();
                log.push('certificate ' + await keys.setServerCertificate(new Uint8Array([1])));
                await v.setMediaKeys(keys);
                log.push('attached ' + (v.mediaKeys === keys));
                v.addEventListener('encrypted', async event => {{
                    log.push('encrypted ' + event.initDataType + ' ' + event.initData.byteLength);
                    const session = keys.createSession();
                    session.addEventListener('message', async message => {{
                        const request = JSON.parse(new TextDecoder().decode(message.message));
                        log.push('message ' + message.messageType + ' ' + request.kids.join());
                        session.addEventListener('keystatuseschange', () => {{
                            for (const [kid, status] of session.keyStatuses) log.push('status ' + b64url(kid) + ' ' + status);
                        }});
                        const k = b64url(new Uint8Array([0x00,0x11,0x22,0x33,0x44,0x55,0x66,0x77,0x88,0x99,0xaa,0xbb,0xcc,0xdd,0xee,0xff]));
                        await session.update(new TextEncoder().encode(JSON.stringify({{keys: [{{kty: 'oct', k, kid: request.kids[0]}}]}})));
                        log.push('updated ' + session.sessionId + ' ' + session.keyStatuses.size);
                    }});
                    await session.generateRequest(event.initDataType, event.initData);
                }}, {{once: true}});
                v.addEventListener('waitingforkey', () => log.push('waitingforkey'));
                v.addEventListener('ended', () => log.push('ended ' + v.currentTime));
                const ms = new MediaSource();
                ms.addEventListener('sourceopen', async () => {{
                    URL.revokeObjectURL(v.src);
                    const sb = ms.addSourceBuffer('video/mp4; codecs="av01.0.00M.08"');
                    const bytes = await fetch('{base}/mse_video_cenc.mp4').then(r => r.arrayBuffer());
                    sb.appendBuffer(bytes);
                    sb.addEventListener('updateend', () => {{ ms.endOfStream(); v.play(); }}, {{once: true}});
                }});
                v.muted = true;
                v.src = URL.createObjectURL(ms);
            }})().catch(e => log.push('failed ' + e.name + ' ' + e.message));"#
        ),
        "clear key",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.some(t => t.startsWith('ended') || t.startsWith('failed'))",
    );
    let log = string_value(&mut engine, "log.join('|')");
    assert!(log.starts_with("unknown NotSupportedError|unsupported NotSupportedError|access org.w3.clearkey cenc temporary not-allowed null|certificate false|attached true|encrypted cenc 52|message license-request ASNFZ4mrze8BI0VniavN7w|"), "{log}");
    assert!(
        log.contains("status ASNFZ4mrze8BI0VniavN7w usable"),
        "{log}"
    );
    assert!(log.contains("updated 1 1"), "{log}");
    assert!(log.contains("ended 2"), "{log}");
}

/// Web Audio 1.1 (local WebAudio/web-audio-api@2047f16)
/// #MediaElementAudioSourceNode: createMediaElementSource() reroutes the
/// element's playing audio into the graph (here read by an AnalyserNode),
/// the element otherwise behaving as before; a CORS-cross-origin resource
/// plays on but is heard as silence
/// (#MediaElementAudioSourceOptions-security), and an element has one
/// such node.
#[test]
fn an_element_rerouted_into_web_audio_is_heard_in_the_graph() {
    let runtime = runtime();
    let base = serve(&runtime);
    // A second server (another port) is another origin.
    let foreign = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(
        &mut engine,
        &format!(
            "__trust.key(document.body.__id,'a','KeyA',false,false,false,false,false,false);\n\
             globalThis.ctx = new AudioContext();\n\
             globalThis.heard = (analyser) => {{ const d = new Float32Array(2048); \
                analyser.getFloatTimeDomainData(d); return d.reduce((m, x) => Math.max(m, Math.abs(x)), 0); }};\n\
             globalThis.near = document.createElement('audio'); near.loop = true; near.src = '{base}/sine.mp3';\n\
             globalThis.far = document.createElement('audio'); far.loop = true; far.src = '{foreign}/sine.mp3';\n\
             document.body.append(near, far);\n\
             globalThis.nearNode = ctx.createMediaElementSource(near);\n\
             globalThis.farNode = new MediaElementAudioSourceNode(ctx, {{mediaElement: far}});\n\
             try {{ ctx.createMediaElementSource(near); log.push('twice'); }} catch (e) {{ log.push(e.name); }}\n\
             try {{ ctx.createMediaElementSource({{}}); }} catch (e) {{ log.push(e.name); }}\n\
             globalThis.nearAnalyser = ctx.createAnalyser(); globalThis.farAnalyser = ctx.createAnalyser();\n\
             nearNode.connect(nearAnalyser); farNode.connect(farAnalyser);\n\
             near.play(); far.play();"
        ),
        "reroute",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "ctx.state === 'running' && heard(nearAnalyser) > 0.05 && far.currentTime > 0.1",
    );
    assert_eq!(
        string_value(
            &mut engine,
            "[log.filter(t => !t.includes(' ')).join(), nearNode.mediaElement === near, \
              nearNode.numberOfInputs, heard(farAnalyser), near.paused].join('|')"
        ),
        "InvalidStateError,TypeError|true|0|0|false"
    );
}

#[test]
fn webm_captions_survive_seeks_and_are_forgotten_on_replacement() {
    let runtime = runtime();
    let base = serve(&runtime);
    let other = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/player"));
    eval(
        &mut engine,
        r#"
        const v = document.body.appendChild(document.createElement('video'));
        v.muted = true;
        const ext = v.appendChild(document.createElement('track'));
        const text = v.textTracks;
        text.addEventListener("addtrack", e => {
            if (e.track.id) log.push([e.isTrusted, e.track.id, text.length].join("/"));
        });
        for (const list of [text, v.videoTracks, v.audioTracks])
            list.addEventListener("removetrack", () => log.push("removed"));
        v.src = "captions.webm";
    "#,
        "playable WebM with in-band WebVTT",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "v.readyState === 4 || v.error !== null",
    );
    assert_eq!(string_value(&mut engine, "log.join()"), "true/3/2,true/4/3");
    eval(&mut engine,r#"
        const caps = text.getTrackById("3"), metadata = text.getTrackById("4");
        const script = v.addTextTrack("captions", "Script");
        const initial = [text[0] === ext.track, text[1] === script, text[2] === caps,
            caps.kind, caps.label, caps.language, caps.mode, metadata.inBandMetadataTrackDispatchType];
        caps.mode = "showing";
        const one = caps.cues[0];
        const fields = [caps.cues.length,one.id,one.text,one.line,one.align,one.endTime];
        v.play().catch(()=>{});
        v.pause();
        v.currentTime = 0.4;
    "#,"text track metadata and seek").unwrap();
    assert_eq!(
        string_value(&mut engine, "initial.join()"),
        "true,true,true,captions,Dialogue,fr-CA,disabled,D_WEBVTT/METADATA"
    );
    assert_eq!(
        string_value(&mut engine, "fields.join()"),
        "2,a,First,85,start,0.6"
    );
    run_until(&runtime, &mut engine, &mut tasks, "!v.seeking");
    assert_eq!(
        string_value(
            &mut engine,
            "[caps.activeCues.length,caps.cues[0]===one,caps.cues.length].join()"
        ),
        "2,true,2"
    );
    eval(
        &mut engine,
        &format!("v.src = '{other}/captions.webm';"),
        "replace with opaque WebM",
    )
    .unwrap();
    assert_eq!(
        string_value(
            &mut engine,
            "[text.length,text[0]===ext.track,text[1]===script,caps.activeCues.length].join()"
        ),
        // HTML #dom-texttrack-activecues reads the active flags from
        // the start of the script, even for a now detached track.
        "2,true,true,2"
    );
    run_microtask_checkpoint(&mut engine);
    assert_eq!(string_value(&mut engine, "caps.activeCues.length"), "0");
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "v.readyState === 4 || v.error !== null",
    );
    assert_eq!(
        string_value(
            &mut engine,
            "[v.readyState,text.length,log.join()].join('|')"
        ),
        "4|2|true/3/2,true/4/3"
    );
}

#[test]
fn text_track_pending_blob_survives_revocation_and_tracks_replacement() {
    let runtime = runtime();
    let (mut engine, mut tasks) = page(&runtime, "https://example.com/test");
    eval(
        &mut engine,
        r#"
        const video = document.createElement("video");
        const source = label => URL.createObjectURL(new Blob(
            ["WEBVTT\n\n00:00.000 --> 00:02.000\n" + label + "\n"], {type:"text/vtt"}));
        function make(label, early, replace) {
            const el = document.createElement("track");
            const url = source(label);
            if (early) URL.revokeObjectURL(url);
            el.src = url + '#fragment';
            el.onload = () => log.push(el.track.cues[0].text);
            el.onerror = () => log.push("error:" + label);
            video.append(el);
            el.track.mode = "hidden";
            if (replace) {
                const next = source("replacement");
                el.src = next;
                URL.revokeObjectURL(next);
            }
            URL.revokeObjectURL(url);
        }
        make("first", false, false);
        make("expired", true, false);
        make("superseded", false, true);
    "#,
        "track URL selection",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.length === 3");
    assert_eq!(
        string_value(&mut engine, "log.sort().join()"),
        "error:expired,first,replacement"
    );
}

#[test]
fn text_track_cue_events_follow_playback_seeks_and_live_edits() {
    let runtime = runtime();
    let base = serve(&runtime);
    let (mut engine, mut tasks) = page(&runtime, &format!("{base}/page.html"));
    eval(&mut engine, r#"
        const video = document.createElement('video'), owner = document.createElement('track');
        video.muted = true;
        video.src = 'av1_mp3.mp4';
        owner.kind = 'captions';
        owner.src = 'data:text/vtt,' + encodeURIComponent('WEBVTT\n\n00:00.060 --> 00:00.135\nHello\n\n00:00.550 --> 00:00.880\nThere');
        video.append(owner);
        document.body.append(video);
        const track = owner.track;
        track.mode = 'hidden';
        track.oncuechange = () => log.push('track');
        owner.oncuechange = () => log.push('element');
        video.onseeked = () => log.push('seeked');
    "#, "hidden track").unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "owner.readyState === 2 && video.readyState >= 3",
    );
    eval(
        &mut engine,
        r#"
        const a = track.cues[0], b = track.cues[1];
        a.pauseOnExit = true;
        for (const cue of [a,b]) {
            cue.onenter = () => log.push('enter ' + cue.text);
            cue.onexit = () => log.push('exit ' + cue.text);
        }
        video.play();
    "#,
        "short cue",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "video.paused && log.includes('exit Hello')",
    );
    let events = string_value(&mut engine, "log.join('|')");
    // If a delayed task observes both boundaries, cuechange fires once.
    assert!(
        matches!(
            events.as_str(),
            "enter Hello|track|element|exit Hello|track|element"
                | "enter Hello|exit Hello|track|element"
        ),
        "{events}"
    );
    eval(
        &mut engine,
        "log.length = 0; video.currentTime = 0.63;",
        "seek",
    )
    .unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('seeked')");
    assert_eq!(
        string_value(
            &mut engine,
            "[log.join('|'),track.activeCues[0] === b].join()"
        ),
        "enter There|track|element|seeked,true"
    );
    eval(
        &mut engine,
        "log.length = 0; b.startTime = 1; a.endTime = 0.7; track.mode='showing';",
        "edit",
    )
    .unwrap();
    run_until(
        &runtime,
        &mut engine,
        &mut tasks,
        "log.includes('enter Hello')",
    );
    assert_eq!(
        string_value(
            &mut engine,
            "[track.cues[0]===a, track.activeCues[0]===a].join()"
        ),
        "true,true"
    );
    eval(&mut engine, "owner.remove()", "remove").unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(
            &mut engine,
            "[video.textTracks.length,track.activeCues.length].join()"
        ),
        "0,0"
    );
    eval(&mut engine, "video.append(owner)", "reattach").unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(string_value(&mut engine, "track.activeCues.length"), "1");
    eval(&mut engine, "video.load()", "reload").unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(string_value(&mut engine, "track.activeCues.length"), "0");
}

#[test]
fn media_caption_pixels_controls_and_accessible_transcript_follow_live_edits() {
    let runtime = runtime();
    let base = serve(&runtime);
    let base_url = url::Url::parse(&format!("{base}/page")).unwrap();
    let (mut engine, mut tasks) = page(&runtime, base_url.as_str());
    eval(&mut engine,r#"
        document.body.style.margin='0';
        const rules=document.createElement('style');
        rules.textContent = 'video::cue { font: bold 15px/18px sans-serif; color: white; background-color: #12ab78 }';
        document.head.append(rules);
        const v=document.createElement('video');
        v.id='movie';v.muted=true;v.width=320;v.height=180;
        v.src='av1.mp4';
        v.onloadeddata=()=>{v.currentTime=0.2;};
        v.onseeked=()=>log.push("seeked");
        document.body.append(v);
        const t=v.addTextTrack('captions','English','en');
        const c=new VTTCue(0,0.5,'<v Alice>Hello <b>world</b>');
        t.addCue(c);
        t.addCue(new VTTCue(0.5,1,'Second line'));
        const s=v.addTextTrack('subtitles','Spanish','es');
        s.addCue(new VTTCue(0,1,'Hola'));
        const m=v.addTextTrack('metadata');
        m.addCue(new VTTCue(0,1,'private metadata'));
        m.mode=t.mode='showing';
    "#,"video captions").unwrap();
    run_until(&runtime, &mut engine, &mut tasks, "log.includes('seeked')");
    let dom = engine.host_mut::<HostState>().unwrap().dom.clone();
    let id = dom.borrow().get_by_id("movie").unwrap();
    let render = || {
        crate::http::render_arena(
            &dom.borrow(),
            &base_url,
            crate::layout2::Viewport::new(400., 240.),
            1.,
            None,
            &Default::default(),
        )
    };
    let green = |page: &crate::http::RenderedPage| {
        let frame = crate::render::headless::render_paint(
            &page.layout.paint,
            crate::core::CssSize::new(400., 240.),
        )
        .unwrap();
        frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                (p[..3] == [0x12, 0xab, 0x78]).then_some(i / (frame.size.width as usize))
            })
            .collect::<Vec<_>>()
    };
    let first = render();
    assert_eq!(
        first.semantics.media_transcript().as_deref(),
        Some("English\nHello world\nSecond line")
    );
    assert!(
        first
            .semantics
            .nodes
            .iter()
            .any(|n| n.role == crate::accessibility::Role::Status && n.name == "Hello world")
    );
    let pixels = green(&first);
    assert!(
        pixels.len() > 100 && pixels.iter().all(|&y| (160..180).contains(&y)),
        "{:?}",
        pixels.len()
    );
    let bounds = first.layout.boxes.get(&id).unwrap().height;
    eval(
        &mut engine,
        "globalThis.captionHooks=0; Array.prototype.toJSON=Object.prototype.toJSON=()=>{++captionHooks; return 0;}; \
         c.text='Edited';c.snapToLines=false;c.line=10;v.controls=true;",
        "move and edit",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(&mut engine, "[captionHooks,typeof __media_control].join()"),
        "0,undefined"
    );
    eval(
        &mut engine,
        "delete Array.prototype.toJSON;delete Object.prototype.toJSON;",
        "restore author hooks",
    )
    .unwrap();
    let moved = render();
    assert_eq!(moved.layout.boxes.get(&id).unwrap().height, bounds);
    let pixels = green(&moved);
    assert!(
        pixels.len() > 100 && pixels.iter().all(|&y| (17..38).contains(&y)),
        "{:?}",
        pixels.len()
    );
    assert_eq!(
        moved.semantics.media_transcript().as_deref(),
        Some("English\nEdited\nSecond line")
    );
    eval(&mut engine,"v.onclick=()=>log.push('click'); __trust.pointerButton(v.__id,true,252,163);__trust.pointerButton(v.__id,false,252,163);","press CC").unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(
        string_value(&mut engine, "[t.mode,s.mode,log.includes('click')].join()"),
        "disabled,showing,false"
    );
    assert_eq!(
        render().semantics.media_transcript().as_deref(),
        Some("Spanish\nHola")
    );
    eval(
        &mut engine,
        "__trust.key(v.__id,'c','KeyC',false,false,false,false,false,false);",
        "keyboard CC",
    )
    .unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(string_value(&mut engine, "s.mode"), "disabled");
    assert_eq!(render().semantics.media_transcript(), None);
    assert!(green(&render()).is_empty());
    eval(&mut engine, "t.mode='hidden'", "keep events only").unwrap();
    run_microtask_checkpoint(&mut engine);
    assert_eq!(string_value(&mut engine, "t.activeCues.length"), "1");
    assert!(green(&render()).is_empty());
}
