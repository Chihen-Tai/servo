#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""PGO training run for SpiderMonkey: train.py <instrumented servoshell> <profraw dir>.

Starts servoshell as an app bundle (a bare binary started from a script is App-Napped), runs
JetStream 2.2 and two iterations of Speedometer 3.1 over WebDriver, then sends SIGTERM so the LLVM
profile runtime writes its .profraw file at exit."""

import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

PORT = 7999
PLIST = """<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleExecutable</key><string>servoshell</string>
<key>CFBundleIdentifier</key><string>org.ferrate.pgo</string><key>CFBundlePackageType</key>
<string>APPL</string></dict></plist>"""
RUNS = [
    (
        "https://browserbench.org/JetStream2.2/",
        "return !!document.querySelector('#status a')",
        "JetStream.start(); return 1",
        "return !!document.querySelector('#result-summary.done')",
    ),
    (
        "https://browserbench.org/Speedometer3.1/?startAutomatically&iterationCount=2",
        "return true",
        None,
        "return !!(window.benchmarkClient && benchmarkClient._hasResults)",
    ),
]


def request(method: str, path: str, body: dict | None = None) -> object:
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(
        f"http://127.0.0.1:{PORT}{path}", data=data, method=method, headers={"Content-Type": "application/json"}
    )
    with urllib.request.urlopen(req, timeout=300) as resp:
        return json.loads(resp.read() or b"{}").get("value")


def main() -> None:
    shell, out = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    out.mkdir(parents=True, exist_ok=True)
    profile = tempfile.mkdtemp(prefix="mozjs-pgo-")
    app = Path(tempfile.mkdtemp(prefix="mozjs-pgo-app-")) / "PGO.app"
    (app / "Contents/MacOS").mkdir(parents=True)
    (app / "Contents/MacOS/servoshell").symlink_to(shell)
    (app / "Contents/MacOS/lib").symlink_to(shell.parent / "lib")
    (app / "Contents/Info.plist").write_text(PLIST)
    subprocess.run(
        [
            "open",
            "-n",
            "-a",
            app,
            "--env",
            f"LLVM_PROFILE_FILE={out}/%p-%m.profraw",
            "--args",
            "--config-dir",
            profile,
            f"--webdriver={PORT}",
            "--window-size=1400x860",
            "about:blank",
        ],
        check=True,
    )
    for _ in range(300):
        try:
            sid = request("POST", "/session", {"capabilities": {}})["sessionId"]
            break
        except OSError:
            time.sleep(0.2)
    pid = int(subprocess.run(["pgrep", "-f", profile], capture_output=True, text=True).stdout.split()[0])

    def js(script: str) -> object:
        try:
            return request("POST", f"/session/{sid}/execute/sync", {"script": script, "args": []})
        except Exception:
            return None

    for url, ready, start, done in RUNS:
        try:
            request("POST", f"/session/{sid}/url", {"url": url})
        except Exception as error:  # Page load timeouts on slow subresources: poll anyway.
            print("navigate:", error)
        deadline = time.time() + 1800
        while not js(ready) and time.time() < deadline:
            time.sleep(2)
        if start:
            js(start)
        while not js(done) and time.time() < deadline:
            time.sleep(5)
        print(url, "done" if time.time() < deadline else "timed out", flush=True)
    os.kill(pid, signal.SIGTERM)
    while subprocess.run(["kill", "-0", str(pid)], capture_output=True).returncode == 0:
        time.sleep(0.5)
    print("profiles:", sorted(p.name for p in out.glob("*.profraw")))


if __name__ == "__main__":
    main()
