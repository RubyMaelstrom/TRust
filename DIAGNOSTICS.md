# TRust diagnostics and diagnostic inputs

This is the central index for TRust's developer diagnostics. It consolidates
the environment variables and command-line inputs that are otherwise described
in module comments and ignored tests. It is an engineering aid, not part of the
normal browser UI.

The source remains authoritative when a diagnostic's output or defaults change.
When adding or changing an input, update this file and the nearby source
comment/example in the same change.

## Conventions

* Presence-only flags are enabled by setting the variable to any value. `=1` is
  used in examples. They are disabled when unset.
* Value inputs are normally parsed once at process or page-thread startup. Set
  them before launching TRust or the test process; changing the environment
  while it is running is not reliable.
* Most site and bundle diagnostics are `#[ignore]` tests. They are intentionally
  opt-in because they use a network, a local capture, or a large external
  input. Run them from the repository root with `cargo test --release ...
  -- --ignored --nocapture`.
* Every build uses TRust JS. HTTP, layout, and JavaScript diagnostics are shared
  across frontends unless noted otherwise.
* Diagnostics print to stderr unless a variable explicitly names an output
  file/directory. Use a local or authorized test endpoint; avoid repeatedly
  probing public sites.

## Quick-start commands

### Native input and worker fetch

`src/fixtures/native_input.html` records actual mouse/keyboard modifier state,
screen/client/target-relative coordinates, user activation, capture transitions,
and click counts, including a same-origin iframe. It does not synthesize input:

```sh
TRUST_JS_TRACE=1 target/release/trust-desktop src/fixtures/native_input.html
cargo test --release --lib pointer_
cargo test --release --lib user_activation
cargo test --release --lib worker_fetch
```

