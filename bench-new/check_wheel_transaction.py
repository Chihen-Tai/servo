#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Regression check for wheel gestures over a page with a non-passive wheel listener (Paint's
WheelTransaction): only the first event of a gesture waits for script; the rest scroll at once and
reach script as not cancelable (those sent before script answered the first stay cancelable), unless script canceled the first, which keeps every event of the
gesture from scrolling. Real trackpad events (osinput.py); the window comes to the front briefly.
`FERRATE_SHELL=... python bench-new/check_wheel_transaction.py` exits 1 on failure."""
import http.server, sys, threading, time

import jank
import osinput
import scrollfeel

PAGE = b"""<!doctype html><body style="margin:0">
<div style="height:20000px;background:linear-gradient(#fff,#888)"></div>
<script>
window.log = [];
addEventListener('wheel', e => {
  log.push(e.cancelable);
  if (location.hash == '#prevent') e.preventDefault();
  const t = performance.now(); while (performance.now() - t < 30);  // a busy page
}, {passive: false});
</script>"""


def gesture(b, url):
    b.get(url)
    time.sleep(1)
    x, y, ow, oh, iw, ih = jank.nav_rect(b)
    scrollfeel.front(b)
    at = (x + ow / 2, y + oh - ih / 2)
    with osinput.Cursor(at):
        osinput.trackpad(b.proc.pid, at)
    time.sleep(1.5)
    return b.js("return [scrollY, log]")


def main():
    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(s):
            s.send_response(200)
            s.send_header("Content-Type", "text/html")
            s.end_headers()
            s.wfile.write(PAGE)

        def log_message(s, *a):
            pass
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_port}/"
    b = jank.Ferrate(jank.warm_profile())
    try:
        y_free, log_free = gesture(b, base + "?free")
        y_prevented, log_prevented = gesture(b, base + "?p#prevent")
    finally:
        b.quit()
    checks = {
        "a gesture the page does not cancel scrolls": y_free > 300,
        # Events sent before script answered the first are still cancelable.
        "once script let it scroll, its events are not cancelable":
            log_free[:1] == [True] and sum(log_free) <= 5 and True not in log_free[log_free.index(False):]
            if False in log_free else False,
        "a gesture whose first event the page cancels does not scroll": y_prevented == 0,
        "all its events stay cancelable": len(log_prevented) > 1 and all(log_prevented),
    }
    print(f"free: scrollY {y_free}, {len(log_free)} events; prevented: scrollY {y_prevented}, "
          f"{len(log_prevented)} events")
    for name, ok in checks.items():
        print(("PASS " if ok else "FAIL ") + name)
    sys.exit(0 if all(checks.values()) else 1)


if __name__ == "__main__":
    main()
