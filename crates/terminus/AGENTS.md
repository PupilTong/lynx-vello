# crates/terminus

Part of the agent guide; the root [AGENTS.md](../../AGENTS.md) holds the
mission, the standards and dependency policies, the workspace map, the
toolchain and testing. Read this file before reading or changing code under
`crates/terminus`. Paths in backticks are relative to the repository root.

Generic W3C-DOM-subset document tree and standards-oriented CSS computation
core, on stylo's cascade. `docs/terminus-link-api.md` is the authoritative
normal-build versus test-feature API boundary. It must not contain Lynx
runtime-element vocabulary or Lynx device/unit policy: Lynx computed defaults
(border-box, `overflow: clip`, `display: linear` on every element, …) stay
embedder cascade policy in the UA sheet.

Its one public module is `terminus::link` (`src/link.rs`). Every other module
is private and the crate root re-exports nothing, so every crate built on it —
the bobcat crates, `prime-radiant`, `seldon`'s benchmarks, and `terminus`'s own
integration tests, benchmarks and examples — names an item as
`terminus::link::…` (`terminus::link::Document`,
`terminus::link::painter::Painter`, `terminus::link::html::dialog::show_modal`).
The link re-exports each item by name, in submodules that keep the crate's
module names (`accessibility`, `devtools`, `editing`, `event`, `input`, `layout`,
`observe`, `render`, `scroll`, `html`, `painter`) with everything else at its top, and
`#![deny(unreachable_pub)]` keeps it curated: a `pub` item the link does not
reach fails the build, so it is on the link (a consumer names it, or a link
item hands it out) or it is `pub(crate)`. A new consumer need is a new name on the link and in its row of
`docs/terminus-link-api.md`.

Subsystems:

- `tree/` — the `TreeArenas<T>` in their own allocation (`ArenaBox`, which
  holds them through a `NonNull` that each `Node` carries a copy of and every
  `&`/`&mut TreeArenas` is derived from, so that copy stays usable under the
  aliasing model), `Node`, `Document`, shadow roots, the
  flat tree, custom-element definitions and reactions, the document's
  top layer with its `::backdrop` nodes (`tree/top_layer.rs`), and the
  anonymous block boxes around loose text (`tree/anonymous.rs`): each
  contiguous sequence of text among the children of a `flex`, `grid`,
  `grid-lanes`, `linear` or `relative` element — text nodes, and
  `display: contents` elements whose `content` replaces their children —
  becomes one item, a detached node with the internal block container
  display; a white-space-only sequence becomes none (css-flexbox-1 §4,
  css-grid-1 §6). `LayoutTree::children` answers the boxes in place of the
  text, they are re-derived after each style flush from what mutations
  recorded, and a hit on one targets its container.
- `tree/xml/` — XML content, the analogue of a browser's XML parser behind
  `DOMParser`, crate-private. `XmlMarkup::parse(bytes, unqualified)`
  (`tree/xml/markup.rs`) reads
  bytes into an owned `Send + Sync` value (`with_xml`: UTF-8, `roxmltree`;
  nothing bounds element nesting before `roxmltree`, which from 0.21.2 parses
  it without recursing once per level, and nothing bounds the memory the
  parse takes, since `roxmltree` copies the namespace bindings in scope into
  each element that declares one and expands an internal entity at every
  reference: `docs/svg-dom-design.md`, "Element nesting is bounded after the
  XML parse"). The walk keeps no
  element deeper than `MAX_NESTING`. It keeps the elements of the namespaces the tree
  has elements for that XML builds (`XmlNamespace`: SVG only), an element in
  no namespace read in `unqualified` or dropped when that is `None`, any
  other namespace dropped with its subtree, a dropped root
  `XmlError::ForeignRoot`; attributes in no namespace under their local
  name, `xml:*` and `xlink:*` under those names, other namespaced ones
  dropped; every text node, white space included. Comments and processing
  instructions make no node. `Document::append_xml(parent, &markup,
  payload, built)` creates each element by its recorded namespace, sets
  attributes through `set_attribute`, and calls `built(index, node, depth)`
  per element. It holds no SVG vocabulary; `style` and `use` are applied by
  `svg/build.rs`, which is why the entry is not on `terminus::link`.
- `html/` — HTML elements `terminus` implements over its own tree, never
  defined by `Document::new` (a test that builds a `<dialog>` by hand gets a
  plain element) but by `Document::define_html_elements`, which an embedder
  calls before any element carries their tags: `html::dialog` is HTML's
  `<dialog>` — `UA_RULES` and `DIALOG_TAG`, a component with no per-element
  state whose `open` attribute callback is the one path that flips `:open`
  and, on removal or `"false"`, leaves the top layer, "modal" being
  `Document::blocks_document`, and `show`/`show_modal`/`close`/`request_close`
  (also the component's `CustomElement::invoke`, an `InvalidStateError`
  answering `MethodError::InvalidState`); `html::popover::UA_RULES` is HTML's
  popover rules over `tree/popover.rs`. Every rule is HTML's selector inside
  `:where()`, `display` is the embedder's to write, and the module doc gives
  the source order that keeps HTML's precedence. A dialog's `close` and
  `cancel` go, at the moment they are queued, to the document's
  `event::QueuedEventSink` (`Document::set_queued_event_sink`, registered
  once by the embedder; with none they are dropped). `html::canvas` is HTML's
  `<canvas>` as an `OffscreenCanvas` placeholder, with no UA rule: each
  element owns one `PictureId` and a context mode (`none` or `placeholder`;
  no `getContext`) in `Document::canvases`, shared with its component; in
  `none` its natural size is `width`/`height` (HTML's non-negative integer
  rules, 300 × 150 by default); `transfer_control_to_offscreen` (an
  `InvalidState` unless `none`) answers the size and a `Send`
  `CanvasFrames`, through which a canvas surface commits
  (`OffscreenCanvas::commit`, through `render::canvas::Surface::commit`): its
  texture is copied into the
  picture's own texture, which the element's link leases until it is freed,
  before the generation is published; the commit answers whether a host
  wake and an `update_placeholders` call on the document's thread are owed;
  a placeholder ignores its attributes and takes its natural size from the
  committed bitmaps there. `html/canvas/context2d/` is HTML's 2D rendering
  context, the `OffscreenCanvas`'s side (bucket 1: the standard, no Lynx
  quirk), with no `Document` and no JavaScript, so a Worker's canvas has one:
  `OffscreenCanvas` (`html/canvas/offscreen.rs`) is one bitmap with its
  size, commit and `transferToImageBitmap`, and `Context2d`
  (`context2d/context.rs`), which `OffscreenCanvas::context_2d` borrows from
  it, is its `OffscreenCanvasRenderingContext2D`, one call
  per context method or attribute taking numbers, `&str`, keyword enums
  (`CompositeOp`, `LineCap`, … each with `from_name`/`name` for the IDL
  strings) or `Path` (`Path2D`), `Gradient`, `Pattern` (shared by
  reference, so a stop or transform set later shows in later draws), `Image`,
  `Style`, `seldon`'s `ResolvedFont` and `peniko::Color`; the attributes
  that take a CSS string also have a string form (`set_fill_style_css`,
  `set_stroke_style_css`, `set_shadow_color_css`, `set_font_css`,
  `Gradient::add_color_stop_css`), HTML's setter steps: `context2d/css.rs`
  parses the string with stylo over `about:blank` with no device and no
  element (`style::engine::author_parser_context`, `paint::convert::color`,
  stylo's font-weight and font-width computations, `seldon`'s
  `ResolvedFamily: From<&SingleFontFamily>`), a string that does not parse
  leaves the attribute as it was and answers `None`, and one that does
  answers the serialization the getter gives; text calls take the caller's
  `&mut TextContext` and shape through `seldon::text::shape_line`, the
  shaper SVG `<text>` uses; `CanvasError` names the exception. `OffscreenCanvas`
  is `Send` and there is no global state. Draws are recorded into the
  canvas's own `DisplayList` on the calling thread and replayed onto its
  `render::canvas::Surface` at a read, at `flush`, after a draw that samples
  a canvas texture, or past 2 MiB of recording (`MAX_RECORDED_BYTES`);
  `OffscreenCanvas::commit(&CanvasFrames)` is HTML's update of the placeholder.
  The canvas-only display-list items (`push_backdrop_clip`,
  `push_drop_shadow`, `stroke_paint`, `DrawGlyphs::paint`,
  `recorded_bytes`) and `render::canvas`'s `Surface`
  are `pub(crate)`: the 2D context is their one caller. The glyph outline
  cache a canvas replay uses is the encoding thread's, shared by its
  canvases and never by the page painter, and kept while a `ReplayUser` is
  alive on that thread. The tests are
  `tests/canvas_draw.rs` and `tests/canvas_text.rs` (Ahem from
  `crates/seldon/tests/fixtures`), which need a GPU adapter.
  `docs/terminus-architecture.md` "Canvas 2D context" has the replay rules
  and the decisions the standard leaves open.
