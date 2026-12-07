# Layout benchmarks

All layout suites are linked into one `seldon_benches` Cargo benchmark target
(`benches/seldon_benches.rs`) so fat-LTO benchmark builds link `seldon` once.
Each layout algorithm has one benchmark module and one scenario module:

- `flexbox.rs` → `scenarios/flexbox.rs`
- `grid.rs` → `scenarios/grid.rs`
- `grid_lanes.rs` → `scenarios/grid_lanes.rs`
- `linear.rs` → `scenarios/linear.rs`
- `relative.rs` → `scenarios/relative.rs`

`text.rs` measures the Parley-backed text core directly; its committed box
cache workload also uses the shared production host.

`text_block.rs` measures the standalone Lynx text-block path
(`seldon::text::block`) through its public API only — no terminus involvement.
Its scenarios are lifted from the reference suites (the
`lynx-stack` web-elements x-text fixtures and e2e cases, and the paragraph
benchmarks the native repo vendors from libtxt), split into the module's
cost tiers: cold build+layout, retained re-break at an alternating width,
the steady-state no-op, truncating layouts (dots, inline-truncation content,
maxlength), the `set_box_size` measure/align round trip, and a
thousand-style-run fragmentation case.

`grid_lanes.rs` covers the two sizing paths `display: grid-lanes` can take and
the stacking pass over them: fixed-length lanes, where no track consults its
items and the pass materialises no per-candidate-position sizing item;
`minmax(0, 1fr)` lanes at `fit-tolerance: 0` — the shape the Lynx
`<list list-type="waterfall">` component lowers onto — and
`minmax(min-content, 1fr)` lanes with overflowing items, both of which do
materialise them; mixed spans with a full-span item every eighth, which levels
every lane; and one dirty item in the middle of a waterfall, whose successors
all have to be re-placed. It carries no text-bearing clones: the text path is
already measured by the four algorithm suites, and nothing about it is
lanes-specific.

`relayout.rs` times warm relayouts instead of cold ones: each iteration
changes one container's width and lays the page out again, so every box below
it is re-laid out under a new constraint with its content unchanged.
`paragraph_column_resize` holds 200 paragraphs of both kinds, some with inline
boxes and atoms; `hoisted_boxes_resize` holds 4 or 64 absolute boxes hoisted
to a positioned column past their own non-positioned rows.

The box-layout targets also include 20 text-bearing production-host workloads:
five clones of existing complex scenarios per algorithm. Flex clones its five
owner/direction/alignment/distribution/wrapping matrices. Grid clones dense
hole backfill, intrinsic spanning, unique span buckets, flexible-track freeze
thresholds, and nested grids. Linear clones weighted freezing, mixed
hidden/absolute children, dense percentage padding, percentage min/max, and
cross-gravity matrices. Relative clones wrap-width refinement, reverse chains,
disjoint cycles, duplicate IDs, and nested relative containers.

All box-layout scenarios build real `terminus::link::Document` trees with CSS styles.
The shared `support::LayoutFixture` resolves those styles outside the timed
region, then measured calls enter through `Document::layout`.
Consequently the timed path includes terminus's production `&Node` host,
per-node layout caches, positioned pass, and device-pixel rounding. There is
no benchmark-only `LayoutNode`, style view, node arena, or parallel tree.
Text-bearing scenarios additionally create real DOM text nodes, register the
deterministic embedded Ahem font, and inherit computed font styles from their
parent boxes. Each text leaf is a `text` element, defined as a Lynx text
element, holding one text node; a text node lays out only inside a paragraph, so
`LayoutFixture::prepare` asserts that every rendered text leaf measured its
text. They run through the document's concrete Parley path: one shared
text context per document and retained artifacts per text node. Shaping,
rebreaking, baseline propagation, and box layout therefore share the same
timed layout call.

`relative`'s `disjoint_cycles_with_loose_text_cold` puts the same text directly
in a `display: flex` leaf instead. There it is loose text, which terminus wraps in a
CSS anonymous block box (`terminus::tree::anonymous`) laid out as a flex item, so the
benchmark times the anonymous-box path. Its setup asserts that every rendered
leaf boxed its text.

Benchmarks measure representative layout and cache workloads. They do not
prove correctness or compatibility. Exact geometry, measurement traces,
baselines, static positions, and cache results belong in the engine-native
integration tests under `tests/` and the terminus wiring tests.

Every measured closure is statically batched so its fastest walltime sample
stays in the millisecond range on the macOS CodSpeed runner. Divan counters
record the number of logical layouts, text measurements, or cache lookups in
the batch, preserving throughput reporting. Cold workloads use independent
fixtures within a batch; warm-cache workloads restore their intended cache
state between logical operations instead of accidentally becoming a different
cache-hit benchmark.

## Standalone Hughie Flex cases

`seldon_flex.rs` is a separate module inside `seldon_benches` containing five
focused Hughie workloads: `wide_active_grow`, `wide_wrap_gap`,
`wide_grow_freeze`, `wide_shrink_freeze`, and `balanced_deep`. It is
intentionally not folded into the broader `flexbox` module, so the five-case
signal can be selected and tracked independently:

```sh
cargo bench -p seldon --bench seldon_benches -- seldon_flex
```

Each case contains exactly 4,095 nodes including the root and uses only the
existing production-host `LayoutFixture`. CSS resolution, tree construction,
the preparation layout, and explicit cache invalidation happen while Divan is
creating the input. The measured closure calls `Document::layout` once on the
fully invalidated Hughie tree and includes the production host, layout caches,
positioned pass, and pixel rounding.

These cases are Hughie regression benchmarks, not a cross-engine runner. They
contain no dependency, adapter, geometry oracle, CSV format, or execution path
for Taffy, Yoga, Starlight, or any other layout engine. The conclusions from
the one-off local comparison that motivated their shapes are retained in
[`docs/layout-engine-benchmark-study.md`](../../../docs/layout-engine-benchmark-study.md).
