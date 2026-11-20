#!/usr/bin/env python3
"""E2E: a hidden tab holding ~200 MB of dropped garbage gives it back to the OS: by a shrinking
GC js_mem_gc_hidden_shrink_delay_ms after it is hidden, or when memory pressure is signalled
(servoshell does that first when over --tab-memory-budget-mb). A/B against both disabled.
Run from bench/ (needs wd.py, bench.py)."""
import os, http.server, shutil, subprocess, sys, tempfile, threading, time
from pathlib import Path
import wd
from bench import footprint_mb

SHELL = Path(os.environ.get("FERRULE_SHELL", Path(__file__).resolve().parent.parent / "servo/target/release/servoshell"))
PORT = 7027 + int(os.environ.get("FERRULE_PORT_OFFSET", 0))
PAGE = b"<!doctype html><title>garbage</title><input id=i>"
ALLOCATE = "window.blob=[];for(let i=0;i<200;i++)window.blob.push(new Float64Array(131072).fill(i));"


class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        self.wfile.write(PAGE)

    def log_message(self, *a):
        pass


def run(base, extra_args):
    prof = tempfile.mkdtemp(prefix="shrink-")
    p = subprocess.Popen([str(SHELL), "--config-dir", prof, f"--webdriver={PORT}", "--unload-tabs-after=0",
                          *extra_args, "about:blank"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        d = wd.WebDriver(f"http://127.0.0.1:{PORT}")
        d.get(base + "/")
        # The edited input keeps the tab from being unloaded over the budget.
        d.js("document.getElementById('i').value = 'unsaved'")
        d.js(ALLOCATE)
        d.js("window.blob = null")
        time.sleep(1)
        before = footprint_mb([p.pid])
        d.new_tab()
        d.get("about:blank")
        time.sleep(6)
        after = footprint_mb([p.pid])
    finally:
        p.kill(); p.wait()
        shutil.rmtree(prof, ignore_errors=True)
    return before, after


def main():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_port}"
    off = ["--tab-memory-budget-mb=0", "--pref", "js_mem_gc_hidden_shrink_delay_ms=0"]
    runs = {"disabled": run(base, off),
            "hidden shrink": run(base, ["--tab-memory-budget-mb=0", "--pref", "js_mem_gc_hidden_shrink_delay_ms=3000"]),
            "memory pressure": run(base, ["--tab-memory-budget-mb=1", "--pref", "js_mem_gc_hidden_shrink_delay_ms=0"])}
    ok = True
    for name, (before, after) in runs.items():
        print(f"{name}: footprint {before:.0f} -> {after:.0f} MB")
    for name in ("hidden shrink", "memory pressure"):
        before, after = runs[name]
        passed = before - after > 100
        print(("PASS " if passed else "FAIL ") + f"{name} releases the garbage (>100 MB)")
        ok &= passed
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
