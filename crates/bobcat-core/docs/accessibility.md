# bobcat-core: Accessibility

Part of the agent guide for `crates/bobcat-core`; the index
[crates/bobcat-core/AGENTS.md](../AGENTS.md) lists the other topics, and the
root [AGENTS.md](../../../AGENTS.md) holds the mission, the standards and
dependency policies, the workspace map, the toolchain and testing. Paths in
backticks are relative to the repository root.

`terminus` builds the accessibility tree (`crates/terminus/src/accessibility/`;
its rules are `docs/terminus-architecture.md`, "Accessibility tree"). This
crate supplies what Lynx tags and `accessibility-*` attributes mean
(`src/main/tree/accessibility.rs`, `LynxAccessibility`), keeps the view's
active flag, publishes the updates and runs the actions an assistive
technology requests (`src/main/runtime/accessibility.rs`). Platform adapters
(macOS, Windows, Linux, the browser) are the embedders'.

## Public surface

- `bobcat_core::accesskit` re-exports the `accesskit` crate the tree is built
  with (`terminus::link::accesskit`, 0.25).
- `LynxView::set_accessibility_active(active)` sends
  `ToMain::AccessibilityActive`. It fails only with `EngineError::NotReady`
  once the view is cancelled; a view may be activated before it boots.
- `LynxView::accessibility_action(request)` sends
  `ToMain::AccessibilityAction(Box<ActionRequest>)`, with the same error.
- `EngineEvent::AccessibilityUpdate(Box<accesskit::TreeUpdate>)` reaches the
  embedder from `LynxView::pump`, from `ViewNotice::AccessibilityUpdate`,
  the way `TextInputStateChanged` does: dropped once the view has failed or
  been cancelled. The first update after activation holds the full tree
  (`tree: Some`); each later one holds the nodes that changed. The tree's
  coordinates are device px, and a node id is the element's `NodeId` bits
  (`NodeId::from_bits` reads one back).

## The active flag and the publishing point

`DocumentSlot::accessibility` holds the flag. `set_accessibility_active`
sets it and calls `Document::set_accessibility_active` when the document
exists; `create_document` passes it to a document it creates, so a view
activated before boot publishes a full tree once the document has a layout.
`LynxView::reload` keeps the document (it reruns the framework inside the
same realm), so after a reload the updates go on from the tree before it.
Deactivating drops the document's retained state, so a reactivation starts
with a full tree.

`settle_entry` (`src/main/runtime/lib.rs`) publishes, after
`commit_if_dirty`: `DocumentSlot::publish_accessibility` returns at once
while inactive; otherwise it skips while a startup stylesheet is unsettled
or failed (when `commit_if_dirty` returns early) or while the document
`needs_render` (no layout for the current state), and else sends what
`Document::accessibility_update(&LynxAccessibility)` answers. Every job that
reaches the realm runs through `owner::enter`, whose epilogue calls
`after_timers` and so `settle_entry` once: every command (`ToMain::Posted`,
whose `adopt_scroll_offsets` applies the painter's scroll offsets, among
them), timers, worker events, font-face loads, module loads and boot. So
an entry publishes at most one update, and every change to the document is
published by the entry that made it.

## Lynx semantics

Tags (`LynxAccessibility::semantics`); a traits role or the heading
attribute replaces the tag role:

| Tag | Role |
| --- | --- |
| `image`, `filter-image`, `inline-image`, `lynx-svg` | `Image`, exposed without a label too |
| `scroll-view` | `ScrollView` |
| `list` | `List` |
| `list-item` | `ListItem` |
| `video` | `Video` |

`text`, the text fields (their shadow editing host) and `dialog` get their
roles from `terminus`.

Attributes, read as strings; "true" below means `""` or `"true"`, ASCII
case-insensitive:

| Attribute | Effect |
| --- | --- |
| `accessibility-label` | the label; with a non-empty `accessibility-status`, status + `", "` + label, and the status alone when the label is empty or absent (Android `CustomAccessibilityDelegateCompat.java:140-152`, iOS `LynxUI.m:2677-2695`) |
| `accessibility-element` | absent: `Exposure::Auto`; true: `Force`; any other value: `Suppress` |
| `accessibility-elements-hidden` | true: `hidden` |
| `accessibility-traits` | split on `,`, exact lowercase tokens, unknown ones ignored (iOS `LynxConverter+UI.m:28-70`). The first token naming a role gives it: `button` `Button`, `link` `Link`, `image` `Image`, `header` `Heading`, `search` `SearchInput`, `text` `Label`, `adjustable` `Slider`, `tabbar` `TabList`. `selected`: `selected = Some(true)`; `disabled`: `disabled`. `none`, `playable`, `keyboard`, `summary` and `updating` change nothing |
| `accessibility-heading` | true: `Heading` when the traits gave no role |
| `accessibility-value` | `value` |
| `accessibility-role-description` | `role_description` |
| a `tap` listener | `activatable` (`Document::has_listener(element, "tap")`); every `__AddEvent` form and `__AddEventListener` register under the event name, so `bindtap`, `catchtap`, `capture-bindtap`, `capture-catchtap` and `global-bindtap` all count |

Not read, by ruling: the page config's `enableAccessibilityElement` and
`enableA11y`, `accessibility-enable-tap`, and the `ios-*` and `android-*`
attributes.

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

## Not built

`accessibility-elements`, `accessibility-elements-a11y`,
`accessibility-exclusive-focus`, `accessibility-actions`, `a11y-id`,
`LynxAccessibilityModule`, the UI methods `requestAccessibilityFocus`,
`fetchAccessibilityTargets` and `innerText`, and the events `activeElement`,
`a11y-mutations` and `accessibilityaction`.

## Tests

`src/main/tree/accessibility.rs` tests every mapping row on a document;
`src/main/accessibility_tests.rs` boots a card and applies every update to an
`accesskit_consumer::Tree`: no update while inactive, one full tree on
activation, the mapping, `Click`, `ScrollIntoView` (one changed node, the
scroller), `Focus`, activation before boot and a reload, and deactivation.
