# web-core dual-thread runtime architecture

> Research: multi-agent sweep over `lynx/` and `lynx-stack/` (see [AGENTS.md](../../AGENTS.md) for the reference-repo shorthand and the W3C-first standards policy). Supersedes the earlier stub.

### Scope and what changed vs. the "obvious" starting point

The task brief pointed at `lynx-stack/packages/web-platform/web-core` and expected a plain TS main-thread/worker split. The package has since been substantially rewritten: the hot-path DOM/CSS/event logic is now a Rust→WASM core (`web-core/src/...`), with a thin TypeScript "client runtime" (`web-core/ts/client/...`) gluing it to the browser. Its own `AGENTS.md` (`lynx-stack/packages/web-platform/web-core/AGENTS.md`) documents this split and is the best first read for anyone touching this package. `web-mainthread-apis` (a package name that sounds like it should hold this logic) is now dead — it has only a `tsconfig.tsbuildinfo`, no `src/`; all main-thread element APIs live in `web-core` today. The actual ReactLynx reconciler that drives the element-tree mutations from application code lives in a third package, `lynx-stack/packages/react/runtime/src` (snapshot-based VDOM, opcode generation, worklets) — out of scope for this section's file-level citations but referenced for context since it's the thing that *calls* the APIs described below.

### The two "threads" are not what they sound like

Lynx's native engine has a main thread (UI/layout/rendering, synchronous, has direct element-tree access) and a background thread (BTS: runs the application/React logic, async, message-passing only). web-core's browser mapping is:

- **Main Thread Script (MTS) realm = a sandboxed same-origin `<iframe>`**, not the real top-level main thread and not a Worker. Created by `createIFrameRealm` (`lynx-stack/packages/web-platform/web-core/ts/client/mainthread/createIFrameRealm.ts`): a hidden `<iframe sandbox="allow-same-origin allow-scripts">` is appended into the `<lynx-view>`'s shadow root, its `srcdoc` posts a `"lynx:mtsready"` message back to the parent once its own document is alive, and the returned `JSRealm` exposes `globalWindow` (the iframe's `contentWindow`), `loadScript` (async, via a `<script src>` tag + `module.exports` convention) and `loadScriptSync` (synchronous, via a blocking `XMLHttpRequest` + inline `<script>` — used because Lepus/mts historically expects synchronous script evaluation). Rationale: MTS code needs synchronous, in-process access to the real DOM (to create/mutate elements at "native UI operation" latency) and its own isolated global scope (so it doesn't pollute/get polluted by the host page's `window`), but it is *not* meant to run arbitrary untrusted JS the way BTS's Worker sandbox is — hence "iframe, not worker."
- **Background Thread Script (BTS) = a real dedicated `Worker`.** Bootstrapped by `BackgroundThread.startWebWorker` (`lynx-stack/packages/web-platform/web-core/ts/client/mainthread/Background.ts`), which lazily creates a `new Worker(new URL('../background/index.js', ...), { type: 'module', name: 'lynx-bg' })` (or shares one keyed by `lynxGroupId` across multiple `<lynx-view>` cards — see `BackgroundThread.contextIdToBackgroundWorker`), then hands it one port of a `MessageChannel` in the worker-start message. The worker entry (`lynx-stack/packages/web-platform/web-core/ts/client/background/index.ts`) reads `SystemInfo`/init payload off the initial `onmessage` and calls `startBackgroundThread` (`.../background/background-apis/startBackgroundThread.ts`), which wraps the port in an `Rpc`, builds a `nativeApp` (`createNativeApp.ts`) and the global `lynx` object (`createBackgroundLynx.ts`), dynamically imports `@lynx-js/lynx-core/web` (the shared, target-agnostic React/Lepus bootstrap — vendored from `lynx/js_libraries/lynx-core` — that exports `loadCard`/`destroyCard`/`nativeGlobal`), and finally registers a handler so the *main* side's `BackgroundThreadStartEndpoint` RPC call triggers `loadCard(nativeApp, {initData, cardType, updateData: initData}, nativeLynx)`. This is where ReactLynx's actual render tree gets constructed inside the worker.
- Both realms are owned/orchestrated by a single `LynxViewInstance` (`lynx-stack/packages/web-platform/web-core/ts/client/mainthread/LynxViewInstance.ts`), instantiated per `<lynx-view>` element (`LynxView.ts`'s `LynxViewElement.#render()`). It holds `mainThreadGlobalThis` (the iframe's globalThis), `mtsRealm` (the `JSRealm` handle), and `backgroundThread` (the `BackgroundThread` wrapper around the worker + its `Rpc`).

