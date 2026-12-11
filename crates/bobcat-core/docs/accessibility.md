# bobcat-core: Accessibility

Part of the agent guide for `crates/bobcat-core`; the index
[crates/bobcat-core/AGENTS.md](../AGENTS.md) lists the other topics, and the
root [AGENTS.md](../../../AGENTS.md) holds the mission, the standards and
dependency policies, the workspace map, the toolchain and testing. Paths in
backticks are relative to the repository root.

`terminus` derives the accessibility tree from a mirror of the DOM and a
committed frame (`crates/terminus/src/accessibility/`; its rules are
`docs/terminus-architecture.md`, "Accessibility tree"). This crate supplies
the Lynx vocabulary as DOM data: the activation event names
(`src/main/tree/accessibility.rs`, `ACTIVATION_EVENTS`) and the `role`
attribute some element definitions write on their own element, runs
the derivation on the group's observer thread (`src/observer/`), sends it
what the document recorded (`src/main/runtime/accessibility.rs`) and runs the
actions an assistive technology requests on the document thread. Platform
adapters (macOS, Windows, Linux, the browser) are the embedders'. The design
and its stages are `docs/observer-design.md`.

## Public surface

- `bobcat_core::accesskit` re-exports the `accesskit` crate the tree is built
  with (`terminus::link::accesskit`, 0.25).
- `LynxView::set_accessibility_active(active)` sends
  `ToMain::AccessibilityActive`, carrying the group's `ObserverLink` when
  `active` is true. It fails with `EngineError::NotReady` once the view is
  cancelled, and with `EngineError::Thread { name: "observer", .. }` when the
  observer thread cannot be started; then nothing is sent and the view goes
  on. A view may be activated before it boots.
- `LynxView::accessibility_action(request)` sends
  `ToMain::AccessibilityAction(Box<ActionRequest>)`. It fails with
  `EngineError::NotReady` once the view is cancelled.
- `EngineEvent::AccessibilityUpdate(Box<accesskit::TreeUpdate>)` reaches the
  embedder from `LynxView::pump`, from `ViewNotice::AccessibilityUpdate`,
  the way `TextInputStateChanged` does: dropped once the view has failed or
  been cancelled. The first update after activation holds the full tree
  (`tree: Some`); each later one holds the nodes that changed. After a
  deactivation and a reactivation the next update derived for the view is
  a full tree (the reactivation attaches a new view key, below), but
  updates the observer posted for the old key may still arrive from `pump`
  before it, and an embedder drops them. The tree's
  coordinates are device px, and a node id is the element's `NodeId` bits
  (`NodeId::from_bits` reads one back).

## Threads

| Thread | Does |
| --- | --- |
| `bobcat-main` | observes the document while the view is active, takes what it recorded at the end of each settled entry and sends it; runs the actions |
| `bobcat-observer` | one per group, while a view of the group is active: a `Mirror` and an `AccessibilityTree` per view, the derivation, the `ViewNotice` |
| embedder | starts `bobcat-observer` when a view is activated and the group has none; `LynxView::pump` turns the notice into `EngineEvent::AccessibilityUpdate` |

`ObserverHome` (`src/observer/mod.rs`) is the group's handle on
`bobcat-observer`, held by `GroupInner` on the embedder thread, where
`LynxGroup::spawn` starts the group's other threads.
`LynxView::set_accessibility_active(true)` asks it for an `ObserverLink`: the
link of the running thread, or, when no link is alive, a thread started by
that call (`threads::ThreadBuilder`, name `bobcat-observer`). The link
travels in `ToMain::AccessibilityActive`, and on `bobcat-main`
`ObserverLink::attach` makes the `ObservedView` that the view's
`DocumentSlot::observation` holds while it is active; an activation of a view
that is already active drops its link. `ObservedView` sends `Detach` when
dropped. The home holds the thread only weakly, so the thread runs while an
`ObservedView` or an activation message on its way holds a link, and dropping
the last link closes the channel and joins the thread; nothing counts views.
So with accessibility never activated there is no thread, no channel and no
mirror, and `settle_entry` tests one `Option`.

The embedder thread starts it because of wasm32. There an engine thread is a
Web Worker created by the Worker that asks for it, and a Worker that does not
return to its event loop, as `bobcat-main` does not, cannot start one:
started from `bobcat-main`, the observer Worker never ran (Chrome 158). The
thread compiles for wasm32; nothing activates it there yet.

## Messages

`ToObserver` (`src/observer/mod.rs`), on one `std::sync::mpsc` channel per
group, carries only `Send` data:

- `Attach { view, outbox }`: a view key and the view's `HostOutbox`, through
  which the observer posts `ViewNotice::AccessibilityUpdate` and wakes the
  embedder (`HostOutbox::notify`).
- `Commit(Box<Commit>)`: the view key, the batch `Document::take_operations`
  returned, if it returned one (the first after an observation starts is the
  snapshot), the `Arc<CommittedFrame>` when the document's committed frame
  has a commit id other than the last one sent, and the scroll offsets when
  they differ from the last ones sent.