- `svg/` — SVG elements as DOM nodes cascaded by stylo. An element is in
  the HTML or the SVG namespace (`NodeFlags` bit 13, set at creation;
  `Node::in_svg_namespace`). `create_element("svg")` makes the SVG `svg`
  element, every other tag is HTML; `create_svg_element` (`createElementNS`
  for SVG) makes an SVG element of any local name, case kept;
  `Node::is_svg_element` reads the namespace. An SVG element is not an HTML element to stylo (case-sensitive
  local and attribute names, the SVG namespace for `@namespace`
  selectors), never takes a custom element definition, and `define`
  refuses `svg`. `svg/presentation.rs` reflects presentation attributes
  into the presentational-hint block on `set_attribute`/`remove_attribute`
  (unitless lengths allowed; `transform` folded to one `matrix()`; `d` on
  `path` kept up to its first error; an invalid value is no hint).
  `svg/root.rs` makes every SVG `svg` element replaced content whose
  natural size follows `width`, `height` and `viewBox` by CSS Images 3
  default sizing (`svg/attributes.rs`, `vector_sizes`). `svg/ua.rs` holds
  the shared SVG UA sheet (`transform-origin: 0 0`), mounted by
  `Document::add_svg_user_agent_stylesheet` and never by `Document::new`,
  and the isolated image document's sheet (`:root { font-family:
  sans-serif }`). XML is the tree's (`tree/xml/`, above), not this
  module's. `svg/build.rs`: `Document::append_svg_markup` builds an
  `XmlMarkup` under a parent (not inside a shadow tree) through
  `Document::append_xml`, collecting ids, `use` elements and `style`
  sheets in the same walk, and adds each CSS `style` element's text as a
  document author sheet. `svg/attributes.rs`, `href`: an element's `href`,
  else its `xlink:href` (SVG 2 precedence); the gradient `href` chain and
  `use` read it. `svg/use_element.rs`: each `use` with a `#id` `href`
  gets a closed shadow root holding a deep clone of its target; cycles instantiate nothing; stylo's `use`-scope rule
  needs `TShadowRoot::style_data` to answer `None` for a `use` host's root,
  from a flag `attach_shadow` sets in the root's `ShadowRootData`. Neither
  `style` nor `use` follows later mutations. Markup, builder and `use`
  instances are crate-private; no crate feature exists for SVG.
  `svg/record.rs`: `record(document, root, RootGroup)` turns a cascaded
  subtree into a `Recording` (`svg/recording.rs`), every value from computed style
  (`transform-box` honoured; references through one id map over the root's
  light subtree; gradients per reference, `svg/gradient.rs`; group effects
  `svg/layers.rs`; attribute-only values `svg/attributes.rs`; `xml:space`
  `svg/text.rs`). `svg/image.rs`: SVG images (see "Vector images" below).
  `svg/present.rs`: an outermost `svg` element draws its recorded subtree
  as paint items of the ordinary visual order, painted into the frame's
  display list by the ordinary walk; it makes no vector draw and no
  texture. The document's side table (`svg_roots`, empty and unallocated
  without a root, emptied in `free_node`) holds one `Recording` per root,
  its text shaped, recorded at the start of `build_frame` when dirty.
  `visual/svg.rs` plans it after the root's box item (one
  `PaintItemKind::Svg` item per path or text item, one `LayerKind::Svg`
  group layer per layer push, clipped to the content box and the
  `object-fit` destination); `paint/svg.rs` draws an item
  (`paint::svg::draw`) and describes a recorded layer (`paint::svg::layer`),
  which the monolithic walk pushes with `Layer::push` and the compose walk
  emits as a `ComposeOp::Push` (`paint::walker`, `push_svg_layer`; a
  recorded path rides it as `CapturedShape::Path`). The recorded items are not hit-testable, so a
  point inside the root hits the root. Dirty marks: SVG attribute and `id` writes,
  child insertion or removal and text changes under an SVG element, and an
  SVG element's style damage in both harvests (one namespace-bit test per
  harvested element), and the first style of an outermost `svg` in the
  style harvest (one shown again after a `display: none` ancestor, which
  reports no damage); an SVG element below its root invalidates no layout,
  since it has no box. CSS animations and transitions on SVG elements run
  through the document's driver: each tick that re-cascades one marks its
  root dirty. A `transform` or `opacity` animation below the root runs in
  the painter: the recorder marks the element (`Recording::animated`, with
  a compositing layer at any opacity while `opacity` animates), the plan
  gives it an animation slot through `allocate_animation_slot`, the box
  path's function, and its subtree's items an animation space; a
  main-thread tick that restyles such an element all the same records its
  root again, and the next plan builds a new track.
  Tests: `tests/svg_dom.rs`, `src/svg/tests.rs`,
  `src/svg/present.rs`, `src/svg/record_tests.rs` (the image corpus),
  `src/svg/inline_tests.rs` (the plan, the paint against the image's
  list for the same corpus, placement, hits), `src/svg/animation_tests.rs`
  (curves of elements below a root against the main thread's drawing),
  `tests/svg_images.rs`. `docs/svg-dom-design.md` is the design.
- `style/` — the per-document `StyleEngine` (`Stylist`, cascade pipeline,
  device, stylesheet set, the document's own `SharedRwLock` for its author
  sheets and inline styles, and the one process-wide lock every user-agent
  sheet is parsed under, which is what lets `UserAgentStylesheet` be parsed
  once and mounted by every document), flush, invalidation, `StyleDamage`.
- `layout/` — the concrete `seldon` host: `Document::layout`, the `LayoutTree`
  impl, per-node `LayoutSlot`s in `DocumentLayoutState`, and the two
  per-element facts a `StyleView` answers with that no computed value carries:
  `content-visibility: auto` relevance (`relevance.rs`) and the css-sizing-4
  last remembered size (`committed_box.rs`). A custom element definition may
  give a `UsedDisplay` (`CustomElement::used_display`, kept per definition in
  `TreeArenas`, `Node::used_display`): `none`, `contents` and the displays it
  keeps stay as computed, any other display lays out as its `otherwise`, as
  HTML's button layout lets an element choose its box's layout. Which tags
  carry one is the embedder's (bobcat-core: `scroll-view`, `list`); terminus
  names no tag. Two kinds of box lay their content
  out as one paragraph: a Lynx text element (`Node::is_lynx_text`, from its
  custom element definition, under any `display` but `none` and `contents`;
  the fork's `display: -lynx-text` value that did this until 2026-10-17 is
  removed) (`text_block.rs`, the flattened Lynx paragraph) and the
  `(block, flow)` block container
  (`DisplayMode::BlockFlow`, `inline_flow.rs`, a CSS inline formatting
  context; no author style produces it — `block` and `inline` parse only in
  engine sheets — and its producers are the anonymous block box around loose
  text and engine-built HTML content). Its content is text runs, non-atomic
  inline boxes (`inline_flow::is_inline_box`: a `display: inline` element
  whose box parent is a block container) with the full inline box model under
  `box-decoration-break: slice`, and atomic inline boxes — a replaced element
  and every block-level box, block-in-inline splitting being a recorded
  deviation. An inline box generates no layout box: the paragraph's fragments
  are its geometry, the painter draws its background and border from them
  (`paint::walker`, `paint_inline_boxes`), the paint-order build gives each a
  hit-only `PaintItemKind::InlineFragment` record so a hit on it targets the
  box, and `Document::bounding_client_rect` unions them. `paragraph.rs` holds
  what both kinds share: the `TextStore` a node's layout state keeps (evicted
  immediately on `display: none`, `content-visibility: hidden`, and skipped
  `content-visibility: auto`, except for an active focused editing host not in
  `display: none`, with `committed_paragraph`/`painted_paragraph`/
  `paragraph_of` returning `None` while hidden or skipping), either
  kind, the probe/restore routing, the measure closure, the
  `PaintedParagraph` the painter reads, and `paragraph_of` /
  `inline_source_range`, which the geometry APIs (`text_range_boxes`,
  `text_index_at_point`) answer from for either kind; `paragraph_kind` and
  `paragraph_line_count` say which kind a node established and how many
  lines its last commit laid out; `text_block::refresh` and `inline_flow::refresh`
  return the stored atoms without walking the paragraph when the store's
  `dirty` flag is clear, `TextContext::generation` matches, and (for
  `InlineFlowStore`) either no inline box has percentage edges
  (`basis_sensitive_insets`) or the basis equals the one they were resolved
  against; `mark_paragraph_dirty` sets the flag from `invalidate_layout`,
  from both restyle harvests on any new computed style (`refresh.changed`),
  and `place_anonymous_boxes` on an anonymous box it restyles, moves or
  regroups. Debug builds walk the paragraph anyway and assert it matches the
  store. Both `refresh` functions are `#[inline(never)]`: inlined, their larger
  frame entered the recursive dispatch frame and overflowed the stack in
  `seldon`'s `nested_column_flex` bench. The `<text>` `layout` event's `terminus` half
  (`docs/layout-observer-design.md` §3.3): `Document::set_text_layout_reporting`
  puts a Lynx text element in `DocumentLayoutState::text_layout_reporters`
  (a node-keyed set, empty and unallocated on a page without one; a
  non-Lynx-text node panics); the committing branch of
  `compute_text_block_layout`, reached only on a seldon cache miss, pushes a
  reporting element onto `text_layout_reports`;
  `Document::take_text_layout_reports` hands that list over deduplicated in
  first-occurrence order (one `layout()` can commit a paragraph in several
  passes), an empty `Vec` without allocating when there is none; a freed node
  leaves both. `Document::text_lines` answers the last commit's lines as
  `TextLineReport { start, end, ellipsis_count }` (source UTF-16 units, from
  `TextBlock::lines`). The host side (listener gate, component event, detail)
  is not built yet.
