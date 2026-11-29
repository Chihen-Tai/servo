// Records page errors from document_start for bench-new/sweep/sweep.py (read back as window.__sweep).
(() => {
  if (window.__sweep) return;
  const S = window.__sweep = {errors: [], rejections: [], console: [], resources: [], requests: [], t0: Date.now()};
  const cap = (list, item) => { if (list.length < 200) list.push(item); };
  const str = (v) => { try { return v && v.stack ? `${v.name}: ${v.message}` : String(v); } catch (e) { return '?'; } };
  addEventListener('error', (e) => {
    if (e.target && e.target !== window && e.target.tagName) {
      const t = e.target;
      const h = t.href && t.href.baseVal !== undefined ? t.href.baseVal : t.href;
      cap(S.resources, {tag: t.tagName.toLowerCase(), url: t.currentSrc || t.src || h || ''});
    } else {
      cap(S.errors, {msg: e.message || str(e.error), src: `${e.filename || ''}:${e.lineno || 0}`});
    }
  }, true);
  addEventListener('unhandledrejection', (e) => cap(S.rejections, {msg: str(e.reason)}));
  const ce = console.error;
  console.error = function (...a) { cap(S.console, a.map(str).join(' ').slice(0, 300)); return ce.apply(this, a); };
  const f = window.fetch;
  if (f) window.fetch = function (input, init) {
    const url = String(input && input.url || input);
    return f.call(this, input, init).then((r) => {
      if (r.status >= 400) cap(S.requests, {via: 'fetch', url, status: r.status});
      return r;
    }, (err) => { cap(S.requests, {via: 'fetch', url, status: 0, err: str(err)}); throw err; });
  };
  S.mediaEvents = [];
  for (const t of ['loadstart', 'emptied', 'error', 'loadedmetadata', 'canplay', 'playing', 'abort']) {
    addEventListener(t, (e) => {
      const m = e.target;
      if (!(m instanceof HTMLMediaElement)) return;
      cap(S.mediaEvents, `${t} t=${Math.round(performance.now())} rs=${m.readyState} ns=${m.networkState} ` +
        `src=${(m.currentSrc || m.src || '').slice(0, 50)}${m.error ? ` err=${m.error.code} ${m.error.message}` : ''}`);
    }, true);
  }
  const MS = window.MediaSource && MediaSource.prototype;
  if (MS) {
    S.sourceBuffers = [];
    const add = MS.addSourceBuffer;
    MS.addSourceBuffer = function (type) {
      try { return add.call(this, type); } catch (e) { cap(S.sourceBuffers, `${type} threw ${str(e)}`); throw e; }
      finally { cap(S.sourceBuffers, type); }
    };
    const eos = MS.endOfStream;
    MS.endOfStream = function (err) {
      if (err) cap(S.mediaEvents, `endOfStream(${err}) t=${Math.round(performance.now())} ` +
        `${[...this.sourceBuffers].map(b => b.buffered.length ? `${b.buffered.start(0)}-${b.buffered.end(0)}` : 'empty')}`);
      return eos.apply(this, arguments);
    };
    const SB = window.SourceBuffer && SourceBuffer.prototype;
    const append = SB && SB.appendBuffer;
    if (append) SB.appendBuffer = function (data) {
      if (!this.__hooked) {
        this.__hooked = true;
        this.addEventListener('error', () => cap(S.mediaEvents, `sourcebuffer error t=${Math.round(performance.now())}`));
      }
      try { return append.call(this, data); } catch (e) { cap(S.mediaEvents, `appendBuffer threw ${str(e)}`); throw e; }
    };
  }
  const X = window.XMLHttpRequest && XMLHttpRequest.prototype;
  if (X) {
    const open = X.open;
    X.open = function (m, url, ...rest) {
      let why = '';
      for (const ev of ['error', 'abort', 'timeout']) this.addEventListener(ev, () => { why = ev; });
      const t0 = Date.now();
      this.addEventListener('loadend', () => {
        if (this.status === 0 || this.status >= 400) cap(S.requests, {via: 'xhr', url: String(url), status: this.status,
          err: `${why} after ${Date.now() - t0}ms timeout=${this.timeout} cred=${this.withCredentials} sync=${rest[0] === false}`});
      });
      return open.call(this, m, url, ...rest);
    };
  }
})();
