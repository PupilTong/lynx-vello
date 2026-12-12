# bobcat-core: Events, observers, exposure and layout events

Part of the agent guide for `crates/bobcat-core`; the index
[crates/bobcat-core/AGENTS.md](../AGENTS.md) lists the other topics, and the
root [AGENTS.md](../../../AGENTS.md) holds the mission, the standards and
dependency policies, the workspace map, the toolchain and testing. Paths in
backticks are relative to the repository root.

An element handle is an `EventTarget`, and the registration half lives in
`packages/bobcat-element`: listener closures live only in the realm and nothing
about a handler ever crosses into Rust. The parts of `__AddEventListener` that
duplicate `__AddEvent` are deliberately absent: `closure_type` selecting a
handler string and `bind_type` selecting Lynx's `catch` forms are not honored.

`__AddEvent` is the other registration form, and the one ReactLynx's compiled
output uses for every `bind*`/`catch*` prop: it files handlers under a Lynx
dispatch form — `bindEvent`, `catchEvent`, `capture-bind`, `capture-catch`,
`global-bindEvent`. **Two handler kinds, filed apart**: a *string* is an opaque
background-thread handler name, an *object* is a worklet, each element holds
one of each per event name, and a call of one kind never disturbs the other, so
a `main-thread:bindtap` and a `bindtap` on the same element both run (native
Lynx's `static_events_` beside `lepus_events_`; web-core's cross-thread-handler
map beside its run-worklet map). Only a nullish handler clears, and it clears
both kinds. Within a kind the key is the event *name* alone, the dispatch form
carried inside the entry, so filing `catchtap` over `bindtap` of the same kind
replaces it, form included. A worklet runs through the card's own `runWorklet`;
a string is published with a snapshot of the event through the MTS runtime. A
`catch` form ends the walk before either kind is delivered. Anything else
non-nullish is ignored, which is web-core's behavior. `global-bindEvent` is
filed in its own slot and delivered in a pass of its own after the two path
passes, not a pass over the path: every element holding a global registration
for the name is delivered to, in registration order, whatever path the event
took and whether or not a `catch` ended the walk, so a global delivery has
`eventPhase` `NONE`.

The kernel drives a W3C phase-interleaved segmented walk (`terminus`'s
`Document::advance_segment`, user ruling 2026-12-12 superseding the 2026-10-19
"every realm at the path's top" ruling). The host checks the name for bubbling and
composed input. Local events keep the target-aware listener probe, as does
`lay_out_for_dispatch` under `CommitHold`. The host then loops over
`Document::advance_segment(&mut walk)` releasing the document before each JS
segment call to a realm's Element module `__BobcatDispatchEvent` export
(`call_module_export_number*`):
- Consecutive single-realm steps with no intervening hearing component
  coalesce into one call. A shared step starts a new segment. The walk
  snapshots the remaining keys of that step and rechecks removals.
  The final segment can close its own realm in the same call when no
  other realm is owed a call. It includes `DISPATCH_GLOBAL` only if its
  own key is eligible for that pass.
- Multi-segment splits (across an intervening `CustomElement` or `<frame>`
  realm) carry `DISPATCH_BEGIN` on the first call for a realm at
  the current dispatch depth, reuse the exact same `DispatchedEvent` stored on
  `dispatchStack[depth]` across continuation segments (without re-encoding
  extras or detail), and close it on `DISPATCH_END`.
- Each `DISPATCH_BEGIN` passes innermost-first unique `(targetId, parentIdOrZero)`
  pairs read directly from `Node::parent_id` (so handleless `<list>`
  placeholders resolve cleanly even across shadow `<slot>` nodes), followed by
  pre-filtered `(node, target, (stepIndex << 1) | captureFlag)` triples for
  the steps this segment actually owns.
