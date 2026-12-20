#!/usr/bin/env python3
"""Exercise built-in filtering and actual playback with a release headless browser.

A loopback page uses TRust's silent one-second AV1 test pattern for both
the sponsor and the program, then tries beacons and a pair of popups.
No live ad service or user profile is involved.
Each pair alternates which run has filtering enabled.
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
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Security-Policy", "default-src 'self' 'unsafe-inline'")
        self.end_headers()
        self.wfile.write(data)


def run(binary, enabled):
    with ThreadingHTTPServer(("127.0.0.1", 0), Page) as server, tempfile.TemporaryDirectory() as tmp:
        server.seen = Counter()
        server.lock = threading.Lock()
        env = {k: v for k, v in os.environ.items() if not k.startswith("TRUST_")}
        for key in ("WAYLAND_DISPLAY", "DISPLAY", "LABWC_PID", "WAYLAND_SOCKET"):
            env.pop(key, None)
        for suffix in ("CONFIG_HOME", "CACHE_HOME", "DATA_HOME", "RUNTIME_DIR"):
            env["XDG_" + suffix] = tmp
        if not enabled:
            env["TRUST_CONTENT_BLOCKING"] = "off"
        env["TRUST_PAINT_VERIFY"] = "1"
        # EasyList exempts bare localhost and 127.0.0.1 from generic
        # hiding. A named loopback site exercises the ordinary policy.
        url = f"http://player-check.localhost:{server.server_port}/"
        thread = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        try:
            proc = subprocess.run(
                [str(binary), "--focused", "--allow-autoplay", "--js-diagnostics",
                 "--popup-limit", "1",
                 "--timeout", "20", "--settle", "0.45", "--click", "75,40",
                 "--click-settle", "3", url],
                env=env, capture_output=True, text=True, timeout=35,
            )
        finally:
            server.shutdown()
            thread.join()
        expected = "0 none block" if enabled else "200 block block"
        popups = "false,true" if enabled else "true,false"
        match = re.search(r"playback " + expected + r" (\d+) ms true," + popups, proc.stdout)
        with server.lock:
            seen = server.seen.copy()
        ads = ("/do2/fresh-zone/vast", "/sponsor.mp4", "/ads/advert.jpg",
               "/api/ad-track", "/offer")
        if (proc.returncode or not match or "panicked=true" in proc.stderr
                or not seen["/program.mp4"] or not seen["/next"]
                or not seen["/saved"] or bool(seen["/reader"]) != enabled
                or any(bool(seen[path]) == enabled for path in ads)):
            raise SystemExit(f"Check failed with filtering={enabled}, requests={dict(seen)}\n"
                             f"{proc.stdout}\n{proc.stderr}")
        elapsed = int(match[1])
        mode = "default" if enabled else "off"
        print(f"{mode:>7}  {elapsed:5d} ms to program playback  {dict(seen)}", flush=True)
        return elapsed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/trust-headless")
    parser.add_argument("--pairs", type=int, default=1)
    args = parser.parse_args()
    if args.pairs < 1:
        parser.error("--pairs must be positive")
    timings = {True: [], False: []}
    for index in range(args.pairs):
        for enabled in ((False, True) if index % 2 else (True, False)):
            timings[enabled].append(run(args.binary.resolve(), enabled))
    print(f"Median click to program playback over {args.pairs} pairs was "
          f"{median(timings[True]):g} ms by default and {median(timings[False]):g} ms with filtering off.")


if __name__ == "__main__":
    main()
