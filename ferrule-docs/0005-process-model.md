# ADR-0005: Process model — site-shared event loops, a memory-derived cap, freezing and shrinking background tabs

Status: accepted (2026-11-21)

## Context
- Upstream Servo keys script event loops by browsing context group (BCG) and registered domain. Every
  top-level tab is its own BCG, so N tabs of one site ran N script threads (N SpiderMonkey runtimes) in
  single-process mode and N content processes with `-M`. Every new or unloaded tab also got its own
  event loop for its blank document, kept alive by the back-forward cache.
- Hidden tabs were throttled (timers slowed to `js_timers_minimum_duration`, no rendering), but their
  timers and tasks kept running forever and their JS heaps were only collected when they allocated.
- Measured with `ferrule-tests/test_event_loop_sharing.py` (6 tabs of one local site, macOS
  `phys_footprint`): single-process 13 script threads, 251–258 MB; `-M` 13 content processes, 1224–1240 MB.

## Decision
1. **Same-site event loops are shared by all BCGs** (`process_model_share_same_site_event_loops`,
   default true). The constellation keeps one map (group or `None`, registered domain, private mode) →
   event loop. Private and non-private pages never share (different resource and storage threads).
   Sandboxed-origin loads always get a fresh event loop. Blank documents without a parent or creator
   (new and unloaded tabs) have unique opaque origins and share one event loop per private mode.
   - Script had no notion of a BCG: named window lookup (`window.open('', name)`) searched every
     top-level window of the thread. `WebViewState` now carries `browsing_context_group_id` and the lookup
     skips other groups, so sharing a thread does not let a tab reach an unrelated tab's window.
   - A script thread has one WebGPU port, so the WebGPU thread moved from the BCG (per host) to the
     `EventLoop`; it exits when the event loop drops.
   - Event loops still live exactly as long as a pipeline holds them (`Rc<EventLoop>`); the map holds
     weak references.
2. **Cap**: `process_model_max_event_loops`, 0 = one per GiB of physical memory, at least 4 (24 on a
   24 GB Mac). In single-process mode, at the cap a new site joins the event loop hosting the fewest
   pipelines, and is registered there, so a site always maps to one event loop. Single-process mode has
   no isolation boundary between event loops anyway (as Gecko before Fission ran every site in one
   runtime), so the only cost is that sites sharing a thread can delay each other.
   **With `-M` the cap is not enforced**: merging two sites into one content process would put
   cross-site data in one address space and defeat site isolation, the reason to run `-M` at all.
   With `-M`, process count is bounded by distinct open sites (plus one blank process); memory pressure
   is handled by unloading tabs (ADR-0003), which closes their processes, not by merging.
3. **Freeze**: a document whose `WebView` has been hidden for `dom_hidden_freeze_delay_ms` (default
   5 min) has its timers suspended (`GlobalScope::suspend`, as for the back-forward cache) and is left
   out of the script thread's fully-active set, so the task queue holds back all its tasks (network,
   messages, events) until it is shown. Windows playing media are not frozen. The deadline is checked by
   two one-shot script-thread timers set when the window is throttled; nothing polls.
   `document.visibilityState` is now "hidden" while the `WebView` is hidden (a `visibilitychange` task
   is queued on hide and show, and `pageshow` keeps "hidden" for pages loaded in hidden tabs).
4. **Shrinking GC**: `js_mem_gc_hidden_shrink_delay_ms` (default 30 s) after a document is hidden, its
   script thread runs `JS::NonIncrementalGC(GCOptions::Shrink, MEM_PRESSURE)`, which compacts and
   discards JIT code, then `servo_allocator::release_free_memory()`. `Servo::notify_memory_pressure()`
   does the same on every event loop and in the main process. servoshell calls it after discarding
   unloaded pages and, when over `--tab-memory-budget-mb`, once before unloading a tab.

## Results (macOS 27, M-series, `phys_footprint`)
| | shared | separate (pref off) |
|---|---|---|
| 6 same-site tabs, single-process: script threads / footprint | 2 / 215–221 MB | 13 / 251–258 MB |
| 6 same-site tabs, `-M`: content processes / footprint | 2 / 498–503 MB | 13 / 1224–1240 MB |
- Hidden tab, `setInterval` reporting via fetch: 2 ticks in 2 s while throttled, 0 in 16 s once frozen,
  15 in 1.5 s after it is shown.
- Hidden tab holding 200 MB of dropped garbage: 509 → 181 MB 6 s after hiding (shrink delay 3 s); via
  memory pressure 519 → 181 MB; with both disabled 499 → 416 MB.

## Costs
- Sharing: no startup or idle-CPU cost; same-site tabs (and, at the single-process cap, unrelated sites)
  share a thread, so a busy tab delays the others on it. A shrinking GC of that thread also discards the
  visible tab's JIT code.
- Freeze: three `Cell`s per `Window` and two one-shot timers per hide; lowers idle CPU. Tasks of a frozen
  page are buffered in memory until it is shown (an open WebSocket keeps accumulating them).
- Shrinking GC: one non-incremental GC per hidden window per hide on its thread (tens of ms on large
  heaps), and recompilation when the tab is used again.

## Alternatives considered
- Merging cross-site in `-M` under memory pressure (Chrome's renderer process limit does this): rejected
  for now, it trades away site isolation; revisit only behind an explicit low-memory mode.
- Freezing workers of frozen pages, and not freezing pages with open WebSockets/WebRTC/Web Locks, as
  Chrome does: not done; dedicated workers of a frozen page keep running.
