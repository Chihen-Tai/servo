#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Perceived responsiveness on real sites: Ferrate vs Firefox (headed, visible windows, same machine).

Run from anywhere with the bench python: `python bench-new/jank.py [--sites a,b] [--browsers ferrate,firefox]
[--reps N] [--bg-tabs] --out results.json`. Needs /Applications/codes/browser/bench on disk (wd.py, compat.py).

Per site, one fresh browser process with a throwaway profile (Ferrate: --config-dir, launched like
Ferrate.app; Firefox: Marionette, as bench/compat.py does). Phases:
  load    navigate; Navigation Timing (DCL, load), paint timing (FP, FCP), LCP, and `stable`: the last time
          the content area on screen (screencapture -R, every ~250 ms for 12 s) changed by more than 1% of
          its 16x16 blocks before staying put for 2 s. All times are ms from the navigation start.
  idle    5 s after load: longest gaps of a 10 ms setInterval in the page (script/main thread stalls).
  scroll  WebDriver wheel actions (they go through the embedder's input path): 10 x 120 px over 0.5 s, then
          a 4000 px fling over 100 ms. rAF intervals while scrolling (>20 ms, >50 ms, max), input to the
          first `scroll` event, and `blank`: right after the fling, the share of 16x16 content blocks that are
          flat on screen but not flat 1.5 s later at the same scroll position (checkerboarding).
  input   a fixed widget injected into the page: click a button, type into an input, hover a box. Input
          (harness clock just before the WebDriver request) to the handler, and to the first frame after it
          (rAF + setTimeout 0 after the handler). The `local` site measures the driver's own overhead.
  tabs    new tab (open + switch + load a local page), switch back to the site tab (to its first frame
          after visibilitychange), back/forward to and from a local page (to the first frame after pageshow).
Ferrate only, from FERRATE_JANK_LOG (ports/servoshell/desktop/tracing.rs): main-thread handlers over 8 ms
and present times; `ui_max` is the longest main-thread handler per phase, `present_lag` the first present
after the input.
--bg-tabs: before the phases, 10 other sites are loaded in background tabs.
"""
import argparse, base64, http.server, json, os, shutil, statistics, subprocess, sys, tempfile, threading, time
from pathlib import Path

BENCH = Path(os.environ.get("FERRATE_BENCH", "/Applications/codes/browser/bench"))
sys.path.insert(0, str(BENCH))
import numpy as np  # noqa: E402
import psutil  # noqa: E402
from PIL import Image  # noqa: E402
import wd  # noqa: E402
from bench import FIREFOX_PREFS, launch_bundle, tree  # noqa: E402
from compat import Marionette  # noqa: E402

SHELL = os.environ.get("FERRATE_SHELL", str(Path(__file__).resolve().parents[1] / "target/release/servoshell"))
FIREFOX = "/Applications/Firefox.app/Contents/MacOS/firefox"
PORT = 7600 + int(os.environ.get("FERRATE_PORT_OFFSET", 0))
W, H = 1280, 800
SITES = {
    "local": None,  # filled in with the harness server's page
    "yt-home": "https://www.youtube.com/",
    "yt-watch": "https://www.youtube.com/watch?v=jNQXAC9IVRw",
    "yt-search": "https://www.youtube.com/results?search_query=lofi+hip+hop",
    "google": "https://www.google.com/search?q=web+browser+engine",
    "wiki-zh": "https://zh.wikipedia.org/wiki/%E8%87%BA%E7%81%A3",
    "github": "https://github.com/servo/servo",
    "facebook": "https://www.facebook.com/",
    "ptt": "https://www.ptt.cc/bbs/hotboards.html",
    "shopee": "https://shopee.tw/",
    "momo": "https://www.momoshop.com.tw/main/Main.jsp",
    "gamer": "https://www.gamer.com.tw/",
    "bilibili": "https://www.bilibili.com/",
    "udn": "https://udn.com/news/index",
}
LOCAL_PAGE = b"""<!doctype html><meta charset=utf-8><title>local</title>
<body style="margin:0;font:16px sans-serif">""" + b"".join(
    b"<p style='margin:0;padding:8px;background:hsl(%d,60%%,85%%)'>Paragraph %d: the quick brown fox jumps over "
    b"the lazy dog. \xe5\xbf\xab\xe9\x80\x9f\xe7\x9a\x84\xe7\x8b\x90\xe7\x8b\xb8\xe8\xb7\xb3\xe9\x81\x8e"
    b"\xe6\x87\xb6\xe7\x8b\x97\xe3\x80\x82</p>" % (i * 7 % 360, i) for i in range(400))
# A page whose script is busy most of the time, like a heavy site starting up: 150 ms tasks every 200 ms.
BUSY_SCRIPT = b"""<script>setInterval(() => { const t = performance.now(); while (performance.now() - t < 150); }, 200);
</script>"""
NONPASSIVE_SCRIPT = b"<script>addEventListener('wheel', (e) => { if (location.hash == '#prevent') e.preventDefault(); }," \
    b" {passive: false});</script>"

PROBE = r"""
if (!window.__jk) {
  const off = Date.now() - (performance.timeOrigin + performance.now());
  const now = () => performance.timeOrigin + performance.now() + off;  // ms since the epoch, wall clock
  const jk = window.__jk = {now, gaps: [], raf: [], scroll: [], ev: {}, vis: null, show: null};
  let last = performance.now();
  setInterval(() => { const n = performance.now(); if (n - last > 30) jk.gaps.push([now(), n - last]); last = n; }, 10);
  jk.frame = (key) => requestAnimationFrame(() => setTimeout(() => { jk.ev[key] = now(); }, 0));
  addEventListener('scroll', () => jk.scroll.push([now(), scrollY]), {passive: true, capture: true});
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'visible') { jk.vis = now(); jk.frame('vis_frame'); }
  });
  addEventListener('pageshow', (e) => { jk.show = [now(), e.persisted]; jk.frame('show_frame'); });
  jk.rafOn = false;
  jk.startRaf = () => { jk.raf = []; jk.rafOn = true;
    const f = () => { if (!jk.rafOn) return; jk.raf.push(now()); requestAnimationFrame(f); }; requestAnimationFrame(f); };
  jk.widget = () => {
    if (document.getElementById('__jkbox')) return;
    const box = document.createElement('div');
    box.id = '__jkbox';
    box.style.cssText = 'all:initial;position:fixed;left:8px;top:200px;z-index:2147483647;background:#fff;' +
      'padding:4px;border:2px solid #000;display:flex;gap:6px';
    const mk = (tag, id, css) => { const e = document.createElement(tag); e.id = id; e.style.cssText = 'all:initial;' + css; box.append(e); return e; };
    mk('button', '__jkb', 'width:60px;height:30px;background:#88f').textContent = 'b';
    mk('input', '__jki', 'width:120px;height:30px;border:1px solid #000;background:#fff;color:#000');
    mk('div', '__jkh', 'display:block;width:60px;height:30px;background:#ccc');
    const st = document.createElement('style');
    st.textContent = '#__jkh:hover{background:#f00 !important}';
    document.documentElement.append(st, box);
    const on = (id, type, key, fn) => document.getElementById(id).addEventListener(type, (e) => {
      if (jk.ev[key] === undefined) { jk.ev[key] = now(); jk.ev[key + '_ts'] = performance.timeOrigin + e.timeStamp + off;
        if (fn) fn(e); jk.frame(key + '_frame'); } });
    on('__jkb', 'click', 'click', (e) => { e.target.style.background = '#f80'; });
    on('__jki', 'input', 'key');
    on('__jkh', 'mouseover', 'hover');
  };
}
"""
NAV = r"""
const n = performance.getEntriesByType('navigation')[0] || {};
const p = Object.fromEntries(performance.getEntriesByType('paint').map(e => [e.name, e.startTime]));
return {ttfb: n.responseStart, dcl: n.domContentLoadedEventEnd, load: n.loadEventEnd || n.loadEventStart,
        fp: p['first-paint'], fcp: p['first-contentful-paint'], origin: Date.now() - performance.now(),
        href: location.href, rect: [screenX, screenY, outerWidth, outerHeight, innerWidth, innerHeight]};