The pointer and activation fixtures run in interpreter, bytecode, and JIT tiers.
The worker fetch regression holds a loopback response until worker timers,
messages, and microtasks make progress; it also checks blob-worker origin
inheritance, HTTP error responses, and rejection of unresolved relative URLs.
These are general conformance checks, not a claim that a challenge service will
accept the browser. They follow the local 2026-09-06 snapshots of HTML's
[user activation](https://html.spec.whatwg.org/multipage/interaction.html#tracking-user-activation)
and [worker settings](https://html.spec.whatwg.org/multipage/workers.html),
[Pointer Events](https://www.w3.org/TR/pointerevents4/),
[CSSOM View mouse coordinates](https://drafts.csswg.org/cssom-view-1/#extensions-to-the-mouseevent-interface),
and [Fetch](https://fetch.spec.whatwg.org/#fetch-method).

### XMLHttpRequest and WebSocket in windows and workers

The XHR and WebSocket interfaces are shared by Window and Worker realms. Their
conformance fixtures run in a Window and in a dedicated worker; the WebSocket
round trip negotiates a subprotocol with a loopback server and checks ordered
open/message/drain/close tasks in both realms:

```sh
cargo test --release --lib xhr_
cargo test --release --lib websocket
```

`TRUST_TRACE_FETCH` and `TRUST_WS_DIAG` also trace worker requests and
connections. They implement the local
[XMLHttpRequest](https://xhr.spec.whatwg.org/) (whatwg/xhr@c3476b4) and
[WebSockets](https://websockets.spec.whatwg.org/) (whatwg/websockets@9879e5c)
snapshots.

### Worker performance timelines

Workers use the shared User Timing, Resource Timing, and PerformanceObserver
implementation. Their entry buffers and time origins belong to the worker,
not its owner Window; navigation timing remains Window-only. Observer delivery
and resource-buffer-full events run as worker tasks after microtask checkpoints,
without an extra thread or polling timer.

```sh
cargo test --release --lib worker_performance
cargo test --release --lib worker_event_targets
cargo test --release --lib user_timing_buffers_and_private_slots
```

The network fixture exercises real classic, module, and blob workers against two
loopback origins. It checks successful fetches, observer delivery, per-worker
entry ownership, and Timing-Allow-Origin filtering. Interface/event regressions
also run in interpreter, bytecode, and JIT tiers. These implement the local
2026-09-06 snapshots of [HR-Time](https://w3c.github.io/hr-time/#sec-performance),
[User Timing](https://w3c.github.io/user-timing/),
[Performance Timeline](https://w3c.github.io/performance-timeline/#queue-the-performanceobserver-task),
[Resource Timing](https://w3c.github.io/resource-timing/#marking-resource-timing),
and [DOM event dispatch](https://dom.spec.whatwg.org/#concept-event-dispatch).
Successful local checks do not establish why a remote challenge accepts or
rejects a browser.

### Servo follow-up acceptance

The retained rendering and navigation fixtures accompany the October 2026
Servo comparison. Build the ordinary release binaries with the isolated engine
instructions in `AGENTS.md`, then render these local pages:

```sh
target/release/trust-headless --timeout 20 --settle 2 --js-diagnostics src/fixtures/largest_contentful_paint.html
target/release/trust-headless --timeout 20 --settle 2 --js-diagnostics src/fixtures/servo_layout_followups.html
target/release/trust-headless --timeout 20 --settle 2 --js-diagnostics src/fixtures/servo_compositor_sticky.html
```

Set `TRUST_HEADLESS_PNG` to a distinct output path for each page to inspect its
final painting. The pages display their own PASS/FAIL results. The service-worker
fixture needs HTTP: serve `src/fixtures` on a loopback address and open
`/service_worker/index.html`. After its checks pass, follow its navigation link
to exercise navigation preload and client replacement. The headless equivalent
is `--click 30,30 --click-settle 3` after settling the initial page. Registrations
and CacheStorage remain in RAM; `--site-data` is unnecessary for these fixtures.
The implementation history and full validation results are recorded in
`docs/servo-follow-ups-20261018.txt`.

### Native Vulkan initialization

`tools/vulkan_init_probe.c` exercises concurrent global extension enumeration
and creation of independent Vulkan instances without browser or media code.
It reproduced the native initialization crash captured on NVIDIA 610.57.04
with Vulkan loader 1.4.365 on AArch64. It requires Vulkan headers and the loader:

```sh
cc -std=c11 -D_XOPEN_SOURCE=700 -O2 -g -Wall -Wextra -Werror -pthread tools/vulkan_init_probe.c -lvulkan -o target/vulkan-init-probe
timeout 30 target/vulkan-init-probe serial 100
timeout 30 target/vulkan-init-probe parallel 20
```

The parallel mode can reproduce a process crash on affected native runtimes.
Serial mode coordinates only extension enumeration and instance creation;
each thread still owns and destroys its independent instance. TRust applies
the same initialization coordination across wgpu and FFmpeg's Vulkan backend.
Rendering and decoding continue independently. Its browser regression is:

```sh
cargo test --release --lib hybrid_concurrent_headless_construction_keeps_independent_readbacks -- --nocapture
```

### WebAssembly

Compare native WebAssembly execution against the interpreter with the same
release artifact: `TRUST_WASM_NATIVE_JIT=0` (or `false`) disables the optional
native compiler. It is enabled by default on little-endian AArch64 and x86-64;
unsupported operators and fuel-metered engines use the interpreter. Native
regions cover scalar integer arithmetic, comparisons and bit counts, data
movement of all scalar types (copies, selects, reinterpretations and the
accumulator registers of Wasmi's register machine), globals, branches and
default-memory loads/stores, plus v128 operators: lane-wise integer and float
arithmetic, bitwise operations, comparisons, shifts, shuffle/swizzle,
splat/extract/replace lane, narrowing/widening, conversions and v128
loads/stores (full and lane stores; Wasmi lowers the extending, splatting,
zeroing and lane loads to scalar loads and lane operators). Relaxed SIMD, scalar
float arithmetic, integer division and remainder, calls, exception operators,
non-default memories and offsets above 4 GiB end a region.
Control-flow entries (branch targets, callee entries, return addresses and the
start of each execution) are the region candidates. `WASMI_JIT_TRACE=1` reports
compiled operator counts, region starts, native code sizes, compilation times,
declined regions, and the operator that ended each region, with a histogram of
those stops every 64 attempts. `WASMI_JIT_DUMP=1` prints each region's Cranelift
IR and machine code. `WASMI_JIT_EAGER=1` is a conformance stress mode only: it
compiles every control-flow entry at its first visit, including one-operator
regions, without the region and candidate caps. The per-engine cache accepts at
most 128 native regions of 256 Wasmi operators each and 2,048 candidate
addresses. Native code allocations are released when the engine and its active
calls are dropped. Compilation counters persist across host/JavaScript calls.
The bounded cache recycles cold counters so one-shot startup code cannot exclude
later hot functions; compiled regions and checked fallbacks retain their cache
entries. Once 128 regions exist no further region can compile, so control-flow
entries then test a bit filter of the final regions inside the interpreter
handler instead of updating counters (large modules such as Pyodide reach the
cap early in start-up).
`TRUST_WASM_TRACE=1` logs page WebAssembly imports and exported calls (the first 64,
then every 1,000th) as `wasm:` lines on stderr.

The deterministic `src/fixtures/wasm_native_benchmark.html` fixture reports
execution time and checks its result. Compare both modes without competing
builds; repeat measurements because process RSS includes allocator and browser
variation. On Linux, `/usr/bin/time -v` reports peak RSS:

```sh
cargo build --release
TRUST_WASM_NATIVE_JIT=0 /usr/bin/time -v target/release/trust-headless --settle 3 "file://$PWD/src/fixtures/wasm_native_benchmark.html"
TRUST_WASM_NATIVE_JIT=1 /usr/bin/time -v target/release/trust-headless --settle 3 "file://$PWD/src/fixtures/wasm_native_benchmark.html"
stat -c '%s bytes' target/release/trust
```

Run the owned Wasmi regressions, including native-versus-interpreter
comparisons, legacy and standardized exception handling, tag imports and
exports, and exceptions crossing host functions, with its local dependency
patches:

```sh
cargo test --manifest-path vendor/wasmi-2.0.5/Cargo.toml \
  --target-dir target/wasmi-tests --features simd,native-jit \
  --config "patch.crates-io.wasmi_core.path='$PWD/vendor/wasmi_core-2.0.5'" \
  --config "patch.crates-io.wasmi_ir.path='$PWD/vendor/wasmi_ir-2.0.5'" \
  --config "patch.crates-io.wasmi_collections.path='$PWD/vendor/wasmi_collections-2.0.5'"
```

The same command also compiles every SIMD test region for baseline x86-64,
x86-64-v2, x86-64-v3 and AArch64. Run the official SIMD scripts with the
interpreter and with every region compiled natively by adding
`WASMI_SPEC_DIR=/big/web-standards/repositories/WebAssembly/spec/test/core/simd`
in front of it and `--release --lib native_simd_spec -- --ignored --nocapture`
after it; the test fails on any native-only failure. With
`WASMI_SPEC_DIR=.../spec/test/core WASMI_SPEC_PREFIX= RUST_MIN_STACK=268435456`
the same runner compares every core script; failures that also occur in the
interpreter are limitations of that small script runner (reference results,
linking and instantiation traps). The official legacy exception-handling
scripts run with
`WASMI_LEGACY_EH_DIR=/big/web-standards/repositories/WebAssembly/exception-handling/test/legacy/exceptions/core`
in front of the command and `--test mod legacy_exception_spec -- --ignored`
after it; the standardized ones (`try_table`, `throw_ref`, `throw`, `tag`) with
`WASMI_EH_DIR=/big/web-standards/repositories/WebAssembly/spec/test/core/exceptions`
and `--test mod integration::exceptions::exception_spec -- --ignored --nocapture`.
Both runners register modules and link their tag imports; they list each skipped
directive, which are only those needing typed function references or GC rec
groups (proposals Wasmi does not implement).

The official WebAssembly JS API tag and exception tests
(`test/js-api/tag/*` and `test/js-api/exception/*`) run in every TRust JS tier with
a minimal testharness:

```sh
WASM_JS_API_DIR=/big/web-standards/repositories/WebAssembly/spec/test/js-api \
  cargo test --release --lib webassembly_official_exception_js_api_tests -- --ignored --nocapture
```

`vendor/wasmi-2.0.5/trust/gen_native_decode.py` regenerates the native
operator table (`src/engine/native_jit/decode_table.rs`) from the executor's
handler tables and the generated `wasmi_ir` decoding types; rerun it whenever
the Wasmi IR or its handlers change.

Wasmi's optimized interpreter passes control between operator handlers with
sibling calls; a handler that loses one grows the native stack with every
operator it executes until the page thread overflows. TRust's release profile
therefore builds the vendored Wasmi crates non-incrementally (see `Cargo.toml`),
and fork changes to handlers must not take the address of a handler local: pass
scalars to out-of-line helpers and keep their state in the store.
`cargo test --release --lib wasm_interpreter_dispatch_keeps_a_constant_native_stack`
aborts with a stack overflow when this regresses. In a release binary's
disassembly, such a handler dispatches with an indirect call followed by a
return instead of an indirect jump.

Trace a normal TRust JS page load and its network requests:

```sh
TRUST_NET_TRACE=1 TRUST_JS_TRACE=1 target/release/trust https://example.test/
```

Network trace lines include `protocol=h3` / `h2` / `http/1.1` and
`reused=true/false`. HTTPS discovers HTTP/3 through authenticated `Alt-Svc`
response headers and otherwise negotiates HTTP/2 through ALPN; no User-Agent
changes or site-specific transport rules are involved. An initial HTTP/2
response can advertise QUIC for later requests. HTTP/1.1-only and no-ALPN servers
retain the existing transport, and WebSocket Upgrade uses a separate
HTTP/1.1-only connector.

Run the bounded, transport-only live HTTP/2 check (no JavaScript or clicks):

```sh
TRUST_NET_DIAG=https://civitai.red/ \
  cargo test --release --lib http2_live_transport_probe -- --ignored --nocapture
```

This makes two GETs through the real browser networking layer, reports status,
negotiated protocol, connection reuse, body size and challenge presence, and
expects HTTP/2 200 responses without challenge headers (this diagnostic clears
Alt-Svc between requests to isolate TCP). It is a live acceptance
check, not a stable offline test or a guarantee that every protected site works.
The ordinary `cargo test --lib http2` suite uses local TLS servers for ALPN
fallback, multiplexing, flow control, uploads, disk streaming, cancellation,
GOAWAY/reset retry safety, response validation, and timing. HTTP/2 receive
credits are 1 MiB per stream / 8 MiB per connection, not eager allocations;
uploads stage at most 64 KiB at a time. Header blocks are bounded to 256 KiB,
counting 32 octets per field line as RFC 9113 §6.5.2 does (HTTP/1.1 counts raw
bytes); the number of lines is not otherwise limited (RFC 9110 §5.4). At most
128 interim responses are accepted per request. Page-body and download limits
remain separate. At most 32 recently used origin entries are
retained for reuse; active streams keep their own session alive when evicted.

Check HTTP/3 discovery and actual QUIC responses:

```sh
TRUST_NET_DIAG=https://civitai.red/ \
  cargo test --release --lib http3_live_transport_probe -- --ignored --nocapture
```

This makes three GETs and requires at least one actual HTTP/3 response. It
reports status/challenge presence without requiring a challenge-free response:
HTTP/3 support does not itself guarantee acceptance by a challenge service.
Failure can also indicate missing Alt-Svc or blocked UDP. Normal browser
requests fall back to TCP; they do not require HTTP/3 to succeed. The first
QUIC probe waits at most 250 ms in the foreground and runs at most three
seconds in the background. Concurrent requests use TCP until QUIC is ready;
failed alternatives cool down for 60 seconds. Only handshakes race, not HTTP
requests; at most 16 speculative handshakes run at once. With `TRUST_NET_TRACE`,
`h3-ready` and `h3-unavailable` lines report setup outcomes using origin hosts
and ports, without cookie values or URL paths/queries. Possibly processed
non-idempotent requests are never blindly retried.

`cargo test --lib http3` exercises local TLS/QUIC endpoints, including origin
authentication at a different advertised host/port, multiplexing, uploads,
early responses, stream-local cancellation, downloads, cookies, compression,
malformed messages, encoded-header bounds, 421, and fallback. Receive credits
are 1 MiB per stream / 8 MiB per connection; uploads stage 64 KiB. Metadata
is limited to 256 KiB decoded / 512 KiB encoded, with no separate field count.
QPACK uses static entries/literals and advertises zero dynamic-table capacity. No 0-RTT,
server push, extended CONNECT, or QUIC datagrams are enabled. Unused sessions
close after 30 seconds; 128 origin/partition advertisements are retained only
in memory, for at most seven days or their shorter advertised freshness.
DNS HTTPS records and HTTP/2 ALTSVC-frame discovery are not implemented.

Trace terminal redraws, page events, layout, and image work:

```sh
TRUST_DIAG_FRAME=1 target/release/trust https://example.test/
```

Run the live browser-workload gate against a controlled page:

```sh
TRUST_BROWSER_GATE=https://example.test/ \
  TRUST_BROWSER_GATE_EXPECT_HTML_CONTAINS='ready' \
  cargo test --release browser_workload_gate -- --ignored --nocapture
```

Run the network diagnostic against a URL:

```sh
TRUST_NET_DIAG=https://example.test/ \
  TRUST_DIAG_SETTLE=1 \
  cargo test --release net_diag -- --ignored --nocapture
```

### Spare page engine

Each navigation runs its document in a new TRust JS engine. `trust`,
`trust-desktop` and `trust-headless` keep one pre-warmed spare engine on its
own page thread (see [`src/page_spare.rs`](src/page_spare.rs)): it bootstraps
the platform prelude once in a throwaway `about:blank` Realm, discards that
Realm, and waits; the next navigation creates its Window in the spare's
untouched default Realm, reusing only the compiled prelude. At startup, the
frontends warm a spare only for an explicit address that can run page scripts.
Interactive frontends refill the spare after a page actor's first event.
`trust-headless` refills it when `--click` may lead to another navigation.
Compare a navigation with and without it:

```sh
TRUST_NET_TRACE=1 target/release/trust-headless --click 100,20 http://127.0.0.1:8000/a.html
TRUST_NET_TRACE=1 TRUST_NO_SPARE_ENGINE=1 target/release/trust-headless --click 100,20 http://127.0.0.1:8000/a.html
```

Measure from `prefetch done; spawning page` to `first PageEvt received`. The
trace also reports `claimed spare page engine (warm|preparing)` and `spare page
engine warm after N ms`. A navigation arriving during warm-up starts cold
while the spare finishes in the background. A failed warm-up releases its
engine and ends the worker.

Every tab whose page is live runs its own engine, so the warmed engine's
resident cost bounds what each additional tab pays before its document. Report
it (Linux, release build):

```sh
cargo test --release --lib warmed_engine_memory_report -- --ignored --nocapture
```

## Command-line inputs

### `trust`

The terminal browser accepts `trust [URL-or-host] [port]`. Press Ctrl+] and type
`help` for interactive prompt commands; the help text lives in
[`src/command.rs`](src/command.rs).

Esc on a live page is HTML's close request (`PageCmd::CloseRequest`): the page
exits fullscreen or closes its topmost dialog, popover or `CloseWatcher`, and
only an unconsumed request stops loading while the page keeps running. To stop
a runaway page, use the `kill` command, which drops the live page and its
scripts; `stop` stops loading without dropping it. Both frontends share these
commands.

### `trust-headless`

`trust-headless --help` is generated from the usage string in
[`src/bin/trust-headless.rs`](src/bin/trust-headless.rs):

| Input | Meaning | Default |
|---|---|---:|
| `URL` or `FILE` | Required initial navigation; a local path loads as a `file://` page | — |
| `--width N` | CSS viewport width in CSS pixels | `1024` |
| `--height N` | CSS viewport height in CSS pixels | `768` |
| `--timeout SECS` | Hard wall-clock limit for navigation/settling | `10` |
| `--settle SECS` | Quiet-period fallback, used only on a page that never goes inert (see below) | `0.75` |
| `--max-chars N` | Character budget for page text (`unlimited` for the whole page) | `8000` |
| `--format text\|semantic` | Display-list text or accessibility tree output | `text` |
| `--links` | Include link targets in text output | off |
| `--js-diagnostics` | Print the last page-script outcome to stderr: JS errors, captured console lines, panic flag, skipped modules, and page fetch count (`[js-errors]`/`[js-console]`/`[js-outcome]` blocks) | off |
| `--focused` | Simulate a foreground window with system focus. Interaction steps imply this option. | off |
| `--virtual-fullscreen` | Model an output screen the size of the headless viewport and acknowledge authorized Fullscreen API requests. Activation and policy checks still apply. The WPT runner accepts the same option. | off |
| `--allow-autoplay` | Allow audio, video and Web Audio to start without a gesture. Output stays silent and user activation stays unchanged. | off |
| `--allow-popups` | Allow up to 16 extra windowless browsing contexts, including script-opened windows. Only the original window is dumped. Sandboxing still applies. New windows use the original viewport as their virtual screen. The `window.open()` position and size features apply from the initial blank document. Dimensions fit the screen with a 100 CSS pixel minimum where possible. | off |
| `--popup-limit N` | Opt into a specific lifetime limit of 1 to 32 additional windows. The WPT runner accepts this option for tests that open several groups of windows. | off |
| `--click X,Y` | Primary mouse click at a viewport point in CSS pixels | — |
| `--tap X,Y` | Primary touch tap at a viewport point | — |
| `--key KEY` | Press and release a UI Events key such as `ArrowRight`, `F4`, `Enter`, `Escape` or a character. Prefix a key with `Alt+`, `Shift+`, `Ctrl+` or `Meta+` to include modifiers. | — |
| `--drag X,Y,X,Y[,X,Y...]` | Hold the primary button through the listed points and release at the last one | — |
| `--drag-cancel X,Y,X,Y[,X,Y...]` | Follow the same path and press Escape before releasing | — |
| `--click-settle SECS` | Quiet period after each interaction | `--settle` |
| `--site-data` | Load the saved profile's bookmarked-site cookies and storage (resolved through `XDG_DATA_HOME`) and write changes back to it. For profiling with a user's site permissions, point `XDG_DATA_HOME` at a copy of the profile. | off |
| `-h`, `--help` | Print usage | — |

Replay runs interaction steps in order after the initial page settles. The
browser's input picker receives subsequent keys and taps until it closes.
These fixtures exercise a leap-day choice and an author-supplied drag payload.

```sh
target/release/trust-headless --width 820 --height 680 --tap 205,30 --key ArrowRight --key Enter src/fixtures/input_picker.html
target/release/trust-headless --key Alt+Shift+P --key Alt+Shift+F --key Alt+Shift+C --key Alt+Shift+D src/fixtures/access_keys.html
target/release/trust-headless --width 800 --height 680 --drag 80,60,350,60 src/fixtures/page_drag.html
```

In the terminal, Enter opens a specialized picker and F4 also opens suggestions
on number and range controls. Tab moves within the picker. Escape cancels it.
For a live HTML page, D starts dragging the selected draggable item. Use the
arrows to choose a target, Enter to drop, or Escape to cancel.

For media tests that require playback without a gesture, pass
`--allow-autoplay` to `tools/wpt_run.py`. Record this preference with the
results. Leave it off when testing playback restrictions, and use `--click`
in the headless browser to check how an actual interaction changes playback.

Pass `--focused` to `tools/wpt_run.py` for tests that need system focus.
Record this and any `--registrable-host` setting when comparing runs.

`TRUST_HEADLESS_PNG=PATH` also writes the final display list as a PNG. Like the
desktop frontend, it first fetches and decodes the page's eager, painted and
near-viewport images (at most 200 per round, 20 s in all) and lays the page out
again with their sizes; the stderr `[snapshot]` line counts loaded and failed
images. A live page's `loading=lazy` images are taken only within two viewport
heights, where its lazy load observer resumes their requests; a far lazy image
is not requested at all, as in a browser. Animated images show their first frame. CSS animations are sampled on
the document timeline at capture time; a page with CSS animations is not
captured before `--settle` has elapsed on that timeline, even when it was final
earlier.

#### How `trust-headless` decides it is finished

Waiting is the interesting part of a one-shot dump, and there are two very
 different kinds of wait. The driver prefers the engine's own verdict, reached
through `BrowserController::page_render_is_final`, and only falls back to a
clock when the engine declines to answer:

| Verdict | Meaning | Reached when |
|---|---|---|
| engine final | No further render can arrive for this document | The fetch committed with no resident actor (a script-free page, Gopher, Gemini, internal gemtext), **or** the actor classified the document inert and sent `PageEvt::Static` (at load, or once the timers, tasks, fetches and rendering work pending then have finished), **or** the fetch failed and no document committed |
| quiet | The page stopped changing; not the same as finished | A live actor never went final and `--settle` elapsed since the last revision |
| timeout | The dump is incomplete | `--timeout` expired before either of the above |

Every run prints which one it got in its closing stderr line, so the
difference between a verdict and a guess is never lost:

```console
$ trust-headless http://127.0.0.1:8199/plain.html 2>&1 | tail -1
trust-headless: http://127.0.0.1:8199/plain.html · … · 1024x768 CSS px · the engine reports this render is final in 27ms (ok)
$ trust-headless --settle 0 --timeout 10 http://127.0.0.1:8199/timers.html 2>&1 | tail -1
trust-headless: http://127.0.0.1:8199/timers.html · … · 1024x768 CSS px · timed out after 10s without the engine calling it final in 10018ms (INCOMPLETE)
```

`--settle 0` disables the clock entirely and trusts the engine verdict alone; a
page with a timer loop then waits for `--timeout`. The default `--timeout` is 10 s
because a dozen real pages settled between 0.4 s and 4.4 s measured here, and a
page that never goes quiet should fail in 10 s rather than in half a minute.

The middle field of that line is what the protocol answered — `HTTP 404
(text/html)`, `Gemini 200 text/gemini`, `1024 bytes` — taken from the fetched
document, not from the controller's status. The two are different things: the
controller's status becomes a resident script actor's own note the moment it
repaints, so a server's verdict disappears behind `Page updated · JS` in any
page that runs script. Measured after that change: a wrong-cased GitHub repo
reports `HTTP 404 (text/html)` in 3.0 s, plain text reports `HTTP 200
(text/plain)`, and Python's own error page reports `HTTP 404 (text/plain)`.

The closing line is prose for a human; the **exit status** is the machine-readable
answer, and it separates "the fetch worked" from "the dump is the whole story":

| Exit | Meaning |
|---:|---|
| `0` | Complete dump. A page answering 404 or 500 is a complete dump: the fetch succeeded, and what the server said is in the line above for the caller to judge |
| `1` | No page loaded — DNS failure, refused connection, unparsable address |
| `2` | Bad command line |
| `3` | Text was dumped but the page never went quiet or final before `--timeout`, so what was printed is as-of-timeout, not the whole page |

Page text is bounded: `--max-chars` defaults to 8000 characters, because an
8000-character budget is the size a fetch tool is expected to hand back and
`text/plain` documents have no natural limit — RFC 2616 arrives as 422,102
characters. A budget never ends the text mid-line when a line broke in the last
quarter of it, and the closing line says `text capped at 8000 of 422102
characters` when the budget bit. `--links` output is not counted against the
budget; ask for it explicitly and it arrives in full.

The engine verdict is worth roughly an order of magnitude on documents that can
reach it — a script-free page used to pay the whole settle window for no reason,
and measured about 0.05 s instead of about 1.3 s. A failed or unparsable
address likewise now returns in tens of milliseconds instead of idling out the
timeout. The actor asks again whenever its event loop would park with nothing
scheduled, so a page whose zero-delay timer or selectionchange task was still
pending at load retires as soon as that work has run. A page with anything to
interact with (a form control, a click target, a `contenteditable` editing
host, whose native editing runs in the actor) stays resident.

One caveat deserves prominence because it decides most real-world behavior:
`Static` requires *no* hover or scroll work, and its hover clause asks whether
the page merely **styles** `a:hover` in a way that can change its render. So a
page that only wants to recolor a link on hover keeps its actor resident
forever, and `page_render_is_final` answers false even though nothing further is
pending. Those clauses state why the engine must stay *reachable*, not why it
must keep *painting*; a driver that wants to stop waiting is asking the painting
question. Until the actor answers the two separately, hover-styled pages fall
back to the quiet period — measured: script-free settles in tens of
milliseconds, a page with a dead script and no hover styling in about 0.16 s,
and one dead script plus `a:hover { color: red }` never.

Residency is not the same thing as cost, and the two are worth measuring
separately before anyone tries to fix the first. Sampling `/proc` on the GB10
workstation while the window-free driver held pages open:

| question | measurement |
|---|---|
| does a resident page burn cycles? | no: `trust-page-lume` recorded **0.000 s** of CPU over 30 s idle. The ~0.6% that shows at all is shared Tokio pool housekeeping, present whether or not a page is resident |
| does residency accumulate across navigation? | no: five chained `location.href` navigations, every page hover-styled so no actor retires, left **one** `trust-page-lume` thread |
| does a resident page's memory grow? | no: flat at **200.4 MiB** at 5 s and at 45 s |
| what does the live DOM plus realm actually cost? | the same page with its one `:hover` rule takes **133.7 MiB**, the same page without it **84.2 MiB**, and a 20 000-object author heap adds **6 MiB** on top |

So residency is one parked thread and roughly 50 MiB, charged to the single
page on screen — the terminal and `trust-desktop` each hold one
`BrowserController`, and `drop_live_page()` reclaims it on the next fetch —
which is a bill, not a leak. The interesting number in that table is the last
one: a document with **no scripts at all** pays a script realm because the live
page is spawned whenever `hover_css_affects_rendering()` is true, so one
stylesheet rule is enough to buy a realm. Collapsing that would mean
separating live selector state from the realm, and the risk surface of that
change is hover itself; the reward is one page's worth of RAM.

#### How `trust-headless` reads a page

Image-driven initialization is not an acceptance gate covered by this driver.
Unlike the terminal and desktop frontends, it currently has no image
fetch/decode scheduler and does not send decoded intrinsic sizes back to the
resident actor. An image's `load` handler can therefore remain pending even
when the text dump exits successfully. Use the appropriate frontend to validate
decoded images and image-dependent page behavior. The
`decoded_image_completion_updates_complete_and_delivers_load` regression test
covers the actor's completion/event boundary, not the headless decoder pipeline.

Text output is built from the display list, so it reports what was painted and
nothing else: text hidden behind a collapsed section, or behind `display:none`,
never appears. Reading it needs two decisions, and getting either wrong mangles
prose.

Runs are grouped into blocks in the order the page drew them, which for in-flow
content is document order, and each visual line inside a block is read left to
right. Sorting runs by `y` alone does not work. docs.python.org paints the
classifier of its heading 3 px above the word it classifies (`— Data Classes` at
`y=149.3` against `dataclasses` at `152.3`), so the classifier sorts first,
every run to its left is measured as though it continued rightward from there,
the gap comes out negative, and the heading arrives as
`— Data Classesdataclasses`. Reordering *within* a line and never across lines
fixes it without inventing a reading order for the page as a whole.

Two ratios decide where a visual line ends, both measured against the line
height rather than fixed pixels so they hold at any font size or device pixel
ratio. Word spaces on real pages come out around **0.2** line-heights; gaps
between unrelated boxes on one line around **3** or more.

| gap between boxes | read as |
|---|---|
| within half a pixel | the same text, no separator |
| up to `COLUMN_GAP_LINES` (1.5 line-heights) | a word space |
| wider than that | a separate line: a second column or an unconnected widget |
| boxes overlapping by more than a fifth of a line | separate lines, never one sentence |

The last row exists because keras.rstudio.com paints a screen-reader-only label
on the logo at the same baseline, which previously read as one word.

`--links` reports every link target the page painted, resolved to an absolute
address against the address that actually answered — `/comments/` on
`example.com/blog/post.html` is reported as `https://example.com/comments/`, and
a fragment as `https://docs.python.org/3/library/dataclasses.html#mutable-default-values`,
because a caller that has to guess where it was reading from cannot use either.
Buttons and form controls report nothing, since they have no address.

Two limits are worth stating. Relative references resolve against the document
URL, not a `<base href>` override: the engine keeps that resolution to itself, and
inventing a second implementation in a driver is how the two drift apart. And
`--format semantic` reports no link targets at all, because the accessibility tree
records a `value` only for form fields; links in that format would need the
engine to carry `href` into `SemanticNode`, not a driver-side guess from geometry.

### `trust-desktop`

`trust-desktop --help` accepts `[--renderer=auto|cpu|hybrid] [URL]`.
`TRUST_DESKTOP_TRACE` and the desktop benchmark inputs are listed below.
Open `src/fixtures/touch_input.html` with the release desktop browser to check
touchscreen panning, directional starts, rotated axes, capture/cancellation,
and button taps. Its event log shows each contact's pointer ID and primary
status. The native input regression can also run without opening a window on
Wayland: `cargo test --release --bin trust-desktop native_touch_panning -- --ignored --nocapture`.
Escape, `stop` and `kill` behave as in the terminal browser; a page in
fullscreen leaves it on Escape, and `kill` also restores the window.

### Developer replay and spike binaries

These tools are opt-in targets and do not open the normal browser UI.
Run the replay tool with `cargo run --release --example trust-browser-replay -- FIXTURE.html`.
It lives under `target/release/examples/` and is not part of the distributed browsers.

| Binary and input | Meaning | Default |
|---|---|---:|
| `trust-browser-replay [--warmups N] [--samples N] [--external NAME=PATH] [--sheet NAME=PATH] FIXTURE.html [...]` | Deterministically replays one or more local HTML fixtures through the shared TRust JS browser pipeline. `--external` and `--sheet` may be repeated to provide named local script/style resources. | warmups `1`, samples `5`; at least one fixture required |
| `trust-js-spike [--tier interp\|bytecode\|jit] [--threshold N] [--benchmark PATH]` | Runs the synthetic TRust JS/`js-engine-benchmark` harness and prints timing, GC, event-loop, and score data. Requires the `trust-js-spike` Cargo feature. | tier `jit`, threshold `0`, benchmark `/usr/share/cry/benchmarks/js-engine-benchmark/run.js` |

Both binaries support `-h`/`--help`.

`trust-browser-replay` runs with no network and virtual time, and prints a JSON report
(per-sample timings, errors, console, fetch counts, SHA-256 of inputs and output). A
fixture passes when it sets `data-replay-state="complete"` and matching nonempty
`data-replay-checksum`/`data-replay-expected` attributes without a JavaScript error
or panic; any failure exits nonzero. `--external` names must equal a script's `src`
attribute exactly, and only parser-inserted classic scripts are served: module
scripts, dynamically inserted scripts and `fetch`/XHR requests fail offline. TRust JS's
`benchmarks/browser-replays/` holds the current fixtures and their run command.

## Live runtime diagnostics

### Cross-frontend and terminal diagnostics

| Input | Value | Effect and output |
|---|---|---|
| `TRUST_NET_TRACE` | presence flag | Adds timestamped request/subresource timing to stderr. The `net:` lines use one shared millisecond origin; DOM mutation and JavaScript phase markers may use the same timeline. `trust-js: @<ms>ms module prefetch <url>` marks a module dependency's fetch starting as its importer's response arrives, `trust-js: @<ms>ms dynamic import <url>` an `import()` fetch starting as `import()` runs, and `trust-js: @<ms>ms dynamic import task <specifier>` the page thread taking that import's task. |
| `TRUST_COOKIE_TRACE` | presence flag | Traces response receipt, jar accept/reject/delete, script access and selected request-cookie counts. Reports `cf_clearance` counts separately, with numeric status/time and a hashed origin identifier, never cookie values or arbitrary names/URLs. `[cookie-attributes]` reports only Secure/HttpOnly/Partitioned booleans and a normalized SameSite category for clearance cookies. `stored-cross-site-challenge` and `request-cross-site-challenge` identify the cross-site challenge-cookie exception; the latter can have count zero. `[cookie-integrity]` compares outgoing clearance values byte-for-byte against bounded in-process receipt copies (64 records, at most 8192 value bytes each); `unknown` includes altered, oversized or evicted receipts, not just mismatches. The flag itself does not change cookie policy. It does **not** redact URLs or other sensitive data emitted by other enabled diagnostics. |
| `TRUST_DIAG_FRAME` | presence flag | Enables the terminal frame report (`DIAGFRAME`) and related page/layout reports (`DIAGGEOM`, `DIAGROUTE`, `DIAGRELAY`). It includes redraws, draw time, page-event work, full replacements, image relayout/render counts, load phases, scroll state, and cascade/layout costs. `DIAGINVALID` lines name each whole-document style invalidation (`all-styles caller=FILE:LINE`) and the attribute, child-list or live-state change that could not prove a narrower one. `DIAGGEOM projection` names the geometry read (and its element) that needed every box projected because the single-border-box index could not answer it. |
| `TRUST_DIAG_PATCH` | presence flag | Adds timing output for incremental region/subtree layout patches. |
| `TRUST_DIAG_INVALID_ROOTS` | presence flag | Adds bounded `DIAGINVALID` reports for queued and coalesced local style roots, large relational-selector invalidations, and input-name dependency fallbacks. Includes node IDs, tags and truncated class hints, but no input values. Use with `TRUST_DIAG_FRAME` to distinguish a cheap local edit from a local root that covers most of the document. |
| `TRUST_STYLE_THREADS` | non-negative integer | Participants in parallel selector-matching passes, including the page thread. `0` disables the passes (every element is matched lazily on first style read); `1` runs them on the page thread alone. Default: the number of allowed highest-capacity cores of a heterogeneous CPU, or the available parallelism when there is no placement preference, at most 16. `DIAGGEOM`'s `pmatch=` field reports passes, elements, distinct rule lists, candidates, participants, and collect/match/merge wall times plus the participants' summed busy time. |
| `TRUST_STYLE_CORES` | `all` | Keeps style worker threads on their inherited CPU mask. By default, on a heterogeneous Linux CPU, workers prefer the highest-capacity cores within that mask. |
| `TRUST_STYLE_VERIFY` | presence flag | After each parallel selector-matching pass, recomputes every result on the serial path and prints `STYLEVERIFY checked=N mismatches=M` (plus the first differing elements). Diagnostic only; doubles matching work. |
| `TRUST_PAINT_CACHE` | `off`, `shadow`, `on` | The retained graphical display list (`layout2/graphics/paint_cache.rs`) reuses a live page's per-fragment paint when the fragment, the Dom state it names and the table lookups it made are all unchanged. Default `on`; `off` paints every fragment afresh; `shadow` validates chunks but always paints them again, comparing the fresh output with the cached one. With `TRUST_DIAG_FRAME` each cached paint reports `DIAGPAINTCACHE` (`reset=` why the cache was dropped, `hit/new/dirty/reads/tainted` leaf outcomes, `roots`/`dirty_nodes` journal size, replayed and painted command counts) and `DIAGPAINTGLOBAL` names the call sites that advanced the paint journal's global stamp since the last paint. `taints=` counts the uncacheable leaves by cause (form, canvas, media, frame, svg, collapsed, pseudo, text-clip, pinned, unbalanced); `TRUST_DIAG_PAINT_MISSES` also prints the first misses of each paint as `PAINTCACHE miss`. |
| `TRUST_PAINT_VERIFY` | presence flag | After each cached paint, paints the page in full with a fresh builder and compares the complete outputs (always on under `cfg(test)`). A difference prints `PAINTCACHE MISMATCH` with the first differing command and the chunk that produced it, uses the full result and drops the cache. Doubles paint work. |
| `TRUST_DIAG_SCROLL_BOXES` | presence flag | Makes the HTTP path use the one-shot transform for inner-scroll-box investigation instead of retaining a resident actor. Diagnostic-only; pair it with the current scroll/geometry output when investigating nested scrollers. |
| `TRUST_NO_FRAME_SKIP` | presence flag | Disables the terminal's identical-frame suppression and restores the always-draw path. Useful for A/B measurements of redraw behavior. |
| `TRUST_DUMP_RAW` | directory path | Writes each live serialized HTML render as `render_<timestamp-or-sequence>.html` for offline replay/diffing. The directory must already exist. Used by both the terminal app and shared browser controller. |
| `TRUST_LAYOUT_TRACE` | presence flag | Prints graphical layout stage timing from `layout2::lay_out_graphical`. |
| `TRUST_FRAG_DIAG` | presence flag | Dumps the resolved graphical fragment tree (tag, position, size, and clip). Used with `layout_dump` for layout/paint discrepancies. |
| `TRUST_PANIC_LOG` | file path | Appends every panic, including background-thread panics, with thread name, terminal-owner status, message, and forced backtrace. The normal terminal panic hook remains separate. |
| `TRUST_UA_FIREFOX` | affirmative value (`1`, `true`, `yes`, `on`) | Replaces TRust's own User-Agent (`Mozilla/5.0 (X11; Linux x86_64) TRust/0.4`) with Firefox's current one (`Mozilla/5.0 (X11; Linux x86_64; rv:153.0) Gecko/20100101 Firefox/153.0`) for diagnostics. Selection happens once per process, so the header on every HTTP/1.1, HTTP/2 and HTTP/3 request, fetch/XHR, WebSocket handshake and download matches `navigator.userAgent` in the page, every frame and every worker. Both are in HTML's Gecko navigator compatibility mode (`appVersion` `5.0 (X11)`, `productSub` `20100101`, empty `vendor`, `oscpu` and `taintEnabled()`), and neither sends `Sec-CH-UA*` client hints. Prints one stderr line naming the active string. TRust's `Accept`, `Accept-Language`, `Sec-Fetch-*` and `Sec-GPC` values are unchanged. Unset, empty or `0` keeps TRust's User-Agent. |
| `TRUST_WEBGL_TRACE` | presence flag | Prints why a page's WebGL context could not be created. |
| `TRUST_NO_SPARE_ENGINE` | presence flag | Disables the pre-warmed spare page engine in every frontend, so each navigation builds its TRust JS engine cold. Read once per process. With `TRUST_NET_TRACE`, the spare's warm-up and claims appear as `js :` lines (see [Spare page engine](#spare-page-engine)). |
| `TRUST_TRACE_PAGE_EVENTS` | presence flag | Prints a `[trace-event] <variant>` line to stderr for every page event the shared controller handles (`Updated`, `Static`, `Patched`, `Trouble`, navigation/settle events). Useful for proving which render path a page reached and in what order. |
| `TRUST_MEDIA_LOG` | presence flag (`0` disables) | Prints `trust-media:` lines to stderr from the page actor's media host: each media element load (URL; `load (deferred)` for a player waiting for a playback request under `preload="none"`), MediaSource attachment, every Media Source Extensions operation (`add`, `prepare`, `append`, `process` with the SourceBuffer's buffered ranges, `remove`, `endOfStream`, `detach`, …), append errors with the byte stream violation that caused them, and player reports (metadata, ready states, waiting/playing, seeks, the end, errors) except the periodic time and progress reports. |
| `TRUST_MEDIA_DUMP` | directory path | Appends the bytes every SourceBuffer receives to `ms<id>-sb<n>.bin` in the directory (which must exist), so a site's MSE byte stream can be replayed offline. |
| `TRUST_AUDIO` | `null` | Plays media and Web Audio in silent real time instead of on PulseAudio/PipeWire or ALSA. `trust-headless` always does. |
| `TRUST_FFMPEG` | `0` | Disables the system FFmpeg decoders (libavcodec loaded at run time): only the bundled decoders remain, which changes `canPlayType()`, `MediaSource.isTypeSupported()` and Media Capabilities answers to match. |
| `TRUST_FFMPEG_LIB` | libavcodec path | Loads exactly this libavcodec (FFmpeg 5.0–9.0, libavcodec 59–63) instead of searching the system's sonames. |
| `TRUST_FFMPEG_LOG` | presence flag | Leaves FFmpeg's own logging on (TRust silences it by default), so its decoder messages reach stderr. |
| `TRUST_HWDEC` | `0`, or device types such as `vulkan,cuda` | Hardware video decoding through FFmpeg's hwaccels. With no explicit order, Linux keeps pictures up to 76,800 pixels (320 × 240) in software to avoid device setup and frame transfers. For larger or unknown sizes, the default tries `vaapi`, then `cuda` (NVDEC), then `vulkan` (Vulkan Video) and uses the first device that opens; `0` (or `off`/`none`) decodes in software. A list names the device types to try, in order. Which formats the device decodes (H.264, HEVC, VP9, AV1) is learned once per process by decoding a small keyframe, and informs Media Capabilities' `powerEfficient` estimate. Low-resolution software video up to 4.608 million pixels/s also qualifies. |

#### A/B-testing a site's User-Agent gate

Sites sometimes gate features on the `User-Agent` string. TRust's own is
`Mozilla/5.0 (<frozen platform>) TRust/0.4` (`USER_AGENT` in `src/http.rs`).
Compare it with Firefox's on the same navigation:

```sh
target/release/trust https://example.org/                      # TRust/0.4
TRUST_UA_FIREFOX=1 target/release/trust https://example.org/   # Firefox/153.0
```

If neither is accepted where real browsers are, the reserved next step is a
Chrome-compatible User-Agent: append ` Chrome/153.0.0.0 AppleWebKit/537.36
Safari/537.36` to `USER_AGENT`. `navigator` then follows HTML's Chrome
compatibility mode and requests to potentially trustworthy URLs carry
low-entropy `Sec-CH-UA`, `Sec-CH-UA-Mobile` and `Sec-CH-UA-Platform` hints,
both derived from that string. A first page load that answers 401/403 before
any script ran points at such a server-side gate (check with
`TRUST_NET_TRACE`).

The enabled form prints `TRUST_UA_FIREFOX: diagnostics report Firefox's
User-Agent: ...` once to stderr, and `navigator.userAgent` in the page agrees
with the header. The conformance tests for both halves are:

```sh
cargo test --lib -- firefox_user_agent_diagnostic_is_opt_in one_user_agent_header_describes_both_wire_and_scripts
cargo test --lib -- default_user_agent_names_trust_in_a_compatible_shape low_entropy_client_hints_describe_the_user_agent
cargo test --lib -- navigator_user_agent_and_appversion_follow_the_environment_value
```

The replacement is the reduced User-Agent Firefox sends by default (Firefox 100
onward), read from the locally installed Firefox 153 build: its platform
fragment, `rv:` and product tokens. To imitate a newer Firefox, update the
`FIREFOX_USER_AGENT` constant in `src/http.rs`; do not extend the diagnostic to
Firefox's `Accept`, `Sec-*`, or plugin-flavoured metadata, which stays TRust's
own by design.

### TRust JS diagnostics

| Input | Value | Effect and output |
|---|---|---|
| `TRUST_JS_TRACE` | presence flag | Logs TRust JS script start/completion, JavaScript errors, console messages, and unhandled rejection details to stderr. |
| `TRUST_JS_TASK_TRACE` | presence flag | Emits a once-per-second resident page-actor task census: turns, commands, interactions, host/platform/timer/lifecycle work, render passes, updates, finishes, and queue state. |
| `TRUST_JS_PROBE` | JavaScript source | Evaluates the supplied expression/source in the resident page after a task and prints its value, throw, interruption, or parse error. This is a diagnostic probe, not page content. It runs as author script: host bindings and the platform's private control object are not reachable from it. |
| `TRUST_JS_DIAGNOSTIC_INIT` | JavaScript function body | Opt-in instrumentation called once after the resident main-page platform bootstrap, before author scripts. It receives the lexical parameter `__trustDiagnosticReport`, never a Window property. This callback accepts exactly one valid JSON object string, at most 4 MiB, and prints one `trust-js: diagnostic:` line; malformed, oversized or repeated submissions throw/report diagnostic errors. It is not installed in child frames, workers, or replay-only engines, and is never rerun by diagnostic drains. Initializer errors do not skip author scripts. A one-shot `load` listener can capture the callback, install a completion hook and start a benchmark after setup. For controlled timing, disable both `TRUST_JS_PROBE` and `TRUST_JS_TRACE`; retain `--js-diagnostics` for errors at exit. Leave this flag unset for ordinary acceptance browsing; hooks can alter page behavior and may emit private data. |
| `TRUST_PRELUDE_FILE` | file path | Replaces the embedded platform prelude (`js_platform.js`) with the given file's contents for the process, read once on first use. Intended for rapid iteration on prelude code: edit `src/js_platform.js`, set this to that path, and the *next page load* picks the change up — no rebuild or relink is needed. The override is read in the TRust JS backend at prelude evaluation time, independently of `__trust_cfg`. Release/shipped builds keep the embedded prelude; leave this unset. An unreadable path falls back to the embedded prelude. The override is still enclosed by `js::private_bootstrap`, which captures the host bindings lexically and deletes every `__`-prefixed global before author code runs. |
| `TRUST_WORKER_PRELUDE_FILE` | file path | Replaces the complete assembled worker prelude, including shared platform blocks, for diagnostic iteration. Read once on first worker creation; an unreadable path uses the embedded prelude. Leave unset for acceptance testing and normal browsing. The assembly order is defined by `js::worker_prelude()`; `js::private_bootstrap` encloses the override exactly as it does the embedded source. |
| `TRUST_TRACE_NODE_ACCESS` | presence flag | Logs each DOM host operation that refused a node because the calling Window Realm's origin is not same origin-domain with the node's Document (`[node-access] <operation>: context <id> denied node <id>`). Single-Realm pages and workers never check. Use it to diagnose a frame feature that stops working; the refusal itself is the intended defense in depth. |
| `TRUST_TRACE_FRAMES` | presence flag | Requests the prelude's gated frame-flow trace, emitted as `FT ...` console lines (`log: FT …` under `--js-diagnostics`): frame hydration, navigation, resource completion, native click target paths, and script discovery. Includes Window message origins/target origins, serialized lengths, frame IDs, transfer counts, and MessagePort queue enablement/delivery (not message contents). The trace flag travels through `__trust_cfg.frameTrace`, including child Window Realms. |
| `TRUST_TRACE_CHALLENGE_MESSAGES` | presence flag | Emits `[challenge-message]` records for Window messages to/from the exact `https://challenges.cloudflare.com` origin. Records send, target-origin drop, deserialize failure, dispatch start and dispatch return, with network-correlated timestamps and frame IDs. Reads the already-serialized wire, not author objects: no additional getters, serialization, or message listeners. Logs only allowlisted event/retry/reason names, bounded numeric error codes/intervals, and presence flags for opaque result/token fields; no token/cookie values, arbitrary field names, URLs or widget IDs. Unknown strings are redacted. Parsing is limited to 64 KiB per wire; output to 4,096 records per process. The flag is inherited by child Window Realms and is off by default. `dispatched` means event dispatch returned, not that the challenge succeeded. |
| `TRUST_JS_TRACE_ERRORS` | `1` or diagnostic substring | Opt-in engine diagnostics for native errors, including caught exceptions. Bounded to 1024 matching errors per process. Feature probes often intentionally catch errors; this is not an uncaught-error counter. |
| `TRUST_JS_TRACE_ERROR_SOURCE` | presence flag or character limit | With `TRUST_JS_TRACE_ERRORS`, include up to four interpreted stack frames' source prefixes (default 800 characters each; numeric limits capped at 16,384). Non-callable primitive diagnostics also include up to 32 bounded callee previews and argument types. May contain private page/script data; keep logs local and inspect before sharing. No author getters or `toString` methods are invoked. |
| `TRUST_JS_TRACE_UNDEFINED_PROPERTIES` | presence flag | Records the last 32 slow-path property reads returning `undefined` on each execution thread. Matching `TRUST_JS_TRACE_ERRORS` diagnostics print their bounded property/function names and receiver types; named reads include the native object kind and up to eight own descriptor names. This is a partial history, not proof of absent properties: getters and proxies can return `undefined`. It never repeats a lookup or invokes author diagnostic hooks. Logs may contain private names; keep them local. |
| `TRUST_JS_TRACE_BOUND_CALLS` | presence flag | Records the last 256 bound-function call/return events per execution thread; matching `TRUST_JS_TRACE_ERRORS` diagnostics print parent call IDs and bounded native argument/result previews. Does not replace browser functions, invoke author accessors/traps, or retain returned objects. A diagnostic run still incurs logging overhead and may expose private script data; keep its logs local. |
| `TRUST_JS_TRACE_BOUND_ARRAYS` | presence flag | With bound-call tracing, records native descriptor changes in small arrays owned by the first saved argument, before and after calls. Scans at most 16 own fields, 4 arrays of 16–512 entries, and retains at most 16 preview snapshots without retaining JS values. Useful for tracking corrupted working state without replacing JavaScript functions or arrays; keep the potentially private output local. |
| `TRUST_JS_FN_PROFILE` | presence flag | Opt-in interpreted function timing, including compiled execution entered through the interpreter; reports inclusive/self time and callers. Each reported entry also includes its internal compilation, activation, scope and same-realm state sampled on the first entry in that batch; this is not a count of fast-path misses. Adds overhead and is not an uninstrumented wall-time benchmark. `TRUST_JS_FN_PROFILE_FLUSH_SECONDS` sets the minimum elapsed time before a completed call can flush a batch. |
| `TRUST_JS_FN_PROFILE_SOURCE` | presence flag | With function profiling, include up to 16,384 source characters for each reported hot function (at most 32 per batch). This can expose private page code; keep captures local. |
| `TRUST_JS_JIT_CODE_BUDGET_MB` | integer, 1–1024 MiB | Process-wide requested executable-byte cap shared by JavaScript and native RegExp code. Read once; invalid values use the default (128 MiB). It does not reserve that much memory up front. The cap excludes page rounding and non-executable metadata. Function profiles and `TRUST_JS_PERF_METRICS` report live requested bytes, limit and rejected reservations. JavaScript bodies deferred for budget pressure retry only when their requested capacity becomes available; unsupported bodies remain on the checked VM. No live code is evicted or patched. |
| `TRUST_JS_JIT_NO_JSCVT` | presence flag | ARM64 generated code uses the portable guarded ToInt32 sequence (with its checked-helper fallback) for bitwise operators even when the CPU implements FEAT_JSCVT (`fjcvtzs`). Read once per process. Use it to compare the two code paths or to rule out the instruction when diagnosing a numeric difference; results must be identical. |
| `TRUST_JS_JIT_INLINE_STUBS` | presence flag | ARM64 generated code emits name-cache validation, generic property-cache probes, secondary call-cache probes and direct-call sequences at every site instead of in per-chunk shared stubs (by default only loop bodies keep name validation and direct calls in line). Read once per process. A code-size and performance comparison only; results must be identical. |
| `TRUST_JS_JIT_HOT_LOOP_OPS` | positive integer | Bytecode-op bound on loops that keep ARM64 name checks and direct-call sequences in line (default 512). Larger loops, such as flattened dispatch loops in obfuscated code, use the shared stubs. Read once per process; a code-size and performance comparison only. |
| `TRUST_JS_JIT_CHUNK_STUBS` | presence flag | Each ARM64 chunk carries its own copy of the shared stubs instead of a veneer into the process-wide stub table. Read once per process. A code-size comparison only; results must be identical. |
| `TRUST_JS_TAIL_CALL_DEPTH` | non-negative integer | Execution-context depth below which a strict-mode tail call runs as an ordinary call (default 1024); at or past it the call is staged as a proper tail call, so unbounded tail recursion stays bounded. `0` stages every tail call. Read once per process. Diagnostic: legacy `caller` values and stack traces can differ between the two paths. |
| `TRUST_JS_GC_LOG` | presence flag | Logs post-collection object counts at allocation and task-boundary collections, with retained Realm, template, pin and host-settings counts. A task-boundary reclaimed count excludes objects already released by reference counting while the task unwound. |
| `TRUST_JS_GC_DUMP` | presence flag | Dumps bounded root-property/scope-name samples, object-kind and initial-root counts, root-array size buckets, kept/pool counts, largest array length and the current stack. Reports the six most frequent function bodies among at most 1,024 sampled distinct bodies, with omitted-instance counts and names capped at 80 characters. Counts describe the pre-sweep snapshot, not the final live graph. Uses internal metadata without invoking author hooks; may expose private names, so keep captures local. Adds diagnostic traversal overhead. |
| `TRUST_JS_GC_DUMP_MIN_OBJECTS` | non-negative integer | With `TRUST_JS_GC_DUMP`, skip snapshots below this object count. Missing/invalid values use zero. Useful for restricting output to large-heap pressure events. |
| `TRUST_JS_GC_DUMP_ROOT_LIMIT` | positive integer | Maximum object-root records per dump, default 60, clamped to 1–16,384. Includes internal object identity and external-reference counts (excluding diagnostic temporaries). `TRUST_JS_GC_DUMP` also reports native DOM roots, allocation leases and resource leases grouped by owner document on each full host trace, independently of the engine object-count floor. |
| `TRUST_JS_GC_RETAINING_PATHS` | presence flag | Independently traverses full-GC snapshots of 15,000–500,000 objects and logs root-to-Realm retaining witnesses (at most 128 links each). Includes environments, native graph, explicit captures, internal slots and ephemerons; an ephemeron label requires both its inputs live but displays only one path. Diagnostic only: adds substantial traversal/storage work, exposes private property/binding names, and never changes collector marks or executes author hooks. |
| `TRUST_JS_TRACE_CODE_POINT_ERRORS` | presence flag | Logs the already-converted invalid number, argument index and argument count for at most 32 `String.fromCodePoint` errors per process. Does not repeat coercion or alter exception behavior. Diagnostic numeric inputs may be private; keep captures local. |
| `TRUST_TRACE_FETCH` | presence flag | Logs every page fetch to stderr as `[fetch-trace] @<ms>ms sync|async <METHOD> <url>` (the time the request reached the host, on the `TRUST_NET_TRACE` timeline), followed by `[fetch-trace] result status=<N> type=<TYPE> len=<N>` when the response resolves through the unbuffered result path (`len=0` for a body that streams), and `[fetch-trace] body id=<N> end=<outcome> encoded=<N> decoded=<N>` when a streamed body ends. With `TRUST_NET_TRACE`, a response whose body streams is marked `(body streams)` and its line is printed at the header section. Pair with `TRUST_JS_TRACE` and `--js-diagnostics` to reconstruct a page's script/fetch timeline. |

Set `TRUST_HTTP_CACHE_TRACE=1` to log session HTTP cache decisions for native
stylesheet and script requests. Each `[http-cache]` line reports the action,
request destination, policy reason, and encoded and decoded byte counts. Sum
the counts within one action when comparing cold and warm navigations. A
cache lookup and a later store can both refer to the same request.

For streamed Fetch responses, set `TRUST_TRACE_FETCH_STREAMS=1`. The
`[fetch-stream]` lines record headers, the first nonempty decoded chunk and
body completion on the network side. On the receiving side, `response_task`
marks when the response starts processing in its realm, and `first_pull`
marks when the body's stream first takes bytes from the network buffer.
An unread body may never produce a pull. All phases use the shared
`TRUST_NET_TRACE` clock. The Unix millisecond timestamp aligns these
readings with external screen captures. The stream
ID is process-unique. The endpoint is the first 16 hexadecimal digits of
SHA-256 over the serialized URL origin followed by the path. These lines
contain timing, status and byte counts. The first decoded chunk may precede
displayable content.

To measure progress within a particular response, set `TRUST_TRACE_FETCH_STREAMS`
to its 16-digit endpoint fingerprint. Matching transfers also record decoded
bytes arriving (`chunk_progress`) and leaving the network buffer (`pull_progress`).
`first_pull_demand` measures the first host pull registration and the decoded
bytes buffered at that instant. The numeric `wake_requested` and
`wake_enqueued` fields report that registration's immediate networking wake.
A value of 1 followed by 0 records an unavailable queue.
Compare cumulative byte counts across the two boundaries because a pull may take
several chunks at once. Each boundary logs its first 32 nonempty pieces and then
counts that are powers of two. `body_end_task` records when the receiving actor
processes the transfer's end, and `reader_end` when a pull observes the end.
Both include the bytes handed to the stream and those still buffered.

### Dedicated worker resources

Dedicated workers have no fixed count quota. Each has its own native thread and
TRust JS realm, using Rust's default thread stack instead of a 64 MiB reservation;
TRust JS grows execution-stack segments on demand. Idle workers block on their inbox
without polling. Creation is constrained by available memory and OS thread
resources; an OS thread-creation failure queues a Worker `error` event with the
underlying error message.

Worker messages use a dynamically allocated FIFO, with redundant MessagePort
wakeups coalesced. Termination cancels that worker's script/module/fetch work
without cancelling its owner or siblings; document cancellation reaches every
worker. A completed worker releases its native resources and the host's reference
to its JavaScript wrapper after queued replies have been dispatched.

Run the resource/lifecycle regressions with `cargo test --lib worker` and
`cargo test --release --lib worker`. These include 32 simultaneously live workers,
burst-message ordering, deep execution on the default stack, simulated OS thread
exhaustion, and cancellation during a stalled worker-script fetch. These checks
verify browser behavior, not acceptance by any particular challenge provider.

### Archive SVG / Hybrid image-lifetime regression gate

Run the pixel gates on a machine with a working Hybrid GPU adapter:

```sh
cargo test --lib -- --test-threads=1 --nocapture \
  archive_svg_pixels_survive_hover_and_resource_key_changes \
  hybrid_recycles_image_slots_without_erasing_replacement_pixels \
  hybrid_texture_update_and_insertion_preserve_aligned_and_unaligned_rows \
  hybrid_startup_uses_small_gpu_memory_blocks \
  hybrid_texture_retirement_releases_a_texture_without_another_submit \
  hybrid_releases_unused_textures_and_replays_abandoned_uploads \
  hybrid_reclaims_replaced_bitmap_after_invalid_pixels \
  hybrid_reuploads_reinserted_stable_image_handle_without_erasing_it
```

The Archive fixture contains the actual book/Wayback SVG geometry and compares
GPU readback with the CPU renderer, including each image's own rectangle,
after repeated hover and resource-key changes. The other gates cover
same-handle updates, aligned and padded upload rows, releasing unused textures,
and retrying a frame after discarding its command encoder.
The startup check reads wgpu's allocator report on backends that provide one.
The retirement check lets the last submission finish without another frame
and checks that the device releases the old texture.
An unavailable adapter means **not exercised**, not a visual pass; the new gates
print that explicitly. SVG decoding and `trust-headless` text dumps alone do
not cover the Hybrid GPU upload path.

For release acceptance, load Archive.org in the actual release desktop using
the normal Hybrid renderer, both with diagnostics unset and with
`TRUST_DESKTOP_TRACE=1`. Check the Wayback logo and every top-bar icon after
load and hover. Compare with installed production using matching conditions;
trace overhead can expose timing-sensitive defects in production too. In the
2026-09-05 failure, an encoded atlas clear/copy executed after a queue texture
write and erased the new image. Vello GPU 0.4 samples browser-managed textures.
TRust records texture uploads and their draws together in command order.

### Repeated SVG sizes / scrolling crash

An SVG used at different concrete object sizes in one frame needs independent
raster registrations. Both desktop backends cache SVG variants by source,
revision, CSS viewport, and device pixel dimensions. Every variant counts toward
the existing 256-entry limit; entries referenced by the current frame cannot be
evicted. Scrolling translations reuse registrations.

```sh
cargo test --release --lib repeated_svg_sizes_survive_scrolling -- --test-threads=1 --nocapture
cargo test --release --lib svg_cache_variants_obey_budget -- --test-threads=1 --nocapture
cargo test --release --bin trust-desktop inline_svg_animation_is_available -- --nocapture
RUST_BACKTRACE=1 target/release/trust-desktop https://mouse.dev/blog/muse-runtime-export/
```

The pixel tests cover A/B/A size ordering, fractional CSS sizes with identical
integer raster dimensions, device scale changes, scrolling, and cache pressure.
For native acceptance, rapidly scroll between the article's top and footer,
including frames showing the shared header/footer SVG logo at different sizes.
Repeat with `--renderer=cpu`; the normal Hybrid run must stay on Hybrid without
an image-registry panic or CPU fallback. GPU tests print an explicit notice if
no adapter is available, which is not a GPU pass.

The animated header also changes its inline SVG path on each animation frame.
Desktop presentation prepares those self-contained SVG data snapshots before
submitting the frame; an asynchronous decode would insert a loading rectangle
between successive shapes. External images keep their asynchronous loader.
The native scheduler regression checks current path pixels before any worker
completion, failed SVG handling, and ordinary network request scheduling.
For animation diagnosis, `TRUST_DUMP_RAW` records the actor's ordered DOM
snapshots; compare the header's `--p` values with the native paint trace.
Ordinary page wheel units move 120 CSS pixels; touchpad pixel deltas retain
their exact device-scaled distances. The wheel amount is a UA preference,
not an animation-timing requirement. Terminal scrollback keeps its own scale.

Standards basis: CSS Images 3 §4.2 object negotiation and SVG 2 §8.3 initial
viewport, plus SVG 2's rendering tree and HTML's update-the-rendering order,
local 2026-09-06 snapshots cited beside `ImageCacheKey` and `prepare_svg_data`.

### Covered-window presentation / bounded controller handoff

The native controller's actor bridge must not drain bounded actor output into
an unbounded UI queue. `core::events` keeps at most 16 queued events and merges
only adjacent, complete, diagnostic-free `Updated` snapshots with the same
document generation and cumulative fetch count. A quiet paint stream therefore
retains only its latest queued snapshot. Navigation, history, input results,
patches, diagnostics, incomplete renders, and final/static events remain FIFO
barriers; a full barrier queue applies asynchronous backpressure. Retired layouts
are released outside the queue lock, and native wakes are coalesced at the
empty-to-nonempty edge.

Both CPU and Hybrid desktop presenters call winit's `pre_present_notify` just
before an actual surface presentation. On Wayland this arms the compositor frame
callback that paces redraws. Do not arm it for a skipped frame with no commit,
and do not use keyboard focus as a substitute for window visibility.

Focused gates:

```sh
cargo test --release --lib core:: -- --test-threads=1
cargo test --release --bin trust-desktop -- --test-threads=1
cargo test --release --lib render:: -- --test-threads=1 --nocapture
```

The queue tests include 10,000 updates with a paused consumer, snapshot release,
generation/barrier preservation, cumulative nonzero fetch counts, shutdown,
multiple waiting producers, and cancellation. GPU readback tests are necessary
for pixels but do not exercise native swapchain presentation. For that gate,
use an **optimized release desktop**, verify the log selected the real Hybrid
adapter, open ShowBuzz, and completely cover the window for at least 13 minutes.
Record RSS with a process-specific memory guard; then uncover and check the
current clock and working hit testing. Also test repeated cover/uncover,
minimize/restore, resize, and a still-visible but unfocused window, plus a CPU
control. The original failure reached multiple GiB while covered and immediately
released most of it on exposure; a visually hidden window alone is not a pass.

Standards basis: WHATWG HTML [update the rendering](https://html.spec.whatwg.org/multipage/webappapis.html#update-the-rendering)
and [event-loop processing model](https://html.spec.whatwg.org/multipage/webappapis.html#event-loop-processing-model),
local revision `e5071a20c8569d8a3ec02ed27dd01b948773f850` (2026-09-06 snapshot),
and the installed Wayland `wl_surface.frame` contract. Coalescing presentation
snapshots is not permission to discard JavaScript tasks or semantic events.

### English-preference regression gate

The normal build keeps HTTP language preferences, NavigatorLanguage, and native
Intl defaults in US English regardless of the host environment. Exercise both
the language contract and preservation of TRust JS's native Intl/GC APIs with:

```sh
LANG=de_DE.UTF-8 LC_ALL=de_DE.UTF-8 LANGUAGE=de_DE:de TZ=Europe/Berlin \
  cargo test --lib -- --test-threads=1 locale::tests:: \
    platform_prelude_preserves_native_language_builtins \
    default_accept_language_reaches_the_wire
```

Repeat with `cargo test --no-default-features --lib` to check the system
allocator build. These tests use a local fixture and loopback HTTP server;
they do not contact public sites. Explicit locale requests remain supported.

### WebSocket diagnostics

| Input | Value | Effect and output |
|---|---|---|
| `TRUST_WS_DIAG` | file path | Appends WebSocket handshake, open/close, error, and frame diagnostics to this file. A file is used because stderr can race task/process shutdown. |
| `TRUST_WS_DIAG_CAP` | non-negative integer | Maximum payload bytes echoed per frame in the WebSocket diagnostic. Default: `300`. |

## Network and browser-workload test inputs

All tests in this section live in [`src/http.rs`](src/http.rs). The test name is
the final argument in each example.

### Common inputs

| Input | Value | Effect and default |
|---|---|---|
| `TRUST_NET_DIAG` | absolute URL | Primary URL for `net_diag`, `diag_all_errors`, `form_fill_submit_diag`, `img_box_diag`, and `wpt_diag`. Required by those tests. |
| `TRUST_NET_DIAG_OUT` | file path | Writes the newest or final post-JavaScript HTML snapshot to this file when supported by the diagnostic. |
| `TRUST_DIAG_VP` | `WIDTHxHEIGHT` | Synthetic viewport in terminal cells for network diagnostics. Defaults vary by test: `80x24` (`net_diag`), `120x40` (`click_diag`), and `200x50` (`diag_all_errors`, `img_box_diag`, browser gate, and WPT). |
| `TRUST_DIAG_COOKIE` | `name=value[; name2=value2]` | Seeds the process cookie jar before the cold fetch. This is useful for controlled authenticated/cookie-gated pages. |
| `TRUST_DIAG_INJECT` | JavaScript file path | Inserts the file's source into a `<script>` at the beginning of `<head>` before page scripts run. |
| `TRUST_DIAG_SETTLE` | presence flag | Drains post-shell live-page `Updated` events so SPA mounts and later errors are included. |
| `TRUST_DIAG_DRAIN` | integer | Maximum number of settle events to drain when `TRUST_DIAG_SETTLE` is enabled. Default: `6`. |
| `TRUST_DIAG_DRAIN_TO` | seconds | Timeout for each settle-event receive. Default: `20`. |

### `net_diag`

```sh
TRUST_NET_DIAG=https://example.test/ \
  cargo test --release net_diag -- --ignored --nocapture
```

The basic fetch/JavaScript diagnostic reports the response, JavaScript outcome,
live/static classification, and a bounded initial or settled HTML snapshot.
Add `TRUST_DIAG_SETTLE=1` for a live SPA's post-shell state. It also accepts
`TRUST_DIAG_CLICK=<DOM-node-id>` to dispatch a click and
`TRUST_DIAG_SCROLL=<count>` to send repeated bottom-directed scroll commands.

| Input | Value | Effect and default |
|---|---|---|
| `TRUST_DIAG_CLICK` | numeric DOM node id | Dispatches a click through the resident actor, then reports navigation, updates, and errors. |
| `TRUST_DIAG_SCROLL` | integer count | Sends that many scroll commands toward the document bottom. Invalid values fall back to `5`. |
| `TRUST_DIAG_SCROLL_STEP` | floating-point CSS-pixel distance | Multiplier for each scroll step. Default: `100000`. |

### `click_diag`

```sh
TRUST_CLICK_DIAG=https://example.test/ \
  TRUST_CLICK_TEXT='Open' \
  TRUST_CLICK_PROBE='id="dialog"' \
  cargo test --release click_diag -- --ignored --nocapture
```

`TRUST_CLICK_DIAG` is the URL (distinct from `TRUST_DIAG_CLICK`, which is a
node id). The harness finds an element by link text, clicks it through the live
actor, and checks whether a probe substring disappears.

| Input | Value | Effect and default |
|---|---|---|
| `TRUST_CLICK_DIAG` | absolute URL | Required target URL. |
| `TRUST_CLICK_TEXT` | text substring | Link/click target text. Empty means no primary click. |
| `TRUST_CLICK_PROBE` | HTML substring | Probe checked before/after the click. Default: `id="disclaimer"`. |
| `TRUST_CLICK_WAIT` | seconds | Click/post-click wait. Default: `8`. |
| `TRUST_CLICK_RETAIN` | HTML substring | Optional assertion that the post-click snapshot retains this marker. |
| `TRUST_CLICK_FIND2` | HTML/tag substring | Optional second click target, resolved from the newest snapshot. |
| `TRUST_SET_FIND` | HTML/tag substring | Optional editable element to locate before clicking. |
| `TRUST_SET_VALUE` | text | Value sent to the element found by `TRUST_SET_FIND`. |
| `TRUST_EVT2_DUMP` | directory path | Writes progressive second-click snapshots as `evt2-<n>.html`. |

### `form_fill_submit_diag`

```sh
TRUST_NET_DIAG=https://example.test/login/ \
  TRUST_FORM_SUBMIT_TEXT='Sign in' \
  cargo test --release form_fill_submit_diag -- --ignored --nocapture
```

Loads a login-style page, fills the first text and password inputs, clicks the
matching submit button, and reports enablement, events, errors, and final HTML.
`TRUST_FORM_SUBMIT_TEXT` defaults to `ログイン`. `TRUST_NET_DIAG_OUT` may save
the final snapshot.

### `diag_all_errors`

```sh
TRUST_NET_DIAG=https://example.test/ \
  TRUST_DIAG_VP=200x50 \
  cargo test --release diag_all_errors -- --ignored --nocapture
```

Drains the full live settle and reports the accumulated unique JavaScript
errors/stacks rather than only load-time errors. It accepts the common
`TRUST_NET_DIAG`, `TRUST_DIAG_VP`, `TRUST_DIAG_SETTLE`, and
`TRUST_NET_DIAG_OUT` inputs.

### `browser_workload_gate`

This is the strongest live-site acceptance harness. It checks actor
responsiveness, optional named-control activation, fatal errors, HTML
milestones, semantic-control disappearance, DOM size, and site-specific
completion checks for YouTube, Twitch, Steam, and Speedometer.

```sh
TRUST_BROWSER_GATE=https://example.test/ \
  TRUST_BROWSER_GATE_CLICK='Start' \
  TRUST_BROWSER_GATE_EXPECT_HTML_CONTAINS='summary' \
  TRUST_BROWSER_GATE_EXPECT_CONTROL_GONE='Start' \
  cargo test --release browser_workload_gate -- --ignored --nocapture
```

| Input | Value | Default/effect |
|---|---|---|
| `TRUST_BROWSER_GATE` | absolute URL | Required page under test. |
| `TRUST_BROWSER_GATE_SECONDS` | integer seconds | Initial/final milestone deadline. Default: `45`. |
| `TRUST_BROWSER_GATE_FIXTURE` | absolute HTML file path | Replays a captured main response at the requested URL when navigation is rate-limited; referenced subresources still use the requested origin. |
| `TRUST_BROWSER_GATE_TYPE` | text | Types into a named live text control before the optional click and requires the text to appear in the DOM. |
| `TRUST_BROWSER_GATE_TYPE_INTO` | accessible-name substring | Selects the text control for `TRUST_BROWSER_GATE_TYPE`. |
| `TRUST_BROWSER_GATE_DESKTOP` | presence flag | Uses the desktop actor presentation path, omitting terminal adaptation. |
| `TRUST_BROWSER_GATE_KEY_TIMING` | presence flag | Waits for each typed key acknowledgement and reports its latency and intervening render updates; pair with `TRUST_BROWSER_GATE_DESKTOP` for desktop input diagnosis. |
| `TRUST_BROWSER_GATE_CLICK` | accessible-name substring | Activates the first exposed activatable control whose accessible name contains this text. |
| `TRUST_BROWSER_GATE_CLICK_SECONDS` | integer seconds | Deadline after the named click. Default: `20`. |
| `TRUST_BROWSER_GATE_EXPECT_HTML_CONTAINS` | HTML substring | Required final HTML milestone; for interactive pages it is also the default initial milestone. |
| `TRUST_BROWSER_GATE_EXPECT_INITIAL_HTML_CONTAINS` | HTML substring | Optional separate pre-click milestone. |
| `TRUST_BROWSER_GATE_EXPECT_HTML_NOT_CONTAINS` | HTML substring | Forbidden final HTML milestone. |
| `TRUST_BROWSER_GATE_EXPECT_CONTROL_GONE` | accessible-name substring | Asserts no matching activatable control remains after the click. |
| `TRUST_BROWSER_GATE_EXPECT_NO_ERRORS` | presence flag | Requires zero collected JavaScript errors (otherwise errors are printed but do not automatically fail). |
| `TRUST_BROWSER_GATE_MIN_NODES` | integer | Minimum DOM node count for non-special hosts; default `1`. YouTube/Twitch/Steam use built-in empty-shell floors. |
| `TRUST_BROWSER_GATE_OUT` | file path | Saves the final serialized HTML snapshot. |
| `TRUST_BROWSER_GATE_PNG` | PNG file path | Renders the final release paint list with Vello CPU for visual inspection. |
| `TRUST_DIAG_VP` | `WIDTHxHEIGHT` | Gate viewport in terminal cells. Default: `200x50`. |

### `img_box_diag`

```sh
TRUST_NET_DIAG=https://example.test/ \
  TRUST_DIAG_VP=200x50 \
  cargo test --release img_box_diag -- --ignored --nocapture
```

Drains the page, decodes real image resources, and reports rendered image boxes,
CSS sizes, classes, and source tails. It accepts `TRUST_NET_DIAG`,
`TRUST_DIAG_VP`, and `TRUST_NET_DIAG_OUT`.

### `layout_dump`

```sh
TRUST_LAYOUT_FILE=/tmp/post-js.html \
  TRUST_DIAG_VP=120x40 \
  TRUST_LAYOUT_GREP=header \
  cargo test --release layout_dump -- --ignored --nocapture
```

This is the offline layout/paint diagnostic. It requires a post-JavaScript HTML
file and prints rows, regions, carousels, a DOM legend, and optional geometry.

| Input | Value | Effect and default |
|---|---|---|
| `TRUST_LAYOUT_FILE` | HTML file path | Required input document. |
| `TRUST_DIAG_VP` | `WIDTHxHEIGHT` | Terminal-cell viewport. Default: `80x0`. |
| `TRUST_DIAG_CELL` | `WIDTHxHEIGHT` | Terminal font cell size in pixels. Default: `8x16`. Text is laid out in this cell font, and row/column rounding depends on it. |
| `TRUST_DIAG_URL` | absolute URL | Base URL for relative resources and the legend. Default: `https://store.steampowered.com/`. |
| `TRUST_LAYOUT_GREP` | text | Restricts printed row/region output to lines containing this substring. |
| `TRUST_LAYOUT_SPRITE` | SVG/text file path | Primes every external SVG sprite sheet referenced by `<use>` for offline replay. |
| `TRUST_LAYOUT_IMG_CELL` | `WIDTHxHEIGHT` | Seeds every resolved `<img>` and inline `<svg>` with a decoded size expressed in terminal cells. |
| `TRUST_LAYOUT_IMG_ALPHA` | presence flag | Marks seeded images transparent for overlap-compositing replay. |
| `TRUST_LAYOUT_MEASURE` | id/class substring | Prints CSSOM `getBoundingClientRect`-style geometry for matching elements. |
| `TRUST_LAYOUT_NODES` | comma-separated node ids | Prints the DOM legend for each id and its ancestor chain; an optional leading `n` is accepted. |
| `TRUST_FRAG_DIAG` | presence flag | Adds the resolved fragment tree to the diagnostic output. |

### `wpt_diag`

```sh
TRUST_NET_DIAG=https://wpt.live/... \
  cargo test --release wpt_diag -- --ignored --nocapture
```

Fetches a WPT testharness page, injects a completion callback, and reports each
subtest's PASS/FAIL/TIMEOUT/NOTRUN status. It accepts `TRUST_NET_DIAG`,
`TRUST_DIAG_VP` (default `200x50`), and `TRUST_NET_DIAG_OUT`.

### `tools/wpt_run.py`: local web-platform-tests runner

```sh
cargo build --release --bin trust-headless
TRUST_WPT_ROOT=/path/to/web-platform-tests \
  python3 tools/wpt_run.py --jobs 8 --cpus 0-4,10-14 dom/nodes url encoding/api-basics.any.js
```

Serves a local, read-only WPT checkout with WPT's own server (`tools/serve`:
`.any.js`/`.window.js`/`.worker.js` wrappers, `.sub.` substitutions and Python
handlers), loads each testharness.js test in its own `trust-headless` process
and collects the results through a replacement `/resources/testharnessreport.js`.
That reporter posts the completion to a same-origin handler, which writes it to
the output directory; the browser is stopped as soon as its report arrives. All
state (server configuration, handler, results, logs, Python bytecode) lives in
the output directory; nothing is written to the WPT tree. Test-only; it uses no
`TRUST_*` variables.

| Input | Meaning | Default |
|---|---|---:|
| `PATH...` | WPT-relative directories, files or test URLs (variants such as `x.any.html?include=file` select one test) | — |
| `--wpt DIR` / `TRUST_WPT_ROOT` | WPT checkout | — |
| `--meta DIR` | Firefox wptrunner expectations, evaluated for Linux desktop opt; adds "fail where Firefox passes" counts | `WPT/../meta` when present |
| `--binary PATH` | Browser under test | `$CARGO_TARGET_DIR/release/trust-headless` |
| `--viewport WIDTHxHEIGHT` | CSS pixel dimensions for each page. Some WPT geometry checks assume `800x600`. The runner records the override in `run.json`. | Browser default |
| `--output DIR` | Results directory | `$CARGO_TARGET_DIR/wpt-results` |
| `--jobs N` / `--cpus LIST` | Concurrent browsers; optional `taskset` CPU list | `4` / none |
| `--globals LIST` | Test globals: `window,worker,sharedworker,serviceworker,shadowrealm` | `window,worker,sharedworker` |
| `--exclude GLOB` | Skip source paths (repeatable) | none |
| `--skip-testdriver`, `--skip-firefox-disabled` | Skip tests needing WebDriver actions, or disabled in Firefox's metadata | off |
| `--timeout-multiplier F`, `--grace S` | testharness `timeout_multiplier` (10 s normal, 60 s long); seconds before an unreported browser is killed | `1`, `8` |
| `--depth N` | Directory depth of the summary matrix; `0` groups by the requested paths | `2` |
| `--baseline FILE` | An earlier `results.jsonl`; adds a per-directory before/after table | none |
| `--list` | Print the selected test URLs only | off |
| `--serve` | Only start the configured server, for loading tests by hand | off |
| `--summarize FILE` | Rewrite `summary.md`/`summary.json` for an existing `results.jsonl` | off |

Outputs: `results.jsonl` (per test: harness status, subtests with status and
message, Firefox expectation, flags, duration, the first `[js-errors]` lines of
a browser that never reported), `summary.md` and `summary.json` (per-directory
matrix of tests, subtests passed, harness OK/ERROR/TIMEOUT, tests without a
result, plus the most frequent failure messages and "X is not defined" / "is not
a function" / missing-property signals), `run.json`, `server.log`, and
`logs/` for tests that did not fully pass.

Limits: the server answers as `localhost`. `www.localhost` and other WPT
subdomains reach it through the system resolver's `*.localhost` mapping
(nss-myhostname), and `localhost.localdomain` stands in for WPT's alternate
site; on a system without that mapping, multi-origin tests fail. TRust has no
host-resolution override and trusts only WebPKI roots, so WPT's HTTPS
certificate is rejected: `.https.` tests are loaded over HTTP, where
`http://localhost` is still a secure context, but HTTPS origins and
cross-origin HTTPS subresources fail. Testdriver (WebDriver) actions do not
run, so such tests time out; they are flagged `testdriver`. Reftests and
crashtests are not run. Only testharness.js tests are supported.

### Content filtering

The browser checks page requests and redirect destinations against the local
EasyList and EasyPrivacy snapshots and built-in rules. A blocked request fails
before service worker interception, cache lookup, preflight or transfer.
Explicit popup rules apply when a page asks for a new window. Rejecting
its URL before creation preserves the gesture for another action. TRust
also checks the first address assigned to a new blank window and each
redirect in its opening request. If a later check blocks that request,
TRust asks the frontend to dismiss the empty window. The original gesture
has already been used. User commands to open links in new tabs, direct
address entry and later navigation in a loaded window remain available.

A user stylesheet hides matching ad containers on HTTP and HTTPS pages
without changing the document. It supports class, ID and attribute
conditions, child and descendant relationships, sibling combinators and
a subset of structural selectors including `:not()` and `:has()`.
An attribute condition uses the literal HTML value, so a relative link
and its absolute destination can match different filters. Site exceptions
apply. Unsupported selectors are skipped in full. TRust never executes
subscription scripts or procedural actions.

The browser shares the compiled rules for pages with the same common
selector and exception sets. Changes to a container or a child are
tracked by the ordinary CSS selector engine. A page that reuses a
sponsored placement for an article can make that article visible again.

The build compiles the subscriptions in `assets/privacy`. The browser
does not contact a list provider. See [the subscription notice](assets/privacy/NOTICE.txt)
for the source revision, licenses and checksums.

For a controlled comparison, set `TRUST_CONTENT_BLOCKING=off` on one new
process. This disables request and display filtering for the entire process.
Use `--new-instance` on the desktop so an existing process with different
settings does not open the window. Normal browser origin and cookie checks
still apply.

Use `status` to see whether filtering, Global Privacy Control and cookies
are enabled, along with the referrer limit. `set referrer strict` limits a
cross-origin `Referer` to the source origin and drops it on a trust downgrade.
`set referrer same-origin` suppresses it across origins. `set referrer off`
suppresses it everywhere. `set referrer standard` follows the page policy and
the browser default. The command applies to new requests in all tabs of
that process. To start a new process with a limit, set `TRUST_REFERRER_LIMIT`
to any of those four values. Unset or unrecognized values select `standard`.
A limit can only reduce the referrer. It leaves the separate `Origin`
header, fetch metadata and CORS checks in effect. A server that requires
a referrer may decline the request.

The local replay serves an ad decision behind a redirect, a banner and
the same silent one-second AV1 test pattern for both videos. It checks
requests seen by the server, live reuse of the ad slot, and playback through
the program’s end. It then attempts a tracking beacon, a normal save and
two popups with one window available. The two modes alternate in isolated
headless processes.

```sh
python3 tools/check_content_filter.py --pairs 3
python3 tools/check_content_filter.py --scripts --pairs 9
python3 tools/check_content_filter.py --links --pairs 9
python3 tools/check_content_filter.py --windows
python3 tools/check_content_filter.py --encoded
```

The printed time runs from the click to the program’s `playing` event.
Skipping one second of simulated advertising is part of the difference.
Interpret the number as a playback check on this fixture.

The second command times a chain of 16 external 16 KiB ad tags and one
page script. It requires the normal script to execute once in both modes
and checks each URL against the server log. The server uses persistent
HTTP/1.1 connections with TCP_NODELAY and adds no delays. The timer starts
in the page before the first external tag and ends after the page script.

The third command checks six sponsored placements. They include an
affiliate image, a sponsored link, a slot identified by a data attribute,
a banner child, a card with an exception for posts and a card following
an ad heading. It checks that the adjacent text, a nested image, a
caption and an ordinary link stay visible. A click reuses the slots for
regular content. No link is followed. The timer measures computed
display reads for 3,000 unrelated links, including the cost of JavaScript.

The fourth command checks six paths to a sponsored destination. They
include an initially blank window, both opener modes, chained redirects
and a form POST that redirects to a GET. A second direct popup has an
encoded first parameter explicitly requesting a popunder. The address
entered by the user, a request with that parameter set to `no` and an
ordinary article redirect must all succeed. Once the first
navigation commits, later requests in the window use the usual policy.

The encoded URL check exercises four ad decisions and a script whose
paths or parameter names contain percent escapes. The server must still
receive the ordinary script and all five control requests byte for byte.
For filtering, TRust recognizes a second spelling of unreserved ASCII
characters in paths and parameter names. Reserved delimiters and query
values stay intact. The matcher leaves a quoted percent sign encoded.

### HTML functionality audit

Run the ten local fixtures in an isolated profile after a release build.
The second command also replays all 37 original parser aborts. Use a WPT
checkout at `a4621c409d75116bd06b82a382a1acb104ffe881` for a comparable run.

```sh
python3 tools/check_html5_audit.py
python3 tools/check_html5_audit.py --wpt /path/to/wpt
```

Each run writes separate logs under `target/html5-audit-checks`. Use
`--output DIR` to choose another parent or `--binary FILE` for a specific
release headless executable. The check exits unsuccessfully on a missing
fixture outcome, missing parser URL, process error or failed assertion.
The original parser URLs and assertion counts come from
`docs/html5-audit/results.csv`. The check starts only loopback servers.
No desktop instance or saved profile is needed.

### Captured-document diagnostics

These ignored `--lib` tests read saved files and use no network.

| Test | Inputs | Output |
|---|---|---|
| `captured_classic_script_error_diagnostic` | `TRUST_CAPTURE_SCRIPT_DOCUMENT`: saved HTML | Runs each inline classic script in a fresh engine (external scripts are skipped) and prints its completion, error and stack. |
| `captured_page_computed_style_diagnostic` | `TRUST_CAPTURE_DIR` containing `reference-dom.html` and `reference-raw-css.json` | Prints boxes and computed styles for selected nodes. Hard-coded to an openai.com capture. |
| `captured_vega_svg_resource_diagnostic` | `TRUST_CAPTURE_DOM` (HTML) and `TRUST_CAPTURE_DIR` (output) | Writes each Vega chart's SVG resource and decoded PNG. Hard-coded to an openai.com capture. |

```sh
TRUST_CAPTURE_SCRIPT_DOCUMENT=/tmp/page.html \
  cargo test --release --lib captured_classic_script_error_diagnostic -- --ignored --nocapture
```

## Desktop and layout benchmarks

| Input | Value | Effect and default |
|---|---|---|
| `TRUST_DESKTOP_TRACE` | presence flag | Prints desktop frame-stage timings, including the live presentation path. |
| `TRUST_DESKTOP_BENCH` | presence flag | Enables the ignored `desktop_pipeline_bench`; without it the test exits with a usage message. |
| `TRUST_DESKTOP_BENCH_ITERATIONS` | positive integer | Number of iterations per desktop fixture. Default: `5`; values are clamped to at least `1`. |
| `TRUST_DESKTOP_BENCH_HTML` | local HTML path | Replace the desktop benchmark's HTML fixtures with a captured document. Measures composition, pointer hit testing, raster, and layout separately; no network requests. |
| `TRUST_LAYOUT_PROFILE` | presence flag | Reports layout operation counts and exclusive time per transaction. Includes cache copying/storage, actual box calculations, intrinsic sizing, inline layout, translations and positioning. Clock reads add overhead; use for attribution, then disable for latency measurements. |
| `TRUST_SELECTOR_PROFILE_FILE` | HTML file path | Optional input for the ignored `selector_workload_profile` test. Without it, uses a general 2,000-rule/220-section workload. Compares subject indexing, ancestor rejection, and bounded matching reuse; reports candidates and median times, asserts identical results, and lists costly universal rules. |
| `TRUST_SELECTOR_PROFILE_DEEP` | presence flag | Uses 2,000 rules sharing a required ancestor across 100 levels. Ignored when `TRUST_SELECTOR_PROFILE_FILE` is set. Measures repeated ancestor searches that survive rejection. |
| `TRUST_LAYOUT_BENCH_ITERATIONS` | positive integer | Samples per warm/edit/resize/resource phase of `layout_engine_workload_matrix`. Default: `7`. Cold layout is one sample after process font initialization. |
| `TRUST_LAYOUT_BENCH_BOXES` | integer | Repeated sibling count in the engine matrix. Default: `220`. Nested cases use depths 4, 8 and 12. |
| `TRUST_LAYOUT_BENCH_FILTER` | text | Runs only matrix cases whose name contains this text. Default: all cases. |
| `TRUST_LAYOUT_BENCH_PROFILE` | presence flag | Adds operation accounting to the engine matrix and prints named `ENGINE_OPS` fields. This also adds measurement overhead to its wall times. |
| `TRUST_LAYOUT2_BENCH` | — | Appears in the `p8_layout_bench` source example but is not read by the test. The Cargo test selector is the actual switch. |
| `TRUST_AVIF_BENCH` | AVIF file path | Input for the ignored `avif_decode_bench`: five decodes, printing the best and median time and the process peak-RSS (`VmHWM`) growth. Without it the test returns at once. |
| `TRUST_AVIF_CORPUS` | directory | Input for the ignored `avif_corpus`: decodes every `.avif`/`.avifs` below it (for example the AOM av1-avif `testFiles`) and prints each size, translucency and time, or the error. |
| `TRUST_AVIF_CORPUS_OUT` | directory | With `TRUST_AVIF_CORPUS`, also writes each decoded image as PNG for comparison with a reference decoder. |

Run the fixture benchmarks with:

```sh
TRUST_DESKTOP_BENCH=1 TRUST_DESKTOP_BENCH_ITERATIONS=5 \
  cargo test --release desktop_pipeline_bench -- --ignored --nocapture

cargo test --release p8_layout_bench -- --ignored --nocapture

cargo test --release --lib layout_engine_workload_matrix -- --ignored --nocapture
TRUST_LAYOUT_BENCH_PROFILE=1 TRUST_LAYOUT_BENCH_FILTER=nested-grid \
  cargo test --release --lib layout_engine_workload_matrix -- --ignored --nocapture

cargo test --release --lib selector_workload_profile -- --ignored --nocapture
TRUST_SELECTOR_PROFILE_DEEP=1 \
  cargo test --release --lib selector_workload_profile -- --ignored --nocapture

TRUST_AVIF_BENCH=photo.avif cargo test --release --lib avif_decode_bench -- --ignored --nocapture
TRUST_AVIF_CORPUS=av1-avif/testFiles TRUST_AVIF_CORPUS_OUT=/tmp/avif-png \
  cargo test --release --lib avif_corpus -- --ignored --nocapture
```

`target/release/trust-desktop src/fixtures/desktop_rendering_review.html`
exercises implicit grid growth, occupied auto-fit spans, table sizing, clipped
canvas updates and a finite CSS animation. The page should show
`DESKTOP_REVIEW_OK`, four adjacent lettered cells and a green canvas. With
`TRUST_DESKTOP_TRACE=1`, frames should stop after the animation and canvas
updates finish. The existing `layout_reuse.html` fixture additionally checks
mutation, nested layout, container queries and shadow-slot geometry.

When measuring tab switches, account for decoded-image eviction: navigation
currently clears the window-wide decoded store, so returning to another awake
tab can require decoding its images again. Retaining pixels across that reset
needs resource identities that distinguish request context and freshness; the
current URL-based handles are insufficient for that change.

`cargo test --release --lib transcript_composition_bench -- --ignored --nocapture`
measures scene composition, damage comparison, crop construction and CPU raster
after an editor update in a synthetic long transcript. Set
`TRUST_TRANSCRIPT_BENCH_ITERATIONS` to choose 1–100 repetitions. It retains
offscreen commands and includes a backdrop-filter case that requires full
damage. The repeated shaped lines isolate command-copy costs; these numbers
are not live chatgpt.com typing measurements.

The engine matrix isolates style/box construction, flow, and retained CSSOM
geometry from JavaScript and rasterization. It covers block/inline flow,
flex/grid, tables, floats, positioned descendants, container queries, shadow
slots, images, vertical text and line clamping. Compare both cold and changing
inputs; an unchanged-page result alone does not measure editing performance.
Run timing samples without competing builds. Ordinary tests enforce bounded
work growth and compare cached geometry, graphical paint/hit testing, and
terminal rows with a fresh layout; they do not enforce machine-dependent
wall-time thresholds.

See [Layout performance and reuse](docs/layout-performance.md) for the reuse
contracts, measurements, standards references, and remaining limits.

## JavaScript engine profiling

Two scripts in `tools/` measure TRust JS from the outside, through either the TRust JS
CLI (`../trust-js`, `trust-js FILE.js`) or a TRust binary such as `trust-headless`. They
add no engine input of their own and change no behavior. Both require Linux; the
sampler needs `kernel.perf_event_paranoid` of 2 or lower (it samples only user
space). Run timing work on an otherwise idle machine and keep losses in the record.

### `tools/psample.py`: sampling profiler

```sh
# Frame pointers make call chains usable; keep this build in its own target directory.
(cd ../trust-js && RUSTFLAGS="-C force-frame-pointers=yes" \
  cargo build --release -p trust-js --features embed --bin trust-js --target-dir target/fp)
tools/psample.py /tmp/profile.txt --jitmap -- taskset -c 5 ../trust-js/target/fp/release/trust-js bench.js
tools/psample.py /tmp/page.txt -- taskset -c 5 target/release/trust-headless --settle 3 "file://$PWD/page.html"
```

The sampler starts the command stopped, attaches a `perf_event_open` task-clock
event (default 4,000 Hz, `--freq`), resumes it, and records each sample's user
instruction pointer and frame-pointer call chain (default 24 frames, `--depth`)
until the process exits. It then symbolizes the samples against the mapped
executables' ELF symbol tables (`nm`/`readelf`, demangled with `rustfilt` or
`c++filt`) and writes one report file:

* self and inclusive percentages, the leading callers of the hottest functions,
  and the most frequent five-frame stacks;
* an approximate category rollup (JIT code, JIT helper bridges, calls/frames,
  property access, elements, allocation, reference counting, side tables,
  strings, GC). Categories are name heuristics, useful for direction only.

Without frame pointers only self times are reliable. The command's stdout is
left alone. Mapping snapshots are taken every 0.5 s, so very short runs may
misattribute late JIT code.

`--jitmap` runs the command with `TRUST_JS_JIT_MAP=1` and redirects its stderr to
`<report>.jitmap`. Samples in anonymous executable memory are then charged to
`[jit <first local names>] pc<N> <op>`: the TRust JS JIT function (named by its first
four local slots) and the bytecode operation whose machine code contains the
sample. Code between two operation offsets is charged to the earlier operation, so
fused templates and the shared call-finish stub appear under a neighboring op.
`TRUST_JS_JIT_MAP` is presence-only and ARM64-only: at each native compilation it
prints `[jit-map-range] <base> <len> <names>@<start>+<length>/<ops>ops/<slots>slots`
(the function's byte offset and length in its script, so a hot chunk can be looked up
in the script text, and its bytecode operation and slot counts), one
`[jit-map-pc] <base> <offset> <pc> <op> <names>` line per operation, and
`[jit-map-mark] <base> <offset> <family>` lines to stderr.
Without `--jitmap`, generated code is reported as `[jit]`.

The marks give the template family whose code begins at an offset (`typed-load`,
`typed-store`, `get-elem`, `set-elem`, `load-name`, `call`, `chain`, `helper-call`; `-`
closes a nested family back to its parent). `tools/jit_families.py OUT.txt -- COMMAND`
runs the same sampler and reports the share of each family; the time of a
register-region function (most compiled functions) appears as `other`, charged to the
single operation under which the region begins.

Two environment inputs to the script add instruction-level detail:

| Input | Value | Output |
|---|---|---|
| `PSAMPLE_HOT` | substring of a symbol name | Per-instruction histogram for matching functions, as executable virtual addresses for `objdump -d --start-address=...`. Entries below 0.1% of samples are omitted. |
| `PSAMPLE_JITHOT` | substring of a JIT function's local names (needs `--jitmap`) | Per-offset histogram inside matching generated functions. Entries below 0.05% of samples are omitted. |
| `PSAMPLE_FOCUS` | substring of a symbol name | Callers of the outermost matching frame, and the direct callees and inclusive costs beneath it, as percentages of all samples. |

To read generated code at those offsets, run the same script with
`TRUST_JS_JIT_CODEDUMP=<substring>` (ARM64 only; also printed by `trust-js --help`). It
prints `[jit-codedump] fn(<names>) <N> words` followed by one hex instruction word
per line for every chunk whose first four local names contain the substring. Any
value also prints a `[jit-map] fn(<names>) base=<address> len=<bytes>` line per
chunk. Write the words little-endian to a file and disassemble it with
`objdump -D -b binary -m aarch64 FILE`. Base addresses change from run to run;
take a dump and its map from the same run.

### DOS emulation benchmark (archive.org's `doom_dos`)

archive.org's DOS emulation (Emularity) runs DOSBox compiled by Emscripten 1.37.3 to
asm.js, not WebAssembly: `emularity-engine.ux-b.archive.org/dosbox.json` names
`dosbox-sync.js.gz` (a 5.5 MB plain-JavaScript file despite the name; an asm.js module of
about 6,300 functions over a 128 MiB heap, with an Emterpreter for the code that must
yield) and its `.mem` file. The page draws through `putImageData` on a 2D canvas and plays
audio through an SDL2 `ScriptProcessorNode`; the game zip comes from
`cors.archive.org/cors/doom_dos/doom.zip` through BrowserFS. The whole benchmark therefore
measures TRust JS's JIT on asm.js. Download the engine, `.mem` and zip once (archive.org
throttles repeated downloads), unzip the game into a directory, and run the emulator's own
JavaScript without a browser:

```sh
DOSBOX_JS=dosbox-sync.js.gz DOSBOX_MEM=dosbox-sync.mem.gz GAME_DIR=./doom-c EXIT_ON_GFX=1 \
  taskset -c 17 ../trust-js/target/release/trust-js-cli tools/em_dosbox_harness.js 400   # or: node ...
```

`tools/em_dosbox_harness.js` stubs the DOM, canvas and AudioContext, mounts `GAME_DIR` as `C:`
and prints `graphics ... first seen at t=<s>`: the time until DOOM's first graphics frame
(its title screen). With `FRAME_PNG=out.png` it writes the last frame.

The emulator's default `cycles=max` (archive.org's setting) sizes each emulated millisecond's
work to the host's recent speed, so one slow host tick throttles the guest for seconds and the
guest work before the title differs from run to run: neither that time nor the host's cycles
to the title measures the engine reliably. For engine comparisons set
`DOSBOX_CYCLES='fixed 50000'`, which gives every emulated millisecond the same guest work, and
count the host's user instructions to the title (`perf stat -e instructions:u`; with
`EXIT_ON_GFX` and no `FRAME_PNG` the run ends at the title). On 2026-10-11 that repeated
within 0.5%: TRust JS 1bbc822 358-359 G instructions (79-83 s), TRust JS 9b1a2cf 267 G (50-52 s),
node 24 23 G (4.3 s). The title's frame number varies with DOSBox's real-time frame skipping,
so the harness tests every frame, and frame counts are not comparable. Pin to one core: this host's X925 cores (5-9, 15-19) run the JIT about 1.8 times
faster than its A725 cores, and the host's load varies run to run, so compare engines in
concurrent runs. Measured with `cycles=max` on 2026-10-10 at TRust JS eb0c9e9: node (V8) 10.1 s,
TRust JS JIT 106 s; in the browser the same page needs about 190 s to reach the title screen.

Micro-benchmarks of the asm.js patterns (one iteration of a loop, ns): a typed-array element
access costs 20-40 in TRust JS against 1-2 in V8, a JavaScript call 40-56 against 1.4, a closure
variable store 16 against 1.3, and `Math.imul` through an identifier 80 against 1.4 (32 with
inline Math intrinsics). Per-function profiles show 75-95% of the time in generated code with
no dominant template: see `tools/jit_families.py`.

### `tools/js_ab.py`: interleaved A/B timing

```sh
tools/js_ab.py --base ../trust-js/target/base/release/trust-js \
  --cand ../trust-js/target/release/trust-js -n 5 --node bench.js other.js
```

Runs every script once per engine per round (default 3, `-n`), alternating the
engine order between rounds and pinning with `taskset -c 5` (`--cpu`). Every
stdout line of the form `name: <number> ...` is a measurement; the report gives
the per-engine median and the candidate/baseline ratio (below 1 is faster for
times, above 1 is better for scores). `--node` adds a Node.js reference column.
Build the baseline and candidate with the same Cargo profile. Benchmarks should
print through `typeof print === "function" ? print : console.log`.

The TRust JS CLI installs TRust JS's own size-class allocator, while TRust installs
mimalloc (the default `mimalloc` feature). For allocation-heavy comparisons,
measure the browser build as well: the CLI can overstate allocation costs.

### TRust JS allocation measurements

From `../trust-js`, two ignored TRust JS tests print object-allocation costs and type
sizes without JavaScript dispatch:

```sh
taskset -c 5 cargo test --release -p trust-js --lib object_alloc_bench -- --ignored --nocapture
cargo test --release -p trust-js --lib object_layout_sizes -- --ignored --nocapture
```

`object_alloc_bench` reports nanoseconds per operation for object creation and
destruction, templated creation, retained allocation and release, a raw `Rc`
baseline, weak-pointer creation, a native stack probe, collector-registry churn,
heap-handle cloning, `Props` creation, and active-heap lookup. Its filter also
matches the second test, which lives in the same module. `object_layout_sizes`
prints the sizes of `Object`, `Props`, `Callable`, `Exotic`, `Property`, and
`RefCell<Object>`. Neither affects ordinary test runs.

## Terminal-capture diagnostics

`replay_ten_real_terminal_frames` replays a `script(1)` capture through the
same VT parser used by the app:

```sh
TRUST_TTY_CAPTURE=/tmp/session.out \
  TRUST_TTY_TIMING=/tmp/session.time \
  TRUST_TTY_SIZE=130x20 \
  cargo test --release replay_ten_real_terminal_frames -- --ignored --nocapture
```

| Input | Value | Effect and default |
|---|---|---|
| `TRUST_TTY_CAPTURE` | `script(1)` capture path | Required terminal byte stream. |
| `TRUST_TTY_TIMING` | `script(1)` timing-log path | Required timing data; only `O` output records are replayed. |
| `TRUST_TTY_SIZE` | `COLUMNSxROWS` | Parser viewport. Default: `130x20`. |

The ordinary `terminal_input_raster_preview` test accepts
`TRUST_TERMINAL_INPUT_SNAPSHOT=PREFIX` to save `PREFIX-<scale>.png` renders of the
input field, and `TRUST_TERMINAL_INPUT_HYBRID=1` to also compare them with a
headless Hybrid GPU render (saved as `PREFIX-hybrid-<scale>.png`).

## TLS and client-identity inputs

These are operational inputs rather than performance diagnostics, but they are
included here because they are part of TRust's `TRUST_*` environment surface.

| Input | Value | Effect and default |
|---|---|---|
| `TRUST_KNOWN_HOSTS` | file path | Overrides the default `~/.config/trust/known_hosts` file used for Telnet TLS trust-on-first-use pins. |
| `TRUST_GEMINI_KNOWN_HOSTS` | file path | Overrides the default `~/.config/trust/gemini_known_hosts` file of Gemini trust-on-first-use pins (fingerprint and expiry per host:port). |
| `TRUST_IDENTITIES` | directory path | Overrides the default `~/.config/trust/identities` directory of Gemini client identity PEM files and their `.scopes` files. |
| `TRUST_DICT_CREDENTIALS` | file path | Overrides the default `$XDG_CONFIG_HOME/trust/dict-credentials.json` file of DICT AUTH credentials. |

## Inputs that are not active controls

`TRUST_LAYOUT2_BENCH` is shown in the `p8_layout_bench` doc comment for
discoverability, but the test does not inspect it. Selecting the ignored test
by name is sufficient.

## Adding a diagnostic

When adding an input:

1. Give presence-only flags and value inputs distinct names and define their
   accepted syntax/default in the source comment.
2. State whether the input is shared, engine-only, terminal-only,
   desktop-only, or test-only.
3. Include one copy-paste command for the test or executable path.
4. Specify output destination and whether the input is read once or per use.
5. Update this document and run `git diff --check`.
# Architecture reassessment probes

The optional `architecture-diagnostics` Cargo feature records cumulative DOM
tag-lookup callers, computed-style cache hits and copied bytes, style invalidation
fanout, and TRust JS allocation/call-cache observations. It is off in ordinary builds.
DOM reports are sampled at existing page diagnostic drains (at most once per two
seconds); no reporting timer or background work is added. Allocation reports occur
at completed collections. Counters and bounded site tables retain no DOM/JS owners.
These builds are for causal diagnosis, never controlled acceptance timing.

Existing artifacts stay under the architecture evidence directories; use new output
names and retain failed attempts as well as completed runs.

### Representation and browser-work comparisons

The following controls are enabled by default in ordinary builds. Each reads its
environment variable once on first use; exactly `0` selects the comparison path.
They produce no diagnostic output by themselves. TRust JS controls affect every
frontend using the engine; TRust controls affect the shared browser actor or DOM.
Use a fresh process for each setting and retain complete results, including losses.

| Control | Comparison selected by `0` |
| --- | --- |
| `TRUST_JS_DENSE_ELEMENTS` | Disable extended contiguous array descriptors; earlier tiny-array storage remains available. |
| `TRUST_JS_ITERATOR_RESULTS` | Allocate iterator result objects in closed native consumers. Public `next()` results remain distinct in either mode. |
| `TRUST_JS_ACTIVATION_PLANS` | Reconstruct compiled activation bindings for each invocation. |
| `TRUST_JS_INDEXED_ACTIVATIONS` | Use linear planned-binding lookup for wide compiled environments. |
| `TRUST_JS_LAYOUT_NAME_IC` | Disable fixed-layout name-cache proofs. |
| `TRUST_JS_COLD_ENV_LAYOUTS` | Disable shared cold-environment name layouts. |
| `TRUST_JS_SHARED_NATIVE_OPERATIONS` | Retain the older ARM64 region operation vocabulary. |
| `TRUST_NATIVE_WRAPPERS` | Use the earlier JavaScript wrapper-identity management path. |
| `TRUST_NATIVE_DOM_TRAVERSAL` | Use the earlier traversal path instead of single-edge native queries. |
| `TRUST_NATIVE_LIVE_COLLECTIONS` | Use the earlier child-collection representation. |
| `TRUST_DEFER_STYLE_INVALIDATION` | Walk invalidated style dependencies eagerly. |
| `TRUST_STYLE_SHARING` | Disable shared cascade and common computed-property tables. |
| `TRUST_VARIABLE_STYLE_CONTEXTS` | Exclude variable-dependent inputs from shared computation. |
| `TRUST_PERSISTENT_STYLE_CONTEXTS` | Keep transient row ownership instead of bounded retention across invalidation. |
| `TRUST_STYLE_RECORDS` | Recompute typed style records from canonical computed values. |

For example, from the TRust root:

```sh
TRUST_PERSISTENT_STYLE_CONTEXTS=0 target/release/trust ./src/fixtures/number_input.html
```

Leave these variables unset to exercise the ordinary default. Each control changes
the implementation path while preserving the same required web semantics; turning
one off does not recreate an entire historical engine or browser revision.
