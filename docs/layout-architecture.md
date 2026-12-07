# Layout architecture — `seldon`

`crates/seldon` is lynx-vello's box-layout engine: the from-scratch
successor to the Lynx C++ engine's `starlight`
(`lynx/core/renderer/starlight/`). It implements CSS **flexbox**, CSS **Grid**,
CSS Grid Level 3 **grid lanes**, and Lynx's Starlight **Relative** and
**Linear** layouts as first-class peer
algorithms. It is host/storage-agnostic — the engine owns no tree, no styles,
and no per-node storage — but it **speaks the stylo fork's computed-value
vocabulary**: style accessors return the lynx stylo fork's computed types
directly, so `stylo` (feature `lynx`) is a required dependency and the former
zero-dependency/standalone-publishable pillar is retired (building needs the
`vendor/stylo` submodule and `python3` for stylo's build script; a cold build
takes minutes). Every host boundary is **static dispatch**: `dyn` is
impossible by construction, not by convention. Parley is unconditional:
decoded natural size and concrete Parley text are the only leaf-content paths.

Status: **Flexbox, Grid, grid lanes, Relative, Linear, and text measurement
implemented** —
`seldon`'s protocol, generic machinery, cache, leaf and positioned
sizing, rounding, CSS Flexbox Level 1, numeric CSS Grid Level 2, CSS Grid
Level 3 `display: grid-lanes`, Starlight
Relative Layout Level 1, Starlight Linear algorithms, and the
Parley text measurement core are implemented and conformance-tested against
plain tree/state mock hosts. **CSS containment (css-contain-2)** is landed on
the layout side: size containment per axis (both axes, or the inline axis
alone), layout containment, `content-visibility` skipped
contents, the relayout-boundary predicate, and containment-bounded cache
invalidation (`invalidate_for_relayout`) — plus css-contain-3's
`container-type` fold, which is how a size query container becomes a contained
box — its `terminus` damage producer,
containment folding, and the damage→layout seam all ship alongside: every
style flush consumes harvested relayout-class `StyleDamage` into
the crate-private `Document::invalidate_layout` funnel automatically,
boundary-stopped, entirely inside the engine layer (no runtime adapter
participates). Grid excludes subgrid
and named lines/areas, which are outside the current protocol; grid lanes
additionally excludes `inline-grid-lanes`, `dense` backfilling, stacking-axis
self-alignment and baseline alignment
([`style-assumptions.md`](style-assumptions.md) §24). The concrete
document/stylo host is
implemented in `terminus`'s `layout` module (`Document::layout`):
`LayoutTree` on immutable `TreeArenas`, with plain `NodeId`s and a separately
borrowed mutable `DocumentLayoutState`. Style views are fetched on engine
request and lend the post-flush `ComputedValues` pointer published under
`Document`'s exclusive flush/layout phase boundary (including the
effective-containment fold that makes a `contain: strict` box a relayout
boundary). They do not enter Stylo's `ElementData` borrow checker or bump the
style `Arc`; layout/text state likewise needs no runtime borrow checking.
Host display dispatch includes skipped-contents routing — the
hide sweep outside the cache, the size through it — and the
content-visibility-implied fixed/absolute containing block. Each NodeId-indexed state entry owns one `LayoutSlot` with
the measurement cache, persistent static position, and durable rounded/
unrounded results; `Document` exposes their query APIs. The host also owns the
registry of hoisted out-of-flow boxes their containing blocks lay out (plus
the tail placement of initial-containing-block boxes, pruned at skipped
subtrees), device-pixel rounding, and automatic
style-damage→`invalidate_layout` consumption with in-place boundary re-layout
that refreshes the boundary's scrollable `content_size`, with
replaced leaves reading their node-owned `NaturalSize`, plus W3C text nodes
using a dedicated run-style view, a lazily-created
boxed `TextContext` in `DocumentLayoutState`, and per-node lazily boxed
retained artifacts in that same state. Keeping
the run view separate leaves the box-algorithm style view at two words. The
paragraph reads its establishing element through that same `StyleView`,
including the registered integer custom properties read by `LynxTextStyle`.
Literal text and natural-size metadata reuse the node's existing nullable
content pointer, while retained Parley artifacts stay phase-local in layout
state. Updating replaced metadata automatically invalidates the affected cache
path. It is public on `Document` (`set_natural_size`/`natural_size`) because
the decoder that produces it is a separate crate, but it is not exposed
through any Element PAPI.
A Lynx text element (`text`, `inline-text`, `inline-truncation`, by their
custom element definitions; `Node::is_lynx_text`) flattens its subtree into
`seldon::text::block` under any `display` but `none` and `contents`, with
atomic inline boxes and element-backed raw text. `LynxTextStyle::text_maxline`
and `text_maxlength` carry the establishing element's computed custom properties
into `BlockStyle`; computed `text-overflow` selects clip or ellipsis. Core reflects
attributes into inline CSS, registered by the UA with `<integer>` syntax and
`inherits: false`. Normal and animated style refreshes compare effective limits
and merge their layout damage into existing box invalidation while preserving
natural shaping. A `text`'s own `inline-truncation` child is a text scope carrying the
registered `--lynx-inline-truncation`, and the first one becomes the
paragraph's truncation flow; layout-event delivery remains unwired, though the
standalone block already exposes line data.
[`docs/text-measurement-and-ifc.md`](text-measurement-and-ifc.md) carries the
retained-layout and eviction contracts the wired path builds on, and the open
design decisions ahead of an inline formatting context. Crate
rustdoc is the API reference; this document is the rationale, performance
architecture, and remaining plan.

Behavior inventory: [`docs/tracking/css-layout.md`](tracking/css-layout.md)
(what Starlight does, which parts are real W3C features vs Lynx extensions,
and the confirmed deviations). The executable standards/source baseline and
scope are recorded in
[`docs/layout-conformance.md`](layout-conformance.md). The standalone Linear algorithm is specified in
[`docs/starlight-linear-layout.md`](starlight-linear-layout.md). Per the
standards policy in
[`AGENTS.md`](../AGENTS.md), flex, Grid and grid lanes are implemented from the
**W3C specs** (Flexbox Level 1, Grid Level 2 and Level 3, Sizing Level 3, Box
Alignment Level 3), not by porting Starlight's C++ — and grid lanes has no
Lynx counterpart at all, so it is a recorded extension beyond parity rather
than a compat obligation. Relative and Linear are Lynx-only
extensions. Relative follows the normative
[`Starlight Relative Layout Module Level 1`](starlight-relative-layout.md),
with explicitly documented Rust-surface defaults; Linear follows the
standalone specification linked above and Starlight's behavior.
Text behavior is inventoried in
[`docs/tracking/css-text.md`](tracking/css-text.md).

## Ownership

```text
        lynx-vello host stack                           engine
┌──────────────────────────────────┐     ┌─────────────────────────────────┐
│ terminus                              │     │ seldon                          │
│ immutable TreeArenas + styles    │     │ one LayoutTree protocol         │
│ mutable DocumentLayoutState      │────▶│ flex / grid / grid-lanes /      │
│ boxed text context/artifacts     │     │ relative / linear               │
│ NodeId dispatch + fixed/dirty    │     │ concrete Parley measurement     │
│ list/component integration ahead │     │ LayoutSlot shape, no storage    │
│                                  │     │ leaf/hidden/cache/position/round│
└──────────────────────────────────┘     └─────────────────────────────────┘
```

| Layer | Owns | Must not own |
| --- | --- | --- |
| `seldon` | Implemented Flex, Grid, grid lanes, Relative, and Linear algorithms; one unified source-backed `CoreStyle` protocol speaking stylo computed values (including the `relative-*` and `linear-*` longhands); the text style/run protocol; closed natural-size and Parley leaf paths, box-generation rules (`display: none` hiding and `display: contents` box-tree flattening through `flattened_children`), hidden-subtree cleanup, positioned layout, rounding; shared private arithmetic; geometry and layout IO; cache semantics | Node/style/content storage, display dispatch, arbitrary host content/measurers, DOM/runtime types, an engine-side style value vocabulary (it re-exports stylo's), resolved device-unit policy (`rpx`, etc.), stacking/paint order |
| `seldon::text` (unconditional) | Parley context/font registration (`TextContext`, `FontBlob`) and the one-line shaper SVG text and Canvas 2D text use (`shape_line`) | Text truncation and ellipsis, paint styling, runtime/attribute lowering, resource fetching, or host cache and per-node slot storage |
| `seldon::text::paragraph` (unconditional) | The shared Parley paragraph core with no Lynx semantics: whitespace normalization and the UTF-8 byte ↔ UTF-16 source-unit map, the run-style vocabulary and its Parley translation, shaping, line breaking and the read-back of committed lines (trailing blank lines dropped), preserved-tab stops, atomic-box `vertical-align`, the probe/commit break memo and its shared `Retained` protocol, the per-cluster extent walk, the source-range and hit queries both consumers answer, and `LineGeometry` — each laid-out line's box and the shift that moves parley's placement onto it; `Paragraph` retains one shaped natural layout and re-breaks it in place for every constraint; generic hooks for a consumer that lays text of its own into the content — markers whose places it reports, spliced segments with no source unit, the consumer's own line-break override, advance beside an atomic box | Paragraph-wide policy — alignment, truncation, line reports, box placement belong to the consumer — the box-protocol wire format, host tree walking, paint styling |
| `seldon::text::block` (unconditional) | The Lynx `<text>` layer on that core, on its own parameter structs: `BlockStyle` with the `text-maxline`/`text-maxlength` limits and `text-overflow`, truncation with inline-truncation content and the dots marker, per-line layout-event data, hidden-box outcomes of a cut, the retained-natural-layout / rebuilt-display lifecycle, and the Lynx answers of the source-range and hit queries; its line geometry is parley's own | The box-protocol wire format (`LayoutInput`), host tree walking and the scoped style overlay (host cascade), paint styling, runtime/attribute lowering |
| `seldon::text::inline` (unconditional) | The CSS block container's inline formatting context, on CSS-only parameters (`InlineFlowStyle`): text runs, non-atomic inline boxes with their inline-axis margin, border and padding laid into the line as unbreakable edge clusters under `box-decoration-break: slice` (its `edge` module, through the core's splice) and one fragment per line each (`InlineFragment`), and atomic inline boxes placed by margin box and `vertical-align` (`set_atom_size`, `atoms`); css-text-3 §4.1 white space in full, collapsing across inline box boundaries; per-run line-breaking values, the `text-indent` keywords counted in the intrinsic widths, CSS 2.2 §10.8.1 line boxes (the strut and each run's half-leading), the fit-content width under a definite available width, and the source-range and hit queries the Lynx block answers (`range_boxes`, `index_at_point`, through the core's `paragraph::query`) | Any Lynx attribute or `--lynx-*` input, truncation, block-in-inline splitting (a block-level box is an atom), host tree walking, laying out an atom's own content, paint styling |
| `terminus::link::layout` (implemented) | `LayoutTree` on immutable `TreeArenas<T>`, plain `NodeId`s, and separately borrowed mutable `DocumentLayoutState` (one protocol; no view/session/store wrapper layers); post-flush style views lending the `ComputedValues` pointer published from Stylo's still-owning primary `Arc` under the exclusive `Document` phase boundary (no `ElementData` borrow check, `Arc` bump, copy, or translation; public computed-style queries remain guarded); logical `relative-*-inline-*` lowering; the W3C fixed/absolute containing-block rule expressed through `position()`; anonymous box geometry plus inherited parent font/text values for text nodes; display dispatch (flex/grid/linear/relative, `display: none` hiding, `display: contents` box-less handling — never a containing block, never contained, never skipped, never hoisted, and zeroed by the positioned pass — skipped-contents routing — the hide sweep before the cache, the size through it — natural-size leaf, Lynx text element paragraph blocks, `(block, flow)` block containers laying their text runs, inline boxes and atoms out as an inline formatting context — an inline box generating no layout box of its own, painting from its fragments and hit-tested through hit-only paint records, and an out-of-flow box of the content taking its static position from its place in the line); lazily boxed shared `TextContext` and per-paragraph `TextStore` in layout state; a NodeId-aligned `LayoutSlot` containing cache, static position, unrounded layout, and rounded layout; public `rounded_layout` queries with unrounded and cache state kept internal; automatic dirty-path invalidation when content changes; the hoisted-box registry (`LayoutTree::hoisted_children`: each out-of-flow box whose containing block is not its box parent, listed under the element that generates that block when its parent records its static position, and laid out by that block's own absolute pass in tree order); one fused preorder rounding traversal whose pre-node hook places the boxes no containing block ran for (initial-containing-block boxes, and boxes under a subtree relaid in place), prunes at skipped-contents subtrees so a hoisted descendant cannot be revived, and applies the engine's effective-`order`-0 paint rule for out-of-flow children; device-pixel rounding without a whole-`Layout` clone; the effective-containment fold on the style view (feeding both the relayout-boundary predicate and the content-visibility-aware fixed/absolute containing-block predicate); **automatic style-damage consumption** (every harvest boundary-stops the internal `Document::invalidate_layout` funnel per relayout-damaged node during commit; it also invalidates direct text children, which read inherited style from the damaged element but have no Stylo damage record of their own — always their measurement cache, since the funnel walks upward and nothing else clears it, and their retained shaped layout only when a two-level comparison of the element's `Font` and `InheritedText` structs, pointer first and then narrowed to the shaping fields, says Parley would shape the paragraph differently; the animation harvest routes through the same decision; `Document::layout` re-runs each parked `contain: strict`/skipped boundary in place before the root pass, merging the re-run's scrollable `content_size` back into the boundary's stored layout); and public content/child/style mutations that perform their own invalidation (the explicit hook is `layout-test-utils`-only) | A second layout algorithm, generic content-measurement callbacks, engine-side style copies, layout/text runtime borrow wrappers, Lynx runtime-element vocabulary or device-unit policy (`rpx`), Lynx computed defaults (cascade/UA-sheet policy), text shaping algorithms |
| Future runtime integration | Lynx view metrics and `rpx` policy; Lynx-specific text attributes, element-backed raw text and truncation; the `<list>` component surface over `display: grid-lanes` (attribute→CSS mapping and virtualization; the `update-list-info` consumer that delivers the cells is implemented in `packages/bobcat-element`) | A second Flex/Grid/grid-lanes/Relative/Linear/text-measurement implementation, arbitrary host content, engine-side copies of styles, the style-damage→layout wiring (now engine-internal in `terminus`) |