- `visual/` — stacking contexts, CSS2 Appendix E paint order, transforms,
  `RenderLayer` group effects, CSS `clip-path` hit-test containment
  (`ClipPathNode` chains indexed alongside overflow `clip` via 4-byte
  `OptIndex` on `PaintItem`; the item's scroll slot and space, an `AutoBox`'s
  clip, space and layer, and the build's flow contexts and records carry the
  same 4-byte index, because a frame holds one item and one `AutoBox` per box
  and is kept for two commits), reverse-paint-order hit testing over spatial AABB
  chunks (`OnceLock<Vec<HitChunk>>`, built lazily on first query) with cached
  space/transform inverses, and
  `content-visibility: auto` relevance determination (`relevance.rs`), which
  runs inside `render` between the paint-order build and the walk, and the
  box tree record (`box_tree.rs`, `Document::set_box_tree_recorded`): the
  flat tree of rendered boxes the build walked, published in the frame with a
  rectangle per box at a consumer's offsets (`docs/terminus-architecture.md`,
  "Visual order, paint and the committed frame").
- `paint/` — the document-owned private `FramePainter`, walker, fragment painters
  and the display list they record into (`paint/display_list.rs`: fills,
  strokes, clips, layers and glyph runs with their bounds), whose fragments a
  `commit` publishes in its `CommittedFrame`.
- `scroll/` — CSSOM-View geometry, per-node offsets, `scroll_to`/`scroll_by`/
  `scroll_chain`, and the one chain walk (`drive_chain`) both the document
  and the presenting painter (`painter/`) run: `overscroll-behavior` fences the reach,
  the engine's own `scroll-capture-x` / `scroll-capture-y` (shorthand
  `scroll-capture`) hands a gesture to the container above first (per axis,
  for the named delta sign). `scroll/snap.rs` is css-scroll-snap-1 — positions from
  `scroll-snap-type`/`-align`/`-stop`, `scroll-padding` and `scroll-margin`,
  published per scroll slot, settled on at a drag's end, stepped to by a
  wheel tick, and re-snapped at rest on every commit; no snap events. Each
  position names its snap area, so a container that stood on an area's
  position follows that area through a layout change (§4.1.3) instead of
  taking the position nearest its old offset: the document moves its own
  offset inside the render (`Document::resnap`, the committed frame's
  positions against the newly built ones), and the presenting painter the
  offset it holds when it adopts the commit, unless a drag, fling, bounce
  back or glide has the container.
  `scroll/request.rs` is CSSOM-View's `scrollTo({behavior})`: a script-facing
  scroll is a request the committed frame carries to the painter, which
  animates a smooth one and names the request in the offsets it posts back.
  `Document::scroll_to_yielding` is the one request the painter may decline,
  while a pointer holds the container, for a turn a timer asked for rather
  than a script (an `x-swiper`'s autoplay); the document moves no offset for
  it. Lynx's `autoScroll` rides the same file as `Document::auto_scroll`: a
  change of a container's constant-rate motion, kept in a list that is empty
  unless a script asked for one and carried beside the frame's scroll slots
  rather than in them, so it costs a container that never auto-scrolls
  nothing and arrives together with a scroll request of the same turn.
  `scroll/into_view.rs` is CSSOM-View's `scrollIntoView(options)`
  (`Document::scroll_into_view`, the editor's draft with its `container`
  option): each scroll container on the element's containing-block chain,
  innermost first, gets such a request to the position `block`/`inline`
  choose against its snapport and the element's `scroll-margin`.
  `scroll/initial_target.rs` is css-scroll-snap-2's `scroll-initial-target`:
  the build records the `nearest` elements, the render scrolls each
  container to its first one — `scrollIntoView`'s position with
  `block: start`, `inline: nearest` — as an instant scroll request and
  rebuilds the frame in the same commit.
- `editing/` — HTML `contenteditable` plain-text editing
  (`docs/editable-text-design.md`): editing hosts, the one focused element
  and its queued focus events, a parley `Selection` and an IME composition
  over the committed paragraph that lays the host's text out — a Lynx text
  element's own, a block container's own, or the anonymous block box around
  a flex host's loose text; a host's own paragraph keeps one empty line of
  its strut when empty, so the host is one line tall — with every offset
  converted through that paragraph's source map
  (`seldon::text::paragraph::OffsetMap`), the
  Chromium-shaped command set with
  its `beforeinput`/`input`/`composition*` events reported as data
  (`prepare_editing`/`commit_editing`), `TextInputState`, and the read-only
  selection of an element whose used `user-select` is not `none`
  (`is_user_selectable`, `selectable_root_of`, `begin_selection`). The caret, selection highlight
  and composition underline are painted by `paint/text.rs`. `bobcat-core`'s
  `main/runtime/editing.rs` dispatches the events and runs the default
  actions (E2); the events cross as `EventDetail::{Input, Composition,
  Focus}`. The element layer over it (E5, `tree::text_field`) writes a value
  with `set_host_value` (no event, the composition ended, the selection
  placed) and the host's `type` attribute picks `TextInputState::input_type`;
  `has_focus_events` says a method's focus change is waiting. The document's
  selection is the focused host's (`selection()`, anchor and focus in UTF-16
  units, `None` with nothing focused), and every change of it — focus, blur,
  the fixup rule, an applied command that moved it, a value write — sets the
  Selection API's "has scheduled selectionchange event" flag
  (`has_pending_selectionchange`/`take_selectionchange`).
