#!/usr/bin/env python3
"""Exercise built-in filtering and actual playback with a release headless browser.

A loopback page uses TRust's silent one-second AV1 test pattern for both
the sponsor and the program, then tries beacons and a pair of popups.
No live ad service or user profile is involved.
Each pair alternates which run has filtering enabled.
Use --encoded to check encoded ad URLs and intact signed query strings.
Use --scripts to measure a chain of parser-blocking scripts.
Use --links to check link and image rules alongside ordinary article links.
Use --windows to check new-window destinations across redirects and assignments.
"""

import argparse
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import re
from statistics import median
import subprocess
import tempfile
import threading
from urllib.parse import urlsplit


ROOT = Path(__file__).resolve().parents[1]
MOVIE = (ROOT / "src/fixtures/media/av1.mp4").read_bytes()
PAGE = b"""<!doctype html>
<meta charset="utf-8">
<title>Local content filtering check</title>
<style>
  body { margin: 16px; font: 18px sans-serif }
  button { width: 160px; height: 48px }
  .ad-slot { display: block !important }
  video { display: block; width: 192px; height: 128px }
</style>
<button id=play>Play video</button>
<div id=slot class=ad-slot>Sponsored slot</div>
<video id=screen muted playsinline preload=none></video>
<output id=report>Waiting for playback</output>
<script>
const slot=document.querySelector('#slot'), screenVideo=document.querySelector('#screen');
const result=document.querySelector('#report');
let start, firstFrame, initial, reused, decision;
document.querySelector('#play').onclick=()=>{
  start=performance.now();
  initial=getComputedStyle(slot).display;
  slot.className="program";
  reused=getComputedStyle(slot).display;
  const img=new Image();
  img.src="/ads/advert.jpg";
  const xhr=new XMLHttpRequest();
  xhr.open("GET", "/next");
  xhr.onloadend=()=>{
    decision=xhr.status;
    if (xhr.status===200 && xhr.responseXML?.querySelector("MediaFile")) {
      play("/sponsor.mp4");
    } else play("/program.mp4");
  };
  xhr.send();
};
function play(url) {
  screenVideo.src=url;
  screenVideo.play().catch(e=>result.textContent="play failed "+e.name);
}
screenVideo.onplaying=()=>{
  if(screenVideo.currentSrc.endsWith("/program.mp4") && firstFrame===undefined)
    firstFrame=Math.round(performance.now()-start);
};
screenVideo.onended=()=>{
  if(screenVideo.currentSrc.endsWith("/sponsor.mp4")) play("/program.mp4");
  else {
    // sendBeacon reports queuing. The server checks actual delivery.
    const queued=navigator.sendBeacon("/api/ad-track") && navigator.sendBeacon("/saved");
    // With one window allowed, rejecting the first should leave room for the second.
    const ad=open("/offer?item=2&popunder=yes","offer","popup");
    const reader=open("/reader","reader");
    result.textContent="playback "+decision+" "+initial+" "+reused+" "+firstFrame+
        " ms "+[queued, !!ad, !!reader].join();
  }
};
</script>"""
TAG = b"""<VAST version="3.0"><Ad><InLine><Creatives><Creative><Linear>
<MediaFiles><MediaFile type="video/mp4">/sponsor.mp4</MediaFile></MediaFiles>
</Linear></Creative></Creatives></InLine></Ad></VAST>"""


# Keep the parser workload deterministic. Every external ad tag is a
# distinct 16 KiB script. The page's own script must always execute.
SCRIPT_COUNT = 16
SCRIPT_TAG = b"ads++;/*" + b"-" * (16 * 1024 - 10) + b"*/"
SCRIPT_PAGE = (b"""<!doctype html><meta charset="utf-8">
<title>Local script check</title><output id=ready>Loading</output>
<script>const start=performance.now();let ads=0,site=0;</script>
""" + b"\n".join(b'<script src="/ads/serve?placement=%d"></script>' % i
                for i in range(SCRIPT_COUNT)) + b"""
<script src="/feature.js"></script>
<script>
const ms = Math.round((performance.now() - start) * 10);
document.getElementById("ready").textContent="Ready "+ads+" / "+site+" in "+ms;
</script>""")


