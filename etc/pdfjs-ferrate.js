/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// Viewer options for Servo, set before the viewer initializes (pdf.js's documented hook).
// - disableFontFace: Servo's canvas does not draw with fonts added by @font-face rules (and
//   the FontFace API is off by default), so glyphs are drawn as paths instead.
// - viewerCssTheme 1 (light): the icons are drawn as images, not masks tinted by the theme.
// - enableScripting: PDF JavaScript is not supported; the sandbox is not bundled.
// - disablePreferences: the options above must not be overridden by stored viewer preferences.
// The PDF is served from a temporary file that the browser forgets on exit; a viewer restored
// later gets an "expired" response and loads the PDF's own URL (`src`) again.
// - workerPort: an opaque origin (resource:) cannot start a worker from a URL, only from a blob
//   it created, so the worker module is imported from a blob.
// - localStorage throws in an opaque origin; the viewer keeps its view history in memory.
const memoryStorage = new Map();
Object.defineProperty(window, "localStorage", {
  value: {
    getItem: key => memoryStorage.get(key) ?? null,
    setItem: (key, value) => memoryStorage.set(key, String(value)),
    removeItem: key => memoryStorage.delete(key),
  },
});

document.addEventListener("webviewerloaded", () => {
  const options = window.PDFViewerApplicationOptions;
  const worker = new URL("../build/pdf.worker.mjs", location.href).href;
  const module = new Blob([`import ${JSON.stringify(worker)};`], { type: "text/javascript" });
  options.set("workerPort", new Worker(URL.createObjectURL(module), { type: "module" }));
  options.set("disablePreferences", true);
  options.set("disableFontFace", true);
  options.set("viewerCssTheme", 1);
  options.set("enableScripting", false);
  options.set("isOffscreenCanvasSupported", false);
  const params = new URLSearchParams(location.search);
  const source = params.get("src");
  if (source && params.get("file")?.startsWith("resource:///pdfjs-data/")) {
    fetch(params.get("file") + "?check").then(response => {
      if (response.headers.get("content-type") === "application/x-ferrate-expired") {
        location.replace(source);
      }
    }, () => {});
  }
});
