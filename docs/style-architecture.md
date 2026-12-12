# Style architecture

The repository contains one standards-oriented DOM/CSS core, a rendered
runtime core, and one Lynx policy layer above them:

```text
bobcat-cli ───▶ bobcat-core ───▶ terminus ─┬─▶ vendor/stylo
                     ▲                ├─▶ seldon
   packages/bobcat-element            └─▶ vello_gpu/wgpu
   (embedded Element PAPI runtime,
    drives bobcat-core's tree module
    through `bobcat-internal:host` ESM imports)
```

`terminus` owns the generic document, styling, invalidation, layout seam, visual
order, and private paint pipeline.
The Lynx runtime element layer is split across the boundary it crosses:
`bobcat_core::tree` is the native half — Lynx page policy over
`terminus::link::Document<()>`: view/device configuration and UA defaults — and
`packages/bobcat-element` is the script half, owning Element-PAPI member
policy, tag vocabulary, and handle lifecycle, without moving any of those
concerns into the standards core.
`bobcat-core` composes that tree with runtime protocols and owns QuickJS, but
re-exports no DOM/GPU or renderer conveniences.
`bobcat-cli` is an independent product that embeds `bobcat-core` only through
the opaque `LynxView` facade and its resource, draw-target, and OS host
contracts. `terminus`'s `render` module remains the internal DOM-free resource/GPU
floor; `bobcat-core` does not re-export it.

The audited normal-build surface and every test-feature exception are listed
in [terminus-link-api.md](terminus-link-api.md).
See
[`runtime-architecture.md`](runtime-architecture.md) for the full dependency,
feature, and frame-flow walkthrough. Decoded `.web.bundle` style ingestion runs
through the rule-construction seam (`Document::build_style_rule` and friends,
then `Document::append_rules`); `Document::add_stylesheet` remains the seam for
CSS supplied as text.

## The terminus core: one tree, Document-mediated mutation

