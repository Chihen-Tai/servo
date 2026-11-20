#!/usr/bin/env python3
"""E2E: a hidden tab's setInterval keeps ticking (throttled) until dom_hidden_freeze_delay_ms,
then stops entirely, and resumes when the tab is shown; document.visibilityState follows the
tab; a frozen tab can still be unloaded. Run from bench/ (needs wd.py)."""
import os, http.server, shutil, subprocess, sys, tempfile, threading, time
from pathlib import Path
import wd

SHELL = Path(os.environ.get("FERRULE_SHELL", Path(__file__).resolve().parent.parent / "servo/target/release/servoshell"))
PORT = 7025 + int(os.environ.get("FERRULE_PORT_OFFSET", 0))
FREEZE_MS = 3000
UNLOAD_S = 10
# Ticks reach the server through fetch, so they can be counted while the tab is hidden.
# The edited input keeps the tab from being unloaded.
TICKER = (b"<!doctype html><title>ticker</title><input id=i><script>window.log=[];let n=0;"
          b"document.addEventListener('visibilitychange',()=>log.push(document.visibilityState));"
          b"setInterval(()=>fetch('/tick?'+(n++)),100);</script>")
PLAIN = b"<!doctype html><title>plain</title><script>window.token=Math.random()</script>"
ticks = []


class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path.startswith("/tick"):
            ticks.append(time.time())
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        self.wfile.write(TICKER if self.path.startswith("/ticker") else PLAIN)

    def log_message(self, *a):
        pass


def between(t0, t1):
    return sum(t0 <= t < t1 for t in ticks)


def main():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_port}"
    prof = tempfile.mkdtemp(prefix="freeze-")
    p = subprocess.Popen([str(SHELL), "--config-dir", prof, f"--webdriver={PORT}", f"--unload-tabs-after={UNLOAD_S}",
                          "--tab-memory-budget-mb=0", "--pref", f"dom_hidden_freeze_delay_ms={FREEZE_MS}",
                          "about:blank"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        d = wd.WebDriver(f"http://127.0.0.1:{PORT}")
        ticker = d.handles()[0]
        d.get(base + "/ticker")
        d.js("document.getElementById('i').value = 'unsaved'")
        time.sleep(1)
        plain = d.new_tab()
        hidden_at = time.time()
        d.get(base + "/plain")
        token = d.js("return window.token")
        d.new_tab()
        d.get("about:blank")
        time.sleep(UNLOAD_S + 8)
        d.switch(plain)
        time.sleep(2)
        reloaded = d.js("return window.token") != token
        d.switch(ticker)
        shown_at = time.time()
        time.sleep(2)
        log = d.js("return window.log")
        state = d.js("return document.visibilityState")
    finally:
        p.kill(); p.wait()
        shutil.rmtree(prof, ignore_errors=True)
    freeze = FREEZE_MS / 1000
    throttled = between(hidden_at + 0.5, hidden_at + freeze - 0.5)
    frozen = between(hidden_at + freeze + 1, shown_at)
    resumed = between(shown_at + 0.5, shown_at + 2)
    print(f"ticks: throttled {throttled} in {freeze - 1:.0f}s, frozen {frozen} in {shown_at - hidden_at - freeze - 1:.0f}s, "
          f"after show {resumed} in 1.5s; visibility log {log}, now {state}; frozen tab unloaded={reloaded}")
    checks = {"hidden tab still ticks before the freeze": throttled >= 1,
              "frozen tab does not tick": frozen == 0,
              "shown tab ticks again": resumed >= 5,
              "visibilityState follows the tab": log[:2] == ["hidden", "visible"] and state == "visible",
              "frozen tab can be unloaded": reloaded}
    ok = True
    for name, passed in checks.items():
        print(("PASS " if passed else "FAIL ") + name)
        ok &= passed
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