- `__BobcatDispatchEvent` returns a numeric bitmask (`OUTCOME_STOPPED = 1`,
  `OUTCOME_IMMEDIATE = 2`, `OUTCOME_REPLAN = 4 | (stepIndex << 3)`):
  `stopPropagation` and `stopImmediatePropagation` cross JS↔Rust and `<frame>`
  realm boundaries with W3C same-node stop semantics, while mid-dispatch
  additions of a new path or global bit on the active event name trigger
  `walk.rewind_after(stepIndex)`. If a listener stops and then throws,
  `listenerErrorStop(immediate)` preserves the stop at the current dispatch
  depth. The original exception follows the usual listener error path.
  That realm stays closed for the rest of this dispatch.
- Post-path Lynx `global-bindEvent` runs for `bubbles == true` in realm order
  (page first, then children) via live `global_registrants_on_path` (or
  `global_registrants` for `DOCUMENT_LEVEL_EVENTS`: `keydown`, `keyup`),
  unless that realm threw an uncaught exception during the dispatch.
- A frame is a plain shadow tree to the dispatch; in a `frame`'s card `x`/`y`
  are relative to the frame's border box (`boundingClientRect` on the frame,
  once per position dispatch) while `clientX`/`clientY`/`pageX`/`pageY` stay
  the viewport's. Kernel events are W3C-shaped and `element-papi.ts` reshapes
  them into Lynx's `detail` and event members without JSON formatting on the
  host side (user ruling 2026-10-13; `docs/tracking/dom-events.md`).