"""
LCP = r"""
const done = arguments[arguments.length - 1];
let v = null;
try { new PerformanceObserver(l => { for (const e of l.getEntries()) v = e.startTime; })
        .observe({type: 'largest-contentful-paint', buffered: true}); } catch (e) {}
setTimeout(() => done(v), 100);
"""


def now_ms():
    return time.time() * 1000


def load_avg():
    return round(os.getloadavg()[0], 1)


class Server(http.server.ThreadingHTTPServer):
    def __init__(self):
        class H(http.server.BaseHTTPRequestHandler):
            def do_GET(s):
                s.send_response(200)
                s.send_header("Content-Type", "text/html; charset=utf-8")
                s.end_headers()
                s.wfile.write(LOCAL_PAGE + (BUSY_SCRIPT if "busy" in s.path else b"") +
                              (NONPASSIVE_SCRIPT if "nonpassive" in s.path else b""))

            def log_message(s, *a):
                pass

        super().__init__(("127.0.0.1", 0), H)
        threading.Thread(target=self.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server_port}/"


def wheel(x, y, steps):
    return {"type": "wheel", "id": "wheel", "actions": [
        {"type": "scroll", "x": x, "y": y, "deltaX": 0, "deltaY": dy, "duration": d, "origin": "viewport"}
        for dy, d in steps]}


def pointer(acts):
    return {"type": "pointer", "id": "mouse", "parameters": {"pointerType": "mouse"}, "actions": acts}


class Ferrate:
    name = "ferrate"

    def __init__(self, warm):
        self.prof = tempfile.mkdtemp(prefix="jank-fe-")
        shutil.copytree(warm, self.prof, dirs_exist_ok=True)
        self.log = Path(self.prof, "jank.log")
        port = PORT
        for p in psutil.process_iter(["cmdline"]):  # left behind by an interrupted run of this harness
            cmd = p.info["cmdline"] or []
            if f"--webdriver={port}" in cmd and any("jank-fe-" in c for c in cmd):
                p.kill()
        self.proc = launch_bundle(SHELL, ["--config-dir", self.prof, f"--webdriver={port}",
                                          f"--window-size={W}x{H}",
                                          *os.environ.get("FERRATE_EXTRA_ARGS", "").split(), "about:blank"],
                                  env=[f"FERRATE_JANK_LOG={self.log}"])
        self.d = wd.WebDriver(f"http://127.0.0.1:{port}", timeout=60)
        self.d.timeouts(45000)

    def get(self, url):
        self.d.get(url)

    def js(self, s):
        return self.d.js(s)

    def js_async(self, s):
        return self.d.cmd("POST", "/execute/async", {"script": s, "args": []})

    def actions(self, acts):
        self.d.cmd("POST", "/actions", {"actions": acts})
        self.d.cmd("DELETE", "/actions")

    def new_tab(self):
        return self.d.cmd("POST", "/window/new", {"type": "tab"})["handle"]

    def switch(self, h):
        self.d.switch(h)

    def handle(self):
        return self.d.cmd("GET", "/window")

    def back(self):
        self.d.cmd("POST", "/back", {})

    def forward(self):
        self.d.cmd("POST", "/forward", {})

    def mainlog(self):
        """[(kind, end_epoch_ms, dur_ms, ...)] from FERRATE_JANK_LOG."""
        out = []
        for f in (self.log, Path(str(self.log) + ".paint")):
            for line in f.read_text().splitlines() if f.exists() else []:
                k, *v = line.split()
                try:
                    out.append((k, *map(float, v)))
                except ValueError:
                    pass
        return out

    def quit(self):
        self.d.quit()
        for p in reversed(tree(self.proc)):
            try:
                p.kill()
            except psutil.NoSuchProcess:
                pass
        shutil.rmtree(self.prof, ignore_errors=True)


class Firefox:
    name = "firefox"

    def __init__(self, warm=None):
        self.prof = tempfile.mkdtemp(prefix="jank-ff-")
        Path(self.prof, "user.js").write_text(FIREFOX_PREFS + 'user_pref("marionette.port", 0);\n')
        self.p = subprocess.Popen([FIREFOX, "--marionette", "-no-remote", "-profile", self.prof, "about:blank"],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.m = Marionette(self.prof, timeout=60)
        self.m.timeouts(45000)
        self.m.cmd("WebDriver:SetTimeouts", {"script": 30000})

    def get(self, url):
        self.m.get(url)

    def js(self, s):
        return self.m.js(s)

    def js_async(self, s):
        return self.m.cmd("WebDriver:ExecuteAsyncScript", {"script": s, "args": []})["value"]

    def actions(self, acts):
        self.m.cmd("WebDriver:PerformActions", {"actions": acts})
        self.m.cmd("WebDriver:ReleaseActions")

    def new_tab(self):
        return self.m.cmd("WebDriver:NewWindow", {"type": "tab"})["handle"]

    def switch(self, h):
        self.m.cmd("WebDriver:SwitchToWindow", {"handle": h, "focus": True})

    def handle(self):
        return self.m.cmd("WebDriver:GetWindowHandle")["value"]

    def back(self):
        self.m.cmd("WebDriver:Back")

    def forward(self):
        self.m.cmd("WebDriver:Forward")

    def mainlog(self):
        return []

    def quit(self):
        try:
            self.m.cmd("Marionette:Quit", {"flags": ["eForceQuit"]})
        except Exception:
            pass
        for p in reversed(tree(psutil.Process(self.p.pid)) if self.p.poll() is None else []):
            try:
                p.kill()
            except psutil.NoSuchProcess:
                pass
        self.p.wait()
        shutil.rmtree(self.prof, ignore_errors=True)


def grab(rect):
    """Content area on screen (points), as a gray float array."""
    x, y, ow, oh, iw, ih = rect
    f = tempfile.mktemp(suffix=".png")
    subprocess.run(["screencapture", "-x", "-R", f"{x + (ow - iw) // 2},{y + oh - ih},{iw},{ih}", f], check=True)
    g = np.asarray(Image.open(f).convert("L"), dtype=float)
    os.unlink(f)
    return g


def blocks(g, n=16):
    h, w = (g.shape[0] // n) * n, (g.shape[1] // n) * n
    b = g[:h, :w].reshape(h // n, n, w // n, n)
    return b.mean(axis=(1, 3)), b.std(axis=(1, 3))


def changed(a, b):
    """Share of 16x16 blocks whose mean differs by more than 8 gray levels."""
    return float((np.abs(blocks(a)[0] - blocks(b)[0]) > 8).mean())


def stamp_lag(stamps, t0):
    after = [t for t in stamps if t >= t0]
    return round(min(after) - t0, 1) if after else None


def intervals(ts):
    d = np.diff(sorted(ts))
    if not len(d):
        return {}
    return {"frames": len(d) + 1, "median": round(float(np.median(d)), 1), "max": round(float(d.max()), 1),
            "over20": int((d > 20).sum()), "over50": int((d > 50).sum())}


def ui(b, t0, t1):
    """Ferrate main thread between epoch ms t0 and t1: longest handler, presents."""
    log = b.mainlog()
    hs = [r[2] for r in log if r[0] in "WUN" and t0 <= r[1] <= t1 + 1]
    ps = [r for r in log if r[0] == "P" and t0 <= r[1] <= t1]
    out = {"ui_max": round(max(hs), 1) if hs else 0, "ui_over50": sum(h > 50 for h in hs)}
    if ps:
        out["present_max"] = round(max(r[3] for r in ps), 1)
        out["paint_max"] = round(max(r[2] - r[3] for r in ps), 1)
    return out


def presents(b):
    return [r[1] for r in b.mainlog() if r[0] == "P"]


def phase_load(b, url):
    t0 = now_ms()
    rect, shots, stop = [None], [], threading.Event()

    def watch():
        while not stop.is_set() and now_ms() - t0 < 14000:
            if rect[0]:
                try:
                    shots.append((now_ms(), grab(rect[0])))
                except Exception:
                    pass
            time.sleep(0.2)

    th = threading.Thread(target=watch)
    th.start()
    # The window rect is needed before the load ends; the about:blank document answers right away.
    try:
        rect[0] = nav_rect(b)
    except Exception:
        pass
    err = None
    try:
        b.get(url)
    except Exception as e:
        err = str(e)[:200]
    t_get = now_ms() - t0
    nav = b.js(NAV)
    rect[0] = nav.pop("rect")
    try:
        lcp = b.js_async(LCP)
    except Exception:
        lcp = None
    th.join()
    stop.set()
    origin = nav.pop("origin")
    stable = None
    if len(shots) > 3:
        # last change before a 2 s quiet run
        last_change = shots[0][0]
        for (ta, a), (tb, bb) in zip(shots, shots[1:]):
            if changed(a, bb) > 0.01:
                last_change = tb
        stable = round(last_change - origin, 0)
    res = {k: (round(v) if isinstance(v, (int, float)) and v else v) for k, v in nav.items() if k != "href"}
    res.update(lcp=round(lcp) if lcp else None, stable=stable, get_ms=round(t_get), err=err,
               shots=len(shots), href=nav["href"], ui=ui(b, t0, now_ms()))
    return res, nav_rect(b)


def nav_rect(b):
    return b.js("return [screenX, screenY, outerWidth, outerHeight, innerWidth, innerHeight]")


def phase_idle(b, secs=5):
    b.js(PROBE)
    t0 = now_ms()
    b.js("__jk.gaps = []")
    time.sleep(secs)
    gaps = b.js("return __jk.gaps")
    return {"script_max": round(max([g[1] for g in gaps], default=0)), "script_over50": sum(g[1] > 50 for g in gaps),
            "ui": ui(b, t0, now_ms())}


def phase_scroll(b, rect):
    b.js(PROBE)
    b.js("scrollTo(0, 0); __jk.scroll = []; __jk.gaps = []; __jk.startRaf()")
    time.sleep(0.5)
    x, y = W // 2, H // 2
    t0 = now_ms()
    b.actions([wheel(x, y, [(120, 50)] * 10)])
    t_slow = now_ms()
    s1 = b.js("return [__jk.scroll.slice(), scrollY]")
    t1 = now_ms()
    b.actions([wheel(x, y, [(4000, 100)])])
    t_fling = now_ms()
    try:
        a = grab(rect)
    except subprocess.CalledProcessError:  # display asleep or screen locked: no blank measure
        a = None
    y_a = b.js("return scrollY")
    time.sleep(1.5)
    bb = grab(rect) if a is not None else None
    r = b.js("__jk.rafOn = false; return [__jk.raf, __jk.scroll, scrollY, __jk.gaps, document.documentElement.scrollHeight]")
    raf, scroll, y_b, gaps, sh = r
    blank = None
    if a is not None and y_a == y_b:
        blank = float(((blocks(a)[1] < 1.0) & ~(blocks(bb)[1] < 1.0)).mean())
    first = [s[0] for s in scroll if s[0] >= t0]
    fling_first = [s[0] for s in scroll if s[0] >= t1]
    out = {"first_scroll": round(min(first) - t0, 1) if first else None,
           "fling_first": round(min(fling_first) - t1, 1) if fling_first else None,
           "slow_y": s1[1], "end_y": y_b, "scroll_height": sh, "blank": None if blank is None else round(blank, 3),
           "raf": intervals([t for t in raf if t0 <= t <= t_fling + 300]),
           "script_max": round(max([g[1] for g in gaps], default=0)),
           "ui": ui(b, t0, t_fling + 300)}
    if b.name == "ferrate":
        ps = presents(b)
        out["present_first"] = stamp_lag(ps, t0)
        ins = [r[1] for r in b.mainlog() if r[0] == "I" and r[1] >= t0]
        if ins and first:
            out["in_first_scroll"] = round(min(first) - ins[0], 1)
        # Presents while wheel input is arriving (the two gestures, not the pause between them).
        wins = [(t0, t_slow), (t1, t_fling)]
        gaps = []
        for a, z in wins:
            w_in = [i for i in ins if a <= i <= z]
            w_ps = [p for p in ps if w_in and w_in[0] <= p <= w_in[-1] + 50]
            gaps += list(np.diff(w_ps))
            if w_in and w_ps:
                out.setdefault("in_present", []).append(round(w_ps[0] - w_in[0], 1))
            # Paint applying a scroll offset (diagnostic builds), then the present showing it.
            sc = [r[1] for r in b.mainlog() if r[0] == "SCROLL" and w_in and w_in[0] <= r[1] <= z + 500]
            if sc:
                shown = [p for p in ps if p >= sc[0]]
                out.setdefault("in_scrolled", []).append(round((shown[0] if shown else sc[0]) - w_in[0], 1))
        gaps = np.array(gaps)
        if len(gaps):
            out["present"] = {"frames": len(gaps), "median": round(float(np.median(gaps)), 1),
                              "max": round(float(gaps.max()), 1), "over20": int((gaps > 20).sum()),
                              "over50": int((gaps > 50).sum())}
    return out


def phase_input(b):
    b.js(PROBE)
    b.js("scrollTo(0, 0); __jk.widget(); __jk.ev = {}")
    time.sleep(0.5)
    pos = b.js("""return ['__jkb', '__jki', '__jkh'].map(id => {
        const r = document.getElementById(id).getBoundingClientRect(); return [r.x + r.width / 2, r.y + r.height / 2]; })""")
    out = {}
    ps0 = len(presents(b))
    for name, acts in (
            ("hover", [pointer([{"type": "pointerMove", "x": int(pos[2][0]), "y": int(pos[2][1]), "duration": 0}])]),
            ("click", [pointer([{"type": "pointerMove", "x": int(pos[0][0]), "y": int(pos[0][1]), "duration": 0},
                                {"type": "pointerDown", "button": 0}, {"type": "pointerUp", "button": 0}])]),
            ("key", None)):
        if name == "key":
            b.actions([pointer([{"type": "pointerMove", "x": int(pos[1][0]), "y": int(pos[1][1]), "duration": 0},
                                {"type": "pointerDown", "button": 0}, {"type": "pointerUp", "button": 0}])])
            time.sleep(0.3)
            acts = [{"type": "key", "id": "kbd", "actions": [{"type": "keyDown", "value": "x"},
                                                              {"type": "keyUp", "value": "x"}]}]
        time.sleep(0.3)
        t0 = now_ms()
        b.actions(acts)
        time.sleep(0.6)
        ev = b.js("return __jk.ev")
        h, f = ev.get(name), ev.get(name + "_frame")
        out[name] = {"handler": round(h - t0, 1) if h else None, "frame": round(f - t0, 1) if f else None}
        # From the browser's own input time: Ferrate, the embedder receiving the event (jank log "I");
        # Firefox, the event's timeStamp.
        t_in = ev.get(name + "_ts")
        if b.name == "ferrate" and h:
            ins = [r[1] for r in b.mainlog() if r[0] == "I" and t0 <= r[1] <= h]
            t_in = ins[-1] if ins else None
        if t_in and h and f:
            out[name].update(in_handler=round(h - t_in, 1), in_frame=round(f - t_in, 1))
        if b.name == "ferrate" and f:
            out[name]["present"] = stamp_lag(presents(b)[ps0:], f)
            out[name]["ui"] = ui(b, t0, f + 100)
    return out


def phase_tabs(b, local):
    out = {}
    b.js(PROBE)
    site = b.handle()
    t0 = now_ms()
    h = b.new_tab()
    b.switch(h)
    b.get(local)
    out["new_tab"] = round(now_ms() - t0)
    time.sleep(1)
    b.js(PROBE)
    t0 = now_ms()
    b.switch(site)
    for _ in range(100):
        r = b.js("return [__jk.vis, __jk.ev.vis_frame]")
        if r[1]:
            break
        time.sleep(0.05)
    out["switch"] = round(r[1] - t0) if r[1] else None
    out["switch_vis"] = round(r[0] - t0) if r[0] else None
    if b.name == "ferrate":
        out["switch_present"] = stamp_lag(presents(b), t0)
    # back/forward between the site and the local page
    b.get(local)
    b.js(PROBE)
    time.sleep(1)
    for name, go in (("back", b.back), ("forward", b.forward)):
        t0 = now_ms()
        go()
        t_ret = now_ms()
        for _ in range(100):
            try:
                r = b.js("return window.__jk ? [__jk.show, __jk.ev.show_frame] : [null, null]")
            except Exception:
                r = [None, None]
            if r[1]:
                break
            nav = b.js("const p = performance.getEntriesByType('paint').find(e => e.name == 'first-contentful-paint');"
                       "return [performance.timeOrigin, p ? p.startTime : null]")
            if not r[0] and nav[1] and nav[0] > t0 - 50:  # a fresh load (no back/forward cache)
                r = [[nav[0], False], nav[0] + nav[1]]
                break
            time.sleep(0.05)
        out[name] = round(r[1] - t0) if r[1] else None
        out[name + "_cached"] = bool(r[0] and r[0][1])
        out[name + "_cmd"] = round(t_ret - t0)
        time.sleep(1)
    return out


def open_bg_tabs(b, urls):
    main = b.handle()
    for u in urls:
        b.switch(b.new_tab())
        try:
            b.get(u)
        except Exception:
            pass
    b.switch(main)
    time.sleep(3)


def warm_profile():
    warm = tempfile.mkdtemp(prefix="jank-warm-")
    p = subprocess.Popen([SHELL, "--config-dir", warm, "--headless", "about:blank"],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    deadline = time.time() + 120
    while not list(Path(warm, "content-blocking").glob("engine-*.dat")) and time.time() < deadline:
        time.sleep(1)
    time.sleep(2)
    p.kill()
    p.wait()
    return warm


def run_site(cls, warm, name, url, local, phases, bg):
    b = cls(warm)
    res = {"browser": cls.name, "site": name, "load_avg": load_avg(), "bg_tabs": bool(bg)}
    try:
        if bg:
            open_bg_tabs(b, bg)
        res["load"], rect = phase_load(b, url)
        if "idle" in phases:
            res["idle"] = phase_idle(b)
        if "scroll" in phases:
            res["scroll"] = phase_scroll(b, rect)
        if "input" in phases:
            res["input"] = phase_input(b)
        if "tabs" in phases:
            res["tabs"] = phase_tabs(b, local)
    except Exception as e:
        res["error"] = f"{type(e).__name__}: {e}"[:300]
    finally:
        res["load_avg_end"] = load_avg()
        b.quit()
    return res


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--sites", default=",".join(SITES))
    ap.add_argument("--browsers", default="ferrate,firefox")
    ap.add_argument("--phases", default="idle,scroll,input,tabs")
    ap.add_argument("--reps", type=int, default=1)
    ap.add_argument("--bg-tabs", action="store_true")
    ap.add_argument("--shells", default="", help="name=path,... Ferrate binaries to compare (A/B)")
    ap.add_argument("--out", type=Path, required=True)
    a = ap.parse_args()
    # Keep the display awake: these runs send no HID input, and a display that sleeps (and a screen
    # that then locks) stops windows from being shown, recorded and, in Firefox, painted.
    subprocess.Popen(["caffeinate", "-d", "-w", str(os.getpid())])
    global SHELL
    srv = Server()
    SITES["local"] = srv.url
    shells = dict(s.split("=", 1) for s in a.shells.split(",") if s) or {"ferrate": SHELL}
    SHELL = next(iter(shells.values()))
    warm = warm_profile() if "ferrate" in a.browsers else None
    variants = [(n, Ferrate, p) for n, p in shells.items()] if "ferrate" in a.browsers else []
    variants += [("firefox", Firefox, None)] if "firefox" in a.browsers else []
    names = a.sites.split(",")
    bg_urls = [SITES[s] for s in SITES if s not in ("local",)][:11]
    results = []
    for rep in range(a.reps):
        for name in names:
            for variant, cls, shell in variants if rep % 2 == 0 else variants[::-1]:
                if shell:
                    SHELL = shell
                bg = [u for u in bg_urls if u != SITES[name]][:10] if a.bg_tabs else None
                r = run_site(cls, warm, name, SITES[name], srv.url, a.phases.split(","), bg)
                r["rep"] = rep
                r["browser"] = variant
                results.append(r)
                print(json.dumps(r, ensure_ascii=False), flush=True)
                a.out.write_text(json.dumps(results, indent=1, ensure_ascii=False))
    if warm:
        shutil.rmtree(warm, ignore_errors=True)


if __name__ == "__main__":
    main()
