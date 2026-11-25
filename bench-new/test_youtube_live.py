#!/usr/bin/env python3
"""E2E (network): a YouTube live stream plays.

Finds a stream that is live right now (the channel's /live page, @LofiGirl then @NASA; or
--id), opens its watch page, clicks the player like a user would, and checks:
  - the live badge is shown, no error overlay and no media error;
  - currentTime advances with the wall clock for --seconds (default 75 s) and video frames are
    decoded. Live media starts hours into the timeline, so this covers the start at a large
    timestamp and YouTube's append/remove cycle at the live edge;
  - with --dvr: a seek 60 s back into the DVR window lands and plays on, pause holds the
    position, and play resumes (it reports whether YouTube went back to the live edge).

Usage: FERRATE_SHELL=... FERRATE_PORT_OFFSET=... python test_youtube_live.py [--seconds N] [--dvr]
"""
import argparse, json, os, re, shutil, subprocess, sys, tempfile, time, urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.append(str(HERE.parents[2] / "bench"))  # run from wt/<name>/bench-new
import wd

SHELL = Path(os.environ.get("FERRATE_SHELL", HERE.parent / "servo/target/release/servoshell"))
PORT = 7052 + int(os.environ.get("FERRATE_PORT_OFFSET", 0))
CHANNELS = ("@LofiGirl", "@NASA")

STATE = """
const v = document.querySelector('video.html5-main-video') || document.querySelector('video');
const err = document.querySelector('.ytp-error');
const p = document.getElementById('movie_player');
let stats = null;
try { stats = p && p.getStatsForNerds && p.getStatsForNerds(); } catch (e) {}
const b = v ? v.buffered : null;
return {
  t: v ? v.currentTime : -1, rs: v ? v.readyState : -1, paused: v ? v.paused : null,
  seeking: v ? v.seeking : null,
  frames: v && v.getVideoPlaybackQuality ? v.getVideoPlaybackQuality().totalVideoFrames : -1,
  buffered: b && b.length ? [b.start(0), b.end(b.length - 1)] : null,
  live: !!document.querySelector('.ytp-live'),
  error: err && getComputedStyle(err).display !== 'none' ? err.innerText.slice(0, 120) : null,
  media_error: v && v.error ? v.error.code : null,
  codecs: stats && stats.codecs, state: p && p.getPlayerState ? p.getPlayerState() : null,
};
"""


def live_video_id():
    for channel in CHANNELS:
        req = urllib.request.Request(f"https://www.youtube.com/{channel}/live", headers={"User-Agent": "Mozilla/5.0"})
        try:
            html = urllib.request.urlopen(req, timeout=20).read().decode("utf-8", "replace")
        except OSError:
            continue
        canonical = re.search(r'<link rel="canonical" href="https://www\.youtube\.com/watch\?v=([A-Za-z0-9_-]{11})"', html)
        if canonical and '"isLiveNow":true' in html:
            return canonical.group(1)
    return None


def dvr_enabled(vid):
    req = urllib.request.Request(f"https://www.youtube.com/watch?v={vid}", headers={"User-Agent": "Mozilla/5.0"})
    try:
        return '"isLiveDvrEnabled":true' in urllib.request.urlopen(req, timeout=20).read().decode("utf-8", "replace")
    except OSError:
        return None


def state(d):
    return d.js(STATE) or {}


def click_player(d):
    x, y = d.js("const e = document.getElementById('movie_player') || document.querySelector('video');"
                "const b = e.getBoundingClientRect(); return [b.x + b.width / 2, b.y + b.height / 2]")
    d.cmd("POST", "/actions", {"actions": [{"type": "pointer", "id": "m", "parameters": {"pointerType": "mouse"},
                                            "actions": [{"type": "pointerMove", "x": int(x), "y": int(y), "duration": 0},
                                                        {"type": "pointerDown", "button": 0},
                                                        {"type": "pointerUp", "button": 0}]}]})


def wait(d, cond, timeout):
    deadline = time.time() + timeout
    s = state(d)
    while time.time() < deadline and not cond(s):
        time.sleep(0.5)
        s = state(d)
    return s