- `accessibility/` — the accessibility tree as `accesskit::TreeUpdate`
  values (`link::accessibility`, `link::accesskit`). `AccessibilityTree`
  derives it without the document, from a `Mirror`, a committed frame's box
  tree and scroll slots and the consumer's scroll offsets, sending only
  boxes inside the scroll windows; it holds only `Send` data and runs on the
  consumer's thread. The WAI-ARIA attributes (`role`, `aria-label`,
  `aria-hidden`, `aria-disabled`, `aria-selected`, `aria-valuetext`,
  `aria-roledescription`) are read by this crate from the mirror node
  (`accessibility/aria.rs`). A host's vocabulary arrives as DOM data, with
  no callback into the host: its default roles are `role` attributes its
  element definitions write, and its activation event names are a list
  given to `AccessibilityTree::new` and `interest`, matched against the
  mirror node's listeners. A box whose scroll slot is user-scrollable is a
  `ScrollView`. The document keeps no accessibility state; its one accessibility
  member is `accessibility_element`, the element an action on a node id runs
  at. The per-node rules are `accessibility/rules.rs`; the rules are in
  `docs/terminus-architecture.md`, "Accessibility tree".
- `devtools/` — behind the `devtools` feature, the Chrome DevTools Protocol
  domains `DOM`, `CSS` and `Overlay` as typed Rust (`link::devtools`; user
  ruling 2026-12-10). The methods carry the protocol's names, and parameters,
  results and events are Rust values; the crate takes no `serde` dependency
  for them, and the protocol text (JSON parameters and shapes, error codes)
  is the embedder's (`crates/bobcat-core/docs/devtools.md`). A host's
  vocabulary, such as a tag rename, is not part of the interface. The `DOM`
  comparison is bounded by `devtools/touched.rs`, a list of touched node ids
  that `TreeArenas` holds while a frontend has a document: a new place that
  changes a node's children, attributes, text or shadow root notes the node
  there, beside its observation record, or the change is never reported.
  Devtools reads the `Document` on its thread and does not use `observe/`'s
  `Mirror` (user ruling 2026-12-10).
  `docs/terminus-architecture.md`, "Devtools domains".
- `observe/` — DOM operations for a consumer on another thread
  (`link::observe`, `docs/observer-design.md`): while `Document::observe`
  holds an `Interest`, the arena funnels (`file_node`, `remove_node`,
  `insert_child`, `remove_child`), `attach_shadow`,
  `Document::store_attribute` and `unset_attribute` (the one caller each of
  `Node::set_attr_local_name` and `remove_attr_local_name`),
  `set_element_text_content`, the listener
  table's zero crossings per node and `update_element_state` record into
  `TreeArenas`' `Option<Box<Observation>>`. A node's child list is a
  `ChildList` whose vector only `tree/arena.rs` can change: `insert_child`
  and `remove_child` record, and `set_generated_box_children` (generated
  boxes only, asserted) records nothing. `take_operations` returns
  `Option<Operations>`: the first batch after `observe` is the snapshot of
  every live DOM node, later ones what was recorded since, `None` when there
  is nothing. Each batch carries its observation's process-unique number and
  its sequence (0 for the snapshot); `Mirror::apply` returns
  `MirrorError::NotContinuous` for an increment that is not the next one of
  the observation it holds and `MirrorError::Impossible` for an insertion past
  a child list's end, after which it refuses increments until a snapshot.
  Anonymous boxes and backdrops record nothing. Detail in
  `docs/terminus-architecture.md`, "DOM observation".
- `input/` and `event/` — the `InputEvent` host seam, `Document::event_steps`,
  which computes a path for a dispatch, `Document::advance_segment`
  (`HostSegment`, `HostStep`), which drives a W3C phase-interleaved walk over
  both defined `CustomElement`s (`handle_event`) and registered host listener
  keys (2026-12-12 ruling superseding the 2026-10-19 realm-at-top walk:
  contiguous single-key runs with no intervening hearing component coalesce
  into one segment, `stop_propagation` and `stop_immediate_propagation` cross
  JS↔Rust and cross-realm boundaries with W3C same-node stop semantics, and
  `EventWalk::rewind_after` re-plans after mid-dispatch listener additions),
  `Document::dispatch_element_event_over` and `Document::dispatch_element_event`.
  All component and script listeners are passive by default (2026-12-12
  ruling). The walk carries propagation only. A step shared by multiple keys
  starts a fresh segment and snapshots the pending keys before calling out.
  `NodeFlags` bit 15 (`HAS_LISTENERS`, zero `Node` stride growth) prunes
  `Listeners::by_target` probes in O(1). `event::EventDetail` is the one
  description of an event's payload; `CustomElement::observed_events` gates
  component delivery.