The engine/host seam keeps the engine storage-free even though its
vocabulary is stylo's: the Lynx-specific values and algorithms for Relative
and Linear live in `seldon`, but the crate owns no host storage — its
style accessors return the same computed values the stylo cascade produces,
so a stylo-backed host serves style views with no translation layer. Both
are first-class peers rather than translations into Flex or Grid. The
concrete adapter proved as mechanical as designed (`terminus::link::layout`):
style views as direct post-flush `ComputedValues` field reads, per-node
`LayoutSlot`s resolved through the mutable state arena, and one display-mode
dispatch. The existing `&Node` shape remains where Stylo needs it; box layout
crosses the host boundary as `NodeId` so it cannot accidentally regain access
to mutable layout state through a tree backpointer.

## The protocol in one page

One tree trait (`seldon::tree::LayoutTree`) plus style-view traits
(`seldon::style`). The host gives each entry point three values:
`&tree`, `&mut state`, and a `Copy + Debug` node ID. `LayoutTree` uses GATs
for a borrowed `Style<'tree>` and `ChildIter<'tree>`, so topology and
style data stay tied to the immutable tree borrow while recursion mutates only
the independent state:

| Item | Provides | Consumed by |
| --- | --- | --- |
| `LayoutTree` | associated `NodeId`, mutable `State`, borrowed `Style<'tree>`, and `ChildIter<'tree>`; topology/style reads — `children` (source children) and the provided `flattened_children` (the same children with `display: contents` subtrees spliced in place, each paired with the style the walk read; `size_hint` promises nothing, `capacity_hint` sizes buffers); **`compute_layout(&self, &mut State, NodeId, input)`** as the host display/algorithm dispatch point; immutable/mutable access to each state-owned `LayoutSlot`; required cache clearing | everything |
| `LayoutSlot` | one node's measurement cache, committed input, static position, unrounded layout, and rounded layout | shared cache/position/rounding machinery and host queries |
| `CoreStyle` | one `computed_values()` source plus the defaulted box model (`size`/`min_size`/`max_size`/`aspect_ratio`/`margin`/`padding`/`border`/`box_sizing`/`inset`/`overflow`), `display`, `position`, `direction`, the containment group (`containment`,
`container_type`, `contain_intrinsic_{width,height}`), `skips_contents`, the alignment accessors (`gap`, `align_content`, `align_items`, `justify_content`, `align_self`) and `order`; sequence and geometry values remain borrowed | every algorithm, the leaf, the absolute pass, the root, rounding and invalidation |
| `FlexboxStyle: CoreStyle` | `flex_direction`, `flex_wrap`, `flex_basis`, `flex_grow`, `flex_shrink` | demanded by `compute_flexbox_layout` |
| `GridStyle: CoreStyle` | `grid_template_rows`/`_columns`, `grid_auto_rows`/`_columns`, `grid_auto_flow`, `justify_items`, `grid_row_start`/`_end`, `grid_column_start`/`_end`, `justify_self` | demanded by `compute_grid_layout` |
| `GridLanesStyle: GridStyle` | `fit_tolerance` plus the element's computed `font_size`, which is what `fit-tolerance: normal`'s `1em` resolves against | demanded by `compute_grid_lanes_layout` |
| `LinearStyle: CoreStyle` | `linear_direction`, `linear_weight_sum`, `linear_weight` | demanded by `compute_linear_layout` |
| `RelativeStyle: CoreStyle` | `relative_layout_once`, `relative_id`, `relative_align`, `relative_adjacent`, `relative_center` | demanded by `compute_relative_layout` |
| `TextContainerStyle: CoreStyle` | paragraph-level alignment, wrap-mode, word-break, indent, overflow | the Parley text block |
| `LynxTextStyle: TextContainerStyle` | the Lynx `<text>` inputs from non-inherited integer custom properties: `text_maxline` / `text_maxlength`, `tail_color_convert`, `is_inline_truncation` | the Parley text block, the terminus flatten walk and painter |
| `TextRunStyle` | run-level font, spacing, line-height, family, feature, and variation views; a Stylo host can expose one borrowed `computed_text_values()` source | the Parley text block |

One `Style: CoreStyle` associated type still serves every box algorithm; the
five algorithm traits are demanded at the entry point that reads them, not by
the GAT bound. The split constrains *reach*, not *values*: every accessor has a
default, so a host that writes `impl GridStyle for MyStyle {}` with no bodies
still answers every grid accessor with its initial value — what the split stops
is an algorithm naming another algorithm's inputs, not a host from answering
them. `GridLanesStyle` is the one that extends another algorithm's trait rather
than `CoreStyle`, because the grid axis genuinely runs Grid's own sizing and
placement code over Grid's own longhands. The alignment accessors stay on the
core because it spans several algorithms each (`gap` and `align_content` are
Flex, Grid and grid lanes; `align_items`, `justify_content` and `align_self`
add Linear) and `order` is read by all five for paint order, so partitioning
them would duplicate rather than divide. A
Stylo-backed host supplies its post-flush `ComputedValues` through
`computed_values()` and overrides only genuinely host-dependent lowering
(currently `position()` in `terminus`); the defaults lend all other
box/Flex/Grid/Relative/Linear fields directly from that source. Cascade-less
hosts can instead override individual accessors. Everything the engine reads
through `LayoutTree` is immutable for the flush; everything it writes goes
through `&mut State` into host-owned `LayoutSlot`s. The seam deliberately
stops there: there is no `LayoutTreeView`, `LayoutSession`, or `LayoutStore`
abstraction.

Entry points (`seldon::compute`) are free generic functions — there is
no engine object, so unused entry points never monomorphize into the host.
Implemented machinery: `compute_root_layout`, `compute_leaf_layout`
(closed `NaturalSize` replaced-content path), explicit hidden-subtree cleanup via
`hide_subtree`, `compute_cached_layout`
(keyed on every **`LayoutInput` field that decides geometry** — see the
caching section),
`compute_absolute_layout` (for an out-of-flow node the host places against
the initial containing block), `compute_hoisted_layout` and
`compute_hoisted_children` (a hoisted box's layout against its containing
block's padding box, for a host that places one itself or runs an algorithm
of its own), and
`round_layout(tree, state, root, scale)` (device-pixel snapping), plus
`compute_flexbox_layout`, `compute_grid_layout`, `compute_relative_layout`,
and `compute_linear_layout`. All four algorithms share private allocation-free
length, edge, box-sizing, aspect-ratio, clamp, and relative-offset machinery.
Their public entry points use the same fixed shape:

```rust
pub fn compute_flexbox_layout<'tree, T>(
    tree: &'tree T,
    state: &mut T::State,
    node: T::NodeId,
    input: LayoutInput,
) -> LayoutOutput
where
    T: LayoutTree + 'tree,
    T::Style<'tree>: FlexboxStyle;

// Grid, Relative, and Linear use the same four-argument shape, each naming
// its own algorithm trait (`GridStyle`, `RelativeStyle`, `LinearStyle`).
```

