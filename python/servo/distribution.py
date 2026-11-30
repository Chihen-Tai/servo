# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Licence checks and third-party notices for the distributable macOS package (ADR-0047).

`mach package` copies GStreamer and its dependencies out of a conda environment. Every bundled
file is traced back to the conda package that installed it; packaging fails if anything is GPL,
non-free, of unknown origin, or loaded from outside the bundle."""

import glob
import gzip
import hashlib
import html
import json
import os
import re
import subprocess
import tempfile
from typing import Any

Entry = dict[str, Any]

# Libraries that are GPL or non-free whatever conda's metadata says.
DENIED_NAMES = re.compile(
    r"^lib(gst)?(x264|x265|fdk-?aac|faac|faad|dvdread|dvdnav|a52|a52dec|mpeg2|mpeg2dec|mad|dca|"
    r"rubberband|frei0r|readline|history|postproc|vidstab|xvidcore|cdio|sid|resindvd|smbclient)[.\-_]"
)
DENIED_LICENSE = re.compile(r"(?<!L)GPL|non-?free|proprietary|commercial", re.IGNORECASE)
DENIED_FFMPEG_CONFIG = (b"--enable-gpl", b"--enable-nonfree")
ALLOWED_PLUGIN_LICENSES = {"LGPL", "BSD", "MIT/X11", "MPL"}

# Reviewed packages whose conda `license` field is vague, offers a GPL alternative, or differs
# from what the bundled build actually is. The check trusts these instead of the conda field.
LICENSE_OVERRIDES = {
    "ffmpeg": "LGPL-3.0-or-later (configured with --enable-version3, without --enable-gpl or --enable-nonfree)",
    "libfreetype6": "FTL (FreeType is offered under FTL or GPL-2.0-only; Ferrate uses it under FTL)",
    "cairo": "LGPL-2.1-only (offered under LGPL-2.1-only or MPL-1.1)",
    "icu": "Unicode-3.0",
    "svt-av1": "BSD-3-Clause-Clear, with the Alliance for Open Media Patent License 1.0",
    "lame": "LGPL-2.0-or-later",
    "openh264": "BSD-2-Clause (Cisco's H.264 patent licence covers only binaries that Cisco distributes)",
}


def _conda_owners(root: str) -> dict[str, tuple[dict[str, Any], str]]:
    owners = {}
    for meta_path in glob.glob(os.path.join(root, "conda-meta", "*.json")):
        with open(meta_path) as meta_file:
            meta = json.load(meta_file)
        for name in meta.get("files", []):
            if name.startswith("lib/"):
                owners.setdefault(os.path.basename(name), (meta, name))
    return owners


def _licence_files(meta: dict[str, Any], all_metas: list[dict[str, Any]]) -> list[str]:
    def files(m: dict[str, Any]) -> list[str]:
        return sorted(
            glob.glob(os.path.join(m.get("extracted_package_dir", ""), "info", "licenses", "**", "*"), recursive=True)
        )

    found = [f for f in files(meta) if os.path.isfile(f)]
    if found:
        return found
    # Split packages (libfreetype6 from the freetype feedstock) keep the texts in a sibling output.
    feedstock = _about(meta).get("extra", {}).get("remote_url")
    for other in all_metas:
        if feedstock and _about(other).get("extra", {}).get("remote_url") == feedstock:
            found = [f for f in files(other) if os.path.isfile(f)]
            if found:
                return found
    return []


def _about(meta: dict[str, Any]) -> dict[str, Any]:
    path = os.path.join(meta.get("extracted_package_dir", ""), "info", "about.json")
    if not os.path.exists(path):
        return {}
    with open(path) as about_file:
        return json.load(about_file)


def _source_urls(meta: dict[str, Any]) -> list[str]:
    path = os.path.join(meta.get("extracted_package_dir", ""), "info", "recipe", "meta.yaml")
    if not os.path.exists(path):
        return []
    urls, in_source = [], False
    with open(path) as recipe:
        for line in recipe:
            if re.match(r"^\S", line):
                in_source = line.startswith("source:")
            elif in_source:
                match = re.match(r"^\s*-?\s*url:\s*(\S+)", line)
                if match:
                    urls.append(match.group(1))
    return urls


def inventory(lib_dir: str, root: str) -> list[Entry]:
    """One entry per bundled file in `lib_dir`, traced to the conda package in `root` that installed it."""
    owners = _conda_owners(root)
    all_metas = list({id(meta): meta for meta, _ in owners.values()}.values())
    entries = []
    for name in sorted(os.listdir(lib_dir)):
        path = os.path.join(lib_dir, name)
        if name.startswith(".") or not os.path.isfile(path):
            continue
        entry: Entry = {"file": name, "package": None}
        if name in owners:
            meta, conda_path = owners[name]
            about = _about(meta)
            entry.update(
                package=meta["name"],
                version=meta["version"],
                build=meta["build"],
                conda_license=meta.get("license", ""),
                license=LICENSE_OVERRIDES.get(meta["name"], meta.get("license", "")),
                conda_url=meta.get("url", ""),
                home=about.get("home", ""),
                feedstock=about.get("extra", {}).get("remote_url", ""),
                sources=_source_urls(meta),
                licence_files=_licence_files(meta, all_metas),
                original=os.path.join(root, conda_path),
            )
        entries.append(entry)
    return entries


def _gst_plugin_license(root: str, plugin_path: str) -> str | None:
    with tempfile.TemporaryDirectory() as temp:
        env = dict(os.environ, GST_REGISTRY_1_0=os.path.join(temp, "registry.bin"), GST_PLUGIN_SYSTEM_PATH_1_0="")
        output = subprocess.run(
            [os.path.join(root, "bin", "gst-inspect-1.0"), plugin_path], env=env, capture_output=True, text=True
        ).stdout
    match = re.search(r"^\s*License\s+(\S.*)$", output, re.MULTILINE)
    return match.group(1).strip() if match else None


def _load_commands(binary: str) -> list[tuple[str, str]]:
    """(kind, value) for every LC_ID_DYLIB, LC_*LOAD*_DYLIB / LC_REEXPORT_DYLIB and LC_RPATH."""
    output = subprocess.run(["otool", "-l", binary], capture_output=True, text=True, check=True).stdout
    commands, current = [], None
    for line in output.splitlines():
        line = line.strip()
        if line.startswith("cmd "):
            current = line.split()[1]
        elif current and (line.startswith("name ") or line.startswith("path ")):
            commands.append((current, line.split()[1]))
            current = None
    return commands


def _is_macho(path: str) -> bool:
    with open(path, "rb") as f:
        return f.read(4) in (b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe")


def check(entries: list[Entry], macos_dir: str, root: str) -> list[str]:
    """Problems that make the bundle non-distributable; empty if it is fine."""
    lib_dir = os.path.join(macos_dir, "lib")
    bundled = set(os.listdir(lib_dir))
    problems = []
    for entry in entries:
        name, package = entry["file"], entry["package"]
        if DENIED_NAMES.search(name):
            problems.append(f"{name}: GPL or non-free library")
        if package is None:
            problems.append(f"{name}: not installed by any conda package in {root}; licence unknown")
            continue
        if package not in LICENSE_OVERRIDES and DENIED_LICENSE.search(entry["conda_license"]):
            problems.append(f"{name}: conda package {package} is licensed {entry['conda_license']}")
        if not entry["licence_files"]:
            problems.append(f"{name}: conda package {package} ships no licence text")
        if name.startswith(("libav", "libsw")):
            with open(os.path.join(lib_dir, name), "rb") as f:
                data = f.read()
            for flag in DENIED_FFMPEG_CONFIG:
                if flag in data:
                    problems.append(f"{name}: FFmpeg configured with {flag.decode()}")
        if "/gstreamer-1.0/" in entry["original"]:
            licence = _gst_plugin_license(root, entry["original"])
            if licence not in ALLOWED_PLUGIN_LICENSES:
                problems.append(f"{name}: GStreamer plugin licence is {licence}")

    for path in [os.path.join(macos_dir, f) for f in os.listdir(macos_dir)] + [
        os.path.join(lib_dir, f) for f in bundled
    ]:
        if not os.path.isfile(path) or not _is_macho(path):
            continue
        for kind, value in _load_commands(path):
            label = f"{os.path.relpath(path, macos_dir)}: {kind} {value}"
            if kind == "LC_RPATH":
                if not value.startswith(("@executable_path", "@loader_path")):
                    problems.append(f"{label} points outside the bundle")
            elif value.startswith(("/System/Library/", "/usr/lib/")):
                continue
            elif kind == "LC_ID_DYLIB":
                if value.startswith("/"):
                    problems.append(f"{label} is an absolute path")
            elif not re.match(r"^@(executable_path/lib|rpath|loader_path)/[^/]+$", value):
                problems.append(f"{label} is loaded from outside the bundle")
            elif os.path.basename(value) not in bundled:
                problems.append(f"{label} is not in the bundle")
    return problems


def native_notices_html(entries: list[Entry]) -> str:
    """HTML for the bundled native libraries: table plus each distinct licence text once."""
    texts, rows, by_package = {}, [], {}
    for entry in entries:
        if entry["package"]:
            by_package.setdefault(entry["package"], {**entry, "files": []})["files"].append(entry["file"])
    for package, entry in sorted(by_package.items()):
        refs = []
        for path in entry["licence_files"]:
            with open(path, "rb") as f:
                body = f.read().decode("utf-8", "replace")
            key = hashlib.sha1(body.encode()).hexdigest()[:12]
            texts.setdefault(key, (f"{package}: {os.path.basename(path)}", body))
            refs.append(f'<a href="#native-{key}">{html.escape(os.path.basename(path))}</a>')
        links = [f'<a href="{html.escape(u)}">{html.escape(u)}</a>' for u in entry["sources"]]
        if entry["feedstock"]:
            links.append(
                f'build recipe and patches: <a href="{html.escape(entry["feedstock"])}">{html.escape(entry["feedstock"])}</a>'
            )
        if entry["conda_url"]:
            links.append(f'binary: <a href="{html.escape(entry["conda_url"])}">{html.escape(entry["conda_url"])}</a>')
        rows.append(
            "<tr>"
            f"<td>{html.escape(package)}<br><small>{html.escape(', '.join(entry['files']))}</small></td>"
            f"<td>{html.escape(entry['version'])}<br><small>{html.escape(entry['build'])}</small></td>"
            f"<td>{html.escape(entry['license'])}<br>{' '.join(refs)}</td>"
            f"<td><small>{'<br>'.join(links)}</small></td>"
            "</tr>"
        )
    text_html = "".join(
        f'<li class="license"><h4 id="native-{key}">{html.escape(name)}</h4><pre class="license-text">{html.escape(body)}</pre></li>'
        for key, (name, body) in texts.items()
    )
    return (
        "<table><tr><th>Library</th><th>Version</th><th>Licence</th><th>Source</th></tr>"
        + "".join(rows)
        + f'</table><ul class="licenses-list">{text_html}</ul>'
    )


def inventory_text(entries: list[Entry]) -> str:
    lines = ["file\tpackage\tversion\tbuild\tlicense\tconda license"]
    for e in entries:
        lines.append(
            "\t".join(
                [e["file"]] + [str(e.get(k, "")) for k in ("package", "version", "build", "license", "conda_license")]
            )
        )
    return "\n".join(lines) + "\n"


# Third-party code compiled into SpiderMonkey by the mozjs_sys crate (paths inside its `mozjs/`).
MOZJS_LICENCES = [
    "mfbt/double-conversion/LICENSE",
    "modules/fdlibm/src/LICENSE",
    "js/src/irregexp/LICENSE.v8",
    "js/src/xsum/LICENSE",
    "mozglue/static/lz4/LICENSE",
    "third_party/fmt/LICENSE",
    "third_party/function2/LICENSE.txt",
    "third_party/xsimd/LICENSE",
    "third_party/gemmology/LICENSE",
]


def embedded_notices(top_dir: str) -> list[tuple[str, str]]:
    """NOTICE files of Apache-2.0 crates (Apache-2.0 section 4(d)) and licences of the C/C++ code
    that SpiderMonkey embeds, which cargo-about cannot see."""
    metadata = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--locked", "--offline"],
            cwd=top_dir,
            capture_output=True,
            text=True,
            check=True,
        ).stdout
    )
    notices = []
    for package in metadata["packages"]:
        crate_dir = os.path.dirname(package["manifest_path"])
        paths = []
        if "Apache" in (package.get("license") or ""):
            paths = sorted(glob.glob(os.path.join(crate_dir, "NOTICE*")))
        if package["name"] == "mozjs_sys":
            paths += [os.path.join(crate_dir, "mozjs", p) for p in MOZJS_LICENCES]
        for path in paths:
            if os.path.isfile(path):
                with open(path, errors="replace") as f:
                    title = f"{package['name']} {package['version']}: {os.path.relpath(path, crate_dir)}"
                    notices.append((title, f.read()))
    return notices


def write_notices(top_dir: str, resources_dir: str, entries: list[Entry], mpl_text: str) -> None:
    """Generate THIRD-PARTY-NOTICES.html (also served as servo:license / about:license) and LICENSE."""
    rendered = subprocess.run(
        ["cargo", "about", "generate", "--locked", "--offline", "etc/about.hbs"],
        cwd=top_dir,
        capture_output=True,
        text=True,
        check=True,
        env=dict(os.environ, RAYON_NUM_THREADS="3"),
    ).stdout
    with open(os.path.join(top_dir, "LICENSE-CHROMIUM")) as f:
        chromium = f.read()
    notice_html = "".join(
        f'<li class="license"><h4>{html.escape(name)}</h4><pre class="license-text">{html.escape(body)}</pre></li>'
        for name, body in embedded_notices(top_dir)
    )
    with open(os.path.join(top_dir, "etc", "ferrate-notices.html")) as f:
        extra = f.read()
    extra = (
        extra.replace("{{mpl}}", html.escape(mpl_text))
        .replace("{{chromium}}", html.escape(chromium))
        .replace("{{native}}", native_notices_html(entries))
        .replace("{{embedded}}", notice_html)
    )
    marker = "<!-- ferrate:notices -->"
    assert marker in rendered, "etc/about.hbs lost its " + marker
    page = rendered.replace(marker, extra)

    with open(os.path.join(resources_dir, "THIRD-PARTY-NOTICES.html"), "w") as f:
        f.write(page)
    with open(os.path.join(resources_dir, "LICENSE"), "w") as f:
        f.write(mpl_text)
    served = os.path.join(resources_dir, "resource_protocol", "license.html.gz")
    with gzip.GzipFile(served, "wb", 9, mtime=0) as f:
        f.write(page.encode())