- `render/` — the DOM-free floor absorbed from the former `pulsar` crate
  (2026-08-04): `FrameImages`, the `render::gpu` wgpu backend
  (`SharedGpu`: one device, one bitmap table, and a per-format checkout pool
  of paired `(vello_gpu::Renderer, vello_gpu::Resources)` instances — each
  active `SparseBackend` holds its own exclusive pair while alive and returns
  it on drop, so both replay and render run lock-free across concurrent targets;
  the pool starts empty, a target checks out the pair for its own format when
  it is built and renders its frames, bakes and captures in that format with
  it, and the premultiply pass is built at the first straight-alpha upload; a
  release
  build clears wgpu's `VALIDATION_INDIRECT_CALL`),
  `render::fragment_textures::FragmentTextures`
  (per-target `2046×510` logical tile cache with 1-px apron — up to `2048×512`
  physical textures in the target's format — active on `renders_on_commit >= 2` for
  non-`blends_at_root` multi-item/text fragments under `0.5×..=1.05×` scale;
  `O(1)` inverse-viewport tile intersection with sparse `BakedTile` plan,
  integer device-pixel quad splits for pure translations and single-tile guard
  for rotations/scales, capped at 32 MiB native / 16 MiB wasm32, cleared on
  `forget`, and recycled by dimension: a commit's textures stay in the free
  list for the next commit that bakes, which releases the ones it has not
  taken once no visible tile is left to bake, and a later commit that baked
  releases them when its own tiles take their place; eviction never takes a
  tile the render being prepared shows, so visible tiles past the cap draw as
  vectors rather than being baked again on every render, one GPU submission per
  bake;
  bakes draw on an allowance the target carries across renders and commits
  (`BakeAllowance`), 128 tiles full (`BAKE_ALLOWANCE_TILES`, above the 99 the
  largest showcase screen bakes), full again for a render that follows 0.1 s
  without one (`FULL_REFILL_GAP_SECONDS`) and otherwise regaining 2 per 60 Hz
  frame interval since the previous render (`BAKE_REFILL_PER_FRAME`), at least
  2 per render, so a navigation, a whole-page change or a scroll after a pause
  bakes its screen in one render while continuous renders bake 2 a frame once
  it is spent; it is spent on the first missing tiles the compose program draws
  while the others draw as vectors until later renders bake them; a render
  waits for the GPU after every 4 bakes (`BAKES_PER_GPU_WAIT`), because each
  bake's uploads take a `vello_gpu` staging chunk that is reused only after the
  GPU finishes that bake and that the renderer keeps, so the footprint grows
  with the bakes in flight (on WebGPU the wait returns at once and bounds
  nothing); the painter passes its frame clock's time to `prepare`; a render
  bakes nothing when the previous commit's render count says it is its
  commit's last, and bakes again once the commit outlives that count),
  and the rasterizer `render::raster::Raster`,
  which replays a display list into `vello_gpu` (`render::sparse`), drawing
  eligible glyphs through `vello_gpu`'s `glifo` glyph atlas by default
  (`512×512` RGBA8 pages, lazily allocated with `initial_atlas_count: 0`,
  capped at `MAX_GLYPH_ATLAS_PAGES` — 32 native / 16 wasm32), while routing fonts
  with `sbix`/`CBDT` bitmap strikes (`has_bitmaps`), `ColorGlyphs::Mask` runs
  on `COLR` fonts (`GlyphMask`), `> 128 ppem`/uncacheable fallbacks, and
  device-free replays (`StripScene` and
  `render::sparse::canvas::encode`) to `Glyphs` / `GlyphScene` (`GlyphMask` and
  `GlyphBitmaps` in the bitmap table, since `vello_gpu` draws no pixmap image),
  with per-font table flags cached in `Replay`. `vello_common` 0.5 packs the
  atlas pages in shelves where 0.4 used guillotine packing, and shelf packing
  takes more pages: one more for complicated-text at DPR 2 and 3, and 19
  against 18 for a CJK article scrolled 600 px every two frames at DPR 3,
  past the wasm32 cap of 16 with either packer. Raising the wasm32 cap is an
  open decision for the user (`docs/text-rendering-research.md`, 2026-12-12
  update). A bitmap paint is an
  `ImageRef`: the `ImageDescriptor` an upload is keyed on, and pixels that are
  held, lent (a weak blob — what a painter's per-commit table hands a composed
  list and a filter bake, so neither keeps a bitmap alive) or only uploaded;
  the pixels are read on an upload miss alone. `render::sparse::BitmapLeases`
  is one owner's hold on uploads that does not depend on having drawn them
  recently, and the budget trim skips a leased upload as it skips a pinned
  one. `render::picture` is what an image draw names: a `PictureKey`, the
  URL the page wrote or a process-unique `PictureId` one element owns, and the
  `PictureSlot` a producer on any thread publishes an `Id` picture's newest
  frame into. `FrameImages` answers a generation per picture that changes
  exactly when its pixels do, takes an `Id` picture's frame out of its slot
  (`take_frame`), and names the platform frame type it hands over
  (`PlatformFrame`). A frame is a `PictureFrame` (`vant`'s, re-exported): CPU
  pixels, or a value of the embedder's own type that implements
  `FrameWriter` — `write(&self, &FrameTarget { device, queue, texture, size })
  -> bool`, which queues a copy of the frame, premultiplied, in sRGB, into mip
  level 0 of a 2D `Rgba8Unorm` texture of exactly its size, created with
  `TEXTURE_BINDING | COPY_DST | RENDER_ATTACHMENT` (the browser's
  `copyExternalImageToTexture` requires the last). `Infallible` implements it
  and is what every native store names. The painter writes a taken frame into
  the picture's own texture in the bitmap table
  (`BitmapLeases::write_picture`): one texture and one texture id per
  picture, written in place, reallocated under the same id when the size
  changes or a platform frame needs a usage the texture lacks, never an atlas
  (`vello_gpu` 0.5's atlas holds glyphs only). A URL picture's platform frame
  is uploaded through its writer the moment it is described, keyed on the
  descriptor minted for it (`ImageDescriptor::platform`), leased, and released
  to the store in the same adoption (`BitmapLeases::upload_frame`); without a
  rasterizer it draws nothing. The scene-building paths that read pixels on
  the CPU (`Document::scene`, `CommittedFrame::scene`, `prime-radiant`) still
  take stores whose frame type is `Infallible`. `render::blur`
  is the one exception: a `filter: blur()` bake is a partial replay of a
  committed frame's compose program, so it reads `CommittedFrame`'s filter side
  table, while still naming no node, style, layout or paint-order type. A
  `backdrop-filter` bake at the document's root renders over the canvas
  colour its caller composites over, which `FilterTextures::prepare` and
  `Headless::prepare_filters` therefore take; `FilterTextures` caches `@group(0)`
  `(texture, sampler)` bind groups per plane (`Plane`), packs each group's pass
  parameters into one `@group(1)` dynamic-offset uniform buffer (`DynamicUniforms`)
  with a single `queue.write_buffer` at offset 0 before submitting that group's
  command encoder, immediately releases all banks and the uniform buffer on
  zero-group frames and surplus banks when the group count shrinks, and drops
  intermediate scratch planes (`target`, `levels`, `pong`, keeping `output`)
  for any active bank that did not re-bake on the current frame. `render::canvas` is a canvas
  bitmap as a GPU texture (`Surface`, `SurfaceImage`, for `html::canvas`'s 2D
  context):
  display lists replayed onto it (with load, with a clear, or into its
  second texture over its own content, `Init::Backdrop`, for a batch that
  blends at the root or samples the canvas itself), pixel writes, readbacks,
  copies, and commits to a placeholder. Its textures are a table per device
  (`render::canvas::Textures`, the `SharedGpu::canvases` field). A list is
  replayed into a scene on the owning thread with no device
  (`render::sparse::canvas::encode`: the rasterizer's pieces only a canvas
  uses, a child module of `render::sparse` for the bitmap table they read
  and write); natively that
  thread also applies each GPU step; on wasm32 the steps, a draw carrying
  its encoded scene, queue for the Render Worker, which applies them at the
  start of each turn (`drain`, from `bobcat-core`'s `Painter::pump`) once
  woken (`set_waker`, from `LynxViewGroup::new`).
  `docs/terminus-architecture.md` "Canvas surfaces" has the detail.
- `painter/` — the presenting painter (`link::painter::Painter`), built on the
  thread that draws and `!Send`: the input router and gesture synthesis on an
  owner's `GesturePolicy` (`gesture.rs`, which also decides the pressed node
  and each pointer's change of node; the document sets the `:active`/`:hover`
  chains and expands the boundary events, `event/boundary.rs`), the scroll kinematics (`motion.rs`)
  and the drags, flings, bounce backs, glides and auto-scrolls run over its
  scroll intents (`inertia.rs`), the pixels an adopted frame draws
  (`images.rs`) and the window target (`graphics.rs`). `WindowGraphics::from_surface`
  picks the swap chain's first preferred `Rgba8Unorm` or `Bgra8Unorm` format
  (on macOS `CAMetalLayer`, `Bgra8Unorm`) and checks out the renderer for that
  format then. Its filter, vector and fragment bakes are textures of that
  format and its captures render into one (read back as RGBA), so the one
  renderer serves them all: no renderer is built in the first draw or in the
  first frame that bakes, while the first blur builds the blur pipelines and
  the first straight-alpha upload the premultiply pass. Every frame renders
  straight into the acquired swap-chain texture (`render_and_present`) —
  during live resize, an acquired image with stale dimensions renders unscaled
  (cropped or clear-padded) until surface reconfiguration — and a redraw for
  a drawable that may be lost or stale renders the composed list again; a
  capture renders it into a texture made for its readback and dropped after
  it, so a window holds no window-sized texture of its own (5,266,560 bytes
  for 390 × 844 CSS px at scale 2). `set_occluded(false)` asks for a frame
  only when the window was occluded. Its compose key is
  the commit, the scroll generation and the revision of what the commit's
  image draws resolve to, plus equality of the sampled `SampledAnimations`
  when `animation_now` is active (delay phases, `steps()` plateaus, and
  clamped scroll timelines). A window frame whose key and samples equal those
  the window presented twice in a row (`Shown::Twice`) acquires no swap-chain
  image, renders nothing and presents nothing: `begin_draw` reads the clock
  without waiting and samples, unless a fling, glide, bounce or auto-scroll
  moves during the frame, and a frame that will render acquires first and
  reads the clock after, as before, except a frame `begin_draw` handed out
  without an image whose key changed before `finish_draw`, which `finish_draw`
  acquires and renders at the earlier reading. One present is not enough,
  because wgpu drops a present's status and Vulkan reports a rejected one only
  at the next acquire (`Outdated`, `Suboptimal`, `Lost`): a frame that changes
  the composition leaves `Shown::Once`, so the first unchanged frame after it
  acquires and presents again, and only that second present lets later frames
  skip. A plateau (the unchanged frames after a change) shorter than two
  frames therefore saves nothing: a composition that changes every second
  vsync renders on every vsync. A running animation never reaches `Twice`, so
  its frames do not sample for the check. What a capture composes counts as
  not presented (`Shown::Not`). `refresh` and the end of an occlusion take one
  present, and so does a resize that keeps the physical size; a resize to a
  new physical size and lost pixels recompose (a new frame size, a new
  revision of the commit's bitmaps), so each takes the present of the change
  and, when a later frame is drawn, its confirming present, as an attach
  (`forget_target`) does, which drops the composition. A window that owes no
  further frame (no animation, no pending redraw) presents once and stays at
  `Shown::Once`, so a present Vulkan rejects then is seen only at the next
  frame the window draws. `route_input` asks for a frame without changing `Shown`. A
  window host calls `refresh` when it learns of an output, adapter,
  display-mode or HDR change, since the painter owns the surface and wgpu
  drops the present status. A present of an unchanged composition records a
  `PresentedFrame` only when no present of its commit was recorded yet, so a
  capture between adoption and the first window draw does not lose the
  commit's first paint marks. And a `filter`/`backdrop-filter` bake keys on
  the bitmaps its own range draws (`FilterGroup::pictures`), so a picture's
  new frame or a restore recomposes with no commit and re-bakes only the bakes
  that draw it; each owes one frame, and a picture that names its next change
  is not counted as animating (its store wakes the host then). It composes
  each committed frame at its own offsets and posts them back
  (`Painter::drain_changed`); `bobcat-core`'s `Painter` facade is its link to
  one view.

**Vector images** (`docs/svg-dom-design.md`): an SVG document used as an
image — `<image src>`, `background-image`, `mask-image`, the Lynx
`<svg src|content>` — reaches the document parsed. The host parses it, where
it decodes bitmaps, with `ImageEvent::parse_document(source, bytes, kind)`
and reports `ImageReports::parsed_document(source, Arc<VectorDocument>)`,
carried by `ImageEvent::ParsedDocument`, or `failed` (`DocumentKind`, what
the host passes the parser, is `#[non_exhaustive]`, so a second engine-drawn
format is one more variant). The parse is `tree/xml/` over `roxmltree`,
an element in no namespace read as SVG (SVG-image policy, `svg/image.rs`),
the root required to be the SVG `svg` element
(no `usvg`). A `VectorDocument` (`svg/image.rs`) holds the parsed `XmlMarkup`
and the natural size from the root's attributes; it needs no fonts, is
`Send + Sync`, is `pub` with no public member, and is shared in an `Arc` so
every report of one parse holds one copy. `ImageEvent::parse_document` is
the only entry to the parse from outside `terminus`.
`Document::apply_image_events` never parses: `Document::apply_image_event`
(`svg/image.rs`) hands `ImageRegistry::apply` a closure that builds an
`IsolatedSvg` (`IsolatedSvg::build`: a `Document<()>`
of its own sized to the natural size, the SVG UA sheet and the image sheet
mounted, the `svg` built with `append_svg_markup`, styles flushed) and,
through `IsolatedSvg::image`, records it with `RootGroup::Recorded`, shapes its text with the host document's own
`TextContext`, so glyphs come from the page's fonts and `@font-face`
registrations, files the recording in the isolated document's own
`svg_roots`, plans it with the inline root's planning function
(`Document::plan_svg_image`: identity placement, no root box, clip, space or
slot) and paints the plan with the paint walk, culling nothing
(`walk_uncultured`), into one display list. No layout or render runs for
it. CSS inside the document applies through stylo: `style`
elements are author sheets of the isolated document and `style` attributes
inline styles. The isolated document's timeline starts at the host's
animation clock. It is dropped after the paint unless it runs a CSS
animation or transition; then `Document::animated_images` keeps it by
source (empty and unallocated without one) and `advance_animations` ticks it
with the host's clock while it is in use (presented by a replaced box, or
drawn by the frame `FramePainter::paint` just built, read through
`note_drawn_images`), re-recording it and replacing the registry entry's
image after each tick that restyled it; it is dropped when its animations
finish, the last image staying. While an image in use runs, the frame's
`animations_active` and `needs_main_ticks` are true. The result
is a crate-private `VectorImage` (an `Arc<DisplayList>`, its viewport, its
`preserveAspectRatio`, a process-unique key), kept in
`ImageState::Ready { width, height, kind: ImageKind::Vector(..) }` with the
document's natural size in whole CSS px (at least one per axis). Every
recorded layer is `Normal`. A later `@font-face` does not re-shape
already-shaped text. What a recording is and what makes it lives in
`svg/`: the item types (`svg/recording.rs`: `Recording`, `Item`), the text
item types with their whitespace rule and `shape` (text shaped once, into
the recording; `svg/text.rs`), the gradient brush (`svg/paint_server.rs`)
and the shape builders (`svg/shapes.rs`, also `Path2D`'s path data). The
per-item drawing the paint walk calls (`draw`, `layer`, `Layer::push`, the
glyph runs) is `paint/svg.rs`'s.

The frame carries the scene, never pixels: each visible tile of a vector
image becomes a `VectorDraw` in `Presentation.vector_draws`, referenced by
`ComposeOp::Vector` (`paint/background.rs`, `paint/compose.rs`), so
`FrameImages` never sees one and the monolithic `Document::scene()` draws
none. The painter's raster cache (`render/vector_textures.rs`,
`VectorTextures`, owned beside `FilterTextures`) bakes each draw with
`Raster::render_to_texture` at its device size, keyed by `(image key, width,
height)`, binds the premultiplied texture under a texture id
(`Raster::bind_texture`) and replays the op as a draw of that texture;
resident textures are bounded by `MAX_VECTOR_TEXTURE_BYTES` (64 MiB native,
32 MiB wasm32) with the frame's draws pinned and the rest evicted
least-recently-used. `Headless` bakes the same way, so goldens exercise it. Masks, filters, patterns, markers and
nested `image` elements draw nothing.

**Replaced boxes and the URL image service.** A replaced box presents one
picture at one natural size: `Document::set_picture(node,
Option<(PictureKey, Option<(u32, u32)>)>)`, read back with
`Document::picture`. It is the one replaced-content primitive besides
`set_natural_size`; the paint walk draws the picture into the content box,
fitted against that natural size, resolving a `Url` against the registry as
it resolves a CSS image, so a pending or failed URL draws nothing. Which
picture an element presents, and when that changes, is the embedder's:
`terminus` has no `src`, no `placeholder`, no choice between two sources and
no per-element `load` or `error` (`bobcat-core`'s `tree::image_sources` holds
those for `<image>` and `<svg>`). What it offers instead is the registry as a
URL image service with no element in it: `Document::request_image(url) ->
ImageStatus` asks for a URL once (`take_wanted_images`) and answers what is
known (`Pending`, `Bitmap { width, height, animated }`, `Vector { width,
height }`, `Failed`); `image_status` reads it without asking;
`apply_image_events` answers each `(source, ImageStatus)` a batch of reports
settled, which is how an embedder learns an outcome. A settled status never
moves, and a host URL is never forgotten. `animated` is the host's word that
the URL's decoder answered more than one frame
(`ImageReports::loaded_animated`).

**Picture playback.** An embedder that owns an `Id` picture can ask the host
to fill it with one of two players: a URL's frames under a playhead of its
own, or a video the platform's media player plays (`vant::media`). A
`PlaybackRequest` (`Play { picture, source, policy }` under `vant`'s
`PlayPolicy`, `Control { picture, control }` with `vant`'s `Control` as
`PlaybackControl`, `Open { picture, source, settings }` under `vant`'s
`MediaSettings`, `Media { picture, command }` with `vant`'s `MediaCommand`,
`End { picture }`) travels from the embedder to its host, and the host
reports each loop, and each `MediaEvent` a media player reports, through
`ImageReports::playback(picture, PlaybackReport)` (`LoopComplete`,
`FinalLoopComplete`, `Media(MediaEvent)`), which reaches the embedder as
`ImageEvent::Playback` among the image reports. `terminus` defines both and acts on neither:
`Document::apply_image_events` skips a playback report, which settles no
source. No element, attribute or event name is in either type.

**Documents handed over as markup.** `Document::insert_image_document(bytes,
kind) -> Arc<str>` files a document the page wrote itself (the Lynx
`<svg content>`) under a synthetic source, `svg-content:` and the 32 hex
digits of a 128-bit SipHash-1-3 of the bytes (`siphasher`), and answers that
source for the caller to present; identical markup is one entry, one parse,
one scene and one texture however many elements present it. An unknown
source is created `Pending` and its bytes queued as a document request,
`Document::take_document_requests` (`terminus::link::DocumentRequest` tuples,
drained once, which the embedder hands the host to parse and report like a
fetched document); a known one is answered as any URL is. Nothing ever asks
the host to fetch a synthetic source. A replaced box presenting a URL holds
it (`ImageRegistry::bind`, a count per entry), and a synthetic source is
forgotten when the last box presenting it lets go (another picture, or
`free_node`), taking any unrequested bytes with it — the one removal the
registry makes. The host keeps nothing of a parsed document, so markup that
comes back afterwards is requested and parsed again, and a report that finds
its source settled or forgotten moves nothing. `knows_image_source` is a
test-only registry probe.

Rulings and limits to know before touching it:

- The whole `unsafe` surface is five blocks (`ArenaBox`'s shared lend,
  exclusive lend and free, the node backpointer deref, `ensure_data`), each
  with a `SAFETY` comment kept honest by
  `#![warn(clippy::undocumented_unsafe_blocks)]`.
- A `NodeId` value is never reissued: a freed slab key comes back with the
  next 21-bit generation, a key with no generation left is retired with a
  placeholder node (`retire_key`), and a stale id resolves to nothing, so the
  retained frame needs no epoch gate. The document element is permanent and
  pre-created.
- `overflow: auto` stays out (user decision, 2026-07-29) and a `visible` axis
  pairs into `hidden`; only `scroll` is user-scrollable, `hidden` is a scroll
  container only script moves, and `clip` is no container at all. A scroll
  container is no stacking context by itself, as on the web and web-core
  (user decision, 2026-09-24): native Lynx's `z-index` capping inside
  scroll views is deliberately not followed.
- `content-visibility: auto` relevance is `terminus`'s, determined once per commit
  against the region the paint walk's culling admits, and stored as
  layout-side per-element state in a slot-keyed side table on `TreeArenas` —
  never a Stylo `ElementState`, never a restyle trigger. `seldon` sees it only
  as `CoreStyle::skips_contents`. A relevance flip reveals inside the same
  commit (`crates/terminus/src/visual/relevance.rs`, at most four build passes
  under one commit id), so no frame is published with a reveal pending. A flip
  of a box skipping cannot change — size-contained by its own style with no
  remembered size, empty, an unsized flex, linear or relative box, `overflow:
  clip`, no transform animation (`skipping_moves_nothing`) — queues its event
  and invalidates nothing, so it costs no pass (`docs/terminus-architecture.md`,
  "Visual order, paint and the committed frame").
- Animations and transitions inside **skipped contents** are frozen
  (css-contain-2 §4): the driver carries their start times by each tick's
  interval rather than stepping them, the skipping element's own animations are
  untouched, and a frozen set counts as idle for `has_active_animations`, the
  frame's animation flags and so `Painter::owes_frame`. The one deviation —
  style is not skipped, so an animation that *starts* while skipped is created
  and frozen at its start rather than not created — is in
  `docs/style-assumptions.md` §19.
- **Script animations** (web-animations-1's `Element.animate()`) are
  terminus's own `Animation` (`style/script_animation.rs`: start time, hold
  time, pending play) over a `KeyframeEffect` (`style/keyframe_effect.rs`:
  the timing model and the effect value), as Blink and WebKit build
  `Element.animate()`; stylo's `DocumentAnimationSet` holds the CSS
  animations alone. `TElement::animation_rule` returns the CSS animations'
  values and then the script effects' from the document node's sample
  table, which the driver writes whenever its clock or an animation
  changes, so the traversal never reads an `Animation`. The painter samples
  an exported script effect with the same `KeyframeEffect::sample`
  (`CompositeCurve::scripts`). Keyframe values are computed once, at the
  first style flush after the call, by cascading each keyframe's
  declarations at the animations level, as stylo computes a CSS animation's;
  the deviations from web-animations-1 are in the module headers and
  `docs/tracking/css-animation.md`. An animation lives while its caller
  holds the id, as a browser keeps an `Animation` script holds:
  `release_animation` is how the caller lets go, and one that finished
  without a fill or was replaced (§5.5) waits outside the set the driver
  steps and samples, so it costs nothing per frame until a `play()` or the
  release.
- The css-sizing-4 **last remembered size** is `terminus`'s in the same way, in a
  second slot-keyed side table on `TreeArenas`
  (`crates/terminus/src/layout/committed_box.rs`): the layout host records a box's
  content box after every committing run in which it had no size containment,
  and `StyleView` substitutes it into `CoreStyle::contain_intrinsic_{width,
  height}` once the box is skipping. That commit's layout run is the spec's
  recording moment (the resize observations gather after that same layout
  and deliver later, from a posted entry), and csswg-drafts
  #8407 (`content-visibility: auto` implies the `auto` keyword) is folded in
  here because the fork's own adjuster is `#[cfg(feature = "gecko")]`.
  `seldon` is unchanged by either: it reads `AutoLength(l)` as `l` already.
- `position: sticky` stays in normal flow and resolves its inset/containing-block
  constraints in the retained frame at live scroll offsets; painting, hit
  testing and bounding rectangles share the same sticky geometry.
- The crate dispatches no events and has no `preventDefault` and no gesture
  recognizer; `InputEvent::default_prevented` is the embedder's seam.
- Custom elements are user-agent components only, `define` must precede any
  element with its tag, reactions are queued rather than called inline,
  `disconnected_callback` takes a shared `&Document`, `freed` (the id alone,
  called inline from the free of each defined node) is where a definition drops
  state it keys by `NodeId`, and `slotchange` fires at
  the drain boundary (no microtask checkpoint here) to the host, whose
  `handle_event` hears the shadow root a non-composed path ends at.
- Attribute-derived style enters through `Document::set_presentational_hint` at
  `CascadeOrigin::PresHints`, never the author's inline block.
- The fork's `lynx` feature carries css-values-5 `if()` (an arbitrary
  substitution function with `style()` / `media()` / `supports()` tests) and
  `sibling-index()` / `sibling-count()`, neither of which Lynx has
  (user-directed 2026-09-28). `terminus` adds no code for them: a queried custom
  property, an `attr()` read, a child-list change and a device change already
  recascade what depends on them, and the fork flags a style that reads a
  parent's non-inherited custom property `INHERITS_RESET_STYLE`. Scope,
  choices, the Blink differences and the known typed-`attr()` gap are in
  `docs/style-assumptions.md` §27.
- The fork's `lynx` feature also parses css-cascade-6 `@scope` (user-directed
  2026-10-12; Lynx's CSS compiler drops the rule and the `.web.bundle` wire
  cannot carry it, so it reaches the engine through CSS-text sheets only).
  Matching, proximity, invalidation and the sharing cache's scope check are
  stylo's. `terminus` adds one thing: a shadow tree's sheets — CSS text through
  `Document::add_shadow_stylesheet`, pre-built rules through
  `Document::append_shadow_rules` — are
  `ShadowStyleSheet`s (`crates/terminus/src/style/engine.rs`), whose implicit
  `@scope` root is the shadow host (`ImplicitScopeRoot::Constructed`), where
  a document sheet's is the document element. WPT ports are in
  `crates/terminus/tests/scope.rs`; scope and rulings in
  `docs/style-assumptions.md` §33.
- css-anchor-position-1 (the Editor's Draft module, user-directed
  2026-09-29/30; not in Lynx) is `terminus`'s host half: an anchor-name index and
  each element's position options (cascaded at the style harvest with the
  fork's `Stylist::resolve_position_try`) in `TreeArenas`' `AnchorRegistry`,
  the §2.3 target lookup, remembered scroll offsets, the last successful
  option recorded per rendering update, and a settle loop that re-runs
  layout at most once per anchor-positioned box whose read went stale
  (`crates/terminus/src/layout/anchors.rs`). The
  default scroll shift and `position-visibility` are one space-tree node per
  anchored box, sampled at compose and hit-test time
  (`crates/terminus/src/visual/anchored.rs`); a page without anchor positioning
  pays one `is_empty` test per run and per adopted scroll and three field
  reads per restyled element at the harvest. Scope, the "Out"
  list, approximations and gaps: `docs/style-assumptions.md` §28; the
  browser-visible differences: `docs/tracking/deviations.md`.
- css-position-4's **top layer** is an ordered side table on `TreeArenas`
  (`crates/terminus/src/tree/top_layer.rs`), generic rather than dialog-specific:
  the embedder adds and removes entries (`add_to_top_layer(element,
  blocks_document)`, `remove_from_top_layer`), sets `:modal`/`:open` as
  element state, and `terminus` does the rest — `fixed` lowering against the
  initial containing block with a static position of zero, a paint-order
  tail after the root stacking context, the inert floor below the topmost
  blocking entry for hit testing, relevance, and removal with the element
  through the one unlink path. Each entry's `::backdrop` is a detached
  element node (marked by its node's backdrop flag) styled by Stylo's lazy pseudo
  cascade after each flush, laid out by a tail after the rounding tail, and
  hit-tested as its element; it is never handed out. A side table, not a
  per-node bit: the layer is almost always empty and every per-box reader
  tests `is_empty` first. §3.1's computed-value fixups run where a UA rule
  declares the UA-only `-servo-top-layer` (`terminus::link::html`'s `dialog:modal`,
  `:popover-open` and `::backdrop`); membership, not the longhand, stays `terminus`'s truth for the
  containing block (see `docs/terminus-architecture.md` "Top layer and
  `::backdrop`").
- HTML's **popover** attribute is `terminus`'s (`crates/terminus/src/tree/popover.rs`),
  because every element carries it: its four states (`PopoverState`), the
  visibility state as `ElementState::POPOVER_OPEN` (`:popover-open`, which
  only this module writes), and HTML's *show popover* / *hide popover*
  (`show_popover`, `hide_popover`, throwing `PopoverError`) for Manual
  popovers, each a top-layer entry that does not block the document. The
  attribute setters hide a showing popover whose attribute changes state,
  removal included (Chromium's and Gecko's behavior, where the spec's text
  would leave it showing), and the unlink path hides one that left the
  document. A subset of a browser's capability and nothing that behaves
  differently (user ruling): Auto and Hint popovers are refused rather than
  shown, `beforetoggle`/`toggle` are the embedder's to fire, and no script
  reaches a popover (`docs/style-assumptions.md` §31).
- A W3C **IntersectionObserver primitive** (`crates/terminus/src/visual/intersection/`,
  user-directed 2026-10-08, Rust-only): observers carry a
  `Box<dyn IntersectionEventHandler<T>>` (user ruling 2026-10-10: `dyn` for
  simplicity, so one document holds any number of handler types with no new
  bound on `Document<T>`; one `Box` per observer, one indirect call per
  delivery), the node that handler is bound to (the observer is dropped with
  it), and, from one `IntersectionObserverInit`, an implicit or element root,
  a `rootMargin`, a target margin, sorted thresholds, plus ordered targets.
  The target margin is a Lynx-motivated extension the spec does not have: it
  dilates each target's border box in its own space, before its transform
  and every clip, and the entry's rects and ratio are over the dilated rect,
  so a margin reaches an element a clipping ancestor cut, as native
  exposure's grown element rect does; the spec's `scrollMargin` dilates
  scroll containers' clips only and stays out.
  Between delivery phases, `refresh_intersection_observations(time)`
  flushes layout and invalidates the prior geometry, including transforms.
  Like `refresh_resize_observations()`, it skips layout for an empty observer list.
  `update_intersection_observations(time)` is §3.2.10 over the last layout
  and the live scroll offsets — run by the host after each
  commit or adopted scroll, gated by a stale bit `render`, a moved
  `scroll_to` and `observe` set — and `notify_intersection_observers` is
  §3.2.5's whole loop, re-entrant: each handler is out of its observer only
  while its own notification runs. `ElementHandler(node)` calls
  `CustomElement::intersections_changed` in its own reaction scope. Geometry includes transforms (the painter's
  `ContextMatrix`), clips through every on-chain overflow-clipping ancestor's
  padding box edge-inclusively (Chromium's `isIntersecting`), resolves
  `rootMargin` percentages by height/width, and reports skipped contents as
  never intersecting; `bounding_client_rect` keeps its transform-free walk.
  A page without observers pays one `is_empty` per freed node and one bool
  per render, moved scroll and epilogue.
- A W3C **ResizeObserver primitive** (`crates/terminus/src/visual/resize/`,
  Rust-only, `docs/layout-observer-design.md` §3.1 and §5): observers carry a
  `Box<dyn ResizeEventHandler<T>>` (the same `dyn` ruling) and the node it is
  bound to, and registrations of a target, an `ObservedBox` (content, border
  or device-pixel content box; horizontal writing mode only) and the spec's
  `lastReportedSizes`, which starts at `-1 × -1` so the first update reports
  every target once. `update_resize_observations` reads the rounded layout —
  `0 × 0` for a target with no box (`display: none` on it or an ancestor,
  detached, no layout) — and queues an entry carrying `contentRect` and all
  three sizes wherever the watched size moved. A target whose contents an
  ancestor skips (`content-visibility`) is left alone, neither compared nor
  updated, so it reports only a size different from its last one once it is
  laid out again: Chromium's `ResizeObservation::ObservationSizeOutOfSync`
  returns false for a display-locked subtree (`resize_observation.cc`), which
  is web-core's `layoutchange` behaviour on `content-visibility: auto` list
  items. The update is gated by a stale bit that
  only a layout pass that ran, `observe_resize` and a target's free set
  (never a scroll or a render that laid nothing out), and it does nothing
  before the first layout. `notify_resize_observers` is the spec's broadcast
  with the intersection loop's re-lookup-by-id and handler-out discipline;
  the host runs it from a posted entry after the frame (ruling 2), so the
  spec's depth filter and loop error are not built. `disconnect` clears the
  queue, as the spec clears `[[activeTargets]]`; `take_resize_records` is
  an engine addition. A page without observers pays one `is_empty` per freed
  node and per update and one bool per layout pass.
- Stylo's per-element style data and its traversal/invalidation flags live
  inline on `Node` (bench-defended 2026-08-03: no traversal regression, a
  measurably faster no-op-commit fast path).
- One `StylePool` per document through `Document::set_style_pool` (local `Rc`)
  or `Document::set_shared_style_pool` (shared `Arc` for detached worker pools
  reused across sequential `bobcat-main` threads);
  `MAX_STYLE_THREADS` is six, a ceiling rather than a tuning knob.
- Confirm the vendored fork tip with `git -C vendor/stylo rev-parse --short
  HEAD` rather than trusting a written one.

Everything else about the crate's internals is in `docs/terminus-architecture.md`.
