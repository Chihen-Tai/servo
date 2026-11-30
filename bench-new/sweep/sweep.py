#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Exploratory site sweep: drive Ferrate over WebDriver with real input (pointer, wheel, key)
and record what breaks. One fresh Ferrate process per entry of sites.py (synthetic profile,
visible window); Firefox (headless Marionette, throwaway profile, bench/compat.py) screenshots
the same URL in parallel for the visual comparison.

Recorded per entry (results/<date>/<id>.json, stderr in <id>.log):
  exit / panic (RUST_BACKTRACE=1), hangs (a WebDriver command unanswered for > 15 s);
  JS errors, unhandled rejections and console.error from document_start (hook-ext, a MAIN-world
  content script), with "x is not a function / undefined" messages collected as missing APIs;
  failed requests: HTTP >= 400 (net::http_loader log), failed element loads, fetch/XHR failures,
  requests the content blocker stopped (net::content_blocker log), marked when first-party;
  cookies over 4096 bytes; media that never reaches readyState 3 or whose currentTime stalls;
  screenshot similarity to Firefox (compat.similarity) and a blank check;
  scenarios: scroll, nav, search, back/forward, menu open/close, YouTube controls, PTT gate;
  dwell: threads, fds and footprint over 3 minutes of scrolling.

Usage: FERRATE_SHELL=... FERRATE_PORT_OFFSET=780 python sweep.py [--only id,id] [--workers 3]
       python sweep.py --summary results/<date>
"""
import argparse, json, os, re, shutil, socket, subprocess, sys, tempfile, threading, time
import urllib.error
from concurrent.futures import ThreadPoolExecutor
from datetime import date
from pathlib import Path
from urllib.parse import urlsplit
import psutil

HERE = Path(__file__).resolve().parent
sys.path.append(str(HERE.parents[3] / "bench"))  # wt/<name>/bench-new/sweep -> outer bench/
import wd, compat
from bench import mem, thread_names, tree
from sites import SITES

compat.Marionette.__init__.__defaults__ = (90,)  # Firefox start-up under load takes more than compat's 30 s

SHELL = os.environ.get("FERRATE_SHELL", str(HERE.parents[1] / "target/release/servoshell"))
PORT = 7600 + int(os.environ.get("FERRATE_PORT_OFFSET", 0))
HANG_S = 15
LOAD_S = 30
W, H = compat.W, compat.H
LOG = "error,net::http_loader=info,net::content_blocker=info"
MISSING_API = re.compile(r"is not a function|is not a constructor|is not defined|is undefined|"
                         r"can't access property|has no properties|is null|not supported|not implemented", re.I)
TWO_LEVEL = re.compile(r"\.(com|net|org|gov|edu|co|ne|or|go|ac)\.[a-z]{2}$")
ARROW = {"down": "", "enter": "", "esc": ""}


class Hang(Exception):
    pass


class WD(wd.WebDriver):
    """wd.WebDriver whose commands time out after LOAD_S + HANG_S: Servo's WebDriver holds a command
    while a navigation is in progress, up to the page-load timeout, and answers "Load timed out"."""
    limit = LOAD_S + HANG_S

    def _req(self, method, path, body=None):
        import urllib.request
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(self.base + path, data=data, method=method,
                                     headers={"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=self.limit) as resp:
                return json.loads(resp.read() or b"{}").get("value")
        except (socket.timeout, TimeoutError) as e:
            raise Hang(f"{method} {path.split('/')[-1]} unanswered for {self.limit}s") from e
        except urllib.error.HTTPError as e:
            v = json.loads(e.read() or b"{}").get("value", {})
            raise RuntimeError(f"{v.get('error', e.code)}: {v.get('message', '')}"[:200])

    def nav(self, url, load_s=30):
        self.limit = load_s + HANG_S
        try:
            return self.get(url)
        except RuntimeError as e:  # page-load timeout: carry on with what loaded
            return str(e)
        finally:
            self.limit = LOAD_S + HANG_S

    def actions(self, seq):
        self.cmd("POST", "/actions", {"actions": seq})
        self.cmd("DELETE", "/actions")

    def click(self, x, y):
        vw, vh = self.js("return [innerWidth, innerHeight]")  # WebDriver rejects out-of-viewport moves
        x, y = min(max(int(x), 1), vw - 2), min(max(int(y), 1), vh - 2)
        self.actions([{"type": "pointer", "id": "m", "parameters": {"pointerType": "mouse"}, "actions": [
            {"type": "pointerMove", "x": int(x), "y": int(y), "duration": 50},
            {"type": "pointerDown", "button": 0}, {"type": "pause", "duration": 50}, {"type": "pointerUp", "button": 0}]}])

    def wheel(self, dy, x=W // 2, y=H // 2):
        self.actions([{"type": "wheel", "id": "w", "actions": [
            {"type": "scroll", "x": x, "y": y, "deltaX": 0, "deltaY": dy, "duration": 200}]}])

    def keys(self, text):
        seq = []
        for ch in text:
            seq += [{"type": "keyDown", "value": ch}, {"type": "keyUp", "value": ch}]
        self.actions([{"type": "key", "id": "k", "actions": seq}])


def site_of(host):
    host = (host or "").lower().split(":")[0]
    n = 3 if TWO_LEVEL.search(host) else 2
    return ".".join(host.split(".")[-n:])


# --- page probes -------------------------------------------------------------------------------
COLLECT = """
const S = window.__sweep || null;
const media = [...document.querySelectorAll('video, audio')].map(m => ({tag: m.tagName.toLowerCase(),
  rs: m.readyState, t: m.currentTime, paused: m.paused, err: m.error && m.error.code, src: (m.currentSrc || '').slice(0, 80),
  w: m.getBoundingClientRect().width}));