# No link is followed. Evaluate the subscription's literal attribute
# selectors and the direct-child combinator separately, then change the
# destination. A URL inside a different link's query cannot hide the link.
LINK_PAGE = b"""<!doctype html><meta charset="utf-8">
<title>Local article links</title>
<style>body {margin:16px} button {width:160px;height:48px} a {display:block!important}</style>
<button id="reuse">Reuse slots</button>
<div id="slot" data-block-type="ad">Sponsored slot</div>
<a id="offer" href="https://aads.com/campaigns/creative">Sponsored article</a>
<a id="story" href="https://track.fiverr.com/visit/click">Article
  <img src="/pixel.svg"><span><img id="nested" src="/pixel.svg"></span></a>
<a id="regular" href="/read?next=https://aads.com/campaigns/creative">Ordinary link</a>
<div id="wrapper" class="banner-img">
  <span class="pbl" id="direct">Sponsored placement</span>
  <strong><span class="pbl" id="indirect">Editorial caption</span></strong>
</div>
<div id="row" class="category-ad">Sponsored card</div>
<div class="ob_dual_right"><span id="heading" class="ob_ads_header"></span>
  <span id="later" class="odb_div">Promoted card</span></div>
<output id="state"></output>
<main hidden></main>
<script>
const get = id => document.getElementById(id);
const nodes = [get("slot"),get("offer"),document.querySelector("img"),
               get("story"),get("nested"),get("regular"),get("direct"),
               get("indirect"),get("row"),get("later")];
const bits = () => nodes.map(n => getComputedStyle(n).display === "none" ? 0 : 1).join("");
const main = document.querySelector("main"), rows = [];
for(let i = 0; i < 3000; ++i)
    rows.push('<a href="https://news.example.test/articles/' + i + '">News</a>');
main.innerHTML = rows.join("");
get("reuse").onclick = () => {
    const initial = bits();
    get("slot").dataset.blockType = "article";
    get("offer").href = "/news";
    get("story").href = "/culture";
    get("wrapper").className = "ordinary";
    get("row").classList.add("post");
    get("heading").remove();
    const links = main.querySelectorAll("a");
    let visible = 0;
    const start = performance.now();
    for(const link of links) if(getComputedStyle(link).display === "block") ++visible;
    const elapsed = Math.round((performance.now() - start) * 10);
    get("state").textContent = "Links " + initial + " " + bits() + " " + visible + " in " + elapsed;
};
</script>"""


# A direct visit and a popup can have the same URL. Only the latter uses
# the new-window rules. Check both opener modes and a POST followed by GET.
WINDOW_ADDRESS = "/offer?id=address&popunder=yes"
WINDOW_PAGE = b"""<!doctype html><meta charset="utf-8">
<title>Local window check</title>
<style>body{margin:16px}button{width:160px;height:48px}</style>
<button>Open windows</button><output></output>
<form method="post" action="/post" target="_blank"><input name="story" value="1"></form>
<script>
document.querySelector("button").onclick=()=>{
    const direct=open("/offer?id=direct&popunder=yes", "direct");
    const redirect=open("/departure", "redirect");
    open("/trip", "_blank", "noopener");
    const blank=open("", "newborn");
    if (blank) blank.location.href="/offer?id=assigned&popunder=yes";
    const reader=open("/read", "reader");
    const first=open("/offer?p%6Fpunder=yes&id=first", "first");
    const normal=open("/ordinary?popunder=no", "ordinary");
    document.querySelector("form").submit();
    document.querySelector("output").textContent =
        "Windows " + [!!direct, !!redirect, !!blank, !!reader, !!first, !!normal].join();
    setTimeout(() => {
        document.querySelector("output").textContent +=
            " Closed " + [redirect.closed, blank.closed, reader.closed].join();
    }, 1600);
};
</script>"""


