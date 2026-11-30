#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Regression check for script and CSS smooth scrolling (ADR-0043), through WebDriver only (no OS
input, so it runs with the screen locked). A Bootstrap-5-style page with `html { scroll-behavior:
smooth }`: an anchor link, a "back to top" button using scrollTo({behavior: 'smooth'}), a nested
smooth scroller, and interruptions by a wheel action, a second scrollTo and an instant scroll.
scrollY is sampled per animation frame in the page. Checks: eased monotonic motion with no jump,
the right end position, scroll events during the motion and one scrollend at the end.
`FERRATE_SHELL=... python bench-new/check_smooth_scroll.py` exits 1 on failure."""

import http.server, os, subprocess, sys, tempfile, threading, time

sys.path.insert(0, os.environ.get("FERRATE_BENCH", "/Applications/codes/browser/bench"))
import wd  # noqa: E402

SHELL = os.environ.get("FERRATE_SHELL", "target/release/servoshell")
PORT = 7090 + int(os.environ.get("FERRATE_PORT_OFFSET", 0))

PAGE = b"""<!doctype html><html><head><style>
html { scroll-behavior: smooth }
body { margin: 0; font: 16px system-ui }
nav { position: fixed; top: 0; left: 0; right: 0; height: 40px; background: #212529 }
nav a { color: #fff; margin: 10px; display: inline-block }
section { height: 1500px; padding-top: 50px; box-sizing: border-box }
#box { overflow: auto; height: 200px; width: 300px; scroll-behavior: smooth }
#back { position: fixed; bottom: 10px; right: 10px }
</style></head><body>
<nav><a id=link href="#features">Features</a><a href="#pricing">Pricing</a></nav>
<section id=home><h1>Home</h1><div id=box><div style="height:3000px">nested</div></div></section>
<section id=features><h2>Features</h2></section>
<section id=pricing><h2>Pricing</h2></section>
<section id=more></section>
<button id=back onclick="window.scrollTo({top: 0, behavior: 'smooth'})">Back to top</button>
<script>
window.rec = (target) => {
  const el = target == 'box' ? document.getElementById('box') : null;
  const pos = () => el ? el.scrollTop : window.scrollY;
  const r = window.recording = {samples: [pos()], scrolls: 0, ends: 0};
  const t = el || window;
  t.onscroll = () => r.scrolls++;
  t.onscrollend = () => r.ends++;
  const tick = () => { r.samples.push(pos()); if (r.samples.length < 150) requestAnimationFrame(tick); };
  requestAnimationFrame(tick);
};
</script></body></html>"""


class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.send_header("Content-Length", str(len(PAGE)))
        self.end_headers()
        self.wfile.write(PAGE)

    def log_message(self, *a):
        pass


def analyse(rec, start, end):
    """Checks on a recording of a smooth scroll from `start` to `end`."""
    s = rec["samples"]
    moving = [b - a for a, b in zip(s, s[1:]) if b != a]
    total = abs(end - start)
    sign = 1 if end >= start else -1
    return {
        "starts at start": abs(s[0] - start) <= 1,
        "ends at end": abs(s[-1] - end) <= 1,
        "monotonic": all(step * sign > 0 for step in moving),
        "animates over >= 8 frames": len(moving) >= 8,
        "no jump (largest step < 30%)": bool(moving) and max(abs(m) for m in moving) < 0.3 * total,
        "eases out (first step > last step)": bool(moving) and abs(moving[0]) > abs(moving[-1]),
        "scroll events during it": rec["scrolls"] >= 3,
        "one scrollend": rec["ends"] == 1,
    }


def main():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    prof = tempfile.mkdtemp(prefix="smooth-")
    p = subprocess.Popen(
        [SHELL, "--config-dir", prof, f"--webdriver={PORT}", "about:blank"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    checks = {}
    try:
        d = wd.WebDriver(f"http://127.0.0.1:{PORT}")
        d.get(f"http://127.0.0.1:{srv.server_port}/")
        time.sleep(1)

        def record(action, target="window", wait=3.0):
            d.js(f"window.rec('{target}')")
            action()
            time.sleep(wait)
            return d.js("return window.recording")

        def click(element_id):
            el = d.cmd("POST", "/element", {"using": "css selector", "value": f"#{element_id}"})
            d.cmd("POST", f"/element/{list(el.values())[0]}/click", {})

        def report(name, rec, results):
            s = rec["samples"]
            print(f"{name}: {len(s)} samples {s[:12]}...{s[-3:]} scrolls={rec['scrolls']} ends={rec['ends']}")
            for k, v in results.items():
                checks[f"{name}: {k}"] = v

        features = d.js("return document.getElementById('features').offsetTop")
        rec = record(lambda: click("link"))
        report("anchor link", rec, analyse(rec, 0, features))
        checks["anchor link: URL fragment"] = d.js("return location.hash") == "#features"

        rec = record(lambda: click("back"))
        report("back to top", rec, analyse(rec, features, 0))

        rec = record(lambda: d.js("document.getElementById('box').scrollTop = 2000"), "box")
        report("nested scroller (scrollTop setter)", rec, analyse(rec, 0, 2000))
        checks["window did not move for the nested scroll"] = d.js("return scrollY") == 0

        rec = record(lambda: d.js("scrollTo({top: 3000, behavior: 'instant'})"), wait=0.5)
        checks["behavior instant jumps"] = set(rec["samples"]) == {0, 3000}
        checks["behavior instant: scrollY is set at once"] = (
            d.js("scrollTo({top: 2000, behavior: 'instant'}); return scrollY") == 2000
        )
        d.js("scrollTo({top: 0, behavior: 'instant'})")
        time.sleep(0.5)

        # A second scrollTo while animating retargets without jumping back.
        def retarget():
            d.js("scrollTo({top: 4000, behavior: 'smooth'})")
            time.sleep(0.12)
            d.js("window.retargetFrom = scrollY; scrollTo({top: 1000, behavior: 'smooth'})")

        rec = record(retarget, wait=3.5)
        s = rec["samples"]
        peak = max(s)
        i = s.index(peak)
        print(f"retarget: from {d.js('return window.retargetFrom')} peak {peak} samples {s[:30]}... end {s[-1]}")
        steps = [b - a for a, b in zip(s, s[1:])]
        checks["retarget: ends at the new target"] = s[-1] == 1000
        checks["retarget: rises, then falls monotonically"] = all(x >= 0 for x in steps[:i]) and all(
            x <= 0 for x in steps[i:]
        )
        checks["retarget: no jump (largest step < 400)"] = max(abs(x) for x in steps) < 400
        checks["retarget: one scrollend"] = rec["ends"] == 1

        # A wheel action while animating stops the animation where it is.
        d.js("scrollTo({top: 0, behavior: 'instant'})")
        time.sleep(0.5)

        def wheel():
            d.js("scrollTo({top: 6000, behavior: 'smooth'})")
            time.sleep(0.1)
            d.js("window.wheelFrom = scrollY")
            d.cmd(
                "POST",
                "/actions",
                {
                    "actions": [
                        {
                            "type": "wheel",
                            "id": "w",
                            "actions": [
                                {"type": "scroll", "x": 200, "y": 300, "deltaX": 0, "deltaY": 100, "duration": 0}
                            ],
                        }
                    ]
                },
            )

        rec = record(wheel, wait=3.0)
        s = rec["samples"]
        steps = [b - a for a, b in zip(s, s[1:])]
        frm = d.js("return window.wheelFrom")
        print(f"wheel interrupt: from {frm} samples {s[:30]}... end {s[-1]} scrollends={rec['ends']}")
        checks["wheel interrupt: stops short of the target"] = 0 < s[-1] < 5000
        checks["wheel interrupt: never moves back up"] = all(x >= 0 for x in steps)
        checks["wheel interrupt: settles (last 40 frames still)"] = len(set(s[-40:])) == 1
        checks["wheel interrupt: scrollend fired"] = rec["ends"] >= 1

        # An instant scroll cancels it.
        d.js("scrollTo({top: 0, behavior: 'instant'})")
        time.sleep(0.5)

        def instant():
            d.js("scrollTo({top: 6000, behavior: 'smooth'})")
            time.sleep(0.1)
            d.js("scrollTo({top: 500, behavior: 'instant'})")

        rec = record(instant, wait=2.0)
        s = rec["samples"]
        print(f"instant cancel: samples {s[:20]}... end {s[-1]}")
        checks["instant cancel: stays at the instant position"] = set(s[-60:]) == {500}
    finally:
        try:
            d.quit()
        except Exception:
            pass
        p.terminate()
        p.wait(10)
        srv.shutdown()

    failed = [k for k, v in checks.items() if not v]
    for k, v in checks.items():
        print(("PASS " if v else "FAIL ") + k)
    print(f"{len(checks) - len(failed)}/{len(checks)} passed")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
