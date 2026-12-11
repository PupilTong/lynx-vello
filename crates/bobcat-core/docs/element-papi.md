# bobcat-core: The Element PAPI runtime

Part of the agent guide for `crates/bobcat-core`; the index
[crates/bobcat-core/AGENTS.md](../AGENTS.md) lists the other topics, and the
root [AGENTS.md](../../../AGENTS.md) holds the mission, the standards and
dependency policies, the workspace map, the toolchain and testing. Paths in
backticks are relative to the repository root.

The members that answer with a string list encode it in the return string,
since the boundary's value type carries no array: `attributeNames` and
`getComputedStyleMap` as the `<utf16Length>:<text>` record `splitRecord` reads,
the latter a flat name-then-value sequence. The members that pass or return
`NodeId` lists — `childElementIds`, `queryElementIds`, `replaceElements`,
`setCssIds`, and `switchExposure` — use packed native-endian `f64` values inside
a zero-copy adopted `ArrayBuffer` (`Float64Array` on the JavaScript side)
rather than comma-joined decimal strings. Multi-element `__SetCSSId` calls
coalesce into `setCssIds`, and `__CreateRawText` crosses in one `createRawText`
call. `callElementMethod` answers a number when the method has no data:
the status code, `0` for a success, `3` for no such method, `4` for params
it refused, `7` for a state that refused it (a dialog's
`InvalidStateError`), `8` for an operation that failed; a method with data,
`boundingClientRect` included (`left`, `top`, `width`, `height`), answers a
length-prefixed record whose first field is the code. It matches no name
itself: every name is the element's component's
`terminus::link::CustomElement::invoke`, reached through
`Document::invoke_element_method`, and on its `NotFound` the base set every
element has (`tree::base_methods`: `boundingClientRect`, `scrollIntoView`,
`scrollTo`, `scrollBy`). The params cross as JSON text, and as the empty
string for `boundingClientRect`, which reads none.

Each call is a plain owner-thread mutation, and `__FlushElementTree` runs the
style + layout + paint commit and publishes one immutable `Arc<CommittedFrame>`
on the view's watch. `Node`'s arena backpointer is a raw pointer, so a
`Document` is not `Send`, and its realm never leaves `bobcat-main`. The
boundary validates primitive arguments, live IDs and tree-mutation
preconditions before entering `terminus`, returning misuse as a JavaScript exception
(unexpected internal panics remain fatal on abort-only Wasm). An unflushed
batch may present once its evaluation ends — web-core's visibility model.

Beside the host module, both runtimes register the same built-in ESM sources
in QuickJS's loader: `build_runtime` registers `BUILTIN_MODULES`, the one table
in `esm.rs` beside the specifiers, and the list with its TypeScript sources is
in `packages/bobcat-element/AGENTS.md`. A realm's host modules decide
which of them it can use. A module written for the other realm kind fails at
link with a `SyntaxError` naming a member its realm's `bobcat-internal:host`
lacks (a worker importing `bobcat:element`, `bobcat:runtime` or
`bobcat-internal`), or at load with a `ReferenceError` naming a host module
its realm does not declare (an MTS realm importing `bobcat:worker`,
`bobcat:bts-runtime` or `bobcat:bts`, each of which imports
`bobcat-internal:worker`).
`build_runtime` also reserves the prefixes `ENGINE_MODULE_PREFIXES`
(`bobcat:`, `bobcat-internal:`), so any other name under them — one no runtime
registered and no realm declared — fails its `import` or `require` in the
realm with a `ReferenceError` and is never sent to a fetcher.
`build_main_runtime`, which `bobcat-main` builds its runtime with, reserves
`lynx:` (`NATIVE_MODULE_ESM_PREFIX`) as well, the prefix of a native module's
ES module, which only a worker realm loads; the worker runtime does not
reserve it, and its driver answers a `lynx:` request from the view's
bytecode instead of the fetcher (`docs/resource-protocol.md`).
`bobcat-internal`, which has no colon, is registered on both runtimes, so an
`import` of it always finds its source and never reaches a fetcher. The
reserved prefixes do not cover it, though: a `require` of it in a realm that
has not imported it still goes to the host's synchronous loader, which asks
the fetcher for it. `bobcat:bts` is the BTS Worker's URL, a registered module
like the rest; `bobcat:boot` is the MTS boot module's own specifier, evaluated
once per realm and never registered. A worker realm has no module of the
engine's own around its script: its root module is the module at its URL,
loaded by that URL, and for a URL the realm has no source for that load is a
module request the worker makes and completes as any import's, under the
request URL, as a module of its own realm, so it is never registered on the
runtime, keeps its own line
numbers, and runs with its response URL as `import.meta.url`. The Element module
imports native operations directly from `bobcat-internal:host`; no host object
and no element member is installed on `globalThis`.

