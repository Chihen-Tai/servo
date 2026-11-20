#!/usr/bin/env python3
"""E2E: a private window keeps its cookies apart from normal windows, never writes them to the
profile, and is not saved to the session."""
import json, os, http.server, shutil, signal, subprocess, sys, tempfile, threading, time
from pathlib import Path
import wd

SHELL = Path(os.environ.get("FERRULE_SHELL", Path(__file__).resolve().parent.parent / "servo/target/release/servoshell"))
PORT = 7022 + int(os.environ.get("FERRULE_PORT_OFFSET", 0))
COOKIES = {}


class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        COOKIES[self.path] = self.headers.get("Cookie", "")
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        self.wfile.write(b"<!doctype html><title>cookie</title>")

    def log_message(self, *a):
        pass


def main():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_port}"
    prof = tempfile.mkdtemp(prefix="private-")
    p = subprocess.Popen([str(SHELL), "--config-dir", prof, f"--webdriver={PORT}", "--private-window",
                          "--restore-session", "about:blank"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    checks = {}
    try:
        d = wd.WebDriver(f"http://127.0.0.1:{PORT}")
        private = d.handles()[0]
        d.get(base + "/private-1")
        d.js("document.cookie = 'who=private; max-age=3600'")
        normal = d.cmd("POST", "/window/new", {"type": "window"})["handle"]
        d.switch(normal)
        d.get(base + "/normal-1")
        normal_sees = d.js("return document.cookie")
        d.js("document.cookie = 'who=normal; max-age=3600'")
        d.switch(private)
        d.get(base + "/private-2")
        private_sees = d.js("return document.cookie")
        d.switch(normal)
        d.get(base + "/normal-2")
        time.sleep(3)
        p.send_signal(signal.SIGTERM)
        checks["exits on SIGTERM"] = p.wait(timeout=20) == 0
    finally:
        if p.poll() is None:
            p.kill(); p.wait()
    jar = Path(prof, "cookie_jar.json").read_text() if Path(prof, "cookie_jar.json").exists() else ""
    saved = Path(prof, "session.json").read_text() if Path(prof, "session.json").exists() else ""
    shutil.rmtree(prof, ignore_errors=True)
    print(f"normal saw {normal_sees!r}, private saw {private_sees!r}, server cookies {COOKIES}")
    print(f"session.json {saved}")
    checks["normal window does not see private cookie"] = normal_sees == "" and COOKIES["/normal-1"] == ""
    checks["private window does not see normal cookie"] = private_sees == "who=private" and \
        COOKIES["/private-2"] == "who=private"
    checks["normal cookie sent in normal window"] = COOKIES["/normal-2"] == "who=normal"
    checks["private cookie not written to profile"] = "private" not in jar and "normal" in jar
    checks["private window not in session"] = "private-" not in saved and "/normal-2" in saved
    ok = True
    for name, passed in checks.items():
        print(("PASS " if passed else "FAIL ") + name)
        ok &= passed
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