const body = document.body;
return {url: location.href, title: document.title, hooked: !!S, sweep: S, media,
  sheets: document.styleSheets.length, text: body ? body.innerText.slice(0, 400) : '',
  bodyFont: body ? getComputedStyle(body).fontFamily : ''};
"""
VISIBLE = """
window.__vis = (e) => { const r = e.getBoundingClientRect(); const s = getComputedStyle(e);
  return r.width > 2 && r.height > 2 && r.bottom > 0 && r.top < innerHeight && r.right > 0 && r.left < innerWidth &&
    s.visibility !== 'hidden' && s.display !== 'none' && +s.opacity > 0.05; };
window.__at = (e) => { const r = e.getBoundingClientRect();
  return [Math.round(r.left + Math.min(r.width / 2, 40)), Math.round(r.top + r.height / 2)]; };
"""
FIND_NAV = VISIBLE + """
const here = location.href.split('#')[0];
const ok = a => { try { const u = new URL(a.href, location.href);
  return /^https?:$/.test(u.protocol) && u.href.split('#')[0] !== here && a.target !== '_blank' && __vis(a); } catch (e) { return false; } };
const pick = [...document.querySelectorAll('header a[href], nav a[href], [role=navigation] a[href]')].find(ok)
  || [...document.querySelectorAll('main a[href], article a[href], a[href]')].find(ok);
if (!pick) return null;
const [x, y] = __at(pick);
const hit = document.elementFromPoint(x, y);
return {x, y, href: pick.href, text: (pick.innerText || '').trim().slice(0, 40), covered: !!hit && !pick.contains(hit) && !hit.contains(pick)};
"""
FIND_SEARCH = VISIBLE + """
const sel = 'input[type=search], input[name=q], input[name=search_query], input[name=keyword], input[name=search], ' +
  'textarea[name=q], input[role=combobox], input[type=text][placeholder]';
const e = [...document.querySelectorAll(sel)].find(__vis);
if (!e) return null;
const [x, y] = __at(e);
return {x, y, name: e.name || e.id || e.placeholder};
"""
FIND_MENU = VISIBLE + """
const c = [...document.querySelectorAll('button[aria-expanded=false], [role=button][aria-expanded=false], button[aria-haspopup]')]
  .find(e => __vis(e) && !/cookie|consent/i.test(e.outerHTML.slice(0, 200)));
