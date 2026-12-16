//! A pre-warmed spare page engine, after Chromium's spare renderer.
//!
//! Every navigation runs its document in a new TRust JS engine (one ECMAScript
//! Agent) on its own page-actor thread, and nothing of an earlier document
//! survives into it. What a new Agent lacks is work that is identical for
//! every document: decoding the platform-prelude snapshot into the Agent's
//! shared program table and compiling bytecode and native code for it. Window
//! Realms of one Agent share that table (TRust JS's
//! `eval_shared_classic_snapshot_interruptible`), which is why a child Window
//! bootstraps in a fraction of the time a new Agent needs.
//!
//! A spare is a page-actor thread that does this work during idle time. It
//! creates an engine and evaluates the prelude once in a throwaway Window Realm
//! configured as `about:blank`: no author code, nothing derived from any URL.
//! It then settles that Realm's jobs, removes its host state, collects it, and
//! waits. The next navigation claims the spare and the actor continues exactly
//! as a cold one from the point where it would have created its engine: the
//! document's `HostState`, clocks, `__trust_cfg` (URL, origin, referrer,
//! secure context, cookie/storage partitions, viewport, devicePixelRatio,
//! navigation timing, time origin) and the default Realm's own platform
//! bootstrap are all created at claim time, by the same code as a cold load.
//! Only the object-free compiled code, which TRust JS validates against the live
//! Realm on every use, is shared with the warm-up.
//!
//! Invariants:
//! * at most one spare exists, and exactly one navigation claims it; the
//!   engine then belongs to that page and ends with its actor;
//! * the engine's default Realm, which becomes the page's Window, is untouched
//!   until the claim;
//! * no job, unhandled rejection, host state or Realm of the warm-up survives
//!   it; an unsuccessful warm-up releases its engine and ends the worker.

use super::*;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, mpsc};

/// `SpareEngine::state`: building the engine and the process-wide prelude
/// snapshot. A claim now skips the warm-up bootstrap; nothing is wasted.
const PREPARING: u8 = 0;
/// Bootstrapping and discarding the warm-up Realm. A navigation does not wait
/// for this: it runs cold, and the spare remains for the next one.
const WARMING: u8 = 1;
/// The shared program table is warm and the warm-up Realm is gone.
const WARM: u8 = 2;
/// The worker has released its engine and closed its receiver.
const STOPPED: u8 = 3;
/// A navigation owns this spare.
const CLAIMED: u8 = 4;

fn state_name(state: u8) -> &'static str {
    match state {
        PREPARING => "preparing",
        WARMING => "warming",
        WARM => "warm",
        STOPPED => "stopped",
        _ => "claimed",
    }
}

/// The waiting half of a spare actor, owned by the spare slot until a
/// navigation claims it.
pub(super) struct SpareEngine {
    claims: mpsc::Sender<desktop::PageStart>,
    interrupt: Arc<trust_js::RuntimeInterrupt>,
    state: Arc<AtomicU8>,
}

impl SpareEngine {
    /// Start a spare actor thread; it warms its engine immediately.
    pub(super) fn spawn() -> Option<Self> {
        Self::spawn_with(warm)
    }

    fn spawn_with(
        warm_up: impl FnOnce(&mut trust_js::Engine, &'static [u8]) -> Result<(), String>
        + Send
        + 'static,
    ) -> Option<Self> {
        struct StopOnExit<'a>(&'a AtomicU8);
        impl Drop for StopOnExit<'_> {
            fn drop(&mut self) {
                crate::release_allocator_memory();
                self.0.store(STOPPED, Ordering::Release);
            }
        }