- `Detach { view }`.

The observer blocks on the channel, then takes everything already queued:
the batch of each `Commit` that carries one is applied to the view's mirror
(`Mirror::apply`, then `AccessibilityTree::mark` with `Mirror::touched`), and
only the newest frame and offsets of a view are kept. A view's batches come
from one `ObservedView` over one channel, in order, so a batch the mirror
refuses (`MirrorError`) is a defect of this crate: `View::apply` panics, and
the thread traps as for any other panic on it. Then each view that received a `Commit` is
updated once (`AccessibilityTree::update`, on a tree built with
`AccessibilityTree::new(ACTIVATION_EVENTS)`), and an
update that is `Some` is posted.

## Activation and the publishing point

`DocumentSlot::set_accessibility_active` (`src/main/runtime/accessibility.rs`)
attaches the view and, when the document exists, calls
`ObservedView::observe`: `Document::observe` with
`AccessibilityTree::interest(tree::accessibility::ACTIVATION_EVENTS)` (the
`tap` listener, and what `terminus` reads itself: `contenteditable`, `type`,
the WAI-ARIA attributes, focus and modal state),
and `Document::set_box_tree_recorded(true)`. The next batch taken from the
document is then the snapshot.
`create_document` does the same for a document created while the view is
active. Deactivating drops the `ObservedView` (which sends `Detach`), calls
`Document::unobserve` and turns the box tree record off. Turning it off
marks no visual change, so deactivating commits no frame; the committed
frame keeps its tree until the document's next paint-order build. A
reactivation attaches a new view key and turns the record on, which marks a
full visual change, so its first update is a full tree over a newly built
box tree. `LynxView::reload` keeps
the document (it reruns the framework inside the same realm), so after a
reload the updates go on from the tree before it.

`settle_entry` (`src/main/runtime/lib.rs`) calls
`DocumentSlot::publish_observation` right after `commit_if_dirty`. It
returns at once while inactive; otherwise it skips while a startup
stylesheet is unsettled or failed (when `commit_if_dirty` returns early) or
while the document `needs_render`: no layout for the current state, or a
commit held for the painter's next frame post, which keeps `needs_render`
true even after an entry laid the document out ahead of its script, so the
operations stay in the document's log until the document is settled and go
out together with the frame committed in that entry. Otherwise
`ObservedView::publish` takes the batch (`None` when nothing was recorded
since the last one), compares
`Document::committed_frame`'s commit id with the last one sent, which covers
every frame `Document::commit` produced in the entry (`commit_if_dirty`, the
one in `commit_flush`) and a frame held while the view has no painter, and
reads the offsets; it sends nothing when all three are empty or unchanged.
Every job that reaches the realm runs through `owner::enter` (or
`owner::enter_holding`), whose epilogue
calls `after_timers` and so `settle_entry` once: every command
(`ToMain::Posted`, whose `adopt_scroll_offsets` applies the painter's scroll
offsets, among them), timers, worker events, font-face loads, module loads
and boot. So an entry sends at most one message, and every change to the
document is sent by the entry that made it.

**Scroll offsets.** The painter scrolls without a commit and the document
adopts the offsets (`docs/painter.md`). For each `ScrollSlot` of the committed
frame, `Document::scroll_offset(slot.node)` is compared with `slot.offset`;
the list of slots that differ is sent when it differs from the list last
sent, and replaces the observer's whole table. The observer answers
`offset_of` from that table and `None` for a slot without an entry.

**A panic** on `bobcat-observer` is caught around its loop and reported to
every view attached at that moment as `EngineEvent::Panicked`, with the
context "the observer thread panicked" (`realm::policy::observer_panic`); as
for a panic on `bobcat-main`, the view ends. The thread then sets its
`trapped` flag and unwinds. A view that activates while the trapped thread
is still held by an attached view is told the same at once. Once every
attached view has let go, the thread is joined and a later activation starts
a new one. On wasm32 with `panic = "abort"` no hook reports it. A thread that
cannot be started is not a panic: `set_accessibility_active` returns the
error and the view goes on.

## Lynx semantics

There is no callback from `terminus` into this crate (ruling 2026-12-09). On
the web platform an element's semantics are DOM data read by one reader in
the engine, so the Lynx vocabulary reaches `terminus` as data.

**Default roles.** These element definitions write a `role` attribute on
their own element in `constructed`, through
`tree::accessibility::write_role`. `Document::create_element` runs
`constructed` before it returns, so the element has no attribute yet:

| Tag | `role` | Role |
| --- | --- | --- |
| `image` (`src/main/tree/image.rs`) | `img` | `Image`, exposed without a label too |
| `lynx-svg` (`src/main/tree/lynx_svg.rs`) | `img` | `Image` |
| `list` (`src/main/tree/list.rs`) | `list` | `List` |
| `list-item` (`src/main/tree/list.rs`, a definition with only `constructed`) | `listitem` | `ListItem` |

