# Observer thread: accessibility and devtools

Design specification for accessibility. It was also the plan for the part of
devtools that shares accessibility's inputs; that part was withdrawn by ruling
on 2026-12-10 ("devtools stays on `bobcat-main`", below). It replaces a first
accessibility implementation, PR #581, which was closed without being merged:
a walk of the whole flat tree on the document thread after every entry,
compared against a retained copy of every node. Where this file names PR #581
it means that implementation, which was never on `main`. This file is the
shared reference for the stages listed at the end; a stage that finds a
statement here wrong corrects this file in the same change.

## Rulings (user, 2026-12-01 and 2026-12-07)

- Accessibility is a run-time feature, not a cargo feature: the code is always
  compiled, and its cost and memory, disabled and enabled, are verified by
  measurement.
- The accessibility tree is not a second tree kept inside `Document`, and it
  is not produced by rebuilding and comparing.
- Accessibility and devtools share one part that needs only the document. It
  runs on its own thread, the **observer thread**. The code under the
  `devtools` cargo feature moves to that thread as well. (Withdrawn for
  devtools on 2026-12-10: the observer thread and the mirror are
  accessibility's alone; "devtools stays on `bobcat-main`", below.)
- Each of the two also has a part that depends on what the painter reads: the
  committed frame.
- Accessibility and devtools keep their own intermediate data; neither is
  built from `PaintOrder` alone.
- The model follows browser engines, not Clay: the tree follows the flat tree,
  exposure is derived from semantics. Accepted differences from native Lynx:
  an element with a `tap` listener makes its exposed descendants clickable;
  the `accessibility-*` attributes are not read (ruling 2026-12-09); authors
  use WAI-ARIA `role` and `aria-*`, which `terminus` reads; page config `enableAccessibilityElement` and `enableA11y` are not read; an
  `image` without a label is exposed.
- No parallel read of `Document` from other threads: the three threads
  exchange immutable data only.

## Measurements behind the design

PR #581 at `a94831856`, local walltime, bench profile, order of magnitude only:
the full walk costs 545 µs (first update) and 894 µs (unchanged update) for
3,001 elements; one mutation plus repaint of a 1,026-element list is 53 µs
when only paint changes and 147 µs with a `PaintOrder` rebuild. The unchanged
update is the slowest case because it builds every node, then removes, compares
and frees the previous copy of each.

### Measurements of content outside the scroll windows

A list of N rows in one scroll container, AccessKit 0.25 with the macOS
adapter in process, local walltime:

- What a platform reads is the same either way: the rows that intersect the
  scrollport plus one row beyond each edge (`accesskit_consumer`'s
  `common_filter`). A tree that holds only the window plus at least one row
  beyond each edge exposes the same rows with the same rectangles; with no
  margin the two edge rows are lost.
- Sending every row and reporting a scroll as a change of the container gives
  the platform one "node updated" for the container. Sending the window gives
  "node added" and "node removed" for the rows that enter and leave.
- Sending every row costs about 1.6 KB of retained adapter memory per row
  (2.1 MB at 1,000 rows, 160 MB at 100,000), 2.8 ms for the macOS adapter's
  child list at 2,000 rows and 179 ms at 100,000, 125 ms for a hit test at
  100,000. The window costs 77 KB, 44 µs and 29 µs whatever N is.

## Threads

| Thread | Owns | Does for this feature |
| --- | --- | --- |
| document (`bobcat-main`) | `Document`, the realm | pushes DOM operations at the change funnels while observed; sends the batch, a newly committed frame and changed scroll offsets at the end of each settled entry; one snapshot on attach; holds the observer thread's link while a view is observed; answers requests that need the document or JavaScript (today: the accessibility actions) |
| observer (`bobcat-observer`) | one `Mirror` per observed view, the consumers' state | applies batches; joins the mirror with the committed frame; derives accessibility updates |
| embedder | `Painter`, the platform adapters | starts the observer thread when a view gets its first consumer and the group has none; applies `accesskit::TreeUpdate`s; forwards assistive-technology actions |

The observer thread exists only while a view of its group has a consumer
(accessibility active). With no
consumer there is no thread, no channel, no mirror, and the document does no
observation work beyond one branch at each funnel and one `Option` test in
`settle_entry`. As built in stage 4 (`crates/bobcat-core/src/observer/`,
`crates/bobcat-core/docs/accessibility.md`): the group's `ObserverHome` on
the embedder thread starts `bobcat-observer` when a view is activated and no
link to a running thread is alive, and holds that thread only weakly; each
observed view on `bobcat-main` holds an `ObserverLink`, and the thread is
joined when the last link is dropped. The embedder thread starts it, as it
starts the group's other threads, because on wasm32 a thread is a Web Worker
created by the Worker that asks for it, and `bobcat-main`, which never
returns to its event loop, cannot start one. A panic on the observer thread
is reported to every attached view as `EngineEvent::Panicked`.

## Document part: DOM operations

`crates/terminus` records operations in a log held by `TreeArenas` while a
document is observed. Operations are plain `Send` data. Built in stage 1:
`crates/terminus/src/observe/`, reached through `terminus::link::observe`
(`docs/terminus-architecture.md`, "DOM observation").

Vocabulary (exact types are the implementer's; these are the facts carried):

- `Create { node, kind }` — element with its tag, text node, shadow root.
- `Destroy { node }`.
- `Insert { parent, index, child }`, `Remove { parent, child }`.
- `AttachShadow { host, root }`.
- `SetAttribute { node, name, value }`, `RemoveAttribute { node, name }`.
- `SetText { node, text }`.
- `Listener { node, name, listening }` — the transitions between "no listener
  of this name" and "at least one".
- `State { node, state }` — element state bits (focus).

**Interest.** An observation carries what its consumers read: all attributes
or a set of names, a set of listener names, a mask of state bits. An
attribute, listener or state outside the interest produces no operation.
The Lynx name passed in by `bobcat-core` is the `tap` listener; `terminus`
holds no Lynx name. Changing the interest is a new observation: the caller
calls `Document::observe` with the new interest, which replaces the old one
and its log, and the next batch it takes is the new observation's snapshot.

**Attribute values.** An operation carries the text an attribute read returns.
`class` and `style` are stored derived when written through the class-list or
declaration-block paths (the text is the class list joined, or the block
serialized, on read); such a write marks the node, and the value is read once
when the log is taken, so a burst of inline-property writes serializes the
block once per batch. Every other value is the stored `AttrText`, copied.

**Funnels** (each gets one `if observed` branch and nothing else):

| Change | Funnel |
| --- | --- |
| node created | `TreeArenas::file_node` (`crates/terminus/src/tree/arena.rs`) |
| node freed | `TreeArenas::remove_node` (`arena.rs`) |
| child linked | `TreeArenas::insert_child` (`arena.rs`) |
| child unlinked | `TreeArenas::remove_child` (`arena.rs`), also reached by `unlink_from_doomed_parent` |
| shadow root attached | `Document::attach_shadow` (`tree/shadow.rs`) |
| attribute written or removed | `Document::store_attribute` and `Document::unset_attribute` (`style/invalidation.rs`), the one caller each of `Node::set_attr_local_name` and `remove_attr_local_name`, which cannot reach the log through `&mut Node` |
| text written | `Document::set_element_text_content` (`style/invalidation.rs`), the one caller of `Node::set_literal_text` |
| listener added or removed | `add_listener`, `remove_listener`, `remove_listeners_of` (`event/listeners.rs`); `forget_node` records nothing, since it runs only from `free_node` and the `Destroy` that follows removes the node's listeners with it |
| element state changed | `update_element_state` (`style/invalidation.rs`) |

The root link in `Document::new` needs no record: observation cannot be on
before the document exists, and the snapshot that starts every observation
contains it.

Anonymous block boxes and `::backdrop` nodes are not DOM nodes and produce no
operation; they reach consumers through the frame part. Both are created and
freed through `file_node` and `remove_node`, which drop them by their node
flags (`Node::is_generated_box`); neither is ever linked through
`insert_child` or `remove_child` (an anonymous box's `parent` is written
directly and its `children` through `TreeArenas::set_generated_box_children`,
which records nothing; a backdrop has no links).

**Child lists.** A node's child list is a `ChildList` defined in
`crates/terminus/src/tree/arena.rs` with its vector private to that file;
elsewhere it reads as a slice. So `insert_child` and `remove_child`, which
record, are the only ways to change a DOM node's list, and the compiler
rejects any other.

Every live DOM node is mirrored, connected or not, so no funnel walks a
subtree. Slot assignment, computed style, layout, scroll offsets and
`content-visibility` relevance are not operations: a consumer that needs their
effect reads the frame.

**Snapshot.** The first `Document::take_operations` after `observe` returns
the snapshot: every live DOM node as the same operations in an order a mirror
can apply from empty, creations with text and state, then attributes and
listeners, then child lists and shadow roots. It discards what was logged
since `observe`, which the snapshot already reflects. Later calls return what
was recorded since the previous call, or `None` when nothing was; a returned
batch is never empty. There is no separate snapshot call, so a caller cannot
take an increment before the snapshot it continues. A snapshot is the only
page-proportional work on the document thread.

**Batch order.** Each batch carries its observation's number, unique in the
process (a counter read at each `observe`), and its sequence in that
observation: 0 for the snapshot, then 1, 2, …, with no number used by a call
that returns `None`. `Mirror::apply` returns `Result<(), MirrorError>`. A
snapshot empties the mirror and is accepted in any state. An increment is
applied only when its observation is the one the mirror holds and its
sequence is the next one; otherwise the mirror returns
`MirrorError::NotContinuous` and is unchanged. An `Insert` past the end of the
mirrored child list returns `MirrorError::Impossible`, after which the mirror
refuses increments until the next snapshot.

**Sending.** The owner sends at the end of each entry whose document is
settled (`settle_entry`, after `commit_if_dirty`; skipped while a startup
stylesheet is pending or failed, or while the document `needs_render`), so
operations stay in the log until the frame that shows them is committed. One
message carries the batch (the snapshot, after an attach), the
`Arc<CommittedFrame>` when the document's committed frame is not the one
last sent (whichever call of `Document::commit` produced it, also a frame
held while no painter is bound), and the scroll offsets the document adopted
from the painter that differ from that frame's `ScrollSlot::offset`, when
that list differs from the one last sent; it replaces the observer's table.
Nothing is sent when all three are empty or unchanged. The frame itself is
sent, not its commit id, because the observer has no other way to reach it.

**Mirror.** `terminus` also provides the `Mirror` the observer thread applies
operations to: node kind and tag, parent, ordered children, shadow root, the
interesting attributes, text, listener names, state. A mirror built from a
snapshot equals a mirror that applied the operations since attach; tests check
this after every mutation they make, and a seeded random mutation test checks
it over long sequences. Finding a node is a hash lookup; a child-list insert
or removal is linear in that list, and an attribute or listener write linear
in the node's own list. After each batch the mirror lists the ids the batch
touched, each once.

## Frame part: the box tree

`PaintOrder` holds the items of the painted boxes in paint order — an
`ElementBox` item per visible non-inline box, plus text-run, inline-fragment,
backdrop and SVG items — with no parent links. While the record is switched on
(`Document::set_box_tree_recorded`, a flag on the document's painter; stage 4
sets it while a view is observed), the paint-order build also records the
flattened box tree it walks (`crates/terminus/src/visual/box_tree.rs`): for
each box, in pre-order, its node, the index of its parent box, the index of its
`ElementBox` item when it has one, its own scroll slot when it is a scroll
container, and whether it is an anonymous block box, inline content (an
inline box, or a Lynx text element nested in another), a text node, has a
computed `visibility` other than `visible` (a text box: the visibility its
text inherits from its flat-tree parent, which can be a dissolved
`display: contents` element; a `display: contents` text box: its own), or clips its descendants on both
axes (`RenderedBox::clips_children`: `clipped_axes` in `visual/build.rs`, the
predicate the build pushes a clip from, returns both axes; that is a
box other than an inline box with `overflow` other than `visible` on both axes
or with paint containment). A box
clipped on one axis only is not flagged, since a child that lies outside the
box along that axis can still be visible along the other, and `clip-path` is
not flagged, since its shape can reach outside the border box. Text nodes are boxes without an
item under the box that lays them out, in flat-tree order among its element
children; for a box whose children are replaced by CSS `content` strings, a
side list of the box tree holds the element's computed style, whose `content`
strings a reader visits in place (`BoxTree::generated_pieces`), and a
`display: contents` element whose `content` strings take its place in a
paragraph (Lynx's `raw-text`) is recorded as a text box with its style in that
side list (added in stage 4: a Lynx `<text>`'s content is carried by such
elements, not by text nodes). On a Lynx page that holds most of the page's
text, so the list refers to the immutable style behind its `Arc` rather than
copying each string at every build. `CommittedFrame::box_scrolled_by`
answers the slot that scrolls a box's item: `PaintItem::slot`, which for a
scroll container is its own slot and is then replaced by that slot's
`parent`. This is where consumers
get what is rendered and in which order: slots resolved, `display: contents`
dissolved into the nearest box, `display: none` and skipped contents absent,
a descendant under a flat-tree ancestor whose `content` strings replace it
absent,
anonymous text boxes present, a `visibility: hidden` box present without an
item. The order is the flat tree's, not paint order and not `order`-modified;
an absolutely positioned box hangs under its flat-tree parent box, not its
containing block. The document element is the first root; each rendered
top-layer element follows its subtree as another root, and `::backdrop` boxes
are not recorded. Rectangles come from the items, composed at the consumer's
scroll offsets and timeline reading with the samples and corner mapping hit
testing uses (`crates/terminus/src/visual/space.rs`,
`crates/terminus/src/visual/hit.rs`), so CSS transforms, sticky offsets and
fixed positioning are included; a box without an `ElementBox` item, inline
content included, has none.

A build with the switch off records nothing: it tests the switch once and
does no work per box, and `PaintItem` does not grow. A paint-only commit that
reuses the paint order publishes the same `Arc<BoxTree>`. Switching the record
on marks a full visual change, so the next commit has the tree. Switching it
off marks nothing and owes no frame: the committed frame keeps its tree,
through paint-only commits as well, until the next paint-order build, which
records none. A build only to leave the tree out would cost a whole frame
for a record nothing reads any more.

## Accessibility on the observer thread

A pure derivation over (`Mirror`, committed frame, scroll offsets), built in
stage 3. It never reads a `Document`. A host's vocabulary reaches it as DOM
data (ruling 2026-12-09): its activation event names, given once to
`AccessibilityTree::new`, and the `role` attribute its element definitions
write on their own elements.

**Nodes.** Every element box and anonymous block box of the frame's box tree
that lies inside the scroll windows (below) is one node, identified by the
bits of its `NodeId`. Structure and order are the box tree's, so a
`display: contents` element, which has no box, has no node. Inline content is
a node without bounds. The document
element's box is the tree root; the other roots of the box tree (rendered
top-layer elements) are its last children. A text-node box is not a node: its
text belongs to the nearest ancestor box that is not inline content. A box
tree with no box (the document element is `display: none`) derives the
document element alone, with role `Document`, no children and no bounds, and
it has focus.

**Paragraph text.** A paragraph's text leaves out the text boxes flagged
invisible and the `content` strings of inline boxes flagged invisible; a
`visibility: visible` box inside a hidden one is read. The paragraph's own
`content` strings are read whatever its flag, since a paragraph whose
`visibility` is not `visible` has its semantics dropped. Known limit: a
paragraph whose `visibility` is not `visible` exposes no text, also when an
inline descendant of it is visible.

**Inputs that replace the document reads of PR #581.**

| Fact | PR #581 read | Now |
| --- | --- | --- |
| rendered children, their order | flat tree + computed `display` | box tree |
| host semantics | `AccessibilityHost::semantics(&Document, NodeId)` | DOM data on the mirror node, with no host callback: a default role is a `role` attribute the host's element definition writes on its element at construction, and an element is activatable when it has a listener of one of the activation names the host gives `AccessibilityTree::new`; the WAI-ARIA attributes (`role`, `aria-label`, `aria-hidden`, `aria-disabled`, `aria-selected`, `aria-valuetext`, `aria-roledescription`) are read by `terminus` from the mirror node |
| scroll view | the tag `scroll-view` | a box whose `ScrollSlot` is user-scrollable on an axis (`overflow: hidden` is a scroll container that is not) |
| `visibility` | computed style | a flag on the box |
| a paragraph's text | `paragraph_source_text` | the mirror text of the text-node boxes under the box, in box order; a box with CSS `content` text carries that text in the box tree |
| editing host, its type, its value | `is_editing_host`, `InputType::parse`, `host_value` | mirror attributes `contenteditable` and `type`; the text of the mirror node's text-node children |
| focus | `Document::focused` | the mirror node whose state has `ElementState::FOCUS` |
| modal dialog | `blocks_document` | `ElementState::MODAL` on the mirror node |
| rectangle | `bounding_client_rect` | `CommittedFrame::box_rects` |
| scroll offset and range | `scroll_box` | the box's `ScrollSlot` and the offsets the caller passes |

`AccessibilityTree::interest` is the listeners of the activation names plus
what `terminus` reads itself (`contenteditable`, `type`, the seven ARIA
attributes, the two state bits).

**Rules kept from PR #581.** Generic elements stay as `GenericContainer`;
`visibility` other than `visible` keeps the node and drops its semantics;
`aria-hidden="true"` hides the subtree; the children of children-presentational
roles are hidden; an exposed node under an element with a `tap` listener gets
`Click`; exposed nodes inside a scroll container get `ScrollIntoView`; a
paragraph's text is the value of a `Label` or the label of a role-bearing
element. A node's transform is a translation relative to the nearest ancestor
node with a rectangle, in that ancestor's unscrolled content coordinates, and
its bounds start at its own scroll offset, so a scroll changes the geometry of
the scroll container only.

**Clipping.** A node gets `clips_children` when its box is a scroll container
(it owns a scroll slot) or its box clips its descendants on both axes
(`RenderedBox::clips_children`, "Frame part: the box tree"), which adds
`overflow: clip` on both axes and paint containment. The flag is part of the
node's key, so a node whose flag changes is sent again. Bounds stay unclipped:
AccessKit's consumer and the platform adapters report a node's own rectangle
and use the flag only to leave out children that lie wholly outside the
flagged parent. Known limits: `clip-path` does not set the flag; a box clipped
on one axis only does not set it; and a descendant the flagged box does not
clip, because its containing block is further up (`position: absolute` or
`fixed`), is still left out by AccessKit's filter when it lies wholly outside
the box.

**Scroll windows** (decided 2026-12-07 from the test in "Measurements of
content outside the scroll windows"). A scroll slot's window is its
container's rectangle grown by one scrollport length on each side of each
axis whose `max_offset` is positive, intersected with the window of its
`parent` slot, so nested containers each apply their own window. A box with a
rectangle is in view when the rectangle meets the window of the slot that
scrolls its item; a box no slot scrolls always is; a box without a rectangle
takes its parent's answer. A box is sent when it is in view or one of its
descendants is sent, so a `position: fixed` box under a row far outside the
window is sent with the row's ancestors. The root is always sent.

**Updates.** The derivation keeps, per node, a fixed-size record (16 bytes):
a 64-bit key over what determines the node's placement and structure (parent,
the ids of its children, the translation, bounds and scroll values on a
1/64 CSS px grid, whether the node clips its children, whether its box is
user-scrollable, the inherited flags,
the visibility flag, the hash of its
paragraph text), the box index, and the two flags the node's own semantics
pass to its descendants. It keeps no `accesskit::Node` and no child list
between updates. Per box tree it keeps the subtree ends and paragraph text
hashes, and per pass each box's rectangle and the context it passes to its
children, which the rebuild of marked nodes reads.

- A new box tree, or scroll offsets that differ from the last pass, runs one
  pass over the boxes: it computes each node's key and builds an
  `accesskit::Node` only where the key differs from the stored one or the
  mirror node was touched since the last update.
- Touched mirror nodes with the same box tree and offsets build only those
  nodes, in time proportional to the touched nodes and their child counts. A
  touched node whose inherited flags for its descendants changed (`tap`
  listener, children-presentational role) falls back to the pass. A node
  touched only for its state (focus) is rebuilt with unchanged data.
- Nothing touched, same box tree, same offsets: no work and no update.
- A box tree with no box sends the document element alone when the last
  update had boxes or no update was sent before (then with the `TreeInfo`),
  and nothing while the box tree stays empty, also across new frames. It
  drops every per-node record, so when boxes return the pass builds every
  node again.

The pass is linear in the boxes of the frame and runs on the observer thread;
the paint-order build that produced the frame is linear in the same boxes on
the document thread.

The embedder-facing API is the one PR #581 proposed:
`LynxView::set_accessibility_active`, `EngineEvent::AccessibilityUpdate`,
`LynxView::accessibility_action`, with the first update after activation a
full tree.

## devtools stays on `bobcat-main`

Ruling 2026-12-10 (user), which withdraws the 2026-12-07 item that devtools
shares the mirror and moves to the observer thread. Every page-session domain
runs on `bobcat-main` over the `Document`
(`crates/bobcat-core/src/main/runtime/devtools.rs`), and worker sessions on
`bobcat-workers`. The observer thread and the `Mirror` serve accessibility
alone.

The move was built once and not merged: the session's envelope and routing,
and the `DOM` domain's tree reads and change events, on the observer thread
over the view's mirror. Compared with keeping the domain on the document
thread:

- What the move bought: `DOM.getDocument`, `DOM.requestChildNodes` and
  `DOM.pushNodesByBackendIdsToFrontend` were answered while `bobcat-main` ran
  a long task. Change events were not sooner: they came from what
  `bobcat-main` sent at the end of an entry.
- What it cost: a copy of every live DOM node on the observer thread (284
  bytes per node, "Open items") and, with accessibility off, the thread
  itself; a snapshot of the whole document at attach and at every change of
  interest; answers written by two threads with no order between them, so a
  `CSS` or box-model answer could describe a document newer than the change
  events the frontend had received; a mirror restart, and with it a full
  accessibility tree, at every attach and detach while accessibility was
  active; mirror requests held back while the mirror awaited a snapshot.
- The other domains could not follow: `Runtime` and `Console` need the realm,
  `CSS` the cascade's rule nodes and computed values, `Overlay` the
  document's painter, `DOM.getBoxModel` and node picking the layout and the
  hit test.

What is built instead: with the `devtools` feature, `terminus` notes the ids
of the nodes whose children, attributes, text or shadow root changed, while a
frontend holds a document, and the `DOM` comparison after a commit visits
only those and their known ancestors (`docs/terminus-architecture.md`,
"Devtools domains"). The comparison of every known node after each commit,
the cost the move was meant to take off the document thread, is gone without
the move. Browser engines place these agents the same way: Chromium's
`InspectorDOMAgent` runs on the renderer main thread and is told at the
mutation points.

## Verification

- Disabled: the DOM mutation benches (`crates/terminus/benches/lifecycle.rs`
  and the attribute and text cases) show no change in CodSpeed's instruction
  counts; `Document` gains no per-node field; no thread is spawned.
- Enabled: benches for one operation at each funnel, for a snapshot, for the
  mirror applying a batch, and for a derivation after a one-node change and
  after a scroll; memory per mirrored node; readings on real cards with the
  `measure` program.
- Correctness: mirror equivalence (above); the accessibility scenarios of
  PR #581's tests, each update applied to an `accesskit_consumer::Tree`; an
  incrementally derived tree equals one derived from a fresh snapshot and the
  same frame.

### Measured

Local readings on aarch64-apple-darwin, release profile, against main at
`91d53f466`. Instruction counts are retired instructions from
`/usr/bin/time -l` over a fixed loop per funnel; one operation is the
difference of two iteration counts divided by their difference, median of five
runs. Two builds of the same source differ by about 6 instructions per
operation, so a smaller difference is not evidence. CodSpeed's counts come
from CI.

**Never activated.** A view whose accessibility was never activated has no
thread, no channel and no mirror; `Node<()>` stays 224 bytes; `Document<()>`
grows from 10,976 to 10,992 bytes.

| Operation | Main | This design | Difference |
| --- | --- | --- | --- |
| create and drop a node | 3087.3 | 3034.0 | −53.3 |
| insert and remove a child | 1595.9 | 1600.5 | +4.6 |
| set an attribute, existing | 504.9 | 503.5 | −1.4 |
| set then remove an attribute with a dynamic name | 2325.5 | 2322.0 | −3.5 |
| set `class` | 525.8 | 529.9 | +4.1 |
| set the inline style | 4230.1 | 4231.7 | +1.7 |
| set text | 1319.8 | 1325.6 | +5.7 |
| add and remove a listener | 359.9 | 367.9 | +8.0 |
| change element state | 107.5 | 109.5 | +2.0 |
| rebuild the paint order of a page | 7,038,478 | 7,043,373 | within the spread |
| SVG: set `fill` | 6105.1 | 6097.8 | −7.3 |
| SVG: set then remove `fill` | 9265.6 | 9248.2 | −17.3 |
| SVG: set `fill-opacity` | 4587.5 | 4577.0 | −10.5 |
| SVG: set then remove `fill-opacity` | 7975.1 | 7964.5 | −10.6 |
| SVG: set `text-overflow` | 5314.5 | 5354.7 | +40.2 |
| SVG: set then remove `text-overflow` | 9313.9 | 9307.6 | −6.2 |

The listener pair is two tests of the observation pointer, each of which also
loads the pointer to the arenas, which the listener table does not otherwise
need. Two rows have no explanation yet: create and drop is below main, and
SVG `text-overflow` is above it only when the value changes, with the same
attribute code as the other SVG rows.

**Binary size.**

| Binary | Main | This design | Difference |
| --- | --- | --- | --- |
| `bobcat`, macOS | 29,486,048 | 30,056,480 | +570,432 (+1.93 %) |
| `bobcat_wasm_bg.wasm` after `wasm-opt -Oz` | 14,169,198 | 14,370,933 | +201,735 (+1.42 %) |
| the same, `gzip -9` | 5,037,443 | 5,097,290 | +59,847 (+1.19 %) |

Of the macOS binary's code, about 241 KB is AccessKit and its macOS adapter
(`accesskit` 45 KB, `accesskit_consumer` 102 KB, `accesskit_macos` and
`accesskit_winit` 94 KB), 35 KB is `bobcat-cli`'s adapter and prompt code,
51 KB is `bobcat-core`'s observer and about 69 KB is `terminus` (the second
instance of the paint-order builder, the one that records boxes, 35 KB;
observation and mirror 14 KB; derivation 12 KB; growth in existing functions
17 KB; less 9 KB in the instance that records nothing). The rest is spread
over other code. The wasm build has no adapter and no `accesskit_consumer`;
its growth before `wasm-opt` is `accesskit` 57 KB, the observer 53 KB and
`terminus` about 86 KB. In both, `<accesskit::Node as Debug>::fmt` is 33 to
40 KB. The sizes per owner are distances between symbols, so the totals are
exact and the split between owners is approximate.

**Activated.** On a 3,302-node page the snapshot is 589,350 bytes (178 per
node) and the mirror 937,326 bytes (284 per node; a `MirrorNode` is 128
bytes); the document itself is 5,658,513 bytes (1,714 per node). The
derivation keeps 16 bytes per node and a box is 24 bytes. Recording the box
tree adds about 1.50 M instructions to a paint-order rebuild of 16.37 M on a
page of 1,000 texts (9 %).

Derivation, local walltime, order of magnitude only, 3,001 elements: first
update 190 µs, an update with nothing changed 10 ns, one marked node 125 ns,
one scroll step 120 µs. The walk it replaces took 600 µs for a first update
and 1 ms for an unchanged one.

**Not measured:** CodSpeed instruction counts; real cards with the `measure`
program; the time from a settled entry to the update reaching the embedder;
the headed macOS adapter with VoiceOver.

## Stages

1. `terminus`: operations, interest, log, snapshot, `Mirror`, equivalence
   tests, benches.
2. `terminus`: the box tree in the frame and rectangle composition for a box.
3. `terminus`: accessibility derivation over mirror and frame
   (`AccessibilityTree`) and its per-node rules.
4. `bobcat-core`: the observer thread, sending batches and frames to it, the
   Lynx semantics as DOM data (the activation event names and the `role`
   attributes element definitions write), the embedder API, end-to-end
   tests.
5. `bobcat-cli`: the macOS adapter and the prompt commands.
6. Not built: devtools on the observer thread, withdrawn by ruling on
   2026-12-10 ("devtools stays on `bobcat-main`").
7. `bobcat-wasm`: the DOM mirror for Chrome.

Stages 1 to 5 are built.

## Open items

- The observer's work for a view is not ordered against the view's other
  notices: an update derived from an entry's batch is posted from the
  observer thread, after the notices `bobcat-main` posted in the same entry
  and possibly after those of later entries.
- An activation while a trapped thread is still held by another view is
  reported as `EngineEvent::Panicked`, which ends the view; there is no
  nonfatal event for it. (A spawn failure of `bobcat-observer` is returned by
  `LynxView::set_accessibility_active` and leaves the view running.) On
  wasm32 with `panic = "abort"`, a panic on the thread has no hook reporting
  it, as nothing activates the thread there yet.
- A scroll runs the pass over every box of the frame, not only the scrolled
  container's subtree; restricting it is decided after measuring real cards.
- One observer thread per group is assumed; wasm, where every thread is a Web
  Worker, may host the observer's work on the embedder's Worker instead.
- Inline content has no `ElementBox` item and no rectangle in the box tree.
  The frame already holds one hit-only `InlineFragment` item per visible
  fragment of an inline box (its node, its rectangle in the paragraph's content
  box, the paragraph's space), so an inline box's rectangle can be the union of
  its fragments composed like any item. A nested Lynx text element, and the
  text itself, has only the paragraph's one `TextRun` item (the paragraph's
  glyph origin and box size); their rectangles need the paragraph's range
  boxes (`text_range_boxes`), which the frame does not carry.
- Text ranges (`Role::TextRun`, character geometry) and the part of the Lynx
  surface that is not built (`LynxAccessibilityModule`, the UI methods and
  events). The `accessibility-*` attributes and `a11y-id` are not supported,
  by ruling (2026-12-09).
- A `display: contents` element has no box and so no node; a label or role on
  it is not exposed. Browsers keep a node for it.
- The mirror takes 284 bytes per node against the snapshot's 178; nothing has
  tried to make `MirrorNode` smaller.
- `<accesskit::Node as Debug>::fmt` stays in both binaries, most likely
  through `EngineEvent`'s derived `Debug`, which was not confirmed. A `Debug`
  for the update that prints a count instead of every node would remove it.
- No assistive technology has read the tree through AppKit yet.
