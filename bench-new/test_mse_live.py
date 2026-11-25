#!/usr/bin/env python3
"""E2E (offline): live-style Media Source Extensions playback far from time 0.

The page does what YouTube's live player does: duration set to a large finite value, every
segment appended with a timestampOffset of about 13 hours, currentTime set right after the
initialization segments (before any media data, and 7 ms before the first frame), muted
play(), then a loop that appends the next 6 s as playback reaches the end of what is
buffered and removes what is more than 8 s behind. Checks:
  - the first seek completes (readyState >= 3) and currentTime advances with decoded frames
    for 20 s across the append and remove cycle, without an error;
  - old data is removed (buffered.start moves forward);
  - seeking back 4 s into what is still buffered lands and plays; a seek 60 s ahead completes
    once data is appended there; pause holds for 5 s, long
    enough for the decoders to be released; play rebuilds the pipeline there and resumes.
Before ADR-0038 the appsrc start seek to 0 left every track waiting for data at 0: the
element stayed at readyState 1 with seeking true.

Fixtures: bench/fixtures/mse_v240.mp4 and mse_a.mp4 (see bench/test_mse.py).
"""
import functools, http.server, json, os, shutil, subprocess, sys, tempfile, threading, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
BENCH = HERE.parents[2] / "bench"  # run from wt/<name>/bench-new
sys.path.append(str(BENCH))
import wd

SHELL = Path(os.environ.get("FERRATE_SHELL", HERE.parent / "servo/target/release/servoshell"))
PORT = 7053 + int(os.environ.get("FERRATE_PORT_OFFSET", 0))

PAGE = r"""<!doctype html><body><script>
const BASE = 46790;
const sleep = ms => new Promise(r => setTimeout(r, ms));
const get = async u => new Uint8Array(await (await fetch(u)).arrayBuffer());
const append = (sb, data) => new Promise((res, rej) => {
  sb.addEventListener('updateend', res, {once: true});
  sb.addEventListener('error', () => rej('append error'), {once: true});
  sb.appendBuffer(data);
});
const remove = (sb, a, b) => new Promise(res => { sb.addEventListener('updateend', res, {once: true}); sb.remove(a, b); });
const ranges = r => Array.from({length: r.length}, (_, i) => [+r.start(i).toFixed(2), +r.end(i).toFixed(2)]);
function segments(d) {
  const out = []; let p = 0, init = null, cur = null;
  while (p < d.length) {
    const size = new DataView(d.buffer, d.byteOffset + p).getUint32(0);
    const type = String.fromCharCode(...d.subarray(p + 4, p + 8));
    if (type === 'moov') init = d.subarray(0, p + size);
    if (type === 'moof') cur = p;
    if (type === 'mdat' && cur !== null) { out.push(d.subarray(cur, p + size)); cur = null; }
    p += size;
  }
  return [init, out];
}
async function until(f, ms) {
  const t = performance.now();
  while (!f()) { if (performance.now() - t > ms) return false; await sleep(50); }
  return true;
}
const frames = v => v.getVideoPlaybackQuality().totalVideoFrames;
async function run() {
  const r = {};
  const v = document.createElement('video');
  v.muted = true;
  document.body.appendChild(v);
  const ms = new MediaSource();
  v.src = URL.createObjectURL(ms);
  await new Promise(res => ms.addEventListener('sourceopen', res, {once: true}));
  const vb = ms.addSourceBuffer('video/mp4; codecs="avc1.4d401e"');
  const ab = ms.addSourceBuffer('audio/mp4; codecs="mp4a.40.2"');
  ms.duration = BASE + 3600;
  const [vinit, vsegs] = segments(await get('/fixtures/mse_v240.mp4'));
  const [ainit, asegs] = segments(await get('/fixtures/mse_a.mp4'));
  await append(vb, vinit);
  await append(ab, ainit);
  await until(() => v.readyState >= 1, 5000);
  r.readyStateAfterInit = v.readyState;
  // As YouTube: seek to the live edge before any media data is appended.
  v.currentTime = BASE - 0.007;
  let chunk = 0;
  const next = async () => {
    vb.timestampOffset = ab.timestampOffset = BASE + 6 * chunk++;
    for (const s of vsegs) await append(vb, s);
    for (const s of asegs) await append(ab, s);
  };
  await next();
  r.seeked = await until(() => !v.seeking && v.readyState >= 3, 8000);
  r.afterSeek = [+v.currentTime.toFixed(3), v.readyState, ranges(v.buffered)];
  v.play().catch(e => r.playError = String(e));
  r.started = await until(() => v.currentTime > BASE + 0.5, 8000);
  const t0 = v.currentTime, f0 = frames(v), w0 = performance.now();
  let removed = false, stalls = 0, last = t0;
  while (performance.now() - w0 < 20000) {
    const end = v.buffered.length ? v.buffered.end(v.buffered.length - 1) : 0;
    if (end - v.currentTime < 4) await next();
    if (v.currentTime - BASE > 10) {
      await remove(vb, 0, v.currentTime - 8);
      await remove(ab, 0, v.currentTime - 8);
      removed = true;
    }
    await sleep(1000);
    if (v.currentTime - last < 0.3) stalls++;
    last = v.currentTime;
    if (v.error) break;
  }
  r.advanced = +(v.currentTime - t0).toFixed(2);
  r.frames = frames(v) - f0;
  r.stalls = stalls;
  r.removed = removed;
  r.buffered = ranges(v.buffered);
  const back = v.currentTime - 4;
  v.currentTime = back;
  r.seekBack = await until(() => !v.seeking && v.readyState >= 3, 5000);
  await sleep(1500);
  r.afterSeekBack = [+back.toFixed(2), +v.currentTime.toFixed(2)];
  // Long enough for the decoders to be released (media_decoder_release_timeout_ms=3000):
  // the rebuilt pipeline starts at the paused position, hours from 0.
  v.pause();
  const p0 = v.currentTime;
  await sleep(5000);
  r.pause = [+p0.toFixed(2), +v.currentTime.toFixed(2)];
  v.play();
  await sleep(2000);
  r.resumed = +(v.currentTime - p0).toFixed(2);
  // A seek ahead of what is buffered (a DVR seek) waits for the data appended there.
  const ahead = Math.ceil(v.currentTime) + 60;
  v.currentTime = ahead + 0.5;
  await sleep(300);
  vb.timestampOffset = ab.timestampOffset = ahead;
  const w1 = performance.now();
  for (const s of vsegs) await append(vb, s);
  for (const s of asegs) await append(ab, s);
  r.seekAhead = await until(() => !v.seeking, 5000);
  r.seekAheadMs = Math.round(performance.now() - w1);
  const a0 = v.currentTime;
  await sleep(1500);
  r.afterSeekAhead = [+(ahead + 0.5).toFixed(2), +a0.toFixed(2), +v.currentTime.toFixed(2)];
  r.error = v.error && v.error.code;
  return r;
}
window.go = () => { window.result = null; run().then(r => window.result = r, e => window.result = {exc: String(e)}); };
</script>"""