Event handlers default to passive (2026-12-12 ruling). The separate
realm-local `bobcat:event-target` permits an explicit `passive: false` on
a cancelable `Event`. This requires no host protocol. For element dispatch, Rust
components and Lynx JS can stop propagation. Neither can prevent default
actions. JS exposes no `preventDefault`, `cancelable` or `defaultPrevented`.
`Painter` keeps zero-wait scrolling and the embedder can claim a gesture
through `InputEvent::default_prevented`.
The realm reports per-(element, name) registrations through `listenerOpened(node,
name, kinds)` (1 bubble, 2 capture, 4 global, or'ed) and `listenerClosed(node,
name)` from `element-papi.ts`'s `reconcile`; freed nodes drop their rows in
`Document::free_node` guarded by `NodeFlags::HAS_LISTENERS`.

Editable text (`docs/editable-text-design.md`, E2) is wired here.
`LynxView::edit` sends `ToMain::Edit`; `MainThreadRuntime::apply_edit`
prepares the command in `terminus`, dispatches the events before the change at the
host, commits, and dispatches the rest. A routed `keydown`/`keyup` is
delivered at `Document::focused()` when there is one, and a `keydown` at a
focused host runs the keyboard's editing command (`key_command`), which
inserts the text the key typed (`InputKind::Key`'s `text`, carried in
`EventDetail::Key` and never crossing into the realm), not its `key` — unless
the host set the view to `editing::TextInputSource::Commands`
(`LynxView::set_text_input_source`, `ToMain::TextInputSource`; the browser
host does, since its `<textarea>` proxy sends every insertion, deletion and
line break as an edit), when a `keydown` only moves the selection and
selects all; a mouse's primary `pointerdown`, or a finger's or pen's tap (the
`click`), inside an editing host focuses it
(dispatching `focus`/`focusin`, and `blur`/`focusout` at the host that lost
it — drained from `terminus` right after the press) and places the caret, a second
and third quick press select the word and the line, and a held mouse drag
extends. The slot routes those names on editing accounts of its own, by
state (the `Pointer`, `Focus` and `Drag` members of `RouteAccount`, the slot's
one route-account type), one more term of `DocumentSlot::routes_given`
beside the listener table and the observed names, whose changes go out through
`DocumentSlot::change_names` after the waiting last removals: `pointerdown`
and `click` from the page's first epilogue on (a press selects any text whose
used `user-select` is not `none`, and a press outside everything blurs and
clears), `keydown` while an element is focused (both from the page's epilogue,
`DocumentSlot::sync_editing_routes`),
and `pointermove`/`pointerup`/`pointercancel` only while a mouse drag is held
(`MainThreadRuntime::set_pressed`, inside the press's job). The kernel is not
a registrant in the listener table, so an event routed only on that account
invites no realm and builds no path; `deliver_input_event` runs the default
action whenever the account routes the name. The epilogue publishes the
focused host's `TextInputState` after its commit when it changed. An editing host inside a UA shadow tree (a
text field's editor, E5) dispatches its edit and focus events non-composed, so
they stay in that tree for its component; a press in a text field outside its
editor focuses the editor (`tree::focus_delegate`); after every applied
command `apply_edit` fires the engine-only `selectionchange` at the host
through the Rust walk; and focus events a UI method's `focus()`/`blur()` left
in `terminus` are dispatched from the entry that delivers component events. That
entry also fires the W3C `selectionchange` at the document node (not
bubbling) whenever `terminus`'s flag is set, which `has_component_events` asks so
the epilogue posts the entry; the realm's boot-module `document` is the
document node's handle and its `addEventListener` hears it. The `text`
component's Lynx `selectionchange` (`{start, end, direction}` at `text` and
`inline-text`, web-core's) is derived from it in the same entry
(`tree::text::report_selection_changes`).

**Pointer state** (`src/main/runtime/pointer_state.rs`) is `:active`,
`:hover` and the pointer boundary events with their compatibility mouse
events. `terminus` decides all of it: the painter's router decides the
pressed node and each pointer's change of node (`Emission::Active`,
`Emission::Boundary`; `crates/terminus/src/painter/gesture.rs` has the
rules), the document sets the element-state chains
(`Document::set_active_target`, `Document::set_hover_target`) and expands a
boundary change into its events (`Document::boundary_events`). Each change
crosses as one command, `ToMain::Active` or `ToMain::Boundary`, sent by the
painter only while the published name set holds its name: `:active`
(`link::ACTIVE_ROUTE`, a name no event has) or `pointerover`
(`link::BOUNDARY_ROUTE`). The slot routes `:active` on the `Active` route
account and `pointerover` on the `Hover` one, opened from the page's epilogue
(`DocumentSlot::sync_state_routes`, beside `sync_editing_routes`) while
`Document::depends_on_element_state` says some style data of the document or
of a shadow tree selects on `:active` (`:hover`); `pointerover` is also routed
while any of the eight boundary names is wanted, standing for all eight in the
published set as `click` stands for `dblclick` (`representative_of`,
`represented_by`). A page with no such rule and no such listener publishes
neither name, and no change crosses. `ToMain::Active` sets the document's
active chain while the `Active` account is open; `ToMain::Boundary`
(`MainThreadRuntime::deliver_boundary`) sets its hover chain to the node
entered while the `Hover` account is open, then dispatches `pointerout`,
`pointerleave`, `pointerover`, `pointerenter` at the nodes
`Document::boundary_events` names, through `MainThreadRuntime::dispatch` with
the pointer payload of the event that moved the pointer, and for a mouse then
`mouseout`, `mouseleave`, `mouseover`, `mouseenter` at the same nodes in the
same order, all before that event itself (Pointer Events Level 3 §11.2). The
`leave` (`enter`) expansion is asked for only while a listener or a component
hears that name. Closing an account clears its chain. There is one hover chain
per document, the last change winning whichever pointer made it, and no
`relatedTarget`.

That host side is one function, `MainThreadRuntime::dispatch`, the only place
an event script hears is delivered. It computes the steps once and drives
`terminus`'s segmented walk (`Document::event_walk`/`Document::advance_segment`),
so an engine component whose definition lists the type in
`CustomElement::observed_events` interleaves with realm segments in W3C phase
order and shares one `stop_propagation` / `stop_immediate_propagation` flag
with script. What the event carries
is `terminus::link::event::EventDetail` (one variant per payload shape), which the router
fills in, `ToMain::DispatchEvent` carries, the Rust walk lends out and
`encode_detail` turns into the realm's numbers.

Post-commit deliveries (`Deliveries`: `COMPONENT_EVENTS`, `RESIZE`,
`INTERSECTION`, `CONTENT_VISIBILITY`) are coalesced by `Page` into a single
HTML §8.1.7.2 Update-the-Rendering delivery barrier (`MainThreadRuntime::deliver_settled`,
scheduled as `JobKind::RenderingUpdate` when multiple channels coalesce, or the
channel's specific `JobKind` when only one is owed; `may_hold` stays enabled
only for `COMPONENT_EVENTS`-only batches). The initial mask is a lower bound.
When callbacks dirty layout, `refresh_resize_observations` and
`refresh_intersection_observations` gather newly ready work before the next
phase, skipping empty observer lists and respecting held component turns.
Inside one barrier pass, component
events run first, then `ResizeObserver` (`layoutchange`), then a layout refresh
and `IntersectionObserver` / exposure update (so intersection callbacks observe
layout changes made inside `ResizeObserver` in the same turn), and finally
`contentvisibilityautostatechange`. A name a component observes is
in the painter's name set while an element of that component exists, beside
the listener table's names: `terminus`'s `Document::take_observed_name_changes`
reports each observed name that became live or stopped being, and
`Document::take_pending_last_removals` each name whose last registration a
freed node removed, both drained before each commit is published
(`DocumentSlot::sync_names`).
CSSOM-View's `scroll` and `scrollend` are decided on this thread, never on
the painter: `adopt_scroll_offsets` queues a `scroll` per container a post
moved and a `scrollend` when a post names it at rest after it scrolled, and an
instant scroll request — a script's, a component's, or the render's move to a
new `scroll-initial-target` (`terminus::link::Document::take_instant_scrolls`) — queues
its `scroll` from its entry's epilogue, after the commit, and gets its
`scrollend` from the painter's rest post after carrying the request out. A wheel gesture rests
once, 100 ms after its last tick (`WHEEL_REST_SECONDS`). All are component
events, non-bubbling, with Lynx's scroll metrics as extras, queued only for a name a realm
listener or a component hears at that moment; which containers are scrolling
is tracked regardless.

css-contain-2 §4.4's `contentvisibilityautostatechange` takes the same
dispatch, from an entry of its own. The commit that determines
`content-visibility: auto` relevance leaves the elements whose *skipping*
changed in `terminus`'s own queue; the page's epilogue posts **one fresh entry**
for the batch, which is the spec's "posting a task" — the event is never
delivered inside the entry that committed — and that entry calls
`MainThreadRuntime::dispatch_content_visibility_changes`, which fires each one
through `MainThreadRuntime::dispatch`: components observing the name hear it,
and so does every realm registered on the path, a card's own
`addEventListener` included (user ruling 2026-10-27, revoking the 2026-09-21
one that kept it from script). `skipped` is the event's W3C member and the
Lynx `detail` is `{}`. `bubbles = true` is a recorded choice where the spec is
silent (Chromium bubbles, WebKit and Gecko do not); `composed = false`; nothing
cancelable.

A commit that stops at `terminus`'s relevance pass cap leaves relevance owed,
and `MainThreadRuntime::begin_frame` resumes it only once that entry has taken
the queued changes. Until the list's listener has built the cells it revealed,
those placeholders are empty and lay out at 0px, so a resumed determination
would reveal every placeholder below them and build the whole list. Whether a
frame tick or the entry reached the main thread first depended on thread
timing; the `basic-element-list-estimated-main-axis-size-px` card failed on CI
whenever the tick arrived first. The entry's own commit continues the
determination after the build, and a later tick resumes whatever is still
owed. The painting
side routes against the *name* set, and the painter is told whether a name
is routed only when the name's document-wide registration count crosses
zero — its first registration anywhere added and its last removed — which
the listener table's `RegistrationChange::{FirstAdded, LastRemoved}` are
(`DocumentSlot::publish_route_changes`, `ViewOutbox::set_name_routed`).

A second engine-decided path is the **W3C IntersectionObserver primitive**
(`crates/terminus/src/visual/intersection/`, user-directed 2026-10-08; no
`IntersectionObserver` global). The page's epilogue runs
`Document::update_intersection_observations`
right after its commit — whether or not that commit built a frame, because a
scroll adopted inside the encode window commits nothing and still moves every
answer — and, when a registration crossed a threshold, posts one fresh entry
whose job is `Document::notify_intersection_observers`, §3.2.5's whole loop:
each observer's boxed `IntersectionEventHandler` is called in creation order
(`dyn`, user ruling 2026-10-10, for simplicity). An engine component's
observer carries `ElementHandler(node)`, which calls its
`CustomElement::intersections_changed` hook, one reaction scope per call, and
is bound to the element; a realm's observer carries the binding's handler
below. The update is the spec's §3.2.10 pass — threshold index and
`isIntersecting` compared with the registration's previous pair — over
transform-aware, clip-aware geometry; see `docs/terminus-architecture.md`
"Intersection observations".

**The realm binding** (`crates/bobcat-core/src/main/intersection.rs`) gives
every MTS realm, the page's and each `frame` card's, observers of its own over
that primitive, W3C-shaped and with nothing of Lynx in it: three
`bobcat-internal:host` members, `createIntersectionObserver(root, margins,
thresholds)` (root a node id or `-1` for the implicit root, the view's
viewport; the root margin as eight `f64`s, a length and a unit, `0` px or `1`
%, per side in top, right, bottom, left order; the thresholds as `f64`s; the
target margin stays zero), `observeIntersection(observer, node)` and
`dropIntersectionObserver(observer)`. `DocumentSlot` keeps them in a
`RealmIntersections`, each under the `ListenerKey` of the realm that created
it: a member refuses an observer of another realm, an unknown or dropped
one, a root or target that is not a live element and a threshold outside 0
to 1 with an error the realm throws, before any `terminus` assertion is
reached, and `DocumentSlot::forget_realm` drops every observer of the realm
it forgets; in a retired card realm the members do nothing. The handler only
queues `(observer, entries)`; the intersection delivery entry
(`MainThreadRuntime::notify_intersection_observers`) drains that queue right
after the primitive's loop and before exposure, and makes one
`__BobcatIntersections(observer, entries)` call (`Export::IntersectionEntries`,
`bobcat:intersection-observer`) per delivery in the realm that owns the
observer — `entries` an `ArrayBuffer` of sixteen `f64`s per entry: the
target's node id, `isIntersecting`, the ratio, the time, then the root
bounds, the bounding client rect and the intersection rect, each as x, y,
width, height. A delivery whose observer was dropped meanwhile, or whose
realm is gone, is skipped. The calls run without a checkpoint of their own,
and the entry then checkpoints each realm it called once, as it does for the
exposure records; a call that throws is collected as the entry's
`ListenerFailed`.

**`lynx.createIntersectionObserver`** is a bucket-2 adapter over the binding,
web-core's: `bobcat:intersection-observer-module` on the BTS holds web-core's
built-in `NativeModules.IntersectionObserverModule`, there before the
embedder's table is assigned over it, so an embedder module of that name
replaces it, and lynx-core's `IntersectionObserverManager` and
`IntersectionObserver` classes, which `lynx.createIntersectionObserver` (also
`app._apiList`'s) and `app.onIntersectionObserverEvent` are written over.
Each module call is posted to the main thread as an `intersectionObserver`
runtime message, which `bobcat:runtime` hands `bobcat:intersection-observer`,
the port of web-core's `IntersectionObserverService`: threshold
normalization with the `+1e-7` thresholds it observes with, `initialRatio`
against a target's first entry, `hasCrossedThreshold` for the rest, an
intersection only with a positive area, web-core's margin grammar, selector
resolution through `bobcat:element`'s `__BobcatQueryNodes` (a `#` selector
over the page, any other a unique id), a host observer built at the first
`observe` that finds a target and rebuilt by a later `relativeTo*`, and one
`intersectionObserverEvent` runtime message to the BTS per entry its rule
lets through, with web-core's payload. `relativeToViewport` and
`relativeToScreen` both observe against the implicit root, every
`componentId` scopes to the page, and the realm's `__DestroyLifetime` drops
every host observer; the deviations are in `docs/tracking/deviations.md`.

