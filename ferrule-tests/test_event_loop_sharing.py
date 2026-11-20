#!/usr/bin/env python3
"""E2E: six tabs of one site share one event loop (script thread, or content process with -M)
instead of one each; named window lookup stays within a browsing context group; window.open
keeps its opener; the shared event loop exits when its last tab closes. A/B against
process_model_share_same_site_event_loops=false. With process_model_max_event_loops=2, a
second site joins an existing event loop in single-process mode but not with -M.
Run from bench/ (needs wd.py, bench.py)."""
import socket
import os, http.server, re, shutil, subprocess, sys, tempfile, threading, time
from pathlib import Path
import psutil
import wd
from bench import footprint_mb, tree

SHELL = Path(os.environ.get("FERRULE_SHELL", Path(__file__).resolve().parent.parent / "servo/target/release/servoshell"))
PORT = 7023 + int(os.environ.get("FERRULE_PORT_OFFSET", 0))
TABS = 6


class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        name = self.path.strip("/")
        # A few MB of JS heap per page, like a light real page.
        self.wfile.write(f"<!doctype html><title>page{name}</title><script>window.junk=[];"
                         f"for(let i=0;i<20000;i++)window.junk.push({{i,s:'x'+i}});</script>".encode())

    def log_message(self, *a):
        pass


def script_threads(pid):
    out = subprocess.run(["sample", str(pid), "1"], capture_output=True, text=True).stdout
    return len(set(re.findall(r"Thread_\d+: (Script#\d+)", out)))


def run(base, share, multiprocess):
    prof = tempfile.mkdtemp(prefix="evloop-")
    args = [str(SHELL), "--config-dir", prof, f"--webdriver={PORT}", "--unload-tabs-after=0",
            "--tab-memory-budget-mb=0", "--pref", f"process_model_share_same_site_event_loops={str(share).lower()}"]
    p = subprocess.Popen(args + (["-M"] if multiprocess else []) + ["about:blank"],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    proc = psutil.Process(p.pid)
    count = lambda: len(tree(proc)) - 1 if multiprocess else script_threads(p.pid)
    r = {}
    try:
        d = wd.WebDriver(f"http://127.0.0.1:{PORT}")
        first = d.handles()[0]
        r["start"] = count()
        tabs = []
        for i in range(TABS):
            tabs.append(d.new_tab())
            d.get(f"{base}/{i}")
        d.switch(tabs[0])
        d.js("window.name = 'target0'")
        time.sleep(3)
        r["loaded"] = count()
        # Settled reading: loading spikes the footprint for a few seconds.
        r["footprint"] = min(footprint_mb([q.pid for q in tree(proc)]) for _ in range(3) if not time.sleep(2))
        d.switch(tabs[-1])
        r["named_lookup_leaks"] = d.js("const w = window.open('', 'target0');"
                                       "const leaked = !!w && w.document.title === 'page0';"
                                       "if (w && !leaked) w.close(); return leaked")
        d.switch(tabs[1])
        d.js("window.popup = window.open('/popup')")
        time.sleep(2)
        r["opener_kept"] = d.js("return window.popup.document.title === 'pagepopup' && "
                                "window.popup.opener === window")
        d.js("window.popup.close()")
        for h in tabs:
            d.switch(h)
            d.cmd("DELETE", "/window")
        d.switch(first)
        time.sleep(3)
        r["closed"] = count()
    finally:
        p.kill(); p.wait()
        shutil.rmtree(prof, ignore_errors=True)
    return r


def capped(sites, multiprocess):
    prof = tempfile.mkdtemp(prefix="evloop-cap-")
    p = subprocess.Popen([str(SHELL), "--config-dir", prof, f"--webdriver={PORT}", "--unload-tabs-after=0",
                          "--pref", "process_model_max_event_loops=2"] + (["-M"] if multiprocess else []) +
                         ["about:blank"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        d = wd.WebDriver(f"http://127.0.0.1:{PORT}")
        for site in sites:
            d.new_tab()
            d.get(f"{site}/0")
        time.sleep(2)
        titles_ok = all(d.js("return document.title") == "page0" for h in d.handles()[1:] if not d.switch(h))
        return (len(tree(psutil.Process(p.pid))) - 1 if multiprocess else script_threads(p.pid)), titles_ok
    finally:
        p.kill(); p.wait()
        shutil.rmtree(prof, ignore_errors=True)


class H6(http.server.ThreadingHTTPServer):
    address_family = socket.AF_INET6


def main():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    srv6 = H6(("::1", 0), H)
    for server in (srv, srv6):
        threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_port}"
    sites = [base, f"http://[::1]:{srv6.server_port}"]
    ok = True
    for multiprocess in (False, True):
        unit = "content processes" if multiprocess else "Script threads"
        shared, separate = run(base, True, multiprocess), run(base, False, multiprocess)
        print(f"{'-M' if multiprocess else 'single-process'}: {unit} with {TABS} same-site tabs: "
              f"shared {shared['loaded']} vs separate {separate['loaded']}; footprint "
              f"{shared['footprint']:.0f} vs {separate['footprint']:.0f} MB; "
              f"start {shared['start']} -> after closing {shared['closed']}")
        checks = {
            # One event loop for the site plus one for blank (new tab) documents.
            "same-site tabs share an event loop": shared["loaded"] <= 2 and separate["loaded"] >= TABS,
            "named lookup stays in its group": shared["named_lookup_leaks"] is False,
            "window.open keeps its opener": shared["opener_kept"] is True,
            "event loop exits with its last tab": shared["closed"] <= shared["start"],
        }
        count, titles_ok = capped(sites, multiprocess)
        print(f"  2 sites + blank at a cap of 2 event loops: {count} {unit}")
        # Single-process merges the second site into an existing event loop; -M never does.
        checks["cap merges sites only without -M"] = titles_ok and count == (3 if multiprocess else 2)
        for name, passed in checks.items():
            print(("PASS " if passed else "FAIL ") + name)
            ok &= passed
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
