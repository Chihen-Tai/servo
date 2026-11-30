#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Regression check: the screen shows the scroll offset script reports after Paint scrolled a box by
wheel input and a new display list brought its offset back to 0 (the box's content shrank, then grew).
Paint's scroll offset sampler once kept WebRender's last offset instead. Real wheel events (osinput.py);
the browser window comes to the front for a few seconds.
`FERRATE_SHELL=... python bench-new/check_scroll_offsets.py` exits 1 on failure."""
import base64, http.server, io, sys, threading, time

from PIL import Image

import jank
import osinput
import scrollfeel

PAGE = b"""<!doctype html><body style="margin:0">
<div id=s style="overflow:auto;width:300px;height:200px;margin:50px">
<div id=c style="height:2000px;background:linear-gradient(#f00 0 25%,#0f0 25% 50%,#00f 50% 75%,#000 75%)">
</div></div>"""


def main():
    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(s):
            s.send_response(200)
            s.send_header("Content-Type", "text/html")
            s.end_headers()
            s.wfile.write(PAGE)

        def log_message(s, *a):
            pass
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    b = jank.Ferrate(jank.warm_profile())

    def color():
        im = Image.open(io.BytesIO(base64.b64decode(b.d.cmd("GET", "/screenshot")))).convert("RGB")
        return im.getpixel((int(200 * im.width / jank.W), int(150 * im.width / jank.W)))

    try:
        b.get(f"http://127.0.0.1:{srv.server_port}/")
        time.sleep(1)
        x, y, ow, oh, iw, ih = jank.nav_rect(b)
        scrollfeel.front(b)
        at = (x + (ow - iw) / 2 + 200, y + oh - ih + 150)
        with osinput.Cursor(at):
            for _ in range(30):
                osinput._post(b.proc.pid, at, osinput.PIXEL, -40, continuous=True)
                time.sleep(0.016)
        time.sleep(1)
        scrolled = b.js("return s.scrollTop")
        b.js("c.style.height = '100px'")
        time.sleep(0.5)
        b.js("c.style.height = '2000px'")
        time.sleep(0.5)
        top, shown = b.js("return s.scrollTop"), color()
    finally:
        b.quit()
    ok = scrolled > 0 and top == 0 and shown == (255, 0, 0)
    print(f"wheel scrolled to {scrolled}; after shrink and regrow scrollTop {top}, pixel {shown}:",
          "PASS" if ok else "FAIL (expected scrollTop 0 and the red top of the content)")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