class Page(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        with self.server.lock:
            self.server.seen[urlsplit(self.path).path] += 1
        self.send_response(204)
        self.end_headers()

    def do_GET(self):
        route = urlsplit(self.path).path
        with self.server.lock:
            self.server.seen[route] += 1
        if route == "/next":
            self.send_response(302)
            self.send_header("Location", "/do2/fresh-zone/vast")
            self.end_headers()
            return
        if route == "/":
            data, mime = PAGE, "text/html"
        elif route == "/do2/fresh-zone/vast":
            data, mime = TAG, "application/xml"
        elif route in ("/sponsor.mp4", "/program.mp4"):
            data, mime = MOVIE, "video/mp4"
        elif route == "/ads/advert.jpg":
            data, mime = b"", "image/jpeg"
        elif route in ("/offer", "/reader"):
            data, mime = b"<!doctype html><p>Opened</p>", "text/html"
        else:
            self.send_error(404)
            return
        self.respond(data, mime)

    def respond(self, data, mime):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Security-Policy", "default-src 'self' 'unsafe-inline'")
        self.end_headers()
        self.wfile.write(data)


# Exercise escaped unreserved characters without turning quoted delimiters,
# nested URLs or fragment text into new request components.
ENCODED_TAGS = (
    "/do2/rotated/v%61st",
    "/api/%64o2/slot/vmap",
    "/available/vast.php?z%6Fneid=9",
    "/preroll/vmap%2Exml",
)
ENCODED_CONTROLS = (
    "/guide%2Fdo2%2Ftopic%2Fvast",
    "/do2/sample/v%2561st",
    "/features/vast.php?next=zone%3Dtest",
    "/catalog?asset=%2Fdo2%2Fslot%2Fvast",
    "/v%69deo/select.php?signature=A%42%2f%3d%26z%3D1",
)
ENCODED_SCRIPT = "/a%64s/serve?placement=1"
ENCODED_FEATURE = "/features/%61rticle.js"


class Encoded(Page):
    def do_GET(self):
        with self.server.lock:
            self.server.seen[self.path] += 1
        if self.path == "/":
            scripts = (ENCODED_SCRIPT, ENCODED_FEATURE)
            checks = list(ENCODED_TAGS + ENCODED_CONTROLS)
            page = """<!doctype html><meta charset="utf-8"><title>Escaped URLs</title>
                <body><output>Checking</output><script>let tags=0, articles=0;</script>"""
            page += "".join(f'<script src="{src}"></script>' for src in scripts)
            page += f"""<script>
              Promise.all({checks!r}.map(url=>fetch(url).then(r=>r.ok?1:2,()=>0)))
                .then(values=>document.querySelector("output").textContent =
                    "Checks "+values.join("")+" scripts "+tags+","+articles);
            </script>"""
            self.respond(page.encode(), "text/html")
        elif self.path in ENCODED_TAGS + ENCODED_CONTROLS:
            self.respond(b"response", "text/plain")
        elif self.path == ENCODED_SCRIPT:
            self.respond(b"tags++;", "application/javascript")
        elif self.path == ENCODED_FEATURE:
            self.respond(b"articles++;", "application/javascript")
        else:
            self.send_error(404)


class Windows(Page):
    redirects = {
        "/departure": "/via",
        "/via": "/offer?id=redirect&popunder=yes",
        "/trip": "/offer?id=noopener&popunder=yes",
        "/read": "/article",
        "/post": "/offer?id=post&popunder=yes",
    }

    def do_GET(self):
        with self.server.lock:
            self.server.seen[(self.command, self.path)] += 1
        if self.path in self.redirects:
            self.send_response(303 if self.command == "POST" else 302)
            self.send_header("Location", self.redirects[self.path])
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
        else:
            self.respond(WINDOW_PAGE if self.path == WINDOW_ADDRESS else b"<!doctype html>", "text/html")

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.do_GET()


class Scripts(Page):
    # Reuse one connection. Sending the headers and body separately
    # with Nagle enabled can add a delayed ACK to every response.
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True

    def do_GET(self):
        with self.server.lock:
            self.server.seen[self.path] += 1
        if self.path == "/":
            self.respond(SCRIPT_PAGE, "text/html")
        elif self.path == "/feature.js":
            self.respond(b"site++;", "application/javascript")
        elif self.path.startswith("/ads/serve?placement="):
            self.respond(SCRIPT_TAG, "application/javascript")
        else:
            self.send_error(404)


class Links(Page):
    def do_GET(self):
        with self.server.lock:
            self.server.seen[self.path] += 1
        if self.path == "/":
            self.respond(LINK_PAGE, "text/html")
        elif self.path == "/pixel.svg":
            self.respond(b'<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8">'
                         b'<rect width="8" height="8" fill="green"/></svg>', "image/svg+xml")
        else:
            self.send_error(404)


def visit(binary, enabled, handler):
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server, tempfile.TemporaryDirectory() as tmp:
        server.seen = Counter()
        server.lock = threading.Lock()
        env = {k: v for k, v in os.environ.items() if not k.startswith("TRUST_")}
        for key in ("WAYLAND_DISPLAY", "DISPLAY", "LABWC_PID", "WAYLAND_SOCKET"):
            env.pop(key, None)
        for suffix in ("CONFIG_HOME", "CACHE_HOME", "DATA_HOME", "RUNTIME_DIR"):
            env["XDG_" + suffix] = tmp
        if not enabled:
            env["TRUST_CONTENT_BLOCKING"] = "off"
        args = [str(binary), "--focused", "--js-diagnostics", "--timeout", "20", "--settle", "0.45"]
        host = "127.0.0.1"
        if handler in (Page, Links, Windows):
            env["TRUST_PAINT_VERIFY"] = "1"
            # EasyList exempts bare localhost and 127.0.0.1 from generic
            # hiding. A named loopback site exercises the ordinary policy.
            host = "player-check.localhost"
            args.extend(["--click", "75,40", "--click-settle", "0.4" if handler is Links else "3"])
            if handler is Page:
                args.extend(["--allow-autoplay", "--popup-limit", "1"])
            elif handler is Windows:
                args.extend(["--popup-limit", "8"])
        path = WINDOW_ADDRESS if handler is Windows else "/"
        args.append(f"http://{host}:{server.server_port}{path}")
        thread = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        try:
            proc = subprocess.run(args, env=env, capture_output=True, text=True, timeout=35)
        finally:
            server.shutdown()
            thread.join()
        with server.lock:
            seen = server.seen.copy()
        if proc.returncode or "panicked=true" in proc.stderr or "INCOMPLETE" in proc.stderr:
            raise SystemExit(f"Browser failed with filtering={enabled}\n{proc.stdout}\n{proc.stderr}")
        return proc, seen


def run(binary, enabled):
    proc, seen = visit(binary, enabled, Page)
    expected = "0 none block" if enabled else "200 block block"
    popups = "false,true" if enabled else "true,false"
    match = re.search(r"playback " + expected + r" (\d+) ms true," + popups, proc.stdout)
    ads = ("/do2/fresh-zone/vast", "/sponsor.mp4", "/ads/advert.jpg",
           "/api/ad-track", "/offer")
    if (not match
            or not seen["/program.mp4"] or not seen["/next"]
            or not seen["/saved"] or bool(seen["/reader"]) != enabled
            or any(bool(seen[path]) == enabled for path in ads)):
        raise SystemExit(f"Check failed with filtering={enabled}, requests={dict(seen)}\n"
                         f"{proc.stdout}\n{proc.stderr}")
    elapsed = int(match[1])
    mode = "default" if enabled else "off"
    print(f"{mode:>7}  {elapsed:5d} ms to program playback  {dict(seen)}", flush=True)
    return elapsed


def run_scripts(binary, enabled):
    proc, seen = visit(binary, enabled, Scripts)
    expected = 0 if enabled else SCRIPT_COUNT
    match = re.search(rf"Ready {expected} / 1 in (\d+)", proc.stdout)
    requests = Counter(["/", "/feature.js"] +
                       [f"/ads/serve?placement={i}" for i in range(expected)])
    if not match or requests != seen:
        raise SystemExit(f"Check failed with filtering={enabled}, requests={dict(seen)}\n"
                         f"{proc.stdout}\n{proc.stderr}")
    elapsed = int(match[1]) / 10
    mode = "default" if enabled else "off"
    print(f"{mode:>7}  {elapsed:6.1f} ms for scripts  {seen.total()} requests  "
          f"{expected * len(SCRIPT_TAG)} ad bytes", flush=True)
    return elapsed


def run_links(binary, enabled):
    proc, seen = visit(binary, enabled, Links)
    before = "0001110100" if enabled else "1111111111"
    match = re.search(rf"Links {before} 1111111111 3000 in (\d+)", proc.stdout)
    if not match or seen != Counter(["/", "/pixel.svg"]):
        raise SystemExit(f"Link check failed with filtering={enabled}, requests={dict(seen)}\n"
                         f"{proc.stdout}\n{proc.stderr}")
    elapsed = int(match[1]) / 10
    mode = "default" if enabled else "off"
    print(f"{mode:>7}  {elapsed:6.1f} ms for 3,000 visible article links, "
          f"visibility {before} changed to 1111111111", flush=True)
    return elapsed


def run_encoded(binary, enabled):
    proc, seen = visit(binary, enabled, Encoded)
    expected = Counter(("/", ENCODED_FEATURE, *ENCODED_CONTROLS))
    if not enabled:
        expected.update((ENCODED_SCRIPT, *ENCODED_TAGS))
    bit = "0" if enabled else "1"
    passed = bit * len(ENCODED_TAGS) + "1" * len(ENCODED_CONTROLS)
    if f"Checks {passed} scripts {bit},1" not in proc.stdout or seen != expected:
        raise SystemExit(f"URL check failed with filtering={enabled}, requests={dict(seen)}\n"
                         f"{proc.stdout}\n{proc.stderr}")
    mode = "default" if enabled else "off"
    print(f"{mode:>7}  {0 if enabled else len(ENCODED_TAGS) + 1} ad destinations reached, "
          "all ordinary URLs received unchanged", flush=True)


def run_windows(binary, enabled):
    proc, seen = visit(binary, enabled, Windows)
    expected = Counter(("GET", path) for path in
                       (WINDOW_ADDRESS, "/departure", "/via", "/trip", "/read", "/article",
                        "/ordinary?popunder=no"))
    expected["POST", "/post"] += 1
    offers = [f"/offer?id={key}&popunder=yes"
              for key in ("direct", "redirect", "noopener", "assigned", "post")]
    offers.append("/offer?p%6Fpunder=yes&id=first")
    if not enabled:
        expected.update(("GET", path) for path in offers)
    direct = "false" if enabled else "true"
    closed = "true,true,false" if enabled else "false,false,false"
    result = f"Windows {direct},true,true,true,{direct},true Closed {closed}"
    if result not in proc.stdout or seen != expected:
        raise SystemExit(f"Window check failed with filtering={enabled}, requests={dict(seen)}\n"
                         f"{proc.stdout}\n{proc.stderr}")
    mode = "default" if enabled else "off"
    print(f"{mode:>7}  {0 if enabled else len(offers)} ad destinations reached, "
          "direct page, ordinary window and article opened", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/trust-headless")
    parser.add_argument("--pairs", type=int, default=1)
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--scripts", action="store_true", help="compare parser script time")
    group.add_argument("--links", action="store_true", help="check links and slot reuse")
    group.add_argument("--encoded", action="store_true", help="check percent-encoded request URLs")
    group.add_argument("--windows", action="store_true", help="check window redirects and assignments")
    args = parser.parse_args()
    if args.pairs < 1:
        parser.error("--pairs must be positive")
    timings = {True: [], False: []}
    if args.windows or args.encoded:
        check = run_windows if args.windows else run_encoded
        for index in range(args.pairs):
            for enabled in ((False, True) if index % 2 else (True, False)):
                check(args.binary.resolve(), enabled)
        return
    measure, label = run, "click to program playback"
    if args.scripts:
        measure, label = run_scripts, "script time"
    elif args.links:
        measure, label = run_links, "style reads for 3,000 article links"
    for index in range(args.pairs):
        for enabled in ((False, True) if index % 2 else (True, False)):
            timings[enabled].append(measure(args.binary.resolve(), enabled))
    pairs = "pair" if args.pairs == 1 else "pairs"
    print(f"Median {label} over {args.pairs} {pairs} was "
          f"{median(timings[True]):g} ms by default and {median(timings[False]):g} ms with filtering off.")


if __name__ == "__main__":
    main()