        let interrupt = Arc::new(trust_js::RuntimeInterrupt::default());
        let state = Arc::new(AtomicU8::new(PREPARING));
        let (claims, receiver) = mpsc::channel();
        let actor_interrupt = interrupt.clone();
        let actor_state = state.clone();
        crate::page_threads::spawn(
            desktop::page_thread_builder(),
            interrupt.clone(),
            None,
            move || {
                // run owns both the receiver and the engine. Its return or
                // unwind releases them before this guard publishes STOPPED.
                let _stop_on_exit = StopOnExit(&actor_state);
                run(receiver, actor_interrupt, &actor_state, warm_up);
            },
        )
        .ok()?;
        Some(Self {
            claims,
            interrupt,
            state,
        })
    }

    /// The engine's interrupt, which the claiming page's handles keep.
    pub(super) fn interrupt(&self) -> Arc<trust_js::RuntimeInterrupt> {
        self.interrupt.clone()
    }

    /// Reserve a preparing or warm spare for one navigation. Returns the
    /// state at the reservation attempt.
    fn reserve(&self) -> Result<u8, u8> {
        let mut current = self.state.load(Ordering::Acquire);
        loop {
            if !matches!(current, PREPARING | WARM) {
                return Err(current);
            }
            match self.state.compare_exchange_weak(
                current,
                CLAIMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(current),
                Err(actual) => current = actual,
            }
        }
    }

    fn stopped(&self) -> bool {
        self.state.load(Ordering::Acquire) == STOPPED
    }

    /// Hand one document to this reserved spare. On success the caller's page
    /// handle must own the returned interrupt: it is the engine's, and
    /// cancelling it retires the page. A spare whose thread has ended returns
    /// the document.
    pub(super) fn claim(
        self,
        start: desktop::PageStart,
        cache: &Arc<crate::http::PageCache>,
    ) -> Result<Arc<trust_js::RuntimeInterrupt>, Box<desktop::PageStart>> {
        crate::page_threads::attach_cache(&self.interrupt, cache);
        match self.claims.send(start) {
            Ok(()) => Ok(self.interrupt),
            Err(mpsc::SendError(start)) => Err(Box::new(start)),
        }
    }
}

