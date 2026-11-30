#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Copy a pdf.js generic viewer release (`pdfjs-<version>-dist.zip`, unpacked) into
resources/resource_protocol/pdfjs, keeping only what the viewer loads, and adapt it to Servo:

- Servo has no CSS masking, so the toolbar icons (`mask-image` over a background color) are
  turned into plain background images.
- `ferrate.js` is loaded first; it sets the viewer options Servo needs (see that file).

Usage: etc/vendor_pdfjs.py <unpacked dist dir>"""

import re
import shutil
import sys
from pathlib import Path

DEST = Path(__file__).resolve().parent.parent / "resources/resource_protocol/pdfjs"
KEEP = [
    "LICENSE",
    "build/pdf.mjs",
    "build/pdf.worker.mjs",
    "build/pdf.renderer.mjs",
    "web/viewer.html",
    "web/viewer.mjs",
    "web/viewer.css",
    "web/images",
    "web/cmaps",
    "web/standard_fonts",
    "web/iccs",
    "web/locale/locale.json",
    "web/locale/en-US",
    "web/wasm/jbig2.wasm",
    "web/wasm/jbig2_nowasm_fallback.js",
    "web/wasm/openjpeg.wasm",
    "web/wasm/openjpeg_nowasm_fallback.js",
    "web/wasm/qcms_bg.wasm",
    "web/wasm/LICENSE_JBIG2",
    "web/wasm/LICENSE_OPENJPEG",
    "web/wasm/LICENSE_PDFJS_JBIG2",
    "web/wasm/LICENSE_PDFJS_OPENJPEG",
    "web/wasm/LICENSE_PDFJS_QCMS",
    "web/wasm/LICENSE_QCMS",
]


def unmask(css: str) -> str:
    """Draw mask images as background images instead. The masks are icons cut out of a
    themed background color on `::before`/`::after`, so those colors are dropped."""
    stack = [[]]
    for token in re.split(r"([{}])", css):
        if token == "{":
            stack[-1].append(token)
            stack.append([])
        elif token == "}":
            body = "".join(stack.pop())
            prelude = re.split(r"[;}]", "".join(stack[-1][:-1]))[-1]
            if re.search(r"(?<![-\w])mask-(image|size|position|repeat)\s*:", body) or (
                "::before" in prelude or "::after" in prelude
            ):
                body = re.sub(r"[ \t]*background-color\s*:\s*var\([^;{}]*;\n?", "", body)
            body = re.sub(r"[ \t]*-webkit-mask-(image|size|position|repeat)\s*:[^;{}]*;\n?", "", body)
            body = re.sub(r"(?<![-\w])mask-(image|size|position|repeat)(\s*:)", r"background-\1\2", body)
            stack[-1].append(body + "}")
        else:
            stack[-1].append(token)
    return "".join(stack[0])


def main(src: Path):
    shutil.rmtree(DEST, ignore_errors=True)
    for path in KEEP:
        (DEST / path).parent.mkdir(parents=True, exist_ok=True)
        if (src / path).is_dir():
            shutil.copytree(src / path, DEST / path)
        else:
            shutil.copy2(src / path, DEST / path)
    # The Liberation fonts are GPL-2.0 (with a font exception); Ferrate ships no GPL code or
    # data. pdf.js then draws non-embedded sans-serif standard fonts with a system font.
    for font in (DEST / "web/standard_fonts").glob("*LIBERATION*"):
        font.unlink()
    for font in (DEST / "web/standard_fonts").glob("*Liberation*"):
        font.unlink()
    css = DEST / "web/viewer.css"
    css.write_text(unmask(css.read_text()))
    html = DEST / "web/viewer.html"
    page = html.read_text()
    anchor = '<script src="../build/pdf.mjs" type="module"></script>'
    assert anchor in page
    page = page.replace(anchor, '<script src="ferrate.js"></script>\n    ' + anchor)
    # The viewer runs at resource:///, an opaque origin, which 'self' does not match.
    csp = re.search(r'http-equiv="Content-Security-Policy"\s+content="([^"]*)"', page)
    assert csp
    page = page.replace(
        csp.group(1),
        csp.group(1).replace("'self'", "resource:").replace("connect-src *", "connect-src resource: *"),
    )
    html.write_text(page)
    locales = DEST / "web/locale/locale.json"
    locales.write_text('{"en-us":"en-US/viewer.ftl"}')
    shutil.copy2(Path(__file__).resolve().parent / "pdfjs-ferrate.js", DEST / "web/ferrate.js")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
