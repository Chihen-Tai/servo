#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Common web features on local pages: each probe runs in Ferrate and in Firefox (Marionette,
headless, throwaway profile), so a failure is only a finding when Firefox passes. Probes that
need input use real WebDriver actions (pointer, wheel, key) in Ferrate.

Usage: FERRATE_SHELL=... FERRATE_PORT_OFFSET=780 python features.py [--only a,b] [--no-firefox]
"""
import argparse, base64, hashlib, http.server, json, os, shutil, struct, subprocess, sys, tempfile, threading, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.append(str(HERE.parents[3] / "bench"))
import compat
from sweep import WD, Hang, W, H

SHELL = os.environ.get("FERRATE_SHELL", str(HERE.parents[1] / "target/release/servoshell"))
PORT = 7650 + int(os.environ.get("FERRATE_PORT_OFFSET", 0))
FONT = "/System/Library/Fonts/Supplemental/Courier New.ttf"

PAGE = r"""<!doctype html><meta charset=utf-8><title>features</title>
<style>
body { margin: 0; font: 16px sans-serif }
#sticky-wrap { height: 300px; overflow: auto } #sticky { position: sticky; top: 0; height: 20px; background: #def }
#grid { display: grid; grid-template-columns: 100px 1fr 50px; width: 400px } #grid > div { height: 10px }
#flex { display: flex; width: 300px } #flex > div { flex: 1; height: 10px } #flex > div:first-child { flex: 2 }
#cols { columns: 3; column-gap: 0; width: 300px } #cols p { margin: 0; height: 20px }
#snap { height: 200px; width: 300px; overflow-y: scroll; scroll-snap-type: y mandatory; position: absolute; left: 600px; top: 0 }
#snap > div { height: 200px; scroll-snap-align: start; border-bottom: 1px solid }
#vert { writing-mode: vertical-rl; font-size: 20px; display: inline-block }
#pe-top { position: absolute; left: 0; top: 400px; width: 100px; height: 100px; pointer-events: none; background: rgba(0,0,255,.2) }
#pe-under { position: absolute; left: 0; top: 400px; width: 100px; height: 100px }
#pe-all-parent { pointer-events: none; position: absolute; left: 150px; top: 400px; width: 100px; height: 100px }
#pe-all { pointer-events: all; width: 100px; height: 100px; background: #fdd }
#drag { position: absolute; left: 300px; top: 400px; width: 60px; height: 60px; background: #cfc }
#drop { position: absolute; left: 450px; top: 400px; width: 100px; height: 100px; background: #ccf }
#ce { position: absolute; left: 0; top: 520px; width: 300px; height: 40px; border: 1px solid }
#txt { position: absolute; left: 320px; top: 520px } #paste { position: absolute; left: 520px; top: 520px }
#fs { position: absolute; left: 700px; top: 520px; width: 80px; height: 40px }
#det { position: absolute; left: 0; top: 580px }
#req { position: absolute; left: 300px; top: 580px }
#file { position: absolute; left: 600px; top: 580px }
@font-face { font-family: SweepFont; src: url(/font.ttf) }
</style>
<div id=sticky-wrap><div id=sticky>sticky</div><div style="height:1000px"></div></div>
<div id=grid><div></div><div></div><div></div></div>
<div id=flex><div></div><div></div></div>
<div id=cols><p>a</p><p>b</p><p>c</p><p>d</p><p>e</p><p>f</p></div>
<div id=snap><div>1</div><div>2</div><div>3</div><div>4</div></div>
<span id=vert>直書文字測試</span>
<div id=pe-under></div><div id=pe-top></div>
<div id=pe-all-parent><div id=pe-all></div></div>
<div id=drag draggable=true>drag</div><div id=drop>drop</div>
<div id=ce contenteditable></div>
<input id=txt value="copy me"><textarea id=paste></textarea>
<button id=fs>fullscreen</button>
<button id=copybtn style="position:absolute;left:800px;top:520px">copy</button><button id=wtbtn style="position:absolute;left:860px;top:520px">writeText</button>
<details id=det><summary id=sum>more</summary>hidden text</details>
<form id=form><input id=req required type=email><button id=sub>submit</button></form>
<input id=file type=file>
<dialog id=dlg><form method=dialog><button value=ok>ok</button></form></dialog>
<script>
window.E = []; window.log = (x) => E.push(x);
for (const t of ['pe-under', 'pe-top', 'pe-all', 'pe-all-parent']) document.getElementById(t).addEventListener('click', () => log('click:' + t));
drag.addEventListener('dragstart', (e) => { e.dataTransfer.setData('text/plain', 'x'); log('dragstart'); });
drop.addEventListener('dragover', (e) => e.preventDefault());
drop.addEventListener('drop', (e) => { e.preventDefault(); log('drop:' + e.dataTransfer.getData('text/plain')); });
det.addEventListener('toggle', () => log('toggle:' + det.open));
form.addEventListener('submit', (e) => { e.preventDefault(); log('submit'); });
req.addEventListener('invalid', () => log('invalid'));
fs.addEventListener('click', () => fs.requestFullscreen().then(() => log('fs:ok'), (e) => log('fs:' + e.name)));
copybtn.addEventListener('click', () => { txt.select(); log('exec-copy:' + document.execCommand('copy')); });
wtbtn.addEventListener('click', () => { if (!navigator.clipboard) return log('wt:missing'); navigator.clipboard.writeText('written ' + Date.now() % 1000).then(() => log('wt:ok'), (e) => log('wt:' + e.name)); });
dlg.addEventListener('close', () => log('dialog-close:' + dlg.returnValue));
dlg.addEventListener('cancel', () => log('dialog-cancel'));
const R = (r) => [Math.round(r.left), Math.round(r.top), Math.round(r.width), Math.round(r.height)];
const box = (id) => R(document.getElementById(id).getBoundingClientRect());
window.P = {
  grid: async () => [...grid.children].map(e => Math.round(e.getBoundingClientRect().width)).join(','),
  flex: async () => [...flex.children].map(e => Math.round(e.getBoundingClientRect().width)).join(','),
  columns: async () => [...cols.children].map(e => Math.round(e.getBoundingClientRect().left)).join(','),
  vertical_text: async () => { const [, , w, h] = box('vert'); return h > w * 2 ? 'vertical' : `horizontal ${w}x${h}`; },
  web_font: async () => { await document.fonts.load('16px SweepFont'); return document.fonts.check('16px SweepFont'); },
  font_status: async () => { await document.fonts.ready; return [...document.fonts].map(f => f.family + ':' + f.status).join(','); },
  fontface_api: async () => { const f = new FontFace('S2', 'url(/font.ttf)'); await f.load(); document.fonts.add(f); return f.status; },
  emoji: async () => { const c = document.createElement('canvas'); const x = c.getContext('2d'); x.font = '32px sans-serif';
    x.fillText('😀', 0, 32); const d = x.getImageData(0, 0, 40, 40).data; let col = 0;
    for (let i = 0; i < d.length; i += 4) if (d[i + 3] && (Math.abs(d[i] - d[i + 1]) > 30 || Math.abs(d[i + 1] - d[i + 2]) > 30)) col++;
    return col > 20 ? 'colour' : `mono/none (${col})`; },
  canvas2d: async () => { const c = document.createElement('canvas'); c.width = c.height = 10; const x = c.getContext('2d');
    x.fillStyle = 'rgb(255,0,0)'; x.fillRect(0, 0, 10, 10); return [...x.getImageData(5, 5, 1, 1).data].join(',') + ' ' + c.toDataURL().slice(0, 22); },
  webgl: async () => { const g = document.createElement('canvas').getContext('webgl'); if (!g) return null;
    g.clearColor(0, 1, 0, 1); g.clear(g.COLOR_BUFFER_BIT); const p = new Uint8Array(4); g.readPixels(0, 0, 1, 1, g.RGBA, g.UNSIGNED_BYTE, p); return p.join(','); },
  webgl2: async () => { const g = document.createElement('canvas').getContext('webgl2'); return g ? g.getParameter(g.VERSION) : null; },
  webaudio: async () => { const o = new OfflineAudioContext(1, 4410, 44100); const s = o.createOscillator(); s.connect(o.destination); s.start();
    const b = await o.startRendering(); return Math.max(...b.getChannelData(0)) > 0.5; },
  websocket: async () => new Promise((ok, no) => { const w = new WebSocket(`ws://${location.host}/ws`);
    w.onopen = () => w.send('ping'); w.onmessage = (e) => ok(e.data); w.onerror = () => no('error'); }),
  eventsource: async () => new Promise((ok, no) => { const s = new EventSource('/sse'); const got = [];
    s.onmessage = (e) => { got.push(e.data); if (got.length === 2) { s.close(); ok(got.join(',')); } }; s.onerror = () => no('error'); }),
  fetch_stream: async () => { const r = await fetch('/stream'); const rd = r.body.getReader(); let n = 0;
    for (;;) { const { done, value } = await rd.read(); if (done) break; n++; } return n > 1 ? `chunks>1` : `chunks=${n}`; },
  fetch_upload_stream: async () => { const body = new ReadableStream({ start(c) { c.enqueue(new TextEncoder().encode('abc')); c.close(); } });
    const r = await fetch('/echo', { method: 'POST', body, duplex: 'half' }); return r.text(); },
  indexeddb: async () => new Promise((ok, no) => { if (!window.indexedDB) return ok('missing'); const q = indexedDB.open('t' + Math.random(), 1);
    q.onupgradeneeded = () => { const s = q.result.createObjectStore('s', { keyPath: 'id' }); s.createIndex('n', 'n'); };
    q.onerror = () => no(String(q.error));
    q.onsuccess = () => { const tx = q.result.transaction('s', 'readwrite'); tx.objectStore('s').put({ id: 1, n: 'a' });
      tx.oncomplete = () => { const g = q.result.transaction('s').objectStore('s').get(1); g.onsuccess = () => ok(g.result && g.result.n); g.onerror = () => no('get'); }; }; }),
  indexeddb_index: async () => new Promise((ok, no) => { if (!window.indexedDB) return ok('missing'); const q = indexedDB.open('i' + Math.random(), 1);
    q.onupgradeneeded = () => { const s = q.result.createObjectStore('s', { keyPath: 'id' }); s.createIndex('n', 'n'); s.put({ id: 1, n: 'a' }); };
    q.onsuccess = () => { try { const g = q.result.transaction('s').objectStore('s').index('n').get('a'); g.onsuccess = () => ok(g.result && g.result.id); g.onerror = () => no('err'); } catch (e) { no(String(e)); } }; }),
  localstorage_quota: async () => { localStorage.clear(); const chunk = 'x'.repeat(1 << 20); let i = 0;
    try { for (; i < 20; i++) localStorage.setItem('k' + i, chunk); return 'no quota at 20 MB'; } catch (e) { localStorage.clear(); return `${e.name} after ${i} MB`; } },
  service_worker: async () => { if (!navigator.serviceWorker) return 'missing'; const r = await navigator.serviceWorker.register('/sw.js'); return r ? 'registered' : 'null'; },
  notification_permission: async () => { if (!window.Notification) return 'missing'; return Notification.permission; },
  geolocation: async () => new Promise((ok) => { if (!navigator.geolocation) return ok('missing');
    navigator.geolocation.getCurrentPosition(() => ok('position'), (e) => ok('error ' + e.code)); setTimeout(() => ok('pending'), 4000); }),
  pip: async () => 'pictureInPictureEnabled' in document ? String(document.pictureInPictureEnabled) : 'missing',
  gamepad: async () => typeof navigator.getGamepads === 'function' ? 'present' : 'missing',
  getusermedia: async () => navigator.mediaDevices && navigator.mediaDevices.getUserMedia ? 'present' : 'missing',
  print: async () => typeof window.print,
  date_inputs: async () => ['date', 'time', 'datetime-local', 'color', 'month', 'week'].map(t => { const i = document.createElement('input'); i.type = t; return i.type === t ? t : t + ':text'; }).join(','),
  date_value: async () => { const i = document.createElement('input'); i.type = 'date'; i.value = '2026-02-30'; const a = i.value; i.value = '2026-02-03';
    return `${JSON.stringify(a)} ${i.valueAsDate && i.valueAsDate.toISOString().slice(0, 10)} ${i.valueAsNumber}`; },
  color_value: async () => { const i = document.createElement('input'); i.type = 'color'; const d = i.value; i.value = '#ABCDEF'; return d + ' ' + i.value; },
  validation: async () => { const i = document.createElement('input'); i.type = 'email'; i.value = 'nope'; return `${i.checkValidity()} ${i.validity.typeMismatch} ${!!i.validationMessage}`; },
  dialog_api: async () => { dlg.showModal(); const m = dlg.open && dlg.matches(':modal'); dlg.close('x'); return `${m} ${dlg.returnValue}`; },
  exec_copy_probe: async () => { try { txt.select(); return document.execCommand('copy'); } catch (e) { return String(e); } },
  clipboard_api: async () => navigator.clipboard ? typeof navigator.clipboard.writeText : 'missing',
  structured_clone: async () => typeof structuredClone === 'function' ? structuredClone(new Map([[1, 2]])).get(1) : 'missing',
  css_has: async () => CSS.supports('selector(:has(a))'),
  css_nesting: async () => { const s = document.createElement('style'); s.textContent = '.nest-a { .nest-b { color: rgb(1, 2, 3) } }'; document.head.append(s);
    const d = document.createElement('div'); d.className = 'nest-a'; d.innerHTML = '<span class=nest-b></span>'; document.body.append(d);
    const c = getComputedStyle(d.firstChild).color; d.remove(); s.remove(); return c; },
  container_queries: async () => CSS.supports('container-type: inline-size'),
  intersection_observer: async () => new Promise((ok) => { const o = new IntersectionObserver((es) => { ok(es[0].isIntersecting); o.disconnect(); }); o.observe(grid); setTimeout(() => ok('no callback'), 3000); }),
  resize_observer: async () => new Promise((ok) => { const o = new ResizeObserver((es) => { ok(Math.round(es[0].contentRect.width)); o.disconnect(); }); o.observe(grid); setTimeout(() => ok('no callback'), 3000); }),
  broadcast_channel: async () => typeof BroadcastChannel,
  compression_stream: async () => typeof CompressionStream,
  web_locks: async () => navigator.locks ? 'present' : 'missing',
  crypto_subtle: async () => { const h = await crypto.subtle.digest('SHA-256', new TextEncoder().encode('a')); return new Uint8Array(h)[0]; },
  intl: async () => new Intl.DateTimeFormat('zh-TW', { dateStyle: 'full', timeZone: 'UTC' }).format(new Date(0)),
  request_idle_callback: async () => typeof requestIdleCallback,
  text_segmenter: async () => typeof Intl.Segmenter,
  scroll_into_view_smooth: async () => typeof Element.prototype.scrollIntoView,
};
</script>
"""

SW = b"self.addEventListener('fetch', () => {});"


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def send(self, body, kind, code=200):
        self.send_response(code)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if self.headers.get("Transfer-Encoding") == "chunked":
            body = b""
            while (n := int(self.rfile.readline().strip() or b"0", 16)):
                body += self.rfile.read(n)
                self.rfile.readline()
            self.rfile.readline()
        else:
            body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.send(body, "text/plain")

    def do_GET(self):
        p = self.path.split("?")[0]
        if p == "/ws":
            key = self.headers["Sec-WebSocket-Key"].encode() + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
            self.send_response(101)
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(key).digest()).decode())
            self.end_headers()
            b1, b2 = self.rfile.read(2)
            n = b2 & 0x7F
            mask = self.rfile.read(4)
            data = bytes(c ^ mask[i % 4] for i, c in enumerate(self.rfile.read(n)))
            self.wfile.write(bytes([0x81, len(data) + 1]) + data + b"!")
            self.wfile.flush()
            time.sleep(1)
            self.close_connection = True
            return
        if p in ("/sse", "/stream"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream" if p == "/sse" else "text/plain")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            for i in range(3):
                chunk = f"data: m{i}\n\n".encode() if p == "/sse" else b"x" * 100
                self.wfile.write(b"%x\r\n%s\r\n" % (len(chunk), chunk))
                self.wfile.flush()
                time.sleep(0.4)
            self.wfile.write(b"0\r\n\r\n")
            self.close_connection = True
            return
        if p == "/font.ttf":
            return self.send(Path(FONT).read_bytes(), "font/ttf")
        if p == "/sw.js":
            return self.send(SW, "text/javascript")
        if p == "/page.html":
            return self.send(PAGE.encode(), "text/html; charset=utf-8")
        self.send(b"not found", "text/plain", 404)


PROBE = ("const [n, done] = arguments; const t = setTimeout(() => done({ok: false, v: 'timeout 8s'}), 8000);"
         "P[n]().then(v => { clearTimeout(t); done({ok: true, v}); }, e => { clearTimeout(t); done({ok: false, v: String(e && e.name ? e.name + ': ' + e.message : e)}); })")


def probes_in(drv, names, async_js):
    out = {}
    for n in names:
        try:
            out[n] = async_js(PROBE, n)
        except Hang as e:
            out[n] = {"ok": False, "v": f"HANG {e}"}
        except Exception as e:
            out[n] = {"ok": False, "v": f"{type(e).__name__}: {e}"[:150]}
    return out


def ferrate_inputs(d):
    """Real-input checks in Ferrate. Returns name -> {ok, v}."""
    js = d.js
    rect = lambda i: js(f"const r = document.getElementById('{i}').getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]")
    res = {}

    def events(clear=True):
        e = js("const e = E.slice(); E.length = 0; return e") if clear else js("return E")
        return e

    events()
    d.click(*rect("pe-top"))
    time.sleep(0.5)
    res["pointer_events_none"] = events()
    d.click(*rect("pe-all"))
    time.sleep(0.5)
    res["pointer_events_all"] = events()
    # HTML drag and drop with a mouse
    (x0, y0), (x1, y1) = rect("drag"), rect("drop")
    d.actions([{"type": "pointer", "id": "m", "parameters": {"pointerType": "mouse"}, "actions": [
        {"type": "pointerMove", "x": int(x0), "y": int(y0)}, {"type": "pointerDown", "button": 0},
        {"type": "pointerMove", "x": int(x0) + 10, "y": int(y0) + 5, "duration": 100},
        {"type": "pointerMove", "x": int(x1), "y": int(y1), "duration": 300},
        {"type": "pointerUp", "button": 0}]}])
    time.sleep(0.5)
    res["drag_and_drop"] = events()
    # contenteditable typing
    d.click(*rect("ce"))
    d.keys("hello 世界")
    time.sleep(0.3)
    res["contenteditable"] = js("return document.getElementById('ce').innerText")
    # clipboard: select, Cmd+C, Cmd+V
    d.click(*rect("txt"))
    cmd = ""
    d.actions([{"type": "key", "id": "k", "actions": [{"type": "keyDown", "value": cmd}, {"type": "keyDown", "value": "a"},
                                                       {"type": "keyUp", "value": "a"}, {"type": "keyDown", "value": "c"},
                                                       {"type": "keyUp", "value": "c"}, {"type": "keyUp", "value": cmd}]}])
    d.click(*rect("paste"))
    d.actions([{"type": "key", "id": "k", "actions": [{"type": "keyDown", "value": cmd}, {"type": "keyDown", "value": "v"},
                                                       {"type": "keyUp", "value": "v"}, {"type": "keyUp", "value": cmd}]}])
    time.sleep(0.5)
    res["clipboard_copy_paste"] = js("return document.getElementById('paste').value")
    # copy buttons: execCommand('copy') and navigator.clipboard.writeText() from a click
    subprocess.run(["pbcopy"], input=b"sentinel")
    d.click(*rect("copybtn"))
    time.sleep(0.5)
    res["exec_command_copy"] = events() + [subprocess.run(["pbpaste"], capture_output=True, text=True).stdout]
    d.click(*rect("wtbtn"))
    time.sleep(0.8)
    res["clipboard_write_text"] = events() + [subprocess.run(["pbpaste"], capture_output=True, text=True).stdout[:8]]
    # details/summary by click
    d.click(*rect("sum"))
    time.sleep(0.5)
    res["details_click"] = [js("return det.open")] + events()
    # form validation: submit an invalid required email with Enter
    d.click(*rect("req"))
    d.keys("nope")
    time.sleep(0.5)
    res["form_validation_enter"] = events()
    # dialog: showModal then Escape
    js("dlg.showModal()")
    time.sleep(0.3)
    d.keys("")
    time.sleep(0.5)
    res["dialog_escape"] = [js("return dlg.open")] + events()
    # file upload with Send Keys on the file input
    tmp = Path(tempfile.mkdtemp()) / "upload.txt"
    tmp.write_text("upload-ok")
    try:
        el = d.cmd("POST", "/element", {"using": "css selector", "value": "#file"})
        eid = next(iter(el.values()))
        d.cmd("POST", f"/element/{eid}/value", {"text": str(tmp)})
        time.sleep(0.5)
        res["file_upload"] = d.cmd("POST", "/execute/async", {"script": "const [done] = arguments; const f = file.files[0]; if (!f) return done('no file');"
                                                               "f.text().then(t => done(f.name + ':' + t))", "args": []})
    except Exception as e:
        res["file_upload"] = f"{type(e).__name__}: {e}"[:150]
    # scroll-snap with the wheel
    sx, sy = rect("snap")
    d.wheel(120, int(sx), int(sy))
    time.sleep(1.5)
    res["scroll_snap"] = js("return snap.scrollTop")
    # sticky after the wheel scroll in its scroller
    d.wheel(300, 100, 150)
    time.sleep(1)
    res["sticky"] = js("return [document.getElementById('sticky-wrap').scrollTop, Math.round(sticky.getBoundingClientRect().top)]")
    # fullscreen from a click
    d.click(*rect("fs"))
    time.sleep(1)
    res["fullscreen_api"] = events() + [js("return !!document.fullscreenElement")]
    d.keys("")
    time.sleep(1)
    res["fullscreen_escape"] = js("return !!document.fullscreenElement")
    expect = {
        "pointer_events_none": lambda v: v == ["click:pe-under"],
        "pointer_events_all": lambda v: v and v[0] == "click:pe-all",
        "drag_and_drop": lambda v: "drop:x" in v,
        "contenteditable": lambda v: v == "hello 世界",
        "clipboard_copy_paste": lambda v: v == "copy me",
        "details_click": lambda v: v[0] is True,
        "exec_command_copy": lambda v: v[-1] == "copy me",
        "clipboard_write_text": lambda v: "wt:ok" in v and v[-1] == "written ",
        "form_validation_enter": lambda v: "invalid" in v and "submit" not in v,
        "dialog_escape": lambda v: v[0] is False,
        "file_upload": lambda v: v == "upload.txt:upload-ok",
        "scroll_snap": lambda v: v in (0, 201),
        "sticky": lambda v: v[0] > 0 and v[1] == 0,
        "fullscreen_api": lambda v: "fs:ok" in v and v[-1] is True,
        "fullscreen_escape": lambda v: v is False,
    }
    return {k: {"ok": bool(expect[k](v)), "v": v} for k, v in res.items()}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--only", default="")
    ap.add_argument("--no-firefox", action="store_true")
    ap.add_argument("--no-input", action="store_true")
    a = ap.parse_args()
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{srv.server_port}/page.html"
    names = [n.strip() for n in PAGE.split("window.P = {")[1].split("\n") if n.strip().endswith("async () =>") or ": async" in n]
    names = [n.split(":")[0].strip() for n in names]
    if a.only:
        names = [n for n in names if n in a.only.split(",")]

    ff = {}
    if not a.no_firefox:
        prof = tempfile.mkdtemp(prefix="features-ff-")
        Path(prof, "user.js").write_text(compat.FIREFOX_PREFS + 'user_pref("marionette.port", 0);\n')
        p = subprocess.Popen([compat.FIREFOX, "--headless", "--marionette", "-no-remote", "-profile", prof, "about:blank"],
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            m = compat.Marionette(prof)
            m.cmd("WebDriver:SetTimeouts", {"script": 10000})
            m.get(url)
            ff = probes_in(m, names, lambda s, n: m.cmd("WebDriver:ExecuteAsyncScript", {"script": s, "args": [n]})["value"])
        finally:
            compat.kill_tree(p)
            shutil.rmtree(prof, ignore_errors=True)

    prof = tempfile.mkdtemp(prefix="features-")
    log = tempfile.NamedTemporaryFile(prefix="features-", suffix=".log", delete=False)
    p = subprocess.Popen([SHELL, "--config-dir", prof, f"--webdriver={PORT}", "--no-restore-session", f"--window-size={W}x{H}", *os.environ.get("FERRATE_ARGS", "").split(), "about:blank"],
                         stdout=log, stderr=subprocess.STDOUT, env=dict(os.environ, RUST_BACKTRACE="1"))
    fe, inputs = {}, {}
    try:
        d = WD(f"http://127.0.0.1:{PORT}", timeout=60)
        d.cmd("POST", "/timeouts", {"script": 10000, "pageLoad": 30000})
        d.nav(url)
        fe = probes_in(d, names, lambda s, n: d.cmd("POST", "/execute/async", {"script": s, "args": [n]}))
        if not a.no_input:
            d.nav(url)
            time.sleep(1)
            inputs = ferrate_inputs(d)
    except Exception as e:
        print("session error:", type(e).__name__, str(e)[:300])
    finally:
        alive = p.poll() is None
        compat.kill_tree(p)
        shutil.rmtree(prof, ignore_errors=True)
    print(f"ferrate alive at end: {alive}; log {log.name}")
    rows = []
    for n in names:
        f, x = fe.get(n, {}), ff.get(n, {})
        same = f.get("v") == x.get("v") and f.get("ok") == x.get("ok")
        rows.append({"name": n, "ferrate": f, "firefox": x, "same": same})
        print(f"{'  ' if same else '!!'} {n:24s} ferrate={json.dumps(f, ensure_ascii=False)[:90]:90s} firefox={json.dumps(x, ensure_ascii=False)[:80]}")
    for n, v in inputs.items():
        print(f"{'  ' if v['ok'] else '!!'} input:{n:18s} {json.dumps(v['v'], ensure_ascii=False)[:150]}")
    out = HERE / "results" / "features.json"
    out.parent.mkdir(exist_ok=True)
    out.write_text(json.dumps({"probes": rows, "inputs": inputs}, indent=1, ensure_ascii=False))


if __name__ == "__main__":
    main()