The PAPI runtime exports the supported Element PAPI only as named ESM bindings,
which a card's entry receives through the import `bobcat-source` prepends to
its body, and **the header table of `packages/bobcat-element/src/element-papi.ts`
is the authoritative enumeration** — it names every member and what backs it, and
`MTS_CHUNK_PREAMBLE` in `esm.rs` imports exactly that set. By kind:
every ReactLynx Snapshot constructor, `__CreateFrame` included; all six tree
mutations; the properties and queries a Snapshot's `create`/`update` functions
write through and read back, among them `__SetInlineStyles` and the name-based
`__AddInlineStyle`, with `__SetCSSId` writing `l-css-id`; the readback pair
`__InvokeUIMethod`, whose UI methods are `boundingClientRect`,
`scrollIntoView` and CSSOM-View's `scrollTo`/`scrollBy` on every element, a pager's
`selectTab`, a swiper's `scrollTo`, a `scroll-view`'s
`scrollTo`/`scrollBy`/`getScrollInfo`, a `list`'s
`scrollToPosition`/`scrollBy`/`getScrollContainerInfo`/`getVisibleCells`, an
`x-refresh-view`'s `finishRefresh`/`finishLoadMore`/`autoStartRefresh`, a
scroll coordinator's `setFoldExpanded`, a `text`'s `getTextBoundingRect`, a
dialog's `show`/`showModal`/`close`/`requestClose` and a `canvas`'s
`transferControlToOffscreen`, which `element-papi.ts` answers over the
canvas host members with a hand-over token (`docs/canvas.md`, "Cards"), and
`__GetComputedStyleByKey`, neither of which commits anything
— both read the last completed pass and leave the decision to flush to the
caller; the event
registration and propagation members, `__AddEvent` and `__AddEventListener`
included, with native's synthetic pair `__CreateEvent`/`__DispatchEvent`;
`__CreateList` with `__UpdateListCallbacks`; `__ElementAnimate`, web-core's
element animation PAPI (START, PLAY, PAUSE, CANCEL, FINISH over one
animation per name), over the host members `animateElement`,
`playAnimation`, `pauseAnimation`, `cancelAnimation`, `finishAnimation` and
`releaseAnimation` (`main/runtime/animations.rs`), which forward to `terminus`'s
web-animations-1 script animations (`Document::animate`); and
`__FlushElementTree`. Everything else is not implemented, `__DropElement`
(which no web-core generation has) included; a bundle reaching
for another member fails at the missing name with a precise `ReferenceError`,
not silently. `__CreateEvent` stamps its event with the host member
`timelineMilliseconds`, and `__DispatchEvent` calls the host member
`dispatchEvent`, which runs the routed dispatch's own body (`run_dispatch`)
over the page realm's `RealmCore`: every realm the listener table invites
is called at the path's top step in the kernel's order, the calling realm
included, which walks the very event object it left pending, the others a
structured clone of the event's `detail`, and then the components on the
steps below (`docs/tracking/dom-events.md`, "The synthetic dispatch entry").