### The RPC transport (this is the thing lynx-vello has to behaviorally replace)

`lynx-stack/packages/web-platform/web-worker-rpc/src/Rpc.ts` implements a `MessagePort`-based RPC layer used for *every* main↔background call. Two call shapes exist, both important to replicate the semantics of, not just the plumbing:

- **Async (`isSync:false`)**: `postMessage({name, data, sync:false, retId?})`; if the endpoint `hasReturn`, the receiver's reply is routed back through a synthetic one-shot "retId" endpoint and resolves a `Promise`. Handlers can be registered *after* a message arrives — `Rpc` caches unhandled messages by name (`#messageCache`) and replays them once `registerHandler` is finally called, and `Rpc.postMessage` itself queues outgoing messages until `setMessagePort` is called (both matter because MTS/BTS boot asynchronously and out of lockstep with each other — many endpoints are registered lazily via `registerHandlerLazy`, e.g. `registerUpdateDataHandler.ts` waits for `tt.updateCardData` to exist on the `NativeTTObject` before wiring the handler, buffering any `updateData` calls that raced ahead).
- **Sync (`isSync:true`)**: allocates a `SharedArrayBuffer`-backed `Int32Array` lock plus an optional result buffer, posts the message, then **blocks the calling thread** with `Atomics.wait(lockViewer, 0, 0)` until the other side's handler runs and calls `Atomics.store`/`Atomics.notify`. The result (JSON-stringified into the shared buffer) is decoded synchronously on wake. This is a *real* synchronous cross-thread call — it requires cross-origin-isolation (COOP/COEP) for `SharedArrayBuffer`, and it is how e.g. `__invokeUIMethod`/`__setNativeProps`/`__getPathInfo` get a return value back to BTS without the caller needing to `await`. **This is the single hardest primitive for lynx-vello to replicate behaviorally**: a native engine without two OS threads separated by a serialization boundary can trivially make these calls synchronous (they're just direct function calls in-process), but must still preserve the *ordering/timing* guarantees ReactLynx code implicitly depends on (e.g., that a BTS-side synchronous UI query reflects the main thread's state as of the last flush, not a stale or a future one).
- Every message is one of `RpcMessageData` (`{name, data, sync:false, retId?, hasTransfer?}`) or `RpcMessageDataSync` (`{name, data, sync:true, lock, buf}`) — i.e., the "protocol" is not a stable set of message *shapes* per feature, it's a single generic envelope wrapping a named, statically-typed endpoint (`createRpcEndpoint` in `RpcEndpoint.ts`), so from lynx-vello's point of view the thing to port is the *endpoint catalog* (below), not a wire format.

### What actually triggers a render / patch

There is no continuous "diff" loop. The flow is pipeline-oriented and push-based:

1. **Initial load**: `LynxView.ts`'s `#render()` creates the iframe realm, then `TemplateManager.fetchBundle` (`.../mainthread/TemplateManager.ts`) streams decoded template sections in from a dedicated **third** worker (the decode worker, `.../decodeWorker/decode.worker.ts` — separate from both MTS and BTS, purely for off-main-thread binary parsing) and calls back into `LynxViewInstance` per section: `onPageConfigReady` (installs the Element PAPIs + main-thread globals onto the iframe's `globalThis` — see `createElementAPI.ts`/`createMainThreadGlobalAPIs.ts`), `onStyleInfoReady` (pushes the decoded `StyleSheetResource` into the Rust `MainThreadWasmContext.push_style_sheet`), `onMTSScriptsLoaded` (evaluates the mts/"lepus" root chunk **inside the iframe**, synchronously, via `mtsRealm.loadScript`), then `onBTSScriptsLoaded` (registers the bts chunk with the worker's chunk cache and calls `backgroundThread.startBTS()`).
2. **`onMTSScriptsExecuted`** (called right after the root mts chunk runs) calls `this.mainThreadGlobalThis.renderPage?.(processedData)` then **`this.mainThreadGlobalThis.__FlushElementTree()`** — this is the actual "commit" signal. `renderPage`/`__FlushElementTree` are functions the mts/lepus bundle defines and calls; `__FlushElementTree`'s *implementation*, provided by web-core (`createElementAPI.ts`'s returned object), is where the freshly-built `page` element is appended into the shadow root, `dispatch_start`/`layout_start`/`ui_operation_flush_start/end` timing marks are emitted, the lynx-view's `load` event fires, and per-element exposure (`uiappear`/`uidisappear`) status is recomputed and enabled/disabled events flushed.
3. **Subsequent updates**: BTS calls `updateData`/`updateGlobalProps`/`updateCardData` (React state changes, `lynx.updateGlobalProps`, `<lynx-view>.updateData()`), which RPC over to `LynxViewInstance.updateData`/`updateGlobalProps`; these in turn call the mts realm's `updatePage`/`processData` — again mts-defined functions — which mutate the DOM via the Element PAPIs and are expected to end with another `__FlushElementTree()` call (a "pipeline"; `pipelineOptions.pipelineID` threads through the whole timing chain visible in `markTiming` calls). **The main thread never diffs anything itself** — the ReactLynx runtime in the worker (packages/react/runtime) does the vdom/snapshot diffing and emits a sequence of granular element-API calls (`__CreateElement`, `__SetAttribute`, `__AppendElement`, `__SwapElement`, …) which mts executes as "Leo Assembly" opcodes (see `web-core/src/leo_asm` and `AGENTS.md`'s description) directly against the Rust `MainThreadWasmContext`, which owns a `unique_id -> WeakRef<HtmlElement>` map (`main_thread_context.rs`) and mutates the real DOM element-by-element as each opcode streams in — followed by exactly one `__FlushElementTree` per pipeline.
4. **Events flow the opposite direction.** A real DOM event (click, touch, scroll…) is captured by a single delegated listener the wasm core registers per-event-name the first time any element asks for it (`MainThreadWasmContext::enable_event` → `mts_binding.add_event_listener`), then dispatched by unique-id bubble path through `dispatch_event_by_path`/`common_event_handler` (`event_apis.rs`) — an explicit two-phase capture-then-bubble walk over `capture-bind`/`capture-catch`/`bindevent`/`catchevent`, matching Lynx's own event model (allowlisted "reactive" element events, e.g. list-refresh events, plus a `global-bindevent` fan-out independent of the DOM path). For each matching handler it calls back into JS via `RustMainthreadContextBinding` (`js_binding/mts_js_binding.rs`): `publish_event` (cross-thread — this posts an async RPC message, `publishEventEndpoint`/`publicComponentEventEndpoint`, into the BTS worker, where `tt`'s registered handler ultimately calls the React event handler) or `publish_mts_event` (a "worklet" handler — runs synchronously in-process inside the iframe realm, never crosses to BTS at all). This bind/catch/capture terminology and the worklet-vs-cross-thread branch is drawn straight from Lynx's native event model — a native lynx-vello implementation needs the same two-tier (in-thread worklet vs. cross-thread bind) event routing, not just "one event bus."