- **One tree, four aligned arenas.** `Document<T>` owns a fixed-address
  `TreeArenas<T>` (held through `ArenaBox`'s raw pointer) whose primary
  `Slab<Node<T>>` selects every `NodeId`: slot
  zero is the real `NodeData::Document`, and later slots are element/text
  nodes. Its payload and Stylo traversal/invalidation slabs share those IDs.
  A separate inline `DocumentLayoutState` owns the fourth, layout/text-state
  slab; nodes point only to the fixed tree arenas, so moving the document does
  not invalidate a layout-state address. Every side insertion asserts that it
  received the primary slab's key, and removal clears all four entries before
  an ID can be reused. Computed styles remain in Stylo-owned node data;
  durable rounded/unrounded layouts live in each state-owned `LayoutSlot`.
- **Each document owns its style context.** `Document::new` constructs a private
  style engine containing the `Stylist`, device, stylesheet set, cascade
  pipeline, base URL, and the `SharedRwLock` its author sheets and inline
  styles are under. Documents cannot share or exchange author stylesheets,
  rule objects, or that lock accidentally. User-agent sheets are the one
  exception, by design: every one is parsed under a single process-wide lock
  (`style/engine.rs`'s `USER_AGENT_LOCK`, the lock Gecko's UA sheets share),
  so a `UserAgentStylesheet` parsed once is mounted by every document, and
  stylo's user-agent cascade-data cache answers a new document with the
  cascade data an earlier one built from the same sheet. Stylo already reads each origin
  under its own guard (`StylesheetGuards::ua_or_user` against `::author`),
  which `StyleEngine::rule_guards` fills from the two locks. Nothing writes
  under the user-agent lock: stylo's lock is a borrow counter, so a write
  while another thread reads would panic.
- **Mutation carries invalidation.** Matching-relevant setters such as
  `set_classes`, `set_attribute`, `add_element_state`,
  `remove_element_state`, `set_inline_style`, `set_inline_style_property`,
  `insert_before`,
  `remove_element`, `drop_element`, and `drop_subtree` record their own
  pre-mutation snapshots or scoped restyle hints before changing the tree.
  A `drop_element` of an already-detached node records nothing and
  invalidates no retained frame: what it frees was not rendered.
  Stylesheet and device operations schedule the document root in the same call.
  Embedders cannot set, clear, or query internal traversal dirty state.
- **Attribute-derived styles have their own cascade origin.**
  `Document::set_presentational_hint` updates an optional per-element
  `Arc<Locked<PropertyDeclarationBlock>>`, using the same property parser as
  inline style. `TElement::synthesize_presentational_hints_for_legacy_attributes`
  contributes that block at Stylo's `CascadeOrigin::PresHints`, below author
  rules and above normal user rules. Updates re-match the element; Stylo's
  existing sharing checks compare its hints. The block never serializes into
  `style`, so replacing inline declarations cannot erase attribute-derived
  values. Attribute interpretation remains embedder policy.
- **Payloads are opaque.** Each element/text node retains the `T` supplied
  for it, and `Node<T>::payload` exposes a shared reference.
  The DOM core neither mutates the payload nor derives selector-visible state
  from it. IDs, classes, inline style, CSS scope markers (the `l-css-id`
  attribute `__SetCSSId` writes), and dataset entries must be ordinary DOM
  attributes.
- **The public core is crash-on-misuse.** Query methods return `Option`;
  mutation methods treat stale IDs, cycles, a second document element, and
  invalid insertion references as caller bugs. The private runtime validates
  script-provided primitive/live `NodeId`s and tree-mutation preconditions
  before entering these methods, reporting misuse as a JavaScript error.
- **IDs are document-local raw indices.** `NodeId` has no document token or
  allocation generation, and an index may be reused after removal. The
  Element PAPI runtime's handle objects unmap on drop, so a live handle
  never resolves to a reused slot; anything else that replays a stale id is
  a caller bug.
- **One-word handles, no mirror tree.** Every node points to the fixed arena
  set. The same plain `&Node<T>` implements Stylo's `TNode`, `TElement`,
  `TDocument`, and `TShadowRoot` according to `NodeData`. Styling
  traverses the real document in place; text nodes remain in DOM/layout child
  iteration but are skipped by selector matching and cascade.
- **Three trees, one arena.** A shadow root is a fourth `NodeData` kind,
  attached to its host rather than listed among its children. Selector
  matching climbs the **node** tree, so a combinator simply runs out of
  parents at a shadow root and Stylo retries against the featureless host
  (`:host`). Traversal, inheritance, layout, paint, and hit testing read the
  **flat** tree — hosts replaced by their shadow trees, `<slot>`s by their
  assigned nodes — through `Node::flat_children`/`flat_parent_id`. Each
  shadow root owns the scoped `CascadeData` its tree matches against instead
  of the document's author rules.
- **Custom elements are behavior, not vocabulary.** `Document::define` binds
  one `dyn CustomElement<T>` handler to one injected local name; the DOM core
  owns the state machine (`uncustomized`/`constructing`/`custom`), the
  observed-attribute filter, and the reaction queue. Scope is user-agent
  components: `define` requires every definition to precede its elements, which
  removes the standard's upgrade half, so `ElementState::DEFINED` is seeded at
  creation and never moves.
  Reactions are queued and drained at each public mutation's boundary, so a
  lifecycle callback never observes a half-applied DOM algorithm.
- **Debug-only contract checks.** Styling side data guards Stylo's
  one-worker-per-element discipline and traversal phases in debug builds.
  These checks compile away in release builds.

## Ownership boundaries

| Layer | Owns | Must not own |
| --- | --- | --- |
| `terminus` | `Document<T>` and its aligned arenas; DOM topology and attributes; private style context and damage harvest; invalidation-carrying mutation; inline parsing; matching, cascade, media evaluation, computed values; the concrete `seldon` host; private visual order, `Painter`, and retained display list; the `ImageStore` contract the embedder implements | Pluggable renderer policy, Lynx tags or Element-PAPI opcodes, JS handle lifetime, payload semantics, `<page>` policy, bundle decoding/`StyleInfo` lowering, Lynx UA defaults, view metrics, GPU surface/window policy |
| `bobcat-core` | Opaque `LynxView` and `Painter`; injected resource, image-store, draw-target, and OS-input contracts; private Lynx page policy (`page` root, device construction, UA stylesheet); private engine/tree/runtime; the crate-owned QuickJS realm; the native `bobcat-internal:host` ESM and embedded Element PAPI runtime | Re-exporting `terminus`, exposing engine/tree/document/realm handles, bundle decoding or config parsing, an element-host trait, matcher/cascade/layout/paint algorithms, public `PaintOrder`, or the PAPI member surface itself (that is `packages/bobcat-element`'s) |
| `terminus::render` (the DOM-free floor) | The `ImageStore` trait an embedder implements; the rasterizer (`vello_gpu`) and its `kurbo`/`peniko`/`wgpu` re-export boundary; headed/headless GPU submission and readback helpers | `Document`, `NodeId`, computed styles, layout, paint order, Lynx runtime vocabulary, or DOM mutation policy |
| `vendor/stylo` | CSS grammar, selector/rule-tree/cascade primitives, and the maintained Lynx CSS extension grammar behind the `lynx` feature | Runtime protocol, document ownership, bundle ingestion, or host policy |
| `packages/bobcat-element` (the script half) | The `__*` Element-PAPI members and their arities; Lynx tag vocabulary; handle identity (one plain object per element, carrying its DOM `NodeId` under a realm-local symbol — web-core's `uniqueIdSymbol` shape); Snapshot property/query policy; realm-local event registration; direct named imports from `bobcat-internal:host`; the element ownership graph (a strong per-handle child set, so a connected element's handle is reachable from the permanent page handle; a list's placeholders have no handle until script is handed one, and are freed explicitly) and the `FinalizationRegistry` drop path (cleanup calls the imported `dropElement` at host job checkpoints, which frees that node alone, with a list's placeholders that have no handle) | Native-ID validation, style/layout/paint behavior, direct DOM access, event-path construction, or any state the native side must gate presentation on |
| `bobcat-source` | Bundle and XML decoding; `StyleInfo` lowering into `PreparsedStyleSheet`, including fragment order and css-id guard synthesis (`lower_style`) | Matching, cascade, runtime state, or reading `enableRemoveCSSScope` |
| Still unowned | Lynx event dispatch/payload; `rpx` view units; the remaining Element PAPI members | — |

## Style lifecycle

1. The realm's boot module constructs a `Document`, whose host member builds
   the page: private `bobcat_core::tree::new_document` constructs a Stylo `Device` and creates
   `terminus::link::Document<()>` through `Document::new`, out of the ingredients the
   view's task staged before the realm opened. Device construction is deliberately outside the
   generic DOM because viewport, pointer, color, font-metric, and `rpx` policy
   belong to the runtime environment.
2. The document creates its private stylist, stylesheet set, `about:blank`
   base URL, and lock. Callers add complete CSS text through
   `Document::add_stylesheet`, or — for CSS a host already parsed — build rules
   with `Document::build_style_rule`/`build_keyframes_rule`/`build_font_face_rule`
   and mount them with `Document::append_rules`. Locks and base URLs still never
   cross the API: a `terminus::link::CssRule` is opaque and carries the lock that minted
   it, and `append_rules` rejects a rule built by a different document.
3. DOM mutation methods record snapshots/restyle hints internally.
   Selector-visible data lives in the real node fields and attribute map.
4. `Document::layout` first drives Stylo traversal from the document element:
   snapshot invalidation, style sharing, bloom filtering, and parallel
   traversal all run in place. Standalone flush/damage inspection is private
   to crate unit tests; external tests and benchmarks use the production
   commit path.
5. The internal harvest reads each visited element's `StyleDamage`, consumes
   relayout-class damage into containment-bounded layout-cache invalidation,
   and then clears Stylo's damage/restyle state. This clearing prevents old
   damage from triggering later no-op traversals.
6. `Document::layout` then invokes the concrete
   `seldon` host. Computed values are lent directly from each node's
   Stylo `ElementData`, without an adapter-side style copy.
7. Bobcat's private `Engine` asks the document-owned Painter (through
   the shared document) whether its retained scene is
   current. A dirty document runs `Document::render`, builds the private
   paint order, and retains the resulting display list. Embedders never drive
   this lifecycle — they relay OS facts to the engine, which schedules it.

## Runtime integration status

Private `bobcat_core::tree` composes the native operations over
`Document<()>`, and the embedded `packages/bobcat-element` runtime exposes
the Lynx Element PAPI over them as the preloaded `bobcat:element` ESM.
`LynxGroup::create_lynx_view` transfers that view's `ViewSources` to the
group's `bobcat-main` and returns at once. The task serving that view there
validates its fonts, fetches its sheets and then its entry, and opens the
view's realm on the group's QuickJS runtime without waiting for any of them.
The boot module's first statement constructs the realm's `Document`, which is
what creates the page on the group's style pool. Boot then awaits the import of
the entry by its URL before calling a present `globalThis.renderPage` or the
`__RenderPage` fallback on `lynx.getEngine()`, then flushes this composition;
that first flush waits for every listed stylesheet and mounts them in listed
order before the document is styled, so several sheets cascade in listed order
and the first frame carries them.
What that covers, and what it does not:

**Landed**

- Lynx page defaults (`display: linear`, border-box, clipped overflow,
  `position: relative`, a zero-width solid border, zero `min-width` /
  `min-height`) are installed as a UA stylesheet, under the `defaultDisplayLinear` and
  `defaultOverflowVisible` page-config switches; `page` supplies the inherited
  `font-family: sans-serif` default at UA origin; `enableCSSInheritance` adds
  web-core's rule for it to the same sheet, so a `text` inside a `view` takes
  the view's `color` and `text-decoration` (`docs/tracking/deviations.md`,
  "CSS inheritance");
