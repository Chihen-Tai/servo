/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

// Reader View page script. The value mappings follow Firefox's AboutReader.sys.mjs.
"use strict";

const data = JSON.parse(document.getElementById("reader-data").textContent || "{}");
const settings = JSON.parse(document.getElementById("reader-settings").textContent || "{}");
const body = document.body;
const container = document.querySelector(".container");

function save(name, value) {
  settings[name] = value;
  fetch(`servo:reader-settings?${name}=${encodeURIComponent(value)}`).catch(() => {});
}

function setFontSize(size) {
  size = Math.min(15, Math.max(1, size));
  const extended = [32, 40, 56, 72, 96, 128];
  const px = size > 9 ? extended[size - 10] : 10 + 2 * size;
  body.style.setProperty("--font-size", px + "px");
  document.querySelector(".text-size-minus-button").disabled = size === 1;
  document.querySelector(".text-size-plus-button").disabled = size === 15;
  return size;
}

function setContentWidth(width) {
  body.style.setProperty("--content-width", 20 + 5 * (width - 1) + "em");
}

function setLineHeight(height) {
  container.style.setProperty("--line-height", 1 + 0.2 * (height - 1) + "em");
}

const darkQuery = matchMedia("(prefers-color-scheme: dark)");
let shownScheme = null;
function setColorScheme(scheme) {
  if (shownScheme) {
    body.classList.remove(shownScheme);
  }
  shownScheme = scheme === "auto" ? (darkQuery.matches ? "dark" : "light") : scheme;
  body.classList.add(shownScheme);
  for (const label of document.querySelectorAll(".color-scheme-buttons > label")) {
    label.toggleAttribute("checked", label.dataset.scheme === scheme);
  }
}
darkQuery.addEventListener("change", () => setColorScheme(settings.color_scheme));

function setFontType(type) {
  body.classList.remove("sans-serif", "serif");
  body.classList.add(type);
}

// Keep only inert markup from the page: Readability already drops scripts, and the page's CSP
// blocks inline script, but nothing here should depend on either.
function sanitize(html) {
  const doc = new DOMParser().parseFromString(html, "text/html");
  doc.querySelectorAll("script, style, link, meta, base, object, embed, iframe, frame, frameset, form, input, button, textarea, select, template").forEach(e => e.remove());
  for (const element of doc.body.querySelectorAll("*")) {
    for (const attribute of [...element.attributes]) {
      const name = attribute.name.toLowerCase();
      const value = attribute.value.trim().toLowerCase();
      if (name.startsWith("on") || name === "style" || name === "srcdoc" ||
          (["href", "src", "action", "formaction", "xlink:href", "poster"].includes(name) &&
           !/^(https?:|data:image\/|#|mailto:)/.test(value))) {
        element.removeAttribute(attribute.name);
      }
    }
  }
  return doc.body;
}

function render() {
  const message = document.querySelector(".reader-message");
  if (data.load) {
    message.textContent = "Loading…";
    location.replace(data.url);
    return;
  }
  const domain = document.querySelector(".reader-domain");
  if (data.url) {
    domain.href = data.url;
    domain.textContent = new URL(data.url).hostname.replace(/^www\./, "");
  }
  if (data.error || typeof data.content !== "string") {
    document.title = "Reader View";
    message.textContent = "Failed to load article from page";
    message.style.display = "block";
    return;
  }
  document.title = data.title || "";
  document.querySelector(".reader-title").textContent = data.title || "";
  document.querySelector(".reader-credits").textContent = data.byline || "";
  if (data.siteName) {
    domain.textContent = data.siteName;
  }
  if (data.length) {
    const fast = Math.ceil(data.length / 1281), slow = Math.ceil(data.length / 987);
    document.querySelector(".reader-estimated-time").textContent =
      fast === slow ? `${fast} minute${fast === 1 ? "" : "s"}` : `${fast}–${slow} minutes`;
  }
  if (data.dir) {
    container.dir = data.dir;
  }
  if (data.lang) {
    container.lang = data.lang;
  }
  const content = document.querySelector(".moz-reader-content");
  content.replaceChildren(...sanitize(data.content).childNodes);
  content.classList.add("reader-show-element");
  body.classList.add("loaded");
}

function setUpControls() {
  let size = setFontSize(settings.font_size);
  document.querySelector(".text-size-minus-button").onclick = () => save("font_size", (size = setFontSize(size - 1)));
  document.querySelector(".text-size-plus-button").onclick = () => save("font_size", (size = setFontSize(size + 1)));

  const width = document.getElementById("content-width-slider");
  width.value = settings.content_width;
  setContentWidth(settings.content_width);
  width.oninput = () => setContentWidth(width.valueAsNumber);
  width.onchange = () => save("content_width", width.valueAsNumber);

  const lines = document.getElementById("line-spacing-slider");
  lines.value = settings.line_height;
  setLineHeight(settings.line_height);
  lines.oninput = () => setLineHeight(lines.valueAsNumber);
  lines.onchange = () => save("line_height", lines.valueAsNumber);

  const font = document.getElementById("font-type-selector");
  font.value = settings.font_type;
  setFontType(settings.font_type);
  font.onchange = () => { setFontType(font.value); save("font_type", font.value); };

  const schemes = document.querySelector(".color-scheme-buttons");
  for (const [scheme, label] of [["auto", "Auto"], ["light", "Light"], ["dark", "Dark"], ["sepia", "Sepia"]]) {
    const button = document.createElement("label");
    button.className = `${scheme}-button`;
    button.dataset.scheme = scheme;
    button.tabIndex = 0;
    button.textContent = label;
    button.onclick = () => { setColorScheme(scheme); save("color_scheme", scheme); };
    schemes.append(button);
  }
  setColorScheme(settings.color_scheme);

  for (const dropdown of document.querySelectorAll(".dropdown")) {
    dropdown.querySelector(".dropdown-toggle").onclick = event => {
      event.stopPropagation();
      const open = !dropdown.classList.contains("open");
      document.querySelectorAll(".dropdown.open").forEach(other => other.classList.remove("open"));
      dropdown.classList.toggle("open", open);
    };
  }
  document.addEventListener("click", event => {
    if (!event.target.closest(".dropdown-popup")) {
      document.querySelectorAll(".dropdown.open").forEach(dropdown => dropdown.classList.remove("open"));
    }
  });
  document.addEventListener("keydown", event => {
    if (event.key === "Escape") {
      document.querySelectorAll(".dropdown.open").forEach(dropdown => dropdown.classList.remove("open"));
    }
  });
  document.querySelector(".close-button").onclick = () => {
    if (data.url) {
      location.href = data.url;
    }
  };
}

setUpControls();
render();
