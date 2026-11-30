#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""How animated scrolls look on screen (ADR-0040 keys and wheel, ADR-0043 script and anchor scrolls):
screen-record the content area at 60 fps and track the content's position frame by frame, both
directions, so a jump, a stutter at the end or an overshoot shows.

`python bench-new/smoothfeel.py [--browsers ferrate,firefox] [--shells name=path,...] [--reps N] [--url U] --out r.json`

Cases, each from the top of a local page with `html { scroll-behavior: smooth }`:
  key       one Page Down (WebDriver key action)
  notch     one mouse-wheel notch (real Quartz event, osinput.wheel)
  anchor    click a link to an anchor 2400 px down
  scrollto  scrollTo({top: 1500, behavior: 'smooth'})
With --url, the same cases on that page (anchor: a link to the first element with an id 2000-3200 px
down; it is smooth only if the page asks for it), tracked in the middle of the content.
Per case: `steps` (CSS px moved in each refresh while moving, positive = down), `back` (refreshes that
moved up: overshoot or a jump back), `max_step`, `still_max` (longest still run between the first and
last move, ms), `end_steps` (the last 4 steps: a smooth ending decreases), `moved` vs `y` (scrollY after).
"""
import argparse, json, os, subprocess, sys, time
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parent))
import jank  # noqa: E402
import osinput  # noqa: E402
import scrollfeel  # noqa: E402

PAGE = (b"<!doctype html><meta charset=utf-8><title>smooth</title><style>html{scroll-behavior:smooth}"
        b"body{margin:0;font:16px sans-serif}p{margin:0;height:40px;padding:0 8px;line-height:40px}</style>"
        b"<a id=go href='#p60'>go</a>" + b"".join(
            b"<p id=p%d style='background:hsl(%d,60%%,85%%)'>Paragraph %d: the quick brown fox %s</p>"
            % (i, i * 7 % 360, i, b"x" * (i % 37)) for i in range(400)))


STRIP = 640  # screen pixels of the content's left edge recorded at full vertical resolution


def shift_error(a, b, s):
    h = a.shape[0]
    x, y = (a[s:], b[:h - s]) if s >= 0 else (a[:h + s], b[-s:])
    return np.abs(x - y).mean()


def signed_shift(a, b, lo=-120, hi=1000, top=160, bottom=80):
    """Content movement from frame a to b in screen px (positive: content moved up, i.e. scrolled
    down), or None if nothing explains the change. Searched on frames binned 4x vertically, then the
    three best candidates are refined at full resolution, so that the test page's evenly spaced rows
    do not pass for a shift one row off (the 400-line frames of an earlier version matched a
    fractional shift worse than such an alias)."""
    a, b = a[top:a.shape[0] - bottom], b[top:b.shape[0] - bottom]  # fixed headers and footers
    base = np.abs(a - b).mean()
    if base < 0.3:
        return 0
    h = a.shape[0] // 4 * 4
    ca, cb = (f[:h].reshape(h // 4, 4, -1).mean(axis=1) for f in (a, b))
    coarse = [(shift_error(ca, cb, s), s) for s in range(lo // 4, hi // 4 + 1) if abs(s) < h // 4 - 25]
    best = None
    for _, s in sorted(coarse)[:3]:
        for f in range(4 * s - 4, 4 * s + 5):
            e = shift_error(a, b, f)
            if best is None or e < best[0]:
                best = (e, f)
    return best[1] if best[0] < 0.7 * base else None


def analyse(t, fr, css_per_px):
    sh = [signed_shift(fr[i - 1], fr[i]) for i in range(1, len(fr))]
    moving = [i for i, s in enumerate(sh) if s]
    if not moving:
        return {"moved": 0}
    a, z = moving[0], moving[-1]
    steps = [None if s is None else s * css_per_px for s in sh[a:z + 1]]
    still, run = [], 0
    for s in sh[a:z + 1]:
        run = run + 1 if s == 0 else 0
        still.append(run)
    known = [s for s in steps if s is not None]
    return {"steps": steps, "moved": sum(known), "back": sum(1 for s in known if s < 0),
            "unexplained": steps.count(None), "max_step": max(known, default=0),
            "still_max": round(max(still) * 1000 / 60), "end_steps": known[-4:],
            "duration": round(float(t[min(z + 1, len(t) - 1)] - t[a]))}


ANCHOR = """const e = [...document.querySelectorAll('[id]')].find(e => {
  const y = e.getBoundingClientRect().top + scrollY; return y > 2000 && y < 3200; });
if (!e) return false;
const a = document.createElement('a'); a.href = '#' + encodeURIComponent(e.id); document.body.append(a); a.click();
a.remove(); return true;"""


def case(b, rect, name, strip_x=0):
    x, y, ow, oh, iw, ih = rect
    at = (x + ow / 2, y + oh - ih / 2)
    b.js("document.documentElement.style.scrollBehavior='auto'; scrollTo(0, 0);"
         "document.documentElement.style.scrollBehavior=''")
    time.sleep(0.5)
    scrollfeel.front(b)
    before = scrollfeel.frontmost_pid()
    rec = scrollfeel.Recorder(rect, 2.0, strip=STRIP, strip_x=strip_x)
    with osinput.Cursor(at):
        if name == "key":
            scrollfeel.page_down(b, 1)
        elif name == "notch":
            osinput.wheel(scrollfeel.pid_of(b), at, notches=1)
        elif name == "anchor":
            b.js("const go = document.getElementById('go'); if (go) { go.click(); return true; }" + ANCHOR)
        elif name == "scrollto":
            b.js("scrollTo({top: 1500, behavior: 'smooth'})")
    t, fr = rec.frames()
    out = analyse(t, fr, 1 / scrollfeel.SCALE)
    out["focus"] = before == scrollfeel.frontmost_pid() == str(scrollfeel.pid_of(b))
    time.sleep(1)
    out["y"] = b.js("return scrollY")
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--browsers", default="ferrate,firefox")
    ap.add_argument("--shells", default="")
    ap.add_argument("--reps", type=int, default=1)
    ap.add_argument("--url", default="")
    ap.add_argument("--out", type=Path, required=True)
    a = ap.parse_args()
    subprocess.Popen(["caffeinate", "-d", "-w", str(os.getpid())])
    jank.LOCAL_PAGE = PAGE
    srv = jank.Server()
    shells = dict(s.split("=", 1) for s in a.shells.split(",") if s) or {"ferrate": jank.SHELL}
    warm = jank.warm_profile() if "ferrate" in a.browsers else None
    variants = []
    for br in a.browsers.split(","):
        variants += list(shells.items()) if br == "ferrate" else [("firefox", None)]
    results = []
    for rep in range(a.reps):
        for name, shell in (variants if rep % 2 == 0 else variants[::-1]):
            if shell:
                jank.SHELL = shell
            b = (jank.Firefox if name == "firefox" else jank.Ferrate)(warm)
            r = {"variant": name, "rep": rep, "load_avg": jank.load_avg()}
            try:
                b.get(a.url or srv.url)
                time.sleep(4 if a.url else 1)
                rect = jank.nav_rect(b)
                strip_x = (rect[4] * scrollfeel.SCALE - STRIP) // 2 if a.url else 0
                for c in ("key", "notch", "anchor", "scrollto"):
                    r[c] = case(b, rect, c, strip_x)
            except Exception as e:
                r["error"] = f"{type(e).__name__}: {e}"[:300]
            finally:
                b.quit()
            results.append(r)
            print(json.dumps(r), flush=True)
            a.out.write_text(json.dumps(results, indent=1))


if __name__ == "__main__":
    main()