- view metrics and touch-first device construction (`Viewport::device`);
- Lynx element identity as the DOM `NodeId`, with no separate id space; the
  native host boundary validates live IDs and mutation preconditions so
  script misuse surfaces as a JavaScript exception before entering `terminus`;
- plain JavaScript handle objects minted by the Element PAPI runtime, with
  `FinalizationRegistry` collection as the one way a handle lets go of its
  node (`Document::drop_element`, which frees that node and, outside a
  shadow tree, unlinks its element children into detached roots; inside one
  it frees them with it); which handles stay alive is the
  script layer's own graph — each holds a strong set of its children's
  handles, rooted at the permanent page handle — so an element cannot be
  freed while it is connected. A list's placeholders, which the runtime makes
  and the card never names, have no handle until script is handed one; the
  runtime frees each one it never handed out itself (`releaseElement`, or with
  its list in `dropElement`);
- every ReactLynx Snapshot constructor (`__CreateFrame` included), all six tree
  mutation calls (`__AppendElement`, `__InsertElementBefore`, `__RemoveElement`,
  `__ReplaceElement`, `__ReplaceElements`, `__SwapElement`),
  `__FlushElementTree`, and web-core's ESM boot sequence. `__CreateList`
  creates the element and retains its JavaScript callbacks, alongside
  `__UpdateListCallbacks`, but nothing executes them yet;
