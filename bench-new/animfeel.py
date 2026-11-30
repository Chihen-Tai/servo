#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Do animations run at the display's rate? A local page with a box moved by requestAnimationFrame (top
half) and one moved by a CSS animation (bottom half), screen-recorded for 3 s at 60 fps: the share of
recorded frames in which each box moved (1.0 = every display refresh), the longest still run, and the
page's own rAF callback intervals. `python bench-new/animfeel.py [--shells a=path,...] [--browsers ...]`"""
import argparse, http.server, json, threading, time
from pathlib import Path

import numpy as np

import jank
import scrollfeel

PAGE = b"""<!doctype html><body style="margin:0;background:#fff">
<div id=r style="position:absolute;top:100px;left:0;width:80px;height:200px;background:#000"></div>
<div id=c style="position:absolute;top:420px;left:0;width:80px;height:200px;background:#000;
  animation:m 2s linear infinite alternate"></div>
<style>@keyframes m { from { transform: translateX(0) } to { transform: translateX(1000px) } }</style>
<script>
window.__raf = []; let x = 0, dir = 1;
function f(t) { __raf.push(t); x += 8 * dir; if (x > 1000 || x < 0) dir = -dir;
  document.getElementById('r').style.transform = `translateX(${x}px)`; requestAnimationFrame(f); }
requestAnimationFrame(f);
</script>"""


def moved(fr, rows):
    a = fr[:, rows[0]:rows[1]].mean(axis=1)  # column profile per frame
    d = np.abs(np.diff(a, axis=0)).mean(axis=1)
    return d > 0.5


def run(cls, warm, url):
    b = cls(warm)
    try:
        b.get(url)
        time.sleep(1.5)
        rect = jank.nav_rect(b)
        scrollfeel.front(b)
        rec = scrollfeel.Recorder(rect, 3)
        t, fr = rec.frames()
        raf = b.js("return __raf.slice(-120)")
    finally:
        b.quit()
    out = {}
    scale = scrollfeel.FH / rect[5]
    for name, (top, h) in (("raf", (100, 200)), ("css", (420, 200))):
        m = moved(fr, (int((top + 20) * scale), int((top + h - 20) * scale)))
        still, run_ = [], 0
        for v in m:
            run_ = 0 if v else run_ + 1
            still.append(run_)
        out[name] = {"moving_share": round(float(m.mean()), 2), "longest_still_frames": int(max(still))}
    d = np.diff(raf)
    out["raf_interval_median"] = round(float(np.median(d)), 1)
    out["raf_over20"] = int((d > 20).sum())
    out["frames"] = len(fr)
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--browsers", default="ferrate,firefox")
    ap.add_argument("--shells", default="")
    ap.add_argument("--reps", type=int, default=1)
    a = ap.parse_args()

    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(s):
            s.send_response(200)
            s.send_header("Content-Type", "text/html")
            s.end_headers()
            s.wfile.write(PAGE)

        def log_message(s, *x):
            pass
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{srv.server_port}/"
    shells = dict(s.split("=", 1) for s in a.shells.split(",") if s) or {"ferrate": jank.SHELL}
    warm = jank.warm_profile() if "ferrate" in a.browsers else None
    for rep in range(a.reps):
        for br in a.browsers.split(","):
            for name, shell in (shells.items() if br == "ferrate" else [("firefox", None)]):
                if shell:
                    jank.SHELL = shell
                r = run(jank.Firefox if br == "firefox" else jank.Ferrate, warm, url)
                print(json.dumps({"variant": name, "load": jank.load_avg(), **r}), flush=True)


if __name__ == "__main__":
    main()
