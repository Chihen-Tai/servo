# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Sites and scenarios for sweep.py. Each entry: (id, url, scenarios).

Scenarios: scroll, nav, search, back, menu, media, dwell, note (record only, e.g. bot walls),
yt (YouTube player controls: settings menu, captions, fullscreen), ptt (board -> article, over-18 gate).
Search queries are harmless terms; nothing signs in or submits personal data.
"""
COMMON = ["scroll", "nav", "back", "menu"]

SITES = [
    # Video
    ("yt-home", "https://www.youtube.com/", ["scroll", "search", "menu", "dwell"]),
    ("yt-search", "https://www.youtube.com/results?search_query=lofi", ["scroll", "nav", "back"]),
    ("yt-watch", "https://www.youtube.com/watch?v=jNQXAC9IVRw", ["media", "yt", "scroll"]),
    ("yt-shorts", "https://www.youtube.com/shorts/", ["media"]),
    ("yt-live", "https://www.youtube.com/@LofiGirl/live", ["media", "note"]),
    ("yt-channel", "https://www.youtube.com/@YouTube", COMMON),
    ("yt-playlist", "https://www.youtube.com/playlist?list=PLrAXtmErZgOeiKm4sgNOknGvNjby9efdf", ["scroll", "nav", "back"]),
    ("bili-home", "https://www.bilibili.com/", COMMON + ["search", "dwell"]),
    ("bili-video", "https://www.bilibili.com/video/BV1GJ411x7h7", ["media", "scroll"]),
    ("bili-search", "https://search.bilibili.com/all?keyword=servo", ["scroll", "nav"]),
    ("twitch", "https://www.twitch.tv/", ["media", "scroll", "menu"]),
    ("vimeo", "https://vimeo.com/76979871", ["media", "scroll"]),
    ("netflix", "https://www.netflix.com/tw/", ["scroll", "note"]),
    ("tiktok", "https://www.tiktok.com/explore", ["scroll", "media"]),
    # Search and portals
    ("google", "https://www.google.com/", ["search", "back", "menu"]),
    ("google-images", "https://www.google.com/imghp", ["search"]),
    ("google-maps", "https://www.google.com/maps", ["scroll"]),
    ("google-translate", "https://translate.google.com/", ["menu"]),
    ("bing", "https://www.bing.com/", ["search", "back"]),
    ("ddg", "https://duckduckgo.com/", ["search", "back"]),
    ("yahoo-tw", "https://tw.yahoo.com/", COMMON + ["search"]),
    ("yahoo-news", "https://tw.news.yahoo.com/", COMMON),
    ("yahoo-stock", "https://tw.stock.yahoo.com/", COMMON),
    # Taiwan
    ("ptt-boards", "https://www.ptt.cc/bbs/hotboards.html", ["nav", "back"]),
    ("ptt-gate", "https://www.ptt.cc/bbs/Gossiping/index.html", ["ptt"]),
    ("ptt-article", "https://www.ptt.cc/bbs/movie/index.html", ["ptt"]),
    ("dcard", "https://www.dcard.tw/f", ["scroll", "note"]),
    ("shopee", "https://shopee.tw/", COMMON + ["search"]),
    ("momo", "https://www.momoshop.com.tw/main/Main.jsp", COMMON + ["search"]),
    ("pchome", "https://24h.pchome.com.tw/", COMMON + ["search"]),
    ("ruten", "https://www.ruten.com.tw/", COMMON + ["search"]),
    ("gamer-forum", "https://forum.gamer.com.tw/", COMMON),
    ("gamer-anime", "https://ani.gamer.com.tw/", COMMON),
    ("mobile01", "https://www.mobile01.com/", COMMON),
    ("udn", "https://udn.com/news/index", COMMON),
    ("ltn", "https://www.ltn.com.tw/", COMMON),
    ("ettoday", "https://www.ettoday.net/", COMMON),
    ("104", "https://www.104.com.tw/", COMMON + ["search"]),
    ("591", "https://www.591.com.tw/", COMMON),
    ("books", "https://www.books.com.tw/", COMMON + ["search"]),
    ("cwa", "https://www.cwa.gov.tw/V8/C/", COMMON),
    ("bank-esun", "https://www.esunbank.com/zh-tw/personal", COMMON),
    ("gov-tw", "https://www.gov.tw/", COMMON + ["search"]),
    # Global
    ("wiki-zh", "https://zh.wikipedia.org/wiki/%E8%87%BA%E7%81%A3", ["scroll", "nav", "back", "menu", "dwell"]),
    ("wiki-en-long", "https://en.wikipedia.org/wiki/World_War_II", ["scroll", "nav", "back", "search"]),
    ("github-repo", "https://github.com/servo/servo", COMMON),
    ("github-code", "https://github.com/servo/servo/blob/main/components/servo/lib.rs", ["scroll", "menu"]),
    ("github-issues", "https://github.com/servo/servo/issues", ["scroll", "nav", "back"]),
    ("github-diff", "https://github.com/servo/servo/commit/2c70a27b1", ["scroll"]),
    ("stackoverflow", "https://stackoverflow.com/questions/11227809", ["scroll", "nav", "back"]),
    ("reddit", "https://www.reddit.com/r/programming/", ["scroll", "nav", "back", "dwell"]),
    ("x", "https://x.com/NASA", ["scroll", "note"]),
    ("facebook", "https://www.facebook.com/", ["note"]),
    ("instagram", "https://www.instagram.com/nasa/", ["scroll", "note"]),
    ("linkedin", "https://www.linkedin.com/", ["scroll", "nav"]),
    ("amazon", "https://www.amazon.com/", COMMON + ["search"]),
    ("apple", "https://www.apple.com/", COMMON),
    ("microsoft", "https://www.microsoft.com/en-us", COMMON),
    ("mdn", "https://developer.mozilla.org/en-US/docs/Web/CSS/display", COMMON + ["search"]),
    ("npm", "https://www.npmjs.com/package/react", ["scroll", "nav", "back", "search"]),
    ("python-docs", "https://docs.python.org/3/library/asyncio.html", ["scroll", "nav", "back", "search"]),
    ("rust-docs", "https://doc.rust-lang.org/std/vec/struct.Vec.html", ["scroll", "nav", "back", "search"]),
    ("gdocs", "https://www.google.com/docs/about/", COMMON),
    ("gsheets", "https://www.google.com/sheets/about/", COMMON),
    ("notion", "https://www.notion.com/", COMMON),
    ("figma", "https://www.figma.com/", COMMON),
    ("discord", "https://discord.com/", COMMON),
    ("spotify", "https://open.spotify.com/", ["scroll", "nav"]),
    ("openai", "https://openai.com/", COMMON),
    ("chatgpt", "https://chatgpt.com/", ["note"]),
    ("claude", "https://claude.ai/", ["note"]),
]