- the property surface a Snapshot writes through — `__SetClasses`, `__SetID`,
  `__SetAttribute`, `__SetInlineStyles`, `__AddEvent` — and the queries that
  read it back (`__GetID`, `__GetTag`, `__GetElementUniqueID`, `__GetEvent`,
  `__GetEvents`, `__GetAttributeByName`, `__GetAttributeNames`, and
  `__GetChildren`, which answers in element children; generated `raw-text`
  content has no DOM child or handle).
  Classes, ids, attributes, and inline styles reach stylo
  through the ordinary `Document` setters, so they cascade and lay out on the
  next flush. A string-valued inline style uses the whole-attribute setter;
  a record crosses in one call as a length-prefixed payload and the host
  builds one declaration block from empty through
  `set_inline_style_declarations` — replacement is what a record means, so
  there is no old block to preserve. Each declaration still parses under the
  name/value subset of CSSOM `setProperty` (no priority argument), with no
  numeric style-id ABI, so an unknown name or invalid value drops that
  declaration and nothing else;
- Core-owned Element-PAPI boot: the private `MainThreadRuntime` creates the
  crate's own `QuickJS` realm on the Lynx main thread, installs the native
  host-module callbacks in it, and boots the preloaded ESM graph. No part of
  it is an embedder-visible protocol;

- `.web.bundle` `StyleInfo` ingestion: a host lowers decoded CSS into
  `bobcat_core::style::PreparsedStyleSheet` and names its URL among
  `ViewSources::style_sheets`; boot's first flush mounts each as author-origin
  rules built directly, in listed order, before the document is styled — no
  stylesheet text, no re-tokenizing. The
  CSS parser still owns one selector-list parse per rule and one value parse
  per declaration, because the wire format keeps attribute selectors and
  functional pseudo-classes as text and stylo builds specified values only
  through its value parsers;