### Message/API catalog

All endpoints are declared once in `lynx-stack/packages/web-platform/web-core/ts/client/endpoints.ts` via `createRpcEndpoint(name, isSync, hasReturn, hasReturnTransfer?)`; every one of them is async in the current codebase (`isSync: false` for all), so the only calls that use the true blocking `Atomics.wait` path are ones that pass `isSync: true` to `createRpcEndpoint` directly — the only such caller found is the low-level primitive itself (`Rpc.invoke`'s sync branch), i.e. the framework exposes it as a mechanism but the current endpoint catalog doesn't exercise it (unlike native Lynx JSI, which does have true synchronous bridge calls) — **flag for lynx-vello**: don't assume the web target needs a synchronous cross-thread hop for anything currently listed here; treat "async round-trip" as the default and only special-case where genuinely needed (e.g. some `invokeUIMethod`/`getPathInfo`/`setNativeProps` callers expect a callback, implemented here as ordinary async promises, not the SharedArrayBuffer path).

| Message/API | Direction | Purpose | Source refs |
|---|---|---|---|
| `BackgroundThreadStartEndpoint` ("start") | main → bg | Signals BTS to call `loadCard(...)`, i.e. boot the ReactLynx app once both mts root chunk and bts chunk are loaded | `web-core/ts/client/endpoints.ts`; `.../mainthread/Background.ts` (`startBTS`); `.../background/background-apis/startBackgroundThread.ts` |
| `updateDataEndpoint` ("updateData") | main → bg | Push new page data (`<lynx-view>.updateData()` / `processData`) into the React tree; resolves once BTS's `updateCardData` returns | `endpoints.ts`; `Background.ts`; `crossThreadHandlers/registerUpdateDataHandler.ts` |
| `updateGlobalPropsEndpoint` | main → bg | Propagate `globalProps` changes | `endpoints.ts`; `Background.ts`; `registerUpdateGlobalPropsHandler.ts` |
| `sendGlobalEventEndpoint` | main → bg | `<lynx-view>.sendGlobalEvent()` → `GlobalEventEmitter` in BTS | `endpoints.ts`; `LynxView.ts` (`sendGlobalEvent`); `Background.ts` |
| `dispatchJSContextOnMainThreadEndpoint` / `dispatchCoreContextOnBackgroundEndpoint` | main ↔ bg (paired) | Generic typed event channel between mts's `getJSContext()` and bts's `lynx.getCoreContext()` (`LynxCrossThreadContext`), used for framework-internal signals like `__OnNativeAppReady`, `__OnLifecycleEvent`, `__OnDynamicJSSourcePrepared` | `LynxCrossThreadContext.ts`; `main_thread/client/main_thread_context.rs`/`createElementAPI.ts` (`__FlushElementTree` dispatches `__OnNativeAppReady`) |
| `publishEventEndpoint` / `publicComponentEventEndpoint` | main → bg | Deliver a DOM-originated, cross-thread-bound event (`bindevent`/`catchevent`/`global-bindevent`) to the React event handler registered in BTS | `endpoints.ts`; `event_apis.rs` (`publish_event`); `mts_js_binding.rs`; `crossThreadHandlers/registerPublicComponentEventHandler.ts`, `registerPublishEventHandler.ts` |
| `callLepusMethodEndpoint` | bg → main | BTS invokes a named function that mts's Lepus/root-chunk globalThis exposes (framework hook, not element-API) | `endpoints.ts`; `Background.ts` (`startBTS` handler); `createNativeApp.ts` |
| `invokeUIMethodEndpoint` (`__invokeUIMethod`) | bg → main | React calls an imperative element method (e.g. custom-element method, `scrollTo`) by selector/unique-id | `endpoints.ts`; `crossThreadHandlers/registerInvokeUIMethodHandler.ts`; `mainthread/elementAPIs/createInvokeUIMethod.ts`; `queryNodes.ts` |
| `setNativePropsEndpoint` (`__setNativeProps`) | bg → main | React sets DOM attrs directly on a queried node (bypassing the normal element-tree diff), e.g. list item recycling fast-path | `endpoints.ts`; `crossThreadHandlers/registerSetNativePropsHandler.ts` |
| `getPathInfoEndpoint` (`__getPathInfo`) | bg → main | Resolve a node-path/ancestor-chain query for a selector/unique-id | `endpoints.ts`; `crossThreadHandlers/registerGetPathInfoHandler.ts` |
| `selectComponentEndpoint` (`__selectComponent`) | bg → main | Locate/select a component subtree by id selector | `endpoints.ts`; `crossThreadHandlers/registerSelectComponentHandler.ts` |
| `triggerComponentEventEndpoint` (`__triggerComponentEvent`) | bg → main | Fire a component-level custom event on the target's rendered DOM | `endpoints.ts`; `crossThreadHandlers/registerTriggerComponentEventHandler.ts` |
| `triggerElementMethodEndpoint` (`__triggerElementMethod`) | bg → main | Run an imperative element method, currently used for `element.animate()` orchestration. Here: the `animate` node query over the Worker messages (`docs/node-query-runtime.md`) | `endpoints.ts`; `background-apis/createElement.ts`; `crossThreadHandlers/registerTriggerElementMethodEndpointHandler.ts` |
| `nativeModulesCallEndpoint` / `napiModulesCallEndpoint` | bg → main | Bridge to host-app "Native Modules"/NAPI modules (arbitrary embedder-provided sync/async JS functions), the web analogue of Lynx's native-module bridge | `endpoints.ts`; `crossThreadHandlers/registerNativeModulesCallHandler.ts`, `registerNapiModulesCallHandler.ts`; `background-apis/createNativeModules.ts`, `createNapiLoader.ts` |
| `getCustomSectionsEndpoint` | bg → main | Read a named custom template section's decoded content | `endpoints.ts`; `crossThreadHandlers/createGetCustomSection.ts` |
| `markTimingEndpoint` / `postTimingFlagsEndpoint` | bg ↔ main | Perf/timing telemetry: main batches `markTiming` calls (debounced via `setTimeout`) to bg; bg posts named "timing flags" set by `__SetPipeline`-style app code back to main | `endpoints.ts`; `Background.ts` (`markTiming`/`flushTimingInfo`); `createElementAPI.ts` (`__FlushElementTree` posts flags) |
| `reportErrorEndpoint` | bg → main | Surface an uncaught BTS error as the `<lynx-view>` `error` DOM event | `endpoints.ts`; `Background.ts`; `LynxViewInstance.reportError` |
| `dispatchLynxViewEventEndpoint` | bg → main | Generic escape hatch for BTS to dispatch an arbitrary named `CustomEvent` on the host `<lynx-view>` element | `endpoints.ts`; `Background.ts` |
| `queryComponentEndpoint` / `fetchExternalBundleEndpoint` | bg → main | Lazy-load another `.web.bundle` (dynamic component / `lynx.fetchBundle`), decoded via the same TemplateManager+decode-worker pipeline | `endpoints.ts`; `LynxViewInstance.queryComponent`/`loadExternalBundle`; `Background.ts` handlers |
| `updateBTSChunkEndpoint` | main → bg | Register a lazily-loaded bundle's bts JS chunks into the worker's chunk cache so `lynx.loadScript`/import machinery can find them | `endpoints.ts`; `createNativeApp.ts`; `Background.ts` |
| `updateI18nResourcesEndpoint` / `dispatchI18nResourceEndpoint` | bg ↔ main | Sync i18n resource tables between the host page and BTS's `_I18nResourceTranslation` | `endpoints.ts`; `mainthread/I18n.ts`; `background-apis/crossThreadHandlers/registerUpdateI18nResource.ts` |
| `switchExposureServiceEndpoint` | bg → main | Toggle whether `uiappear`/`uidisappear` exposure tracking (IntersectionObserver-driven) is active. lynx-vello: the same hop is the BTS runtime's `switchExposure` message, answered by MTS with the `switchExposure` host member (2026-10-11) over the elements that MTS realm registered, so it switches its own card alone (2026-10-20) | `endpoints.ts`; `mainthread/ExposureServices.ts`; `Background.ts` |
| `intersectionObserverCommandEndpoint` | bg → main | One `NativeModules.IntersectionObserverModule` call (`create`, `relativeTo`, `relativeToViewport`, `relativeToScreen`, `observe`, `disconnect`), run by `IntersectionObserverService` over the browser's `IntersectionObserver`. lynx-vello (2026-12-10): the BTS runtime's `intersectionObserver` message, run by `bobcat:intersection-observer` over the realm's intersection host members | `endpoints.ts`; `background-apis/createIntersectionObserverModule.ts`; `mainthread/IntersectionObserverService.ts`; `Background.ts` |
| `dispatchIntersectionObserverEventEndpoint` | main → bg | One entry the service's notify rule let through, to lynx-core's `onIntersectionObserverEvent(observerId, callbackId, payload)`. lynx-vello: the `intersectionObserverEvent` runtime message, to `app.onIntersectionObserverEvent` | `endpoints.ts`; `background-apis/createNativeApp.ts`; `mainthread/IntersectionObserverService.ts` |
| `reloadEndpoint` | bg → main | Ask the host to reload the current card | `endpoints.ts`; `crossThreadHandlers/registerReloadHandler.ts` |
| `disposeEndpoint` | main → bg | Tear down BTS (`destroyCard`, lifecycle teardown) as part of `LynxViewInstance[Symbol.asyncDispose]` | `endpoints.ts`; `Background.ts`; `background-apis/crossThreadHandlers/registerDisposeHandler.ts` |
| `dispatchNapiModuleEndpoint` | main → bg | Deliver a NAPI-module-originated event/callback into BTS | `endpoints.ts`; `background-apis/createNapiLoader.ts` |
| (non-RPC) `postMessage("lynx:mtsready")` | mts iframe → parent window | One-shot readiness signal from the sandboxed iframe's inline bootstrap script so `createIFrameRealm` knows the realm is safe to use | `createIFrameRealm.ts` |
| (non-RPC) initial `Worker.postMessage(WorkerStartMessage, [port2])` | main → bg | One-time worker bootstrap payload: transfers the `MessageChannel` port plus `systemInfo`/`initData`/`globalProps`/`cardType`/`customSections`/module maps/`entryTemplateUrl`; everything after this goes through `Rpc` | `Background.ts` (`startWebWorker`); `background/index.ts`; `types/WorkerStartMessage.ts` |

### Notes for lynx-vello / W3C-divergence flags

- **Event model**: the capture/bubble split with allowlisted "reactive" events and a separate `global-bindevent` channel independent of the DOM tree path is Lynx-specific, not a W3C DOM event-model concept (W3C capture/bubble is purely tree-structural; there's no standard "global" event fan-out orthogonal to the tree). This is intentional Lynx behavior to replicate as-is (not a case where the brief's W3C-preference applies — it's an application-level pub/sub feature layered on top of, not replacing, standard dispatch).
- **Worklet vs. cross-thread event handlers** (`add_run_worklet_event` vs `add_cross_thread_event`, `publish_mts_event` vs `publish_event` in `event_apis.rs`) is the concrete mechanism lynx-vello must reproduce for its "gesture/worklet" story: worklet handlers must run synchronously in the same execution context as layout/DOM (mirrored by mts/iframe here), while ordinary bind handlers are always an async hop to the app-logic thread — this maps directly onto lynx-vello's native/main split even without literal OS threads.
- **Synchronous cross-thread calls via `Atomics.wait`/`SharedArrayBuffer`** are a real, intentional blocking primitive in the RPC layer (available, even if the current endpoint table doesn't use `isSync:true` anywhere) — flag this as a *browser-environment workaround*, not a behavior lynx-vello needs to reproduce mechanically: a native engine can make the equivalent calls (e.g. a background-thread synchronous UI query) trivially synchronous in-process. What must be preserved is the *ordering contract* — a "synchronous" query from application logic must observe exactly the main-thread state as of the most recent completed flush (not a torn/partial state mid-mutation), which is what the blocking wait effectively guarantees here by construction (the main thread can't be doing anything else while parked in `Atomics.wait`... except it isn't parked, the *caller* is; the main thread side runs the handler and replies — so the invariant is "handler runs to completion with a consistent, fully-flushed element tree," which lynx-vello should guarantee via its own scheduler instead of literal atomics).
- **No standard IPC framing to imitate**: because every endpoint shares one generic envelope (name + args + optional sync/return metadata), lynx-vello's job is to port the *endpoint catalog and its call/response semantics* (which calls are fire-and-forget vs. awaited, which cross a "thread" boundary vs. stay in-process/worklet), not the `postMessage`/`MessagePort` transport itself, which has no equivalent need in a single-process native engine — the transport should collapse to direct function calls or an internal task-queue, while the *endpoint semantics table above* becomes the contract lynx-vello's scheduler must uphold (e.g., still batch `markTiming` the way BTS does, still gate DOM mutation visibility on an explicit "flush" boundary matching `__FlushElementTree`, still keep worklet handlers off the async event queue).
- **`__FlushElementTree` as the sole commit boundary** is the key behavioral rule to carry over verbatim: lynx-vello's native renderer should likewise expose exactly one explicit "commit/flush" call that (a) is the only point at which pending element-tree mutations become visible/paint-eligible, (b) is where timing marks and exposure (`uiappear`/`uidisappear`) recomputation happen, and (c) is what unblocks the very first page attach (`page && !page.parentNode` gate in `createElementAPI.ts`). There is no implicit per-mutation reflow/rerender in this model — batching all mutations between flushes is load-bearing for both performance and (likely) for exact ReactLynx timing-hook compatibility.

---

## Also see

Scope note: this is the primary spec for `.claude/agents/lynx-js-runtime-bridge.md` and informs `.claude/agents/lynx-reactlynx-compat.md`.

## Bobcat Worker construction (2026-09-09)

The engine now exposes `import { Worker } from "bobcat-internal"` on the main
realm. Construction sends one `WorkerStart` from the view's task on
`bobcat-main` to `bobcat-workers`, which spawns **one task per worker realm**;
that message carries everything the worker will ever be given — its key, its
name, its URL, the receiving end of its message channel, the sender its events
go back on, which is the creating view's own channel, its own cancellation
token, and the `HostOutbox` it asks the view's host through. The
worker's realm opens as that message is served and loads the module at its
URL as its root module, the way an `import()` of the URL would; nothing is
written around the script. The worker asks the view's fetcher for the script
itself, as its realm boots, and completes the root module from the answer as
it does any import, without a main-thread turn; a script that cannot be
loaded is reported as `WorkerThrew` and the worker stays
(`deviations.md`). The engine installs no global scope: a
worker script imports `bobcat:worker` for `self`, `postMessage` and
`onmessage`, and `bobcat:timers` for the timer globals, and a message posted
to a realm in which `bobcat:worker` never ran is dropped without a report. Early messages queue in the worker's own
task until the script has run, a terminate the worker has read before the job
that completes its script runs means the script never runs, and parent message/error listeners and termination are supported. This is the worker transport needed
under the BTS integration above; it does not yet install the ReactLynx BTS
bootstrap or RPC ports. The Context MVP below builds on it. Its event/lifetime model follows
the [HTML Worker interface](https://html.spec.whatwg.org/multipage/workers.html#dedicated-workers-and-the-worker-interface),
with the current module-only, structured-clone scope and cooperative
termination recorded in `../runtime-architecture.md`.

## Bobcat BTS Context MVP (2026-09-09)

After it awaits the import of the entry by its URL, boot creates a BTS Worker on the group's
existing `bobcat-workers` thread with `new Worker("bobcat:bts")`. The host is
asked for nothing to start it: `bobcat:bts` is a registered module, the
engine's own source, which the realm's own loader loads, and it is the BTS
realm's root module, as every worker's root module is the module at its URL.
It imports `bobcat:worker` and `bobcat:timers`
itself, which is where the BTS's global scope and timers come from. The BTS
is a dedicated worker whose URL is `bobcat:bts`: every worker is started from
the same kind of `Start`, and the BTS differs only in its URL, which the
source its diagnostics are named by carries. `ViewSources.background_entry`
selects an optional module; native/browser XML adapters supply the
background section's URL, where `bobcat-source` registered the section as the
`CommonJS` chunk web-core runs it as, prefixed with `BTS_CHUNK_PREAMBLE`. The MTS
realm posts that URL to the BTS in the
first message, `initialize`, beside the page data, its own `SystemInfo` and
the view's native module table. The `bobcat:bts` bootstrap hands
`bobcat:bts-runtime` a loader that imports the entry that message names when
the second message, `start`, arrives: the MTS realm posts it after its render,
in web-core's order (start message before `renderPage`,
`BackgroundThreadStartEndpoint` after it). The application entry has its
bindings, `lynx` included, from `bobcat:bts-runtime`: a card body — a compiled
body or an XML background script — through the `BTS_CHUNK_PREAMBLE`
`bobcat-source` prepended, and a raw entry through its own import;
`globalThis.lynx` stays absent on both sides. Application source is
neither prefetched nor included in the bootstrap. The entry is loaded through
the view's ResourceFetcher like any other worker import. Without an entry, the
built-in BTS environment still starts. A compiled bundle's BTS entry is the
boot script `bobcat-source` writes: it registers the container's URL and
`lynx.requireModule`s its `/app-service.js`, whose body starts the card, as
lynx-core's `_$executeInit` runs it through the `{init}` wrapper web-core's
`loadScript` answers.

The implemented pair is MTS `lynx.getJSContext()` ↔ BTS `lynx.getCoreContext()`.
This is a Lynx-only protocol, despite the `dispatchEvent` name:

- `dispatchEvent({type, data})` sends to the peer and immediately returns `3`.
- Receive dispatches by type with `data ?? {}`, using the existing EventTarget
  listener methods. It does not echo or retain an event for a future listener.
- Context `postMessage` does not send: web-core leaves it unimplemented.
- Before MTS connects its Worker, queued events retain references; after
  connection, the structured-clone Worker transport snapshots each send.
- A worker's own task queues incoming events until its BTS entry evaluation
  finishes, preserving the opportunity to install listeners first.

Evidence: `lynx-stack/packages/web-platform/web-core/ts/client/LynxCrossThreadContext.ts:35-59`;
`web-worker-rpc/src/Rpc.ts:82-103,184-190,245-260,482-487`;
`web-core/tests/cross-thread-context.spec.ts:81-335`. The MTS Context exists in
`mainthread/Background.ts:114-123` before entry evaluation. BTS starts its
receive endpoint from `background/background-apis/createNativeApp.ts:110-136`
after the app script installs listeners (`lynx/js_libraries/lynx-core/src/appManager.ts:51-62`).
Native `ContextProxy::PostMessage` does send a `message` event, unlike web-core
(`lynx/core/runtime/common/bindings/event/context_proxy.cc:72-76`); this MVP
follows the web target. Structured clone, transfer lists, other Context
directions, framework hydration and Lynx Core bootstrap
remain pending. See `../runtime-architecture.md` for lifetime/error boundaries.

## Bobcat lifecycle and event bridge (2026-09-09)

Implemented Lynx-specific contracts:

- After entry import, call a function-valued `globalThis.renderPage` first;
  otherwise emit engine `__RenderPage` with raw `processedData`. This priority
  follows the user's explicit choice; current web-core checks engine listeners
  first (`mainthread/LynxEngineContext.ts:247`).
- MTS `__OnLifecycleEvent(data)` sends a Context event and BTS dynamically
  invokes `lynx.getApp().OnLifecycleEvent(data)` with the app as receiver
  (`createMainThreadGlobalAPIs.ts:87`, `lynx-core/src/app/app.ts:984`).
- String `__AddEvent` handlers publish snapshots through `publishEvent`;
  `publicComponentEvent(componentId, handlerName, event)` preserves explicit
  component identity. Both hooks are looked up at delivery and buffer until
  first installed (`web-worker-rpc/src/Rpc.ts:303,350`). Current Bobcat PAPI has
  no `__CreateComponent`, so it cannot produce a non-page component ID. Do not
  reinterpret `parentComponentUniqueID` as that ID (`element_apis/event_apis.rs:321`).
- BTS `getNativeApp().callLepusMethod(name, data, callback?)` calls the current
  MTS global function and awaits its result before the optional callback;
  exceptions report an error without invoking that callback. No engine
  `__CallLepusMethod` fallback exists (`mainthread/Background.ts:195`).
- An explicit JS engine `__DestroyLifetime` event forwards to the current BTS
  `app.callDestroyLifetimeFun()` with the app receiver and no arguments. It
  performs only framework hook delivery; Rust teardown and Worker ownership
  are unchanged, and outstanding Lepus callbacks remain live. The automatic
  dispose sequence in web-core is not adopted in this JS-only bridge.

The existing raw render payload is retained by explicit user decision. The
reference engine's positional-argument array is not introduced here; existing
consumers and render tests continue to receive the processed value directly.

These calls reuse ordinary Worker messages and their structured-clone
transport; module loading, Lynx Core
bootstrap, component creation and global event fan-out remain separate work.
