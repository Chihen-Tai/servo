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