`__SetInlineStyles` keeps the whole-value policy in JavaScript: a string is one
`style` attribute write, a record crosses in a single `setInlineStyles` call as
alternating property name and value string arguments in enumeration order (with
zero UTF-16 length framing or `char::len_utf16` scanning in Rust) — from which
the host builds one declaration block from empty, so a value may contain any
character, `;` included, without escaping.
Ordinary camelCase keys are hyphenated; case-sensitive `--*` custom property
names pass through unchanged. The host operation implements the name/value
subset of CSSOM `style.setProperty` (no priority argument, so an embedded
`!important` is invalid) and intentionally has no numeric-style-id variant:
`__AddInlineStyle` updates one named property in the existing block and removes
it for empty/nullish values, and numeric Lynx CSS property IDs remain
unsupported on both surfaces. `__CreateList` consumes only its numeric
parent-component argument; the callbacks it and `__UpdateListCallbacks` file
are read by `__SetAttribute(list, "update-list-info", …)`, the one name that is
a list command rather than an attribute. That member is the list *data*
protocol: the batch is serviced in a microtask — the callbacks a card files
immediately after writing the operations are therefore the ones that serve it
— every `insertAction` position gets a placeholder `list-item` carrying
`l-list-placeholder` and the entry's platform info (`item-key`,
`estimated-main-axis-size-px`, `full-span`, the sticky pair), and every
`removeAction` child is removed, a built cell handed to `enqueueComponent`
first, the i-th removal taking the child at `position - i`. A placeholder
becomes its cell only when it stops skipping: the list listens for
`contentvisibilityautostatechange` while it holds placeholders, and its listener
calls `componentAtIndex` with the placeholder's current index and swaps the
cell in (stripping `l-list-placeholder` if present), then builds the run of
placeholders after and before it that the relevance region covers, counted at
a built sibling's size from the host's `scrollRelevanceSpan` (`fillAround`).
The first placeholder batch writes `l-lazy-cells` onto the list, under which
the UA sheet keeps the size estimate and `overflow-anchor: none` for
`[l-list-placeholder]` elements alone while built `:not([l-list-placeholder])`
cells — including empty `<list-item />` cells — carry
`contain-intrinsic-size: none auto none` (user ruling 2026-10-27, native's lazy
`componentAtIndex` rather than web-core's build-everything; recorded in
`docs/tracking/deviations.md`). A placeholder is also `contain: size layout
paint`, so the estimate sizes it whether it skips or not: without size
containment a revealed placeholder is an empty box laid out at 0, the
placeholders after it move into the relevance region, and the commit runs
another layout, build and relevance pass for each region of them up to the
pass limit. With it, a commit reveals only the placeholders its region holds at
their estimates, and each keeps that size until its cell replaces it. The rule
reaches no element the card built: `buildCell` puts the card's cell in the
placeholder's place and strips `l-list-placeholder` from it. Nor does it
reach the placeholders of a list whose `componentAtIndex` has answered no
number or thrown: `buildCell` writes `l-list-unanswered` onto that list the
first time (for a throw, before the exception goes on), and never removes
it, and the size containment is the rule for placeholders under
`list[l-lazy-cells]:not([l-list-unanswered])` alone. Under the mark every
placeholder of the list is sized as before the size containment: once
revealed it collapses to 0, and a commit goes on to the placeholders after
it, a region per relevance pass up to the pass limit, each asked for its
cell in turn. The mark goes on the list, not on the placeholder that got no
cell, because the placeholders after a marked placeholder would still be
size-contained: each would be revealed at its estimate and asked for its
cell before it collapsed, one region per commit and delivery. That is
ReactLynx's `<list-item defer>`: its `componentAtIndex` answers `undefined`
(a `Promise` in ReactLynx's test build, `snapshot/list/list.ts`), throws when
asked again while the item is pending, and, once the background thread has
rendered the item, appends the cell to the list and flushes it with
`{operationID, elementID, listID}`. That flush is not handled here, so a
deferred cell stays at the list's end, as it did before placeholders were
size-contained; held at their estimates, the deferred placeholders of a
list's first screen would reveal none after them and leave it blank. A batch
with removals reads the list's children once, so it is linear in the list's
length. `updateAction` is ignored and `componentAtIndexes` is filed and never
called, as in web-core.
Cell *recycling* — a pool, a window, `enableReuseNotification` — remains part
of the unimplemented list surface.

A batch's placeholders cross in one host call, `createPlaceholders(list,
positions, ...itemKeys)` (`tree::list::insert_placeholders`): the positions
are packed `f64`s, each an index into the list's element children as the
placeholders before it left them, a position that is no such index
appending; the item keys are one string or null argument each. The member
creates each `list-item`, writes `l-list-placeholder` and its `item-key`,
inserts it, and answers the new ids as packed `f64`s. Every argument is
checked before the first placeholder is created. No handle is made for a
placeholder until script is handed it (`packages/bobcat-element/AGENTS.md`),
so two members free elements no handle names: `releaseElement(id)` detaches
and drops one — a placeholder its cell replaced or a batch removed — and,
unlike `removeElement` and `replaceElement`, counts no removal toward the
deferred collection, since nothing is left for a collection to free. It
refuses, with an error, every other element: one that is not a `list-item`
carrying `l-list-placeholder`, or one with element children
(`tree::list::is_empty_placeholder`). Any module can import the member, and
freeing a live element a handle names would leave that handle naming a freed
node. The check limits what the member frees to empty list placeholders, and
it cannot tell whether a handle names one: handles are `element-papi.ts`'s
alone, and only it knows which placeholders it holds without one, the only
ones it passes. And `dropElement(list, placeholders)`, called by the cleanup
of the list's handle, frees the placeholders it names, each of which has to
be a child of the list, after the list, and only those still live then.
Outside a shadow tree the list's drop leaves them detached roots
(`terminus`'s `Document::drop_element`), and dropping a detached root
unlinks it from nothing. Inside one — a list under a frame's nested page, or
that page itself — the list's drop frees its element children with it, and
dropping one of them again would name a freed node, which `drop_element`
asserts against on `bobcat-main`. The list goes first because a placeholder
dropped before it is unlinked from it, and each unlink marks the list's
child list changed: under a list whose children's style counts siblings (the
UA rule `list[initial-scroll-index] > *` reads `sibling-index()`), that
marks every remaining child for a restyle, so freeing the placeholders of a
10,000-row list one by one would cost time quadratic in the list's length.
After `closeRealm`, `releaseElement` answers `undefined` without looking, as
`dropElement` does and for its reason (`docs/frame.md`).

`__SetCSSId` writes web-core's `l-css-id` attribute on each element (a
non-zero id sets it, 0 or a nullish id removes it), and `bobcat-source`'s
`lower_style` guards each selector of a scoped `StyleInfo` fragment once with
`:where([l-css-id="1"],[l-css-id="2"],...)` (listing every importing fragment
in ascending id order) at the end of the subject compound, so stylo's own
attribute matching does the scoping without repeating the selector per
importer. A rule whose importers include fragment 0 keeps only its unguarded
selector; web-core's extra guarded copies would match a subset of it. Nothing reads
`enableRemoveCSSScope`: a bundle built with it carries only fragment 0 and
never calls `__SetCSSId`. Deliberately absent: the `l-e-name` entry-name guard
(`entryName` is ignored; it separates a lazy bundle's own `StyleInfo`, which
is never adopted: a lazy bundle's CSS is its `CSS` custom section, adopted
page-wide through `__LoadStyleSheet`/`__AdoptStyleSheet`) and
parent-component css-id inheritance (ReactLynx creates
every element under the page, whose css id is 0). `docs/style-assumptions.md`
§D.16 records the decision.

`animateElement` takes the timing dictionary as six primitives and each
keyframe as its offset, its easing, the count of its property pairs and the
pairs, and answers the animation's id, or the message of the `TypeError` the
standard throws, which `bobcat:element` throws; `finishAnimation` answers the
message of an `InvalidStateError` the same way. Wherever `bobcat:element`
deletes a name, the animation goes with it: CANCEL and a START over a name
cancel it, and FINISH calls `releaseAnimation`, after which `terminus` keeps
a filling animation only while it contributes. A natural finish deletes no
name, so a PLAY runs the animation again. Nothing here flushes: the
animation starts at the next style flush, which the entry's epilogue commit
runs. The background thread's `lynx.getElementById(id).animate(…)` reaches
the same operation as an `animate` node query (`__BobcatQueryNodes`), over a
table of its own, as web-core's two tables are.

`Document::drop_element` frees exactly the node the collected handle named:
outside a shadow tree its **element** children are unlinked and go on as
detached roots, each held by its own handle, and inside one (a frame's nested
page and what is under it) they are freed with it. What no handle could ever
name goes with it in both cases — host-owned text nodes and a host's shadow
tree in full. Generated `raw-text` content has no DOM node. Ordinary element removals below `HIGH_WATERMARK_REMOVALS` (2048) defer
`JS_RunGC` to a group-wide coalesced idle/post-publish `JobKind::GarbageCollect`
job (`DeferredGc`, driven inside `group_task`) after frame publication so `Painter`
renders in parallel without commit stalls; only batches crossing
`HIGH_WATERMARK_REMOVALS` collect synchronously as a safety ceiling.