All four signatures are public; hosts select them in their display dispatch.
The tree lifetime is named rather than quantified because every
higher-ranked spelling — `for<'a> T::Style<'a>: FlexboxStyle` on the
function, on a supertrait's `where` clause, or on a blanket subtrait impl —
fails at a host that itself carries a lifetime, with `error[E0521]: borrowed
data escapes outside of function` (the note reads "due to a current
limitation of the type system, this implies a `'static` lifetime"). Both
kinds of host in this repo are of that shape: `impl<'t> LayoutTree for
TestHost<'t>` in `compute/grid/sizing.rs` and `impl<T> LayoutTree for
TreeArenas<T>` in `terminus`. Naming one `'tree` — the lifetime the caller's
`&'tree T` already has — discharges the bound at the concrete host instead.

The cost of the named lifetime is that any generic layer between a host and
an entry point must name it too. There is one shape it forecloses: a
seldon-internal function generic over `T` that reaches an algorithm entry
point through `compute_cached_layout`'s `FnOnce(&T, ..)` closure. The
closure's `&T` is higher-ranked, so satisfying the bound there would need the
HRTB that does not compile (E0521 again). Nothing does this today — the host
writes the dispatch closure and the host is concrete — and if something ever
needs to, the escape hatch is a closure signature of
`FnOnce(&mut T::State, T::NodeId, LayoutInput)` that captures the tree instead
of taking it, which erases the higher-ranked lifetime.

Which accessor each algorithm reads, and from where:

| accessor | trait | read by |
| --- | --- | --- |
| `flex_direction`, `flex_wrap` | `FlexboxStyle` | `compute_flexbox_layout` |
| `flex_basis` | `FlexboxStyle` | `determine_flex_base_sizes` |
| `flex_grow`, `flex_shrink` | `FlexboxStyle` | flexbox `resolve_item` |
| `grid_template_rows`, `grid_template_columns` | `GridStyle` | `expand_explicit_tracks` |
| `grid_auto_rows`, `grid_auto_columns`, `grid_auto_flow`, `justify_items` | `GridStyle` | `compute_grid_layout` |
| `grid_row_start`, `grid_row_end`, `grid_column_start`, `grid_column_end` | `GridStyle` | grid `classify_item` |
| `justify_self` | `GridStyle` | `resolve_grid_item` |
| `linear_direction`, `linear_weight_sum` | `LinearStyle` | `compute_linear_layout` |
| `linear_weight` | `LinearStyle` | linear `resolve_item` |
| `text_maxline`, `text_maxlength` | `LynxTextStyle` | paragraph `BlockStyle::from_container_style`; layout style refresh compares their effective values to supplement Stylo damage for these custom properties |
| `relative_layout_once` | `RelativeStyle` | `compute_relative_layout` |
| `relative_id` | `RelativeStyle` | `IdLookup::new` |
| `relative_align`, `relative_adjacent`, `relative_center` | `RelativeStyle` | relative `resolve_item` |

Helpers that read one of these off a single style take that style generically
instead of the tree: grid's `classify_item` is
`fn classify_item<N, S: GridStyle>(node: N, style: &S, ..)`, with no tree
parameter and no lifetime, and the per-item resolvers have the same shape —
flexbox `resolve_item`, grid `resolve_grid_item`, linear `resolve_item`,
relative `resolve_item`. Grid's `expand_explicit_tracks` takes its style
generically too and is the one container-level helper that does: it reads the
container's own template once per layout, not a style per item. Six helpers
still thread `'tree` and repeat the bound, each because it reads a style per
node rather than once: `determine_flex_base_sizes` and
`perform_absolute_children` in flexbox and `layout_absolute_items` in grid
measure or lay out children through the tree; `IdLookup::new` reads
`relative_id` for every item; `refresh_item_bases` re-resolves one item style
per pass; `two_pass_layout` recurses. The shared spine —
`compute_root_layout`, `compute_cached_layout`, `compute_absolute_layout*`,
`compute_skipped_contents_size`, `hide_skipped_contents`, `hide_subtree`,
`round_layout*`,
`invalidate`, the leaf, the text block and `util::resolve_container_box` /
`resolve_item_geometry*` — reads only core accessors and gained neither a
lifetime nor a bound.

Layout's transient call boundary uses two small `Copy` PODs: `LayoutInput`
(layout goal, sizing mode, known dimensions, whether those dimensions
establish definite percentage bases, parent size, available space, and
whether the caller reads the box's last baseline) →
`LayoutOutput` (size, content size, first and last baselines). `Layout` (order, location,
size, content size, border/padding/margin) is the larger durable per-node
result and is deliberately neither `Copy` nor `Clone`: algorithms move it
into `LayoutSlot`, and readers borrow it through the slot or `Document`
query methods. The rounding pass snapshots only the record's small `Copy`
fields, constructs the rounded record directly, and retains the original
unrounded record in place. Whole-record duplication is not part of the
protocol. The
separate `definite_dimensions` field is necessary because Flexbox can decide
an item's used geometry while §9.8 still classifies that size as indefinite
for percentages in descendants; Grid has the same distinction. A geometric
`Some(size)` therefore cannot double as a definiteness flag.
`LayoutGoal::Measure(RequestedAxis)` makes measurement and its requested axes
one value; `LayoutGoal::Commit { content_independent }` requests durable child
geometry and carries the committing parent's per-axis claim that this input
cannot move when only the node's subtree content changes. That claim is the
one genuinely mode-specific parameter, so it lives on the goal that has a
meaning for it: a measurement licenses no in-place relayout and therefore has
no such field. It never affects computed geometry and is outside the cache
key.
Hidden-subtree cleanup is deliberately outside this sizing API.
`LayoutInput`/`LayoutOutput`/`Layout` are
`#[non_exhaustive]` so the protocol can grow additively (block-layout margin
collapsing is the known future widener).

A sticky Grid item's insets resolve against its grid area, not the grid
container (css-position-3 §3.4); grid-lanes uses the lane span in the grid
axis and the container's content bounds in the stacking axis (css-grid-3
§4.4.1). The committing run hands that area to the host through
`LayoutTree::set_sticky_containing_block` — edges in the parent's border-box
coordinates, which the rounding tail reads back and snaps in that coordinate
system through `set_rounded_sticky_containing_block`. It is a host-side
record keyed by node (`DocumentLayoutState::sticky_containing_blocks`), not a
field of `Layout`: only sticky grid items have one, so `LayoutSlot` stays at
its 336-byte budget and a page without them pays nothing per node. The
visual layer reads the recorded area rather than reconstructing track
placement, alignment or baseline adjustments.

css-anchor-position-1 crosses the seam the other way. The engine owns every
rule that turns anchor geometry into a box: `anchor()` and `anchor-size()`
resolution (`compute/anchor.rs`: sides, the matching-axis rule, fallbacks, the
initial value standing in for invalid-at-computed-value time, `calc()`
substitution), the `position-area` grid and its default alignment
(`compute/anchor_area.rs`), `anchor-center`, the self-alignment of absolutely
positioned boxes (css-position-3 §4.3 with css-align-3 §4.4.1.2's overflow
rules, in `compute/mod.rs`), and position fallback (`compute/anchor_fallback.rs`:
the §6.5 determination, `position-try-order`'s sort). The host owns what is a
tree walk or a cascade, through `LayoutTree` methods whose defaults mean "no
anchors": `anchor_rect(state, node, option, AnchorSpec)` — a target's border
box in the padding-box coordinates of the element generating `node`'s
containing block, with §3.3's remembered scroll offsets applied; with
`AnchorSpec::Default`, `None` means the box has no default anchor —
`anchor_scrolls_with_default` (§3.3's scroll-container
condition), `position_option_count`/`position_option_style` (the options list, each
already cascaded with its try tactic; index 0 is the box's own style),
`last_successful_option` (which the host records after layout, §6.5.1.1), and
`set_anchor_outcome`, which hands back per box the chosen option, whether it
still overflows, whether it references a default anchor it does not have, the
per-axis compensation flags and its inset-modified containing block and margin
box (`AnchorOutcome`). The engine asks only from an absolute pass, where
everything in flow under the containing block and every earlier box it is the
containing block of — its own out-of-flow children and the hoisted ones alike
— is already committed, and rebases the host's rectangles onto what it
actually lays out against (a grid area, the scrollable containing block, a
`position-area` region). The scrollable containing block (css-position-4:
the scroll container's in-flow scrollable overflow, which no out-of-flow box
can grow) is not asked: the container's own algorithm computes it between
its in-flow commit and its absolute pass and hands it over in
`AbsoluteContainingBlock`, so a page pays nothing for it per commit; a host
that would place such a box itself (`compute_hoisted_layout`) cannot
reproduce it and runs the container's pass instead. Within one absolute
layout of a box it asks each
question once per option (`AnchorMemo`), never across a pass. A box that uses
none of it pays two style predicates, and a host call to count its options only
when its `position-try-fallbacks` lists something; the anchored path is a
cold, out-of-line function. The box's own run never
resolves an anchor function or reads an option: the absolute pass hands it
every axis whose values differ from its own style's as a known dimension, so
its cache key carries every anchor and option it depends on, and trial options
are measured, only the chosen one committed. A box with none of those
properties but a `position-anchor` naming an element
(`CoreStyle::names_position_anchor`) is on the anchored path too: it has a
default anchor, and so a scrollable containing block. The `terminus` host's half —
the anchor-name index, the §2.3 lookup, remembered scroll offsets, options
cascaded at the style harvest, and the settle loop that relays a box whose
anchor moved without its containing block running again — is
`docs/terminus-architecture.md` ("Anchor positioning"). Scope and reasons:
`docs/style-assumptions.md` §28.

**`reads_last_baseline` is a request, not geometry.** A caller sets it when it
reads the box's last baseline from a measurement: a flex line's
last-baseline-sharing group (the hypothetical cross-size measurement of each
member), a grid row's (the §11.5 shim measurements and the in-flow
measurements of each member), and a container measured with the request
itself, which passes it to the item its own last baseline comes from — flex
to the §8.5 item, grid to the last item in grid order of its last non-empty
row (§10.6), grid-lanes to every item, since which item closes a track is
known only after placement. Nothing else sets it. It changes one thing: a flex
container's measurement whose cross-size pass would skip that §8.5 item (its
cross size decided without its content, and in no group) measures it, once,
instead of synthesizing its last baseline from its border box. A measurement
without the request keeps the synthesized value and makes no extra probe; a
commit reads its committed children and is exact either way, so the request
means nothing there. The cache keeps it outside the key, in bit 20 of the
packed input's flag word (`READS_LAST_BASELINE`), and answers a request that
carries it only from a commit or from a measurement computed with it: a
precise answer may serve an imprecise request, never the reverse, and a
requested measurement replaces an unrequested one of the same input. It is a
field rather than a payload of `LayoutGoal::Measure`, which the next paragraph
would otherwise ask for, because it is harmless on a commit (exact anyway) and
the variant's shape is matched at every measurement site.

**`reads_first_baseline` is the same kind of request, for the first
baseline.** A caller sets it when it reads the box's first baseline from a
measurement, and passes it on only to the items its own requested first
baseline is read from. A flex container's cross-size probe asks a
first-baseline group member, and, when its own measurement was asked, the item
its first baseline is exported from; a grid row's baseline contributions ask
its `align-self: baseline` items in the row's track sizing; a grid measurement
pass asks a first-baseline group member, and every item when its own
measurement was asked (any of them may give the container's baseline); a
grid-lanes measurement pass, which aligns by no baseline, asks every item only
when its own measurement was asked; a linear container asks only under its own
request, and then only the items its first baseline is read from — every item
of a row, the first of a column; and the `terminus` host's inline-level atoms
always ask, since a line box reads every atom's baseline. It changes one thing: a linear container's measurement
probes a fixed-size item (both sizes known without its content) only when the
request asks for the baseline that probe would supply; without it the item
keeps its known size and the container reports a first baseline synthesized
from that item's border box, which no caller reads. A commit lays every item
out and reads the committed baselines, so it is exact either way. The cache
keeps it beside the last-baseline request, in bit 21
(`READS_FIRST_BASELINE`), under the same rule: an entry answers a request
for either baseline only if it is a commit or was computed with that request.

**`LayoutInput` stays one type, and the tree stays one trait.** The style
surface splits per algorithm and the wire struct does not, for a structural
reason rather than a matter of taste: a style belongs to one node whose own
`display` picks the algorithm, so which trait applies is decidable where the
style is read; an input is written by the *parent* and read by the *child*,
and the parent learns the child's algorithm only inside `compute_layout`. A
per-algorithm input struct would therefore have to be erased back to a common
core on the callee's first line, and the cache still needs one key type per
slot. Nothing the struct carries is algorithm-exclusive to begin with:
`resolve_container_box` reads `sizing_mode`, `parent_size`, `known_dimensions`
and `available_space` on every container path, and `goal` and
`definite_dimensions` are read by the cache and by every algorithm. Anything
only one goal can use rides on that goal's variant instead — `Measure` carries
the requested axes, read by the leaf and by the cache key — and those variant
payloads are the mechanism to reach for if an algorithm-exclusive input ever
appears. taffy is the counterexample in reverse: its single merged
`LayoutInput` carries `vertical_margins_are_collapsible`, which only its block
algorithm reads and which flexbox and grid pass as a constant at ten call
sites.

The tree trait likewise stays whole. taffy splits `LayoutTree` into
per-algorithm container traits for two reasons that do not apply here — cargo
features that compile one algorithm out, and hanging a grid track iterator off
a GAT (seldon borrows stylo's `GridTemplateComponent` directly). Splitting it
would also strand `FlattenedChildren`, whose item type has three consumers
outside layout that discard the style entirely (`dom/src/layout/host.rs` twice
and `dom/src/visual/build.rs`). Only the production host (terminus's `TreeArenas`)
and the shared test host (`tests/support`'s `TestTree`) dispatch every
algorithm, both from one `compute_layout`; every other impl reaches one
algorithm or none. A per-algorithm container trait would therefore replace
each impl with one impl per algorithm that host reaches, and that cost buys
the partial host — one that implements some algorithms and not others — which
nothing here is.

**Recursion round-trips through the host.** An algorithm reads topology and
styles through `&tree`, then calls
`tree.compute_layout(state, child, input)`. The host's implementation
first handles a non-generated box (`display: none`, i.e. stylo
`Display::is_none`) by calling `hide_subtree` and
returning `LayoutOutput::HIDDEN`; this explicit cleanup precedes and bypasses
the cache. For a generated box, the host routes to a seldon container
algorithm, the natural-size leaf path, the concrete Parley text path, or a
future additional container algorithm, wrapping that
routing in `compute_cached_layout`. This decision buys three properties at
once:

1. **Open dispatch with five first-class algorithms.** Flex, Grid, css-grid-3
   `display: grid-lanes`, and Lynx's
   non-CSS `display: relative` (id-anchored sibling constraint solving) and
   `display: linear` (Android `LinearLayout` semantics:
   `linear-direction`/`linear-weight`/…) are implemented peers in
   `seldon`, against the same tree/state protocol. The `<list>`
   component surface over `grid-lanes` remains future host work. The engine owns
   **no display enum of its own** — `CoreStyle::display` returns stylo's
   `Display`, the engine consumes it only through `is_none` and
   `is_contents` (the two *box-generation* answers, which item collection
   cannot outsource), and which *algorithm* a generated box uses stays the
   host's dispatch decision.
2. **Uniform caching.** Every generated-box path through dispatch shares one
   cache policy, so mixed-algorithm trees memoize correctly. Future
   host-provided modes can use the same wrapper. Hidden cleanup deliberately
   stays outside that cache boundary.
3. **Partial relayout.** Any node can be a layout root; the engine never
   assumes global tree access.

## Design decisions and their rationale

**No `dyn`, enforced structurally.** `LayoutTree` is dyn-incompatible because
its borrowed style/child-iterator GATs cannot form a trait object. Every
entry point is generic over the concrete tree, and `NodeId` is
`Copy + Debug`. Leaf content has no host trait to erase: its public choices
are the `NaturalSize` value path and the concrete Parley implementation. What the constraint buys:
every host⇄engine call site monomorphizes, inlines, and const-folds (style
accessors returning constants collapse into the algorithm); no vtable
indirection in the hottest recursion of the frame. The accepted costs:
compile time and per-host codegen (one copy of the algorithms per concrete
tree type — in practice one per binary), and no heterogeneous "list of
engines" (not a goal).

**The host owns all storage; the borrow split is the protocol.** Immutable
epoch data — topology, child order, computed styles, leaf content — is read
through `&LayoutTree`. Mutable results — unrounded/final layouts, static
positions, cache slots, measurement context, retained text artifacts — are
reached only through the disjoint `&mut LayoutTree::State`. This is an
ordinary static Rust borrow split, not `Cell`, `RefCell`, `AtomicRefCell`, an
unsafe borrow bypass, or a copied mirror tree. The concrete `terminus` host
uses `NodeId` to index a `DocumentLayoutState` slab whose entries contain a
`LayoutSlot` plus an optional boxed text store; the shared text context is
also optionally boxed in that state. `TreeArenas` contains only nodes,
payloads, and Stylo traversal state. Its primary node slab selects the ID,
every side slab asserts the same free-list key, and removal drops all four
entries before reuse.

The phase boundary is equally explicit. Style traversal and layout both
require exclusive access to `Document`. Each Stylo preorder callback marks
its element's layout pointer stale before recalculation and publishes the
current primary `Arc<ComputedValues>` pointee only after recalculation
succeeds. The traversal driver must finish before the document publishes the
new generation as layout-ready. Layout style views lend
that post-flush pointee without borrowing `ElementData`, incrementing the
`Arc`, or copying computed style. The pointer remains valid until the next
exclusive style traversal, which cannot overlap the current layout call.
Safe mutable `ElementData` access outside that traversal leaves a per-element
static sentinel, so traversal unwind, a detached element, or an unrelated
retry cannot expose a pointer whose owning Arc was replaced.
The public `Node::computed_style` path still enters Stylo's guarded
`ElementData` API and returns a cloned `Arc`; the raw post-flush pointer is
layout-internal only.

A layout run observes one immutable **epoch**. Style, content, child order,
and NodeId validity cannot change during recursion; such mutations are
staged, invalidate the affected box and measurement caches, and start a new
epoch. Virtualized components therefore realize their visible topology
before layout or explicitly restart after realization.

**Style is read through views, in stylo's computed vocabulary.** The unified
box trait (`CoreStyle`), `TextContainerStyle` / `LynxTextStyle`, and the standalone
`TextRunStyle` hand out **stylo computed values** per accessor call — the same
`Display`,
`LengthPercentage`, `Margin`, `AlignFlags`-based alignment wrappers, grid
track lists, and keyword enums the stylo cascade produces, re-exported from
`seldon::style`. There are no engine-owned style value enums and no
materialized engine-side style structs: a stylo-backed host lends one
`ComputedValues` through `CoreStyle::computed_values()`, whose default methods
perform direct field reads; a cascade-less host (tests, benches) can override
individual methods with hand-built stylo values. Small `Copy` values (keyword
enums, alignment flags, `Au` border widths, numbers) are returned owned; the
`LengthPercentage`-family geometry properties — inset, size, min/max size,
margin, padding, flex-basis, gap, grid-line placements — are returned
**borrowed** as per-field references inside the geometry wrappers
(`Edges<&Margin>`, `Size<&StyleSize>`, `&FlexBasis`), and sequence values —
grid track lists (`&GridTemplateComponent`, `&ImplicitGridTracks`) — are
returned borrowed whole, so no read ever clones a `calc()` tree or bumps a
refcount. Per-field reference wrappers are lendable from any host storage (a
`ComputedValues` host keeps the four margin edges as separate fields); a host
that synthesizes style values per call must materialize them in per-node
storage once per style change and lend from there. A source-backed
`TextRunStyle` lends its whole `ComputedValues` through
`computed_text_values()`, and the owned `font_family()` default reads the
family from it; hand-built run styles override the owned accessors directly.
Defaulted trait methods return the **fork's initial values**:
the CSS initial value except where Lynx documents otherwise
(`relative-layout-once: true` — the Lynx computed default *is* the fork
initial, so the trait default needs no adapter override). Alignment `normal`
likewise needs no host substitution anymore: the algorithms normalize
`normal`/`auto` `AlignFlags` at style-read time (flex `align-items: normal`
behaves as `stretch`). What remains host-side is *computed-value* policy —
Lynx defaults the style system resolves before layout runs:

| Property | Fork initial (trait default) | Lynx computed default (host supplies) |
| --- | --- | --- |
| `box-sizing` | `content-box` | `border-box` (Lynx computes `auto` → border-box) |
| `overflow` | `visible` | `hidden` |
| `position` | `static` | `relative` (≙ static — Lynx has no `static` keyword) |

**`calc()` rides the stylo values.** Percent-bearing `calc()` can only be
resolved during layout, and stylo's computed `LengthPercentage` carries it
and **resolves it itself** against the basis the algorithm supplies — so the
protocol needs no calc plumbing at all. The former opaque `CalcHandle(u64)`
and node-handle `resolve_calc(handle, basis)` callback are deleted.
Length-only `calc()` folds to a length at computed-value time and resolves
without a basis (a documented behavior delta of the vocabulary swap).

**Leaf content is a closed model, not a host extension point.** Replaced
content currently means images and enters `compute_leaf_layout` as a Copy
`NaturalSize`: independently optional natural dimensions plus a natural
width/height ratio. Before image metadata is decoded the value is
`NaturalSize::NONE`; the embedder's `ImageStore` reports the metadata and the
layer above installs it through `Document::set_natural_size`, which
invalidates the node-to-root box-cache path. That split is deliberate:
intrinsic metadata is W3C replaced-content state and belongs on the document,
while fetch and decode stay outside this workspace entirely — no image
pipeline exists below the store, and `terminus` learns nothing about `<img>` or any
other tag. Setting an equal value is a structural no-op, which is why there is
no aspect-ratio epsilon here unlike native Lynx. This state does **not**
mutate `contain-*` or `contain-intrinsic-size`: natural replaced size is
content metadata, whereas CSS size containment changes which intrinsic
contributions layout is allowed to inspect.

Text is the other fixed path. `TextBlock::probe`/`commit` — and
`InlineFlow::probe`/`commit`, the CSS block container's inline formatting
context, through the same `Retained` protocol — enter the same crate-private
leaf box routine using Parley; external code cannot substitute a different
callback. A `TextBlock` retains an owned `parley::Layout` for the one
flattened paragraph its element establishes, an `InlineFlow` one for its
block's inline content, and each reports size and first and last baselines without cloning or
reshaping. A probe may be answered from a
three-constraint memo *without* moving those retained line breaks; only a
commit does, because a commit's breaks are the ones painting reads.
The host lays each atomic inline box out as its own subtree and writes its
margin box in (`TextBlock::set_box_size`, `InlineFlow::set_atom_size`), which
re-breaks without re-shaping; a size that did not change touches nothing, so
the round trip every pass repeats leaves the memo intact. A Lynx block
measures its atoms once per pass at max-content, before the leaf wrapper; an
inline formatting context sizes each inside the wrapper's measure closure,
shrinking an auto width to fit the width that measurement lays the line out
at (CSS 2.2 §10.3.9; zero at min-content, unbounded at max-content), so its
atoms' sizes move with the constraint. Such a resize invalidates the memo,
and `InlineFlow` keeps the sizes its last commit used and writes them back
when it restores the committed layout after a probe. An inline box's edges,
unlike an atom's size, are shaping inputs (edge clusters with their own
advance), so a change to one is a rebuild, decided by the host's item
comparison like a font change.
Font registration takes a `FontBlob`: the caller moves an owned byte container
into Parley's shared resource handle, so resource-loader buffers are retained
without copying their payload. One payload is one blob, process-wide:
`FontBlob::new` over bytes a live blob already wraps (the same shared buffer or
file mapping) returns that blob, so every view registering one font shares its
id-keyed caches. `bobcat-resources` hands a font read from a file or its disk
tier over as that file's shared read-only mapping rather than a heap copy.
`FontBlob::copy_from_slice` names the unavoidable copying fallback for a caller
that owns only a temporary borrow.
The `terminus` host drives a block by borrowing immutable text/style content and
the separately mutable layout state. That state lazily boxes one document
`TextContext` and one `TextStore` — a `TextBlockStore` or an
`InlineFlowStore` — for each Lynx text element or block container
that actually lays a paragraph out; every other node — text nodes included —
pays only the nullable pointer in `NodeLayoutState`. The borrows end before the cache
wrapper stores the result. The text artifact cache
is separate from the box cache: probes must not evict the committed paint
artifact, and the artifact must outlive any committed box-cache entry that can
skip shaping. `LeafMeasureInput::goal` carries that probe/commit distinction;
no separate run-mode flag is needed. There is deliberately no
`LeafMeasurer`, `LeafMeasurement`, `FnLeafMeasurer`, or payload `MeasureLeaf`
API and no support for arbitrary host-rendered leaf content.

**Out-of-flow: the layout tree is the formatting structure; the containing
block is data, not topology.** Out-of-flow nodes are **never reparented** —
they stay children of their formatting parent, because CSS derives their
*static position* from that parent's formatting context (Flexbox §4.1: as
if the sole flex item under the container's alignment; Grid §10.2: the
content-edge area), and reparenting would destroy exactly that context.
What varies is where the containing block is, read per node from stylo's
computed `PositionProperty` — the engine bakes the Lynx containing-block
policy (`static`/`relative`/`sticky` lay out in flow; `relative` gets the
definite-inset visual nudge):

- `PositionProperty::Absolute` — CB **is** the layout parent. The parent's
  algorithm sizes/places the node fully (insets/percentages against its
  padding box; auto insets fall back to the static position it just
  computed). This is the only case Lynx `position: absolute` produces:
  every Lynx element is positioned, so the nearest positioned ancestor is
  always the parent.
- `PositionProperty::Fixed` — the hoisted case: CB is **not** the parent
  (a host whose `absolute` nodes can escape non-positioned ancestors —
  impossible in Lynx — lowers them to the same hoisted handling). The
  parent's algorithm computes the node's flex/grid-aware static position
  and records it via
  `tree.set_static_position(state, node, ...)`, but does not size
  or place it. The host resolves the CB node there (for Lynx `fixed`: the
  viewport root, or the nearest transformed/filtered/`will-change` ancestor
  per the W3C rule the tracking doc mandates) and reports the node from
  `tree.hoisted_children(state, cb)`, behind the cheap
  `tree.has_hoisted_children(state, cb)` probe every container asks first (a
  container with no out-of-flow child and no hoisted box skips its absolute
  pass outright, and keeps the pass out of line). One pass reads the list
  once and again only when `tree.hoisted_revision(state, cb)` changes, since
  laying a hoisted box out can register more boxes to the same block. The CB's own algorithm lays
  it out in its absolute pass, after its in-flow commit, interleaved in flat tree order
  with its own out-of-flow children (each reported box names the index of
  the flattened child it sits under): css-position-3's order, in which every
  box a later one may anchor to is already placed. It moves the recorded
  static position into its padding-box space through
  `tree.hoisted_parent_offset` (the box parent's origin, committed by then),
  lays the node out against its padding box, and hands the layout back in
  box-parent space through `tree.set_hoisted_layout`, keeping
  `Layout::location`'s parent-relative contract intact for rounding and
  painting. Only a node whose CB is the initial containing block is placed
  after the run (`compute_absolute_layout` against the viewport), as is one
  under a subtree the host relaid in place, whose CB above it did not run
  (`compute_hoisted_layout`, the same placement).

**The top layer (css-position-4 §3) is host policy over the same
protocol.** `terminus` keeps the document's top layer as an ordered side table
(`crates/terminus/src/tree/top_layer.rs`). A top-layer element lowers to
`PositionProperty::Fixed` whatever its computed position, and the host's
containing-block lookup answers the initial containing block for it, so
its parent records only a static position, it contributes nothing to the
parent's flow, intrinsic size or scrollable overflow, and the rounding
tail places it against the viewport with a static position of zero
(§3.1) rather than the recorded one. The containing-block walk of its own
descendants ends at it, so a `fixed` descendant escapes to the viewport
rather than to a transformed ancestor outside the layer. Each entry's
`::backdrop` is a box with no parent: a **top-layer tail** after the
rounding tail lays it out with `compute_absolute_layout` against the
viewport and rounds it as a subtree of its own, every run, for every entry
whose element rendered. `seldon` itself knows nothing of the layer.
HTML's modal-dialog sizing (`inset: 0; width: fit-content; height:
fit-content; margin: auto`) needs nothing layer-specific either: the
absolute pass stretch-fits only an `auto` size (css-position-3 §4.1), so
a `fit-content` box between two insets takes its fit-content size
(css-sizing-3 §3.2) in the inset-modified containing block and its `auto`
margins centre it.

`position: sticky` is resolved by the `terminus` visual host at composition time.
The retained frame stores scrollport inset and containing-block constraints;
live scroll offsets determine the visual displacement without changing layout.
Grid layout preserves each sticky item's grid area as its containing-block bounds.

**Physical axes + `Direction`, no writing modes.** The vendored stylo fork's
`lynx` feature disables `writing-mode` entirely, so the engine is
physical-axis (`x`/`width`, `y`/`height`) with `direction: rtl` (and Lynx's
`lynx-rtl`, lowered by the host) handled inside algorithms by flipping the
main/inline axis — the same simplification Starlight and Yoga make.
Logical properties (`inset-inline-*`, `margin-inline-*`) are resolved to
physical edges by the style system before layout.

**Two durable layouts, no whole-record clone — on the device-pixel grid.**
Algorithms move **unrounded** `f32` layouts into `LayoutSlot`.
`round_layout(tree, state, root, scale)` reads the unrounded record's small
`Copy` fields, constructs the snapped `Layout`, and moves that result into the
same slot's rounded field. `Layout` deliberately implements neither `Copy`
nor `Clone`; retaining both forms does not make whole-record duplication an
API operation. `scale` is the
device-pixel ratio (physical px per CSS px):
coordinates are CSS pixels but crisp edges are physical, so snapping is
`snap(v) = css_round(v × scale) / scale` — on a DPR-2 screen `0.5` CSS px is
already an exact physical edge and must survive. The cumulative-error-free
contract still holds (snap accumulated positions, derive sizes as
`snap(pos+size) − snap(pos)` so adjacent edges share a physical pixel).
`css_round` follows [CSS Values' nearest-integer tie rule](https://drafts.csswg.org/css-values-4/#integers)
toward positive infinity (`1.5 → 2`, `-1.5 → -1`), rather than Rust's
away-from-zero rule for negative halves. Flex sizing itself remains
fractional; this optional final pass does not introduce Lynx integer
layout-unit semantics.
Relayout always restarts from unrounded values — re-rounding rounded values
is how engines drift.

**`order` is protocol; `z-index` is not.** Flex/grid items expose `order`
(Lynx supports it) and `Layout.order` records the resulting sibling
traversal/paint index. Stacking contexts and `z-index` are implemented
W3C-correctly over stylo in **`terminus`'s `visual` module**
(`Document::render` builds it — the full trigger set,
CSS2 Appendix E paint order, transform matrices, overflow clip chains with
containing-block escape — and `Document::elements_from_point` reads the
retained result with reverse-paint-order hit testing) — box layout
neither knows nor cares, and the future render crate consumes the built
`PaintOrder` rather than recomputing it. The visual pass consumes
`Layout.order` as its sibling tiebreak, so paint order and layout can never
disagree about order-modified document order.

**CSS containment ([css-contain-2](https://drafts.csswg.org/css-contain-2/)).**
`contain` / `content-visibility` are a deliberate user-directed extension
beyond Lynx parity (Lynx has no such property — see
`docs/style-assumptions.md`). The engine reads containment through
`CoreStyle::{containment, container_type, contain_intrinsic_width,
contain_intrinsic_height, skips_contents}`, which speak stylo's own computed
types directly — the `Contain` bit set
(`INLINE_SIZE`/`BLOCK_SIZE`/`SIZE`/`LAYOUT`/`PAINT`/`STYLE` effect bits),
`ContainerType` and `ContainIntrinsicSize` (all re-exported from
`crate::style`). The host derives these from computed style, and
`containment()`'s own default folds `content-visibility` and `container-type`
into the `contain` bits exactly as stylo's gecko-mode effective-containment
mapping does — `crate::style::effective_containment` is the one copy of that
fold, which `terminus` calls for its own non-layout containment questions (paint
clipping, stacking contexts, containing blocks).
[css-contain-3 §2.1](https://drafts.csswg.org/css-contain-3/#container-type):
`container-type: inline-size` applies layout, style and inline-size
containment, `size` applies layout, style and size containment, so a size
query container is contained *because* it is a query container, with no
`contain` declaration of its own. (Gecko's `adjust_for_contain` omits `LAYOUT`
there and reaches layout containment another way; this engine has only the one
bit and inserts what the spec text says.) Only the size and `LAYOUT` bits have
v1 box-layout effects:

- **Size containment** — **per axis**. The width is contained when
  `containment().contains(INLINE_SIZE)` and the height when it contains
  `BLOCK_SIZE`; `contain: size` (and `container-type: size`, and a skipping box)
  sets both, while `contain: inline-size` (and `container-type: inline-size`)
  sets the width alone. This engine is horizontal-writing-mode only, so inline
  is the width and block is the height, and no keyword sets the block axis by
  itself. In a **contained** axis every content-derived automatic size
  (`auto`, `min-/max-/fit-content`, and the Flexbox §4.5 automatic minimum) resolves **as if the box
  were empty**, substituting that axis's `contain-intrinsic-*` (or zero). An
  **uncontained** axis measures its contents the ordinary way — under
  `contain: inline-size` a box takes its substituted width and then its real
  contents' height, laid out into that width. The engine projects this through
  `style::containment::contained_axes`, which answers a per-axis
  `ContainedAxes`. Children are **still laid out** for Commit and still contribute
  scrollable overflow — only the box's *own* content-based sizing ignores them, so a parent probing
  a size-contained child already sees the substituted answer (enforced at the child's own sizing
  layer, not in parents). A leaf contained in **both** axes skips its measurer entirely; contained
  in one, it still measures — into the contained axis's substituted size — and the substitute then
  replaces what the measurement said about that axis. A natural aspect ratio is dropped as soon as
  *either* axis is contained: a ratio couples the axes, so from either end it is the bitmap sizing
  the contained one. An authored `aspect-ratio` is style rather than contents and survives. The
  skipped-contents path shares this sizing.
- **Layout containment** (`containment().contains(LAYOUT)`) — the box exports **no** baseline
  (`LayoutOutput::first_baseline` and `last_baseline` both `None` at each algorithm's output
  construction; Relative already exports none), and it **changes scrollable overflow**: with `overflow: visible`, a layout-contained
  box's descendant overflow is *ink* overflow ([css-contain-2 §3.3](https://drafts.csswg.org/css-contain-2/#containment-layout),
  item 3), so its `content_size` collapses to its own padding box; a scroll container instead keeps
  its interior union as its scroll range. This is applied at each algorithm's output construction by
  the `own_scrollable_overflow` helper. Each display mode is already its own formatting context and
  there is no margin collapsing yet, so IFC establishment is structural (a `debug_assert`/comment
  marks where collapsing would land). Together with `PAINT`, effective layout containment makes the
  box a **containing block for abs/fixed descendants** — a *host* contract, not engine topology: the
  host treats it like transform/filter/`will-change` in its positioned pass (see
  `PositionProperty::Fixed`). `PAINT` (clip + stacking context) and `STYLE` (counter/quote
  scoping) are carried for fidelity but have no v1 box-layout consumer — paint clipping and the
  stacking context are consumed by `terminus`'s `visual` module (paint order + hit testing), not by
  box layout; style containment remains a
  concern, and this engine has no counters/quotes. Effect bits are queried individually via
  `Contain::contains` (never the `CONTENT`/`STRICT` marker composites, which carry serialization
  marker bits).

**The `content_size` floor (css-overflow-3 §3.3).** A box's `content_size` is its scrollable overflow
rectangle in border-box coordinates: each algorithm accumulates its children's reach from zero and,
at its output construction (`own_scrollable_overflow`), takes the union with the box's own padding
box — the area's floor is "the scroll container's own padding box", so an empty box's `content_size`
ends at its padding box's far edge (`padding_box_end`), never inside its far border. A leaf's is its
measured contents plus the end padding, floored the same way. `terminus::link::scroll` subtracts the start
border to get the scrolling area from the scrollport's origin, so an empty bordered scroll container
has a scrolling area equal to its scrollport and no scroll range.

**Scrollable-overflow trapping (css-overflow-3 §3.3).** Orthogonally to containment, every **scroll
container** (any `overflow` axis other than `visible` — under the lynx stylo grammar that means
`hidden`) traps its interior scrollable overflow: it stores its own full `content_size` as its scroll
range, but contributes only its **border box** to an ancestor's `content_size`
([the child's scrollable-overflow rectangle is "clipped to their overflow clip edge if overflow is not
visible"](https://drafts.csswg.org/css-overflow-3/#scrollable)). Each algorithm's per-child
accumulation applies this through the `accumulate_scrollable_overflow` helper. This makes warm
incremental relayout (which refreshes only a boundary's *own* `content_size` in place) consistent with
a cold full relayout by construction: an ancestor never re-derives a value that includes a scroll
container's trapped interior.

**Item margin areas (css-overflow-3 §3.3).** A scroll container's scrollable overflow also takes in
"the margin areas of grid item and flex item boxes for which the box establishes a containing
block": each algorithm's in-flow accumulation passes the item's resolved right and bottom margins,
clamped at zero (the area is a union with the border box, so a negative margin adds nothing),
through `item_end_margin`, and the margin area is a third rectangle of the union beside the border
box and the item's own visible overflow. Flexbox, Grid and grid-lanes items (css-grid-3 calls them
grid items) qualify by the spec; Linear and Relative items do too, because web-core lays both out
as flex items (`display: linear` lowers to `display: flex`, and `display: relative` is dropped,
leaving the element's UA `display: flex`). Absolutely positioned children keep their border box.
A container that does not scroll adds no item margins, so they never reach an ancestor: the
section's "of a box" reads as any box, but no browser propagates them
([csswg-drafts#9194](https://github.com/w3c/csswg-drafts/issues/9194)), and the engine follows
the browsers. A start margin needs no term: it already moves the item's location.

**Skipped contents** (`content-visibility: hidden`, or `auto` while the box is
not *relevant to the user*): the box is sized purely from styles +
`contain-intrinsic` substitution, lays out **no** children, and on Commit
cleans the stale geometry/caches under it. It dispatches right after the
`display: none` (`Display::is_none`) check, and it is **two calls, not one**,
because the two halves stand in different relations to the cache:

- `compute_skipped_contents_size(&style, input)` is the size. It reads no
  child, so it is a pure function of this style and this input and goes
  **through `compute_cached_layout`** like every algorithm's output — which is
  what keeps a list of skipped rows from re-resolving a box model each, on
  every pass some sibling dirties.
- `hide_skipped_contents(tree, state, node, input)` is the `hide_subtree` call
  per child. It answers to the *box tree*, which can change while the input
  does not, so it runs on **every committing call, outside that cache**: a
  subtree re-populated under a box whose size came back from a hit would
  otherwise keep geometry no algorithm will ever revisit while the box skips.
  A measurement writes no durable geometry and hides nothing, which the
  function decides itself rather than leaving to its caller.

Composing the two is the host's, exactly as choosing the algorithm is (`terminus`'s
is in `crates/terminus/src/layout/host.rs`). Re-hiding an already-hidden child is
one state read — `hide_subtree` returns at its `is_hidden()` mark — so the
per-pass cost of a skipped box is its child count, not its box model.

Which boxes those are is the host's answer, not the engine's:
`CoreStyle::skips_contents` reads `content-visibility: hidden` off computed
style by default, and `terminus`'s `StyleView` overrides it to fold in the `auto`
relevance bit as well (`crates/terminus/src/layout/relevance.rs`). `containment()`
needs no override beside it — its own default already runs
`self.skips_contents()` through `effective_containment`, which is where a
skipped `auto` box gains `SIZE` and with it relayout-boundary status. The bit
is determined once per commit, by `Document::render`, against the region the
paint walk's culling admits (`crates/terminus/src/visual/relevance.rs`); a box no
rendering update has reached yet is undetermined and skips. From the engine's
side nothing about this is visible: it is one more style answer, and a flip is
an ordinary invalidation of the flipped node — which clears the cached skipped
size along with everything else, so a revealed box is re-run rather than
re-served.

**What that box is sized from is also the host's answer.** `contain-intrinsic-*`
reaches the engine only through `CoreStyle::{contain_intrinsic_width,
contain_intrinsic_height}`, and `contain_intrinsic_length` reads
`AutoLength(l)` as `l` and `AutoNone` as no explicit size — so the whole of
css-sizing-4 §5.2.1's **last remembered size** fits inside those two accessors,
and the engine needs no vocabulary for it. `terminus` overrides them
(`crates/terminus/src/layout/committed_box.rs`): it folds in
[csswg-drafts#8407](https://github.com/w3c/csswg-drafts/issues/8407)
(`content-visibility: auto` behaves as if `auto` were specified), and where the
result carries `auto` **and the box is currently skipping its contents** it
answers `Length(remembered)` instead. A `contain: size` box that is not
skipping therefore keeps its `<length>`, exactly as the spec's `auto` clause
is worded. The recording side is the host's too, and it lives in the same
place the algorithms do: after a **committing** run of `compute_layout`, on a
cache miss, for a box that has the keyword and does *not* have size
containment, `terminus` records that run's own content box (`size − padding −
border`, unrounded) into a slot-keyed side table on its tree arenas. That
exclusion is **per axis**, because containment is: under `contain: inline-size`
the height this run produced is the contents' own and is recorded, while the
width — the substituted estimate — leaves what the box last measured alone. The engine
neither stores nor knows about it; from here it is one more style answer that
happens to change between commits, and the relevance flip that starts a box
skipping is the same invalidation that stops the old cached size from being
served.

**A size query container's size is recorded at the same moment, by the same
call, for the cascade rather than for layout.** `cqw`/`cqh` are 1% of the
nearest ancestor size query container's content box
([css-contain-3 §2.1](https://drafts.csswg.org/css-contain-3/#container-type)),
which makes a *layout output* a *cascade input*. So one `committed_box::record`
per committing run computes that run's content box once and fills both halves
of one table entry: the remembered size above, and — for a box whose
`container_type()` is a size container type — both axes for `size`, the inline
one for `inline-size`, which is all Stylo ever reads of an inline-size
container. `TElement::query_container_size` answers from the second half. Every
record is staged and published by `Document::layout` under its exclusive
borrow, because unlike the relevance table this one is read by the *style*
traversal, which is parallel; the remembered half rides along, which is sound
because a box only ever reads back a size published by an earlier pass (a
skipping box is size-contained in both axes, so the run that reads its
remembered size can never be a run that records one).

**The run settles a `container-type: size` container inside itself**, so the
contents of one are never laid out at a size that is about to change. Both of
such a box's axes are contained, which means its content box is a function of
its own style and its layout input and of nothing below it — the same function
`compute_skipped_contents_size` is, and the same one each algorithm takes for a
contained axis. `run_layout` therefore has three phases rather than one: the box
phase stops at a container whose computed size disagrees with what is published
(`committed_box::container_estimate` at the entry of its committing run,
recording the size and laying no contents out); the restyle phase, between the
two shared borrows of the tree, publishes those sizes and marks and flushes the
readers under them; the relay phase lays the deferred subtrees out, before
anything is rounded. Nesting costs one iteration of that settling loop per
level, and its last iteration closes the interleave instead of capping it, so no
subtree is ever left unlaid.

`Document::layout`'s loop is what is left over, and it is still Gecko's
`UpdateContainerQueryStyles` after its reflow: a pass whose recorded sizes moved
marks, under each moved container, the **elements whose style resolved a
container unit** (`ComputedValueFlags::USES_CONTAINER_UNITS`; inherited
consequences ride Stylo's child cascade requirement) and lays out again, up to
`CONTAINER_PASSES` (4) times. Those marks are `RECASCADE_SELF`, read by the next
flush in the same call; only the cap iteration, whose marks wait for a later
flush and can meet an animation tick, falls back to the whole-subtree
`RESTYLE_SELF | RECASCADE_DESCENDANTS`. What reaches it is what the interleave
declines to predict: a `container-type: inline-size` box, whose block axis
answers to its contents, and a Lynx text element, whose paragraph algorithm
implements no size containment — plus, as a safety net, a prediction that
disagreed with its algorithm (a `debug_assert`, because the record after the
algorithm is what is published). Both loops converge because the axes a
container supplies are contained — its size cannot answer to its own
contents — and both are gated on the document having cascaded a style that
actually resolved a container unit, so a page with no query container pays one
enum test and one bit test per committing box.

**Box-less elements** (`display: contents`): the element generates no box
while its children keep generating theirs, in the nearest box ancestor's
formatting context ([CSS Display 3
§2.5](https://drafts.csswg.org/css-display/#valdef-display-contents)). This is
a **box-tree**, not a dispatch, question, so it is answered where the box tree
is read rather than in `compute_layout`, along exactly two lines:

- **Item collection reads `LayoutTree::flattened_children`**, which splices each
  such element's own children into the sequence, recursively, in its place.
  All four algorithms collect through it, so the flattened list is what
  `order`, document order, grid placement, `relative-id` lookup, linear
  weights, and out-of-flow paint ranking all see. `children` keeps meaning
  *source* children — hidden-subtree cleanup and the rounding walk must still
  reach every descendant — and the iterator hands back the style it read to
  classify each child, so item collection reads each child's style once, as
  before. `display: none` children are still yielded: hiding their stale
  geometry belongs to the algorithm that collected them.
- **Nothing about the element applies to layout.** It cannot be a containing
  block (`establishes_{fixed,absolute}_containing_block` return false whatever
  `position`/`transform`/`will-change` say), cannot be contained or skipped
  (`CoreStyle::containment` is empty and `skips_contents` false — whatever
  `content-visibility` computes to, including `auto`, whose relevance bit a
  box-less element never consults — so `is_relayout_boundary` is false and
  host ancestor walks pass straight through), and is never hoisted. Its own `LayoutSlot` is zeroed by the
  rounding tail's pre-node hook, which makes it a transparent zero-offset
  pass-through for the rounding walk and for
  `accumulated_unrounded_origin`, and reports an empty box to
  `Document::{rounded,unrounded}_layout` — matching CSSOM, where an element
  generating no fragments has no client rects.

Cache invalidation also walks through contents ancestors: their cache is
permanently empty, so it cannot be evidence that an earlier invalidation already
cleared the box parent. New `LayoutSlot`s start owing a rounding walk. A contents
wrapper is never run by a layout algorithm and may keep a zero box forever;
without that initial mark, inserting a new wrapper below an unchanged parent
would leave its children's rounded geometry at zero. The DOM regression covers
mutations, replacement and removal under nested contents wrappers in Flex and
Linear, including insertion of a fresh wrapper after an earlier layout.

`compute_layout` is therefore unreachable for one: the document element
blockifies in Stylo (`Display::equivalent_block_display`, CSS Display 3
§2.7), and no other path reaches a box-less node. A root `display: contents`
computes to `flex` under the fork's `lynx` grammar (lynx fork `9648159a6`),
where a browser gives `block`: `flex` is that grammar's block-level container,
so the root lays out exactly as a `display: flex` root
(`display_contents_root_blockifies_to_a_flex_container` in
`crates/terminus/tests/layout.rs`). No `lynx` path produces Stylo's internal
block/flow display, and `display_mode` panics on it rather than treating it as
a leaf. Inheritance is unaffected — it follows the DOM tree,
so a text child still reads its box-less parent's font/text values.

**The relayout-boundary theorem.** A box is a **relayout boundary** iff its
effective containment includes **both** `LAYOUT` **and** `SIZE` (i.e.
`contain: strict`, or a skipped `content-visibility` box) —
`invalidate::is_relayout_boundary`. Under those two together an internal
descendant mutation (a) cannot escape the box's formatting context and (b)
cannot change the box's own outer size, so no ancestor or sibling needs
re-laying-out and the box is a valid re-layout root — via
`compute_boundary_relayout` with its previous committed `LayoutInput` (see the
host relayout workflow below), because the boundary's *used* size may be
parent-imposed (stretch, flex, percentages) and must be re-derived from the
same input, not re-synthesized from `available_space`. **Critical
caveat — layout alone is not a boundary:** `contain: layout` (or `content`)
*without* size still lets the container's intrinsic size depend on its
contents, so an internal change can resize the container and reflow ancestors.
Only `+size` closes the upward path — and only *both* axes of it, so
`contain: inline-size` and `container-type: inline-size` are **not** boundaries
however much layout containment they carry: their block size still answers to
their contents. (A definite outer size can also close it,
but that is a per-`LayoutInput` property, not a style property, so the
predicate keys off style containment only.)

A **skipped box is that theorem's easiest case**, and `terminus`'s ancestor walk
parks on one exactly as it parks on `contain: strict`: re-running it is the
box model it already answered plus the hide sweep, its output is identical by
construction, and the sweep is the only thing that can answer a box-tree
change under it. What a skipped boundary does *not* do is relay the mutation
inward — its contents stay unlaid until it stops skipping — so parking it is
how the change reaches the only part of the subtree that is still observable:
the hidden geometry. A skipped box **with no committed input** (its size was
only ever probed) has nothing to re-run under, and the walk stops there
without scheduling anything: nothing above it can see the change either.

**The host relayout workflow.**
`invalidate::invalidate_for_relayout(tree, state, node, ancestors)` clears
the NodeId's cache, walks the host-supplied NodeId ancestor path (nearest
first — the engine has no parent links) clearing each cache, and **stops at
and returns** the first ancestor ID that is a relayout boundary (or the last
yielded ID = root). When the
returned root is a containment boundary (not the true tree root), the host
captures the boundary's previous committed `LayoutInput`
(`Cache::committed_input`) *before* the walk clears it and re-runs
`compute_boundary_relayout(tree, state, boundary, input)` — identical input + unchanged
style ⇒ identical outer size,
so only the interior re-arranges and the parent-owned frame stays valid
(`compute_root_layout` remains the entry for the true tree root). This only
ever `clear_layout_cache`s;
it never reads or weakens cache keys (the key stays every `LayoutInput` field
that decides geometry; the `Commit` goal's `content_independent` payload rides
in the committed entry beside that key, never in it). The style-damage →
host-action translation table (REPAINT /
stacking / overflow-only → no cache work; RELAYOUT → invalidate + re-run;
reconstruct/`display`/structural mutation → same but start from the mutated
node's parent) is rustdoc'd on `invalidate` (`crate::invalidate`); it names the
damage classes conceptually so the engine stays stylo-free. Their upstream
producer is `terminus`'s internal Stylo damage harvest; standalone records stay
inside crate unit tests.

## Performance architecture

Target: modern multi-core CPUs with wide SIMD, deep caches, and GPUs doing
the painting — layout's job is to never be the frame's bottleneck.

- **Static dispatch end-to-end** (above). The protocol's hot calls
  (`children`, style accessors, `compute_layout`) are all
  monomorphized; hosts should `#[inline]` their impls of the first two.
- **Cheap transient boundary; explicit durable records.** Geometry,
  `LayoutInput`, and `LayoutOutput` are small `Copy` structs (the `geometry`
  types are additionally `#[repr(C)]`; `LayoutInput` and `LayoutOutput` are
  not),
  passed by value; `Layout` is a larger non-`Copy`, non-`Clone` record moved
  into host storage and read by reference, so a whole-layout clone is not
  available. Values use `f32` throughout (GPU/SIMD native, halves
  cache traffic vs `f64`; Starlight/Yoga/Taffy all agree).
  No `NaN` sentinel games — unknowns are `Option<f32>`/enum variants, and
  boundary values must be finite (debug-asserted).
- **Document data is split by ownership and phase.** `TreeArenas` keeps the
  primary nodes, payloads, and Stylo traversal state together; the disjoint
  `DocumentLayoutState` slab keeps `LayoutSlot` plus the optional text-artifact
  pointer. This gives the engine an ordinary `&TreeArenas` /
  `&mut DocumentLayoutState` split, removes layout/text runtime borrow
  bookkeeping, and keeps recursive layout from touching mutation-heavy DOM
  payloads. The primary slab selects IDs and removal clears all four aligned
  slab entries before reuse. A live-node slot fast path avoids redundant
  occupancy checks after the tree has already proved the ID live.
- **Layout style views do not borrow Stylo state or bump refcounts.** During
  exclusive traversal, each element's preorder callback brackets style
  recalculation with a stale marker and a successful publication into the
  primary `Arc<ComputedValues>` that remains owned by its `ElementData`.
  The driver completion publishes the generation as layout-ready; traversal
  unwind and out-of-band mutation remain fail-closed per element.
  `StyleView` is two words (node + computed-style pointer);
  `TextStyleView` is one pointer to its parent's inherited values. Their
  `CoreStyle` implementations lend fields from that immutable style
  generation with no `ElementData` borrow check, `Arc` increment, or
  engine-side copy. The next exclusive traversal may replace the owning Arc,
  but cannot begin until layout has released its `&mut Document`. The
  `AtomicPtr` occupies the element variant's existing word; the 64-bit
  structural size guard keeps `Node<()>` at no more than 208 bytes (208 in
  debug builds, 200 in release builds because the fork's borrow-checking
  wrapper is debug-only).
  Grid intrinsic sizing may recursively probe an item, then re-fetches that
  item's style from this same published generation instead of cloning the
  style payload into its scratch record. A host that changes styles during a
  layout pass violates the immutable-style phase contract; if the refreshed
  value disagrees with the captured intrinsic variant, the Grid pass
  deliberately fails fast.
- **Shared setup, flat hot scratch.** Flex, Grid, Relative, and Linear reuse
  the same
  inline, statically-dispatched ordering and box-resolution helpers. Their
  temporary
  `ResolvedItemBox`/`ResolvedContainerBox` PODs eliminate duplicate sizing
  rules at the algorithm boundary, then each algorithm destructures item
  values into its own flat scratch record. Inner loops therefore retain
  direct field access without a shared trait, `dyn`, or nested algorithm
  state. Relative additionally resolves every id reference once into a compact
  ordered-item index; its positioning passes never hash or binary-search ids.
  The item resolver is force-inlined because release-IR inspection
  showed that ordinary inlining materialized a 216-byte return temporary;
  forced inlining lets scalar replacement remove that copy chain.
- **The measurement cache is the asymptotic mechanism.** Flex, Grid, two-pass
  Relative, and Linear sizing probe children under multiple constraints;
  uncached,
  nested containers go super-linear (the classic exponential blowup). The
  protocol bakes the fix in: `compute_cached_layout` around every
  generated-box dispatch, per-node slots (`cache::Cache`, embeddable, with two
  measurement slots inline, spilling to the heap up to
  `MEASURE_CACHE_LIMIT = 32`, plus one layout slot). Each entry packs its
  output into six `f32`s: the size, the content size, and two baseline slots
  that hold the first and the last baseline with their presence in the
  input's flag word. A `LayoutOutput` carries only the vertical position of
  each (`first_baseline`, `last_baseline`): a horizontal baseline belongs to
  vertical writing modes, which nothing here lays out. Shape-aware replacement is
  implemented; probe-trace validation and tuning remain L4 work. The key is
  **every `LayoutInput` field that decides geometry** — `goal` distinguishes
  side-effect-free measurements (including their requested axes) from geometry
  commits, `sizing_mode` controls whether content-size probes ignore the node's
  own size/min/max/aspect-ratio, `definite_dimensions` preserves percentage
  definiteness independently from decided geometry, and `parent_size` is the
  percentage basis. All change results, so dropping any of them from the key
  would alias distinct layouts; matching may coalesce entries only under
  provable equivalences (documented in the `cache` module). The one
  equivalence decided outside the cache is the basis itself:
  `compute_cached_layout` lays a box whose layout reads no percentage basis
  (`CoreStyle::reads_percentage_basis` — by default a percentage or
  anchor-relative size, min/max size, margin or padding; `terminus` adds
  every paragraph-establishing box, whose lines and atoms read the basis, and
  answers from a node bit its style harvest evaluates rather than per lookup)
  out against `parent_size: None`, so one entry answers every basis a parent
  hands it instead of one entry per basis. The answer is asked of the style
  only on a miss in an empty cache: each entry records it outside the key
  (`BASIS_FREE`/`BASIS_READ`), a lookup in a basis-free cache drops the
  request's basis, and a later miss reads the answer back — valid for as long
  as the entries are, since the styles it reads are layout inputs whose change
  clears the cache. The `Commit` goal's
  `content_independent` payload is the one field left out: it changes no
  result, so it is packed into the committed entry outside the key bits — two
  commits that differ only in it answer each other — and reads back whole
  through `LayoutSlot::committed_input`.
- **Incremental relayout is a host workflow the protocol supports, not a
  hidden engine mode.** On style/content/children change the host clears
  that node's cache and its ancestors' (dirty-path invalidation), then
  re-runs `compute_root_layout`: clean subtrees answer from their cache slot
  at the recursion boundary without being walked. The engine now ships the
  containment-aware machinery for this: `invalidate::invalidate_for_relayout`
  walks the host-supplied ancestor path and **stops at the nearest relayout
  boundary** (`contain: strict` / skipped `content-visibility`), returning
  the recommended re-layout root, so a dirty leaf inside a contained subtree
  never invalidates past the boundary. `terminus::link::layout` now drives this
  end-to-end: the crate-private `Document::invalidate_layout` funnel inlines
  the boundary-stopped ancestor walk (with real parent links, so no re-root
  return value is needed).
  Every `terminus` style harvest classifies internal `StyleDamage` into those calls
  during `Document::layout`, which re-runs each parked boundary
  via `compute_boundary_relayout` before the root pass. Because it re-runs from
  the document root, a boundary's interior
  is unreachable while the boundary's ancestors stay warm, so the in-place
  boundary re-run is what actually refreshes it (`compute_root_layout` from the
  warm root would answer from cache and never descend). Parked boundaries are
  deduplicated through an `O(1)` `FxHashSet` companion to the parked list, so a
  batch that parks `B` independent boundaries (a dirty leaf per contained row of
  a virtualized list) stays `O(B)`, not `O(B²)`.
- **The fused positioned + rounding tail is scoped to what changed, not the
  whole tree.** The parked-boundary re-runs and the root pass are
  cache-incremental, while hoisted out-of-flow anchoring and device-pixel
  rounding share one `round_layout_subtree_with` traversal. Its `pre_position`
  hook runs before each node is rounded, so positioning observes unrounded
  geometry without requiring a separate walk. `Document::layout` scopes that
  traversal: when nothing has been invalidated since the last pass and the
  viewport/scale are unchanged it **skips the whole pass** (an idle frame is
  `O(1)`, not an `O(N)` re-walk); when every pending change is confined to
  parked containment boundaries it runs the fused traversal **over each parked
  boundary's subtree**, re-snapping from the parent's accumulated unrounded
  origin byte-identically to a full re-round and leaving clean subtrees
  untouched. Every parked root is walked on its own, after the whole-tree
  walk too: the boxes between a parked root and the nearest box above it the
  pass wrote carry no rounding marks, since the root's invalidation stopped
  at the root, so neither the whole-tree walk nor an outer parked root's walk
  is sure to descend to it; a root a walk did reach answers at once, and
  where a box above it changed, that walk rounded the root's subtree a second
  time, to the same values. Only a change that reached the document root or
  a viewport/scale move adds the whole-tree traversal. The parked re-runs
  happen in every run for the same reason: the root pass answers a box whose
  cache stayed warm from that cache and never descends, so a parked root
  under such a box is laid out by nobody else. This keeps a single contained
  mutation `O(boundary subtree)` end-to-end.
- **Allocation strategy (current).** Algorithms use bounded transient `Vec`
  scratch. Relative deduplicates each item's at-most-eight dependencies in a
  fixed inline `u32` array, bypasses graph construction entirely when no
  sibling reference exists, builds reverse dependencies once as CSR offsets
  plus one flat edge vector, and reuses its count storage as the Kahn queue.
  A `u8` indegree sentinel and monotonic lowest-index cursor provide
  allocation-free linear-time cycle fallback after CSR construction. Grid
  expands borrowed tracks once and keeps contribution state in
  compact per-item/track vectors. Placement uses a packed `u64` occupancy
  matrix with collision jumps for ordinary grids, then switches to sorted
  row intervals above eight million cells so the §5.4 worst case does not
  eagerly allocate a roughly 50 MB rectangle. Nothing engine-side persists
  between calls.
  Benchmark-gated upgrades
  include stack-first storage or a bump arena threaded through *internal*
  recursion — deliberately **not** through the public protocol, where scratch
  lifetimes would infect every host trait signature. Either can be adopted
  without a protocol break.
- **Data-oriented inner loops.** Grid placement scans packed words rather
  than prior items; sparse locked-axis cursors use range-max updates, and
  track/contribution state stays in contiguous vectors. Profiles may justify
  further structure-of-arrays storage or explicit SIMD later; these remain
  engine-internal changes, invisible to the protocol.
- **Parallelism: designed, deferred, additive.** Immutable epoch data is
  naturally shareable, but layout recursion is inherently sequential and the
  single `&mut State` assumes a sequential layout pass — correct for v0
  (layout is rarely the bottleneck vs paint/style, and Yoga/Taffy/Starlight
  are all sequential). The planned extension is a **batched child-layout
  hook**: a defaulted `LayoutTree` method like
  `compute_layouts(&self, &mut State, requests)`
  that algorithms call at fan-out points (independent flex-item measure
  probes, grid item contributions); the default body is today's sequential
  loop, and a parallel host overrides it to shard sub-trees across its own
  pool with thread-safe slots (host storage, host threading policy — the
  engine stays thread-unaware). Adding a defaulted method is semver-minor,
  so this ships when profiles earn it, without a protocol break.
- **Flex, Grid, grid-lanes, Relative, and Linear benchmarks are landed;
  broader
  performance hardening remains.** The `divan` (CodSpeed-compatible) suite
  measures CSS-built documents through terminus's production host: styles are
  flushed outside the timed region, while measured calls enter through
  `Document::layout` and include the real `TreeArenas + DocumentLayoutState`
  protocol,
  per-node caches, positioned pass, and rounding. The Flex suite covers deep
  and wide trees, wrapping, weighted
  distribution, measurement, nested containers, and positioned children.
  The Grid suite covers scaled
  sparse/dense auto-placement, fixed/`fr` tracks, unique intrinsic span
  buckets, flex freeze thresholds, cold/warm nested grids, a root cache hit,
  and dirty-leaf ancestor invalidation. The grid-lanes suite (`grid_lanes`)
  covers fixed-length lanes, the `minmax(0, 1fr)` lanes at `fit-tolerance: 0`
  that a `<list list-type="waterfall">` would lower onto,
  `minmax(min-content, 1fr)` lanes whose items overflow their own boxes, mixed
  spans with a full-span item every eighth, and one dirty item in the middle
  of a waterfall — whose successors all have to be re-placed, because the lane
  each later item chooses follows its predecessors' sizes. It carries no
  text-bearing clones: the text path is already measured by the four
  algorithm suites and nothing about it is lanes-specific. The Relative suite
  covers independent
  items, reverse dependency chains, duplicate ids, adversarial disjoint
  cycles, one-pass versus two-pass solving, nested cold layout, warm
  descendants, root cache hits, and auto-width refinement. The refinement
  path preserves measurements for unchanged, definite fixed items, and for
  a basis-free auto-width item (no percentage basis read, no block-axis
  intrinsic keyword) whose margin box the definite content width still fits
  after it was measured at max-content or narrower than its available width,
  while percentage-dependent or newly double-anchored items remeasure. The
  Linear
  suite covers fixed stacks,
  weighted distribution and freeze paths, ordering, gravity matrices,
  measurement/stretch, and mixed hidden/absolute children. Each algorithm
  suite also has five text-bearing clones of its complex workloads (20 total)
  that enter through the same production document host and invoke the Parley
  measurer during box layout. The clones cover Flex owner/direction/alignment/
  distribution/wrapping matrices; Grid dense placement, intrinsic spans, flex
  track freezing, and nesting; Linear weighted freezing, positioned/hidden
  children, percentage intrinsic sizing, and cross gravity; and Relative
  wrap-width refinement, dependency chains/cycles, duplicate ids, and nesting.
  Five focused Flex shapes now also have their own Hughie-only benchmark target
  (`seldon_flex`): active growth, wrapping with gaps, grow and shrink freezing,
  and a balanced deep tree. The local Taffy/Yoga/Starlight comparison that
  selected those shapes is summarized in
  [`layout-engine-benchmark-study.md`](layout-engine-benchmark-study.md), but
  its external-engine harnesses and raw samples are deliberately not part of
  this repository. Equivalent cross-engine studies for capabilities outside
  the common Flex subset remain future work — not to copy those engines'
  designs, but to keep "high-performance" falsifiable.

### Workload model and optimization order

What `seldon` and its `terminus` host optimize for, settled on 2026-10-21
from Starlight (`lynx/core/renderer/starlight`), Yoga and taffy, and Blink
LayoutNG. The three agree on the shape of the work, and so does this engine:

- **Text measurement is the cost center.** Starlight treats the platform
  text measure as the one slow operation (it forces a final measure to avoid
  measuring twice and gives measure-function nodes a percentage-base veto
  hook); Yoga's three "old result still fits" cache relaxations exist only
  for leaf measure functions, whose output is monotone in the constraint;
  Blink reuses inline-formatting-context lines. Here the paragraph's three
  constraint memo and the `TextStore` play that role.
- **Updates re-enter at the root and are pruned by the per-node cache.**
  Starlight keeps up to eight constraint entries per node and a "subtree in
  sync" bit; Yoga eight measurements plus a dirty bit that stops at the
  first already-dirty ancestor; taffy nine shape slots. None has layout
  roots; Blink and WebKit do (containment, SVG roots, and fixed-size
  overflow-clipped boxes), and Blink additionally stops the dirty walk at an
  already-marked ancestor and never dirties a container from an out-of-flow
  child. Here: the measurement cache (one committed entry plus measurement
  slots), relayout boundaries at `contain: strict` and skipped contents,
  and `content_independent` in-place relayout.
- **The percentage basis is a veto, not a key.** Starlight refuses a hit
  when the node or any child reads a percent base; Yoga compares the owner
  size only on an axis the style resolves against; Blink carries a
  "depends on percentage block size" bit per fragment and per subtree. Here
  a box whose own box model reads no basis is cached against none (the
  harvested `BASIS_FREE` node bit, recorded in the cache entry so a lookup
  never asks the style).
- **Scroll never lays out; first screen is linear in boxes; a list is
  bounded by its bound window plus preload with estimated cell sizes.**

The order work is taken in, by how often a ReactLynx page hits each path:

1. **The update path.** One attribute, class or inline-style write on a
   leaf of a list page: the relayout must stop at the nearest fixed-size
   overflow-clipped scroll container (`scroll-view`, `list`), which is a
   layout root in Blink and WebKit and only a `contain: strict` boundary
   here today, and the dirty walk must stop at an already-marked ancestor
   without clearing every ancestor's cache again. Measured as the number of
   boxes recomputed per leaf change.
2. **Text.** A paragraph or replaced box measured at `MaxContent` with
   result `w` answers a later `Definite(a)` with `a >= w` (Yoga's
   relaxations, restricted to monotone leaves). Goal: at most one shaping
   per paragraph per axis per layout.
3. **First screen.** A subtree-level "depends on the percentage basis" bit
   so a parent with basis-free content normalizes too; a list's unbound
   cells never become boxes.

Deliberately not pursued, because the shapes are rare on Lynx pages or the
cost is high: sparse grids with large explicit line numbers, grid-lanes
spanning items (span-1 items are grouped per css-grid-3 §3.4.2), further
`display: relative` passes, and inline-formatting-context line reuse.
Benchmarks are read common path first; a delta on a rare shape is recorded,
not optimized for.

## Algorithms (Flex, Grid, grid lanes, Relative, and Linear implemented)

This pass structure documents the implemented L1 Flex and L2 Grid algorithms,
the CSS Grid Level 3 grid-lanes mode built on Grid's own machinery,
plus the implemented Relative L1 and first-class Linear algorithms.
Starlight's C++ mirrors the same spec steps
(`flex_layout_algorithm.h` literally cites "Algorithm-3"…"Algorithm-15";
`grid_layout_algorithm.h` uses the spec's track-sizing terms verbatim), so
following the spec text directly also keeps us structurally comparable to
the engine we're succeeding.

**Flexbox (L1)** — CSS Flexbox Level 1 §9, as passes:

1. **Setup** — collect in-flow children (skip non-generated
   `display: none` boxes), stable-sort by style `order`, resolve container
   axes from `flex_direction` × `direction` (rtl flips row axes).
2. **Available space & flex base sizes** (§9.2) — flex base + hypothetical
   main size per item; child measurement via `compute_layout` probes
   with `SizingMode::IgnoreSizeStyles`. `flex-basis: content` is the
   content's size (§9.2.3 step E, `max-content`), whatever the main size
   property says, except for an item with an `aspect-ratio` and a definite
   cross size — its own, or the one a single-line container with a
   definite cross size stretches it to (§9.8), which the probes are told is
   definite — whose basis and contributions are that cross size through the
   ratio (§9.2.3 step B). The probes and the cross-size measurements give
   the children the container's height as a percentage basis only when it
   is definite.
3. **Container main size and line breaking** (§9.2 step 4, §9.3) — single
   line for `NoWrap`, else greedy line-fill against main available size
   including `gap`. A container whose main size is not known takes its
   §9.9.1 intrinsic main size under a min-/max-content constraint, and under
   a definite one the fit-content size between those two (css-sizing-3
   §2.1: an absolutely positioned box that does not stretch,
   `fit-content`, an unstretched item), never the widest line broken at the
   available size; a wrapping container then breaks its lines again at that
   size. That clamp is the horizontal main axis's. A vertical main axis is
   the block axis, whose min-content size is its max-content size
   (css-sizing-3 §2.1), so a column container with an automatic height
   takes its content's height on one line under any constraint — its items
   laid out at their hypothetical main sizes, as Blink, Gecko and WebKit
   do, never the contributions below — and its §4.5 automatic minimum as a
   column item is that height too. A column `wrap` container with a
   definite `max-height` breaks its lines there instead and takes its
   longest line. The row container's intrinsic main sizes sum the items'
   §9.9.3 contributions: each starts
   from the item's own css-sizing-3 §5.2 contribution — its definite
   preferred main size, else its content size, as Chrome's row algorithm
   does where §9.9.3 takes the larger of the two — is capped by a definite
   flex basis when the item cannot grow and floored by it when it cannot
   shrink (a flex base size from the content does neither), and is clamped
   by the item's min/max main size, automatic minimum included. A
   contribution the content cannot move takes no probe, and a min-content
   one the fit-content clamp does not read is never measured.
4. **Resolving flexible lengths** (§9.7) — the freeze/unfreeze grow/shrink
   loop per line → target main sizes.
5. **Cross sizing** (§9.4) — hypothetical cross sizes (probes with known
   main size), line cross sizes, `align-content: stretch`. The container's
   own cross size is decided here, and with it its whole size: a
   measurement whose caller reads neither baseline returns that size now,
   before the second sizing pass an indefinite width runs and before the
   alignment steps below, whose results only a commit or a baseline reads.
6. **Main-axis alignment** (§9.5) — auto margins, then `justify-content`
   with `gap`.
7. **Cross-axis alignment** (§9.6) — auto margins, `align-self`,
   `align-content`. Baseline alignment (§8.3, §9.4 step 8, css-align-3 §9.3)
   forms two sharing groups per line of a row container, from the children's
   `first_baseline` and `last_baseline`: `baseline` items flush with the
   line's cross-start edge, `last baseline` items with its cross-end edge,
   which `wrap-reverse` exchanges (the browsers' reading; a group taller than
   its line overflows, with no implicit `safe`). An item with no baseline set
   gets one synthesized from its border box's bottom edge. A column
   container's items share none, and an item that shares no baseline takes
   css-align-3's fallback (`safe self-start` for `baseline`, `safe self-end`
   for `last baseline`), as an absolutely positioned child's static position
   does.
8. **Out-of-flow children** (§4.1) — compute each one's static position per
   §9.8 (sole-item alignment). `PositionProperty::Absolute` children are
   then sized/placed against the container's padding box from their insets
   (auto insets anchor to the static position); hoisted
   `PositionProperty::Fixed` children only get the static position recorded
   via the `LayoutSlot::static_position` field — their containing block's
   absolute pass finishes them (`LayoutTree::hoisted_children`), and lays
   out the boxes hoisted to this container in tree order among its own.
9. **Finalize** — per-child `LayoutSlot::unrounded` writes (only for
   `LayoutGoal::Commit`), container border-box size, `content_size`
   accumulation, container first and last baselines (§8.5: the startmost and
   endmost line — nearest the writing mode's start and end edges, which
   `wrap-reverse` exchanges between the logical first and last lines — read
   from the committed children, or from the measured ones under
   `LayoutGoal::Measure`, where an item the cross pass did not measure gives
   its border box's bottom edge unless the measurement carries
   `reads_last_baseline`, in which case the cross pass measures it).

The automatic minimum size (§4.5, `min-size: auto`) resolves inside steps
2/4, honoring stylo's `Overflow::is_scrollable`.

**Linear** — Starlight linear layout, as a first-class single-axis pipeline in
`crates/seldon`:

1. **Setup** — resolve the container box and axes, classify hidden,
   out-of-flow, and in-flow children, and stably apply non-zero `order`.
2. **Item sizing** — resolve each item's box model, preferred/min/max sizes,
   aspect ratio, intrinsic constraints, effective cross gravity, and auto
   margins through seldon's shared private box arithmetic.
3. **Weight distribution** — when the incoming main-axis constraint has a
   decided size, distribute remaining space among positive `linear-weight`
   items using the explicit positive `linear-weight-sum` denominator when
   present, with iterative min/max freezing and final child relayout. This is
   Starlight constraint-mode definiteness, intentionally distinct from
   `LayoutInput::definite_dimensions`: a Flex target may activate Linear
   weights/stretch while remaining indefinite as a descendant percentage
   basis under Flexbox §9.8.
4. **Container sizing** — use the definite content size or the final sum/max
   of item outer sizes, then apply padding, border, aspect ratio, and min/max
   clamps. Once an intrinsic inline size is known, a targeted pass re-resolves
   percentage-dependent box used values against the provisional content size
   before the container's own min/max clamp, but does not remeasure children
   or feed the new values back into the container/main total; this preserves
   Starlight's measured-once `UpdateContainerSize` behavior and call order.
   Dependency flags are Linear-owned: the shared box resolver returns only
   resolved values, and one item-local bit refreshes the margin and padding
   of an item whose margin or padding depends on the newly available inline
   basis.
   Preferred and min/max sizes remain measured-once; after item sizing they
   have no downstream consumer, so re-resolving them would be a dead update.
5. **Alignment** — derive main-axis gravity from `justify-content` (the
   legacy `linear-gravity` channel) and cross-axis gravity from
   `align-self`/`align-items` (the legacy layout/cross-gravity channels;
   `fill-*` semantics ride `stretch`), including RTL/reverse axes and
   cross-axis auto margins.
6. **Commit and baseline** — lay out in-flow children with their final known
   dimensions, apply relative insets, store parent-relative layouts, and
   export horizontal/vertical-container first baselines. Starlight has no
   last baseline, so Linear exports none.
7. **Out-of-flow children** — derive linear-aware static positions, lay out
   parent-contained absolute children against the padding box, and record
   hoisted static positions for the later host fixed-position pass.
8. **Measure-only path** — return sizes and baselines without durable child
   writes, retaining the same `LayoutInput`/cache semantics as flexbox.

Like Flex and Grid, this is a generic seldon algorithm over
`LayoutTree`, a separately borrowed mutable state, and NodeIds, with Linear
style-view bounds speaking stylo computed values; the concrete `terminus` host
dispatches to it.

**Grid (L2)** — CSS Grid Level 2 (minus subgrid), as a pipeline:

1. **Explicit grid resolution** (§7.2–7.5) — expand `GridTemplateComponent`
   lists into concrete track vectors in algorithm scratch; solve
   `repeat(auto-fill/auto-fit)` against preferred/max/min content-box
   constraints, including percentage gutters and `auto-fit` collapse.
2. **Placement** (§8) — resolve `Line<GridPlacement>` per item
   (start/end/span conflict rules §8.3.1), auto-placement in
   `grid_auto_flow` order with the sparse/dense cursor (§8.5), implicit
   tracks from `grid-auto-rows`/`-columns` (cycled, §7.6), `auto-fit`
   empty-track collapse.
3. **Track sizing** (§12.3, run per axis — columns then rows) — the
   intrinsic track-sizing algorithm: initialize base/growth-limit, apply
   baseline shims, distribute item contributions in span order (including
   infinitely-growable and non-affected-track phases), maximize tracks,
   expand `fr` (§12.7), and stretch `auto` tracks. A bounded cross-axis
   feedback pass detects contribution changes after row sizing, re-measuring
   only the items whose min-content width can read the sized rows
   (`column_feedback_reads_rows`). While
   columns are initially sized, only rows with definite max track sizing
   functions provide finite block-axis space; other rows are infinite per
   §12.1. This per-run columns→rows correction is independent of the outer
   Grid layout phases: cyclic percentages are `auto` while finding an
   intrinsic container size, then resolve against that resulting size in a
   final Grid sizing run. That run happens only when it can change the tracks
   (`DefiniteRerun::moves_axis`): no provisional run sized the tracks at the
   decided width, the gutter moved, or on some axis the percentage basis
   moved and a track breadth, `fit-content()` limit, item `fit-content()`
   size or (rows) a distributing `align-content` reads it, or the available
   space moved from a min-content constraint, or from a max-content one
   where the final size is not the tracks' used size (a `min-height`
   stretching `auto` rows, a `max-height`, size containment), a flexible
   track's factor is below 1, an `auto` minimum sits under a `min-content`
   maximum, or an item spans several tracks none of them flexible.
   Otherwise the run would repeat the provisional one up to float rounding,
   and is skipped. An item whose geometry reads no percentage basis and
   carries no intrinsic keyword (`GridItem::basis_free`) keeps its resolved
   geometry across every refresh.
   The space the tracks are sized against is §12.1's available grid space,
   which has two cases only: the container's definite size, or the min- or
   max-content constraint it is measured under. A container whose size is
   not known under a definite available size — an absolutely positioned box
   that does not stretch, `fit-content`, an unstretched flex or grid item —
   is therefore sized before its tracks are (`ContainerPrologue`): its block
   size is max-content (rows sized under a max-content constraint, so `1fr`
   rows do not fill the available height), and its inline size is
   css-sizing-3 §5.2.2's fit-content size, `min(max-content,
   max(min-content, stretch-fit))`, from one track-sizing run under a
   max-content constraint plus one under a min-content constraint only when
   the max-content size overflows the stretch-fit size. The tracks are then
   sized at that width as at any other; the run that decides the block size
   is skipped when the block size is already known. A container whose size
   is known runs no intrinsic pass of its own. An unstretched item lays out
   with its area as its definite available space (§6.2: it is sized as
   `fit-content` within it), never under a max-content constraint.
4. **Alignment** (CSS Align) — `align/justify-content` position tracks with
   `gap`; `align/justify-self` place items in their areas; `Rtl` flips the
   inline axis.
5. **Item layout & finalize** — final child layout at known area sizes,
   baseline sharing along rows (a `baseline` item in the row its area starts
   in, flush with the row's start; a `last baseline` item in the row its
   area ends in, flush with the row's end), abs-pos boxes against the grid
   area their placement names (css-grid-2 §10.1: a child, whose static
   position is also aligned in that area per css-position-3 §3.5.3, and a
   descendant hoisted to the grid), `LayoutSlot::unrounded` writes, container size,
   `content_size`, and the container's first and last baselines (css-grid-1
   §10.6). Baselines are horizontal, so `justify-self` baseline values share
   nothing and take their fallbacks.

Subgrid, named lines/areas and fragmentation stay out
of Grid's scope. The masonry model is **not** out of scope any more: it landed
on 2026-09-18 as CSS Grid Level 3 `display: grid-lanes`, its own entry point
beside `compute_grid_layout` (see below). Lynx's own
`staggered_grid_layout_algorithm.cc` is a different thing and stays out —
it is `display: linear` plus a `column-count` attribute narrowing the
cross-axis constraint for measurement, not a placement algorithm
(`lynx/core/renderer/starlight/layout/layout_object.cc:711-718`).

**Grid lanes (css-grid-3)** — `display: grid-lanes`, as a pipeline. One axis
carries the tracks (the **grid axis**); items stack along the other (the
**stacking axis**), each landing at the running end of the shortest lane its
span can occupy. The module is `src/compute/grid/lanes.rs`, under
`compute/grid/` rather than beside it, because the grid axis reuses regular
Grid's template expansion, line resolution, §12 track sizing, item resolution
and alignment helpers verbatim — only placement, stacking and the container's
stacking-axis size are Level 3's own. Its style bound is
`GridLanesStyle: GridStyle`, which adds `fit_tolerance` and the element's
computed `font_size`.

1. **Orientation** (§2.3) — with the orientation property still unspecified,
   only its initial `normal` behavior exists: the block axis carries the
   tracks exactly when `grid-template-columns` is `none` and
   `grid-template-rows` is not. `grid-auto-flow`'s `row`/`column` are ignored.
2. **Explicit grid + placement resolution** (§3.3.1) — expand the grid
   axis's template through Grid's own `expand_template`, resolve each item's
   grid-axis placement longhands only (the stacking axis has no lines of its
   own), grow the implicit grid until the largest auto-placed span fits, and
   decide `auto-fit` occupancy up front: because placement runs *after*
   sizing, occupancy is a heuristic — every track a definite-position item
   covers, plus the first still-unoccupied tracks up to the total auto-placed
   span; every other `auto-fit` track collapses and nothing may be placed
   across it.
3. **Grid-axis track sizing** (§3.4, Grid §12) — run Grid's track-sizing
   algorithm once over the grid axis with the stacking axis passed as
   indefinite. A definite-position item contributes at its own span; an
   auto-placed item is assumed to sit at every start position its span fits
   and contributes once per position. The span-1 items are grouped as
   §3.4.2's virtual items are: `sizing::LaneSizingItems` measures each one
   once, in place, and gives track sizing one aggregate entry per
   track, standing for the definite-position items placed there and every
   auto-placed one, whose contributions are the maxima of its members'
   (`GroupMaxima`). A contribution depends on the track only through the
   automatic minimum and the fixed-maximum clamp, so the aggregate keeps a
   minimum in three parts (the members it never applies to; the
   content-based minimum capped by each member's own maximum; the members'
   contribution where it does not apply) and applies the track's test and
   clamp per track. Every step that reads a span-1 contribution takes a
   maximum through monotone float operations, so the tracks come out bit for
   bit as with one clone per item and position — which a debug build checks
   after every grid-axis run by sizing the clones too. An item spanning
   several tracks is still cloned per candidate position: spreading its
   contribution over the tracks (§12.5.1) is not shown to commute with the
   maximum in floating point. The entries are built only when track sizing
   reads its item list at all — the predicate is `size_tracks`'s own
   `track_sizing_reads_items`, borrowed rather than restated, and it holds
   whenever some track is intrinsic or flexible — so an all-fixed-length grid
   axis builds none of them. Track sizing reads its items through
   `sizing::SizingItems`, which Grid's own item slice implements as before.
   The axis is re-sized
   once under its now-definite basis whenever that basis was missing or the
   gutter it feeds came out at a different value. Its available grid space
   follows regular Grid's rule (§12.1): with no size of its own under a
   definite available size, a grid axis down the columns takes the
   fit-content width from a max-content run (and a min-content one only on
   overflow) in place of the run at the stretch-fit size, and a grid axis
   across the rows is sized under a max-content constraint. The stacking
   axis stays content-driven.
4. **Placement and stacking** (§4.4 steps 1–3, §6.1) — in order-modified
   document order: choose the lane whose spanned tracks have the smallest
   maximum running position, counting everything within the `fit-tolerance`
   threshold of that minimum as equally short and resolving that tie in favour
   of the first such lane at or after the auto-placement cursor (§4.2); lay
   the item out against a containing block that is its spanned tracks in the
   grid axis and the container's content box in the stacking axis (§4.4.1:
   percentages resolve against it where it is definite, but nothing stretches
   an item along it); then advance every lane it
   covers to its margin-box end plus the stacking gutter. A definite position
   is used as-is and leaves the cursor alone. `dense` backfilling (step 4) is
   not implemented, so the pass is strictly sparse. A percentage stacking
   gutter against an indefinite stacking size is cyclic: the first pass only
   measures, so no child is ever committed twice.
5. **Container size, alignment and baseline** (§5, §6.3, §6.5) — the stacking
   range is the endmost outer edge any item reached; the stacking axis has one
   alignment subject, so content distribution collapses to a single offset and
   the distributed values take their fallback alignment. The first baseline
   comes from the items that open a track (§6.5) — the highest one among them
   with lanes down the columns, the first track's with lanes across the rows,
   and none synthesised for an item that has none — and the last baseline
   from the items that close one: the lowest last baseline among them, or
   the last track's last item's. §6.4 stacking-axis self-alignment and
   baseline alignment/sharing in either axis are not implemented, so a
   `baseline` self-alignment falls back to `start`, and `last baseline` to
   `end`, before anything reads them.
6. **Finalize** — `LayoutSlot::unrounded` writes, hidden-subtree cleanup, and
   the shared absolute pass. §8 gives the stacking axis exactly two lines, the
   range's own edges, so grid-aligned absolute positioning resolves against a
   one-track set spanning it, and negative line numbers count back from each
   axis's own explicit end.

`inline-grid-lanes`, §3.1.1's intrinsic `repeat(auto-fill, auto)`, subgrid and
fragmentation are out of scope; the grammar side of that list is recorded in
[`style-assumptions.md`](style-assumptions.md) §24.

**Starlight Relative (L1)** — the non-CSS id-constrained formatting context:

1. **Setup** — resolve the container box, exclude hidden and out-of-flow
   children, stable-sort relative items by `order`, build a last-wins id map,
   and resolve each physical alignment/adjacency reference once.
2. **Dependency ordering** — deduplicate at most four dependencies per axis
   (eight combined), build CSR reverse edges, then run deterministic Kahn
   traversal; a monotonic lowest-index fallback breaks cycles in linear time.
3. **One-pass mode** — walk one combined order, measure each item under the
   currently resolved horizontal/vertical sides, position both margin-edge
   pairs, and grow wrap-content bounds.
4. **Two-pass mode** — measure initial parent constraints, position separate
   horizontal/vertical orders, selectively remeasure tightened one- or double-sided
   constraints, resolve wrap width and cyclic percentages, then resolve height
   and recompute final positions against both final content extents.
5. **Finalize** — commit border-box locations from the content origin plus
   margin-edge positions, apply CSS relative inset offsets visually, and use
   the common absolute/hoisted passes. Relative containers export no baseline.

## Testing strategy

- **L0/L1/L2/L2R (landed):** `tests/protocol.rs` — a complete mock host
  implementing `LayoutTree` over an immutable tree/style value and a
  separately borrowed plain mutable state; proves the protocol needs neither
  `dyn` nor runtime borrow wrappers, stores and serves stylo computed values
  directly (no calc callback — stylo
  `LengthPercentage` self-resolves), and exercises the borrowed track-list
  accessors and all shared machinery entry points.
  `tests/support` is the shared real-protocol host for
  Flex, Linear, Relative, and cross-algorithm Grid coverage; Grid additionally
  keeps a local host whose borrowed track lists are real stylo
  `GridTemplateComponent` values, including `repeat()` groups.
  `tests/flexbox.rs` covers grow/shrink/freeze, basis and percentages, wrapping
  and gaps, axes and alignment, auto margins, measurement,
  baselines, and absolute/hoisted positioning. Leaf
  unit tests additionally cover non-`Clone` borrowed GAT results, separate
  probe/commit artifacts, committed box-cache hits, and coordinated
  invalidation. `tests/grid.rs` covers numeric placement, sparse/dense and
  row/column auto-flow, implicit/automatic tracks, intrinsic spanning
  contributions, fixed/intrinsic/`fr`/fit-content/minmax tracks, spans,
  alignment, RTL, baselines, measurement, nested layout, and
  absolute/hoisted behavior.
  Private unit tests pin placement bit ranges, clamping, repeat expansion, and
  track cycling. `tests/grid_lanes.rs` covers orientation, lane choice and the
  auto-placement cursor under every `fit-tolerance` form, auto-placed and
  definite spans, implicit tracks in both directions, gutters including the
  cyclic percentage stacking gutter, order-modified document order, hidden and
  out-of-flow children, grid-line-relative absolutes, intrinsic/flexible/
  percentage/`auto-fill`/`auto-fit` tracks, stacking-axis intrinsic keywords,
  containment, measurement, content distribution, self-alignment, auto and
  negative margins, RTL, row lanes, baselines, and per-axis commit
  independence. `tests/relative.rs` covers every physical reference family,
  duplicate/reserved ids, both solver modes, cycles, intrinsic and percentage
  sizing, parent min/max feedback, selective wrap-width remeasurement,
  measurement, nested layout, and absolute/hoisted behavior.
  `tests/linear.rs` covers orientation and gravity, weight/sum/freeze, order,
  intrinsic/minmax sizing, measurement, baselines, auto
  margins, absolute/hoisted behavior, and Flex/Grid composition.
  Codecov reports `seldon`'s line coverage as its own component on every
  pull request, with test and benchmark source excluded from the metric
  (`codecov.yml`); CI itself enforces no threshold.
- **Behavior/performance hardening:** each algorithm has an engine-native
  behavior suite and a CodSpeed-compatible production-host benchmark target.
  Tests use exact
  geometry, used-edge, baseline, measurement-trace, static-position, layout
  order, or cache-result oracles; repository-text inventories and
  source-migration cardinality guards are intentionally excluded. Browser
  geometry goldens and differential fuzzing against Taffy on the shared
  feature subset remain planned.
- **Positioning boundary:** engine tests cover hoisted
  `PositionProperty::Fixed`
  static-position export and the common `compute_absolute_layout` completion
  pass. CSS Fixed root lowering, Sticky/list/component metadata, and anonymous
  text-item generation remain host/integration responsibilities and are not
  seldon behavior contracts.
- **Remaining Lynx integration:** runtime-level view/device policy, the
  `<list>` component surface (nothing of it is built — see
  [`tracking/components.md`](tracking/components.md)), and
  mixed-runtime parity remain future work; the integration layer's final
  module or crate placement has not been established.

## Milestones

- **L0 — contracts + skeleton** *(complete)*: traits, value types, IO,
  cache semantics, machinery entry-point contracts, and conformance mock.
- **L1 — flexbox** *(complete)*: `compute_flexbox_layout` per the plan above,
  plus the shared machinery it exercises: leaf boxing, hidden-subtree
  cleanup, cache matching policy, root entry, the positioned pass
  (`compute_absolute_layout`), and device-pixel rounding. Engine-native Flex
  fixtures and benchmarks are landed; browser goldens and differential
  fuzzing remain parity/performance hardening.
- **L2 — grid** *(complete)*: `compute_grid_layout`, `auto-fill`/`auto-fit`,
  dense packing, first- and last-baseline alignment along rows, and direct-child
  grid-area-relative absolute positioning.
- **L2M — grid lanes** *(complete, 2026-09-18)*: `compute_grid_lanes_layout`
  on Grid's own template/line/track-sizing machinery, the `GridLanesStyle`
  bound, `fit-tolerance` and the auto-placement cursor, the stacking pass and
  its content distribution, grid-line-relative absolutes against a two-line
  stacking axis, and the `terminus` dispatch arm. A W3C extension beyond Lynx
  parity ([`style-assumptions.md`](style-assumptions.md) §24), not a Lynx
  feature — do not add the not-implemented parts without a user decision.
- **L2R — Starlight relative** *(complete)*: the relative style protocol,
  the one-pass combined and two-pass per-axis dependency solvers,
  intrinsic/percentage remeasurement, deterministic cycles, out-of-flow
  handling, engine-native conformance fixtures, and terminus-hosted CodSpeed
  benchmarks.
- **L3 — Starlight modes + runtime integration** *(partial)*: the Lynx-linear
  value and style-view protocol, generic `compute_linear_layout` algorithm,
  unconditional Parley text measurement core, and CSS-containment machinery
  (size/layout containment, `content-visibility` skipped contents, the
  relayout-boundary predicate, and `invalidate_for_relayout`) are complete in
  `seldon`; `terminus` internally harvests per-node `StyleDamage` and owns the
  `effective_containment` fold as its style-to-layout seam (both kept internal —
  no runtime adapter forwards or re-exports it), and its `layout` module
  now **closes** the damage→layout loop: every style harvest consumes
  relayout-class `StyleDamage` through boundary-stopped
  crate-private invalidation, and `Document::layout` re-runs each parked
  `contain: strict` or skipped boundary via `compute_boundary_relayout` — entirely
  engine-internal, with no runtime adapter involved. The concrete host also
  includes `LayoutTree` on immutable `TreeArenas`, separate
  `DocumentLayoutState`, NodeId display dispatch, fixed positioning,
  post-flush computed-style views, W3C text style lowering, and lazily boxed
  document/per-node text state. Remaining L3 work is legacy Lynx spelling/attribute lowering,
  element-backed raw text and truncation, view metrics/`rpx`, and the
  component surfaces — the `<list>` one now has its layout mode in
  `grid-lanes` and needs the host half. No separate text crate is planned.
- **L4 — performance**: probe-trace-tuned cache slots, SoA scratch, arena
  exploration, the batched-children parallel hook if profiles justify it.
- **L5 — parity hardening**: WPT-derived flex/grid suites, web-core
  side-by-side fixtures, fuzzing.

## Open follow-ups (tracked, non-blocking)

- Percentage-height resolution quirks: does Starlight resolve `%` heights
  against indefinite parents anywhere CSS wouldn't? Needs a
  `lynx-behavior-researcher` pass before parity hardening closes this
  edge-case surface.
- Expand `aspect-ratio` parity coverage across `min/max`, stretch, and
  intrinsic keywords.
- Whether Lynx's legacy `grid-*-span` properties need adapter-side lowering
  beyond `span N` placement (tracking doc says they're superseded aliases).
- Crate name availability on crates.io (`seldon`) — moot while the
  crate depends on the vendored stylo fork (not publishable as-is); recheck
  only if a publishable stylo dependency ever materializes. The protocol
  doesn't depend on the name.
- **Deeper hot-path allocation/atomic trims (benchmark-gated).** The
  containment-scoped positioned + rounding tail and the idle-frame skip cover
  the asymptotic end-to-end cost; the remaining items are constant-factor and
  should land only behind a profile that shows them:
  - The incremental rounding tail still visits every hoisted node a parked
    subtree's marks lead to, to decide whether its containing block ran;
    the registry could answer that directly. Similarly, an already-hidden subtree is still
    re-zeroed inside a boundary re-run rather than only on the visible↔hidden
    transition.
  - The rounding, hide-subtree, and positioned walks are recursive, so a
    pathologically deep single subtree still carries stack-depth risk; an
    explicit worklist would remove it (systemic and pre-existing, not
    containment-specific).
  - The flush's zero-alloc damage sink still seeds its spine walk from a
    one-element `Vec`; a reusable scratch stack would make a clean flush truly
    allocation-free.
