#!/usr/bin/env python3
"""E2E: Firefox-style tab shortcuts in a real window, driven with System Events key presses
(the terminal running this needs the macOS Accessibility permission): Cmd+Shift+T reopens the last
closed tab in its old place, Cmd+1 / Cmd+9 / Ctrl+Tab / Ctrl+Shift+Tab select tabs, Cmd+T opens a
tab and Cmd+W closes it. The selected tab is read back from the window title."""
import os, http.server, shutil, subprocess, sys, tempfile, threading, time
from collections import Counter
from pathlib import Path
import wd

SHELL = Path(os.environ.get("FERRULE_SHELL", Path(__file__).resolve().parent.parent / "servo/target/release/servoshell"))
PORT = 7023 + int(os.environ.get("FERRULE_PORT_OFFSET", 0))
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


def osa(script):
    return subprocess.run(["osascript", "-e", script], capture_output=True, text=True, timeout=20).stdout.strip()


def press(pid, key, *modifiers):
    using = f" using {{{', '.join(m + ' down' for m in modifiers)}}}" if modifiers else ""
    key = f'key code {key}' if isinstance(key, int) else f'keystroke "{key}"'
    osa(f'tell application "System Events"\nset frontmost of (first process whose unix id is {pid}) to true\n'
        f'{key}{using}\nend tell')
    time.sleep(1.5)


def title(pid):
    return osa(f'tell application "System Events" to get name of front window of (first process whose unix id is {pid})')


def main():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_port}"
    prof = tempfile.mkdtemp(prefix="tabs-")
    p = subprocess.Popen([str(SHELL), "--config-dir", prof, f"--webdriver={PORT}", "about:blank"],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    checks = {}
    # Physical key codes, so that the test does not depend on the keyboard layout.
    TAB, T, W, ONE, NINE = 48, 17, 13, 18, 25
    try:
        d = wd.WebDriver(f"http://127.0.0.1:{PORT}")
        d.get(base + "/a")
        b = d.new_tab()
        d.get(base + "/b")
        d.new_tab()
        d.get(base + "/c")
        d.switch(b)
        d.cmd("DELETE", "/window")
        time.sleep(1)
        before = set(d.handles())
        press(p.pid, T, "command", "shift")
        reopened = set(d.handles()) - before
        checks["Cmd+Shift+T reopens the closed tab"] = title(p.pid).startswith("Page B") and HITS["b"] == 2 \
            and len(reopened) == 1
        press(p.pid, ONE, "command")
        checks["Cmd+1 selects the first tab"] = title(p.pid).startswith("Page A")
        press(p.pid, TAB, "control")
        checks["reopened tab is back in its old place (Ctrl+Tab)"] = title(p.pid).startswith("Page B")
        press(p.pid, NINE, "command")
        checks["Cmd+9 selects the last tab"] = title(p.pid).startswith("Page C")
        press(p.pid, TAB, "control")
        checks["Ctrl+Tab wraps around"] = title(p.pid).startswith("Page A")
        press(p.pid, TAB, "control", "shift")
        checks["Ctrl+Shift+Tab goes back"] = title(p.pid).startswith("Page C")
        count = len(d.handles())
        press(p.pid, T, "command")
        checks["Cmd+T opens a tab"] = len(d.handles()) == count + 1
        press(p.pid, W, "command")
        checks["Cmd+W closes it"] = len(d.handles()) == count
    finally:
        p.kill(); p.wait()
        shutil.rmtree(prof, ignore_errors=True)
    ok = True
    for name, passed in checks.items():
        print(("PASS " if passed else "FAIL ") + name)
        ok &= passed
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
