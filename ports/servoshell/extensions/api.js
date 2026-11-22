/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// Ferrate's WebExtension API shim. Script evaluates this expression in every extension
// context (extension pages, content-script sandboxes, the add-ons page) and calls it with
// `send` (a native that forwards a string to the embedder's extension host together with an
// engine-filled sender identity), the extension's init JSON and the context kind. It installs
// `chrome` and `browser` and returns the function that receives the host's messages.
//
// Every API call is a JSON request {id, api, args}; the host answers {type: "response"}.
// APIs the host doesn't implement are left undefined so feature detection works.
(function (send, initJson, kind, importScript) {
  "use strict";
  const init = JSON.parse(initJson);
  const g = globalThis;
  const page = kind !== "content";
  let nextId = 1;
  const pending = new Map();
  const events = new Map();
  const ports = new Map();
  let lastError = null;

  const post = (api, args) => send(JSON.stringify({ api, args }));
  function request(api, args) {
    return new Promise((resolve, reject) => {
      const id = nextId++;
      pending.set(id, { resolve, reject });
      send(JSON.stringify({ id, api, args }));
    });
  }

  // Chrome style: a trailing callback gets the result (with runtime.lastError set on
  // failure); without one the call returns a promise, as MV3 and `browser.*` do.
  function fn(api, prepare) {
    return function (...args) {
      let callback = null;
      if (args.length && typeof args[args.length - 1] === "function") callback = args.pop();
      if (prepare) args = prepare(...args);
      const promise = request(api, args);
      if (!callback) return promise;
      promise.then(
        (value) => callback(value),
        (error) => {
          lastError = { message: String(error && error.message || error) };
          try { callback(); } finally { lastError = null; }
        },
      );
    };
  }
  const resolved = (value) => function (...args) {
    const callback = typeof args[args.length - 1] === "function" ? args.pop() : null;
    if (callback) { Promise.resolve().then(() => callback(value)); return; }
    return Promise.resolve(value);
  };

  // Listeners registered with the host carry an id, so the host can name the ones whose
  // filter matched (webRequest filters are per listener, not per event).
  let nextListener = 1;
  function event(name, register) {
    let set = events.get(name);
    if (!set) events.set(name, (set = new Map()));
    return {
      addListener(listener, filter, extra) {
        if (set.has(listener)) return;
        const lid = nextListener++;
        set.set(listener, lid);
        // Page listeners are announced so events can wake a suspended background.
        if (register || page) post("events.listen", [name, filter || null, extra || null, lid]);
      },
      removeListener(listener) {
        const lid = set.get(listener);
        if (!set.delete(listener)) return;
        if (register || page) post("events.unlisten", [name, lid]);
      },
      hasListener: (listener) => set.has(listener),
      hasListeners: () => set.size > 0,
    };
  }
  function dispatch(name, args, only) {
    const results = [];
    for (const [listener, lid] of [...(events.get(name) || [])]) {
      if (only && !only.includes(lid)) continue;
      try { results.push(listener(...args)); } catch (e) { console.error(e); }
    }
    return results;
  }
  function localEvent() {
    const set = new Set();
    return {
      addListener: (l) => set.add(l), removeListener: (l) => set.delete(l),
      hasListener: (l) => set.has(l), hasListeners: () => set.size > 0,
      fire: (...args) => { for (const l of [...set]) { try { l(...args); } catch (e) { console.error(e); } } },
    };
  }

  class Port {
    constructor(id, name, sender) {
      this.name = name;
      if (sender) this.sender = sender;
      this.onMessage = localEvent();
      this.onDisconnect = localEvent();
      Object.defineProperty(this, "_id", { value: id });
      ports.set(id, this);
    }
    postMessage(message) {
      if (!ports.has(this._id)) throw new Error("Attempting to use a disconnected port object");
      post("port.post", [this._id, message]);
    }
    disconnect() {
      if (ports.delete(this._id)) post("port.disconnect", [this._id]);
    }
  }
  const portId = () => kind + ":" + Date.now().toString(36) + ":" + Math.random().toString(36).slice(2);
  function connect(api) {
    return function (...args) {
      let target = null;
      if (typeof args[0] !== "object" || args[0] === null) target = args.shift();
      const info = args[0] || {};
      const id = portId();
      const port = new Port(id, info.name || "");
      post(api, [id, target, info]);
      return port;
    };
  }

  async function onMessage(m) {
    let responded = false;
    let waiting = false;
    const reply = (value) => {
      if (responded) return;
      responded = true;
      post("runtime.reply", [m.msgId, value === undefined ? null : value, value !== undefined]);
    };
    for (const result of dispatch(m.event || "runtime.onMessage", [m.message, m.sender, reply])) {
      if (result === true) waiting = true;
      else if (result && typeof result.then === "function") {
        waiting = true;
        result.then(reply, (e) => {
          if (responded) return;
          responded = true;
          post("runtime.reply", [m.msgId, null, false, String(e && e.message || e)]);
        });
      }
    }
    if (!responded && !waiting) post("runtime.noReply", [m.msgId]);
  }

  function receive(payload, extra) {
    const m = JSON.parse(payload);
    switch (m.type) {
      case "response": {
        const call = pending.get(m.id);
        if (!call) return;
        pending.delete(m.id);
        if (m.error !== undefined && m.error !== null) call.reject(new Error(m.error));
        else call.resolve(m.result === null && m.undefined ? undefined : m.result);
        return;
      }
      case "event": dispatch(m.name, m.args, m.listeners); return;
      case "message": onMessage(m); return;
      case "connect": {
        const port = new Port(m.portId, m.name, m.sender);
        if (!dispatch(m.event || "runtime.onConnect", [port]).length) port.disconnect();
        return;
      }
      case "portMessage": { const p = ports.get(m.portId); if (p) p.onMessage.fire(m.message, p); return; }
      case "portDisconnect": {
        const p = ports.get(m.portId);
        if (p) { ports.delete(m.portId); p.onDisconnect.fire(p); }
        return;
      }
      case "executed": {
        Promise.resolve(extra).then(
          (value) => {
            let result = null;
            try { result = value === undefined ? null : JSON.parse(JSON.stringify(value)); } catch (e) {}
            post("scripting.executed", [m.requestId, result, m.error || null, m.frameUrl]);
          },
          (e) => post("scripting.executed", [m.requestId, null, String(e && e.message || e), m.frameUrl]),
        );
        return;
      }
      case "webRequest": {
        let response = null;
        for (const result of dispatch(m.name, [m.details], m.listeners)) {
          if (result && typeof result === "object") response = result;
        }
        Promise.resolve(response && typeof response.then === "function" ? response : response).then(
          (r) => post("webRequest.response", [m.requestId, r || null]),
          () => post("webRequest.response", [m.requestId, null]));
        return;
      }
    }
  }

  // ---- runtime, i18n, storage: available everywhere ----
  const base = init.baseUrl || "";
  const getURL = (path) => base + String(path || "").replace(/^\//, "");
  const messages = init.messages || {};
  function getMessage(name, substitutions) {
    name = String(name).toLowerCase();
    if (name === "@@extension_id") return init.id;
    if (name === "@@ui_locale") return (init.uiLocale || "en").replace("-", "_");
    if (name === "@@bidi_dir") return "ltr";
    if (name === "@@bidi_reversed_dir") return "rtl";
    if (name === "@@bidi_start_edge") return "left";
    if (name === "@@bidi_end_edge") return "right";
    const message = messages[name];
    if (message === undefined) return "";
    const subs = substitutions === undefined ? [] : Array.isArray(substitutions) ? substitutions : [substitutions];
    return message.replace(/\$(\$|[1-9])/g, (_, d) => (d === "$" ? "$" : subs[d - 1] === undefined ? "" : String(subs[d - 1])));
  }

  const runtime = {
    id: init.id,
    getURL,
    getManifest: () => JSON.parse(JSON.stringify(init.manifest)),
    get lastError() { return lastError || undefined; },
    sendMessage: fn("runtime.sendMessage", (...args) => {
      // ([extensionId,] message [, options])
      if (args.length >= 2 && (typeof args[0] === "string" || args[0] === null) && args.length <= 3 &&
          (args.length === 3 || typeof args[1] !== "object" || args[1] === null || !("includeTlsChannelId" in args[1]))) {
        if (args.length === 3 || typeof args[0] === "string" && args[0].length === 32 || args[0] === null)
          return [args[0], args[1]];
      }
      return [null, args[0]];
    }),
    onMessage: event("runtime.onMessage", true),
    onMessageExternal: event("runtime.onMessageExternal"),
    connect: connect("runtime.connect"),
    onConnect: event("runtime.onConnect", true),
    onConnectExternal: event("runtime.onConnectExternal"),
    getPlatformInfo: resolved({ os: init.os || "mac", arch: init.arch || "arm64", nacl_arch: "arm" }),
  };
  const i18n = {
    getMessage,
    getUILanguage: () => init.uiLocale || "en-US",
    getAcceptLanguages: resolved([init.uiLocale || "en-US"]),
    detectLanguage: resolved({ isReliable: false, languages: [] }),
  };
  function storageArea(area) {
    const s = {
      get: fn("storage.get", (keys) => [area, keys === undefined ? null : keys]),
      set: fn("storage.set", (items) => [area, items]),
      remove: fn("storage.remove", (keys) => [area, keys]),
      clear: fn("storage.clear", () => [area]),
      getBytesInUse: fn("storage.getBytesInUse", (keys) => [area, keys === undefined ? null : keys]),
      getKeys: fn("storage.getKeys", () => [area]),
      setAccessLevel: resolved(undefined),
      onChanged: event("storage." + area + ".onChanged"),
    };
    if (area === "sync") Object.assign(s, { QUOTA_BYTES: 102400, QUOTA_BYTES_PER_ITEM: 8192, MAX_ITEMS: 512 });
    if (area === "local") s.QUOTA_BYTES = 10485760;
    return s;
  }
  const storage = {
    local: storageArea("local"),
    sync: storageArea("sync"),
    session: storageArea("session"),
    managed: { get: resolved({}), onChanged: event("storage.managed.onChanged") },
    onChanged: event("storage.onChanged"),
  };

  const chrome = { runtime, i18n, storage, extension: { getURL, inIncognitoContext: false } };

  if (page) {
    // ---- extension pages only ----
    Object.assign(runtime, {
      onInstalled: event("runtime.onInstalled"),
      onStartup: event("runtime.onStartup"),
      onSuspend: event("runtime.onSuspend"),
      onSuspendCanceled: event("runtime.onSuspendCanceled"),
      onUpdateAvailable: event("runtime.onUpdateAvailable"),
      openOptionsPage: fn("runtime.openOptionsPage"),
      reload: () => post("runtime.reload", []),
      setUninstallURL: resolved(undefined),
      requestUpdateCheck: resolved({ status: "no_update" }),
      getBackgroundPage: resolved(null),
      getContexts: fn("runtime.getContexts"),
      getBrowserInfo: resolved({ name: "Ferrate", vendor: "Ferrate", version: init.version || "1.0", buildID: "0" }),
      OnInstalledReason: { INSTALL: "install", UPDATE: "update", CHROME_UPDATE: "chrome_update", SHARED_MODULE_UPDATE: "shared_module_update" },
      PlatformOs: { MAC: "mac", WIN: "win", ANDROID: "android", CROS: "cros", LINUX: "linux", OPENBSD: "openbsd" },
    });
    Object.assign(chrome.extension, {
      getBackgroundPage: () => null,
      getViews: () => [],
      isAllowedIncognitoAccess: resolved(false),
      isAllowedFileSchemeAccess: resolved(false),
    });

    const tabEvents = ["onCreated", "onUpdated", "onActivated", "onRemoved", "onReplaced", "onMoved",
      "onHighlighted", "onAttached", "onDetached", "onZoomChange"];
    chrome.tabs = {
      TAB_ID_NONE: -1,
      query: fn("tabs.query", (q) => [q || {}]),
      get: fn("tabs.get"),
      getCurrent: fn("tabs.getCurrent"),
      create: fn("tabs.create", (p) => [p || {}]),
      update: fn("tabs.update", (a, b) => (typeof a === "object" && a !== null ? [null, a] : [a, b || {}])),
      remove: fn("tabs.remove"),
      reload: fn("tabs.reload", (a, b) => (typeof a === "object" && a !== null ? [null, a] : [a === undefined ? null : a, b || {}])),
      duplicate: fn("tabs.duplicate"),
      sendMessage: fn("tabs.sendMessage", (tabId, message, options) => [tabId, message, options || {}]),
      connect: function (tabId, info) {
        const id = portId();
        const port = new Port(id, (info && info.name) || "");
        post("tabs.connect", [id, tabId, info || {}]);
        return port;
      },
      executeScript: fn("tabs.executeScript", (a, b) => (typeof a === "object" && a !== null ? [null, a] : [a, b])),
      insertCSS: fn("tabs.insertCSS", (a, b) => (typeof a === "object" && a !== null ? [null, a] : [a, b])),
      removeCSS: fn("tabs.removeCSS", (a, b) => (typeof a === "object" && a !== null ? [null, a] : [a, b])),
      detectLanguage: resolved("und"),
      getZoom: resolved(1),
      setZoom: resolved(undefined),
      getZoomSettings: resolved({ mode: "automatic", scope: "per-origin", defaultZoomFactor: 1 }),
      discard: resolved(undefined),
      move: resolved([]),
      highlight: resolved(undefined),
      captureVisibleTab: fn("tabs.captureVisibleTab"),
    };
    for (const e of tabEvents) chrome.tabs[e] = event("tabs." + e);

    chrome.windows = {
      WINDOW_ID_NONE: -1,
      WINDOW_ID_CURRENT: -2,
      get: fn("windows.get"),
      getCurrent: fn("windows.getCurrent"),
      getLastFocused: fn("windows.getLastFocused"),
      getAll: fn("windows.getAll", (q) => [q || {}]),
      create: fn("windows.create", (p) => [p || {}]),
      update: fn("windows.update"),
      remove: fn("windows.remove"),
      onCreated: event("windows.onCreated"),
      onRemoved: event("windows.onRemoved"),
      onFocusChanged: event("windows.onFocusChanged"),
      onBoundsChanged: event("windows.onBoundsChanged"),
    };

    const action = (name) => {
      const a = {};
      for (const m of ["setBadgeText", "getBadgeText", "setBadgeBackgroundColor", "getBadgeBackgroundColor",
        "setBadgeTextColor", "getBadgeTextColor", "setTitle", "getTitle", "setPopup", "getPopup", "enable",
        "disable", "isEnabled", "openPopup", "getUserSettings", "show", "hide"]) {
        a[m] = fn("action." + m, (details) => [details === undefined ? {} : details]);
      }
      a.setIcon = fn("action.setIcon", (details) => [iconDetails(details || {})]);
      a.onClicked = event(name + ".onClicked");
      a.onUserSettingsChanged = event(name + ".onUserSettingsChanged");
      return a;
    };
    const manifest = init.manifest || {};
    if (manifest.manifest_version === 3) chrome.action = action("action");
    else {
      chrome.browserAction = action("action");
      if (manifest.page_action) chrome.pageAction = action("action");
    }

    chrome.declarativeNetRequest = {
      MAX_NUMBER_OF_RULES: 30000, MAX_NUMBER_OF_DYNAMIC_RULES: 30000, MAX_NUMBER_OF_UNSAFE_DYNAMIC_RULES: 5000,
      MAX_NUMBER_OF_SESSION_RULES: 5000, MAX_NUMBER_OF_UNSAFE_SESSION_RULES: 5000,
      MAX_NUMBER_OF_REGEX_RULES: 1000, MAX_NUMBER_OF_STATIC_RULESETS: 100, MAX_NUMBER_OF_ENABLED_STATIC_RULESETS: 50,
      GUARANTEED_MINIMUM_STATIC_RULES: 30000, DYNAMIC_RULESET_ID: "_dynamic", SESSION_RULESET_ID: "_session",
      updateDynamicRules: fn("dnr.updateDynamicRules", (o) => [o || {}]),
      getDynamicRules: fn("dnr.getDynamicRules", (f) => [f || {}]),
      updateSessionRules: fn("dnr.updateSessionRules", (o) => [o || {}]),
      getSessionRules: fn("dnr.getSessionRules", (f) => [f || {}]),
      updateEnabledRulesets: fn("dnr.updateEnabledRulesets", (o) => [o || {}]),
      getEnabledRulesets: fn("dnr.getEnabledRulesets"),
      updateStaticRules: fn("dnr.updateStaticRules", (o) => [o || {}]),
      getDisabledRuleIds: fn("dnr.getDisabledRuleIds", (o) => [o || {}]),
      getAvailableStaticRuleCount: fn("dnr.getAvailableStaticRuleCount"),
      isRegexSupported: fn("dnr.isRegexSupported", (o) => [o || {}]),
      setExtensionActionOptions: fn("dnr.setExtensionActionOptions", (o) => [o || {}]),
      getMatchedRules: fn("dnr.getMatchedRules", (f) => [f || {}]),
      testMatchOutcome: fn("dnr.testMatchOutcome", (o) => [o || {}]),
      onRuleMatchedDebug: event("dnr.onRuleMatchedDebug"),
    };

    chrome.scripting = {
      executeScript: fn("scripting.executeScript", (injection) => [serializeInjection(injection)]),
      insertCSS: fn("scripting.insertCSS", (injection) => [injection]),
      removeCSS: fn("scripting.removeCSS", (injection) => [injection]),
      registerContentScripts: fn("scripting.registerContentScripts"),
      getRegisteredContentScripts: fn("scripting.getRegisteredContentScripts", (f) => [f || {}]),
      unregisterContentScripts: fn("scripting.unregisterContentScripts", (f) => [f || {}]),
      updateContentScripts: fn("scripting.updateContentScripts"),
      ExecutionWorld: { ISOLATED: "ISOLATED", MAIN: "MAIN" },
    };
    if (base.startsWith("moz-extension:")) {
      // Firefox's contentScripts.register: a session-only scripting registration.
      let nextScript = 1;
      chrome.contentScripts = {
        register: async (o) => {
          const id = "__ferrule_cs_" + Date.now().toString(36) + "_" + nextScript++;
          await request("scripting.registerContentScripts", [[{
            id, matches: o.matches, excludeMatches: o.excludeMatches, js: o.js, css: o.css,
            allFrames: o.allFrames, runAt: o.runAt, world: o.world,
            matchOriginAsFallback: !!(o.matchOriginAsFallback || o.matchAboutBlank),
            persistAcrossSessions: false,
          }]]);
          return { unregister: () => request("scripting.unregisterContentScripts", [{ ids: [id] }]) };
        },
      };
    }

    const webRequestEvent = (name) => {
      const e = event("webRequest." + name, true);
      return e;
    };
    chrome.webRequest = {
      MAX_HANDLER_BEHAVIOR_CHANGED_CALLS_PER_10_MINUTES: 20,
      handlerBehaviorChanged: resolved(undefined),
    };
    for (const n of ["onBeforeRequest", "onBeforeSendHeaders", "onSendHeaders", "onHeadersReceived",
      "onAuthRequired", "onResponseStarted", "onBeforeRedirect", "onCompleted", "onErrorOccurred"]) {
      chrome.webRequest[n] = webRequestEvent(n);
    }

    chrome.alarms = {
      create: fn("alarms.create", (a, b) => (typeof a === "string" ? [a, b || {}] : ["", a || {}])),
      get: fn("alarms.get", (n) => [n || ""]),
      getAll: fn("alarms.getAll"),
      clear: fn("alarms.clear", (n) => [n || ""]),
      clearAll: fn("alarms.clearAll"),
      onAlarm: event("alarms.onAlarm"),
    };
    const menus = {
      create(properties, callback) {
        const id = properties.id !== undefined ? properties.id : "menu" + nextId++;
        request("contextMenus.create", [Object.assign({}, properties, { id, onclick: undefined })])
          .then(() => callback && callback(), (e) => { lastError = { message: e.message }; try { callback && callback(); } finally { lastError = null; } });
        return id;
      },
      update: fn("contextMenus.update"),
      remove: fn("contextMenus.remove"),
      removeAll: fn("contextMenus.removeAll"),
      onClicked: event("contextMenus.onClicked"),
      ContextType: { ALL: "all", PAGE: "page", SELECTION: "selection", LINK: "link", IMAGE: "image" },
    };
    chrome.contextMenus = menus;
    chrome.menus = menus;
    chrome.notifications = {
      create: fn("notifications.create", (a, b) => (typeof a === "string" ? [a, b] : ["", a])),
      update: resolved(true),
      clear: fn("notifications.clear"),
      getAll: resolved({}),
      getPermissionLevel: resolved("granted"),
      onClicked: event("notifications.onClicked"),
      onClosed: event("notifications.onClosed"),
      onButtonClicked: event("notifications.onButtonClicked"),
      onShown: event("notifications.onShown"),
    };
    chrome.permissions = {
      getAll: fn("permissions.getAll"),
      contains: fn("permissions.contains", (p) => [p || {}]),
      request: fn("permissions.request", (p) => [p || {}]),
      remove: fn("permissions.remove", (p) => [p || {}]),
      onAdded: event("permissions.onAdded"),
      onRemoved: event("permissions.onRemoved"),
    };
    chrome.cookies = {
      get: fn("cookies.get"),
      getAll: fn("cookies.getAll", (d) => [d || {}]),
      set: fn("cookies.set"),
      remove: fn("cookies.remove"),
      getAllCookieStores: resolved([{ id: "0", tabIds: [] }]),
      onChanged: event("cookies.onChanged"),
    };
    chrome.contextualIdentities = {
      query: fn("contextualIdentities.query", (d) => [d || {}]),
      get: fn("contextualIdentities.get"),
    };
    chrome.commands = { getAll: fn("commands.getAll"), onCommand: event("commands.onCommand") };
    chrome.webNavigation = {
      getFrame: fn("webNavigation.getFrame"),
      getAllFrames: fn("webNavigation.getAllFrames"),
    };
    for (const n of ["onBeforeNavigate", "onCommitted", "onDOMContentLoaded", "onCompleted", "onErrorOccurred",
      "onCreatedNavigationTarget", "onHistoryStateUpdated", "onReferenceFragmentUpdated", "onTabReplaced"]) {
      chrome.webNavigation[n] = event("webNavigation." + n);
    }
    chrome.idle = {
      queryState: resolved("active"),
      setDetectionInterval: () => {},
      onStateChanged: event("idle.onStateChanged"),
    };
    chrome.management = { getSelf: fn("management.getSelf") };
    chrome.offscreen = {
      createDocument: fn("offscreen.createDocument"),
      closeDocument: fn("offscreen.closeDocument"),
      hasDocument: fn("offscreen.hasDocument"),
      Reason: { DOM_PARSER: "DOM_PARSER", CLIPBOARD: "CLIPBOARD", BLOBS: "BLOBS", WORKERS: "WORKERS", MATCH_MEDIA: "MATCH_MEDIA", LOCAL_STORAGE: "LOCAL_STORAGE" },
    };
  }

  function iconDetails(details) {
    // ImageData can't cross JSON: encode it as a PNG data URL through a canvas.
    const out = Object.assign({}, details);
    if (details.imageData) {
      const toUrl = (data) => {
        try {
          const canvas = document.createElement("canvas");
          canvas.width = data.width; canvas.height = data.height;
          canvas.getContext("2d").putImageData(data, 0, 0);
          return canvas.toDataURL();
        } catch (e) { return null; }
      };
      const d = details.imageData;
      out.imageData = undefined;
      out.dataUrl = d.width !== undefined ? toUrl(d) : Object.fromEntries(Object.entries(d).map(([k, v]) => [k, toUrl(v)]));
    }
    return out;
  }
  function serializeInjection(injection) {
    const out = Object.assign({}, injection);
    if (typeof injection.func === "function") out.func = injection.func.toString();
    if (typeof injection.function === "function") out.func = injection.function.toString();
    return out;
  }

  if (kind === "addons") {
    g.ferrateAddons = { request: (api, args) => request("addons." + api, args || []), onChanged: event("addons.onChanged") };
  } else {
    // Firefox's `browser` is promise-only; ours returns promises when no callback is given.
    g.chrome = chrome;
    g.browser = chrome;
    if (kind === "page" && init.serviceWorker) {
      // MV3 service workers run as a hidden page (see ADR-0015): provide the few
      // worker globals extensions touch.
      g.registration = { scope: base, active: { state: "activated" }, unregister: resolved(true), showNotification: resolved(undefined) };
      g.skipWaiting = resolved(undefined);
      g.clients = { claim: resolved(undefined), matchAll: resolved([]), get: resolved(undefined), openWindow: (url) => request("tabs.create", [{ url }]) };
      g.importScripts = function (...urls) {
        for (const url of urls) {
          const xhr = new XMLHttpRequest();
          xhr.open("GET", new URL(url, location.href).href, false);
          xhr.send();
          importScript(xhr.responseText, xhr.responseURL);
        }
      };
    }
  }
  post("runtime.hello", [kind, location.href]);
  // Background pages get queued events once their scripts have added listeners.
  if (kind === "page") g.addEventListener("DOMContentLoaded", () => post("runtime.ready", []), { once: true });
  return receive;
})