**Lynx exposure** (`crates/bobcat-core/src/main/exposure.rs`, user-directed
2026-10-11) is the first consumer of that primitive, and a bucket-2 adapter
over it: every element on which a realm has filed the internal
`bobcat:exposure` record listener gets one observer of its own — root the viewport, thresholds `[exposure-area / 100]`, and a root
margin and a target margin folded from the element's margins by one rule:
`exposure-ui-margin-*`, always (neither native's per-element
`enable-exposure-ui-margin` nor its page config `enableExposureUIMargin` is
read), on the target margin of the same side, either sign, a `%` of the
element's own size; a positive `exposure-screen-margin-*` on the target margin
of the opposite side (native's `frameOfUIInWindow:` without the switch); a
negative one on the root margin of the same side (`borderOfExposureScreen:`).
A positive margin so grows the element's own rect, which the primitive clips,
and reaches an element a scrollport or a clipping page cut, where a root margin
cannot. Registration is the listener table's answer: `bobcat:element`
(`syncExposureListener`) files that listener while the element's
`exposure-id` is non-empty or any registration of any form for `uiappear` or
`uidisappear` is filed on it, and keeps it while the element is exposed, so
the `disexposure` owed under an old id still reaches it; the host registers
the element while `has_listener(node, "bobcat:exposure")` holds, and it hears
its element events while it also has a `uiappear` or `uidisappear` row
(`exposure_rows`, `hears_exposure`). `Exposure::set_registered` is told on
each change of either answer, from `open_listener`/`close_listener`. No
attribute registers an element by itself: the `setAttribute`/`removeAttribute`
host members, which know the `exposure-` names because the attributes belong
to every tag and so to no component, only re-arm an element that is
registered. The observer's handler turns each entry into an `ExposureChange`
(exposed or not: intersecting with a ratio of at least the area), and the
intersection delivery entry (`notify_intersection_observers`) dispatches
each `uiappear`/`uidisappear` (non-bubbling, detail from the target's own
attributes), then, for each change that has an `exposure-id`, one
`bobcat:exposure` event at the element: non-bubbling, not composed, with the
extras `exposureID`, `exposureScene` and `appeared`. The records a
`uiappear`/`uidisappear` listener queued — a stop, an `exposure-id` write —
join that entry's own. The record dispatches
run without a checkpoint of their own (`Checkpoint::Deferred`), and the
entry then checkpoints each realm it called once, so the record listener
(`exposureRecordListener`) queues web-core's record for each element and one
promise job (`flushExposureRecords`) sends one `exposure` and then one
`disexposure` list per entry through `bobcat:runtime`'s
`__BobcatSendExposureRecords` to that realm's BTS `GlobalEventEmitter`,
web-core's record shape and order. The realm holding the element's handle is
the one with the row, so a frame card's records reach the card realm and its
own BTS, and a freed element is sent no record. **The switch is per card,
over the realm's own element list** (user rulings 2026-10-16, native's per
card switch, and 2026-10-20: which elements are a card's is its realm's
knowledge, so Rust keeps no scope): `switchExposure(on, sendEvent, ids)`
takes an `ArrayBuffer` of packed native-endian `f64` node ids of the elements
the calling realm registered (`childElementIds`'s binary encoding, empty buffer
for none), and
`Exposure` keeps one stopped mark per registration. `bobcat:element` keeps
the realm's registered set (the elements it filed the record listener on,
in filing order, an id leaving with its listener or its collected handle)
and whether the realm is stopped; `__BobcatSwitchExposure(on, sendEvent)`
records that and hands the host the set, and `lynx.stopExposure({sendEvent})`
/ `resumeExposure()` on either thread are `switchExposure(0, sendEvent, ids)`
/ `switchExposure(1, 0, ids)` through it, so the page's stop leaves every
card detected and a card's stop leaves the page and every other card, its
own cards included. An element the realm registers while stopped is
stopped right after its listener is filed (`switchExposure(0, 0, id)`), so
it is not detected until the resume. A stop marks each listed registration
stopped — its observer stays armed and `Exposure`'s handler ignores what it
reports — and with `sendEvent` queues one `disexposure` record per listed
exposed element and forgets it as exposed, whatever an earlier stop did
(native sends its exposed set on every stop); a resume clears the mark of
each listed stopped registration and re-arms it from its attributes, so
what is visible then and not recorded as exposed appears again, and leaves
a listed running one alone. An id that names no registered element — never
registered, unregistered, freed — is skipped. The member answers the number
of records it queued — those with an `exposure-id`, `0` without `sendEvent`,
for a resume, or with nothing exposed — which is what a card let go of reads
to decide whether its last list owes a delivery entry (the `frame`
paragraphs in `crates/bobcat-core/docs/frame.md`). An element freed while stopped is let go of at its free,
sending nothing, as one freed while running is. Four user rulings (2026-10-11): the
geometry is the primitive's (viewport root, clipped through every clipping
ancestor, the ratio over the finally visible area), ui margins are gated by
the switch as documented and as native does, `lynx.stopExposure` stops
detection and `resumeExposure` re-observes (native's semantics, with
`sendEvent` defaulting to true), and delivery is one batch per update with no
timer. The defaults where the references differ are in
`docs/tracking/deviations.md`.

