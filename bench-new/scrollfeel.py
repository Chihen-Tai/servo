#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""What a person sees while scrolling: screen-record the content area at 60 fps during real wheel input
and measure, from the pixels, how smoothly the content moves (works the same for Ferrate and Firefox).

`python bench-new/scrollfeel.py [--sites a,b] [--browsers ferrate,firefox] [--shells new=path,base=path]
[--when load|idle] [--reps N] --out results.json`

Per site and browser: fresh profile, navigate, then (`--when load`, default) scroll right after the load
event, when pages still run their startup scripts, or (`idle`) after 5 s. The window is brought to the
front, the cursor put over it (osinput.Cursor, put back after) and three gestures recorded:
  trackpad  a 1500 pt two-finger swipe with momentum (osinput.trackpad, real Quartz events at 120 Hz)
  wheel     6 mouse-wheel notches (line deltas) 120 ms apart
  keys      3 Page Down presses 300 ms apart (WebDriver key actions)
From the recording: `moving` frames (content changed from the previous frame), `hitch_max`: the longest
time the content stood still while the gesture was still going (first to last moving frame), `stalls50` /
`stalls100`: such still runs of 50 / 100 ms or more, `first_move`: recording start to first move (rough
input-to-photon; compare variants only), `blank_max`: the largest share of flat 16x16 blocks in any frame
during the gesture beyond the settled frame after it (checkerboarding, but also areas that are empty on
the page where the gesture started, such as blocked ad slots: on udn that is all of it; jank.py's scroll
`blank` compares the same scroll position), `unexplained`: changed frames that
no vertical shift explains (animations, or another window over ours: check before trusting a run).
Ferrate only, from FERRATE_JANK_LOG: `presents` and `main_max`, the longest main-thread handler.
`focus`: our window stayed frontmost (runs without it are left out of summaries).
`--summarize a.json ...` prints a table of medians. SCROLLFEEL_KEEP=1 keeps the recordings and adds the
per-frame shifts.
"""
import argparse, json, os, subprocess, sys, tempfile, threading, time
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parent))
import jank  # noqa: E402
import osinput  # noqa: E402

SCALE = 2  # Retina: capture pixels per CSS point
FW, FH = 640, 400  # analysed frame size


class Recorder:
    def __init__(self, rect, secs, strip=0, strip_x=0):
        """Record the content area scaled to FW x FH, or with `strip` `strip` screen pixels of it from
        `strip_x` at full vertical resolution, 4 screen pixels to an analysed one horizontally."""
        x, y, ow, oh, iw, ih = rect
        cx, cy = (x + (ow - iw) // 2) * SCALE + strip_x, (y + oh - ih) * SCALE
        self.w, self.h = (strip // 4, ih * SCALE) if strip else (FW, FH)
        crop = f"{strip}:{ih * SCALE}" if strip else f"{iw * SCALE}:{ih * SCALE}"
        flags = ":flags=area" if strip else ""
        self.f = tempfile.mktemp(suffix=".mkv")
        self.p = subprocess.Popen(
            ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-f", "avfoundation", "-framerate", "60",
             "-capture_cursor", "0", "-t", str(secs), "-i", "Capture screen 0:none",
             "-vf", f"crop={crop}:{cx}:{cy},scale={self.w}:{self.h}{flags},format=gray",
             "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-qp", "0",
             "-progress", "pipe:1", "-stats_period", "0.05", self.f],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        self.secs = secs
        # Start the gesture once frames are being captured (avfoundation takes a variable while to start).
        started = threading.Event()

        def watch():
            for line in self.p.stdout:
                if line.startswith("frame=") and int(line[6:]) >= 6:
                    started.set()
            started.set()
        threading.Thread(target=watch, daemon=True).start()
        started.wait(10)

    def frames(self):
        try:
            self.p.wait(timeout=self.secs + 10)
        except subprocess.TimeoutExpired:
            self.p.kill()
            self.p.wait()
        ts = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "v", "-show_entries", "frame=pts_time",
                             "-of", "csv=p=0", self.f], capture_output=True, text=True).stdout.split()
        raw = subprocess.run(["ffmpeg", "-v", "error", "-i", self.f, "-f", "rawvideo", "-pix_fmt", "gray", "-"],
                             capture_output=True).stdout
        if os.environ.get("SCROLLFEEL_KEEP"):
            print("kept", self.f, file=sys.stderr)
        else:
            os.unlink(self.f)
        fr = np.frombuffer(raw, np.uint8).reshape(-1, self.h, self.w).astype(np.int16)
        t = np.array([float(x.split(",")[0]) for x in ts[:len(fr)]]) * 1000
        return t - (t[0] if len(t) else 0), fr


def shift(a, b, maxs=120):
    """Vertical content shift (px, analysed scale) from frame a to b, or None if a and b are the same or
    the image has too little texture to tell."""
    if np.abs(a - b).mean() < 0.3:
        return 0
    lo, hi = 60, FH - 140  # skip fixed headers/footers at the edges
    ref = a[lo:hi]
    if ref.std() < 4:
        return None
    best, err0 = None, np.abs(ref - b[lo:hi]).mean()
    errs = []
    for s in range(0, maxs + 1):  # scrolling down only (avoids aliasing on periodic content)
        if lo - s < 0 or hi - s > FH:
            continue
        errs.append((np.abs(ref - b[lo - s:hi - s]).mean(), s))
    e, s = min(errs)
    if e > 0.7 * err0 and s != 0:
        return None  # no shift explains the change (animation, new content)
    best = s
    return best


def flat_share(f):
    h, w = (FH // 8) * 8, (FW // 8) * 8  # 8 px analysed = 16 px on screen
    b = f[:h, :w].reshape(h // 8, 8, w // 8, 8)
    return float((b.std(axis=(1, 3)) < 1.0).mean())


def analyse(t, fr):
    if len(fr) < 3:
        return {"error": "no frames"}
    sh = [shift(fr[i - 1], fr[i]) for i in range(1, len(fr))]
    moving = [i + 1 for i, s in enumerate(sh) if s not in (0,)]
    real = [i + 1 for i, s in enumerate(sh) if s is not None and s != 0]
    if not real:
        return {"moving": 0, "frames": len(fr)}
    a, z = real[0], real[-1]
    # still runs inside the gesture: frames with no change at all (s == 0)
    still, run_start = [], None
    for i in range(a, z + 1):
        s = sh[i - 1]
        if s == 0:
            run_start = i - 1 if run_start is None else run_start
        elif run_start is not None:
            still.append(t[i] - t[run_start] - 16.7)
            run_start = None
    settled = flat_share(fr[min(z + 30, len(fr) - 1)])
    blank = max(flat_share(fr[i]) for i in range(a, z + 1)) - settled
    dist = sum(s for s in sh[a - 1:z] if s) * 2 / SCALE  # analysed px -> CSS px
    unexplained = sum(1 for s in sh[a - 1:z] if s is None)
    return {"frames": len(fr), "moving": len(moving), "unexplained": unexplained, "span": round(float(t[z] - t[a])),
            "first_move": round(float(t[a])), "hitch_max": round(float(max(still, default=0))),
            "stalls50": int(sum(x >= 50 for x in still)), "stalls100": int(sum(x >= 100 for x in still)),
            "blank_max": round(max(blank, 0), 3), "dist": round(float(dist))}


def page_down(b, n=3, gap=0.3):
    for _ in range(n):
        b.actions([{"type": "key", "id": "kbd", "actions": [{"type": "keyDown", "value": "\ue00f"},
                                                          {"type": "keyUp", "value": "\ue00f"}]}])
        time.sleep(gap)


GESTURES = {  # (function of (browser, pid, point), seconds)
    "trackpad": (lambda b, pid, at: osinput.trackpad(pid, at), 1.2),
    "wheel": (lambda b, pid, at: osinput.wheel(pid, at), 0.75),
    "keys": (lambda b, pid, at: page_down(b), 1.0),
}


def front(b):
    """Bring the browser's window in front (other agents' test windows may open over it)."""
    subprocess.run(["osascript", "-e", 'tell application "System Events" to set frontmost of '
                    f'(first process whose unix id is {pid_of(b)}) to true'], capture_output=True)
    time.sleep(0.3)


def frontmost_pid():
    return subprocess.run(["osascript", "-e", 'tell application "System Events" to get unix id of first process '
                           'whose frontmost is true'], capture_output=True, text=True).stdout.strip()


def pid_of(b):
    return b.proc.pid if hasattr(b, "proc") else b.p.pid


def scroll_once(b, rect, gesture):
    fn, secs = gesture
    x, y, ow, oh, iw, ih = rect
    at = (x + ow / 2, y + oh - ih / 2)
    front(b)
    front_before = frontmost_pid()
    rec = Recorder(rect, secs + 1.6)
    t0 = time.time()
    with osinput.Cursor(at):
        fn(b, pid_of(b), at)
    t_rec = rec.frames()
    out = analyse(*t_rec)
    # Another window in front during the recording invalidates it (the user may be at the machine).
    out["focus"] = front_before == frontmost_pid() == str(pid_of(b))
    if os.environ.get("SCROLLFEEL_KEEP"):
        t, fr = t_rec
        out["shifts"] = [shift(fr[i - 1], fr[i]) for i in range(1, len(fr))]
    out["cmd_ms"] = round((time.time() - t0) * 1000)
    if b.name == "ferrate":  # presents (FERRATE_JANK_LOG) while the gesture ran
        ps = sorted(r[1] for r in b.mainlog() if r[0] == "P" and t0 * 1000 <= r[1] <= t0 * 1000 + secs * 1000)
        d = np.diff(ps)
        out["presents"] = len(ps)
        lo, hi = t0 * 1000, t0 * 1000 + secs * 1000
        hs = [(r[0], round(r[2], 1)) for r in b.mainlog() if r[0] in "WUNSGQ" and lo <= r[1] <= hi + 200]
        out["main_max"] = max((h for _, h in hs), default=0)
        if os.environ.get("SCROLLFEEL_KEEP"):
            out["main_slow"] = hs
        if os.environ.get("SCROLLFEEL_KEEP"):
            out["present_gaps"] = [round(float(x), 1) for x in d]
    return out


def run(cls, warm, site, url, when):
    b = cls(warm)
    res = {"browser": cls.name, "site": site, "when": when, "load_avg": jank.load_avg()}
    try:
        try:
            b.get(url)
        except Exception as e:
            res["get_err"] = str(e)[:100]
        if when == "idle":
            time.sleep(5)
        else:
            time.sleep(0.3)
        rect = jank.nav_rect(b)
        for g, gesture in GESTURES.items():
            b.js("scrollTo(0, 0)")
            time.sleep(0.3)
            res[g] = scroll_once(b, rect, gesture)
            res[g]["y"] = b.js("return scrollY")
    except Exception as e:
        res["error"] = f"{type(e).__name__}: {e}"[:300]
    finally:
        res["load_avg_end"] = jank.load_avg()
        b.quit()
    return res


def summarize(paths):
    """Markdown table: per site and variant, medians over repetitions."""
    import statistics
    rows = [r for p in paths for r in json.load(open(p))]
    variants = list(dict.fromkeys(r["variant"] for r in rows))
    cols = [("trackpad", "hitch_max"), ("trackpad", "stalls50"), ("trackpad", "moving_share"),
            ("trackpad", "blank_max"), ("wheel", "hitch_max"), ("wheel", "moving"), ("keys", "moving")]
    print(f"variants: {' / '.join(variants)}; load avg " +
          ", ".join(f"{v} {statistics.median([r['load_avg'] for r in rows if r['variant'] == v])}" for v in variants))
    print("| site | " + " | ".join(f"{g} {k}" for g, k in cols) + " |")
    print("|---" * (len(cols) + 1) + "|")
    for site in dict.fromkeys(r["site"] for r in rows):
        cells = []
        for g, k in cols:
            vals = []
            for v in variants:
                xs = []
                for r in rows:
                    if r["site"] != site or r["variant"] != v or g not in r or "span" not in r[g] or \
                            not r[g].get("focus", True):
                        continue
                    x = r[g]
                    xs.append(round(x["moving"] / max(1, x["span"] / 16.7 + 1), 2) if k == "moving_share" else x[k])
                vals.append(str(statistics.median(xs)) if xs else "–")
            cells.append(" / ".join(vals))
        print(f"| {site} | " + " | ".join(cells) + " |")


def main():
    if sys.argv[1:2] == ["--summarize"]:
        return summarize(sys.argv[2:])
    ap = argparse.ArgumentParser()
    ap.add_argument("--sites", default="local,yt-home,wiki-zh,github,shopee,gamer,udn")
    ap.add_argument("--browsers", default="ferrate,firefox")
    ap.add_argument("--shells", default="")
    ap.add_argument("--when", default="load")
    ap.add_argument("--reps", type=int, default=1)
    ap.add_argument("--out", type=Path, required=True)
    a = ap.parse_args()
    # Keep the display awake: these runs send no HID input, and a display that sleeps (and a screen
    # that then locks) stops windows from being shown, recorded and, in Firefox, painted.
    subprocess.Popen(["caffeinate", "-d", "-w", str(os.getpid())])
    srv = jank.Server()
    jank.SITES.update(local=srv.url, busy=srv.url + "busy", **{"busy-nonpassive": srv.url + "busy-nonpassive"})
    shells = dict(s.split("=", 1) for s in a.shells.split(",") if s) or {"ferrate": jank.SHELL}
    warm = jank.warm_profile() if "ferrate" in a.browsers else None
    variants = []
    for br in a.browsers.split(","):
        variants += [(n, s) for n, s in shells.items()] if br == "ferrate" else [("firefox", None)]
    results = []
    for rep in range(a.reps):
        for site in a.sites.split(","):
            for name, shell in (variants if rep % 2 == 0 else variants[::-1]):
                if shell:
                    jank.SHELL = shell
                cls = jank.Firefox if name == "firefox" else jank.Ferrate
                r = run(cls, warm, site, jank.SITES[site], a.when)
                r.update(variant=name, rep=rep)
                results.append(r)
                print(json.dumps(r, ensure_ascii=False), flush=True)
                a.out.write_text(json.dumps(results, indent=1, ensure_ascii=False))


if __name__ == "__main__":
    main()
