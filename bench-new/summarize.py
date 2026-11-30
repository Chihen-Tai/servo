#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Markdown tables from bench-new/jank.py results: `summarize.py a.json [b.json ...] [--label browser=name]`.
Each result file may hold several browsers; `--as name` relabels every Ferrate row of the following
files (for A/B binaries). Medians over repetitions."""
import json, statistics, sys

METRICS = [
    ("FCP", "load.fcp"), ("DCL", "load.dcl"), ("load", "load.load"), ("LCP", "load.lcp"), ("stable", "load.stable"),
    ("idle stall", "idle.script_max"),
    ("scroll 1st", "scroll.first_scroll"), ("rAF>50", "scroll.raf.over50"), ("rAF max", "scroll.raf.max"),
    ("blank", "scroll.blank"),
    ("click", "input.click.frame"), ("key", "input.key.frame"), ("hover", "input.hover.frame"),
    ("new tab", "tabs.new_tab"), ("switch", "tabs.switch"), ("back", "tabs.back"), ("fwd", "tabs.forward"),
]
FERRATE_ONLY = [("UI max", "load.ui.ui_max"), ("UI max scroll", "scroll.ui.ui_max"),
                ("present>50 scroll", "scroll.present.over50"), ("present max scroll", "scroll.present.max"),
                ("in→scroll ev", "scroll.in_first_scroll"), ("in→present", "scroll.in_present"), ("in→scrolled present", "scroll.in_scrolled"), ("in→click frame", "input.click.in_frame"),
                ("in→key frame", "input.key.in_frame"), ("switch present", "tabs.switch_present")]


def get(r, path):
    for k in path.split("."):
        if not isinstance(r, dict) or k not in r:
            return None
        r = r[k]
    return r


def med(xs):
    xs = [y for x in xs for y in (x if isinstance(x, list) else [x]) if isinstance(y, (int, float))]
    return round(statistics.median(xs), 3 if all(abs(x) < 1 for x in xs) else 0) if xs else None


def main():
    rows, label = [], None
    for a in sys.argv[1:]:
        if a.startswith("--as="):
            label = a[5:]
            continue
        for r in json.load(open(a)):
            if label and r["browser"] == "ferrate":
                r["browser"] = label
            rows.append(r)
    browsers = list(dict.fromkeys(r["browser"] for r in rows))
    sites = list(dict.fromkeys(r["site"] for r in rows))
    print("load avg: " + ", ".join(f"{b} {med([r['load_avg'] for r in rows if r['browser'] == b])}" for b in browsers))
    for title, metrics, brs in (("All browsers", METRICS, browsers),
                                ("Ferrate instrumentation", FERRATE_ONLY, [b for b in browsers if b != "firefox"])):
        print(f"\n### {title} (ms; {' / '.join(brs)})\n")
        print("| site | " + " | ".join(m for m, _ in metrics) + " |")
        print("|---" * (len(metrics) + 1) + "|")
        for s in sites:
            cells = []
            for _, path in metrics:
                vals = [med([get(r, path) for r in rows if r["site"] == s and r["browser"] == b]) for b in brs]
                cells.append(" / ".join("–" if v is None else str(v) for v in vals))
            print(f"| {s} | " + " | ".join(cells) + " |")
        errs = [(r["browser"], r["site"], r["error"]) for r in rows if r.get("error")]
    for e in errs:
        print(f"\nerror: {e}")


if __name__ == "__main__":
    main()