**Lynx layout events** (`crates/bobcat-core/src/main/layout_change.rs`,
user-directed 2026-10-20, `docs/layout-observer-design.md` §5) are the
second bucket-2 adapter, over two `terminus` primitives. `layoutchange` is one
document-wide `ResizeObserver` (created on the first registration) of which
every element with a `layoutchange` row in the listener table, any realm and
any form, is a `border-box` target — an `overlay`'s or `x-overlay-ng`'s
shadow `#dialog` in place of the box-less host, web-core's
`layoutChangeTarget` (`tree::layout_change_target`; `LayoutChangeObserver`
keeps the dialog-to-host pairs and dispatches at the host with the dialog's
rect). On each change of `has_listener(node, name)` for `"layoutchange"` or
`"layout"`, `open_listener`/`close_listener` add or remove the node's
`LayoutEventRegistration` (`layout_registration_follows`), as they tell
exposure: `ResizeObservation` is `LayoutChangeObserver::observe`/`unobserve`
of a live element, `TextLayoutReport` is
`Document::set_text_layout_reporting` of a `text` element. Its handler, bound to no node, only records the targets; the
epilogue runs `update_resize_observations` after its commit and posts the
resize delivery entry (`Page::post_resize_notifications`, before the
intersection one), which runs `terminus`'s broadcast and then dispatches
`layoutchange` at each recorded target, not bubbling, not composed, with the
extras `left`, `top`, `width`, `height` of `bounding_client_rect` (all `0`
for a target with no box); `bobcat:element` (`layoutDetailOf`) builds
`{id, dataset, width, height, left, top, right, bottom}`. Size changes only,
no transforms, no host origin subtracted, `dataset` included (rulings 1, 3, 4
and 8). A freed target leaves through the primitive; a target whose last row
left with a forgotten realm is unobserved by its next delivery. A `text`
element's `layout` row turns its text layout report on (a `layout` row on
any other element is ignored); after every commit the
epilogue's `queue_text_layout_events` takes `take_text_layout_reports`, reads
`text_lines` and the content box from `rounded_layout`, and queues one
`ComponentEvent::TextLayout`, which the component-events entry dispatches at
the `text`, not bubbling, not composed, with `lineCount`, `lines` (JSON text of
a flat `start, end, ellipsisCount` array) and `width`/`height`; the realm
builds `{lineCount, lines, size}`. A listener filed after the paragraph laid
out hears nothing until the paragraph's next committing re-layout (iOS's
per-renderer latch).
