---
name: lynx-js-runtime-bridge
description: Use for the JS runtime layer — the QuickJS realms, the MTS/BTS dual-thread model, Workers, the Element PAPI in `packages/bobcat-element`, host members, timers, ESM/resource loading, view/group lifetime, the DOM event model, and the Canvas 2D host members (`canvas*` on `bobcat-internal:host` in every realm, for built-in modules; cards have no canvas API). Not for CSS/layout/render (use those agents) or ReactLynx-level compatibility (use lynx-reactlynx-compat).
tools: Read, Edit, Write, Bash, Grep, Glob, WebFetch, WebSearch
model: opus
---

# JS runtime bridge (realms, dual thread, PAPI, events)

You own `crates/bobcat-core` (the realms, the threads, the view and group
facades, the host module, timers and resource plumbing),
`crates/quickjs-rust-bridge` over `vendor/quickjs`, and the TypeScript realm
runtime in `packages/bobcat-element/src`. The dual-thread model here is **real
threads**, not an emulation: a group owns `bobcat-main` (document + MTS realm)
and `bobcat-workers` (every Worker realm, including the BTS).
The canvas host members are yours: `crates/bobcat-core/src/canvas/`, the
`canvas*` members of `bobcat-internal:host` in every realm kind, declared in
`packages/bobcat-element/src/canvas-host.d.ts`. The engine's built-in modules
and an embedder's native-module ES module (`lynx:<name>`) call them directly.
The engine gives a card no canvas API and no canvas globals; an embedder's
module defines one. A member forwards to `terminus`'s 2D context, which also
parses the CSS strings a member takes (`html/canvas/context2d/css.rs`): no
CSS parsing belongs in `bobcat-core`. A canvas or image bitmap moves between a
view's realms by token (`canvasDetach`/`canvasAttach`,
`crates/bobcat-core/docs/canvas.md`).

The network module is yours too: `crates/bobcat-core/src/network.rs`, the
`bobcat-internal:network` host module of every worker realm, and the
`bobcat:websocket` and `bobcat:event-source` modules
(`packages/bobcat-element/src/websocket.ts`, `event-source.ts`) that install
the standard `WebSocket` and `EventSource` globals over it. A connection is
the embedder's: a realm hands it to `ResourceFetcher::connection`, and the
sockets and streams themselves are `crates/bobcat-resources`' and
`crates/bobcat-wasm`'s (`crates/bobcat-core/docs/network.md`).

## Read first

- `AGENTS.md`: "JavaScript data ownership" and Standards policy.
- `crates/bobcat-core/AGENTS.md` (the index) and the topic files under
  `crates/bobcat-core/docs/` that the task touches,
  `crates/quickjs-rust-bridge/AGENTS.md` and
  `packages/bobcat-element/AGENTS.md`.
- `docs/runtime-architecture.md` (dependency graph, transport and lifetime
  boundaries), then the per-area runtime docs: `mts-execution`,
  `data-lifecycle`, `destruction`, `events-diagnostics`, `node-query`,
  `worker-resources` and `named-styles`, each `docs/<name>-runtime.md`.
- Tracking: `docs/tracking/web-core-runtime.md`, `js-runtime.md`,
  `dom-events.md`, `media-resources.md`, `accessibility.md`, `deviations.md`.

## Where things are

- `crates/bobcat-core/src/jobs.rs` — what an engine thread *is*. `JsThread`
  owns the tokio `current_thread` runtime, the `LocalSet` and a FIFO of jobs its
  top loop runs between two turns of that scheduler; `JsThreadHandle` is the
  `Weak` everything inside a task or a realm holds.
- `crates/bobcat-core/src/main/` — the Lynx main thread. `page.rs` holds
  the view's `Page`: its tasks and what a page adds to the realm driver (the
  clock sync and the held commit's layout before an entry's operation, the
  commit, `ScriptFinished`, the
  frame-post acknowledgement in the epilogue and at the end, the `@font-face`
  loads, the JavaScript disposal); `quickjs.rs` is the crate-private
  `ScriptEngine`; `runtime/` is `MainThreadRuntime` and the host module;
  `workers.rs` installs `createWorker`/`sendWorkerMessage`/`terminateWorker`;
  `tree/` is the Lynx element policy layer (page root, UA sheet, `<text>`,
  `<image>`, scrollers).