if (!c) return null;
c.setAttribute('data-sweep-menu', '1');
const [x, y] = __at(c);
return {x, y, label: (c.getAttribute('aria-label') || c.innerText || '').trim().slice(0, 40), visible: [...document.querySelectorAll('body *')].filter(__vis).length};
"""
MENU_STATE = VISIBLE + """
const c = document.querySelector('[data-sweep-menu]');
return {expanded: c && c.getAttribute('aria-expanded'), visible: [...document.querySelectorAll('body *')].filter(__vis).length};
"""
SCROLL_POS = """
let m = scrollY;
for (const e of document.querySelectorAll('main, [role=main], div, ytd-app, #app, #root')) {
  if (e.scrollHeight > e.clientHeight + 50 && e.scrollTop > 0) m += e.scrollTop; }
return m;
"""
CONSENT = VISIBLE + """
const re = /^(reject all|reject|decline|decline optional cookies|only necessary|necessary only|use necessary cookies only|refuse|deny|全部拒絕|拒絕全部|拒絕|僅必要|只允許必要|不同意)/i;
const b = [...document.querySelectorAll('button, [role=button], a')].find(e => re.test((e.innerText || '').trim()) && __vis(e));
if (!b) return null;
const [x, y] = __at(b);
return {x, y, text: b.innerText.trim().slice(0, 30)};
"""


class Run:
    def __init__(self, sid, url, scen, out, port):
        self.sid, self.url, self.scen, self.out, self.port = sid, url, scen, out, port
        self.r = {"id": sid, "url": url, "scenarios": {}, "findings": []}

    def find(self, kind, detail):
        self.r["findings"].append({"kind": kind, "detail": detail})

    def launch(self, warm):
        self.prof = tempfile.mkdtemp(prefix=f"sweep-{self.sid}-")
        shutil.copytree(warm, self.prof, dirs_exist_ok=True)
        self.log = open(self.out / f"{self.sid}.log", "w")
        env = dict(os.environ, RUST_BACKTRACE="1", RUST_LOG=LOG)
        self.p = subprocess.Popen([SHELL, "--config-dir", self.prof, f"--webdriver={self.port}", "--no-restore-session",
                                   f"--window-size={W}x{H}", "--install-extension", str(HERE / "hook-ext"),
                                   *os.environ.get("FERRATE_ARGS", "").split(), "about:blank"],
                                  stdout=self.log, stderr=subprocess.STDOUT, env=env)
        self.proc = psutil.Process(self.p.pid)
        self.d = WD(f"http://127.0.0.1:{self.port}", timeout=60)

    def res(self):
        pids = [p.pid for p in tree(self.proc)]
        fds = 0
        for pid in pids:
            try:
                fds += psutil.Process(pid).num_fds()
            except psutil.Error:
                pass
        return {"threads": sum(len(thread_names(pid)) for pid in pids), "fds": fds, "mb": round(mem(self.proc)[0])}

    def js(self, s):
        for _ in range(4):  # a navigation still loading: Servo answers "Load timed out" after LOAD_S
            try:
                return self.d.js(s)
            except RuntimeError as e:
                if "Load timed out" not in str(e):
                    raise
                self.find("slow-load", "page still loading after a further 30 s")
        return self.d.js(s)

    def do(self, name, fn):
        try:
            v = fn()
        except Hang:
            raise
        except Exception as e:
            v = {"ok": False, "error": f"{type(e).__name__}: {e}"[:200]}
        self.r["scenarios"][name] = v
        if v.get("ok") is False:
            self.find("interaction", f"{name}: {json.dumps(v)[:300]}")

    def wait_url_change(self, before, s=10):
        for _ in range(int(s * 2)):
            time.sleep(0.5)
            u = self.js("return location.href")
            if u.split("#")[0] != before.split("#")[0]:
                return u
        return None

    # scenarios
    def s_scroll(self):
        if not self.js("return [...document.querySelectorAll('html, body, main, div')].some(e => e.scrollHeight > e.clientHeight + 100 && "
                       "e.clientHeight > 200 && getComputedStyle(e).overflowY !== 'hidden')"):
            return {"ok": None, "why": "nothing to scroll"}
        y0 = self.js(SCROLL_POS)
        self.d.wheel(700)
        time.sleep(1.5)
        y1 = self.js(SCROLL_POS)
        self.d.wheel(-700)
        return {"ok": y1 > y0, "from": y0, "to": y1}

    def s_nav(self):
        t = self.js(FIND_NAV)
        if not t:
            return {"ok": None, "why": "no visible link"}
        before = self.js("return location.href")
        self.d.click(t["x"], t["y"])
        after = self.wait_url_change(before)
        self.nav_pair = (before, after)
        return {"ok": bool(after), "link": t, "to": after}

    def s_back(self):
        before, after = getattr(self, "nav_pair", (None, None))
        if not after:
            return {"ok": None, "why": "no navigation to go back from"}
        self.d.cmd("POST", "/back", {})
        time.sleep(3)
        b = self.js("return location.href")
        self.d.cmd("POST", "/forward", {})
        time.sleep(3)
        f = self.js("return location.href")
        ok = b.split("#")[0] == before.split("#")[0] and f.split("#")[0] == after.split("#")[0]
        if ok:
            self.d.cmd("POST", "/back", {})
            time.sleep(2)
        return {"ok": ok, "back": b, "forward": f}

    def s_search(self):
        t = self.js(FIND_SEARCH)
        if not t:
            return {"ok": None, "why": "no visible search box"}
        before, tabs = self.js("return location.href"), len(self.d.handles())
        self.d.click(t["x"], t["y"])
        time.sleep(0.5)
        self.d.keys("weather")
        time.sleep(0.5)
        val = self.js("const e = document.activeElement; return e ? (e.value !== undefined ? e.value : e.innerText) : null")
        self.d.keys(ARROW["enter"])
        after = self.wait_url_change(before, 12) or (len(self.d.handles()) > tabs and "new tab")
        typed = isinstance(val, str) and "weather" in val
        return {"ok": typed and bool(after), "typed": typed, "value": (val or "")[:40] if isinstance(val, str) else val,
                "to": after, "box": t}

    def s_menu(self):
        t = self.js(FIND_MENU)
        if not t:
            return {"ok": None, "why": "no collapsed menu button"}
        self.d.click(t["x"], t["y"])
        time.sleep(1.2)
        opened = self.js(MENU_STATE)
        self.d.keys(ARROW["esc"])
        time.sleep(0.8)
        closed = self.js(MENU_STATE)
        did_open = opened["expanded"] == "true" or opened["visible"] > t["visible"] + 2
        return {"ok": did_open, "label": t["label"], "opened": opened, "closed": closed,
                "esc_closes": closed["expanded"] != "true"}

    def s_media(self):
        st = self.js(COLLECT)["media"]
        vids = [m for m in st if m["tag"] == "video" and m["w"] > 50] or st
        if not vids:
            return {"ok": None, "why": "no media element"}
        if all(m["paused"] for m in vids):
            # YouTube parks the <video> above its player (top: -height) until playback starts, so
            # click the nearest ancestor that is on screen, as a user clicks the player.
            xy = self.js("const v = [...document.querySelectorAll('video')].find(v => v.getBoundingClientRect().width > 50);"
                         "if (!v) return null; let e = v, r = v.getBoundingClientRect();"
                         "while (e.parentElement && (r.top + r.height / 2 < 0 || r.top + r.height / 2 > innerHeight || r.height < 50)) {"
                         "  e = e.parentElement; r = e.getBoundingClientRect(); }"
                         "return [r.left + r.width / 2, Math.max(5, Math.min(r.top + r.height / 2, innerHeight - 5))]")
            if xy:
                self.d.click(*xy)
                self.r["media_click"] = xy
        time.sleep(5)
        a = [m for m in self.js(COLLECT)["media"] if m["w"] > 50] or self.js(COLLECT)["media"]
        time.sleep(3)
        b = [m for m in self.js(COLLECT)["media"] if m["w"] > 50] or self.js(COLLECT)["media"]
        best = max(b, key=lambda m: m["rs"]) if b else {}
        adv = max((y["t"] - x["t"] for x, y in zip(a, b)), default=0)
        return {"ok": best.get("rs", 0) >= 3 and adv > 0.5, "readyState": best.get("rs"), "advanced": round(adv, 2),
                "paused": best.get("paused"), "err": best.get("err"), "media": b[:3]}

    def s_yt(self):
        out = {}
        for name, sel, check in (
                ("settings", ".ytp-settings-button", "!!document.querySelector('.ytp-settings-menu') && __vis(document.querySelector('.ytp-settings-menu'))"),
                ("captions", ".ytp-subtitles-button", "document.querySelector('.ytp-subtitles-button').getAttribute('aria-pressed')"),
                ("fullscreen", ".ytp-fullscreen-button", "!!document.fullscreenElement")):
            self.d.click(W // 2, 300)  # reveal the controls
            xy = self.js(VISIBLE + f"const e = document.querySelector('{sel}'); if (!e) return null;"
                         "const r = e.getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]")
            if not xy:
                out[name] = "no control"
                continue
            before = self.js(VISIBLE + f"return {check}")
            self.d.click(*xy)
            time.sleep(1.5)
            after = self.js(VISIBLE + f"return {check}")
            out[name] = {"before": before, "after": after}
            self.d.keys(ARROW["esc"])
            time.sleep(1)
            if name == "fullscreen":
                out[name]["after_esc"] = self.js("return !!document.fullscreenElement")
        changed = [k for k, v in out.items() if isinstance(v, dict) and v["before"] != v["after"]]
        return {"ok": len(changed) == 3, "controls": out}

    def s_ptt(self):
        if "Gossiping" in self.url:
            xy = self.js(VISIBLE + "const b = document.querySelector('button[name=yes]'); if (!b) return null; return __at(b)")
            if not xy:
                return {"ok": None, "why": "no over-18 gate"}
            self.d.click(*xy)
            time.sleep(4)
            u = self.js("return location.href")
            return {"ok": "/bbs/Gossiping/" in u and "over18" not in u, "to": u}
        xy = self.js(VISIBLE + "const a = [...document.querySelectorAll('.r-ent .title a')].find(__vis); return a ? __at(a) : null")
        if not xy:
            return {"ok": False, "why": "no article link"}
        before = self.js("return location.href")
        self.d.click(*xy)
        after = self.wait_url_change(before)
        has = after and self.js("return !!document.querySelector('#main-content')")
        return {"ok": bool(has), "to": after}

    def s_dwell(self):
        r0 = self.res()
        for i in range(36):  # 3 minutes
            self.d.wheel(600 if (i // 6) % 2 == 0 else -600)
            time.sleep(5)
        r1 = self.res()
        grow = {k: r1[k] - r0[k] for k in r0}
        return {"ok": grow["threads"] <= 20 and grow["fds"] <= 40 and grow["mb"] <= 300, "start": r0, "end": r1}

    def run(self, warm, ff_thread):
        r = self.r
        t0 = time.time()
        try:
            self.launch(warm)
            self.d.timeouts(30000)
            nav_err = self.d.nav(self.url)
            r["load_s"] = round(time.time() - t0, 1)
            if nav_err:
                r["load_error"] = nav_err
            time.sleep(5)
            c = self.js(CONSENT)
            if c:
                self.d.click(c["x"], c["y"])
                r["consent"] = c["text"]
                time.sleep(2)
            (self.out / "ferrate").mkdir(exist_ok=True)
            (self.out / "ferrate" / f"{self.sid}.png").write_bytes(self.d.screenshot_png())
            r["first"] = self.js(COLLECT)
            r["res_start"] = self.res()
            for s in ("scroll", "nav", "back", "search", "menu", "media", "yt", "ptt", "dwell"):
                if s in self.scen:
                    if s in ("search", "menu") and "nav" in self.scen:  # back on the start page
                        self.d.nav(self.url)
                        time.sleep(3)
                    self.do(s, getattr(self, f"s_{s}"))
            r["last"] = self.js(COLLECT)
            r["cookies"] = [(c["name"], c.get("domain"), len(c["name"]) + len(str(c["value"])))
                            for c in (self.d.cmd("GET", "/cookie") or [])]
            r["res_end"] = self.res()
        except Hang as e:
            self.find("hang", str(e))
        except Exception as e:
            self.find("harness" if self.p.poll() is None else "crash", f"{type(e).__name__}: {e}"[:300])
        finally:
            r["alive"] = getattr(self, "p", None) is not None and self.p.poll() is None
            r["exit"] = self.p.poll() if hasattr(self, "p") else None
            if hasattr(self, "p"):
                compat.kill_tree(self.p)
                self.log.close()
            shutil.rmtree(getattr(self, "prof", "/nonexistent"), ignore_errors=True)
        ff_thread.join()
        self.analyse()
        (self.out / f"{self.sid}.json").write_text(json.dumps(r, indent=1, ensure_ascii=False))
        return r

    def analyse(self):
        r, site = self.r, site_of(urlsplit(self.url).hostname)
        r["findings"] = [f for f in r["findings"] if f["kind"] in ("interaction", "hang", "crash", "harness")]
        if r.get("exit") not in (None, 0) and not r["alive"]:
            self.find("crash", f"exit {r['exit']}")
        log = (self.out / f"{self.sid}.log").read_text(errors="replace")
        for m in re.finditer(r"panicked at .*|thread '.*' panicked.*", log):
            self.find("panic", m[0][:300])
            break
        http_fail, blocked = {}, []
        for m in re.finditer(r'got (\d{3}) response for "([^"]+)"', log):
            st, url = int(m[1]), m[2]
            if st >= 400 and site_of(urlsplit(url).hostname) == site:
                http_fail[url[:150]] = st
        for m in re.finditer(r"content blocking: blocked (\S+) \((\w+)\) from (\S+)", log):
            if site_of(urlsplit(m[1]).hostname) == site or site.split(".")[0] in (urlsplit(m[1]).hostname or ""):
                blocked.append(f"{m[1][:150]} ({m[2]})")
        if http_fail:
            self.find("http", http_fail)
        if blocked:
            self.find("blocked-first-party", sorted(set(blocked))[:20])
        for which in ("first", "last"):
            s = (r.get(which) or {}).get("sweep") or {}
            for e in s.get("errors", []) + s.get("rejections", []):
                kind = "missing-api" if MISSING_API.search(e["msg"] or "") else "js-error"
                self.find(kind, (e["msg"] or "")[:200] + (f" @ {e['src']}" if e.get("src") else ""))
            for e in s.get("resources", []):
                page = ((r.get(which) or {}).get("url") or "").split("#")[0]
                if e["url"] and e["url"] not in (page, self.url) and site_of(urlsplit(e["url"]).hostname) == site:
                    self.find("resource-error", f"{e['tag']} {e['url'][:150]}")
            for e in s.get("requests", []):
                if site_of(urlsplit(e["url"]).hostname) in (site, ""):
                    self.find("request-error", f"{e['via']} {e['status']} {e['url'][:150]} {e.get('err', '')}")
            for e in s.get("console", [])[:10]:
                self.find("console-error", e[:200])
        if r.get("first") and not r["first"].get("hooked"):
            self.find("harness", "hook did not run (page script or extension injection failed)")
        for name, dom, n in r.get("cookies", []):
            if n > 4096:
                self.find("cookie>4KB", f"{name} {dom} {n}")
        # de-duplicate findings
        seen, out = set(), []
        for f in r["findings"]:
            k = (f["kind"], json.dumps(f["detail"], ensure_ascii=False))
            if k not in seen:
                seen.add(k)
                out.append(f)
        r["findings"] = out
        fp, xp = self.out / "ferrate" / f"{self.sid}.png", self.out / "firefox" / f"{self.sid}.png"
        if fp.exists() and compat.gray(fp).std() < compat.BLANK_STD:
            self.find("visual", "blank page")
        if fp.exists() and xp.exists() and r.get("firefox", {}).get("status") == "ok":
            r["sim"] = compat.similarity(fp, xp)
            if r["sim"]["score"] < compat.OK_FROM:
                self.find("visual", f"differs from Firefox (score {r['sim']['score']})")


def warm_profile():
    warm = tempfile.mkdtemp(prefix="sweep-warm-")
    p = subprocess.Popen([SHELL, "--config-dir", warm, "--headless", "about:blank"],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    deadline = time.time() + 120
    while not list(Path(warm, "content-blocking").glob("engine-*.dat")) and time.time() < deadline:
        time.sleep(1)
    compat.kill_tree(p)
    return warm


def summary(out):
    rows = [json.loads(p.read_text()) for p in sorted(out.glob("*.json")) if p.name != "summary.json"]
    lines = []
    for r in rows:
        kinds = {}
        for f in r["findings"]:
            kinds.setdefault(f["kind"], []).append(f["detail"])
        sc = {k: v.get("ok") for k, v in r.get("scenarios", {}).items()}
        lines.append(f"{r['id']:16s} sim={r.get('sim', {}).get('score', '-')!s:5s} scen={sc} " +
                     " ".join(f"{k}:{len(v)}" for k, v in kinds.items()))
    print("\n".join(lines))
    (out / "summary.json").write_text(json.dumps(rows, indent=1, ensure_ascii=False))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--only", default="")
    ap.add_argument("--workers", type=int, default=3)
    ap.add_argument("--no-firefox", action="store_true")
    ap.add_argument("--out", type=Path, default=HERE / f"results/{date.today()}")
    ap.add_argument("--summary", type=Path)
    ap.add_argument("--reanalyse", action="store_true", help="with --summary: redo the log/hook analysis")
    a = ap.parse_args()
    if a.summary:
        for p in sorted(a.summary.glob("*.json")) if a.reanalyse else []:
            if p.name != "summary.json":
                r = json.loads(p.read_text())
                xp = a.summary / "firefox" / f"{r['id']}.png"
                if not a.no_firefox and (r.get("firefox", {}).get("status") != "ok" or not xp.exists()):
                    r["firefox"] = compat.firefox_shot(r["url"], xp, 7, 90, False)
                run = Run(r["id"], r["url"], [], a.summary, 0)
                run.r = r
                run.analyse()
                p.write_text(json.dumps(r, indent=1, ensure_ascii=False))
        return summary(a.summary)
    a.out.mkdir(parents=True, exist_ok=True)
    (a.out / "firefox").mkdir(exist_ok=True)
    only = set(filter(None, a.only.split(",")))
    todo = [s for s in SITES if not only or s[0] in only]
    warm = warm_profile()
    ports = list(range(PORT, PORT + a.workers))
    lock = threading.Lock()

    def one(entry):
        sid, url, scen = entry
        with lock:
            port = ports.pop()
        run = Run(sid, url, scen, a.out, port)

        def ff():
            if not a.no_firefox:
                run.r["firefox"] = compat.firefox_shot(url, a.out / "firefox" / f"{sid}.png", 7, 60, False)
        t = threading.Thread(target=ff)
        t.start()
        try:
            r = run.run(warm, t)
        finally:
            with lock:
                ports.append(port)
        print(f"{sid:16s} " + "; ".join(f"{f['kind']}: {str(f['detail'])[:100]}" for f in r["findings"][:8]), flush=True)

    with ThreadPoolExecutor(a.workers) as ex:
        list(ex.map(one, todo))
    shutil.rmtree(warm, ignore_errors=True)
    summary(a.out)


if __name__ == "__main__":
    main()
