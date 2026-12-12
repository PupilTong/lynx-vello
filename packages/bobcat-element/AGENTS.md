# packages/bobcat-element

Part of the agent guide; the root [AGENTS.md](../../AGENTS.md) holds the
mission, the standards and dependency policies, the workspace map, the
toolchain and testing. Read this file before reading or changing code under
`packages/bobcat-element`. Paths in backticks are relative to the repository root.

The dependency-free TypeScript sources of the ESMs `bobcat-core` preloads into
its QuickJS realms, one file per module. Both of a group's runtimes register
all twenty-nine, as `esm.rs`'s `BUILTIN_MODULES` lists them in the order of
`src/tsconfig.json`'s `paths` (a unit test holds the two equal):
`src/lynx-modules.ts` as `bobcat:lynx-modules`, `src/global-event-emitter.ts`
as `bobcat:global-event-emitter`, `src/selector-query.ts` as
`bobcat:selector-query`, `src/intersection-observer-module.ts` as
`bobcat:intersection-observer-module` (`lynx.createIntersectionObserver`'s
BTS half, importing nothing: web-core's built-in
`NativeModules.IntersectionObserverModule` and lynx-core's
`IntersectionObserverManager`/`IntersectionObserver` over it),
`src/element-papi.ts` as `bobcat:element`,
`src/main-thread-runtime.ts` as `bobcat:runtime`,
`src/intersection-observer.ts` as `bobcat:intersection-observer` (the MTS
half, web-core's `IntersectionObserverService` over the realm's
`createIntersectionObserver`, `observeIntersection` and
`dropIntersectionObserver` host members, with the `__BobcatIntersections`
export the host delivers entries to; see
`crates/bobcat-core/docs/events.md`), `src/frame.ts` as
`bobcat:frame` (what a `frame`'s `src` does in the realm that wrote it: the
fetch, the `ShadowRealm`, the call into the child), `src/frame-boot.ts` as
`bobcat:frame-boot` (a nested card's boot inside that child, its BTS Worker
included), `src/timers.ts` as
`bobcat:timers`, `src/abort.ts` as `bobcat:abort` (the DOM Standard's
`AbortController` and `AbortSignal`, installed as globals when imported:
`bobcat:runtime` imports it for the main-thread realm and a frame's child,
`bobcat:bts` for the BTS, a plain worker script itself; `AbortSignal.timeout`
waits through `bobcat:timers`'s `runAfter`, not the `setTimeout` global),
`src/future.ts` as `bobcat:future`, `src/module.ts` as
`bobcat:module`, `src/section-url.ts` as `bobcat:section-url`,
`src/bundle-fetch.ts` as `bobcat:bundle-fetch`, `src/diagnostics.ts` as
`bobcat:diagnostics` (every realm's `console` and `reportError`: the one value
formatting and the `lynx.reportError` level rule, over the core's diagnostics
pair; `bobcat:worker` also installs its `console` on a worker's global, so a
plain `Worker` has a global `console` and still no global
`requestAnimationFrame`),
`src/event-target.ts` as
`bobcat:event-target` (it also exports `reportException`, which hands an
exception to the reporter the realm's runtime installed; the `Event`,
`MessageEvent` and `CloseEvent` classes, none of them a global;
`domError`, the `Error` named after a `DOMException` that every module
here throws where the standard throws one; and `abortState` and
`signalOption`, the part of an `AbortSignal` that `addEventListener`'s
`signal` option reads, which element handles share),
`src/animation-frame.ts` as `bobcat:animation-frame` (every realm's
`requestAnimationFrame`/`cancelAnimationFrame`, the demand it sends the host,
and the `__BobcatBeginFrame` a vsync calls in any realm that asked for one),
`src/system-info.ts` as `bobcat:system-info` (`createSystemInfo`, where the
three runtime constants of `SystemInfo` are written), `src/record.ts` as
`bobcat:record` (`splitRecord`, the one reader of the `<utf16Length>:<text>`
records the host answers with: the Element PAPI's attribute and computed-style
answers, and the native module table the BTS is posted in `initialize`),
`src/native-modules.ts` as `bobcat:native-modules` (the native module
transport every realm kind links: `callNativeModule` over
`invokeNativeModule`, and the `__BobcatNativeModuleCallback` both engine
threads call with an answer), `src/cross-thread-context.ts` as
`bobcat:cross-thread-context`, `src/websocket.ts` as `bobcat:websocket` and
`src/event-source.ts` as `bobcat:event-source` (a worker realm's global
`WebSocket` and `EventSource`, each imported for its effect as
`bobcat:timers` is: `bobcat:bts` imports both after `bobcat:timers`, and a
plain worker script imports the one it wants; written over
`bobcat-internal:network`; `binaryType` is always `"arraybuffer"`, since
the engine has no `Blob`; see `crates/bobcat-core/docs/network.md`), `src/performance.ts` as `bobcat:performance`
(`lynx.performance`'s JavaScript half for both realm kinds: the four pipeline
hooks ReactLynx calls, unpacked into primitive host arguments, and the BTS's
`createObserver` over the `lynx.performance.onPerformanceEvent` global event,
whose entries the worker's `PerformanceReady` takes from the host as one
record string and folds into objects; see
`docs/performance-observation-design.md`), `src/worker.ts` as the `Worker`
class under `bobcat-internal`, `src/worker-runtime.ts` as `bobcat:worker`,
`src/background-thread-runtime.ts` as `bobcat:bts-runtime` and `src/bts.ts` as
`bobcat:bts` (the BTS bootstrap and a BTS realm's root module: it imports
`bobcat:worker`, `bobcat:timers`, `bobcat:websocket` and
`bobcat:event-source` itself and hands `bobcat:bts-runtime` the
loader of the view's BTS entry, which imports, one after another, the
`lynx:<name>` ES modules the module table flags `esm-before-entry` and then
the URL the `initialize` message names; `bobcat:bts-runtime`'s
`readNativeModuleTable` reads the table, three fields per module). They are
registered per runtime, because a source is runtime-wide and no value crosses
between two runtimes; which of them a realm can link is decided by the host
modules it declares, not by the table. `src/native.d.ts` declares the four
host modules' contracts and is the authoritative list of what
`bobcat-internal:host`, `bobcat-internal:worker`,
`bobcat-internal:native-modules` and `bobcat-internal:network` export, except the canvas members of
`bobcat-internal:host`, which `src/canvas-host.d.ts` declares on its own.

`src/canvas-host.d.ts` is the contract an embedder's native-module ES module
(`lynx:<name>`) is written against, beside the built-in modules: the
`BobcatCanvasNative` interface, `CanvasErrorName` and the canvas exports of
`bobcat-internal:host`; the member contract is in
`crates/bobcat-core/docs/canvas.md`. A change to a
canvas member's name, parameters or answer changes what embedder modules are
written against: update `canvas-host.d.ts` and the member list in
`crates/bobcat-core/docs/canvas.md` in the same change. A test in
`crates/bobcat-core/src/canvas/tests.rs` holds the file's exported names equal
to the ones the engine registers.

What core embeds, with `include_bytes!`, is QuickJS bytecode: TypeScript 7
compiles `src/*.ts` to JavaScript during the Cargo build, at `target: es2025`
— the language level the pinned QuickJS implements, so nothing is lowered.
Nothing later is written: the engine has no explicit resource management
(`using`, `Symbol.dispose`), decorators or `accessor`.
`bobcat-core/build.rs` then compiles each emitted module, under the specifier
`src/tsconfig.json`'s `paths` maps to it, to bytecode with the same
`quickjs-rust-bridge` the engine links, built for the build machine as a
build dependency (`Context::compile_module_bytecode`, source text stripped,
line information kept). A runtime registers the bytecode
(`Runtime::register_module_bytecode`, borrowed, never copied) and a realm that
imports a built-in reads it back (`JS_ReadObject`) instead of parsing and
compiling the text — about 25× cheaper, which is most of what made a realm's
boot cheap. QuickJS bytecode names atoms by text and has no pointer-sized or
endian-specific layout, so bytecode written on the build machine reads on
every target, Wasm included. `build.rs` invokes the package's build script
with an output directory under Cargo's `OUT_DIR`, so each target/profile owns
its emit and parallel builds never share a source directory. Cargo tracks the
sources, build script, TypeScript configuration and pnpm dependency files. Run
`pnpm install --frozen-lockfile` before Cargo; Node is a build dependency for
native and Wasm consumers alike. Generated JS and bytecode are not committed;
`pnpm --filter bobcat-element build` emits an ignored `dist/` for local
inspection, and QuickJS error lines refer to emitted JS, not TS. The Rstest
suite imports the same modules and verifies every named export.

The package owns the supported `__*` PAPI members and their web-core arities,
plus the Lynx tag vocabulary
(`wrapper`/`text`/`image`/`view`/`scroll-view`/`raw-text`/ `list`). It also
owns the value coercions web-core gets from the HTML DOM for free:
truthiness-not-null clearing for classes, ids, and inline styles,
`String(value)` for DOM attributes, and camelCase-to-kebab hyphenation of a
record-shaped inline style. Lynx attribute readback retains a separate typed
container copy, and datasets merge typed keys in the MTS handle, each entry
also written to the node as its `data-<key>` attribute (web-core's
`__AddDataset` text: no attribute for a falsy value, JSON for an object), so
`[data-<key>]` selectors match it in queries and stylesheets while readback
answers the typed value. Script (`__SetID` and `__SetAttribute`) is the sole
writer of `id` on elements — no Rust or UA component mutates an element's `id`
behind `bobcat-element`'s back — so each handle caches `id` locally (`null` on
handles created in the realm, lazily populated from the host once on
pre-existing host-wrapped handles such as a frame's page root), and `__GetID`,
`__GetAttributeByName(el, "id")`, selector-query `id` fields, and event target
descriptors read that cache without crossing to the host. Script (`__SetDataset`,
`__AddDataset`, and `__SetAttribute` for `data-*` attributes) is likewise the
sole writer of `data-*` attributes on elements — no Rust or UA component writes
`data-*` attributes behind `bobcat-element`'s back — so `datasetVersion === 0`
fast-paths `datasetOf` to `{}` without scanning attributes or calling
`__GetDataset`. BTS
`lynx.createSelectorQuery()` builds `NodesRef` tasks carrying selection tokens
over the existing Worker messages; MTS resolves those through the document's
selector engine, including the query root, and returns fields/path data, while
`setNativeProps` applies CSS/attributes and commits before the next request.
BTS `lynx.getElementById(id)` answers lynx-core's element over the selector
`#<id>`; its `animate` and the four operations after it travel as an
`animate` node query with no answer, which MTS runs as `__ElementAnimate`'s
own operation (`elementAnimate`) over a table of its own.
`invoke` answers `boundingClientRect` — the last layout pass's border box,
plus the element's `id` and `dataset` as native reports them —
`scrollIntoView` and CSSOM-View's `scrollTo`/`scrollBy` on every element, a pager's
`selectTab`, a swiper's `scrollTo`, a `scroll-view`'s `scrollTo`, `scrollBy`
and `getScrollInfo`, a `list`'s `scrollToPosition`, `scrollBy`,
`getScrollContainerInfo` and `getVisibleCells`, an `x-refresh-view`'s
`finishRefresh`, `finishLoadMore` and `autoStartRefresh`, a scroll
coordinator's `setFoldExpanded`, a `text`'s `getTextBoundingRect`, and a dialog's four methods, and fails every other method with
code 3, `METHOD_NOT_FOUND`, alongside the selection failures it already
delivered. A `canvas`'s `transferControlToOffscreen` is answered here, not
by the host's method table: `invokeUIMethod` calls `canvasTransferControl`
and then `canvasDetach`, and answers `{token, width, height}`, or code 7
for a canvas already transferred (`crates/bobcat-core/docs/canvas.md`,
"Cards"). No callback or document handle crosses into
Rust's Worker transport. See `docs/node-query-runtime.md` for the supported
fields, callback semantics and remaining boundaries.

The package also owns the `<list>` lazy-cell protocol
(`update-list-info` / `__UpdateListCallbacks`): `insertAction` writes
`<list-item l-list-placeholder>` nodes carrying platform info and marks the
list `l-lazy-cells` so UA CSS (`tree/list.rs`) keys placeholder sizing and
`overflow-anchor: none` on `[l-list-placeholder]` rather than `:empty`,
preventing empty built `<list-item />` cells from snapping back to `100cqh`
or their estimate. On `contentvisibilityautostatechange`, revealed placeholders
(`skipped: false`) build their cells through `componentAtIndex` and
`fillAround` (and `buildCell` strips `l-list-placeholder`), detaching the
listener once all placeholders are built (`countPlaceholders === 0`). A
placeholder whose `componentAtIndex` answers no number or throws keeps its
place, and its list gets `l-list-unanswered` from `buildCell`
(`markUnanswered`, the first time only, never removed), under which the UA
sheet size-contains none of the list's placeholders, so a revealed one
collapses and the region reaches the placeholders after it (ReactLynx's
`<list-item defer>`; `crates/bobcat-core/docs/element-papi.md`).

Realm-local `bobcat:event-target` listeners default to passive, including
boolean capture options. Only an explicit `passive: false` on a cancelable
`Event` permits cancellation in a listener. That choice stays in JS.

Element listeners are always passive. The segmented dispatch return
carries propagation and replanning only. A listener that stops and throws
reports the stop through `listenerErrorStop` before the original exception
leaves the realm. See `crates/bobcat-core/docs/events.md`.

A placeholder has no handle until script is handed it. A batch's
placeholders come from one host call, `createPlaceholders(list, positions,
...itemKeys)`, which creates each `list-item` with `l-list-placeholder` and
its `item-key`, inserts it at its position (an index into the list's element
children as the placeholders before it left them, the position the loop it
replaced read) and answers the ids; the rarer platform info
(`estimated-main-axis-size-px`, `full-span`, the sticky pair, the estimated
heights) is written after it with `setAttribute`. The ids are kept per list
in `handlelessPlaceholders`, a module map keyed by the list's node id, so
that the registry's cleanup still finds them once the list's handle is
gone. Everything of the batch that can run card code — reading an entry's
fields (a getter, a `Proxy`) and converting them (`Number`, `String`), and
the removal positions likewise — is read before the batch removes or
creates anything (`readPlaceholders`), and every id `createPlaceholders`
answers is filed before the first `setAttribute`: a card's code never sees
a list child that is neither held by a handle nor filed, and a throw while
reading changes nothing. The placeholder count (`countPlaceholders`) is
moved in a `finally`, by what the batch released and created before any
throw. A handle is minted (`mintPlaceholder`, adopted into the list's child
set) when `__GetChildren`, `__QuerySelector`/`__QuerySelectorAll`,
`__BobcatQueryNodes` or `__BobcatHandleOf` answers the placeholder, or when
a dispatch targets it (`resolveFirstTarget`, reading the host-supplied
`(candidateId, parentId)` pairs directly from `Node::parent_id` so shadow
`<slot>` steps on the event path never break placeholder minting); from then
on it is an ordinary handle, released by collection. Each looks in one list's
set, the node's parent's: `__GetChildren` reads the set of the element it was
called on, a dispatch reads the DOM `parentId` paired with each target
candidate, and the queries (`__QuerySelector`/`__QuerySelectorAll`,
`__BobcatQueryNodes`, `__BobcatHandleOf`) ask the host's `parentNode`, only
while some list holds a placeholder without a handle. `createPlaceholders`
rejects any target whose tag is not `"list"`. `parentNode` throws for a number that is no
node id; only `__BobcatQueryNodes`'s root and unique-id lookups, whose ids
the background thread names, take that error as no element
(`elementHandleNaming`). A placeholder without a handle that its cell
replaces (the run `fillAround` builds) or a batch removes is freed at once by
`releaseElement`, which detaches and drops it and counts no removal toward
the deferred collection, and the ones still in a list when the list's handle
is collected go with the list: the cleanup passes their ids to
`dropElement(list, placeholders)`. Each placeholder thus costs a set entry
where a handle cost an object, a `WeakRef`, an index entry and a registry
record, and a fill owes a collection only for the placeholders dispatches
handed out, not for every cell it built. The list's first delivery is the
exception in degree: it has no measured sibling, so it builds every revealed
placeholder alone, and each of those was handed to its dispatch (as in
`a_list_frees_the_placeholders_no_handle_names_without_owing_a_collection`,
a 100px list whose size-contained placeholders stand at `100cqh`). Item keys cross as one
argument each, so a batch above `PLACEHOLDER_BATCH` (16384) placeholders is
split: QuickJS refuses a call of more than 65,534 arguments.

The package also owns the event half: a handle is an `EventTarget`, its
listeners are closures filed on the handle itself under a realm-local symbol,
and `__AddEventListener` / `__RemoveEventListener` keep the standard's
registration identity (element, name, callback, capture) with its idempotence,
`once`, and case-insensitive names. Per-handle realm state (listeners,
`__AddEvent` handlers, the index bookkeeping, list callbacks) lives on the
handle object under realm-local symbols rather than in a `WeakMap` keyed by it:
QuickJS's `WeakMap` marks its values unconditionally, so a closure that
captured its own element would otherwise keep the handle, and through it the
whole subtree, alive for the life of the realm. The per-node dispatch, the
standard's `eventPhase`, and `once` are all resolved here, with only the event
changes of what a realm has registered for a name on an element crossing
to the host.

**Identity and lifecycle.** An element handle is a plain object carrying its
DOM `NodeId` under a realm-local symbol (web-core's `uniqueIdSymbol` shape) —
one object per element for its whole life, so every PAPI return of an element
yields the same object and no handle is ever minted after the first. There is
no `retain`: a future query member that has to answer with a handle for a node
whose handle has died must fail loudly. A dispatch does not fail on a step with
no handle: a list's placeholder, the one connected element that may have none,
is given its handle when it is the target (`firstHeldIndex`), and any other
step this realm holds no handle for is skipped, a target whose handle has died
included (`walkEvent`). `parentComponentUniqueID` and
`__CreatePage`'s arguments are accepted for PAPI shape and unused. Collection
is the only way a handle lets go of its element — web-core's model, where a
swept `WeakRef` is what ends a wrapper. Every non-page handle is registered
with a `FinalizationRegistry` whose cleanup calls the imported native
`dropElement`, which frees that element and, outside a shadow tree, nothing
else (inside one its element children go with it, `native.d.ts`); cleanup
runs as a pending job at the host's job checkpoints, and never at realm
teardown, which preserves the last committed tree. A collection comes from
QuickJS's allocation pressure, or from the runtime itself: ordinary removals
below `HIGH_WATERMARK_REMOVALS` (2048) schedule a coalesced deferred collection on
`bobcat-main` (`DeferredGc`, `JobKind::GarbageCollect`) after frame publication
and an idle slack window (debounced across active `begin_frame`/`vsync` bursts
up to `SOFT_WATERMARK_REMOVALS` or `DEFERRED_COLLECTION_MAX_AGE`), while
crossing `HIGH_WATERMARK_REMOVALS` in one batch triggers an immediate
synchronous safety collection — so the handles an unmount left behind are
finalized (including any caught in a cycle, which reference counting cannot
free) without stalling normal list updates on the critical frame path.

**The handle is the one thing that holds its element**, and the handle above it
is what keeps it alive while its element is on screen: every handle carries an
unordered strong `Set` of its children's handles, maintained by the six tree
mutations, and the page's handle is permanent, so every *connected* element's
handle is reachable from it. The link the other way is the owner's node id,
resolved through the same weak `NodeId`→handle index the dispatch side uses, so
no parent/child pair is a reference cycle and an unreachable subtree is freed
by plain reference counting. The set holds membership only; order is the native
tree's. An unmount is therefore `__RemoveElement` on the snapshot's root, which
takes it out of its parent's set, and then the card's own references going
away: the subtree's handles become unreachable together and each finalizes into
one free. A ReactLynx list handing a recycled cell's elements between snapshot
instances and deleting the old `__elements` array takes nothing away — those
elements are connected, so their handles are held above them. A list's
placeholders are the one kind of connected element that may have no handle:
the engine makes them and the card never names one until it is handed it, so
`element-papi.ts` keeps their ids and frees them itself (the lazy-cell
protocol above).

The JavaScript layer deliberately does not validate handles: a foreign handle
resolves to `undefined`, which the private native boundary rejects as a
JavaScript error before entering `terminus`. Native access is limited to named
imports from the native `bobcat-internal:host` ESM; the realm has no
`globalThis.bobcat`, no global `console`, and no DOM. Named exports are the only
Element-PAPI surface for transformed MTS entries; a local named Lepus chunk
receives the same names as the parameters of the body it is compiled as.
Rstest imports
the TypeScript directly, and TypeScript 7 checks the sources as a program with
`lib: es2025` and no ambient types, resolving each `bobcat:*` specifier to its
file through `paths` and declaring the four host modules' contracts in a
`.d.ts`.

`src/timers.ts` is the one module here that does install globals, because bare
`setTimeout`/`setInterval`/`clearTimeout`/`clearInterval` are how a card
reaches them. It keeps only the callbacks, filed under the id the host's
`setTimer` hands back; the schedule and HTML's `long` delay conversion and
nesting clamp are `bobcat-main`'s, and the first step of the epilogue that
follows every entry into a realm calls the module's `__BobcatRunTimer` back for
whatever is due — before that entry's commit, so a callback's mutation rides
the same frame. No deadline crosses the link and no host turn is owed for one.

`src/element-papi.ts` also exports `class Document` and the `PageConfig` its
constructor takes: the five page switches the boot module is written with,
which the constructor passes to the native `createDocument` as five booleans,
in `PageConfig`'s order. It is on no collection schedule at all, which is the opposite
of the element path in the same file.