A custom element definition has no callback for an inserted child, so the
list cannot write on its cells, and `list-item` has a definition of its own.
The attribute is the author's to change: an author's `role` replaces it, and
removing `role` leaves the element without a role. No definition observes
`role`, and nothing restores it.

`scroll-view` and `list` are scroll containers themselves, and `terminus`
gives a box whose scroll slot is user-scrollable the role `ScrollView`, so
`scroll-view` writes nothing. A `scroll-view` with `enable-scroll="false"`
gets `overflow: hidden` and is not a scroll view, nor is a `view` with
`overflow: hidden`. `list`'s own `role` comes first. `video`,
`filter-image` and `inline-image` have no default role (`filter-image` and
`inline-image` have no definition in this crate). `text`, the text fields
(their shadow editing host) and `dialog` get their roles from `terminus`.

**Activation.** `ACTIVATION_EVENTS` is `["tap"]`. `terminus` makes an
element activatable while its mirror node has a listener of one of these
names (the document records the transitions of the `tap` listener count
while observed). Every `__AddEvent` form and `__AddEventListener` register
under the event name, so `bindtap`, `catchtap`, `capture-bindtap`,
`capture-catchtap` and `global-bindtap` all count.

Names, states and author roles are WAI-ARIA attributes (`role`,
`aria-label`, `aria-hidden`, `aria-disabled`, `aria-selected`,
`aria-valuetext`, `aria-roledescription`), which `terminus` reads from the
mirror node itself (`docs/terminus-architecture.md`, "Accessibility tree").

## Actions

`perform_accessibility_action` reads `target_node` with `NodeId::from_bits`
and `Document::accessibility_element` (the container for an anonymous block
box); a node that no longer exists is ignored without error. Failures of the
listeners it runs are reported as `ListenerFailed`.

| Action | What runs |
| --- | --- |
| `Click` | what a touch tap delivers, through `deliver_input_event`, at the centre of the target's `bounding_client_rect` (the origin when it has none), pointer id `u32::MAX`, device `Touch`: first `click` with the target as its release (which also focuses an editing host, as a tap does), then `tap`, in the order the painter's router emits them on a pointer up (`click_step` before `synthesize`, `crates/terminus/src/painter/gesture.rs`), each only when the name is routed, as the painter sends only routed names |
| `Focus` | on an editing host, the `focus` UI method a script's `callElementMethod` runs (`invoke_ui_method`): on the text field that holds the host, the field's own; on another host, the base set's (`Document::focus`); nothing on an element that is not an editing host |
| `ScrollIntoView` | the `scrollIntoView` base method with `{"scrollIntoViewOptions":{}}`: instant, block `start`, inline `nearest`, the nearest scroll container |
| any other | ignored |

## Not supported

By ruling (2026-12-09) the engine reads none of Lynx's `accessibility-*` attributes (`accessibility-label`, `accessibility-status`, `accessibility-element`, `accessibility-elements-hidden`, `accessibility-traits`, `accessibility-heading`, `accessibility-value`, `accessibility-role-description`, `accessibility-elements`, `accessibility-elements-a11y`, `accessibility-exclusive-focus`, `accessibility-actions`, `accessibility-enable-tap`) nor `a11y-id`; authors use WAI-ARIA `role` and `aria-*` attributes, which web-core passes to the browser's DOM unchanged (`lynx-stack/packages/web-platform/web-core/ts/client/mainthread/utils/setElementPropertyOrAttribute.ts`) while it reads no `accessibility-*` attribute.

Not read, by ruling: the page config's `enableAccessibilityElement` and
`enableA11y`, and the `ios-*` and `android-*` attributes.

## Not built

`LynxAccessibilityModule`, the UI methods `requestAccessibilityFocus`,
`fetchAccessibilityTargets` and `innerText`, and the events `activeElement`,
`a11y-mutations` and `accessibilityaction`.

## Tests

`src/main/tree/image.rs`, `lynx_svg.rs` and `list.rs` test that
construction writes the default `role`, that an author's `role` replaces it
and that removing it leaves none (`tree::accessibility::assert_default_role`);
`src/observer/tests.rs` tests the
thread's lifetime and its trap; `src/main/runtime/tests.rs` tests a document
created after activation; `src/main/accessibility_tests.rs` boots a card and
applies every update to an `accesskit_consumer::Tree`: no update while
inactive, one full tree on activation, Lynx tags and ARIA attributes in the
tree (the default roles above, no `Video` role, no scroll view for
`overflow: hidden` or `enable-scroll="false"`, an image with `role="none"`,
and no label from `accessibility-label`), a `tap` listener of each form,
`Click`, `ScrollIntoView`
(the scroller changes, nodes sent before change only in which children are in
its window), `Focus`, activation before boot and a reload, deactivation and
reactivation, the thread's lifetime, a painter scroll without a commit, and
two views of one group. Updates come from another thread, so the tests wait
with a round trip (`LynxView::observer_sync`, test-only `ToMain::ObserverSync`
and `ToObserver::Sync`): the document thread forwards it at the end of the
entry's `settle_entry`, and the observer answers it after deriving from
everything it received before it.