def panicked(err_path):
    text = Path(err_path).read_text(errors="replace")
    return next((line for line in text.splitlines() if "panicked" in line), None)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--id", help="a live video ID (default: discovered)")
    ap.add_argument("--seconds", type=int, default=75)
    ap.add_argument("--dvr", action="store_true")
    args = ap.parse_args()

    vid = args.id or live_video_id()
    if not vid:
        print("no live stream found on", CHANNELS)
        sys.exit(2)
    print("live video", vid)

    prof = tempfile.mkdtemp(prefix="ytlive-")
    err = tempfile.NamedTemporaryFile(prefix="ytlive-stderr-", suffix=".txt", delete=False)
    p = subprocess.Popen([str(SHELL), "--config-dir", prof, f"--webdriver={PORT}", "--window-size=1400x1000",
                          "about:blank"], stdout=err, stderr=subprocess.STDOUT, env=dict(os.environ, RUST_BACKTRACE="1"))
    checks = {}
    try:
        d = wd.WebDriver(f"http://127.0.0.1:{PORT}")
        d.timeouts(60000)
        d.get(f"https://www.youtube.com/watch?v={vid}")
        s = wait(d, lambda s: s.get("rs", -1) >= 1, 40)
        time.sleep(2)
        # Audible autoplay needs user activation, as in Firefox and Chrome with a new profile.
        if state(d).get("paused"):
            click_player(d)
        s = wait(d, lambda s: (not s.get("paused") and s.get("rs", 0) >= 3) or s.get("error"), 30)
        print("start", json.dumps(s), flush=True)
        checks["live badge shown"] = s.get("live")
        t0, f0, w0 = s.get("t", 0), s.get("frames", 0), time.time()
        rows = []
        while time.time() - w0 < args.seconds:
            time.sleep(5)
            s = state(d)
            rows.append(s)
            print(json.dumps({k: s.get(k) for k in ("t", "rs", "paused", "frames", "buffered", "state")}), flush=True)
            if s.get("error") or s.get("media_error"):
                break
        elapsed = time.time() - w0
        advanced, frames = s.get("t", 0) - t0, s.get("frames", 0) - f0
        print(f"advanced {advanced:.1f} s and {frames} frames in {elapsed:.1f} s; codecs {s.get('codecs')}")
        checks["no error overlay or media error"] = not any(r.get("error") or r.get("media_error") for r in rows)
        checks[f"currentTime advances with the clock for {args.seconds} s"] = (
            elapsed >= args.seconds and advanced >= elapsed - 10)
        checks["video frames decoded (> 15/s)"] = frames > 15 * elapsed
        stalls = [b["t"] - a["t"] for a, b in zip(rows, rows[1:]) if b["t"] - a["t"] < 1]
        checks["no 5 s window without progress"] = not stalls

        if args.dvr:
            dvr = dvr_enabled(vid)
            target = s["t"] - 60
            d.js(f"document.querySelector('video').currentTime = {target}")
            s1 = wait(d, lambda s: not s.get("seeking") and s.get("rs", 0) >= 3 and abs(s["t"] - target) < 5, 30)
            time.sleep(5)
            s2 = state(d)
            print(f"seek back (isLiveDvrEnabled {dvr})", round(target, 2), "->", round(s1["t"], 2), "->",
                  round(s2["t"], 2), flush=True)
            if dvr:
                checks["seek back 60 s into the DVR window lands and plays"] = (
                    abs(s1["t"] - target) < 5 and s1["t"] + 3 < s2["t"] < s1["t"] + 10)
            else:
                # Without DVR YouTube puts the playhead back at the live edge.
                checks["seek back without DVR returns to the live edge and plays"] = s2["t"] > target + 30
            d.js("document.querySelector('video').pause()")
            time.sleep(1)
            a = state(d)["t"]
            time.sleep(5)
            b = state(d)["t"]
            d.js("document.querySelector('video').play()")
            s3 = wait(d, lambda s: s["t"] > b + 2 and not s.get("paused"), 20)
            time.sleep(3)
            s4 = state(d)
            print(f"pause {a:.2f} -> {b:.2f}; resume {s3['t']:.2f} -> {s4['t']:.2f} "
                  f"(live edge {s4['buffered'] and round(s4['buffered'][1], 2)})", flush=True)
            checks["pause holds the position"] = abs(b - a) < 0.2
            checks["play resumes"] = s4["t"] > b + 2 and not s4.get("paused")
    except Exception as e:
        print(f"session error: {type(e).__name__}: {e}"[:300])
        checks["session completed"] = False
    finally:
        alive = p.poll() is None
        if alive:
            p.kill()
        p.wait()
        err.close()
        checks["process stayed alive"] = alive
        panic = panicked(err.name)
        checks["no panic"] = panic is None
        if panic:
            print("panic:", panic)
        shutil.rmtree(prof, ignore_errors=True)
    for name, ok in checks.items():
        print(("PASS " if ok else "FAIL ") + name)
    if all(checks.values()):
        os.unlink(err.name)
    else:
        print("stderr kept in", err.name)
    sys.exit(0 if all(checks.values()) else 1)


if __name__ == "__main__":
    main()