class H(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/":
            self.send_response(200)
            self.send_header("Content-Type", "text/html")
            self.end_headers()
            self.wfile.write(PAGE.encode())
        else:
            super().do_GET()

    def log_message(self, *a):
        pass


def main():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(H, directory=str(BENCH)))
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    prof = tempfile.mkdtemp(prefix="mselive-")
    p = subprocess.Popen([str(SHELL), "--config-dir", prof, f"--webdriver={PORT}",
                          "--pref", "media_decoder_release_timeout_ms=3000", "about:blank"],
                         stdout=subprocess.DEVNULL, stderr=open(os.environ.get("MSE_LOG", os.devnull), "w"))
    try:
        d = wd.WebDriver(f"http://127.0.0.1:{PORT}")
        d.get(f"http://127.0.0.1:{srv.server_port}/")
        d.js("go()")
        r = {"exc": "timeout"}
        for _ in range(120):
            time.sleep(0.5)
            r = d.js("return window.result") or r
            if r.get("exc") != "timeout":
                break
    finally:
        p.kill(); p.wait()
        shutil.rmtree(prof, ignore_errors=True)
    print(json.dumps(r))
    checks = {
        "metadata after the init segments": r.get("readyStateAfterInit") == 1,
        "seek to the live edge completes": bool(r.get("seeked")),
        "playback starts there": bool(r.get("started")) and not r.get("playError"),
        "advances 17+ s in 20 s": r.get("advanced", 0) >= 17 and r.get("stalls", 9) == 0,
        "video frames decoded": r.get("frames", 0) > 300,
        "old data removed": bool(r.get("removed")) and r.get("buffered", [[0]])[0][0] > 46795,
        "seek back within the buffer plays": bool(r.get("seekBack"))
            and r.get("afterSeekBack", [0, 0])[1] > r.get("afterSeekBack", [0, 0])[0] + 1,
        "pause holds, play resumes after the decoders were released": abs(r.get("pause", [0, 1])[1] - r.get("pause", [0, 1])[0]) < 0.1
            and r.get("resumed", 0) > 1,
        "seek ahead of the buffer completes once data is appended there": bool(r.get("seekAhead"))
            and r.get("afterSeekAhead", [0, 0, 0])[2] > r.get("afterSeekAhead", [0, 0, 0])[0] + 0.8,
        "no error": not r.get("error") and not r.get("exc"),
    }
    for name, ok in checks.items():
        print(("PASS " if ok else "FAIL ") + name)
    sys.exit(0 if all(checks.values()) else 1)


if __name__ == "__main__":
    main()
