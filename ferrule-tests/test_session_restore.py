#!/usr/bin/env python3
"""E2E: windows and tabs survive a restart that ends with SIGTERM. Only the selected tab loads on
start; the others keep their saved titles and load when first activated."""
import json, os, http.server, shutil, signal, subprocess, sys, tempfile, threading, time
from collections import Counter
from pathlib import Path
import wd

SHELL = Path(os.environ.get("FERRULE_SHELL", Path(__file__).resolve().parent.parent / "servo/target/release/servoshell"))
PORT = 7021 + int(os.environ.get("FERRULE_PORT_OFFSET", 0))
HITS = Counter()


class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        name = self.path.strip("/")
        HITS[name] += 1
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        self.wfile.write(f"<!doctype html><title>Page {name.upper()}</title><p>{name}".encode())

    def log_message(self, *a):
        pass


def launch(prof):
    return subprocess.Popen([str(SHELL), "--config-dir", prof, f"--webdriver={PORT}", "--restore-session",
                             "about:blank"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def script_threads(pid):
    out = subprocess.run(["sample", str(pid), "1"], capture_output=True, text=True).stdout
    return len({line.split("Script#")[1].split()[0] for line in out.splitlines() if "Script#" in line})


def terminate(p):
    p.send_signal(signal.SIGTERM)
    try:
        return p.wait(timeout=20)
    except subprocess.TimeoutExpired:
        p.kill(); p.wait()
        return "timeout"


def wait_for(predicate, timeout=20):
    deadline = time.time() + timeout
    while time.time() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.3)
    return None


def session(prof):
    return json.loads(Path(prof, "session.json").read_text())


def main():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_port}"
    prof = tempfile.mkdtemp(prefix="session-")
    checks = {}
    try:
        p = launch(prof)
        d = wd.WebDriver(f"http://127.0.0.1:{PORT}")
        first = d.handles()[0]
        d.get(base + "/a")
        b = d.new_tab()
        d.get(base + "/b")
        d.new_tab()
        d.get(base + "/c")
        d.switch(b)
        time.sleep(1)
        threads_before = script_threads(p.pid)
        checks["first run exits on SIGTERM"] = terminate(p) == 0
        saved = session(prof)
        print("saved:", json.dumps(saved))
        window = next(w for w in saved["windows"] if any(t["url"].endswith("/a") for t in w["tabs"]))
        tabs = window["tabs"]
        checks["3 tabs saved in order"] = [t["url"] for t in tabs] == [f"{base}/a", f"{base}/b", f"{base}/c"]
        checks["titles saved"] = [t["title"] for t in tabs] == ["Page A", "Page B", "Page C"]
        checks["selected tab saved"] = window["active"] == 1

        HITS.clear()
        p = launch(prof)
        d = wd.WebDriver(f"http://127.0.0.1:{PORT}")
        time.sleep(3)
        titles = {}
        for h in d.handles():
            d.switch(h)
            titles[h] = d.cmd("GET", "/title")
        threads_after = script_threads(p.pid)
        hits = {k: v for k, v in HITS.items() if k != "favicon.ico"}
        print(f"script threads: 3 tabs loaded {threads_before}, after restore {threads_after}; hits {hits}; "
              f"live tabs {list(titles.values())}")
        checks["selected tab restored"] = "Page B" in titles.values()
        checks["unselected tabs have no WebView"] = not {"Page A", "Page C"} & set(titles.values())
        checks["only the selected tab loaded"] = hits == {"b": 1}
        checks["fewer script threads after restore"] = threads_after < threads_before

        # Closing the selected tab selects the restored tab that takes its place, which loads now.
        # Keep a second live tab, so that WebDriver's session outlives closing the selected one.
        blank = d.new_tab()
        b = next(h for h, t in titles.items() if t == "Page B")
        d.switch(b)
        d.cmd("DELETE", "/window")
        c = wait_for(lambda: [h for h in d.handles() if h not in titles and h != blank])
        d.switch(c[0])
        title_c = wait_for(lambda: d.cmd("GET", "/title") == "Page C" and "Page C")
        checks["restored tab loads when activated"] = title_c == "Page C" and HITS["c"] == 1 and HITS["a"] == 0
        time.sleep(3)
        checks["second run exits on SIGTERM"] = terminate(p) == 0
        saved = session(prof)
        print("saved:", json.dumps(saved))
        window = next(w for w in saved["windows"] if any(t["url"].endswith("/a") for t in w["tabs"]))
        checks["session follows changes, never-loaded tab keeps its title"] = \
            [t["title"] for t in window["tabs"][:2]] == ["Page A", "Page C"] and window["active"] == 1
    finally:
        if p.poll() is None:
            p.kill(); p.wait()
        shutil.rmtree(prof, ignore_errors=True)
    ok = True
    for name, passed in checks.items():
        print(("PASS " if passed else "FAIL ") + name)
        ok &= bool(passed)
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
