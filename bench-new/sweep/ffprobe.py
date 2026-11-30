#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Firefox side of a sweep finding: load URLs in headless Firefox (Marionette, throwaway profile)
with the same hook-ext installed as a temporary add-on, and print the errors it recorded, so a
Ferrate error can be checked against Firefox before it is called a Ferrate bug.

Usage: python ffprobe.py URL [URL...] [--wait 8] [--js 'return ...']
"""
import argparse, json, shutil, subprocess, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.append(str(HERE.parents[3] / "bench"))
import compat

compat.Marionette.__init__.__defaults__ = (90,)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("urls", nargs="+")
    ap.add_argument("--wait", type=float, default=8)
    ap.add_argument("--js", default="")
    ap.add_argument("--limit", type=int, default=6000)
    a = ap.parse_args()
    prof = tempfile.mkdtemp(prefix="ffprobe-")
    Path(prof, "user.js").write_text(compat.FIREFOX_PREFS + 'user_pref("marionette.port", 0);\n'
                                     'user_pref("extensions.webextensions.restrictedDomains", "");\n')
    p = subprocess.Popen([compat.FIREFOX, "--headless", "--marionette", "-no-remote", "-profile", prof, "about:blank"],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        m = compat.Marionette(prof)
        m.cmd("Addon:Install", {"path": str(HERE / "hook-ext"), "temporary": True})
        m.timeouts(45000)
        for url in a.urls:
            try:
                m.get(url)
            except RuntimeError as e:
                print("load:", e)
            time.sleep(a.wait)
            out = m.js("return {url: location.href, sweep: window.__sweep || 'no hook'" +
                       (f", extra: (() => {{ {a.js} }})()" if a.js else "") + "}")
            print(json.dumps(out, ensure_ascii=False, indent=1)[:a.limit])
    finally:
        compat.kill_tree(p)
        shutil.rmtree(prof, ignore_errors=True)


if __name__ == "__main__":
    main()