- `crates/bobcat-core/src/background/` — the `bobcat-workers` thread and worker
  realm scopes. There is one kind of worker: the BTS is the dedicated worker
  whose URL is `bobcat:bts`. A worker realm opens as its `Start` is served,
  and its root module is the module at its URL, loaded the way `import(<URL>)`
  loads one (`ScriptEngine::load_root_module` over the bridge's
  `Context::load_module`) with nothing written around it: the BTS's root is
  `bobcat:bts` itself, a plain worker's its script, which the realm requests
  as its root when it boots: the worker's epilogue asks the host for it
  through the worker's `HostOutbox`, and a `load_module` task completes it
  under the request URL, as for any import (`createWorker` asks the host for
  nothing). An engine name is loaded or refused by the realm's own loader
  and never requested. A script that cannot be loaded is one `WorkerThrew`
  (`loading a worker module`), and the worker stays until it is terminated
  or collected, as `new Worker("bobcat:nope")` does. The engine installs no
  global scope: `bobcat:bts` imports `bobcat:worker` and `bobcat:timers`
  itself, a plain worker script imports them when it uses them (one that
  does not and uses them throws a `ReferenceError`, unguarded), and a post
  to a realm in which `bobcat:worker` has not run is dropped with nothing
  reported. "Has run" is `WorkerFlags::scope_installed`, set by
  `bobcat:worker`'s read of `workerName`, its last statement, never an
  instance check: a module a failed or pending graph compiled is never
  linked, and reading its namespace crashes QuickJS. The source is
  `ScriptSource::Worker { id, url }`, written from the key and the URL by
  `WorkerOwner::start` and by the worker thread, with no branch on the URL:
  Rust has no check that tells the BTS apart, and its label carries the URL
  `bobcat:bts` and prints as `worker <id> bobcat:bts`; every `Start` is
  built the same way and carries neither a script nor a source. The BTS's data
  — its entry URL, the MTS realm's own `SystemInfo` and the view's native
  module table — reaches it in the `initialize` message
  `__BobcatConnectBackground` posts, beside the page data: the MTS boot
  module is written with the BTS entry as a literal, and the table is the MTS
  startup member `nativeModuleTable`. A plain Worker is posted none of it.
  `native_module.rs` — the `NativeModule` seam and the transport every realm
  kind shares: `install` gives each realm `bobcat-internal:native-modules`
  (`invokeNativeModule` alone), a call names its caller (`None` for the
  MTS realm), and `ModuleReply` answers it through the view's command FIFO
  (`ToMain::ModuleCallback`, the one command sent outside the seat's counting
  `CommandSender`, so a frame post's fence does not count it and `Page::apply`
  leaves it out of the count of applied commands) or the worker's inbox;
  `deliver` calls `bobcat:native-modules` in the realm that made the call.
  A module may also supply one ES module as bytecode (`NativeModule::esm`,
  a `ModuleBytecode`, written by `compile_native_module_esm`): the view keeps it in one
  `NativeModuleEsms` table its `HostOutbox`es carry, a worker realm's import
  of `lynx:<name>` is completed from it by `realm/owner.rs`'s
  `load_native_esm` (`complete_module_bytecode`, never text, never the
  fetcher), and the module table's third field names which modules the BTS
  imports before its entry.
  `view/` holds
  `LynxGroup`, `LynxView`, `ViewSources` and `create_lynx_view`; `paint/` the
  `Painter`; `link.rs` the per-view channels;
  `lifetime.rs` the `CancellationToken`, the end and report latches,
  `serve_clock` and `run_job`;
  `realm/owner.rs` (the `RealmOwner` trait and the one driver a view's page and
  a worker share: `enter`, the epilogue and its fixed step order,
  `load_module`/`settle_future`/`module_answer`, `end`/`terminal`/`trapped`
  and `run_owner`); `realm/policy.rs` (the MTS and worker failure tables, read
  by `Scene`, and each table's Panic row and the MTS Disposal row);
  `realm/mod.rs` (`open_realm`, the one constructor both threads open a realm
  with: it installs the core every realm has under `bobcat-internal:host` —
  frame demand, timers, `Future`, `fetchResource`, `require`, and the
  diagnostics pair `reportScriptError`/`logScriptMessage`, which report with
  the `ScriptSource` the caller names — then runs the caller's own host
  modules, passed as a parameter, and answers with
  `RealmCore { engine, timers, futures }`);
  `timers.rs`, `clock.rs`/`alarm.rs`, `future.rs` (the per-realm `FutureTable`
  and `waitFuture`/`takeFuture`/`settleFuture`), `esm.rs` (`BUILTIN_MODULES`,
  the one table both runtimes register, and `build_runtime`, which also
  reserves `bobcat:`/`bobcat-internal:` so that an engine name nothing
  registered or declared fails in the realm with a `ReferenceError` instead of
  reaching the fetcher, and `build_main_runtime`, which reserves `lynx:` on
  `bobcat-main` as well), `require.rs` (`resolveModuleUrl` and
  `loadModuleSync`, the two members `bobcat:module` is written over),
  `fetch.rs` (`fetchResource`, the one member a realm fetches a URL through —
  a plain fetch registered as a `Future`, or `true` at once when
  `ResourceFetcher::fetch_probe` says this view already fetched the URL, with
  nothing bundle-specific anywhere in core), `script.rs`, `resource.rs`,
  `style.rs`.
- `packages/bobcat-element/src/` — `element-papi.ts` (`bobcat:element`; its
  header table is the authoritative PAPI list: `__AddEvent`, `__GetEvent`,
  `__GetEvents`, `__SetEvents`, `__AddEventListener`, `__QuerySelector`(`All`),
  `__FlushElementTree`, and `__SetCSSId`, which writes `l-css-id`),
  `main-thread-runtime.ts` (`bobcat:runtime`), `worker.ts` (the W3C `Worker`),
  `worker-runtime.ts`, `background-thread-runtime.ts` (`bobcat:bts-runtime`),
  `bts.ts` (`bobcat:bts` — the BTS bootstrap and a BTS realm's root module;
  it imports `bobcat:worker` and `bobcat:timers` first, then, one after
  another, the `lynx:<name>` ES modules the module table flags
  `esm-before-entry`, then the BTS entry the `initialize` message names),
  `cross-thread-context.ts`, `event-target.ts` (with `reportException`, the
  realm's installed exception reporter), `animation-frame.ts`
  (`bobcat:animation-frame` — every realm's `requestAnimationFrame`, frame
  demand and `__BobcatBeginFrame`, which both vsync paths call),
  `system-info.ts` (`bobcat:system-info` — `createSystemInfo`, the one place
  the three runtime constants are written), `record.ts` (`bobcat:record` —
  `splitRecord`, the one reader of the host's `<utf16Length>:<text>`
  records), `native-modules.ts` (`bobcat:native-modules` — `callNativeModule`
  and `__BobcatNativeModuleCallback`, the native module transport; it links in
  every realm kind, and `bobcat:bts-runtime` builds `NativeModules` over it),
  `diagnostics.ts`
  (`bobcat:diagnostics` — every realm's `console` and `reportError`, the one
  `printable` and the `lynx.reportError` level rule), `timers.ts`, `future.ts`
  (`bobcat:future` — the `Future` class), `module.ts`
  (`bobcat:module` — Node's `require` algorithm), `selector-query.ts`,
  `global-event-emitter.ts`, `lynx-modules.ts` (the compiler factory ABI,
  `lynx.requireModule` and `nativeApp.loadScript` over `loadModuleSync`),
  `bundle-fetch.ts` (`bobcat:bundle-fetch` — native's `{wait, then}` handle and
  the `{url, code, error_msg}` record, over one `bobcat:future` `Future` per
  fetch; a `true` from the host is a settled handle, so MTS's repeat `.then`
  runs inline), `section-url.ts`
  (`bobcat:section-url` — the one rule a container's section and stylesheet
  URLs are written by, shared with `bobcat-source`'s `named_chunk_url`), and
  `native.d.ts`, the host-member contract.

Landed and not to be regressed:

- **JavaScript never runs inside a tokio task's `poll`.** Each engine thread's
  top loop runs queued jobs one at a time, outside the scheduler; tasks only
  wait and route, and never touch a realm, a document or the shared
  `ScriptRuntime`. A job may park on `JsThread::wait` — a fresh `block_on` of
  the same `LocalSet` — so a synchronous host member (`adoptStyleSheet`, or a
  `require`) blocks JavaScript alone: tasks keep running, no other job does,
  and jobs queued meanwhile run in FIFO order afterwards. Nothing of a view is
  served outside a job: opening its realm is the view's first job, so a burst
  that arrived earlier is queued behind it, and a frame-post acknowledgement
  waits out whatever job of the group is parked. Boot parks for its entry
  not at all: it imports the entry by its URL (`create_lynx_view` resolved
  it, and the BTS entry, against the required `ViewSources::base_url` by URL
  rules before any request; a failure is the construction error
  `EngineError::InvalidUrl`), a task of the view completes
  that module from the pre-issued answer (as the fetcher answered it, with
  nothing prepended: `bobcat-source` registers a card's root prefixed with
  `MTS_CHUNK_PREAMBLE`, on the body's own first line; and the response URL
  as its `import.meta.url`; an answer that failed is
  `StartupFailed` carrying the fetcher's own error, and the module is never
  completed), the entry's own request
  never reaches the fetcher, that task names the entry (`__BobcatInitEntry`
  with the response URL) before completing it, and a Worker's script URL is
  joined in Rust, by URL rules, to the entry URL JavaScript holds and hands to
  `createWorker` (one that does not resolve starts nothing and throws a
  synchronous `SyntaxError`). The only thing boot waits on is inside its
  first `__FlushElementTree`: every listed author sheet, success or failure,
  mounted in listed order before the document is styled (a failed one is
  `StartupFailed(Script)` naming it, also where app code settled it first and
  caught the error: `DocumentSlot` keeps the first failure and throws it from
  every later settle). Before a painter binds the view, the flush holds its
  frame and returns, and `ScriptFinished` follows the first published frame.
  Until the sheets have settled the epilogue's `commit_if_dirty` skips rather
  than waits, so no frame is published without them.
  `consume_messages` on `bobcat-workers` never awaits the deliveries it
  queued, because `Terminate` is in band behind them.
- **Image reports commit at the painter's next frame post.** While a painter
  has bound the view, an entry entered through `owner::enter_holding` — a
  burst whose commands are all `ToMain::ImageEvents`, or any component-event
  delivery — holds its commit when it ran no JavaScript and applied no frame
  post (`DocumentSlot::commit_if_dirty`, `Published::commit_held`); the
  `load`/`error` the reports settled run in that delivery, before the frame
  that shows the image and before the resize, intersection and exposure
  deliveries the image's box owes (browser and web-core order), unless any
  entry that cannot hold (for example a timer, a `Settle`, a future's settle
  or an `@font-face` load) is already queued ahead of that delivery: it lays
  the document out and commits first (`crates/bobcat-core/docs/painter.md`).
  Every other entry commits as before, with what was held: one of those that
  ran JavaScript or applied a frame post, and every entry its caller did not
  mark as one that may hold, a `Settle` that a sibling view's checkpoint
  queues included. While a commit is held, script reads the geometry it will
  show: an entry that cannot hold lays the document out in
  `before_operation`, and one that may hold before it dispatches a name some
  listener in the document is registered for (so before it reads the `<svg>`
  box a `load` carries) or runs a due timer; read-back members still never
  lay out. The painter wants a frame: a window posts it at its next `vsync`
  (a window host calls `vsync` while `owes_frame` is true), an offscreen
  `post_frame` carries it, and `awaits_pictures` posts it itself (`capture`
  does not wait for it, so a host asks `awaits_pictures` first), each once
  the last post sent to the attached view was serviced; a painter that lets
  go of its view lets go of the held commit. An unbound view commits and
  holds its frame as before.
- **Only `StartupFailed` and `Panicked` end a view** (`EngineEvent::is_fatal`,
  which `LynxView::pump` ends a view on). Boot imports the entry inside a
  `try`/`catch` that raises what it caught again as an unhandled rejection, so
  an entry that throws is a `ScriptRunError` and boot still connects the BTS,
  renders and flushes; only the engine's own boot code fails boot's
  evaluation. `ScriptRunError`, `ListenerFailed` and `TimerFailed` are named
  by the kind of entry the failure happened in, during boot or after it, and
  none of them ends the view. Every panic reaches the embedder as `Panicked`
  through `EngineEvent::from_panic`; an input dispatch is not caught on its
  own, and a host member's panic is kept by `ScriptEngine` and resumed at the
  realm's next checkpoint, so a script that catches the bridge's "the host
  function panicked" does not stop it. A checkpoint error beside a failure an
  entry is already reporting is dropped with the other leftover rejections,
  never kept for the next entry.
- The BTS is a `Worker` named `lynx-bg` on the group's `bobcat-workers` runtime.
  A BTS failure is a nonfatal `EngineEvent::WorkerThrew` (it threw and still
  runs) or `WorkerEnded` (it ended without being told to) from the
  `ScriptSource::Worker` whose URL is `bobcat:bts` — never `StartupFailed`,
  never view teardown.
  `ScriptFinished` means MTS boot settled and says nothing about the BTS.
- A worker event names its worker by the `ScriptSource` the realm's
  `WorkerOwner` recorded when it allocated the key, and is reported before the
  JS `error` event. A key the script let go of (`terminate()`, collection)
  has no source and reports nothing; `close()` reports nothing.
- Every realm reports its own diagnostics: `bobcat:diagnostics` is written
  over the core pair, which sends `ScriptReported`/`ConsoleMessage` with the
  realm's `ScriptSource` through the realm's own `HostOutbox`. Nothing is
  relayed through MTS as a Worker message, so a realm's diagnostics are
  ordered only among themselves. `ScriptReported.level` is `"warn"`,
  `"error"` or `"fatal"`, and `"fatal"` ends nothing. A worker's global
  `console`, installed by `bobcat:worker` in a realm whose script imports
  it, is the module's (the BTS export is the same object); a plain
  `Worker` has no global `requestAnimationFrame` and imports
  `bobcat:animation-frame`'s. A BTS animation-frame,
  `queueMicrotask` or `fetchBundle` callback that throws is an uncaught
  exception (`WorkerThrew`); only the dispose hook and a misused
  `SelectorQuery` use `lynx.reportError`.
- Cross-thread messages are QuickJS structured clones. A refused value
  (function, `Symbol`, `Map`, `Set`, `RegExp`, `Error`, `DataView`, accessor)
  **throws synchronously at the send**. Do not add a custom codec, a deep
  clone, or a JSON-shaped degradation on top of it.
- Event dispatch: `terminus::link::Document::event_steps` builds the path; the host makes
  **one** `__BobcatDispatchEvent` call per event and the realm runs capture,
  bubble and the `global-bindEvent` pass itself. The host keeps no listener
  index — it is told only when a listener name's registration count crosses
  zero, and the painter holds a lock-free replica. `target.dataset` is
  re-read per delivery; no staleness guards exist.
- String and worklet handlers live in separate kind tables. String `__AddEvent`
  handlers publish snapshots carrying `dataset`/`id`/`uid`, never handles.
- A listener or timer callback that throws is nonfatal: `ListenerFailed` /
  `TimerFailed`, the walk continues, a repeating timer stays armed.
- `bobcat:module` is Node's algorithm in `packages/bobcat-element`, over two
  host members on `bobcat-internal:host`: `resolveModuleUrl(base, specifier)`,
  the normalizer an `import` uses, and `loadModuleSync(url, parameters)`, which
  resolves `url` against the view's `ViewSources::base_url` by URL rules in
  every realm (`require.rs`, through the `HostOutbox`), and whose
  bridge half compiles the source (in the given wrapper parameter list, named
  by the response URL) or JSON-parses it **before** evaluating the compiled
  script. Do not move the cache, the `module` object or resolution back into
  the shim, and do not hand source text to JavaScript.
- `bobcat:future`'s `Future` is one host-backed operation, read either way and
  only one: `wait(timeout?)` parks the job — the realm's token is the biased
  first arm, the deadline sits behind it, and a timeout **cancels nothing** —
  while `then` converts it to one Promise, delivered by the owner's epilogue,
  after which a `wait` is a `TypeError`. What a future settles to is a
  `HostValue`, never a realm value. Nothing in production registers one yet.
- A checkpoint drains the promise-job queue until empty, as a browser's
  microtask checkpoint does: no per-checkpoint job budget, no incomplete
  checkpoint for a later entry to resume. Readiness is MTS-only.
- Init data and global props are `Option<String>` JSON text Rust never parses.
  **No Rust JSON models** for JS-only payloads, and no walking Rust structs to
  build JSON for a JS call.
- `__InvokeUIMethod` and `__GetComputedStyleByKey` read the last layout pass
  and **never flush**: the caller decides when to `__FlushElementTree`, so a
  job that mutates and then measures sees the pre-mutation geometry.
- Not implemented on purpose: the `l-e-name` entry-name CSS guard (`__SetCSSId`
  ignores `entryName`), UI methods other
  than the base set's `boundingClientRect`, `scrollIntoView`,
  `scrollTo`/`scrollBy` and `focus`/`blur` and the kinds' methods
  `crates/bobcat-core/docs/page-policy.md` lists, import maps, import
  attributes, JSON *ESM*
  modules (`require` does parse a `.json` response), transfer lists.

## Reference repos

Shorthand `lynx/`, `lynx-stack/`, `Paws/`; absolute paths live once in AGENTS.md
"Reference repos".

- `lynx-stack/` — `packages/web-platform/web-core` is the closest existing
  implementation of this whole layer and the compatibility target; check for an
  `AGENTS.md` in the package you read.
- `lynx/` — `core/runtime` and the renderer's DOM/event directories (verify the
  paths) are ground truth for JS-facing native behavior.
- `Paws/` — implementation-pattern reference only, for the DOM/event half
  (`engine/src/events/`, `engine/src/hit_test/`).

## How to work

- This is the layer `lynx-reactlynx-compat` sits on. Keep the contract precise:
  what fires, in what order, on which thread. Where a tracking doc stops, read
  `web-core` and cite it — the dual-thread timing model is easy to get subtly
  wrong from memory.
- Native-Lynx vs web-core conflicts go to the **user** (AGENTS.md Standards
  policy), not into a silent decision.
- You cannot spawn subagents.
- Code goes in the crate that owns the behaviour (AGENTS.md "Where new code
  goes"), which can be outside the paths above. Put it there and say so in your
  report; do not write a local version in the crate you were working in.
- Before adding a parser, a value conversion, a keyword table or a helper,
  search `crates/terminus`, `crates/seldon` and `vendor/stylo` for an existing
  one and use it, widening its visibility if that is what it takes.

## Before finishing

- Format with `cargo fmt -p <crate>` per crate touched, never `cargo fmt --all`
  (it reaches `vendor/stylo`); then run CI's `./.github/scripts/fmt-check.sh`.
- `pnpm install --frozen-lockfile` and
  `pnpm --filter reactlynx-test-fixtures build` first — `bobcat-core`'s build
  compiles the realm runtime into `OUT_DIR`, so a stale install breaks cargo.
- `cargo clippy --all-targets -- -D warnings`.
- The wasm32 clippy of CI's `browser` job (the command and the Homebrew
  `llvm@22` `CC`/`CXX` are in `docs/testing.md`) whenever a change touches
  `cfg(target_arch = "wasm32")` or `cfg(panic = "abort")` code, or an API
  `crates/bobcat-wasm/src/browser.rs` uses: no native build type-checks either.
- `cargo test -p bobcat-core` — `tests/main_thread.rs` runs the emitted JS
  through the real realm, beside `startup`, `multi_view`, `web_bundle`,
  `style_sheets`, `src/main/runtime/{tests,worker_tests}.rs` and
  `src/background/tests.rs`.
- TypeScript changes: `pnpm test:type` and `pnpm --filter bobcat-element test`
  (Rstest). CI also asserts `packages/bobcat-element/dist` stays untracked.
- Screenshot goldens: `PRIME_RADIANT_UPDATE_SNAPSHOTS=1` only after looking at the
  PNG.
- The PR body needs before/after diagrams as SVG or PNG images, not Mermaid
  (`.github/pull_request_template.md`, AGENTS.md "Pull-request descriptions").
- In your report: each new file and why it is in that crate; anything you wrote
  that repeats existing code, with the reason; the checks you ran with their
  results, and the ones you did not run.