- per-component CSS scoping by css id (2026-10-12), matching web-core's
  semantics: `bobcat-source`'s `lower_style` emits each selector of a scoped
  fragment's rule once with a single `:where([l-css-id="1"],[l-css-id="2"],...)`
  guard listing all importing fragments at the end of its subject compound, and
  `__SetCSSId` writes `l-css-id`.
  `terminus` is untouched: stylo's attribute matching and attribute invalidation
  do the scoping. No layer reads `enableRemoveCSSScope`; the entry-name
  guard and parent-component css-id inheritance are deliberately absent
  ([style-assumptions.md](style-assumptions.md) §D.16);

**Still open**

- viewport-relative `rpx`/`ppx` units have no owner;
- the undeliverable half of `__AddEvent`. Registration, the path walk, both
  `catch` forms and worklet handlers all work; a handler given as a
  background-thread *name* is filed and never called, because there is no
  background realm to publish it to, and `global-bindEvent` is filed and never
  indexed, because the host walks the event path and has no global pass. A
  callable is ignored outright, as web-core ignores it, even though native
  Lynx would file it as a Lepus handler. There is no gesture arena either;
- list cell *recycling*. The data protocol itself is implemented:
  `__CreateList`/`__UpdateListCallbacks` file the callbacks and
  `__SetAttribute(…, "update-list-info", …)` services a batch in a microtask
  over `childElementIds`/`insertBefore`/`removeElement`, web-core's algorithm.
  What is absent is the pool and window above it, and the
  `componentAtIndexes` batch callback, filed and never called;
- the remaining PAPI members (`__AddClass`, `__AddInlineStyle`, the dataset,
  component-info, config, template-part, animation, and selector-query
  members) have no adapter;

These remain runtime-layer responsibilities, divided between
`packages/bobcat-element` policy and `bobcat-core` composition rather than
absorbed into `terminus` or `seldon`.

## Invariants

- Every `Document` owns one complete, private style context.
- Snapshot-before-mutate remains internal to document setters.
- Selector matching reads only real DOM state, never opaque payload fields.
- A successful flush harvests and clears all traversal state it consumed.
- Relayout damage is converted to layout invalidation during the internal
  harvest, before the style commit proceeds.
- Standard CSS behavior belongs in `terminus`; Lynx-only runtime policy belongs
  above it or in the maintained Stylo fork when it is grammar/value behavior.
- Element handles wrap raw `NodeId`s in JavaScript; the private host boundary
  validates live IDs and tree-mutation preconditions before entering `terminus`,
  and reports stale or fabricated IDs as JavaScript errors.
- `PaintOrder` and Painter stay inside `terminus`; the element layer has no
  default scene/image/render delegation and builds input frames internally.
- `terminus::render` names no DOM vocabulary: no `Document`, `NodeId`, computed
  styles, layout, or paint order.

## Validation

- Core tests: `cargo test -p terminus`
- Element-layer tests: `cargo test -p bobcat-core` and
  `pnpm --filter bobcat-element test`
- Core benchmarks: `cargo bench -p terminus --bench css` and
  `cargo bench -p terminus --bench paint`
- Workspace checks: `cargo fmt --check`, `cargo clippy --all-targets`, and
  `cargo test --workspace`


### Generated paragraph content

Stylo parses and cascades `content` on the element's primary computed style.
`layout::text_block` reads supported string/attribute lists from that existing
snapshot and replaces the scope's rendered children with text runs. The same
node ID supplies shaping and painting style; no generated DOM node, eager
pseudo snapshot or separate pseudo paint origin is needed.

A generated-attribute write reaches the enclosing paragraph before normal
layout invalidation, because transparent scopes have no reusable box cache.
Primary-style damage follows the same route; paint-only changes update the
style snapshot without reshaping. Empty replacement content still suppresses
children, including atomic and out-of-flow boxes, while normal/unsupported
content falls back to them.

UA rules opt `text[text]` and `raw-text` into attribute content. `raw-text` saves
its former DOM text node and layout-state slot; ordinary nodes keep their
original single primary-style pointer. See
[style-assumptions.md §A.4](style-assumptions.md) for the supported subset.
