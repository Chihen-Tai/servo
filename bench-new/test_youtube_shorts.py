#!/usr/bin/env python3
"""E2E (network): a YouTube Shorts session with real input.

Opens https://www.youtube.com/shorts/, clicks the player (user activation, as a user would),
then advances with ArrowDown through N Shorts, with a burst of rapid switches in the middle.
For every Short that is shown long enough it checks:
  - the active <video> plays: currentTime advances and video frames are decoded;
  - YouTube does not show its "You're offline" page;
  - the browser process is alive and has not panicked (stderr is captured).
At the end: threads and file descriptors stay bounded (growth over the session), and no
cookie is over 4096 bytes (YouTube writes a ~180 KB `ST-` cookie that browsers ignore; stored,
it made the site's requests fail with 413 and YouTube showed the offline page).

Usage: FERRATE_SHELL=... FERRATE_PORT_OFFSET=... python test_youtube_shorts.py [--shorts N]
"""
import argparse, json, os, shutil, subprocess, sys, tempfile, time
from pathlib import Path
import psutil

HERE = Path(__file__).resolve().parent
sys.path.append(str(HERE.parents[2] / "bench"))  # run from wt/<name>/bench-new
import wd
from bench import thread_names, tree

SHELL = Path(os.environ.get("FERRATE_SHELL", HERE.parent / "servo/target/release/servoshell"))
PORT = 7048 + int(os.environ.get("FERRATE_PORT_OFFSET", 0))
URL = "https://www.youtube.com/shorts/"
ARROW_DOWN = ""
MAX_THREAD_GROWTH = 25
MAX_FD_GROWTH = 30

STATE = """
const r = document.querySelector('ytd-reel-video-renderer[is-active]');
const v = (r && r.querySelector('video')) || document.querySelector('#shorts-player video');
const q = v && v.getVideoPlaybackQuality ? v.getVideoPlaybackQuality() : null;
const txt = document.body ? document.body.innerText : '';
return {url: location.pathname, t: v ? v.currentTime : -1, rs: v ? v.readyState : -1,
  paused: v ? v.paused : null, frames: q ? q.totalVideoFrames : -1, videos: document.querySelectorAll('video').length,
  offline: /You're offline|Connect to the internet|你已離線|連線至網際網路/.test(txt)};
"""


def actions(d, seq):
    d.cmd("POST", "/actions", {"actions": seq})


def arrow_down(d):
    actions(d, [{"type": "key", "id": "kb", "actions": [{"type": "keyDown", "value": ARROW_DOWN},
                                                        {"type": "keyUp", "value": ARROW_DOWN}]}])


def click_player(d):
    x, y = d.js("const e = document.querySelector('ytd-reel-video-renderer[is-active] #shorts-player, #shorts-player');"
                "if (!e) return [innerWidth / 2, innerHeight / 2];"
                "const b = e.getBoundingClientRect(); return [b.x + b.width / 2, b.y + b.height / 2]")
    actions(d, [{"type": "pointer", "id": "m", "parameters": {"pointerType": "mouse"}, "actions": [
        {"type": "pointerMove", "x": int(x), "y": int(y), "duration": 0},
        {"type": "pointerDown", "button": 0}, {"type": "pointerUp", "button": 0}]}])


def resources(proc):
    pids = [p.pid for p in tree(proc)]
    fds = 0
    for pid in pids:
        try:
            fds += psutil.Process(pid).num_fds()
        except psutil.Error:
            pass
    return sum(len(thread_names(pid)) for pid in pids), fds


def panicked(err_path):
    text = Path(err_path).read_text(errors="replace")
    return next((line for line in text.splitlines() if "panicked" in line or "(thread " in line), None)


def advance(d, before):
    """ArrowDown until another Short is shown. Returns the presses it took: the first press
    after load is taken by the focused player and does not move on (Firefox moves on)."""
    for presses in (1, 2):
        arrow_down(d)
        for _ in range(16):
            time.sleep(0.5)
            if (d.js(STATE) or {}).get("url") != before:
                return presses
    return presses


def wait_playing(d, url_before, timeout=20):
    """Waits until a Short other than `url_before` is shown and plays; returns the last state
    and how much currentTime and the frame count advanced over 2 s of playback."""
    deadline = time.time() + timeout
    s = {}
    while time.time() < deadline:
        s = d.js(STATE) or {}
        if s.get("offline"):
            return s, 0, 0
        if s.get("url") != url_before and s.get("t", 0) > 0.3:
            break
        time.sleep(0.5)
    t0, f0 = s.get("t", 0), s.get("frames", 0)
    time.sleep(2)
    s = d.js(STATE) or {}
    return s, s.get("t", 0) - t0, s.get("frames", 0) - f0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--shorts", type=int, default=12)
    args = ap.parse_args()

    prof = tempfile.mkdtemp(prefix="shorts-")
    err = tempfile.NamedTemporaryFile(prefix="shorts-stderr-", suffix=".txt", delete=False)
    env = dict(os.environ, RUST_BACKTRACE="1")
    p = subprocess.Popen([str(SHELL), "--config-dir", prof, f"--webdriver={PORT}", "--window-size=1400x1000",
                          "about:blank"], stdout=err, stderr=subprocess.STDOUT, env=env)
    proc = psutil.Process(p.pid)
    checks, rows = {}, []
    try:
        d = wd.WebDriver(f"http://127.0.0.1:{PORT}")
        d.timeouts(60000)
        d.get(URL)
        for _ in range(30):
            s = d.js(STATE) or {}
            if s.get("rs", -1) >= 1:
                break
            time.sleep(1)
        time.sleep(2)
        click_player(d)
        s, advanced, frames = wait_playing(d, None)
        rows.append({"n": 0, "url": s.get("url"), "advanced": round(advanced, 2), "frames": frames})
        print(json.dumps(rows[-1]), flush=True)
        base = None
        played = int(advanced > 1 and frames > 20)
        for n in range(1, args.shorts + 1):
            if p.poll() is not None:
                break
            if n == args.shorts // 2:
                # Rapid switching: players are created and torn down before they get going.
                for _ in range(5):
                    arrow_down(d)
                    time.sleep(0.3)
            before = (d.js(STATE) or {}).get("url")
            presses = advance(d, before)
            s, advanced, frames = wait_playing(d, before)
            ok = s.get("url") != before and advanced > 1 and frames > 20 and not s.get("offline")
            played += ok
            threads, fds = resources(proc)
            if n == 2:
                base = (threads, fds)
            rows.append({"n": n, "url": s.get("url"), "advanced": round(advanced, 2), "frames": frames,
                         "offline": s.get("offline"), "presses": presses, "videos": s.get("videos"), "threads": threads, "fds": fds,
                         "ok": ok})
            print(json.dumps(rows[-1]), flush=True)
            if s.get("offline"):
                break
        threads, fds = resources(proc)
        cookies = d.cmd("GET", "/cookie") or []
        big = [(c["name"], len(c["name"]) + len(str(c["value"]))) for c in cookies
               if len(c["name"]) + len(str(c["value"])) > 4096]
        checks["every Short played (currentTime advances, frames decoded)"] = played == args.shorts + 1
        checks["no offline page"] = not any(r.get("offline") for r in rows)
        checks["threads bounded"] = base is not None and threads - base[0] <= MAX_THREAD_GROWTH
        checks["fds bounded"] = base is not None and fds - base[1] <= MAX_FD_GROWTH
        checks["no cookie over 4096 bytes"] = not big
        print(f"played {played}/{args.shorts + 1}; threads {base and base[0]} -> {threads}, "
              f"fds {base and base[1]} -> {fds}; big cookies {big}")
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