/// The spare actor thread: warm, wait for exactly one claim, then run that
/// document's actor on the warmed engine. Dropping the slot's sender (shutdown
/// or policy change) ends a waiting spare.
fn run(
    claims: mpsc::Receiver<desktop::PageStart>,
    interrupt: Arc<trust_js::RuntimeInterrupt>,
    state: &AtomicU8,
    warm_up: impl FnOnce(&mut trust_js::Engine, &'static [u8]) -> Result<(), String>,
) {
    let trace = std::env::var_os("TRUST_NET_TRACE").is_some();
    let started = Instant::now();
    let mut engine = trust_js::Engine::new_with_interrupt(interrupt.clone());
    let engine_ms = started.elapsed().as_millis();
    // The process-wide prelude snapshot is compiled once, by whichever engine
    // asks first; any claimed page needs it, so this is never wasted.
    let snapshot = platform_prelude_snapshot();
    let snapshot_ms = started.elapsed().as_millis() - engine_ms;
    // A navigation that reserved the spare meanwhile would only wait for a
    // throwaway bootstrap: its own bootstrap compiles the same code.
    let warming = state
        .compare_exchange(PREPARING, WARMING, Ordering::AcqRel, Ordering::Acquire)
        .is_ok();
    if warming {
        if let Err(error) = snapshot.and_then(|snapshot| warm_up(&mut engine, snapshot)) {
            // Shutdown cancels a warming spare; that needs no report.
            let cancelled = matches!(
                interrupt.current_reason(),
                Some(trust_js::InterruptReason::Cancelled)
            );
            if !cancelled && (trace || std::env::var_os("TRUST_JS_TRACE").is_some()) {
                eprintln!("trust-js: spare page engine discarded: {error}");
            }
            return;
        }
        // Return the warm-up Realm's freed pages before idling.
        crate::release_allocator_memory();
        state.store(WARM, Ordering::Release);
    }
    if trace {
        eprintln!(
            "js : @{:>6}ms spare page engine {} after {} ms (engine {engine_ms} ms, snapshot {snapshot_ms} ms)",
            crate::http::trace_ms(),
            if warming {
                state_name(state.load(Ordering::Acquire))
            } else {
                "claimed while preparing"
            },
            started.elapsed().as_millis(),
        );
    }
    let Some(start) = wait_for_claim(&mut engine, &claims) else {
        return;
    };
    drop(claims);
    desktop::page_actor(start, interrupt, Some(engine));
}

/// Release the GC's spare pages when their timer expires. The engine can also
/// schedule incremental marking. Once maintenance finishes, park until a
/// navigation claims the worker or its sender closes.
fn wait_for_claim(
    engine: &mut trust_js::Engine,
    claims: &mpsc::Receiver<desktop::PageStart>,
) -> Option<desktop::PageStart> {
    loop {
        let mut wait = None;
        run_memory_reducer(engine, &mut wait, || {});
        advance_idle_marking(engine, &mut wait, || {});
        let Some(wait) = wait else {
            return claims.recv().ok();
        };
        match claims.recv_timeout(wait) {
            Ok(start) => return Some(start),
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Upper bound on warm-up jobs. The prelude queues a handful; a runaway
/// warm-up is discarded rather than handed to a page.
const MAX_WARM_UP_JOBS: usize = 100_000;

/// Fill `engine`'s shared program table by bootstrapping the platform prelude
/// in a throwaway `about:blank` Window Realm, then remove every trace of that
/// Realm. The default Realm is not touched.
fn warm(engine: &mut trust_js::Engine, snapshot: &'static [u8]) -> Result<(), String> {
    let warm_up_global = bootstrap_spare_realm(engine, snapshot)?;
    engine.collect_garbage_at_idle();
    if !warm_up_global.is_cleared() {
        return Err(String::from(
            "spare engine warm-up Realm outlived its collection",
        ));
    }
    if engine.has_pending_jobs() || !engine.take_unhandled_rejections_full().is_empty() {
        return Err(String::from("spare engine warm-up left pending jobs"));
    }
    Ok(())
}

/// Return only a weak handle from the bootstrap frame. TRust JS uses the
/// conservative liveness approximation permitted by ECMA-262 #sec-liveness.
/// Unwind the frame so a stale Realm address in it cannot act as a root.
#[inline(never)]
fn bootstrap_spare_realm(
    engine: &mut trust_js::Engine,
    snapshot: &'static [u8],
) -> Result<WeakHandle, String> {
    let blank = url::Url::parse("about:blank").expect("about:blank parses");
    let dom = Rc::new(RefCell::new(Dom::parse_document("")));
    let mut state = HostState::new(dom, Rc::new(RealmClock::new()));
    state.base = blank.clone();
    state.window_request_urls.insert(0, blank.clone());
    // Host tasks the bootstrap queues belong to the throwaway Realm.
    let (task_tx, task_rx) = tokio::sync::mpsc::unbounded_channel();
    state.task_events = Some(TrustJsTaskSender::Page(task_tx));
    engine
        .op_state()
        .put_retained_memory_with_external_memory(state);
    install_agent_host_hooks(engine);
    let config = main_window_config(
        &blank,
        "",
        DEFAULT_VIEWPORT,
        1.0,
        serde_json::Value::Null,
        None,
        false,
        false,
        MainWindowTraces::default(),
        crate::js::TraversableState::SHOWN,
        None,
        crate::http::sandbox::Sandbox::default(),
    );

    // As in `host_create_window_realm`, creation and bootstrap are one
    // publication step: no collection may see partially built intrinsics.
    let (realm, warm_up_global) = engine.scope(|cx| {
        cx.suspend_gc();
        let realm = cx.create_embed_realm();
        (hold(cx, &realm), hold_weakly(cx, &realm))
    });
    let bootstrap = engine.with_embed_realm(&realm, |engine| {
        for &(name, len, host_fn) in TRUST_JS_HOST_FUNCTIONS {
            engine.define_global(name, len, host_fn);
        }
        eval(engine, &config, "spare engine configuration")?;
        eval_bootstrap_snapshot(engine, snapshot, "spare engine platform prelude")
    });
    engine.scope(|cx| cx.resume_gc());

    // Settle the warm-up's own jobs while its host state still exists, so
    // nothing it queued can run later as part of the page. On any failure
    // (including shutdown's interruption) the caller discards this engine.
    let unavailable = |_| String::from("spare engine warm-up Realm is unavailable");
    bootstrap.map_err(unavailable)??;
    engine
        .with_embed_realm(&realm, |engine| {
            drain_jobs(engine)?;
            // Materialize the last match's lazy legacy RegExp statics while
            // their Realm is active. A pending record can otherwise keep
            // the throwaway Realm live during the collection below.
            eval(engine, "void RegExp.input;", "spare engine RegExp statics")
        })
        .map_err(unavailable)??;

    // Release the Realm's host roots before collecting from the caller.
    drop(realm);
    drop(engine.op_state().take::<HostState>());
    drop(task_rx);
    drop(engine.take_unhandled_rejections_full());
    Ok(warm_up_global)
}

fn drain_jobs(engine: &mut trust_js::Engine) -> Result<(), String> {
    for _ in 0..MAX_WARM_UP_JOBS {
        match engine.run_one_job_interruptible() {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(reason) => {
                return Err(format!(
                    "spare engine warm-up interrupted: {}",
                    reason.message()
                ));
            }
        }
    }
    Err(String::from("spare engine warm-up jobs did not settle"))
}

struct Slot {
    enabled: bool,
    /// Warm the next spare after each navigation renders. A single-document
    /// client warms only the one it requests.
    refill: bool,
    spare: Option<SpareEngine>,
}

impl Slot {
    fn prewarm(&mut self) {
        if self.spare.as_ref().is_none_or(SpareEngine::stopped) {
            self.spare = SpareEngine::spawn();
        }
    }
}

static SLOT: Mutex<Slot> = Mutex::new(Slot {
    enabled: false,
    refill: false,
    spare: None,
});

fn slot() -> std::sync::MutexGuard<'static, Slot> {
    SLOT.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `TRUST_NO_SPARE_ENGINE` (presence flag) keeps every navigation cold.
fn disabled_by_environment() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| std::env::var_os("TRUST_NO_SPARE_ENGINE").is_some())
}

/// Allow (or forbid) a spare engine in this process. Frontends that browse
/// enable it; library users and tests never get one implicitly. Disabling
/// discards a waiting spare.
pub(crate) fn set_enabled(enabled: bool, refill: bool) -> bool {
    let enabled = enabled && !disabled_by_environment();
    let discarded = {
        let mut slot = slot();
        slot.enabled = enabled;
        slot.refill = enabled && refill;
        if enabled { None } else { slot.spare.take() }
    };
    drop(discarded);
    enabled
}

/// Start warming a spare when enabled and none exists. Cheap and idempotent:
/// the work happens on the spare's own thread.
pub(crate) fn prewarm() {
    let mut slot = slot();
    if slot.enabled {
        slot.prewarm();
    }
}

/// A navigation has rendered: warm the next navigation's engine.
pub(crate) fn refill() {
    let mut slot = slot();
    if slot.enabled && slot.refill {
        slot.prewarm();
    }
}

/// Take the waiting spare for one navigation, unless it is still
/// bootstrapping: then the navigation runs cold and the spare stays for the
/// next one.
pub(super) fn take() -> Option<SpareEngine> {
    let mut slot = slot();
    let reserved = slot.spare.as_ref()?.reserve();
    if std::env::var_os("TRUST_NET_TRACE").is_some() {
        eprintln!(
            "js : @{:>6}ms {}",
            crate::http::trace_ms(),
            match reserved {
                Ok(state) => format!("claimed spare page engine ({})", state_name(state)),
                Err(state) => format!(
                    "spare page engine {}; this navigation runs cold",
                    state_name(state)
                ),
            }
        );
    }
    match reserved {
        Ok(_) => slot.spare.take(),
        Err(STOPPED) => {
            slot.spare = None;
            None
        }
        Err(_) => None,
    }
}

/// Process shutdown: no new spare, and a waiting one ends before its thread
/// is joined with the other page actors.
pub(crate) fn shutdown() {
    set_enabled(false, false);
}

#[cfg(test)]
impl SpareEngine {
    /// Wait until the spare has finished warming; true when it is warm.
    pub(super) fn wait_until_warm(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while matches!(self.state.load(Ordering::Acquire), PREPARING | WARMING)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.state.load(Ordering::Acquire) == WARM
    }

    /// Reserve as `take` does, for tests that hold their own spare.
    pub(super) fn reserved(self) -> Option<Self> {
        self.reserve().ok().map(|_| self)
    }
}

#[cfg(test)]
pub(super) fn has_spare() -> bool {
    slot().spare.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::{PageEnv, PageEvt};

    /// Diagnostic: the resident memory each additional warmed page engine
    /// costs (what every tab with a live page pays before its document),
    /// read from /proc/self/statm after returning freed pages to the OS.
    /// `cargo test --release --lib warmed_engine_memory_report -- --ignored
    /// --nocapture` (Linux).
    #[test]
    #[ignore = "diagnostic report; run explicitly"]
    fn warmed_engine_memory_report() {
        fn resident_mib() -> f64 {
            crate::release_allocator_memory();
            let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
            let pages: f64 = statm.split_whitespace().nth(1).unwrap().parse().unwrap();
            pages * 4096.0 / (1024.0 * 1024.0)
        }
        let base = resident_mib();
        let snapshot = platform_prelude_snapshot().unwrap();
        let compiled = resident_mib();
        eprintln!(
            "baseline {base:.1} MiB; prelude snapshot +{:.1} MiB ({} bytes)",
            compiled - base,
            snapshot.len()
        );
        let mut engines = Vec::new();
        let mut last = compiled;
        for index in 0..4 {
            let interrupt = Arc::new(trust_js::RuntimeInterrupt::default());
            let mut engine = trust_js::Engine::new_with_interrupt(interrupt);
            let created = resident_mib();
            warm(&mut engine, snapshot).unwrap();
            let warmed = resident_mib();
            eprintln!(
                "engine {index}: new +{:.1} MiB, warm +{:.1} MiB, total {warmed:.1} MiB",
                created - last,
                warmed - created,
            );
            last = warmed;
            engines.push(engine);
        }
    }

    const URL: &str = "https://spare.example/doc?q=1";

    /// Everything about the page's global environment that does not depend on
    /// the clock: global and interface descriptors in enumeration order,
    /// prototype chains, intrinsic identity, error behaviour, the per-document
    /// configuration, and a child Window Realm.
    const SURFACE: &str = r#"<!doctype html><title>surface</title><pre id="fp"></pre><script>
    (() => {
        const lines = [];
        const name = key => typeof key === "symbol" ? "@" + String(key.description) : key;
        const shape = d => ("value" in d
            ? "v:" + typeof d.value
                + (typeof d.value === "function" ? "/" + d.value.length + "/" + d.value.name : "")
                + (d.writable ? "w" : "-")
            : "a:" + typeof d.get + "/" + typeof d.set)
            + (d.enumerable ? "e" : "-") + (d.configurable ? "c" : "-");
        const own = (label, object) => {
            for (const key of Reflect.ownKeys(object))
                lines.push(label + "." + name(key) + " " + shape(Reflect.getOwnPropertyDescriptor(object, key)));
        };
        const ctor = p => Object.prototype.hasOwnProperty.call(p, "constructor")
            && typeof p.constructor === "function" ? p.constructor.name : "?";
        const chain = object => {
            const names = [];
            for (let p = Object.getPrototypeOf(object); p; p = Object.getPrototypeOf(p)) names.push(ctor(p));
            return names.join(">");
        };
        own("global", globalThis);
        for (const key of Reflect.ownKeys(globalThis)) {
            const value = Reflect.getOwnPropertyDescriptor(globalThis, key).value;
            if (typeof value === "function" && value.prototype && typeof value.prototype === "object") {
                own(name(key), value);
                own(name(key) + ".prototype", value.prototype);
                lines.push(name(key) + " chain " + chain(value.prototype));
            }
        }
        lines.push("window " + chain(window), "document " + chain(document),
            "div " + chain(document.createElement("div")));
        const thrown = f => {
            try { f(); return "none"; } catch (e) {
                return e.constructor.name + ":" + (Object.getPrototypeOf(e) === e.constructor.prototype)
                    + ":" + e.message;
            }
        };
        const frame = document.createElement("iframe");
        document.body.appendChild(frame);
        const child = frame.contentWindow;
        lines.push(JSON.stringify({
            array: Object.getPrototypeOf([]) === Array.prototype,
            fn: Object.getPrototypeOf(function () {}) === Function.prototype,
            asyncFn: Object.getPrototypeOf(async function () {}).constructor.name,
            promise: (async () => {})() instanceof Promise,
            indirectEval: (0, eval)("this") === globalThis,
            functionCtor: Function("return this")() === globalThis,
            windowCtor: window.constructor === Window,
            documentProto: chain(document) === chain(new Document()),
            event: new Event("x") instanceof Event,
            div: document.createElement("div") instanceof HTMLDivElement,
            symbolFor: Symbol.for("trust.spare") === Symbol.for("trust.spare"),
            nullProperty: thrown(() => null.x),
            unbound: thrown(() => notDefinedAnywhere),
            dom: thrown(() => document.createElement("1")),
            json: thrown(() => JSON.parse("{")),
            href: location.href, origin: location.origin, secure: isSecureContext,
            referrer: document.referrer,
            ua: navigator.userAgent, size: innerWidth + "x" + innerHeight, dpr: devicePixelRatio,
            cookie: typeof document.cookie, storage: typeof localStorage,
            childArray: child.Array !== Array && child.Array.name,
            childProto: Object.getPrototypeOf(child.document.createElement("p"))
                === child.HTMLParagraphElement.prototype,
            childOrigin: child.location.origin,
        }));
        document.getElementById("fp").textContent = lines.join("\n");
    })();
    </script>"#;

    async fn rendered(events: &mut tokio::sync::mpsc::Receiver<PageEvt>, marker: &str) -> String {
        tokio::time::timeout(Duration::from_secs(180), async {
            loop {
                match events.recv().await {
                    Some(
                        PageEvt::Updated { html, outcome } | PageEvt::Static { html, outcome },
                    ) => {
                        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
                        if html.contains(marker) {
                            return html;
                        }
                    }
                    Some(PageEvt::Trouble(errors)) => panic!("{errors:?}"),
                    Some(_) => {}
                    None => panic!("page actor ended before rendering {marker:?}"),
                }
            }
        })
        .await
        .expect("page actor timed out")
    }

    fn warm_spare() -> SpareEngine {
        let spare = SpareEngine::spawn().expect("spawn spare page engine");
        assert!(
            spare.wait_until_warm(Duration::from_secs(180)),
            "spare page engine did not warm"
        );
        spare.reserved().expect("a warm spare is claimable")
    }

    fn surface_of(html: &str) -> String {
        let start = html.find("<pre id=\"fp\">").expect("fingerprint") + "<pre id=\"fp\">".len();
        let end = start + html[start..].find("</pre>").expect("fingerprint end");
        html[start..end].to_string()
    }

    #[tokio::test]
    async fn spare_engine_page_has_the_cold_engine_global_surface() {
        let (_cold_handle, mut cold) =
            desktop::spawn_page_with(None, SURFACE.into(), PageEnv::bare(URL));
        let cold = surface_of(&rendered(&mut cold, "childOrigin").await);

        let spare = warm_spare();
        let (_warm_handle, mut warm) =
            desktop::spawn_page_with(Some(spare), SURFACE.into(), PageEnv::bare(URL));
        let warm = surface_of(&rendered(&mut warm, "childOrigin").await);
        assert_same_surface(&cold, &warm, "warm spare");

        // Reserved while still preparing: the warm-up bootstrap is skipped.
        if let Some(spare) = SpareEngine::spawn()
            .expect("spawn spare page engine")
            .reserved()
        {
            let (_handle, mut events) =
                desktop::spawn_page_with(Some(spare), SURFACE.into(), PageEnv::bare(URL));
            let preparing = surface_of(&rendered(&mut events, "childOrigin").await);
            assert_same_surface(&cold, &preparing, "spare claimed while preparing");
        }
    }

    fn assert_same_surface(cold: &str, spare: &str, label: &str) {
        assert!(cold.lines().count() > 1000, "surface too small: {cold}");
        assert!(
            cold.contains(r#""href":"https://spare.example/doc?q=1""#),
            "{cold}"
        );
        assert!(cold.contains(r#""childArray":"Array""#), "{cold}");
        if cold != spare {
            let (index, (expected, actual)) = cold
                .lines()
                .zip(spare.lines())
                .enumerate()
                .find(|(_, (a, b))| a != b)
                .unwrap_or((0, ("<length>", "<length>")));
            panic!("{label} surface differs at line {index}: cold {expected:?}, spare {actual:?}");
        }
    }

    #[tokio::test]
    async fn spare_engine_time_origin_is_the_documents_not_the_spares() {
        const PAGE: &str = r#"<p id="t"></p><script>
            document.getElementById("t").textContent =
                "now=" + performance.now() + ";origin=" + performance.timeOrigin + ";";
        </script>"#;
        let spare = warm_spare();
        // Idle long enough that a leaked spare clock would be obvious.
        std::thread::sleep(Duration::from_millis(1500));
        let claimed = crate::performance::now_ms();
        let (_handle, mut events) =
            desktop::spawn_page_with(Some(spare), PAGE.into(), PageEnv::bare(URL));
        let html = rendered(&mut events, ";origin=").await;
        let received = crate::performance::now_ms();
        let field = |name: &str| -> f64 {
            let start = html.find(name).expect("field") + name.len();
            let end = start + html[start..].find(';').expect("field end");
            html[start..end].parse().expect("timestamp")
        };
        let origin = field("origin=");
        let now = field("now=");
        // HTML #concept-settings-object-time-origin uses the Document's
        // navigation start. HR-Time #timeorigin-attribute uses a shared
        // monotonic epoch, which Date.now() need not agree with. Allow for
        // timestamp coarsening and scheduling delays around the render.
        assert!(
            (claimed - 1.0..=received + 1.0).contains(&origin),
            "document time origin must fall between claim {claimed} and receipt {received}: {html}"
        );
        assert!(
            (0.0..=received + 1.0 - origin).contains(&now),
            "performance.now() must measure elapsed time from the document origin: {html}"
        );
    }

    #[test]
    fn warm_up_leaves_no_realm_jobs_or_host_state_and_an_untouched_default_realm() {
        desktop::page_thread_builder()
            .spawn(|| {
                const SURFACE: &str = "Reflect.ownKeys(globalThis).map(String).join() + \
                    '|' + Reflect.ownKeys(Object.prototype).map(String).join()";
                let mut fresh = trust_js::Engine::new();
                let expected = fresh
                    .scope(|cx| {
                        eval_value(cx, SURFACE, "fresh surface")
                            .map(|value| value_string(cx, &value))
                    })
                    .unwrap();

                // `warm` itself proves that its Realm was collected.
                let mut engine = trust_js::Engine::new();
                warm(&mut engine, platform_prelude_snapshot().unwrap()).unwrap();
                assert!(engine.host_mut::<HostState>().is_none());
                assert!(!engine.has_pending_jobs());
                assert!(engine.take_unhandled_rejections().is_empty());
                let surface = engine
                    .scope(|cx| {
                        eval_value(cx, SURFACE, "warm surface")
                            .map(|value| value_string(cx, &value))
                    })
                    .unwrap();
                assert_eq!(surface, expected);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn a_dropped_spare_ends_its_thread() {
        let spare = warm_spare();
        let interrupt = spare.interrupt();
        drop(spare);
        // The thread's own handle goes; ours and the thread registry's may remain.
        let deadline = Instant::now() + Duration::from_secs(30);
        while Arc::strong_count(&interrupt) > 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            Arc::strong_count(&interrupt) <= 2,
            "spare thread still waiting"
        );
        assert!(interrupt.current_reason().is_none());
    }

    #[tokio::test]
    async fn a_failed_spare_releases_its_engine_before_a_navigation_claims_it() {
        struct OnDrop(mpsc::Sender<()>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }

        let (report, dropped) = mpsc::channel();
        let spare = SpareEngine::spawn_with(move |engine, _| {
            engine.op_state().put(OnDrop(report));
            Err(String::from("injected warm-up failure"))
        })
        .unwrap();

        dropped
            .recv_timeout(Duration::from_secs(30))
            .expect("failed spare must release its engine while the slot still owns its sender");
        assert!(!spare.wait_until_warm(Duration::from_secs(30)));
        assert_eq!(spare.reserve(), Err(STOPPED));

        // A caller holding the old sender can still recover its navigation.
        let (_handle, mut events) = desktop::spawn_page_with(
            Some(spare),
            r#"<p id="result"></p><script>
            document.getElementById("result").textContent = "cold";
            </script>"#
                .into(),
            PageEnv::bare(URL),
        );
        rendered(&mut events, r#"<p id="result">cold</p>"#).await;
    }

    #[test]
    fn a_bootstrapping_spare_is_left_for_the_next_navigation() {
        let spare_in = |state| SpareEngine {
            claims: mpsc::channel().0,
            interrupt: Default::default(),
            state: Arc::new(AtomicU8::new(state)),
        };
        for (state, claimable) in [
            (PREPARING, true),
            (WARMING, false),
            (WARM, true),
            (STOPPED, false),
            (CLAIMED, false),
        ] {
            let spare = spare_in(state);
            assert_eq!(
                spare.reserve(),
                if claimable { Ok(state) } else { Err(state) },
                "{}",
                state_name(state)
            );
            assert_eq!(
                spare.state.load(Ordering::Acquire),
                if claimable { CLAIMED } else { state }
            );
        }
    }

    #[test]
    fn only_web_start_addresses_warm_a_spare_at_startup() {
        for address in [
            "example.org",
            "example.org:80",
            "https://example.org/",
            "HTTP://example.org/",
            "file:///tmp/page.html",
            "page.html",
            "gopher://example.org/h/page.html",
        ] {
            assert!(
                crate::js::start_address_may_use_page_engine(address),
                "{address}"
            );
        }
        for address in [
            "",
            "about:gemini",
            "about:bookmarks",
            "example.org:70",
            "example.org:1965",
            "gopher://example.org/",
            "gopher://example.org/0/plain.txt",
            "gemini://example.org/",
            "telnet://bbs",
        ] {
            assert!(
                !crate::js::start_address_may_use_page_engine(address),
                "{address}"
            );
        }
    }

    #[test]
    fn library_users_never_get_an_implicit_spare() {
        // Only a frontend's `enable_spare_page_engine` arms the slot.
        refill();
        prewarm();
        assert!(!has_spare());
    }
}
