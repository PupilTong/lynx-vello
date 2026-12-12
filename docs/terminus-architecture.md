# `crates/terminus` architecture

`crates/terminus` is the generic W3C-DOM-subset document tree and
standards-oriented CSS computation core the Lynx runtime layers sit on.
`docs/terminus-link-api.md` is the authoritative normal-build versus test-feature
API boundary; this file is the internals, moved out of `AGENTS.md`;
`crates/terminus/AGENTS.md` keeps the charter and the rulings an agent needs before
touching the crate.

## Tree, arenas and identity

It owns a fixed-address `TreeArenas<T>`, held through a raw pointer
(`ArenaBox`) that every node carries a copy of and every borrow of the arena
set is derived from, containing one `Slab<Node<T>>`
(slot zero is the real DOM Document node and carries its node-visible style
context; later slots are element/text nodes). The embedder's `T` payload rides
in its node (`None` for the nodes nobody hands out), and so do the flags that
mark a `::backdrop` box's node and an anonymous box's, so there is no second
slab to keep in lockstep. A separate inline `DocumentLayoutState` owns the
layout state of the nodes that lay out: a four-byte-per-key index into a dense
entry vector, filed on a node's first layout write, so a node that is never
laid out allocates no entry and a text node — which `LayoutTree::children`
leaves out, so the engine never writes a box for it — never does. `Document::layout`/`render` size the
index to the arena's slot bound in one resize, and a covered key with no entry
reads as "never laid out" (an empty layout cache). Before any entry is filed
they reserve the entry vector for exactly the live elements, so a page that
commits once reserves nothing for growth, and the reservation `render` makes
before its style flush and the one `layout` makes after it are both exact.
Once entries exist, a commit whose live elements exceed the capacity reserves
the live elements and a quarter more: a later commit that adds fewer elements
than that quarter does not move the vector, and a page that keeps growing
regrows it by a quarter, not by doubling.

Identity and storage share one slab (`tree/arena.rs`): a `NodeId` is one
53-bit value, the node's slab key in the low 32 bits and a 21-bit generation
above them, so it fits a JavaScript safe integer and `NodeId::from_bits`
rejects anything wider. A freed key is reused with the next generation, and a
lookup compares the stored node's whole id, so a stale id resolves to nothing
rather than to a stranger. A key whose generations are used up is retired:
`retire_key` files a placeholder node in it, as key zero is reserved, so the
slab never hands it out again, and `ids()` and `id_at_arena_key()` skip both
placeholders. An id value is therefore never reissued and names one node for
the document's life — hence no epoch gate on the retained frame, and the same
number handed to script as Lynx's element `unique_id`. Each key keeps a
four-byte generation for the document's life. The raw slabs are private to
`tree/arena.rs`, so nothing else can index one with a `NodeId`. Stylo's
per-element style data (the upstream `ElementDataWrapper`, no outer cell) and
its traversal/invalidation flags live inline on `Node` (bench-defended
2026-08-03: no traversal regression, a measurably faster no-op-commit fast
path). The slab selects each raw-`usize` ID (reserving a payload-less
placeholder at slot zero), while the layout state resets a freed key's
entry so the next occupant starts clean (ONE TREE policy: nodes are created and
mutated only through `Document` methods). Two more slot-keyed side tables live
on `TreeArenas` itself rather than beside it — `content-visibility: auto`
relevance (`layout/relevance.rs`) and each element's last committed content box
(`layout/committed_box.rs`), which carries both the css-sizing-4 last
remembered size and the css-contain-3 query container size — because a
`StyleView` is built from these arenas alone and the layout state is a
separately borrowed parameter it cannot reach. Both are lazily filled, so a page
that uses none of those features allocates neither, and both reset on free like
the layout state does; the committed-box table is a map holding an entry only
for an element whose last record was not empty. It is the one the layout pass
*writes*, and `LayoutTree::compute_layout` holds the arenas shared, so its
records are staged through a `RefCell` and published by `Document::layout`
under the exclusive borrow, once per pass — the published half has to be
plain data written only under `&mut`, because the parallel style traversal
reads the container half. A
third, keyed rather than slot-aligned, is css-anchor-position-1's
`AnchorRegistry` (`layout/anchors.rs`): the anchor-name index and each
element's cascaded position options, kept on the arenas because
`LayoutTree::position_option_style` lends an option style out of them exactly
as it lends the base style, with no state parameter to reach (see "Anchor
positioning" under the layout host). A fourth is the document's **top
layer** (`tree/top_layer.rs`), an ordered list of entries, for the same
reason: the position lowering a `StyleView` answers and the
containing-block walks read it with nothing but the arenas in hand (see
"Top layer and `::backdrop`" below). The **document element is permanent
and pre-created**: `Document::new(device, root_tag, root_payload)` builds it at
slot one (tag injected — the core owns no tag vocabulary), `document_element()`
returns it non-optionally, and it can never be detached or removed, so the
document node's child list is structurally immutable after construction and no
"empty document" path exists in flush, layout, visual or paint. Computed styles
remain with the primary nodes; layout/text state does not.

Every node carries the arena set's address (`Node::arenas`), because Stylo's
traversal hands out a `&Node` and nothing else and walks the tree from it.
Under Rust's aliasing model (Stacked Borrows and Tree Borrows alike) an address
stays usable only while the borrow it was derived from does: one taken from a
`&mut TreeArenas` is invalidated by the next write through a different
`&mut TreeArenas`, and a `Box` holding the arena set is retagged whenever the
`Document` moves. So `ArenaBox` (`tree/arena.rs`) takes the address once, from
the allocation itself (`Box::leak`), keeps it as a `NonNull`, which no move
retags, and frees it in `Drop`. Each node stores a copy (`ArenaPtr`, which only
`ArenaBox` makes), and every `&TreeArenas` and `&mut TreeArenas` the document
uses is derived from that same pointer through `Deref`/`DerefMut`, so writing
through one leaves the nodes' copies usable. The `NonNull` is neither `Send`
nor `Sync`, which keeps `Node` and `Document` on the thread that made them.
Miri under Tree Borrows checks it (`cargo miri test -p terminus --lib --
tree::`); vendored stylo's `servo_arc` currently stops every test that flushes
styles before the rest of that test runs.

The crate's entire `unsafe` surface is five blocks — `ArenaBox`'s shared lend,
exclusive lend and free, the node backpointer deref through its copy, and the
`TElement::ensure_data` contract call — plus the `unsafe fn` signatures Stylo's
traits mandate (all bodies safe). Every block carries a `SAFETY` comment
stating the invariant it rests on, and a crate-local
`#![warn(clippy::undocumented_unsafe_blocks)]` keeps that true.

The generic `T` payload remains associated with each element/text node, held
in the node itself, but is opaque and read-only to the DOM core;
selector-visible state comes only from real DOM fields, so payloads cannot
synthesize attributes. DOM setters own snapshot/restyle scheduling, while
stylesheet and device methods on the document schedule its root in the same
call — embedders cannot set/clear dirty state or write computed styles.
Mutation APIs follow a let-it-crash contract (`debug_assert` + panic on stale
handles rather than silent no-ops).

The embedder-facing `terminus::link::Device` profile exposes exactly the inputs that vary
between views — `Device::new(width, height, device_pixel_ratio, device_size)`:
the viewport in CSS pixels, its device pixel ratio, and the device size in CSS
pixels, which the `device-width`, `device-height` and `device-aspect-ratio`
media features read. The embedder chooses the device size; terminus never
derives it from the viewport. The style engine keeps it in CSS pixels and
gives stylo that size multiplied by the current ratio, so `set_viewport` and
`set_device_pixel_ratio` leave the three features' answers as they are, and
only `Document::set_device_size` changes them — and locks the rest: screen media type, standards (no-quirks) mode, light color scheme,
coarse touch pointers, CSS-values-4 fallback font metrics. Quirks stays
hard-wired in matching, the `Stylist` and the doc-hidden `standards_device`
test seam, so neither the quirks knob nor any stylo device vocabulary exists
above this crate; view metrics read back through `Document::{viewport_size,
device_pixel_ratio}`. The link re-exports `wgpu` and the `kurbo` and
`peniko` the one workspace `vello_gpu` is built against — embedders configure
wgpu/peniko/kurbo exclusively through them — and re-exports `stylo` as the CSS vocabulary door for the layers above (strict
linear chain: cli → resources → core → element → terminus).

It must not contain Lynx runtime-element vocabulary or Lynx device/unit policy
— Lynx computed defaults (border-box, `overflow: clip`, `display: linear` on
every element, …) stay embedder cascade policy (UA sheet).

## Shadow DOM and custom elements

**Shadow DOM** (W3C, so W3C behavior) adds a fourth `NodeData` kind:
`Document::attach_shadow(host, mode)` creates a shadow root attached to its
host rather than listed among its children, so a host's child list stays its
light children. Three trees then coexist. The **node tree** is what selectors
match and what public `Node` navigation reports; a combinator runs out of
parents at a shadow root and Stylo retries against the featureless host, which
is what makes `:host` — and only `:host` — reach across. The **flat tree**
(hosts replaced by their shadow trees, `<slot>`s by their assigned nodes or the
slot's own children as fallback) is what Stylo traverses, what inherited values
inherit through, and what layout, paint and hit testing walk; it is reached
exclusively through `Node::flat_children`/`flat_parent_id`, both returning
arena slices so every consumer keeps its `&[NodeId]` iteration. Each shadow
root owns an `AuthorStyles<DocumentStyleSheet>` whose scoped `CascadeData`
(`Document::add_shadow_stylesheet`; `Document::replace_shadow_stylesheet`
swaps one sheet's text in its place in their order, as rewriting a shadow
`<style>` does) replaces the document's author rules inside that tree;
`::slotted()` and `::part()`/`exportparts` work off the same data. An
element of a shadow tree whose `pseudo` attribute is
`-webkit-input-placeholder` (`terminus::link::PLACEHOLDER_PSEUDO_ID`, Blink's name for
the element behind `::placeholder` in its UA shadow trees) is its host's
`::placeholder`: `Node::implemented_pseudo_element` answers
`PseudoElement::Placeholder` for it (a node bit the two attribute setters
keep, plus the walk to its containing shadow root, so a light-tree element
with the attribute implements nothing), and the `TElement`/`Element` hooks
in `style/traits.rs` hand that to Stylo, whose element-backed pseudo-element
path collects the host's `::placeholder` rules of every origin with the host
as the originating element (`.a::placeholder` matches it, through the host's
own invalidation when `.a` changes), its own tree's normal rules as the
element it also is, and `:host::placeholder` from its tree, then cascades
them under css-pseudo-4's property restriction for `::placeholder`, which
exempts UA declarations only. A change of the attribute restyles the element
and its subtree from scratch. `x-input`/`x-textarea` are the one user
(`bobcat-core`'s `tree::text_field`); nothing else implements a
pseudo-element this way, and `::before`/`::after` boxes do not exist.
Slot assignment is eager — every mutation that can change it (host child list,
shadow-tree slot set, `slot`/`name` attribute) resolves the affected tree in
the same call, gated on a live-shadow-root counter so a document with none pays
one branch — but appending or removing a light child touches only the slot
involved (the shadow root caches its slot list, rebuilt only when the slot set
changes and debug-checked on every hit), and full reassignment is reserved for
cases that can re-target more than one node. That split is benchmark-defended:
with the append path reassigning the whole tree, building a 1024-row host cost
51× the same rows with no shadow root, and 1.4× after
(`benches/shadow.rs::build_wide_host_{plain,shadow}`, paired
plain-versus-shadow throughout). Per-node cost is one
`Option<Box<ShadowLinks>>` word, allocated only for hosts, slots and slotted
nodes; the flat tree costs nothing on a no-op commit and ~1.02× on a frame.
Recorded limits: `TElement::slotted_nodes` keeps Stylo's empty default
(assignment changes dirty the host subtree wholesale instead of invalidating
`::slotted` per slot), `:host-context()` is absent from the vendored selector
grammar, and a node that leaves the flat tree keeps its last computed style and
geometry — the contract detached subtrees already have. Every path that changes
a slot's assigned nodes (and an insertion into or removal from a slot showing
fallback content) signals a slot change as DOM §4.2.2.4/§4.2.3 do; the
signalled slots, deduplicated in signal order, receive `slotchange`
(`bubbles`, not composed) through `dispatch_element_event` at the
`[CEReactions]` drain boundary below — the stand-in for the mutation-observer
microtask this crate does not own — after the mutation's reactions, and after
the free for a freeing removal. A document that defines no component records
no signal; a mutation pays one emptiness check.

**Custom elements** (W3C behavior within a deliberately narrowed scope) are the
other half of the component model. `Document::define(local_name, Box<dyn
CustomElement<T>>)` registers one handler per tag (`define_shared` takes an
`Rc<dyn CustomElement<T>>`, so one handler can serve several tags, each still
its own definition) — per-tag rather than the
standard's per-instance constructor, because this crate has no script realm to
hold instances in, so every callback names its element by `NodeId` and
per-element state belongs to the layer owning `T`. The handler receives
`constructed`, `connected_callback`, `disconnected_callback` and
`attribute_changed_callback`, the last filtered by an `observed_attributes`
list read once at definition time, plus `handle_event` — not a lifecycle
callback but the engine-side event hook, called only for the types its
`observed_events` names, which is how a component hears
something the engine decided about it or about its descendants (see the
`event` module above). **Scope: user-agent components, not
script-defined elements.** Definitions come from the engine layer above, never
from application script, and `define` *requires* that every definition precede
any element with its tag — it panics otherwise. That contract removes the
standard's entire upgrade half: no `undefined` state and therefore no
`:defined` transition, no *upgrade an element*, no *try to upgrade*, no
`define`-time document sweep, no replay of attributes an element already
carried, and no *valid custom element name* predicate. The document element is
the one exception, because `Document::new` creates it before any definition can
exist, so defining its tag constructs it. Restoring script-defined elements
later is additive — an `undefined` state, an upgrade reaction, a sweep — and
moves neither the trait nor the dispatch contract. What the narrowing does
**not** remove: reactions are still **queued, never called inline**, and
drained at the end of the public mutation that raised them (the standard's
`[CEReactions]` boundary), because a lifecycle callback mutates the tree while
its handler lives inside the `Document` being mutated. Dispatch clones an
`Rc<dyn CustomElement<T>>` out of the registry rather than vacating the slot,
so a callback on `x-row` can create another `x-row` instead of hitting a
re-entrancy panic. One queue holds every pending reaction with its element, in
enqueue order, and a scope is a watermark into it: a scope runs its own tail in
order, a nested scope's before the enclosing one resumes. That is not the
standard's per-element grouping (user ruling, 2026-10-22): a subtree move runs
`A.disc, B.disc, A.conn, B.conn` where a browser runs `A.disc, A.conn, B.disc,
B.conn`, and a callback's mutation of an element whose reaction is still
pending runs the new reaction first. Three `Node` fields carry
the definition pointer, the `Uncustomized`/`Constructing`/`Custom` state and a
conservative shadow-including-subtree summary; all fit in the existing tail
padding (stride unchanged, asserted). The summary rejects a lifecycle walk at
an ordinary subtree root and prunes ordinary branches when a walk is needed;
insertion propagates it upward, removal may leave harmless false positives.
Reaction scratch collects only constructed custom elements; `Constructing`
earns its byte by suppressing the reactions a constructor's own mutations would
raise back at it. `:defined` is answered but never moves — with no `undefined`
state it matches everything, which is why the `:not(:defined)` FOUC idiom is a
script-defined-elements feature. A nesting depth and a per-scope fixpoint
budget bound the drain, and both panic rather than hang. This is the crate's
first self-authored `dyn` (the other two are mandated by upstream Stylo
signatures), admitted by explicit user ruling because a document holds N
behaviors keyed by N tag names discovered at runtime, which a type parameter
cannot express. The trait carries no `Send + Sync` supertrait: a document is
deliberately not `Send`. Benchmarked (`benches/custom_elements.rs`, three-way
plain/unmatched/defined): a document that defines nothing pays 1.00× on a no-op
commit and 1.01× on creation, and the suite's 4096-descendant `remove_element`
cases defend the unmatched-definition negative fast path and the dense callback
path separately. Further recorded limits: no `adoptedCallback` (no second
document exists), no `connectedMoveCallback` (every move is
disconnect-then-connect, the standard's own fallback), no customized
built-ins/`is`/`extends`, no scoped registries, no
`whenDefined`/`get`/`upgrade(root)`, and no `failed` state or construction
stack — all of which polices a JavaScript constructor that can throw.
`disconnected_callback` takes a shared `&Document`, not a mutable one: it is
the only callback that runs with a free already committed, so a mutable handle
would let it re-attach the subtree being freed, link a child to a node about to
die, or free the node its caller still holds. A callback that *can* mutate may
detach any node but may not *free* one the calling mutation still holds:
`create_element` and the constructor call pin that id, and
`drop_element`/`drop_subtree` refuse to free a pinned node, since freeing
retires the id permanently. `freed(element)` is not a reaction: the free of
each node calls it inline for a defined element, its shadow trees' included,
with the id alone (the node is half gone), as the one place a definition drops
state it keys by that id; a removal that keeps the node never calls it.

## Style engine and invalidation

Every node points directly back only to `TreeArenas`, and the same plain
one-word `&Node` implements Stylo's document/node/element/shadow-root traits
according to its `NodeData` (styling runs in place, no mirror tree),
inline-style parsing, and a private per-document `StyleEngine` containing the
`Stylist`, cascade pipeline, device, stylesheet set, and `SharedRwLock`.
`Document::new` creates that context afresh, so different documents cannot
share author stylesheets; user-agent sheets they can, because every one is
parsed under a single process-wide lock: `UserAgentStylesheet::parse` once,
`add_user_agent_stylesheet` on each document (see `style-architecture.md`).
Author CSS enters either as text (`add_stylesheet`) or, for
CSS a host already parsed, as rules the document itself builds —
`build_style_rule` / `build_keyframes_rule` / `build_font_face_rule` mint an
opaque `CssRule` branded with the lock that created it, and `append_rules`
mounts a batch of them as one sheet, refusing any rule minted by another
document. That keeps the `SharedRwLock`, the base URL, and stylo's own rule
types inside the crate while letting the layer above skip the sheet, at-rule,
and declaration-block parsers.

Element attributes (`Node::attrs`) are stored in `Vec<Attribute>` (`24` bytes
inline on `Node`, preserving `Node` stride) where each `Attribute` pairs a
`LocalName` with `AttrText`: `Interned(Atom)` or `Owned(Box<str>)`.
`AttrText::from_str` interns non-`style` attribute values into `Atom` only when
`len <= MAX_INTERNED_ATTR_BYTES` (64 bytes) and the value contains no ASCII
whitespace (`<= 7`-byte tokens pack inline in `Atom`), while values with
whitespace, values over 64 bytes, and non-empty `style` attributes
(`set_inline_style`) stay `AttrText::Owned(Box<str>)` so prose, inline CSS,
and long payloads never pollute the process-wide `string_cache` atom table.
`TElement::each_attr_name` yields `&LocalName` directly with no re-interning,
`Element::attr_matches` matches exact case-sensitive `[attr="val"]` selectors by
`Atom` word equality for `AttrText::Interned` (falling back to `&str`
comparison for `AttrText::Owned` and `attribute_text` for lazily serialized
`class`/`style` entries), and invalidation snapshots (`build_snapshot`) emit
`AttrValue::Atom` handles for interned values, `AttrValue::String` for owned
values, `TokenList` for `part`, and empty `TokenList` for `class=""`.

A document's style traversal runs on the workers `Document::set_style_pool`
gives it and on no others: one `StylePool` per document, moved in rather than
shared, which lets two documents restyle at the same time with nothing
serializing them. A document that was never given one — every test and
benchmark here, and any embedder asking for a sequential view — traverses on
the thread that flushed it, so the CSS benchmarks measure cascade and matching
work rather than Rayon dispatch.

Style flush and its per-node `StyleDamage` (repaint / stacking / overflow /
relayout classes) are internal parts of `Document::layout`; harvested damage is
then **cleared** (the fix for stylo's never-cleared-damage re-traversal bug).
During that same harvest, relayout-class damage is consumed immediately into
boundary-stopped layout cache invalidation, so no external damage report is
needed to preserve layout work; the module also owns the
`effective_containment` fold (`contain` + `content-visibility` → effect bits).
Layout invalidation stops early at the deepest ancestor whose committed input
seldon marked **content-independent** — the committing parent proved the
input's known dimensions, parent size, and available space cannot move when
only that subtree's content changes (pure-length sizing, stable percentage
bases, imposed stretch, content-free automatic minimums, chained from the
viewport-anchored root input; distinct from CSS *definiteness*, which admits
content-measured sizes). `run_layout` relays such a subtree in place under the
stored input and accepts the result only when the output reproduces bit for bit
— anything else escalates to the whole-tree pass, which reuses the caches the
attempt just filled. This is what makes the ReactLynx steady state
(text/attribute updates inside fixed-size rows under the
`page { width/height: 100% }` UA anchor) cost a subtree instead of the
document; `contain: strict` boundaries keep their parked-relayout path as the
containment-guaranteed special case of the same machinery. Second and later
invalidations in a batch stop at the first already-cleared ancestor, so a burst
of mutations pays one spine walk. Equivalence tests
(`tests/incremental_relayout.rs`) pin every path — in-place, escalated, and
root-reaching — to the geometry of a fresh document built directly in the final
state.

Stylo does not free a rule node once nothing references it: the node goes on
the rule tree's free list, and `RuleTree::maybe_gc` frees the list once more
than 300 nodes are on it. Servo's layout thread calls it after each restyle
in `restyle_and_build_trees`, also when no traversal was needed, and Gecko at
the end of `RestyleManager::DoProcessPendingRestyles`, which its
animation-only `UpdateOnlyAnimationStyles` also runs. Here the flush calls it after a
traversal (`style/flush.rs`), and the animation recascade
(`recascade_animated_elements` in `style/animation.rs`) at the end of every
pass; CSS animation and transition ticks, cancellations, scroll-timeline
samples and script-animation updates all run through that recascade. A tick
restyles each animated element with a new animation or transition
declaration block, hence new rule nodes, and ticks run with no flush between
them, so without the recascade's call the replaced nodes of every tick would
stay on the free list. `tests/animation_driver.rs`
(`animation_ticks_free_the_rule_nodes_they_replace`) checks that they are
freed.

With the `devtools` cargo feature, `Document::matched_styles(element)`
(`src/style/matched.rs`) answers what the cascade applied to an element for a
developer-tools backend: the element's inline block, its presentational hints,
and the style rules that matched, lowest cascade priority first. It reads the
rule node chain of the element's last computed style
(`ComputedValues::rules()`), keeps each declaration block once, recognises the
node's own inline and presentational blocks by pointer, and maps every other
block back to its style rule by pointer equality over a walk of every rule in
the `Stylist`'s sheets and in the shadow roots of the element and of its
shadow-including ancestors, nested rules included; a block found in no sheet
(animations, transitions) is left out. Each selector of a rule is serialised by
stylo and matched against the element with the host of the sheet's shadow root
as the matching context's shadow host; a nested rule's selector is reported as
written and matched with `&` replaced by its parent's selectors. Declarations
are the block's longhands and custom properties in block order, without the
fork's internal longhands. Nothing is cached or stored: each call walks all the
rules again. A never-styled element, a text node and a stale id answer `None`.

## SVG-namespace elements

`crates/terminus/src/svg/` puts SVG content in the document as real element
nodes that stylo cascades, records a cascaded subtree into an item list, plans and paints an `svg`
element's recorded subtree into its box, and draws every SVG image as an
isolated SVG document of its own, planned and painted the same way
(`docs/svg-dom-design.md`).

**The namespace bit.** An element is in the HTML namespace or the SVG
namespace (`http://www.w3.org/2000/svg`): bit 13 of `NodeFlags`, set when
the node is created and never changed, so the node stride is unchanged.
`Document::create_element("svg", …)` creates the SVG `svg` element, which is
HTML's tree-construction rule for an `svg` start tag in HTML content; every
other tag is an HTML element. `Document::create_svg_element` (the DOM's
`createElementNS` for the SVG namespace) creates an SVG element of any local name with its case kept. The stylo
traits answer from the bit (`style/traits.rs`): `namespace()` is the SVG or
the HTML namespace, `is_svg_element()` is the bit, and `is_html_element()`
and `is_html_element_in_html_document()` are false for an SVG element, which
makes selectors match its local name and its attribute names
case-sensitively (`linearGradient`, `[viewBox]`). `has_namespace` and
`is_same_type` compare the namespace as well as the name; stylo's style
sharing cache compares `namespace()` itself. Attributes stay in no
namespace, which is what the invalidation snapshot's `AttrIdentifier`
already says. An SVG element named `slot` is not HTML's `<slot>`. Custom
element definitions are keyed by local name in the HTML namespace: an SVG
element never takes one, an SVG element created before a definition of its
name does not trip `define`'s precondition, and `define`/`define_shared`
refuse `svg`.

**Presentation attributes** (`svg/presentation.rs`). `set_attribute` and
`remove_attribute` store the attribute, and then, for an SVG element only
(a non-SVG element pays one bit test), `Document::reflect_svg_attribute`
updates the element's presentational-hint block, the same block
`set_presentational_hint` writes and the cascade reads at
`CascadeOrigin::PresHints` — below author rules and the `style` attribute,
above UA rules. Three groups, as Gecko (`SVGElement.cpp`) and Chromium
(`svg_element.cc`) have them:

- attributes named as their CSS property on every SVG element: Chromium's
  `CssPropertyIdForSVGAttributeName` table less the properties this build
  does not have (the dropped ones are listed beside `PROPERTY_ATTRIBUTES`;
  a unit test fails if a listed property leaves the build);
- geometry attributes that are CSS properties on some elements: `cx`, `cy`,
  `r` on `circle`; `cx`, `cy`, `rx`, `ry` on `ellipse`; `x`, `y`, `width`,
  `height`, `rx`, `ry` on `rect`; `x`, `y`, `width`, `height` on `svg`; `x`,
  `y` on `use`;
- `transform`, an SVG transform list parsed by `svg/attributes.rs`'s
  `transform_list` and written as one `matrix()` declaration, and `d` on
  `path`, parsed by stylo's `SVGPathData::parse_bytes` (the parser `path()`
  uses) and kept up to its first error, as SVG's error handling asks.
  Both declarations are built directly, with no CSS text in between.

The first two groups parse through `StyleEngine::parse_style_update` with
`ParsingMode::ALLOW_UNITLESS_LENGTH` (the mode is that function's argument;
every other caller passes `DEFAULT`). Under that mode the fork's `lynx`
grammar also takes the absolute units `in`, `cm`, `mm`, `q`, `pt` and `pc`,
which it refuses everywhere else, so `stroke-width="1pt"` is a length while
`style="width: 1in"` is no declaration. A value that does not parse removes
the hint, so the attribute is as if absent; removing the attribute removes
it too.

**The `svg` element's box** (`svg/root.rs`). Every SVG `svg` element is
replaced content from its creation: `layout/host.rs` lays it out as a leaf
and hides its descendants, which generate no box. Its natural size is
recomputed on creation and on every change of `width`, `height` or
`viewBox`, through `Document::set_natural_size`, by `svg/attributes.rs`'s
`vector_sizes` over `absolute_length` and `view_box`: both lengths, one
length and the `viewBox` ratio, the largest `viewBox`-ratio size that fits
300 × 150, or 300 × 150. An axis authored with anything but an absolute
length (`width="100%"`) has no natural size, because the attribute is also
the CSS `width` hint and sizes the box itself. This is the image-sizing rule,
not a browser's inline-SVG rule (a browser gives an inline `svg` with only a
`viewBox` the containing block's width).

**The UA sheet** (`svg/ua.rs`). One `UserAgentStylesheet`, parsed once per
process, whose default namespace is SVG's, so it matches SVG elements only:
`*:not(svg), *:not(foreignObject) > svg { transform-origin: 0 0; }`, the
rule Chromium's `svg.css` and Gecko's `svg.css` both carry. A document
mounts it with `Document::add_svg_user_agent_stylesheet`, as an embedder
adds the HTML elements' `UA_RULES`; `Document::new` does not, and `bobcat-core` does not, because pages of the
Lynx runtime hold no SVG-namespace element.

**XML** (`tree/xml/`). XML parsing and XML-to-DOM construction are the
tree's, the analogue of a browser's XML parser behind `DOMParser`; the SVG
module is their one caller. `XmlMarkup::parse(bytes, unqualified)`
(`tree/xml/markup.rs`) reads a
document into an owned `Send + Sync` value, so a resource fetcher can parse
off the document's thread. The prologue (`with_xml`) takes UTF-8 only,
parses with `roxmltree` (DTDs allowed) and fails with an `XmlError`. Nothing
bounds element nesting before `roxmltree`, which from 0.21.2 parses nested
elements in a loop, so the stack it uses does not grow with the depth. The
memory the parse takes is not bounded by the size of the bytes: `roxmltree`
copies the namespace bindings in scope into each element that declares one,
and with DTDs allowed it expands an internal entity at every reference
(`docs/svg-dom-design.md`, "Element nesting is bounded after the XML
parse"). One walk, at most `MAX_NESTING` levels deep,
keeps the elements whose
namespace is one the tree has elements for that XML content builds
(`XmlNamespace`, SVG only today), each recording its namespace; an element in
no namespace is read in `unqualified`, or dropped when that is `None`; an
element of any other namespace is dropped with its subtree; local names keep
their case. A dropped root is `XmlError::ForeignRoot`. Attributes in no
namespace keep their local name, those in the XML and XLink namespaces are
kept as `xml:<local>` and `xlink:<local>`, and any other namespaced
attribute is dropped, because the tree's attributes have no namespace. Every
text node is kept, white space only included, wherever it is; `CDATA` is
text; comments and processing instructions make no node. The representation
is a preorder node vector (20 bytes a node: the name or text as a range of
one string buffer, the subtree's end, the attribute range, the namespace in
the padding), an attribute vector (16 bytes an attribute, two ranges) and
the string buffer. `Document::append_xml(parent, &markup, payload, built)`
builds it under `parent` in document order, each element through the
creation path of its namespace and each attribute through `set_attribute`,
and calls `built` once per element with its index, node and depth. Both are
crate-private: a subtree built by `append_xml` alone has no `style` sheets
mounted and no `use` instances, which the SVG builder adds.

**The SVG image parse** (`svg/image.rs`). `VectorDocument::parse` calls
`XmlMarkup::parse(bytes, Some(XmlNamespace::Svg))`: no namespace counts as
SVG, so `<svg viewBox="…">` without `xmlns` draws, as it did under the
engine's earlier converter; a browser refuses such a document as an image.
That is SVG-image policy, not the XML layer's. The root must then be the SVG
`svg` element; `SvgError` carries the `XmlError` or is `NotSvg`, and a root
the XML layer dropped (`<x:svg xmlns:x="urn:x"/>`) is `NotSvg`.

**The builder** (`svg/build.rs`). `Document::append_svg_markup(parent,
&markup, payload)` builds the subtree under `parent` with
`Document::append_xml`, so hints, `id`, `class` and `style` behave as for
any caller, and answers the root `svg`. In the same walk its `built`
callback collects the ids (first wins), the `use` elements with their depth
and the `style` sheets. `payload` is a closure called once per node made.
Then each `style` element
whose `type` is absent, empty or `text/css` adds its text as an author sheet
of the document (`add_stylesheet`), in document order: the builder is for a
document whose content is this one SVG, so the sheets are the document's,
and a `parent` inside a shadow tree is refused with a panic.

**`use`** (`svg/use_element.rs`). After the build, each `use` whose `href`
(or, without one, `xlink:href`: `svg/attributes.rs`, `href`) is a fragment
(`#id`) naming a built element gets a closed shadow root holding a deep clone of it, as Gecko's `UpdateShadowTree` and Chromium's
`CreateInstanceTree` build it; the clone's attributes go through
`set_attribute`, and a `use` inside a clone is instantiated in turn. A
reference resolves among the built elements only (first id wins), so a
clone's `id` never shadows an original, and the document's own `#id` lookup
(`query_selector`, a light-tree walk with no id map) never enters a shadow
root. A `use` whose expansion reaches a cycle (its target is the `use` or an
ancestor of it, or a target already being expanded) instantiates nothing; a
target found cycle-free is remembered, so the check visits each target
once. The expansion is a nesting level of its own and counts against
`MAX_NESTING`, and one build clones at most `MAX_INSTANCE_NODES` (65 536)
nodes, because a chain of `use`s naming the previous one several times
grows exponentially. The clone inherits from the `use` through the flat
tree. Stylo skips a shadow root whose host is an SVG `use` when it looks for
the tree whose rules apply (`containing_shadow_ignoring_svg_use`, which reads
the host's `is_svg_element` and local name), so the document's rules match
the clone; it also asserts that such a root has no style data, which
`TShadowRoot::style_data` answers `None` for. Whether a shadow root is a
`use` instance is decided once, in `attach_shadow`, and kept in its
`ShadowRootData` (`svg_use_instance`): a host never changes its tag or
namespace, so `style_data` reads one flag.

Limits: a later mutation of a `style` element, a `use`, its target or the
target's subtree changes nothing, because no caller mutates a built tree.

**Recording** (`svg/record.rs`, `svg/gradient.rs`). `record(document, root,
group)` walks the subtree of an SVG `svg` element whose styles are flushed
and answers a `svg::recording::Recording`: `Item`s in paint order, in viewport
units, every transform absolute, every paint a brush, text unshaped. Each
value is the element's computed style, so author rules, `style` elements
and `style` attributes apply. `svg/record.rs` holds the elements and the
drawing rules (groups, layers and clips, paint servers, text).

- Properties: `fill`, `stroke`, their opacities, `fill-rule`, `clip-rule`, the stroke's width,
  caps, join, miter limit (at least one), dashes and offset, `paint-order` and `text-anchor` from
  `inherited_svg`; `opacity`; `visibility`; `display`; `clip-path: url()` and `mask-image` (an
  element with a mask is skipped with its subtree) from `svg`; the font through
  `seldon::text::ResolvedFont::from_computed`; `letter-spacing`, a percentage of the font size. A
  `currentcolor` paint resolves against the element's own computed `color`
  (`paint::convert::resolve_color`).
- Geometry: computed `cx`, `cy`, `r`, `rx`, `ry`, `x`, `y`, `width`, `height` and `d` (`d` through
  `paint::shape::svg_path` at `svg::shapes::ARC_TOLERANCE`). Percentages resolve against the
  viewport's width, its height, or its normalised diagonal for `r`, the
  stroke width, dashes and dash offset. Attribute-only geometry (`points`, `x1`…`y2`, `viewBox`,
  `preserveAspectRatio`, the units attributes, `offset`, a `use`'s `width`/`height`, a `symbol`'s
  viewport, text `x`/`y`/`dx`/`dy`, `xml:space`) goes through `svg/attributes.rs`.
- `transform`: the computed list with `transform-origin` against the box `transform-box` names,
  folded by `visual::transform::ContextMatrix`, the builder the CSS boxes use. `view-box` is the
  nearest viewport at the user-space origin; `fill-box` the element's bounding box; `border-box`
  and `stroke-box` the bounding box with the stroke's reach (css-transforms-1 gives an element
  with no CSS box `stroke-box` for `border-box`). A container's box is known after its content:
  the content is recorded under the parent's transform and its items are then mapped by the
  element's. Text counts for no box before shaping, so a text-only box falls back to `view-box`.
- References: one id map over the root's light subtree, first id wins; a `url()` is a reference
  when it is a fragment of the document's URL. A `use` draws the instance in its shadow root at
  its computed `x`/`y`; a `symbol` or `svg` instance is a viewport sized by the `use`'s
  `width`/`height`. A gradient is resolved for each reference against the referencing element's
  viewport and its own font size; stops take their own computed `stop-color` and `stop-opacity`.
- `group`: `RootGroup::Recorded` draws the root's own `opacity`, `clip-path`, mask and
  `transform` into the list, as an image's root; `RootGroup::Box` leaves them to the root's CSS
  box.
- An element with no computed style (inside a `display: none` subtree) draws nothing; the walk is
  bounded by `MAX_NESTING`, counting element nesting, `tspan` nesting and `use` expansion.

The layer machinery is `svg/layers.rs` (`open_layers`, `close_layers`,
`ClipDef`, `items_bounds`, `ink_extent`, the stroke builder and the one
stroke-reach function both bounds use); the recording's types are
`svg/recording.rs`; the text chunk model, its whitespace rule and the
shaping `svg/text.rs`; the gradient brush `svg/paint_server.rs`; the shape
builders and path data `svg/shapes.rs`. Drawing a recorded item or layer
into a display list is `paint/svg.rs`'s. `svg/record_tests.rs` is the corpus: each document goes
through the image pipeline's own functions.

**SVG images** (`svg/image.rs`). A host's `ImageEvent::parse_document` makes
a `VectorDocument`: the parsed `XmlMarkup` and the natural size from the root's
attributes. `Document::apply_image_events` passes each report to
`Document::apply_image_event`, which hands `ImageRegistry::apply` a closure
that builds an `IsolatedSvg` (`IsolatedSvg::build`: a `Document<()>` sized to the
natural size, with the SVG UA sheet and the image sheet `:root { font-family:
sans-serif }` mounted, the markup built under its document element, styles
flushed), and asks it for its image (`IsolatedSvg::image`): the root is
recorded with `RootGroup::Recorded`, its text shaped with the host
document's `TextContext`, and the recording filed in the isolated
document's own `svg_roots` (`keep_svg_recording`). `Document::plan_svg_image`
plans it with the inline root's planning function (`visual/svg.rs`,
`plan_recording`) under the identity map and world, with no root box item,
clip, space, scroll slot or animation slot, and claims a commit id for it;
`paint::walker::walk_uncultured`, the monolithic sink with culling off,
walks that plan into one display list, so every recorded item is drawn, one
outside the viewport included, which a `meet` destination can show. No
layout, render or stacking-context build runs for an image document. The
isolated document is then dropped. The image sheet keeps text with no
`font-family` on `sans-serif`, the generic the shaper takes for an empty
family list (stylo's initial family is `serif`).

An isolated document's timeline starts at the host document's animation
clock. When it still has a running or pending animation or transition after
its first flush, `Document::animated_images` keeps it by source (an empty,
unallocated table otherwise), and `advance_animations` advances each kept
document in use with the host's `now`: a tick that restyled something
records it again and replaces the registry entry's `VectorImage`, and a
document whose animations have finished is dropped, its last image staying.
In use means presented by a replaced box or drawn by the frame being
committed: `FramePainter::paint` passes the walk's vector draws to
`note_drawn_images`, which also ORs a running image into the frame's
`animations_active` and `needs_main_ticks`. `has_active_animations` and
`AnimationTick::needs_next_frame` include it too.

**Presenting** (`svg/present.rs`, `visual/svg.rs`, `paint/svg.rs`). An
outermost `svg` element, one whose flat-tree parent is not an SVG element,
draws its own subtree. The document keeps a side table,
`Document::svg_roots` (`SvgRoots`): per root, its last `Recording`, its text
shaped, and whether it owes a new one; the map is empty and unallocated
while the document has no root, and `free_node` takes a freed node out of it
(one `is_empty` test otherwise). An inline root makes no `VectorImage`, no
`VectorDraw` and no texture: what it draws is items of the paint order.

- Recording runs at the start of `build_frame`, so after the style flush and layout of the render
  and before the visual plan, for each dirty root that is connected and has a computed style:
  `record(document, root, RootGroup::Box)` (the root's own `opacity`, `transform` and clip belong
  to its CSS box and are not in the list), then `svg::text::shape` with the document's own
  `TextContext`. A dirty root that is not connected or not styled stays dirty for a later build. A
  filed element that is no longer outermost leaves the table at the first build that finds it
  dirty; a root inserted under another `svg` is not marked again (every mark walks up to the new
  outermost root), so its entry and recording stay until it is freed or is outermost again and
  marked. A document with nothing to record
  pays one `bool` test per build.
- The plan (`visual/svg.rs`, `plan_root`): where the builder pushes the box item of a replaced
  element on a document that has a root (`Document::has_svg_roots`, one test per box otherwise),
  it appends the root's recording after that item, in the recording's order. Each path and text
  item is a `PaintItem` of kind `PaintItemKind::Svg { root, index }`, its node the SVG element it
  was recorded from, not hit-testable, in the root's space and scroll slot; its world matrix is
  the root's border-box world, then `RootPlacement::map`, then the item's absolute transform,
  then the origin of its ink rectangle (`svg::ink_extent`: a path's box grown by its stroke's
  reach, a text item's shaped chunk boxes), whose size is the item's size. Each layer push and
  its pop is a `RenderLayer` of kind `LayerKind::Svg { root, index }` around the items between
  them, nested in the layers open around it. Every item and layer is clipped by one or two
  `ClipNode`s inside the root's own clip chain: the content box's shape and the destination
  rectangle. A root in a stacking context of its own is planned where its item is pushed; one
  painted in its parent's stream is planned when its record is emitted.
- The placement (`Document::svg_root_placement`) is the one a vector image of the same natural
  size gets: `paint::replaced_destination` (`object-fit` and `object-position` in the content
  box), then `paint::compose::aspect_transform` for the root's `preserveAspectRatio`, and
  `paint::fill_plan` decides which of the two clips are needed.
- The paint walk (`paint/svg.rs`) draws an `Svg` item into the fragment of its space through
  `paint::svg::draw`, the function that draws the same item into an SVG image's list, under the
  item's resolved matrix moved back by its ink rectangle's origin. An `Svg` layer opens a scope of
  its own (`open_svg_scope`): one `ComposeOp::Push` of the recorded shape (a rectangle, or the
  recorded path as `CapturedShape::Path`, shared through an `Arc`) at the recorded alpha, or a
  clip-only push, and nothing else; it has no filter, backdrop or mask, is no Backdrop Root and is
  never floored, and `reset_layers` and `layer_blur_sigma` read no style for it. The monolithic
  walk pushes the same layer through `paint::svg::Layer::push`. A recorded path item is culled
  as an element box is, by its ink rectangle; a recorded text item as a text run is, never by
  geometry alone. An `Svg` item counts as contentful paint.
- `paint_presented` draws nothing for an `svg` root, which presents no picture. An untouched root
  keeps its recording across renders; every frame plans and paints it again from that recording.
- `Document::scene()` holds an inline root's drawing, since it is ordinary fragment content.

A root is marked dirty (`Document::note_svg_change`, which walks up the flat
tree from the changed node to the outermost `svg` and notes a visual
mutation) by:

- `set_attribute`/`remove_attribute` on an SVG element, through `reflect_svg_attribute` (every
  attribute but `class` and `style`), and `set_id_attribute` on one;
- `insert_before` when the child or the parent is an SVG element, `unlink_from_parent` when the
  parent is one, and a text change whose element is one (`set_element_text_content`);
- a style change of an SVG element, in the style flush's damage harvest
  (`harvest_style_damage`) and the animation recascade's (`harvest_animation_damage`). Every
  longhand without a `servo_restyle_damage` of its own reports `rebuild_box`, the
  `RELAYOUT` set; the `inherited_svg` and `svg` paint longhands (`fill`, `stroke`, the opacities,
  `stop-color`, …) declare none, so a `fill` change reports `RELAYOUT` and is never empty
  damage. A first style carries no damage: insertion marks a newly inserted element's root, and
  the style flush's harvest marks an outermost `svg` on its first style
  (`Document::note_svg_first_style`, after a `display: none` HTML ancestor is shown again); the
  animation recascade styles no element for the first time, since `display` does not animate.
  The harvests read the
  node's namespace bit with the damage and call nothing more for an element that is not SVG.
  An SVG element below its root (`Document::note_svg_restyle`) generates no box, so the harvest
  does not call `invalidate_layout` for it: that would clear the box caches of the root and its
  ancestors (for a child of the root) or force a layout pass (for a deeper element) on every
  `fill` change and animation tick. The rest of the harvest (`note_box_restyle`, anchor state,
  containing-block flips) runs as for any element. The root's own damage takes the normal path,
  since its `width`, `height` and `display` are box properties.

A CSS animation or transition on an SVG element below its root runs through
the document's animation driver like any other: each tick that re-cascades
it reaches the animation recascade's damage harvest, which marks the root
dirty, and the next build records it again. SMIL elements are unknown
elements and draw nothing.

A `transform` or `opacity` animation of such an element runs in the painter
instead, through the box path's machinery:

- The recorder marks the element when its `animates_opacity` or
  `animates_transform` bit is set: `Recording::animated` holds its node, its
  subtree's item range, its parent's absolute transform and the reference box
  its transform was folded against; an animated `opacity` records the
  element's compositing layer at any value. The reference box, and with it a `transform` curve, is withheld under an
  enclosing element whose drawing depends on its content's extent (a
  bounds-shaped layer, an `objectBoundingBox` clip, a `fill-box` or
  `stroke-box` transform). Only a `RootGroup::Box` recording marks.
- `visual/svg.rs` asks `allocate_animation_slot` (`visual/build.rs`) for each
  marked element, the function a stacking-context box asks, with track
  inputs from `svg::context_matrix` over the reference box, the root's world,
  the placement map and the parent's transform, and the subtree's ink extent
  in place of a box's size. With a slot, the subtree's items and layers take
  an animation space nested in the one around them; `open_svg_scope` gives
  the element's layer the curve's alpha. `refresh_animation_activity` counts
  the slot as it counts a box's.
- With the curve exported, the frame needs no main-thread tick for it and
  nothing records. A tick that re-cascades the element all the same
  (something else needs ticks, or an expiring curve hands it back) marks the
  root dirty as any other restyle does; the next build records it again and
  plans a new track over the new recording, as a re-planned CSS box gets
  one.

Limits: a document's text shaped into an `svg` root is not re-shaped when an
`@font-face` lands later, as for vector images; the viewport of a root
whose `width` or `height` is not an absolute length is the image rule's
300 × 150 default, not the box's size as in a browser; a point over a
recorded shape hits the root, not the shape; and a frame built for a change
elsewhere on the page plans and paints every root's recording again, item by
item, without recording it again (`docs/svg-dom-design.md` section 9 has the
cost).

## Layout host

Its `layout` module is the concrete `seldon` host: `Document::layout` flushes
styles then lays out with the single `LayoutTree` trait implemented on
`TreeArenas<T>`. Plain `NodeId`s identify nodes, and every engine entry
receives `&TreeArenas` alongside a separate `&mut DocumentLayoutState`; there
is no `LayoutTreeView`, session, or store adapter. After each completed
traversal, the exclusive damage harvest clones every visited element's primary
`Arc<ComputedValues>` into a per-node layout-style snapshot; layout/paint
borrow that snapshot with no `ElementData` borrow check or per-read `Arc` bump,
and the `Arc` keeps the value alive, so reads are always memory-safe. The
harvest descends wherever Stylo's dirty-descendants bits point *or* the
element's own snapshot identity changed — the latter covers initially styled
and freshly cleared (`display: none`) subtrees, which set no dirty bits. A
debug assertion at every snapshot read reports divergence from Stylo's live
primary style; release builds read the stale-but-owned snapshot instead of
crashing. Public computed-style access still uses Stylo's guarded borrow.
Layout and text state use ordinary exclusive Rust borrows with no runtime
borrow checking. Display dispatch routes flex/grid/linear/relative with
`display: none` hiding and a leaf fallback, text nodes through concrete Parley
measurement, and the W3C `position: fixed`/`absolute` containing-block rule
is expressed through the protocol's `position()` override: a box whose
containing block is not its box parent lowers to `fixed`, its parent records
only its static position, and the host lists it under the element that
generates its containing block (`layout/hoisted.rs`, a side table holding
entries only for containing blocks that have such boxes), whose algorithm lays
it out in its own absolute pass, in flat tree order with its own out-of-flow
children — css-position-3's order, which is also what makes every
css-anchor-position-1 acceptable anchor placed before its reader. A moved
subtree, which keeps its caches, has its listed boxes relaid so they
re-register; a box under a subtree relaid in place, whose containing block
above it does not run, and a box whose containing block is the initial one are
placed by the rounding tail. The exceptions are a box hoisted out of such a
subtree that can have a default anchor and whose containing block is a scroll
container, laid out against css-position-4's scrollable containing block,
and one that names a grid line and whose containing block is a grid
container, laid out in the grid area (css-grid-2 §10.1). Only that
container's own absolute pass computes either, so the in-place relayout
escalates to the whole-tree pass instead
(`hoisted::escapes_past_late_placement`, answered from the hoisted-box table,
which is keyed by containing block). `display: contents` elements generate no box: the
engine's `flattened_children` splices them out of every item collection, and
the host denies them containing-block, containment, skipped-contents, and
hoisting status and zeroes their `LayoutSlot` in the rounding tail (the
document element is exempt — Stylo blockifies it).
Replaced leaf content reads a closed `NaturalSize` value stored in lazily
allocated node content; its internal update path automatically invalidates the
affected cache path. Mutually exclusive literal text, natural size, and
test-only leaf metadata reuse the node's single nullable content pointer.
`Document::set_natural_size` and `Document::set_picture` are the public
replaced-content update seams (public because what a box presents is decided
above `terminus`, by the element that owns it). `set_picture` puts one
picture on the box — a URL, resolved against the image registry as a CSS
image is, or a picture one element owns — with its natural size or none;
`terminus` has no notion of an element's sources, of a placeholder, or of a
`load`. The embedder learns a URL's outcome from the URL image service
(`Document::request_image`, `Document::image_status`, and the
`(source, ImageStatus)` pairs `Document::apply_image_events` answers). A
change of the natural size invalidates layout; another picture at the same
size invalidates only the scene *unless* it is the call that makes the
element replaced or takes its picture off, because being replaced forces
`DisplayMode::Leaf` and hides every child — a layout input, not a paint one.
The natural size getter stays paint/layout-internal, setting an equal value
is a structural no-op, taking a picture off an element that has none is a
no-op rather than a conversion, and the DOM core still knows no tag names.
Each `DocumentLayoutState` entry owns one `LayoutSlot` containing the
measurement cache, static position, and durable rounded/unrounded results;
`Document::rounded_layout` is the public geometry query, while unrounded
geometry and cache contents stay internal (the cache probe is `#[cfg(test)]`).
`Layout` is non-`Clone`; rounding reads its `Copy` fields and constructs the
rounded record without duplicating the whole value. Style-driven relayout is
automatic (every style flush consumes harvested `StyleDamage` into
boundary-stopped invalidation); the internal invalidation funnel covers
mutations styles cannot see (content/child-list changes with identical computed
styles). Public mutation methods perform that invalidation themselves; only the
`layout-test-utils` feature exposes an explicit benchmark hook.

**Anchor positioning** (css-anchor-position-1; `layout/anchors.rs`,
`docs/style-assumptions.md` §28). `seldon` resolves every anchor function,
`position-area`, `anchor-center` and the fallback loop; the host answers which
element a query names and where it is, and keeps what must outlive one pass.
Style-derived state lives in `TreeArenas`' `AnchorRegistry`, maintained by both
style harvests (the flush's and the animation tick's), which report the
restyled elements whose style declares an `anchor-name`, an `anchor-scope` or
`position-try-fallbacks` (or declared one before): a **name index** (anchor
name → declaring elements, element → names, the set of `anchor-scope`
declarers) in the `ScrollTimelines` shape, so a lookup visits only the
elements declaring the name, with a **generation** per name (bumped when a
declaring element is restyled or freed; an epoch for `anchor-scope` changes
and relevance flips) and, in `DocumentLayoutState::anchor_buckets`, each
scoped name's definers partitioned by nearest `anchor-scope`, so a lookup
under a scope visits only the definers that can be in scope; and each
element's **position options**, cascaded
once per restyle with the fork's `Stylist::resolve_position_try` (Position
Fallback Origin + try tactic, base style first) and re-cascaded when a stylist
flush reports a referenced `@position-try` name in
`CascadeDataDifference::changed_position_try_names` (the style engine
accumulates them across flushes). The target lookup (§2.3) walks the
candidates: loosely matched tree-scoped names (`Node::scoped_name_tree`, shared
with the timeline lookup), `anchor-scope` both ways, a committed unhidden box,
and acceptability through the containing-block chain (the element generating a
candidate's containing block, recursively, until one shares the query box's
containing block and is in flow or an earlier absolutely positioned box); then
the nearest ancestor, else the last in flat tree order. Geometry is the
target's unrounded border box in the query box's containing-block padding-box
coordinates, translated by the box's **remembered scroll offsets** (§3.3).
Per-box state lives in one `DocumentLayoutState::anchored` table keyed by node,
with entries only for boxes `seldon` reported through `set_anchor_outcome`:
the last `AnchorOutcome`, the anchor queries its last committing pass read
(with their answers), its `RememberedScroll`, and its last successful position
option. The paint build reads the outcome and the remembered offsets from
there into the frame's **anchored slots** (`visual/anchored.rs`): each
anchor-positioned box that compensates for scroll, or whose
`position-visibility` can hide it, gets an anchored node in the space tree,
outermost of its own, carrying its default scroll shift and its visibility
predicates, sampled at compose and hit-test time (see
`docs/runtime-architecture.md` "Anchored boxes compose"). A box with position
options whose shift at the adopted offsets takes it from fitting to
overflowing is flagged `redetermine` (`Document::redetermine_scrolled_fallbacks`):
its next layout reads every option's anchors at the current offsets — the
current option included, so §6.5's loop runs — and records them as its
remembered offsets. **The settle loop**: a run lays
every out-of-flow box out after the anchors acceptable to it (the hoisted
order above), so it misses only an anchor that moved while the reader's
containing block was served from the cache (an in-place relayout deep in a
sibling, a `contain: strict` boundary). After every run
`Document::layout_pass` re-checks each recorded read — the found target's
rectangle when the name's generation is unchanged and the target keeps its
box, the whole lookup otherwise — invalidates the boxes whose answer moved and
runs again until every read is stable. Each anchor-positioned box earns that
re-run at most once per `layout()` (a set, as WebKit bounds its
layout-dependency loop), so the runs are bounded by the number of distinct
boxes whose reads went stale, not by a constant. A box that reads two anchors
whose moves surface in different runs goes stale twice even though §2.3's
dependencies are acyclic; that repeat is invalidated without earning a run,
which leaves the document dirty, so the next `layout()` continues instead of
staying a commit behind. The scrollable
containing block a box is laid out against is not a host query: the scroll
container's own algorithm computes it (its in-flow overflow, which no
out-of-flow box can grow) and hands it to its absolute pass in the same run.
The same step records remembered scroll offsets at
§3.3's recalculation points (a box's first report, and a fallback determination
that switched options). The last successful position option is recorded at
the rendering update (`Document::render`, after layout and before paint, as
§6.5.1.1 times it), after first forgetting it — and laying out again — for
boxes whose harvest noted a §6.5.1 fallback-sensitive change. §2.5 anchor
relevance is a clause of the `content-visibility: auto` determination
(`visual/relevance.rs`). Cost: a page without anchor positioning pays one
`is_empty` test per run and per adopted scroll, three field reads per
restyled element at the harvest, and nothing per frame; a page with some
pays, per layout, one lookup per anchor query (memoized within a box's
absolute layout) over the candidates its scopes admit, one rectangle per
recorded read in the settle check, and, per frame, one sample per anchored
slot.

## Visual order, paint and the committed frame

Its `visual` module owns the post-layout visual order: the full W3C
stacking-context predicate, CSS2 Appendix E paint order (a private flat
back-to-front `PaintOrder` of items with viewport-space transform matrices and
overflow/`contain: paint` clip chains that honor containing-block escape),
transform resolution (transform + transform-origin + parent perspective, always
flattened — the fork has no authorable `preserve-3d`), and reverse-paint-order
hit testing (`Document::elements_from_point{,s}`, `CommittedFrame::hit`, and input targeting, pure
reads of the frame the last render retained, honoring `visibility`,
`pointer-events`, border-radius, overflow/`contain: paint` `ClipNode`s,
CSS `clip-path` `ClipPathNode` chains per W3C CSS Masking 1 §6.1, and
inverse-matrix point mapping over contiguous 32-item same-`SpaceId` spatial
AABB `HitChunk`s built lazily in `OnceLock` on first hit query with lazy
per-query space/matrix inverse caching and an identity/`Translate` fast path). It walks
the same flattened box-tree the layout host feeds the engine, so
`display: contents` dissolves identically in paint and hit order. Group-effect
stacking contexts (`opacity`, `filter`, `clip-path`, `mask`, plus the
storage-only blend/isolation triggers) additionally surface as `RenderLayer`
entries — preorder, parent-linked, each with the establishing element, its
world transform/size, and the contiguous item range the group encloses — which
is what the document-owned Painter composites; `clip-path` clips hit testing
along its layer chain (`ClipPathNode`), while `opacity`, `filter`,
`backdrop-filter`, and `mask` still do not affect hit testing (recorded limit). Lynx-specific hit-test policy (hit-slop,
`user-interaction-enabled`, event-through) belongs to the future runtime-policy
layer, never here.

**`content-visibility: auto` relevance is decided here**, not in layout and not
by a host. `render` claims one commit id, builds the paint order, and asks
`visual/relevance.rs` whether each `auto` element's own border box still
reaches the region *that frame's culling* admits — the walker's own
`CullPlan::admits_box`, which `plan_frame`'s first cull test also calls, over
the same resolved clip chains, `ScrollSlot::encode_window`s and group blur
reaches, so "relevant wherever its contents could paint" holds by
construction. The build records an `AutoBox` (node, world transform, size,
clip, compose space, enclosing group layer) for every `auto` element it
reaches, independently of the item list: a `visibility: hidden` element emits
no item and still has to be determined, or its `visibility: visible` contents
would never lay out. A flip invalidates layout through the ordinary relayout
machinery and the frame is rebuilt under the same commit id, at most four
times. The exception is a flip of a box that skipping cannot change
(`skipping_moves_nothing`): its change is still queued, but it invalidates
nothing, and a pass whose flips are all of that kind ends the loop. Such a box
is size-contained by its own `contain` or `container-type` and has no last
remembered size, so its `contain-intrinsic-size` lengths size it whether it
skips or not. It is not replaced, and it is a flex, linear or relative box
the layout host lays out as an empty leaf when it does not skip
(`lays_out_as_empty_leaf`: no box children, no `aspect-ratio`), with no
`width` or `height`, no non-zero minimum and no maximum, so nothing inside
lays out or paints and the host's skipped-contents path and its empty-leaf
path give it the same border box. The two paths can still
disagree on its content box when a stretch or a flex size is below its
intrinsic size, so its overflow must be `clip` on both axes and it must run no
transform animation: then no reader sees the content box (a parent adds a
child's content box to its scrollable overflow only for `overflow: visible`,
and only a scroll container or a transform curve's extent reads its own). Since
nothing lays such a box out again at its flip, its layout cache keeps the
`content_size` the other path computed. A transform animation that starts on
the box later restyles it without a layout (a transform change damages
overflow, not layout), so the build takes the curve's moving extent from that
size, and when the extent's area exceeds `MAX_MOVING_EXTENT_VIEWPORTS`
viewports the animation is refused for export and ticks on the main thread
instead of in the painter until a layout of the box replaces the size. That
costs performance only, and only for a box whose two paths disagree on its
content box. The frame built before such a flip is the frame the next build
would make, but for the empty clip scope that a box which does not skip
enters. A lazy `<list>`'s
placeholders are such boxes (`crates/bobcat-core/src/main/tree/list.rs`),
unless their list carries `l-list-unanswered`, under which they are not
size-contained and each of their flips costs a pass.
A later pass asks the elements no pass has decided yet and asks again
the ones an earlier pass confirmed skipped — a reveal swaps a box's
`contain-intrinsic-size` for its real size and moves every box after it — but
only whether they are now relevant, so each element's bit still moves at most
once per commit. A frame published at the cap with a reveal still owed asks
for main-thread ticks (`CommittedFrame::needs_main_ticks`), and the host's
next frame tick calls `Document::resume_relevance` to continue it. A lazy
`<list>`'s placeholders are size-contained, so a revealed one keeps its
estimate and a pass reveals only what the region holds; without that, a
revealed placeholder would lay out at 0, and the placeholders after it would
enter the region, a few per pass, until the cap. A list whose `componentAtIndex` has built no cell for
some placeholder has that size containment taken off all its placeholders on
purpose, so the region does reach the next ones (`l-list-unanswered`,
`crates/bobcat-core/docs/element-papi.md`). The bit
itself is layout-side per-element state in a slot-keyed side table on
`TreeArenas` (`layout/relevance.rs`) — never a Stylo `ElementState` and never a
restyle trigger — read through `StyleView`'s `CoreStyle::skips_contents`
override, which is the single answer the layout host, the relayout
invalidation walk, the paint-order build and the stacking predicate all take.
A page with no `auto` element pays one `is_empty` test per render. Its
counterpart is the **last remembered size** (`layout/committed_box.rs`), which
decides what a box that skips is sized *from*: the layout host records a box's
content box after every committing run in which it had no size containment,
and `StyleView` substitutes it into `contain-intrinsic-*` once the box starts
skipping, so a revealed row that goes back off screen keeps the height it
rendered at instead of collapsing to its estimate.

`Document<T>` owns one private concrete `Painter`
(`crates/terminus/src/paint/painter.rs`), including its reusable walk scratch, its
retained `DisplayList`, and the `Arc<CommittedFrame>` it retains. Visual
invalidation uses a four-state `VisualDirty` lattice (`Clean`, `PendingStyle`,
`Paint`, `Full`): structural DOM, layout, scroll, focus/blur, relevance, SVG, and
`PaintOrder`-cached style mutations mark `Full` (rebuilding `Arc<PaintOrder>`);
pure paint updates (`color`, `background-*`, `outline-*`, image
arrivals, editing caret/selection changes, devtools highlights) mark `Paint`
without leaving `PendingStyle` or `Full`; and style-invalidating setters
(`ensure_snapshot`, `update_element_state`, inline-style setters, attribute
writes) upgrade `Clean | Paint -> PendingStyle` while keeping `Full` as `Full`.
The four harvest sites (`harvest_style_damage`, `harvest_animation_damage`,
`apply_anonymous_boxes`, `restyle_backdrops`) resolve `PendingStyle` through
`Document::record_harvested_visual_dirty`: `StyleDamage::from_style_change`
never downgrades Stylo's `RELAYOUT`, `RECALCULATE_OVERFLOW`, or
`REBUILD_STACKING_CONTEXT` damage to `REPAINT`, keeps `REPAINT` only when
`!paragraph_limits_changed && is_paint_only_change(...)`, and upgrades any
`REPAINT` with `!is_paint_only_change(...)` (`opacity`, `filter`,
`backdrop-filter`, `mix-blend-mode`, `pointer-events`, `visibility`,
`inherited-svg`, etc.) to `REBUILD_STACKING_CONTEXT` (`Full`).
`flush_styles_with_damage_sink` also resolves any remaining `PendingStyle` (for
example from unmatched or detached setters), and `render` asserts
`self.visual_dirty != VisualDirty::PendingStyle` before frame selection. On
`VisualDirty::Paint`, `render` reuses the retained `Arc<PaintOrder>` when its
`paint_order_commit_id`, viewport, device pixel ratio, and every `ScrollSlot`
offset still match, skipping `build_frame_with_relevance` and invoking
`FramePainter::paint` under a new `commit_id` (checking `paint_order_commit_id`
in `assert_visually_fresh` so stale `PaintOrder`s still fail closed).
`render`/`needs_render` own retained-scene scheduling without publishing that
epoch. `commit` publishes the same retained `Arc`, whose tables answer hit tests
and scroll-chain walks with no document; `committed_frame` hands it back, and
`scene` lends a guarded shared borrow. There is no renderer type parameter,
`DocumentRenderer` trait, `with_renderer`, public Painter, public visual epoch, or
public paint-order constructor.

A build fills the tables of a frame an earlier commit retired, cleared with
their capacity kept, so a page whose shape has settled commits without
allocating them again. A retired frame nothing else holds is reclaimed when it
retires. One a reader still holds (the published channel until the next
publish, the presenting painter until it adopts the next frame) waits as the
painter's retiring frame, and the next build or paint reclaims it once that
reader has let go; a frame still shared is never cleared. So at rest the
document keeps the storage of two frames, the committed one and the one
before it, not a third set of spare tables beside them. The build's own
scratch stacks are kept between builds the same way. A positioned box that
forms no stacking context collects its records into a pooled stream until its
stacking context emits them, and a stream holds its first record inline: the
Lynx UA sheet makes every element `position: relative`, and most such streams
hold one record, so a heap block per stream would be one allocation per
element.

**The frame is baked unscrolled** and carried split — per-space scene fragments
plus a compose program — so a consumer composes at its own current offsets per
`ScrollSlot` and a scroll recomposes instead of recommitting, for as long as
every offset stays inside its slot's `encode_window`. A slot's
`viewport_axes` maps its local scroll offsets and encode window through the
container's transform, so a scaled or rotated scrollport moves content in the
same coordinate system as its sticky offsets. `Document::scroll_to` is how a
consumer's offsets reach the document (Bobcat's main thread calls it for every
offset the painter posts): a scroll the retained frame's slot can still
compose invalidates nothing, and one past that slot's `encode_window`
(`CommittedFrame::covers_scroll_offset`) makes the frame stale, because past
it there is no encoded content to compose and no `auto` box was determined
for it. One still inside but past half the window's remaining headroom
toward an edge is `ScrollSlot::recenter_due`, and the consumer answers it with
`note_scroll_windows_stale`, whose commit re-centers the window before the
painter reaches its edge. `CommittedFrame::slot_of` is one lookup in the
node index the commit built. Composition is the one render path: `compose_into` replays
the whole program into one flat scene at those offsets, and nothing is retained
per scroller. The replay leaves out what cannot reach the target — the frame's
device viewport, or the size `compose_target_into` names — from the bounds the
commit gave each fragment's chunks (`DisplayList::seal_bounds`) and the boxes
of the pushes and image draws, so the encode window's headroom costs the
rasterizer nothing until it scrolls into view. A scroll container is no stacking context by itself, as on the
web (see `runtime-architecture.md`). Composite animations ride the same split:
an element whose `opacity`/`transform` animation set exports publishes an
`AnimationSlot` curve — a clone of that stylo state — which the consumer
samples at its own timeline reading through stylo's own sampling code. The
sampled values are the ones the main thread's cascade commits at the same
instant whenever both sides iterate from the same animation state (start times
accumulated over several main-thread ticks can differ in the last bit), and
composed geometry agrees with a commit to f32 rounding. What moves at
composition is recorded as one compose space tree (`visual/space.rs`): scroll,
sticky and animation nodes in containing-block order, each applying one affine,
with every fragment, push, image draw, item, clip and filter entry naming its
innermost node. An element's own box, clip and effect layer take its *box
space* — inside its own sticky and animation nodes, outside its own scroll node
— and its content the *content space* inside that scroll node. A record's map
is the product of its path's node affines, root first, formed in one place
(`SpaceSamples::css`) that composition, filter bakes and hit testing (inverting
it) all read, so a scroll container, a sticky box or a clip inside an animated
subtree moves exactly as a fresh commit would place it.
`docs/terminus-link-api.md`'s "Retained visual output" row is the authoritative
description of the whole surface.

**Sticky positioning also resolves in that compose path.** A private constraint
table records each sticky box's normal geometry, physical insets, containing
block, and nearest scrollport per axis. Grid items retain their grid area as
the containing block; a direct child of a scroller can move through its scroll
content. Sticky offsets are evaluated from the consumer's live scroll offsets,
shared by painting, clipping, hit testing, and the document's bounding-rectangle
query. Descendants inherit the motion through their containing-block chain,
so viewport-fixed descendants still escape it. Culling preserves possible
sticky travel across the frame's encode window, including a header whose
normal-flow position has scrolled out of view. A sticky box inside or around
a compositor-exported animation keeps it exported. Its constraints are solved
in layout space from scroll offsets, which no transform changes; the solved
shift is mapped through the committed parent transform and applied by the
box's own sticky node at its place on the space path, so an enclosing
animation's delta maps the shifted box, and the shift carries an animated
descendant along with its delta. Inline sticky atoms inside a paragraph are
not pinned: the paragraph paints them, and the sampling covers only boxes with
items of their own.

`filter: blur()` and `backdrop-filter` add the one conditional step in front of
that path, and they share it. `CommittedFrame::filter_groups()` — empty unless
the page uses one of them — carries per entry a device-pixel σ and rect plus a
range of program ops, and `FilterGroup::is_backdrop` is which of the two an
entry is.

A **`filter: blur()` group**'s rect is already 3σ larger than the group's
content, so the bake's clamped edges read transparent black, and its range is
the ops the entry encloses, bracketed by `PushFilter`/`PopFilter`. A
**`backdrop-filter` entry**'s rect is exactly the element's transformed border
box — the crop filter-effects-2 applies before filtering, with no margin
because the property enlarges no ink overflow — and its range points
*backwards*: every op from its nearest Backdrop Root ancestor's content start
up to the element's own scope open, which is exactly "everything painted before
the element inside that root". The entry also records which root that is
(`compose::BackdropRoot`), because it decides what the range was painted over:
nothing inside a group, whose own pixels start empty, and the canvas under the
document root's image. The canvas is the composite render's base colour rather
than a program op, so `FilterGroup::reads_canvas` tells the bake to render
over it, and such an entry is recorded even over an empty range. Its one op,
`PushBackdrop`, is recorded
innermost inside the element's own layers and before any of its items, so the
element's `opacity`, `clip-path`, `mask-image` and `filter` apply to the
backdrop and to the element together.

Neither op encodes anything without a texture, so one program serves both
readings: `compose_into` takes a `filtered` table and, where one exists, draws
a group's texture in place of its ops or a backdrop's through the element's own
rounded border box; where none does, a group replays its range raw and a
backdrop draws nothing, which are the documented *unfiltered* fallbacks a
GPU-less consumer, `Document::scene()`, and an entry past the memory budget all
take. `CommittedFrame::bake_filter` replays one entry's range into an offscreen
scene with the entry's own space divided out, since that space is applied when
the texture is drawn; for a backdrop it then pops the layers the backward range
left open and draws the list's pre-blur passes over the whole bake rect. The
whole commit stays device-free and recyclable: the entry table is reclaimed
with the frame's other tables.

Because a `filter: blur()`'s 3σ ink margin has to survive the viewport edge,
the walker inflates a filtered layer's bounds *before* intersecting them with
the viewport, and inflates the cull region by the sum of 3σ over every
enclosing filtered layer. `backdrop-filter` inflates nothing. Either way σ is
scaled into viewport pixels by the arithmetic mean of the two singular values
of the element's local-to-viewport linear map (read off
`Affine::nuclear_norm_squared`) — exact under rotation and uniform scale, one
isotropic number under a non-uniform scale or a skew (recorded limit).

An ancestor's `overflow` clip cuts a filter's output, not its input. A scope
whose element has `filter` or `backdrop-filter` opens inside the links of its
own clip chain — the output clips, pushed outside its layers — and its
content pushes only the links below them; every other scope re-pushes whole chains so a fixed
descendant of an `opacity` group escapes the group's ancestors' clips. Culling
follows the same split, coarsely: inside a blurred group only the links below
the innermost blurred group's own chain take part in the cull test and hold
moving content, since those cut before any blur; the links from that chain
outward cut blurred output, which the blur spreads back past them, so they are
left out and the grown viewport bounds what encodes.

The Backdrop Root set is filter-effects-2's list — `filter`, `opacity < 1`,
`mask`, `clip-path`, `mix-blend-mode`, `backdrop-filter`, and the root element —
plus an element with a current `opacity` animation, exported or not, at every
reading: Web Animations makes it act as `will-change: opacity`, and a
descendant's backdrop range fixed at commit is composed at every instant of an
exported curve. It is a separate predicate (`walker::is_backdrop_root`) rather
than `stacking::needs_group_rendering` because that one also answers `true` for
`isolation: isolate`, which the spec's list does not contain. `will-change`
roots are **not** honored, which is the one observable gap: `will-change` is in
the fork's author grammar, so a `backdrop-filter` element inside a
`will-change: opacity` wrapper reads through that wrapper where a browser would
stop at it. Ruled, and recorded in `docs/tracking/deviations.md`.

The image seam is the `FrameImages` trait in `crates/terminus/src/render/image.rs` —
`describe(picture, ImageSizeHint)`, `take_frame(id)`,
`want(picture, ImageSizeHint)`, `retain(drawn)` and `release(pictures)`, none
of which may block — with `ImageReports`, `ImageInbox`, `ImageEvent` and the
`NoImages` no-op store beside it, and an associated `PlatformFrame` type
(`Infallible` for every store today; the painter accepts no other). An image
draw names its picture by a `PictureKey` (`crates/terminus/src/render/picture.rs`):
`Url`, the source the page wrote, shared by every draw of it, or `Id`, a
process-unique `PictureId` one element owns (`Document::set_picture`, which
also gives the element its natural size; the document holds the key and that
size, never a frame). A describe answers the bitmap's descriptor, its pixels
when the store holds them, a `generation` that changes exactly when its pixels
do, and the instant it next changes by itself when it knows it. An `Id`
picture's frames come from a `PictureSlot` its producer publishes into from
any thread; the painter takes the newest one when the generation differs from
the one it drew, writes it into the picture's own texture, and drops it. A
picture the store answers without pixels and the rasterizer holds no upload of
draws nothing and is wanted; the store restores it off the painter's thread,
and the painter's next adoption takes the pixels with no commit (the module
docs and `painter/images.rs` say how). What a commit's draws resolve to is a
third term of the painter's compose key, and each `filter`/`backdrop-filter`
bake keys on the bitmaps its own range draws, so a new frame or an arrival
recomposes the target and re-bakes only the bakes that draw it. The document
requests sources through `take_wanted_images`, receives answers through
`apply_image_events`, retains no pixel and never learns of an eviction, a
restore or a frame: the store is the consumer's, handed to `scene` and to the
bake path per call.

The private `painter`/`walker`/`paint`/`shape` modules turn the paint order
into the retained display list (`paint::display_list`: shapes, paints,
clips, layers and glyph runs as drawing semantics, replayed by
`render::sparse` into `vello_gpu` per render). Item clip chains diff against
its layer stack;
`RenderLayer` scopes composite opacity, filters, clip paths, and masks, or
one recorded layer push of an `svg` root (`LayerKind::Svg`); box
fragments paint shadows, backgrounds, replaced content, borders, outlines, and
retained Parley glyphs, and an `svg` root's recorded paths and text paint as
items of their own (`paint/svg.rs`). Internal style access is `Document::paint_style`
(post-flush, no `Arc` bump), geometry is the rounded layout, and the document
Device supplies viewport/DPR so paint cannot disagree with layout. The
authoritative paint limits are recorded in `crates/terminus/src/paint/painter.rs`;
DOM-aware paint tests and the paint benchmark live under `crates/terminus/tests` and
`crates/terminus/benches`.

**The box tree record** (`visual/box_tree.rs`) is what a consumer on another
thread reads for which boxes are rendered and where (`docs/observer-design.md`,
"Frame part: the box tree"). `Document::set_box_tree_recorded(true)` sets a flag
on the document's `FramePainter` and marks a full visual change;
`set_box_tree_recorded(false)` clears the flag and marks nothing, so turning
the record off owes no frame and the committed frame keeps its tree until the
next paint-order build. While the flag is set, `build` instantiates the
builder with a recorder, and with it unset with
`()`, whose visits are empty, so the off path tests the flag once per build.
The builder visits a box where `collect_child` resolves a flattened child of
its box parent, and visits the document element and each rendered top-layer
element as roots, a top-layer element after the document element's subtree
with no parent; `::backdrop` boxes are not visited. A visit records the node,
its box parent and the child's index among the parent's flattened children;
because stacking-context members are built after their siblings in `z-index`
order and in-flow children are ranked by `order`, the visits are in paint
order, and `Visits::finish` sorts siblings by that index and writes the boxes
in pre-order. The record is therefore the flat tree of rendered boxes in tree
order: slots resolved, `display: contents` dissolved into the nearest box,
`display: none`, hidden layout slots and skipped contents absent, anonymous
block boxes present and flagged. A paragraph's layout hides the slots of
inline boxes and nested Lynx text elements that carry no atomic box, so where
the walk meets such a child the recorder visits that inline content and its
inline descendants itself, leaving out a descendant with a flat-tree ancestor,
up to its box parent, whose CSS `content` strings replace it in the paragraph
(the rule `paragraph::paragraph_of` applies). Each visit of a box whose contents are laid out
(not a `Leaf`, contents not skipped, children not replaced by CSS `content`)
also records the text nodes among its children
(`TreeArenas::for_each_flattened_child_with_text`, the layout children with
text kept and `display: contents` dissolved), each sorted after the element
children that precede it. A `display: contents` child whose CSS `content`
strings take its place in the paragraph (Lynx's `raw-text`, whose UA rule is
`content: attr(text)`) is not dissolved: it is recorded as a text box in its
place, and its style goes into the side list below. Each `RenderedBox` (24 bytes) holds the node, its
parent's index, its `ElementBox` item's index, its own scroll slot, and the
anonymous, inline, text and invisible (computed `visibility` other than
`visible`; for a text node, that of its flat-tree parent, whose style its text
inherits, and for a `display: contents` text box, its own) flags, and a clips-children flag
(`RenderedBox::clips_children`) set when `build::clipped_axes`, the predicate
`enter_element` pushes a `ClipNode` from, clips both axes. A box clipped on one
axis only is not flagged, because a consumer that leaves out a child lying
wholly outside a flagged parent's rectangle would drop a child still visible
along the other axis; `clip-path` is not flagged, because its shape can reach
outside the border box. For each box whose CSS `content` strings replace its
children, a side list sorted by box index holds the element's computed style
(`Arc<ComputedValues>`), and `BoxTree::generated_pieces` visits those strings
in place. On a Lynx page that is every `raw-text` and every `<text>` with a
`text` attribute, so the build adds one reference count per such box instead
of copying each string of the page; the style is immutable, so the frame keeps
the strings it was built from after a restyle. Keeping the list apart from
`RenderedBox` keeps every other box at its size. The record is an
`Arc<BoxTree>` in `PaintOrder`, so a paint-only commit that reuses the order
publishes the same `Arc`. `CommittedFrame::box_scrolled_by(index)` answers the
slot that scrolls a box's item: the item's `slot`, which for a scroll container
is its own slot, replaced by that slot's `parent` in that case.
`CommittedFrame::box_rects(offset_of, animation_now)` samples the frame's
animation, sticky and anchored nodes once (`PaintOrder::sample_spaces`, which
hit testing also calls), and `BoxRects::rect(index)` maps the item's four
corners through its committed matrix (`hit::item_corners`, which the hit
chunks' bounds also use) and its space's `SpaceSamples::css` map, answering the
axis-aligned bounding rectangle in viewport CSS pixels, or `None` for a box with
no `ElementBox` item: a `visibility: hidden` box, inline content and text.

With the `devtools` cargo feature, `Document::set_node_highlight` stores one
`NodeHighlight` (a node and four colours) and marks the document as needing a
render when the value changes. `walk_within` (`paint/walker.rs`), after it has
closed every scope and popped every clip, finds the node's `ElementBox` item by
a linear scan of the paint order and `paint/highlight.rs` records up to four
fills: the content box, then the padding, border and margin areas as even-odd
rings, each skipped when its colour's alpha is zero or the area is empty, the
margin box built from the rounded layout's margins with negative margins taken
as zero. The fills go into the item's own compose space under the device
pixel ratio times the item's matrix, so painter-side scrolling and exported
animations move them with the box; no ancestor clip applies to them. They are
in no paint item, so hit testing, content detection and container timing do
not see them. A node with no `ElementBox` item draws nothing. Without the
feature the field and its check do not exist.

The crate also owns the DOM-free render floor absorbed from the former `pulsar`
crate (2026-08-04): the `render` module holds the `FrameImages` trait
(re-exported at the crate root) and the `render::gpu` wgpu
render-to-texture/readback backend (`gpu::Headless`, plus the
`SharedGpu`/`read_texture` seams the painter's window builds
against), over the one rasterizer `render::raster::Raster` (`vello_gpu`'s
sparse strips, `render::sparse`). Every target in a process — each `Headless`
and each painter window — draws through one `render::gpu::SharedGpu`: one wgpu
device and queue, a per-format pool of `vello_gpu::Renderer`s with their paired
`Resources` in `render::sparse::SharedRaster`, and one table of uploaded
bitmaps, so a bitmap two views draw is uploaded once. A target returns its
pair on drop, one idle pair per format is kept, and the next target of that
format reuses it. The pool starts empty. A target checks out the pair for its
own format when it is built — `Rgba8Unorm` for a `Headless`, the surface
format `WindowGraphics::from_surface` picks for a window (`Bgra8Unorm` on a
macOS `CAMetalLayer`, which offers no `Rgba8Unorm`) — and renders everything
in that format with it: a window's filter, vector and fragment bakes are
textures of its surface format, and a capture renders into one and is read
back as RGBA. `vello_gpu` samples a `Bgra8Unorm` bake as it samples an
`Rgba8Unorm` one, so no renderer is built in a window's first draw or in its
first frame that bakes; a second renderer would compile its shaders inside
that frame and stay allocated for the window's life. The blur pipelines are
built at the first blur, and the premultiply pass at the first straight-alpha
upload. A canvas surface checks a pair out per render. A release build clears wgpu's `InstanceFlags::VALIDATION_INDIRECT_CALL`, whose
two compute pipelines every device request would otherwise compile; nothing
here makes an indirect call. Window presents
(`WindowGraphics::render_and_present`) draw every frame directly into the
acquired swap-chain texture (rendering unscaled — cropped or clear-padded —
during live resize until surface reconfiguration). When `animation_now` is
active, `Painter` compares sampled `SampledAnimations` alongside the compose
key. A window frame whose key and samples equal those the window presented
twice in a row (a delay phase, a `steps()` plateau, a clamped scroll
timeline, a rAF wait that changed nothing) acquires no swap-chain image and
renders and presents nothing: `begin_draw` reads the clock without waiting on
the swap chain and samples, and only a frame that will render acquires first
and reads the clock after it. The exception is a frame `begin_draw` handed out
without an image whose key changed before `finish_draw` (a gesture tick that
scrolls, for example): `finish_draw` acquires then and renders at the clock
read before that acquire. One present does not let a frame skip, because
wgpu drops a present's status: a present Vulkan rejects with
`VK_ERROR_OUT_OF_DATE_KHR` shows only at the next acquire, where
`WindowGraphics::acquire` finds the swap chain `Outdated` or `Suboptimal` and
reconfigures it, or `Lost` and fails the draw. The painter therefore counts
the window's presents of the composed state (`Shown`): a frame that changes
the composition presents it once (`Once`), the first unchanged frame after it
acquires and presents it again (`Twice`), and only later unchanged frames
skip, so a rejected present is seen by that acquire rather than leaving the
composition before it on screen until the plateau ends. A plateau (the
unchanged frames after a change) shorter than two frames therefore saves
nothing, since the frame after each change presents again: a composition that
changes every second vsync renders on every vsync, where one present per
composition would render on every second one. A running animation
changes its composition every frame and never reaches `Twice`, so
`begin_draw` does not sample its curves for the check. The check is skipped
while a fling, glide, bounce or auto-scroll moves, because that frame's own
scroll tick changes the key after `begin_draw`. Leaving an acquired image
unpresented would not take its place: discarding one is a no-op on wgpu's
Vulkan swap chain, so the image would stay acquired. What a capture composes
counts as not presented (`Not`), so the window presents it twice too. A
redraw for a drawable that may be lost or stale renders the composed list
again. `refresh` takes `Twice` back to `Once`, so a refresh and the end of an
occlusion, which calls it, take one present, and so does a resize that keeps
the physical size. A resize to a new physical size recomposes, because the
composition is kept for one frame size, and so do lost pixels, because the
painter then marks the commit's bitmaps stale and the next adoption describes
them again under a new revision: each takes the present of the change and,
when a later frame is drawn, its confirming present. So does an attach, which
drops the composition, so its first frame composes anew. A window that owes no
further frame (no animation and no pending redraw, as on a still page after
its last commit) presents once and stays at `Once`, so a present Vulkan
rejects then is seen only at the next frame the window draws; this was the
case before the skip existed too, since a still page draws no frame after a
change. The painter owns the surface and learns no
present's outcome, so a window host calls `refresh` when it learns of an
output, adapter, display-mode or HDR change. A capture renders the composed
list into a texture of the window's format made for its readback and dropped
after it. A window therefore holds
no window-sized texture of its own; keeping one would turn those redraws into
blits, but would keep 5,266,560 bytes (390 × 844 CSS px at scale 2) for the
window's life after the first such redraw. The stack is held weakly and goes with the last target; a native one is
process-wide, a wasm32 one per thread. A window whose surface the shared
adapter cannot present to gets a stack of its own. Each target's `Raster`
keeps its own scene, replay caches, bound textures, and an exclusive
`(Renderer, Resources)` pair checked out from `SharedRaster`'s per-format pool
(returned on drop). Both replay (including `vello_gpu`'s `glifo` glyph atlas,
enabled by default with lazy `512×512` pages capped at 32 native / 16 wasm32)
and render run lock-free on the target's thread without serializing concurrent
targets; device-free replays (`StripScene` and `render::sparse::canvas::encode`)
stay on outline replay (`resources: None`). Every submit on a
stack holds `SharedGpu`'s submit lock shared: `SharedGpu::submit`, a window's
present (wgpu submits the surface texture's transition), and the
`vello_gpu` render call, which submits each glyph atlas page it draws before
the frame's encoder. A window's surface configuration holds the lock
exclusively, because wgpu fails a configuration when another thread submits
while it waits for the device to go idle. A bitmap is pinned
while a live target drew it in one of that target's last four bitmap-drawing
renders, and a target going away drops its pins. A painter also leases the
uploads of the bitmaps its adopted commit draws (`render::sparse::BitmapLeases`):
a leased upload is kept whether or not it was drawn recently, which is what lets
the painter and its host drop the CPU pixels of a bitmap once its upload exists.
An upload is keyed on the bitmap's descriptor alone — one upload serves every
sampler a frame draws it with — and its pixels are read on a miss alone. A
picture an element owns is keyed on its `PictureId` instead: one texture under
one texture id, rewritten in place by the painter when a frame of the same size
is taken and replaced by one of the new size, under the same id, when it is
not, and leased by the painter while its commit draws it. Every
bitmap is a texture of its own, bound and sampled whole as an external texture,
so a nearest-neighbour draw (`image-rendering: pixelated`) samples at the
position computed. `vello_gpu` 0.5 has no image atlas (removed in 0.4; its atlas holds
glyphs only), and samples at most one external texture per strip draw
(`EXTERNAL_TEXTURE_SLOT_COUNT`): strips that alternate between two textures
are split into runs, one draw call each. Fonts with `sbix`/`CBDT` bitmap
strikes (`has_bitmaps`), `ColorGlyphs::Mask` runs on `COLR` fonts, and
un-atlased runs route to `Glyphs`/`GlyphScene` (using per-font table flags cached
in `Replay`), where a decoded PNG bitmap glyph is drawn as a bitmap from the
bitmap table, since `vello_gpu` draws no pixmap image: the target's replay caches
keep its pixels in one blob per distinct content
(`render::sparse::GlyphBitmaps`, dropped 64 renders after its last draw), so the
glyph keeps one upload across renders. A color glyph
— that bitmap, or a `COLR` glyph — draws in its own colors whatever the run's
paint is, its alpha included. That is a ruling (user, 2026-12-02), from CSS
Color 4 §3.2: `color`, including its alpha component, has no effect on color
glyphs, and only a `COLR` palette entry 0xFFFF takes the foreground color,
which glifo resolves from the run's paint. A glyph run records how its color
glyphs draw (`paint::display_list::ColorGlyphs`): `Own`, the default, draws
them as above, and `Mask` draws each as its alpha filled with the run's paint.
`paint/text.rs` records `Mask` for every `text-shadow` pass, so a shadow is the
glyph's shape in the shadow color, as Chromium, Gecko and WebKit draw it, and
for the ink pass of a gradient `color`, so the gradient fills the emoji's
shape, as web-core's lowering of that `color` to `background-clip: text` with
a transparent `color` renders in Chromium. The `text-stroke` pass,
`background-clip: text` (which reads only the glyphs' alpha) and every canvas
text draw keep `Own`. The replay (`render::sparse::GlyphMask`) draws a `Mask`
color glyph into an isolated layer clipped to its area — the bitmap's
rectangle, or the area glifo clips a `COLR` glyph to at the outermost level of
its own pushes — and fills the run's paint over that area under a `SrcIn`
blend layer before the layer closes; `vello_gpu` takes a destructive blend
only as a layer's blend mode, not as the scene's. Outline glyphs draw the same
in both. The render target, readback buffer, filter bakes, vector raster cache
and fragment tile cache stay per target.

From a commit's second render on, the fragment tile cache
(`render::fragment_textures::FragmentTextures`) bakes the visible tiles of
eligible fragments into textures that the composition draws in place of the
tiles' items. Each bake is a `vello_gpu` render submitted on its own. Its
uploads go through the renderer's staging belt: a chunk is reused only after
the GPU has finished the bake that wrote it, and the belt keeps every chunk it
has allocated, so the footprint grows with how many bakes are in flight. A
render therefore waits for the GPU after every fourth bake
(`BAKES_PER_GPU_WAIT`). Measured on 2026-12-13 with the release `measure`
example at 390x844 and device-pixel ratio 3 (medians of five interleaved runs,
footprint in MiB after 40 forced frames), long-list baked its 51 visible tiles
in one render and ended at 75.4 MB with the wait and at 105.2 MB without it,
where eight a render had ended at 75.2 MB. A wait after every 8 or 16 bakes
ended at 82.6 and 85.8 MB; one after every bake or every second bake ended
about 3 MB lower but took the render's bakes from 14 to 17 ms to about 26 and
20 ms. On WebGPU the wait returns at once, so there it bounds nothing.

Bakes also draw on an allowance the target carries across renders and commits,
which limits the work spent on tiles whose commit may soon be replaced. A screen
often shows tens of tiles, because what a clipping element paints is a fragment
of its own and the Lynx UA sheet clips most elements: at 390x844 the showcase
benchmark cards showed up to 100 tiles (countdown), 136 (complicated-text, of
which the 32 MiB cap holds 46 at ratio 3 and 99 at ratio 2), 51 (the long-list
cards), 46 (user-info-list), 20 (image-text-waterfall) and 11
(image-text-list). The allowance holds 128 tiles, above the 99 that are the
most one screen baked. A render that follows 0.1 s without a render
(`FULL_REFILL_GAP_SECONDS`, three frame intervals of a 30 Hz animation) starts
with it full; any other regains two tiles per 60 Hz frame interval since the
previous render and at least two per render. A navigation, a whole-page change
or a scroll after a pause therefore bakes its whole screen on its first render
that bakes, and a scroll, a fling or a composited animation that keeps
rendering bakes what that render left and then two a frame, in the compose
program's order; the missing tiles past it draw as vectors, as the tiles past
the cache's byte cap do. Tiles live as long as their commit, so a render that
the previous commit's render count predicts to be its commit's last bakes
nothing, and a commit that outlives that count bakes again: a page that commits
every second render (JS animation, a lazy list filling cells while it scrolls)
bakes no tile that would be drawn once, and one that commits every third render
bakes on each second render from the allowance, which once spent gives the six
tiles three frames regain.

Against the earlier allowance of eight tiles that regained two a frame, measured
the same day (forced frames, which come faster than 60 Hz, so the allowance
regains two per render there; medians of three interleaved runs): after a second
without renders, every showcase card whose screen stays one commit baked that
screen in its first render that baked, at ratios 2 and 3, where the long-list
cards had taken 23 renders, user-info-list 20, image-text-waterfall 7 and
complicated-text 20 at ratio 3 and more than 40 at ratio 2. After 40 frames the
footprints were within 6 MB of the earlier ones except on three cards that had
baked more by then: complicated-text at ratio 2 (102.5 against 93.1 MB, and 97.4
against 100.8 MB after 200 frames, once the earlier allowance had baked the same
99 tiles), clear-long-list at ratio 3 (75.5 against 65.4 MB; it baked its 51
list tiles before the card cleared the list, against 18 to 28) and countdown
(99.6 against 70.5 MB at ratio 2; it commits every few renders, baked 95 tiles
on its first render after that second and 206 over the 40 frames against 86, and
so held 30.7 MiB of tile textures, the cache's cap, most of them recycled
textures waiting in its free list, against 4 to 8 MiB). Scrolled,
complicated-text at ratio 3 baked its 46 tiles in one render instead of 20 and
ended at 109.9 MB instead of 110.7 MB; long-list at ratio 2 baked its 102 tiles
over 2 renders instead of 46, at 60.9 MB instead of 65.0 MB. Scrolled again 0.17
s after earlier scrolls had left 13 tiles of the allowance, long-list baked its
51 tiles in one render, where the same build without the refill after 0.1 s
baked 35 and needed 9 renders and the earlier allowance 23. The countdown card,
over 300 forced frames from load at ratio 2, baked 723 tiles instead of 571, at
90.5 MB instead of 94.2 MB. Under the 60 Hz headless clock, renders of an
animating card came 16.7 ms apart (median) and at most 50 ms apart once it had
loaded, so no render of a running animation reached the 0.1 s gap.

The footprint those three cards gained came from recycled textures. A commit's
tile textures go to a free list at the next commit, where a later bake of the
same dimensions takes them (`recycle_commit`, `acquire_texture`), and the list
used to keep them until room was needed, so after countdown's first full-screen
bake the textures of commits whose tile sizes differ filled the 32 MiB cap. The
free list now holds only what the next commit that bakes can take: that commit
releases the textures it has not taken once a render leaves no visible tile to
bake, and a later commit that baked releases them when its own tiles take their
place, while a commit that baked nothing leaves the list to the next one.
Measured the same day (one-time refresh, three runs), countdown ended at 74.0 MB
at ratio 2 and 85.5 MB at ratio 3 against 105.7 and 103.8 MB without the rule
(69.2 and 89.5 MB with the earlier allowance), holding 5.9 and 11.4 MiB of tile
textures instead of 30.7 and 29.8; clear-long-list ended at 51.5 and 66.3 MB
against 57.4 and 72.5; remove-long-list at 61.7 and 77.6 MB against 67.8 and
89.8. Over 300 forced frames countdown ended at 68.4 MB against 99.4 MB,
creating 266 textures instead of 99. The other cards measured did not change,
long-list scrolled so that it commits created the same 62 and 113 textures with
and without the rule, and the render that bakes the screen took 19.4 ms against
19.2 ms (median of 66 runs).

`render::blur` is the third seam, and one of the render modules that read a
`CommittedFrame`: `FilterTextures::prepare` reads the frame's filter side table
and calls the frame's own `bake_filter`, because a bake *is* a partial replay
of that frame's compose program. It binds one of two samplers per entry —
clamp-to-edge for a `filter: blur()` group's transparent margin, `MirrorRepeat`
for a backdrop's marginless crop — renders an entry that `reads_canvas` over
the canvas colour `prepare` is given and every other over transparent black,
and skips the whole gaussian at σ = 0, which only a colour-only
`backdrop-filter` reaches. It still knows nothing about nodes, computed styles,
layout or paint order — the frame hands it device-pixel geometry and an opaque
op range. The fragment tile cache reads a frame's fragments and compose
program, `render::vector_textures` its vector draws, and `render::gpu` hands
the frame to all three. `FilterTextures` caches each internal plane's
`@group(0)` `(texture, sampler)` bind groups (`clamp` and `mirror`) and packs
every pass's `Params` into one dynamic-offset `@group(1)` buffer upload per
baked group; each baked blur group submits its own command encoder before the
next group writes uniform staging at offset 0. It immediately releases all
banks and the uniform buffer on frames with zero filter groups, releases
surplus banks when the active group count shrinks, and drops intermediate
scratch planes (`target`, `levels`, `pong`) while keeping the cached `output`
texture for any active bank that did not re-bake on the current frame.
`Headless::new` reports `NoAdapter`; every GPU-backed test treats that as a
hard failure, including in CI.

## Top layer and `::backdrop`

css-position-4 §3's top layer is an ordered set of elements on
`TreeArenas` (`tree/top_layer.rs`), generic rather than dialog-specific:
the embedder decides what enters it (`Document::add_to_top_layer(element,
blocks_document)`, which moves an element already present to the top) and
when it leaves (`remove_from_top_layer`, immediate — there is no `overlay`
property and so no pending removal), and reads it back through
`in_top_layer`, `blocks_document`, `top_layer` and `backdrop_origin`.
`blocks_document` is HTML's modal flag. `:modal` and `:open` match
`ElementState::MODAL` / `OPEN`, which the embedder's element sets beside
its entry; membership itself is no selector state. HTML's removing steps
hook the one unlink path every removal and move takes
(`Document::unlink_from_parent`): after an unlink, entries whose element is
no longer connected are dropped — a walk over the entries, never over the
removed subtree.

Each entry owns its **`::backdrop` box as a real element node** that is
never linked under a parent, so no style traversal, selector query, child
list or flat-tree walk reaches it, and no script handle names it; its
node carries no payload and its backdrop flag is what marks it. Its
style is Stylo's lazy pseudo-element cascade with the element's primary
style as parent (so it inherits from the element), recomputed for every
entry after each flush and animation tick that ran, diffed through Stylo's
own damage computation and stored only when it moved — written into both
Stylo's primary slot and the layout snapshot, which is what keeps the
snapshot's divergence check honest. A backdrop has no box when its
`display` or its `content` computes to `none`, or when its element does not
render. Animations on `::backdrop` itself do not run (the lazy cascade has
none).

What membership does, by stage: the **position lowering** answers `fixed`
for a top-layer element and a backdrop, and the containing-block lookups
(`layout::anchors::containing_block_generator`, the document scroll chain,
`bounding_client_rect`) answer the initial containing block and end their
descendants' walks at the element, so its parent records only a static
position and the rounding tail places it against the viewport with a
static position of zero; a **top-layer tail** after the rounding tail lays
the backdrops out against the viewport (see `layout-architecture.md`). The
**paint-order build** skips a top-layer element where its parent's
collection meets it and, after the root stacking context, builds each
rendered entry in layer order as a stacking context of its own — the
backdrop first, then the element — at its viewport position with an
identity parent world, no clip chain, no space and no group layer, so no
ancestor's transform, clip, scroll offset, `opacity` or `perspective`
reaches it. A backdrop's box item is `PaintItemKind::Backdrop { element }`:
painted from the backdrop node, hit-tested as the originating element, as a
browser targets a pointer on the backdrop. The build records the index of
the first item of the topmost entry with `blocks_document` as
`PaintOrder::inert_floor` — whether or not that entry paints — and both hit
walks (`hits_at` for the document-side queries, `raw_hits_at` for the
committed frame's `hit`) stop there: HTML's inert subtrees, which act as if
`pointer-events` were `none`. A top-layer element is **relevant to the
user** for `content-visibility: auto`.

Stylo applies §3.1's computed-value fixups (position to `absolute`,
`display: contents` to its block equivalent) to a style whose
`-servo-top-layer` is `auto`. The fork's `lynx` build admits that longhand in
a UA-origin sheet only, and bobcat-core's `dialog:modal`, `:popover-open` and
`::backdrop` rules declare it. Membership does not depend on that declaration — the
embedder decides what enters the layer — so it stays the truth where this
crate reads it: the lowering above, and a top-layer element establishing its
absolutely positioned descendants' containing block whatever its computed
position. For an element the UA rule reaches this agrees with the computed
value. Without the rule, a top-layer element whose `display` computes to
`contents` generates no box and does not render; with it, the fixup
blockifies `contents` to `flex`, the `lynx` grammar's initial display, where
a browser computes `block`. Not
implemented: css-anchor-position-1's top-layer acceptability clause, close
requests and focus, and rendering a top-layer element inside skipped
contents (the skipping ancestor still hides it). A page with an empty top
layer pays one `is_empty` test per lowered position, containing-block
lookup, collected child, unlink, flush and layout run; no node carries a
field for any of it.

**Popovers** (`tree/popover.rs`) are HTML's `popover` attribute over this
layer, `terminus`'s because the attribute is global to every element: no
embedder component could see every element's attribute changes and every
removal. The attribute's four states are parsed as HTML's enumerated
attribute (`PopoverState`); the popover visibility state is
`ElementState::POPOVER_OPEN`, which `:popover-open` matches and which only
this module writes (`add_element_state` refuses it, as it refuses
`:defined`). `Document::show_popover` and `hide_popover` are HTML's *show
popover* and *hide popover* with a null source, throwing (`PopoverError`):
a shown Manual popover is an entry that does not block the document. The
attribute setters run HTML's popover attribute change steps — a showing
popover whose attribute moves to another state is hidden, removal included,
as Chromium and Gecko do where the spec's text would leave it showing — and
the unlink path's removing steps hide a showing popover that left the
document, with no events, so it comes back hidden. A subset with no
behavior of its own: Auto and Hint popovers are refused rather than shown
(no stacks, light dismiss or close requests), `beforetoggle`/`toggle` are
the embedder's to fire, and there is no focus, no source or trigger, and no
`overlay` transition.

## HTML `<canvas>` as an `OffscreenCanvas` placeholder

`html/canvas/mod.rs` is HTML's canvas element in the two context modes this
crate builds, `none` and `placeholder`; the element's `getContext()` and its
rendering context modes are not built (the 2D context an `OffscreenCanvas`
draws with is `html/canvas/context2d/`, "Canvas 2D context" below).
`Document::define_html_elements` defines its
component, which keeps each element's state in `Document::canvases`
(shared with the component, which drops an element's entry in
`CustomElement::freed`): one `PictureId` for the element's life and the
mode. The element presents that picture (`Document::set_picture`), so its
box is replaced and generates no boxes for its children; HTML gives it no UA
rule, so the module has none. In mode `none` the picture draws nothing, and
its natural size is the numeric values of `width` and `height` (HTML's rules
for parsing non-negative integers; 300 and 150 when absent or unparsable),
following every change of either attribute.

`transfer_control_to_offscreen(document, canvas)` is HTML's
`transferControlToOffscreen()`: `InvalidState` unless the mode is `none`;
otherwise the mode becomes `placeholder` and the answer is the attributes'
size and a `CanvasFrames`. That link is `Send` and holds the element's
state (`html::canvas::Link`) weakly. A canvas commits through it
(`OffscreenCanvas::commit`, which calls `Surface::commit`, below), which answers a
`Committed`: `wake` when the
painter has described every earlier commit (`CanvasFrames::describe`
clears the flag), `resize` when the bitmap's size differs from the last
committed one and no earlier resize is pending. A placeholder ignores its
`width` and `height` attributes (HTML's attribute table, "placeholder: Do
nothing"); its natural size becomes the last committed size when the
document's thread calls `update_placeholders`. `CanvasFrames::describe`
answers the newest commit's generation and an `ImageDescriptor::platform`
of its size, with no pixels, or `None` before the first commit and once the
element is freed; after that a commit does nothing and owes nothing.
Delivering a wake or a resize, and answering the painter for the picture,
is the embedder's.

The `Link` holds a lease owner id (`render::canvas::next_owner`). A commit
copies the canvas's texture into the picture's own texture in the shared
bitmap table (`SharedRaster::copy_to_picture`, under
`BitmapKey::Picture`), which is the texture a draw of the picture samples,
leases it to that owner, and only then publishes the generation. Releases
under the bitmap budget skip a leased texture, so the texture lives until
the element is freed: `Link`'s `Drop` ends the lease
(`render::canvas::end_lease`). The painter adopts the copy through its
ordinary `Id`-picture path (`painter/images.rs`, `describe_picture`): the
texture's written generation (`BitmapLeases::lease_picture`) equal to the
described one is drawn with nothing to take.

## Canvas 2D context

`html/canvas/context2d/` is HTML's 2D rendering context ("The 2D rendering
context") over one bitmap, the `OffscreenCanvas`'s side of a placeholder
`<canvas>`. It names no `Document` and runs no JavaScript, so a Worker's
`OffscreenCanvas` has one; the binding to QuickJS and the placeholder
registry are the embedder's. Its types are on `link::html::canvas` beside
the element's.

- `OffscreenCanvas` (`html/canvas/offscreen.rs`) is HTML's `OffscreenCanvas`: its size, its
  bitmap (`set_size`, `image`, `take_image`, `commit`, `flush`), and the 2D context's state, which
  it keeps between borrows. `OffscreenCanvas::context_2d` borrows its `Context2d`
  (`context.rs`), the `OffscreenCanvasRenderingContext2D`: the drawing state `save()` pushes, the
  current default path and the canvas's bitmap, so a context draws on its own canvas only. The
  context has one call per context method or attribute, taking numbers, `&str`, keyword enums
  (`CompositeOp`, `LineCap`, … each with `from_name`/`name` for the IDL strings, `style.rs`) or
  the module's value types. `OffscreenCanvas` is `Send`; there is no global state.
- Colors are `peniko::Color`; fonts are `seldon`'s `ResolvedFont` (family names and generic
  families, size in px, weight, style with an oblique angle, stretch), which the state holds in an
  `Arc` so `save()` copies no font. These typed setters take a parsed value; a `Style` carries a
  gradient or a pattern.
- The attributes that take a CSS string have HTML's setter steps in a string form:
  `set_fill_style_css`, `set_stroke_style_css`, `set_shadow_color_css`, `set_font_css` and
  `Gradient::add_color_stop_css`. `css.rs` parses the string with stylo, with an author-origin
  context over `about:blank` (`style::engine::author_parser_context`, the one the style engine
  parses with, over `tree::document::about_blank_url_data`) and no `Device` and no element, so it
  runs on any thread. A string that does not parse leaves the attribute as it was and answers
  `None`; one that parses sets it and answers the serialization the getter gives.
  - A `<color>` is computed and resolved against opaque black, converted to sRGB by
    `paint::convert::color`, and each channel clamped to 0..=1 (NaN as 0). The fork's `lynx`
    grammar leaves out `currentcolor`, which `css.rs` matches first and answers as opaque black;
    `color-mix()`, `light-dark()`, `contrast-color()` and system colors are refused. The
    serialization is HTML's: `#rrggbb` when opaque, else `rgba(r, g, b, a)` with `a` in the fewest
    decimals that keep its 8-bit value.
  - `font` is the shorthand (`properties::shorthands::font::parse_value`); a CSS-wide keyword and
    a system font are refused. Relative sizes resolve against the default font's 10px (HTML's base
    for an `OffscreenCanvas`): percentages, `larger`/`smaller` by 1.2, `em`-class units at 1,
    `ex`/`ch` at 0.5 and `lh` at 1.2; absolute-size keywords scale from 16px; viewport and
    container units, `rpx` and a `calc()` that is not of absolute lengths are refused. `bolder`
    and `lighter` are stylo's computed `FontWeight::bolder`/`lighter` of `normal`, a
    `font-stretch` keyword is stylo's computed `FontWidth` as a ratio, and families convert with
    `seldon`'s `ResolvedFamily: From<&SingleFontFamily>`. The serialization is the shorthand's own
    (`LonghandsToSerialize`) with the size in px and no line height.
  - `add_color_stop_css` answers `Type` for a non-finite offset and `IndexSize` for one outside
    0..=1, both before it parses the color, then `Syntax` for a string that is not a color.
- Text calls take the caller's `&mut TextContext`: the caller decides which fonts exist. Text is
  shaped by `seldon::text::shape_line`, the one-line shaper SVG `<text>` uses, in the context's
  locale and scratch layout, after `text.rs` replaces each ASCII whitespace character by a space,
  with an explicit `ltr`/`rtl` level (`inherit` is `ltr`) and trailing spaces kept inside the
  line. `fontBoundingBox*`, the em-height values and the `textBaseline` offsets use the first
  available font's ascent and descent (`ShapedLine::first_font`, or `seldon::text::font_metrics`
  for text that shaped no glyph run); `text.rs` keeps the glyph ink bounds `measureText` reports
  (skrifa outlines of the shaped runs). Each run's synthetic bold and oblique are drawn as the
  text painter draws them (`paint::display_list::synthesized_outlines`).
- `Path` (`path.rs`) is `Path2D` and shares its builder with the context's default path
  (`path::builder_methods!`). `Path::from_svg` parses with SVG's own path data parser
  (`svg::shapes::path_data`), which keeps the segments before the first one in error.
- `Gradient` and `Pattern` (`style.rs`) are shared by reference (`Arc<Mutex<_>>`): a stop or
  pattern transform set later shows in draws recorded after it.
- `Image` (`image.rs`) is what `drawImage` and patterns sample: pixels not uploaded yet
  (`from_premultiplied`, `from_unpremultiplied`, `from_image_data`, an `ImageBitmap` made from
  `ImageData`), a texture of its own (`take_image`, `transferToImageBitmap`; a crop or copy of a
  texture), or a canvas's current texture (`OffscreenCanvas::image`).
  Cloning shares it; it is `Send + Sync` natively. `crop` is what `createImageBitmap` makes of
  one; `read` waits for its pixels.
- `CanvasError` (`mod.rs`) names the exception (`IndexSizeError`, `InvalidStateError`,
  `SyntaxError`, `TypeError`, `RangeError`).
- `commit(&CanvasFrames)` makes the bitmap what a placeholder `<canvas>` shows (HTML's update of
  an `OffscreenCanvas`'s placeholder) and clears `has_changes()`; it answers the `Committed` of
  "HTML `<canvas>` as an `OffscreenCanvas` placeholder".

Draws are recorded into the canvas's `DisplayList` on the calling thread:
no GPU work and no lock per call. `Raster::flush` (`raster.rs`) hands the
list to the canvas's `Surface` ("Canvas surfaces"), which replays it into a
scene on the calling thread and renders that onto the canvas's texture. A
flush happens at every read (`get_image_data`, `image`, `take_image`,
`commit`), before `put_image_data`, at `flush()` (which the
embedder calls for each canvas drawn during a JavaScript entry), right after
a draw that samples a canvas's current texture, and once the recording
passes 2 MiB (`MAX_RECORDED_BYTES`, Chromium's bound on a canvas's recorded
ops, measured by `DisplayList::recorded_bytes`).

- A batch of `source-over` draws replays onto the texture as it is (`Init::Load`).
- A draw composited by another operation, a `clearRect` that does not cover the canvas, or a
  draw of the canvas itself needs the bitmap as its backdrop: `vello_gpu` composites a blend
  layer at the root into a transparent intermediate, and cannot sample the texture it renders
  into. What is recorded is replayed first, and the next batch starts with the bitmap drawn
  under the canvas's own texture id and replays into the surface's second texture
  (`Init::Backdrop`). A batch after a full clear (`reset`, a size change, a `clearRect` over the
  whole canvas under an axis-aligned transform with no clip) is replayed over a clear
  (`Init::Clear`) and needs no backdrop.
- A non-`source-over` draw is a layer with that blend mode whose region is the canvas rectangle;
  a destructive one composites over the whole clip region.
- The clip is a chain of canvas-space paths, kept open in the list as backdrop clips
  (`DisplayList::push_backdrop_clip`) and synced to the state's chain per draw, so a blend
  inside them reads the bitmap cut to the clip.
- `clearRect` is a `destination-out` layer of opaque black.
- `putImageData` premultiplies the clipped dirty rectangle and writes it into the texture after a
  flush.
- `drawImage` of a canvas: `OffscreenCanvas::image` flushes the source and names its texture; the target
  flushes right after recording the draw, so later draws on the source are not seen. A pattern
  and a crop copy the texture as of the call. Images a recorded draw samples are kept until it
  is replayed.
- Shadows are a drop-shadow filter layer (`DisplayList::push_drop_shadow`) around the shape,
  composited before the shape by the state's operation inside the clip region. Under
  `source-over` each clip path is the region of a layer of its own around the filter layer, so
  the unclipped shape casts the shadow. Under another operation the innermost clip path is the
  blend layer's region and the paths around it stay open clips.
- Text is shaped with parley on the calling thread and recorded as glyph runs
  (`DisplayList::draw_glyphs`), with synthetic bold and oblique as terminus's text paint records
  them.

Decisions the standard leaves open, or where this differs from it:

- A zero side, or a side over 8,192 px (`MAX_SURFACE_SIDE`), has no bitmap: draws do nothing and
  reads answer transparent black. `getImageData` over 2^28 px is `RangeError`. An image made from
  pixels with a side over 8,192 px is `InvalidStateError`.
- A dash list that would cut the stroked path into more than 1,000,000 dashes (its length, in
  the space the stroke is computed in, over the dash period) is not applied: the path is stroked
  undashed, by `stroke`, `strokeRect`, `strokeText` and `isPointInStroke` alike. This is Skia's
  `SkDashPath` limit (`kMaxDashCount`); the standard sets none. A curve's length is the mean of
  its chord and control polygon; `strokeText` counts the glyph outlines at the font size times
  the transform's scale.
- A shadow's standard deviation (half `shadowBlur`) is limited so its drop-shadow filter layer fits
  the device's 8,192 px texture side, since `vello_gpu` fails a render with a larger intermediate
  and the whole batch, the shape included, would be lost. Along each axis the layer is under the
  canvas side + 2(a + R) + max(0, R − a) + 16 px for a reach R = 3σ and an offset a, and has 6 px
  of atlas padding on each side; σ is kept to the largest value for which that is at most 8,163 px
  (`shadow_filter`, `raster.rs`), so a 16 px canvas with no offset keeps σ up to about 905. When
  not even an unblurred shadow fits (an offset over half of 8,163 px less the side, or a side over
  8,163 px) the shadow is not drawn. `shadowBlur` and the offsets read back as set. Browsers bound
  the blur too (Skia limits its σ).
- A readback the GPU does not answer (no device, or the Render Worker dropped it on wasm32) is
  `InvalidStateError`.
- `measureText` baselines the standard leaves to the font: em square split in the ratio of the
  first font's ascent to descent; hanging baseline at 80% of the ascent; ideographic-under at
  the descent. No `BASE` table is read. Ink bounds come from glyph outlines (`skrifa`) without
  synthetic bold or oblique.
- `globalAlpha` is folded into the paint, so overlapping glyphs of one text run blend with each
  other.
- A shadow under a composite operation other than `source-over` and two or more clip paths is
  cast by the shape cut to every clip path but the innermost.
- A color glyph — a `COLR` glyph, or a PNG bitmap glyph (`sbix`/`CBDT` emoji) drawn as its
  bitmap — draws in its own colors at full opacity. That is a ruling (user, 2026-12-02): CSS
  Color 4 §3.2 says `color`, alpha included, has no effect on color glyphs, and the ruling
  carries it to `globalAlpha` and to the fill and stroke styles' alpha. A gradient or pattern
  style does not apply to one either, as Chromium and Gecko drop the shader for color glyphs; only
  a `COLR` palette entry 0xFFFF takes a solid style's color. `strokeText` fills a color glyph as
  `fillText` does. A color glyph adds nothing to `measureText`'s ink bounds, which come from
  outlines. Chromium's Skia applies a paint's alpha to color glyphs; that difference is recorded in
  `docs/tracking/deviations.md` ("Color glyphs ignore the alpha of `color`").

The tests are `tests/canvas_draw.rs` and `tests/canvas_text.rs`, against the
link. The text tests use the Ahem font from `crates/seldon/tests/fixtures`;
both need a GPU adapter, as every screenshot test does, and run in CI's
`test` job with the rest of terminus's tests.

## Canvas surfaces

`render/canvas.rs` is a canvas bitmap on the GPU, for the 2D context
(`html/canvas/context2d/`, its one caller, so every item is `pub(crate)`
but wasm32's `set_waker` and `drain`, which are on `link::render::canvas`
for the embedder that runs the Render Worker). A `Surface` is a `width` × `height` RGBA8 texture
(premultiplied), keyed by a process-unique id (`next_texture_id`) in
the device's canvas texture table (`render::canvas::Textures`, which
`SharedGpu` holds as its `canvases` field); `Surface::new` refuses a zero side or one
over `MAX_SURFACE_SIDE`, the 8,192 of `SharedGpu::LIMITS`. The texture is
made, zero-filled, by the first operation that needs it. The rasterizer's
pieces only a canvas uses (the encode, `Submitter`,
`SharedRaster::copy_to_picture`) are `render/sparse/canvas.rs`, a child
module of `render::sparse` that reads the bitmap table's private state.
Every GPU step is one `Op` applied by `apply`:

- `Surface::draw(list, init, keep)` replays a `DisplayList` whose clips and layers are all
  closed: `Init::Load` over the texture (`TargetInit::SrcOver`), `Init::Clear` over a transparent
  clear, `Init::Backdrop` into the surface's second texture over a clear with the first bound
  under the surface's id, after which the two change places unless the render failed, which leaves
  the content as it was. A draw is two halves. The encode (`render::sparse::canvas::encode`) runs on the
  thread that calls `draw`, with no device: the list is replayed into the surface's
  `vello_gpu::Scene` with that thread's glyph caches (below), a `Paint::Texture` drawn
  under its own id (the surface's own id only under `Init::Backdrop`; otherwise that draw is left
  out), and each pixel image under a texture id reserved for that scene, one per upload the
  bitmap table would key. A
  bitmap with a side over `MAX_SURFACE_SIDE`, or fewer bytes than its size needs, is left out
  there. The op then carries the encoded scene, the bitmaps it names and the texture ids it draws.
  The GPU half (`Submitter::submit`) resolves each bitmap through the bitmap table, uploading it on
  a miss and pinning it as any render does, binds its texture under the reserved id, binds every
  canvas texture the scene names from the canvas table, and renders. The list is emptied and keeps
  its capacity; `keep` holds the `SurfaceImage`s it draws until the render.
- A canvas texture id with no texture in the table (a surface that never issued an op) and a
  bitmap with no upload whose lent pixels are gone are known only to the GPU half, after the
  scene drew them. Each is bound as a 1 × 1 transparent black texture: a draw composites by
  source-over into its layer, so it leaves the layer's pixels as they were, a non-destructive
  blend of a transparent layer leaves its backdrop, and `vello_gpu` composites a destructive blend
  layer over its whole clip region whatever it holds, so every composite operation gives the
  pixels the draw left out does (`render::canvas`'s tests compare both lists under all 26).
- `write` (`Queue::write_texture` of a rectangle), `read` (a rectangle copied to a staging buffer
  and mapped; a `PendingRead` whose `wait` blocks), `SurfaceImage::copy`/`crop` and the test-only `snapshot` (a
  `copy_texture_to_texture` into a new texture), `take` (the texture moved to a new
  `SurfaceImage`'s id; the surface gets a fresh one at its next op), and `commit` (above).
- `SurfaceImage` is a texture of its own; its last clone's drop removes it.

A backdrop batch exists because `vello_gpu` composites a layer that blends
by anything but source-over, when it sits at the root, into a transparent
intermediate and blits that over the target (`schedule_root` with
`CommandRecorder::root_is_blend_target`), so with `TargetInit::SrcOver` the
blend never reads the target; and it refuses to sample the texture it
renders into (`RenderError::TextureFeedbackLoop`). A surface therefore holds
one texture, and a second from its first backdrop batch on.

Natively the thread that owns a surface applies each op as it is issued,
so a draw's two halves run back to back there: the surface makes a
`Submitter` (its name in the bitmaps' pins) on `SharedGpu::offscreen()` at
its first op, encodes with no lock, and takes the bitmap table's lock per
bitmap and then the renderer lock for the GPU half. A `SurfaceImage` holds
the stack too. On wasm32 the device is the Render Worker's: every op is
pushed onto one queue in shared memory, which wakes the Render Worker
through the waker `set_waker` registered when the queue was empty, and
`drain`, called at the start of each of that Worker's turns, applies the
queue in order with one `Submitter` for every canvas. The encode runs on
the BTS or Worker thread that flushes the canvas, so the Render Worker runs
only the GPU half of a canvas draw. The scene goes back to its surface on a
channel the op carries, and the surface's next draw reuses its buffers; a
draw issued while its scene is still queued makes a new one, and a second
scene back is dropped. A surface therefore holds a scene on every target.
The replay's state, glifo's glyph outline cache with the replay's glyph
bitmap cache and scratch buffers, is the encoding thread's
(`render::canvas`'s thread-local `Replay`, the same code natively and on
wasm32), so two canvases on one thread that draw the same text keep its
outlines once; it is not the page painter's, whose `SparseBackend` keeps its
own, so no lock is shared with it. The glyph bitmap cache
(`render::sparse::GlyphBitmaps`) holds the pixels of each PNG bitmap glyph
glifo decoded, in one `Blob` per distinct pixel content, keyed by a SipHash
of the pixels with the width and height: glifo decodes the PNG again at every
draw, and the bitmap table keys an upload on the blob's id, so reusing the
blob is what lets a later render find the earlier upload. Both caches are
maintained at every encode, so a glyph outline or glyph bitmap is dropped
after 64 canvas encodes on that thread that did not draw it, whichever canvas
they belong to. The
state is kept while a `ReplayUser` (`link::html::canvas`) is alive on the
thread and dropped with the last one; an encode while none is alive keeps
nothing. An owner of canvases holds one while it holds a canvas. A read is answered from the map's completion on the
Render Worker; with no live device there the ops are dropped, which fails
the reads among them.

`DisplayList` carries two items for canvases, both `pub(crate)` with the
other canvas-only list API. `push_backdrop_clip` opens a
clip that is never isolated (`PushClip`'s `isolable`), so a blend layer
inside it reads what is under the clip, cut to it, which is what a canvas's
clip region needs. `push_drop_shadow` opens a `DropShadowOnly` filter layer
(`Item::PushShadow`) with its offsets in the list's space; a chunk holding
one is never culled. The context draws with the list's own `Paint` (a
brush, a bitmap or a texture by id): `fill_paint`, `stroke_paint` and
`DrawGlyphs::paint` take one.

## Intersection observations

The Intersection Observer primitive lives in `visual/intersection/`:
`geometry.rs` is §3.2.7 "compute the intersection", `mod.rs` the registry,
§3.2.10 "update intersection observations" and §3.2.5 "notify intersection
observers". It is Rust-only
(user-directed 2026-10-08): no script constructor exists, and the
consumers are the engine's own components and the MTS realms' binding
(`crates/bobcat-core/src/main/intersection.rs`), which
`lynx.createIntersectionObserver` is written over.

**Registry.** `Document.intersections` is a `Vec` of
`IntersectionObserver<T>`s in creation order — the spec's notify order, and
ascending by id, so a lookup is a binary search — each with a handler
(`Box<dyn IntersectionEventHandler<T>>`), the node that handler is bound to
(cached at creation), a root (`IntersectionObserverRoot::Implicit`,
`Element(node)`, or `Freed` once that element is gone), a root margin and
a target margin (an `IntersectionMargin` each, from the creation's
`IntersectionObserverInit`), sorted thresholds (`[0]` when empty) and its
registrations: a target and the `(thresholdIndex, isIntersecting)` pair the
last update stored, `None` until
the first one so that update always queues. Ids are monotone and never
reissued; a dropped id is a caller bug (a panic), like a freed `NodeId`. A
`Document` field, not a `TreeArenas` table: nothing in style, layout or
paint reads it, and the one reader holds `&mut Document`.

**The update** (`update_intersection_observations(time)`) runs no pass: it
reads the last layout, the live scroll offsets, sticky and anchor shifts
and each element's transform. It is gated by a stale bit set by `render`
(a frame was built), by a `scroll_to` that moved an offset (a scroll inside
the encode window commits nothing and still moves every answer), by
`observe` and by freeing an element root, and it does nothing before the
first frame. Per observer the root geometry is resolved once; per target the
geometry gives `target_rect`, `intersection_rect` and `is_intersecting`,
the ratio follows the spec (area ratio; 1 or 0 by `is_intersecting` for a
zero-area target), `thresholdIndex` is the first threshold above the ratio,
and an entry is queued iff the pair moved. A `Freed` or unrendered root
makes every target unrendered, so each intersecting one gets one leave
entry.

**Delivery is a boxed handler per observer.** `notify_intersection_observers`
is §3.2.5's whole loop, call included: the ids with entries queued, in
creation order, each looked up again when its turn comes; its queue and its
handler are taken out, `IntersectionEventHandler::notify(document, id,
entries)` is called, and the handler goes back unless the observer was
dropped meanwhile. A handler may mutate the tree and create, observe
through, disconnect or drop any observer, its own included; a loop run from
inside a notification skips the observer whose handler is out and leaves its
new entries queued for the next loop. The loop opens no `[CEReactions]`
scope. `dyn` is the user's ruling (2026-10-10), chosen for simplicity: one
document holds observers of any number of handler types, and no host type is
threaded through `Document<T>`, for one `Box` per observer and one indirect
call per delivery. `ElementHandler(node)` is `terminus`'s handler for an engine
component: the element's `CustomElement::intersections_changed` hook inside
one `[CEReactions]` scope, as `dispatch_element_event` wraps `handle_event`;
an element not constructed drops its entries. A realm's observer cannot call
the realm from inside the loop — the realm is not the document's to lend —
so the MTS binding's handler queues `(observer, entries)` on a runtime
queue that the host drains into the realm after the loop. The host runs the
loop from a posted task, never inside the commit — the spec's "queue an
intersection observer task". `disconnect` unregisters the targets and keeps
the queue, as `unobserve` does; `takeRecords` or the next delivery still
hands those entries out.

**Geometry** (`geometry.rs`): the target's
border box, dilated by the observer's target margin in its own border-box
space, is carried up the containing-block chain — the
`ContainingBlockChain` iterator `bounding_client_rect` now folds too — as
one composed matrix, each box contributing the painter's own `ContextMatrix`
(transform list, `transform-origin`, `offset-path`, the parent's
`perspective`), its scroll offset when it is an on-chain scroll container,
and its padding-box clip when it clips on any axis. A rect is projected only
where a clip has to cut it (Chromium's geometry mapper), every intersection
is edge-inclusive (a touching edge is a zero-area intersection, so
`isIntersecting` is true), and the root rect — the viewport, or an element
root's padding or border box — is dilated by `rootMargin` with percentages
against its height for top/bottom and its width for left/right (every
engine and WPT `root-margin.html`; the spec sentence says width). The
target margin is a Lynx-motivated extension: the dilation comes before the
target's own matrix and every clip, its percentages resolve by the
undilated border box's height and width, an eaten size clamps at 0 at the
moved origin, and the entry's `boundingClientRect`, `intersectionRect` and
ratio are all over the dilated rect. Native exposure grows the element's
own rect before testing it against each scroll container, so its margins
reach an element a scrollport or a clipping page cut, which a root margin,
applied after every clip, cannot; the spec's `scrollMargin` dilates scroll
containers' clips only, so a non-scrolling `overflow: clip` page would still
cut. An element root's bounds are carried with the zero margin. A target
that reaches an element root off its chain, never reaches it, or is the
root is "not a descendant": rendered, zero rects, root bounds reported. Not
rendered — `display: none`/`contents`, no layout, a hidden layout slot
(every box under a `display: none` or skipping ancestor: css-contain-2 §4.5,
skipped contents are never intersecting), detached — reports zero rects
throughout. Transforms are included by ruling while `bounding_client_rect`
stays transform-free; out by design: `clip-path`, masks, rounded corners,
`overflow-clip-margin`, `scrollMargin` (the target margin covers what Lynx
needs of it), `delay`/`trackVisibility`
(`isVisible`), a compositor-exported transform curve mid-flight, and
`position-visibility` (a hidden box stays geometric).

**Node lifetime.** `free_node` — the one retirement path — drops the
observers whose handler is bound to `id` (`IntersectionEventHandler::bound_to`,
asked once at creation, which asserts the node is live; an observer whose
notification is running loses its handler when that returns), removes `id`
from every target list, drops queued entries naming it, and turns an
`Element(id)` root into `Freed`. An observer bound to no node lives until
`drop_intersection_observer`. An unlinked but live target stays observed
and reports not rendered at the next update.

The first consumer is bobcat-core's Lynx exposure service
(`crates/bobcat-core/src/main/exposure.rs`): one observer per set of exposure
options, whose targets are the exposed elements asking for them, with a
handler type of its own that records transitions for the delivery entry to
drain and hears a target's free through `IntersectionEventHandler::target_freed`;
a re-arm takes the element out with `forget_intersection_target` (unobserve plus
its queued entries) and observes it again. `terminus` holds nothing of it.

## Resize observations

The Resize Observer primitive lives in `visual/resize/mod.rs`: the
registry, the spec's "gather active resize observations" (§3.4.1) with the
entry creation of §3.4.4 folded in, and §3.4.5 "broadcast active resize
observations". It is Rust-only, like the intersection primitive, and its
design and rulings are `docs/layout-observer-design.md` §3.1 and §5; its
first consumer is bobcat-core's `LayoutChangeObserver`
(`crates/bobcat-core/src/main/layout_change.rs`): one document-wide observer
whose `border-box` targets are the elements with a `layoutchange` listener.

**Registry.** `Document.resizes` is a `Vec` of `ResizeObserver<T>`s in
creation order, ascending by id, each with a handler
(`Box<dyn ResizeEventHandler<T>>`, the same `dyn` ruling as the
intersection primitive), the node that handler is bound to (cached at
creation), a queue of `ResizeObserverEntry`s and its registrations: a
target, its `ObservedBox` (`ContentBox`, the default, `BorderBox` or
`DevicePixelContentBox`) and the spec's `lastReportedSizes`, which starts at
`-1 × -1` (§3.1 constructor step 4, from csswg-drafts issue 3664; Chromium's
`kInitialObservationSize` and `WebKit` bug 250836 start from the same
impossible size), so the first update after `observe` reports every target
once, a `0 × 0` one included. `observe_resize` on a target already observed
through the same box changes nothing; through another box it replaces the
registration with a new one at the end of the observe order, so the target
is reported again (Chromium's `observeInternal`; the spec's text re-adds
even for the same box). `unobserve_resize` keeps the queue, as the spec's
steps leave `[[activeTargets]]`; `disconnect_resize_observer` clears the
targets and the queue, as the spec's step 2 clears `[[activeTargets]]`.
`take_resize_records` is an engine addition (the spec has no
`takeRecords()`). Ids are monotone and never reissued.

**Sizes.** Every size comes from the target's rounded layout. Horizontal
writing mode only: `inlineSize` is the width and `blockSize` the height.
The border box is the layout's `size`, the content box that size less the
`padding` and `border` edges, `contentRect` the content box placed at
`(padding.left, padding.top)`, and the device-pixel content box the
content box times the device pixel ratio, rounded half up to whole device
pixels as seldon's rounding tail rounds (`css_round_to_integer`). An entry
carries all three sizes whichever box the registration watches.
`Document::observed_box_state` sorts a target into one of three states with
one walk up its box ancestors (one walk per registration, because an
unlinked or reparented box keeps its last layout):
**skipped** when an ancestor that has a box skips its contents
(`content-visibility: hidden`, or `auto` while not relevant); **not
rendered** (`0 × 0`, zero rect) for no live node, no style,
`display: none`/`contents` on the target, a `display: none` ancestor or one
with no layout, a detached subtree, or a hidden layout slot, the target's
own half of that test being the intersection geometry's `own_box`
(`visual/intersection/geometry.rs`); **rendered** otherwise. A skipped
target's registration is left alone: not compared, `lastReportedSizes` not
updated, nothing queued. Once the ancestor stops skipping and the target is
laid out again, the next update compares its real size with the size it
last reported, so a target that comes back at that size queues nothing.
This follows Chromium: `ResizeObservation::ObservationSizeOutOfSync`
(`third_party/blink/renderer/core/resize_observer/resize_observation.cc`)
returns false for a target in a display-locked subtree
(`DisplayLockUtilities::IsInLockedSubtreeCrossingFrames`), which is why
web-core on Chrome fires no `layoutchange` for a skipped item of a
`content-visibility: auto` list. The skipping element itself is observed
normally, since its own box is laid out, and a `display: none` ancestor
above it means it has no box and skips nothing.

**The update** (`update_resize_observations`) runs no pass and invokes
nothing. Per registration it compares the watched box's size with
`lastReportedSizes`; where they differ it stores the size and queues one
entry. It is gated by a stale bit set by every layout pass that ran (in
`run_layout_once`, after `mark_layout_complete`; a `layout()` that finds
nothing dirty runs no pass), by `observe_resize`, and by freeing an
observed target, and it does nothing before the document's first
completed layout. Scrolls and renders that laid nothing out do not set the
bit, unlike the intersection stale bit: they move or repaint boxes and
resize none.

**Delivery.** `notify_resize_observers` is the broadcast without its
returned depth, with the intersection loop's discipline: the ids with
entries queued, in creation order, each looked up again when its turn
comes; its queue and its handler are taken out, `notify(document, id,
entries)` is called, and the handler goes back unless the observer was
dropped meanwhile; a loop run from inside a notification skips the observer
whose handler is out. The host runs it from a posted entry after the frame
(ruling 2), so a handler's writes land in the next commit. The spec's
depth filter, skipped observations and "loop completed with undelivered
notifications" error belong to its in-rendering loop, which gathers again
after a broadcast inside the same rendering update; with delivery outside
the commit, every observation is delivered at the next entry and none is
skipped, so they are not built.

**Node lifetime.** `free_node` drops observers bound to the node, removes
the node's registrations, and drops queued entries naming it. An unlinked
but live target stays observed and reports `0 × 0` after the next layout.
A document with no observers pays one `is_empty` test per freed node and
per update, and one `bool` store per layout pass; `Node`, `LayoutSlot` and
`NodeLayoutState` are unchanged.

## Scroll, input and event paths

Its `scroll` module owns CSSOM-View scrolling — scrollport/scrolling-area
geometry off the layout engine's accumulated `content_size`, a per-node offset
in the layout arena that re-clamps itself on every read (so a shrinking
relayout or a restyle out of scroll-container-hood needs no invalidation hook),
`scroll_to`/`scroll_by` (which returns the **unconsumed remainder**, the
primitive chaining is built from), and `scroll_chain`. Both the "which box
scrolls" walk and the chaining advance follow the **containing-block** chain,
not DOM ancestry, so they agree with what `visual` actually moves: a wheel over
an `absolute` box anchored above a scroller scrolls nothing. The chain walk
itself is one function, `drive_chain` over a list of `ChainLink`s, that the
document runs over live geometry and `bobcat-core`'s painter runs over the
committed frame's scroll-slot table, so the two agree on order and reach:
`overscroll-behavior: contain | none` fences everything above a container on
that axis, and the engine's own `scroll-capture-x` / `scroll-capture-y`
(`auto | nearest [forward | backward]?` per physical axis, the
`scroll-capture` shorthand setting both; no W3C or Lynx counterpart) visits
the container above first and this one only once that ancestor cannot move —
for a delta of either sign, or only the named one. The order is decided per
axis and per step from that axis's own longhand and delta sign, and `drive_chain` walks the two axes separately when their orders
differ. `scroll/snap.rs` is css-scroll-snap-1 without its
events: a container's snap positions are computed from layout and published
beside its slot, a drag settles onto the nearest one at release, a wheel tick
steps to the next one in its direction, and a snapping container is re-snapped
at rest whenever a commit lands. Each position names the element whose snap
area it aligns, so a container that stood on an area's position before a
layout change stands on that area's position after it (§4.1.3), read from the
committed frame's positions and the offset with no record kept: the document
moves its own offset in the render that builds the new positions
(`Document::resnap`, before the initial scroll targets, with one more
paint-order build when an offset moved), and the painter the offset it holds.
`scroll/anchoring.rs` is css-scroll-anchoring-1 as Blink implements it:
- **Selection.** Before a `layout()` with work to do, each container scrolled
  away from its block start selects an anchor if it has none. That is the
  first box in tree order the scrollport (inset by `scroll-padding`) shows, or
  the deepest such box inside a partly shown one.
- **Adjustment.** After the layout, the block offset moves by however far the
  anchor's top moved, unless a computed change on the anchor-to-container path
  suppresses it.
- **The relevance loop.** It lays out once per pass, so a `content-visibility:
  auto` reveal above the scrollport moves nothing the user sees. An anchor that
  was still at its placeholder size stops where its bottom meets the
  scrollport's top.
- **Skipped boxes.** A `content-visibility: auto` box that skips its contents
  is no candidate, nor is anything under it, and a kept anchor that has come to
  skip is dropped: its size is an estimate and it shows nothing. Blink selects
  such a box; this is a recorded deviation (`docs/tracking/deviations.md`).
- **Clearing.** A scroll anchoring did not make clears the anchor.
- **Declined.** Containers that snap on the block axis, and containers with a
  pending request, are left alone.
- **The painter.** It owns its own offset, so each container keeps the sum of
  its adjustments. The scroll slot carries the sum; the painter moves its
  offset, drag origins and glide targets by the part it has not applied when it
  rebases. Every post names the sum it had applied, and the runtime adds what a
  post lacks.
- **Shrinking.** A layout that leaves the scrolling area shorter than the
  offset writes the clamp back into the stored offset, as Blink's
  `ClampScrollOffsetAfterOverflowChange` does, and adds it to the same sum
  (`Document::clamp_scroll_offsets_after_layout`). The area growing back later
  does not carry the container out again, and the painter lands on the same
  offset whichever frames it adopted on the way: left to its own re-clamp onto
  each frame, a `<list>` whose cells built ahead stood at 0 for one frame ended
  at that frame's end on a painter that caught it and at the list's end on one
  that did not.

Only
`overflow: scroll` is user-scrollable; `hidden` is a scroll container that
moves only programmatically (load-bearing here, because the Lynx UA cascade
puts `hidden` on every element) and `clip` is not a scroll container at all —
it clips, has no offset, and its content does not reach into an ancestor's
scrolling area either (`seldon`'s `accumulate_scrollable_overflow` asks per
axis). `visual` bakes the offsets into the frame — a scroll container's
contents are translated as they are collected, with containing-block-keyed
escape sharing the clip chain's own struct — so painting and hit testing see
scrolled geometry and the lower render/GPU floor needs no knowledge of
scrolling. Clipping is likewise per axis, because `clip` on one axis with
`visible` on the other is a pair the style adjuster leaves mixed; a one-axis
clip is an infinite strip and carries no radii.

Its `input` module is the host seam: `InputEvent` is plain `Copy` data (pointer
+ wheel, viewport CSS px) that a canvas, a native window, or a test literal all
produce equally, and `Document::route_input(InputEvent)` is a pure read that
reports the node the event hit through the rendered frame. The crate has **no
default-action machinery and no recognizer**: deciding and driving the
user-agent scroll belongs to the presenting painter's input router (`painter/gesture.rs`), which
calls `scroll_by`/`scroll_chain` — whose unconsumed remainders exist for
exactly that caller. `InputEvent::default_prevented` is the `preventDefault()`
seam an embedder hands to that router after its own arbitration; this crate
never reads it. The same router decides the pointer states: the node the
first primary press holds active (`InputDecision::Active`, ended by the
release, a cancel or a scroll that consumed the drag, never by movement) and
each pointer's change of node (`InputDecision::Boundary`: a mouse at each
event whose hit node changed, before that event's pointer event, and at a
cancel after it; a finger or a pen entering its down's node before
`pointerdown` and leaving it after `pointerup` or `pointercancel`). The
painter hands both out as `Emission`s beside its events. A stationary
pointer is not hit-tested again after a scroll or a layout change, so the
change Pointer Events Level 3 §4.1.4 asks for then waits for the pointer's
next event.

Element state is set through the document. `Document::set_active_target`
and `Document::set_hover_target` set `:active` (`:hover`) on the target and
every flat-tree ancestor element, record the chain they set, and clear the
previous chain's leftovers exactly, skipping freed nodes; a change restyles
only where a rule selects on the state, as every element-state change does.
`Document::depends_on_element_state` answers whether any style data selects
on a state without walking elements: the document's origins are asked, and
each shadow tree's states are recorded after each change to its sheets and
counted per state.

Its `event` module is the other half. It does **not** call script — a
listener's callback is a value in a realm, reached only after the document is
released — but it holds everything around that call that needs the tree.
`Document::event_steps(target, bubbles, composed)` returns the ordered node
visits one event resolves to — the capture pass root-inward, the bubble pass
target-outward, the target in both — as plain `Copy` `EventStep`s owning no
borrow. Path construction is the standard's, including its shadow rules: a
slotted node's event parent is its assigned slot, a shadow root's is its host,
`composed` gates the crossing, and crossing retargets so every step from the
host outward reports the host. The shadow-crossing test is a single comparison
rather than the standard's per-step ancestor walk, and the equivalence is
argued in `event_path`'s doc comment and pinned by a differential test.
Calling the realms belongs to `bobcat-core`, split across its two threads
because the realm cannot move and scrolling must stay responsive: the painter
routes the input and decides the user-agent scroll, and the script thread
builds the path from the exclusively owned document and delivers it there —
that order is what lets a listener mutate the tree. Nothing guards the window
in between: a `NodeId` names one node for the life of the document, so a step
that outlived its node resolves to no handle and reaches no one. `ElementEvent`
and `EventWalk` carry W3C `cancelable`, `default_prevented`, and
`prevent_default()` (`Document::dispatch_cancelable_element_event` for
cancelable Rust/engine walks); Lynx script event objects remain non-cancelable
per the 2026-08-17 ruling, so suppressing a user-agent scroll stays gesture
arbitration's job on the separate `InputEvent::default_prevented` seam.

The module also keeps the standard's event listener lists, minus the
callbacks, in one side table (`event::listeners`): per node, which registrant
(`ListenerKey`, an opaque number the host allocates; a realm's `RealmId` to
`bobcat-core`) listens for which type in which passes
(`ListenerKinds`: `PATH_BUBBLE`, `PATH_CAPTURE`, Lynx's `GLOBAL`, and W3C
`NON_PASSIVE`). `NodeFlags` bit 15 (`HAS_LISTENERS`, keeping `NodeFlags` at
two bytes with zero `Node` stride growth) caches whether a node has any row in
the table so `has_listener`, `would_reach_listener`, `visit_on_path`, and
`free_node` skip the hash lookup in O(1) for non-listening nodes.
`Document::add_listener(node, name, kinds, key)` records one registration per
(node, name, registrant) — a repeated add replaces the kinds — and returns a
`RegistrationChange`: `FirstAdded` when the name's document-wide registration
count went from zero to one, `LastRemoved` when it went from one to zero,
`Unchanged` otherwise; `remove_listener` and `remove_listeners_of(key)` (a
realm going away) are its inverses. It is a side
table because registrations are sparse and a field on `Node` would make every
node pay for an empty list; nothing is kept per registrant beyond the key on
each row; it is keyed by node so the one free path
(`free_node`) drops a freed node's rows in one probe, and costs no probe at
all when `Node::has_listeners()` is false. A name whose last registration left with a freed
node reaches zero there, with no caller to hand the change to, so the name
waits for `Document::take_pending_last_removals`, which a host drains after
every mutation batch; an add that undoes a waiting last removal withdraws it
and reports `Unchanged`.
The questions it answers: `has_listener(node, name)` (a component asking
whether anything listens on it, before producing a costly event),
`would_reach_listener(target, name, bubbles, composed)` (whether an event it
fires reaches any registration: no registration of the name is one lookup, a
global one anywhere is `true`, an event that neither bubbles nor is composed,
of a name no capture registration holds, is the target's own rows — one node
probe, since only a registration on the target runs on that path — and
otherwise a path probe), `has_non_passive_listeners_for(name)` and
`would_reach_non_passive_listener(target, name, bubbles, composed)` (the same
queries filtered to `ListenerKinds::NON_PASSIVE`), `hears(name)` (any
registration, or a definition that observes the name), `has_listeners_for(name)`
(any registration alone: the set whose membership `RegistrationChange`
reports, which a host's router
unions with its own live-element names), `listeners_on_path`
(the registrants one dispatch reaches through a path registration — a capture
registration on its node's capture step, a bubble one on its bubble step, so
an ancestor's bubble registration misses a non-bubbling event),
`global_registrants_on_path` (the registrants one dispatch reaches through a
global registration: one whose node's tree root — the document node for a
node in the document tree, the shadow root for one in a shadow tree — is a
node of the path, which is the scope a listener on that root would have; the
table indexes the global rows per name, so this scans the name's few global
rows), and `global_registrants` (the registrants holding a global
registration for the name whatever tree its node is in, the same scan without
the path).

The walk over a path is this crate's too. `Document::event_walk(&steps,
type_name, &detail, timestamp)` starts an `EventWalk`. `Document::advance_segment(&mut walk)`
is the segmented W3C driver used by multi-realm hosts (2026-12-12 ruling): it
interleaves `CustomElement::handle_event` calls and host `ListenerKey`
deliveries in exact W3C Capture → AtTarget → Bubble order, coalescing
contiguous steps belonging to a single `ListenerKey` with no intervening
hearing `CustomElement` into one `HostSegment { key, steps: SmallVec<[HostStep; 8]> }`,
so the common single-realm path crosses FFI once while cross-realm and
JS↔Rust `stop_propagation` / `stop_immediate_propagation` (with W3C same-node
stop semantics) and `EventWalk::rewind_after(step_index)` (for mid-dispatch
listener additions) stay exact. `Document::advance(&mut walk)` remains for
single-step walks: it calls `CustomElement::handle_event` if the step's node is
a constructed custom element, then reports `StepOutcome { node, target, capture }`.
A host checks `hears` / `would_reach_listener` before it builds any of this, so
a type nothing hears costs that check alone; a walk of a type no definition
observes looks no component up. `Document::dispatch_element_event_over(&steps,
type_name, &detail, timestamp)` drives a walk to its end,
`Document::dispatch_element_event(target, type_name, &detail, bubbles,
composed, timestamp)` computes the steps itself, and
`Document::dispatch_cancelable_element_event` runs a cancelable walk and
returns `!walk.default_prevented()`. The component half of the walk is
here because handing the path up so the layer above can call back down per
step would buy nothing: these handlers are Rust, owned by this document, and
already called from inside its mutations. The at-target capture step delivers
to no component (a component has one hook, not a registration set per phase)
but is still reported, since the host's capture listeners are a different set;
every hook takes `&mut Document`, so the path is collected up front and each
step re-checks liveness, a step whose node was freed being skipped unreported;
each call is its own `[CEReactions]` scope, so what a handler's mutation raised
is drained before the next step. `ElementEvent` answers
`type_name`/`detail`/`timestamp`/`target`/`current_target`/`phase` and carries
both stop methods. `terminus::link::event::EventDetail` is the one description of an
event's payload, one variant per shape. A shadow root has no hook, so the
shadow root a non-composed path ends at is delivered to its host's
`handle_event` (with `element` and `current_target` the host) — where a script
component would listen on `this.shadowRoot`; a shadow root the path crosses
delivers nothing, since its host follows it as itself. For a non-bubbling
event that step is in the capture pass only, so a handler that keeps only
bubble-phase deliveries never sees one. A definition names the types it
handles in `CustomElement::observed_events`; `define` unions them into one
set, and `dispatch_element_event` returns after one set lookup for a type
nothing observes.
Which of those names have an instance is tracked beside it: the registry
counts the elements of each definition (counted where an element is given its
definition, uncounted where it is freed) and, per name, the definitions with
an element alive, and `Document::take_observed_name_changes` hands out the
names whose liveness changed since the last call — the input a host's router
is fed per instance, while the walk's gate (`observes_event`) stays per
definition. `Document::boundary_events(from, to, leave, enter)` expands one
boundary change into its events in order — `out` at `from`, `leave` at each
inclusive ancestor element of `from` that is not one of `to`, innermost
first, `over` at `to`, `enter` at each inclusive ancestor element of `to`
that is not one of `from`, outermost first — over the composed event-path
parents `nearest_common_event_ancestor` walks; the host dispatches them, and
the compatibility mouse events at the same targets. The
engine-only types are css-contain-2 §4.4's
`contentvisibilityautostatechange` (`EventDetail::ContentVisibility {
skipped }`), queued by the relevance pass — `bubbles`, not composed, not
cancelable — which `Document::dispatch_content_visibility_changes` fires
through the components alone; `bobcat-core` takes the queue instead
(`Document::take_content_visibility_changes`) and fires each change through
its one dispatch, which calls the realms on the path too (user ruling
2026-10-27) — and DOM's `slotchange`, fired by the slot
assignment paths above. One routed event is also dispatched this way:
`bobcat-core` fires a non-composed `tap` (`EventDetail::Pointer`) at a tap's
hit node, before its one dispatch of the same `tap`, when that node is UA
shadow content — the composed `tap` of the one dispatch reaches the host
retargeted to itself, so only the non-composed one, ending at the shadow
root, tells the host's component which inner node was tapped.

## DOM observation

`src/observe/` records DOM changes as operations for a consumer on another
thread and provides the `Mirror` that consumer applies them to
(`docs/observer-design.md`, "Document part"). The names are on
`terminus::link::observe` (`Interest`, `Operations`, `Mirror`, `MirrorError`,
`MirrorNode`, `NodeKind`) and on `Document`: `observe(Interest)`, `unobserve`,
`is_observed` and `take_operations`.

The log is `TreeArenas`' `observation: Option<Box<Observation>>`, `None` on an
unobserved document, which then holds one null pointer and nothing per node.
Each place that records tests that field once; the recording functions are
out of line. What is recorded where:

| Operation | Recorded by |
| --- | --- |
| `Create` (document, element with its tag and namespace, text with its text, shadow root; element state masked by the interest) | `TreeArenas::file_node` |
| `Destroy` | `TreeArenas::remove_node` |
| `Insert { parent, index, child }`, `Remove { parent, child }` | `TreeArenas::insert_child`, `remove_child` |
| `AttachShadow { host, root }` | `Document::attach_shadow` |
| `SetAttribute`, `RemoveAttribute` | `Document::store_attribute` and `Document::unset_attribute` (`style/invalidation.rs`), through which every attribute write and removal goes, `class`, `id` and `style` included |
| `SetText` | `Document::set_element_text_content` |
| `Listener { node, name, listening }` | `add_listener`, `remove_listener`, `remove_listeners_of`, only when a node's count of listeners of that name moves between zero and one |
| `State` | `update_element_state`, when the changed bits meet the interest's mask |

An `Interest` names all attributes or a set of names, a set of listener names
and a mask of `ElementState` bits; the check runs before any value is copied.
An attribute operation copies the `LocalName` and the stored `AttrText`: a
reference count for an atom (values of at most 64 bytes with no white space),
one allocation of the value otherwise. A text operation allocates one copy of
the text. A listener operation copies the table's `Arc<str>` spelling. `class`
and `style` written through the class-list or declaration-block paths are
stored empty and derived on read; such a write records the node, and
`take_operations` reads the value once per node and batch (after every other
operation of the batch, skipping a node freed since), so serializing a
declaration block happens once per batch, not once per property write.

Not operations: slot assignment, computed style, layout, scroll offsets,
`content-visibility` relevance, presentational hints, natural sizes and
pictures. Anonymous block boxes and `::backdrop` nodes produce no operation:
`file_node` and `remove_node` drop them by node flag
(`Node::is_generated_box`), and neither is linked through `insert_child` or
`remove_child`. A node's `children` is a `ChildList` (`tree/arena.rs`) whose
vector is private to that file and reads as a slice elsewhere, so
`insert_child` and `remove_child` are the only changes to a DOM node's list;
an anonymous box's own list is set by
`TreeArenas::set_generated_box_children`, which asserts the node is a
generated box and records nothing. `forget_node` records nothing; the
`Destroy` of the freed node removes its listeners in the mirror.

`take_operations` returns `Option<Operations>`. The first call after
`observe` discards what was logged since and returns the snapshot: every live
DOM node as creations (with text and state), then attributes and listeners,
then child lists in order and shadow roots. Later calls return what was
recorded since the previous one, and `None` when that is nothing, as on an
unobserved document; a returned batch is never empty. Changing the interest
is `observe` with the new one, which makes the next batch a snapshot.

Each batch carries the number of its observation, taken from a process-wide
counter at each `observe`, so batches of two documents never look alike, and
its sequence in that observation: 0 for the snapshot, then 1, 2, …; a call
that returns `None` uses no number. `Operations` exposes `len`, `is_empty` and
`is_snapshot`. `Mirror::apply` returns `Result<(), MirrorError>`: a snapshot
empties the mirror and is accepted in any state; an increment is applied only
when it is the next sequence of the observation the mirror holds, and
otherwise `MirrorError::NotContinuous` leaves the mirror unchanged, so a new
mirror refuses increments until a snapshot. An `Insert` whose index is past
the end of the mirrored list returns `MirrorError::Impossible`; the batch is
then partly applied, and the mirror refuses increments until the next
snapshot. An operation naming a node the mirror does not hold is skipped.

A mirror applies a batch with a hash lookup per operation, linear work only
in a child list or a node's attribute or listener list, and lists the ids the
batch touched, each once (`Mirror::touched`), stamping nodes with the batch
number instead of allocating. Two mirrors compare equal when their nodes do,
with attributes and listener names compared as sets.

`src/observe/tests.rs` checks each funnel, the order of batches and each of
the mirror's refusals, and, after every step of the scenarios and every 50
steps of a seeded random sequence, that a mirror kept up to date from
operations equals one built from a fresh snapshot and matches the document
read directly. The `observe` suite of `terminus_benches`
(`benches/observe.rs`) pairs unobserved and observed child insertion,
attribute write and text write, and measures a snapshot of 3,302 nodes (an
`observe` and the first `take_operations`) and a mirror applying a batch.

## Accessibility tree

`src/accessibility/` derives the accessibility tree as
`accesskit::TreeUpdate` values (AccessKit 0.25, data only) without reading a
`Document`. Platform adapters and the embedder side are not part of this
crate. `AccessibilityTree` (`src/accessibility/derive.rs`, on
`terminus::link::accessibility`) is built with `AccessibilityTree::new`
from the host's activation event names (a `&'static` list) and takes, per
update, a `Mirror` (`terminus::link::observe`), a `CommittedFrame` whose
box tree is recorded (`Document::set_box_tree_recorded`) and the
consumer's scroll offsets (`offset_of`, `None` for a slot's committed
offset). It holds only `Send` data, so it runs on the thread that holds the
mirror (`bobcat-core`'s observer thread, `docs/observer-design.md`). A
host's vocabulary reaches it as DOM data, as an element's semantics do on
the web platform: a default role is a `role` attribute the host's element
definitions write on their own elements, and an element is activatable
when its mirror node has a listener of one of the activation names. There
is no callback into the host, and this crate holds no Lynx vocabulary.

Names, states and author roles come from WAI-ARIA 1.2, which this crate
reads from the mirror node itself (`src/accessibility/aria.rs`): `role`,
`aria-label`, `aria-hidden`, `aria-disabled`, `aria-selected`,
`aria-valuetext` and `aria-roledescription`. The role table holds every
non-abstract WAI-ARIA 1.2 role. Not read: ARIA 1.3 roles (`image`,
`comment`, `mark`, `suggestion`), the `doc-*` and `graphics-*` role modules,
every other `aria-*` attribute (`aria-labelledby`, `aria-checked`,
`aria-expanded`, `aria-level`, `aria-valuenow`, …), required parent context
(an orphaned `listitem` keeps its role), and name computation from
`aria-labelledby`.

`AccessibilityTree::interest(activation)` is an `Interest` of the
listeners of the activation names, the attributes `contenteditable`, `type`
and the seven ARIA attributes, and the state bits `FOCUS` and `MODAL`; the
caller passes the ids each `Mirror::apply` touched to `mark` and calls
`update` after it, so a changed ARIA attribute or an activation listener
added or removed rebuilds its node through the mark. A frame without a box tree answers `None`. The
per-node rules are `src/accessibility/rules.rs`.

`Document::accessibility_element` stays on the document: it answers the
element an accessibility node id stands for (the container for an anonymous
block box, the node itself otherwise; `None` for a node that no longer
exists), for a caller that runs an action on it.

`update` answers `None` when nothing differs from the last update it
returned. The first update holds every node and
`tree: Some(TreeInfo::new(root))`; later ones hold the new and changed nodes
only. The tree is `TreeId::ROOT`; a node's id is
`accesskit::NodeId(NodeId::to_bits())`, with no side table, and since a
`NodeId` carries a generation, a reused arena slot is a different node. A
removed node only leaves its parent's new child list; it is never listed. A
focus-only change returns an update with no nodes.

The rules:

- **Nodes** are the element boxes and anonymous block boxes of the box tree,
  in box-tree order: a `display: none` element and a `display: contents`
  element have no box and no node, an element whose contents are skipped
  (`content-visibility: hidden`, or `auto` while not relevant) has a node and
  its descendants none, and a top-layer element's box is appended to the
  root's children after the document element's own. Inline content (an
  inline box, a nested Lynx text element) is a node without bounds. Text
  boxes are not nodes. The document element's box is the root. A box tree
  with no box (the document element is `display: none`) derives the document
  element alone: a `Document` node with no children, bounds or transform, and
  focus. It is sent when the last update had boxes or no update was sent
  before, and not again while the box tree stays empty; every per-node record
  is dropped, so when boxes return every node is built again.
- **ARIA role.** The value of `role` is split on ASCII white space and the
  first token that names a role in the table, compared ASCII
  case-insensitively, applies; unknown tokens and the abstract roles are
  skipped, and no such token means no ARIA role (WAI-ARIA 1.2 role
  fallback; Chromium `AXObject::FirstValidRoleInRoleString`). `form` and
  `region` are skipped as tokens unless `aria-label` is non-empty after
  trimming. `none` and `presentation` are presentational, except on an
  editing host or on an element that carries `aria-label`, `aria-hidden`,
  `aria-disabled` or `aria-roledescription` with any value: there the
  element has no ARIA role and later tokens are not tried (WAI-ARIA 1.2
  §5.3.3; Chromium `AXObject::DetermineAriaRole`). The root reads neither
  `role` nor `aria-hidden`. Table entries whose AccessKit role has another
  name: `directory` is `List`, `subscript` and `superscript` are
  `GenericContainer`, `option` is `ListBoxOption`, `separator` is
  `Splitter`, `textbox` is `TextInput`, `searchbox` is `SearchInput`,
  `progressbar` is `ProgressIndicator`, `deletion` and `insertion` are
  `ContentDeletion` and `ContentInsertion`.
- **Role.** In order: an editing host's input role; `GenericContainer` for
  a presentational ARIA role; the ARIA role (a host's default role is a
  `role` attribute, so it is read here); the HTML default for the elements
  this crate defines (`dialog` is `Dialog`, `canvas` is `Canvas`, HTML
  elements only); `Document` for the root; `ScrollView` for a box with a
  scroll slot whose `user_scrollable` has an axis (`overflow: hidden` is a
  scroll container that is not user-scrollable, and is not a scroll view);
  `Group` when the element has a label, `GenericContainer` otherwise. An
  editing host (a mirror node whose `contenteditable` makes a host,
  `editing::makes_host`) is `TextInput`, `PasswordInput`, `SearchInput`,
  `EmailInput`, `NumberInput`, `PhoneNumberInput` or `UrlInput` for
  `InputType::parse` of its `type` attribute (html-aam's role per input
  type, `TextInput` for `text` and any other value), with its value (the
  text of its text-node children in the mirror; none for a password host)
  and `Action::Focus`. The editing module has no single-line host, so no
  host is `MultilineTextInput`. An anonymous block box reads no attributes
  and no listeners: it has no semantics of its own.
- **Label, value, role description and states.** `aria-label` trimmed of
  white space is the label when it is not empty. A non-empty
  `aria-valuetext` is the node's `value`; `aria-roledescription`, trimmed
  and non-empty, its `role_description`, except on a node whose role before the
  text rule is `GenericContainer` (so a role-less paragraph that becomes a
  `Label` through its text takes none, and a labelled role-less `Group`
  keeps it). `aria-disabled` equal to `true` sets `disabled`;
  `aria-selected` equal to `true` or `false` sets `selected` (`Some(false)`
  included), and any other value leaves it unset. Every value comparison is
  ASCII case-insensitive. An editing host's value replaces `aria-valuetext`.
- **Presentational.** A presentational node is `GenericContainer`, does not
  take `aria-selected` or `aria-valuetext`, and does not make its children
  presentational. The text rule still applies, so a presentational paragraph
  is a `Label` with its text as value.
- **Invisible and hidden.** A computed `visibility` other than `visible` on
  the box itself (its `is_invisible` flag) makes the node a
  `GenericContainer` with no label, no value, no role description, not
  `disabled`, no `selected` and no `Focus`; its children are unaffected, so a
  `visibility: visible` descendant stays exposed. `aria-hidden` equal to
  `true` sets `hidden` on that node only; AccessKit's consumer applies it to
  the subtree.
- **Dialog.** A `Dialog` node is `modal` while its mirror node has
  `ElementState::MODAL` (`showModal()`).
- **Children presentational.** Every direct child node of a node whose role
  is one WAI-ARIA 1.2 marks "Children Presentational: True" (`Button`,
  `DefaultButton`, `CheckBox`, `Image`, `Math`, `MenuItemCheckBox`,
  `MenuItemRadio`, `ListBoxOption`, `ProgressIndicator`, `RadioButton`,
  `ScrollBar`, `Splitter`, `Slider`, `Switch`, `Tab`) is `hidden`, so its
  descendants are not exposed. The nodes stay in the tree: AccessKit's
  consumer names a button with no label from its descendant `Label` and
  `Image` nodes (`NodeRef::labelled_by`), which does not test `hidden`.
- **Activation.** An element is activatable when its mirror node has a
  listener of one of the activation names. A node gets `Action::Click` when
  its role is not `GenericContainer` and its element or an ancestor node's
  element is activatable.
- **Scrolling into view.** A node gets `Action::ScrollIntoView` when its
  role is not `GenericContainer` and an ancestor node is a scroll container
  (any box with a scroll slot, user-scrollable or not; the scroll values and
  `clips_children` below follow the slot in the same way).
- **Text** of a node is the mirror text of the text boxes it lays out,
  through its inline content, in box order, or the box's `generated_pieces`
  when CSS `content` strings replace its children (an inline box's
  generated text counts for the box that lays it out, and a text box
  recorded for a `display: contents` element with `content` reads its
  `generated_pieces`). A text box flagged invisible and the generated text
  of an inline box flagged invisible are left out; the node's own
  `generated_pieces` are read whatever its flag, and a node whose own
  `visibility` is not `visible` drops its semantics, so it exposes no text
  even when an inline descendant of it is visible. When that text is not
  white space only: a visible `GenericContainer` becomes `Label`, with the
  text as its value unless `aria-valuetext` gave one; a node with another
  role and no label takes the text as its label. An editing host's text is its value and
  is not used here. Loose text that an anonymous block box lays out is that
  box's own paragraph: the box is a `Label` with the text as its value,
  among its container's element children in box order.
- **Geometry**, in CSS px: the rectangle is `CommittedFrame::box_rects` at
  the consumer's offsets, so CSS transforms, sticky offsets and fixed
  positioning are included; a box without an `ElementBox` item has none.
  With `abs(N)` that rectangle, `scroll(N)` its scroll offset and `P` the
  nearest ancestor node with a rectangle (the viewport origin for the root):
  `rel = abs(N).origin − abs(P).origin + scroll(P)`,
  `transform = translate(rel − scroll(N))`, `bounds = (scroll(N),
  abs(N).size)`. AccessKit composes transforms through ancestors, so a node's
  rectangle in the root's space is `abs(N)`, and a scroll changes one node,
  the scroller, besides the nodes that enter or leave its window. A node with
  no rectangle has neither, and its children are placed against `P`. The
  root's transform is additionally `scale(device_pixel_ratio)`, outermost, so
  the tree's coordinates are device px. A scroll container also gets
  `clips_children` and `scroll_x`/`scroll_y` with minimum 0 and maximum its
  `ScrollSlot::max_offset`, at the consumer's offset. Translations, bounds
  and scroll values are put on a 1/64 CSS px grid before they are hashed and
  emitted.
- **Scroll windows**: a scroll slot's window is its container's rectangle,
  grown by one scrollport length on each side of each axis whose
  `max_offset` is positive, intersected with the window of its `parent`
  slot. A box with a rectangle is in view when the rectangle meets the
  window of the slot that scrolls its item (`CommittedFrame::box_scrolled_by`;
  always for a box no slot scrolls); a box without a rectangle takes its
  parent's answer. A box is a node when it is in view or a descendant is a
  node, and the root always is.
- **Focus** is the node whose mirror state has `FOCUS` when it is a node of
  the tree, else the root. It is tracked from the marked ids; only the first
  update reads every mirror node for it.

Limits of this version: no `TextRun` nodes are built, so a paragraph's text
has no character geometry, and inline content has no rectangle.

An update keeps, per node, a 16-byte record: a 64-bit key over the parent,
the child ids, the placement on the grid, whether the box is
user-scrollable, the flags inherited from ancestors, the visibility flag and
a hash of the paragraph text; the box index; and the
two flags the node's own semantics pass to its descendants (`activatable`,
and whether its role presents its children when visible). It keeps no
`accesskit::Node` and no child list. Per box tree it keeps subtree ends, the
slot-to-box table and the paragraph text hashes; per pass, each box's
rectangle, window answer and the context it passes to its children.

- A new box tree (another `Arc`), offsets that differ from the last pass, or
  the first update run one pass over the boxes; a node is built where its key
  differs, its mirror node was marked, or it has no record, and the records
  of nodes that left are dropped.
- Marked nodes alone, with the same box tree and offsets, are rebuilt from
  the per-box values, in time proportional to them and their children,
  unless the two flags their new semantics pass on differ from the record's;
  then the pass runs.
- Nothing marked, the same box tree and offsets: `None`, with no per-node
  work.

A node marked only for a state change (focus) is rebuilt with unchanged
data. A text change reaches the derivation as a new box tree, so a text node
needs no mark of its own. The tests (`src/accessibility/derive_tests.rs`)
feed every update to an `accesskit_consumer::Tree`, compare a text dump of it
filtered by `common_filter` as the platform adapters filter it, compare after
every step with a fresh derivation from a fresh snapshot and the same frame,
and cover the windows; the `accessibility` suite of the `terminus_benches`
binary (`benches/accessibility.rs`) measures the first update, an unchanged
update, one marked node and one scroll step on a 3,001-element page.

## Devtools domains

With the `devtools` cargo feature, `src/devtools/` answers the Chrome DevTools
Protocol domains `DOM`, `CSS` and `Overlay` as typed Rust
(`terminus::link::devtools`; user ruling 2026-12-10): methods named after the
protocol's, typed parameters, results and events, and one `Error` whose
`Display` is the protocol's message text. The crate has no JSON code: an
embedder parses the protocol's parameters, calls these methods and writes what
they return (`crates/bobcat-core/docs/devtools.md`).

- `dom::DomAgent` keeps, for every node a frontend was told about, what it was
  told: a text node's data; any other node's attributes, its shadow root, and
  either the child ids sent or only their count. `get_document`,
  `request_child_nodes` and `push_nodes_by_backend_ids_to_frontend` describe
  nodes as `dom::Node` values that borrow the document's strings, and record
  them. `document_changed` compares the record with the document in two
  top-down passes, removals and then insertions, and hands each difference to
  the caller's sink as a `dom::Event`; a moved child is therefore removed and
  then inserted. The comparison visits only what changed: between
  `get_document` and `disable` the document keeps a list of touched node ids
  (`devtools/touched.rs`, `TreeArenas::touched`), noted where a child is
  linked or unlinked (the parent), where a node is freed while linked (its
  parent), where a shadow root is attached (the host) and where an attribute
  or a text is set (the node), each beside the observation's test at the same
  place. `document_changed` takes the list and visits the known nodes in it
  and the known nodes above them; with an empty list it returns at once. Ids
  are noted and not the changes, so several writes to one node give one event
  and no value is copied. Outside that time each of those places tests one
  `Option`. The list and the observation are separate: neither reads or
  changes the other, and devtools does not use the `Mirror` (user ruling
  2026-12-10, `docs/observer-design.md`, "devtools stays on `bobcat-main`").
  `dom::get_box_model` and `dom::get_node_for_location` read the last layout
  and the retained frame and need no agent.
- `css` is three stateless lookups over `Document::computed_style_entries` and
  `Document::matched_styles`; the matched-styles one adds the ancestor
  elements, nearest first.
- `overlay::OverlayAgent` holds the inspect-mode colours. While the mode is
  on, `input_event` takes every event it is given, sets the node highlight on
  `pointerdown` and `pointermove` and answers `InspectNodeRequested` on
  `pointerup`. Its methods take the document as an `Option`, because an
  embedder's page may have none yet and a mode change must still take effect.
  `overlay::highlight_node` and `overlay::hide_highlight` call
  `Document::set_node_highlight`.

The tests are `src/devtools/tests.rs`.

## Text

`DocumentLayoutState` lazily boxes the shared Parley `TextContext`; each
Lynx text element's (`Node::is_lynx_text`) layout-state entry lazily boxes the
probe/commit `TextBlockStore` holding the one paragraph its subtree flattens
into. A text node generates no box and retains nothing: it is content of the
block above it, and its run reads inherited font/text values from its innermost
element ancestor. Font registration takes the shared `FontBlob` resource
through `Engine` → `Document` → `TextContext`; an owned loader buffer moves
into Parley without copying its payload, bytes a live blob already wraps come
back as that blob (one blob per payload, process-wide, so views share it), and
`FontBlob::copy_from_slice` is the explicit copying fallback. Relayout damage on an element evicts its direct
text children's measurement caches and retained artifacts, because text nodes
have no Stylo damage record of their own. Parley is unconditional and there is
no arbitrary payload callback.

The committed paragraph answers geometry queries in its own source UTF-16
units without running a pass: `text_range_boxes` (a range to per-line boxes),
its inverse `text_index_at_point` (a point to the unit drawn there, `None` off
content), `inline_source_range` (the units a nested scope or atom
contributes, from the item-to-node table through the same flat-ancestor walk
the painter's inline backgrounds use), `paragraph_of` (the establishing
element whose flatten walk reaches a node), `paragraph_kind` (a Lynx
paragraph or an inline formatting context) and `paragraph_line_count` (the
lines the last commit laid out, the empty line a Lynx paragraph shows after a
trailing break included).

The `<text>` `layout` event's half in `terminus` is a per-pass report list, built
the way `content_visibility_changes` is (`docs/layout-observer-design.md`
§3.3). `Document::set_text_layout_reporting(id, on)` adds or removes a Lynx
text element in `DocumentLayoutState::text_layout_reporters`, a node-keyed set
rather than a field of the `TextBlockStore`, because the store is replaced on
every rebuild, dropped by relayout damage and absent before the first layout;
a node that is not a Lynx text element panics. The committing branch of
`compute_text_block_layout` (`layout/text_block.rs`), which seldon runs only
when its layout cache for the element missed, pushes a reporting element's id
onto `DocumentLayoutState::text_layout_reports`; an empty reporter set makes
that one `is_empty` test. `Document::take_text_layout_reports` hands the list
over with each node once, in first-occurrence order, since one `layout()` can
commit a paragraph in more than one pass (the size-container loop, the anchor
settle runs); an empty list returns an empty `Vec` without allocating.
Freeing a node removes it from both (`DocumentLayoutState::remove`), and
turning the report off drops its pending entries. `Document::text_lines(id)`
answers the last commit's lines as `TextLineReport { start, end,
ellipsis_count }` in source UTF-16 units, from seldon's `TextBlock::lines`,
`None` for anything but a committed Lynx paragraph. The listener gate, the
component event and the JavaScript detail are `bobcat-core`'s.

## The vendored stylo fork

`terminus` relies on the vendored stylo fork (`vendor/stylo`, tracking the canonical
`lynx` branch, tip `450b82af1`). `contain` was already seeded in the fork's
lynx grammar; fork PR #9 (squash-merged into `lynx`) added `content-visibility`
/ `contain-intrinsic-size` under the `lynx` feature, pref-gated for stock servo
builds; fork PR #10 un-gated `background-clip: text` from gecko the same way
and seeded the `outline-*` rows (`outline-offset` deliberately omitted — Lynx
outlines are flush rings); fork PR #11 seeded `object-fit` / `object-position`,
which were already ungated in `longhands.toml` and compiled out only by absence
from the allowlist — replaced content needs them for the css-images-3
concrete-object-size rules; and fork PR #12 un-gated `overflow: scroll | clip`
and added `Overflow::is_user_scrollable`. All four were squash-merged into
`lynx`. The native engine's grammar really is `visible | hidden`, but the
**web** bundle this stack consumes uses the other two directly (`web-elements`'
own `scroll-view.css` authors `overflow-y: scroll` and `overflow-x: clip`), so
no bundle could otherwise express a scrollable box. **`auto` stays out** (user
decision, 2026-07-29): this engine paints no scrollbars, so `auto` would be
indistinguishable from `scroll` everywhere except `to_scrollable()`, where it
is the value a `visible` axis pairs into — that now pairs into `hidden`, a
recorded deviation (an axis that genuinely overflows is clipped rather than
draggable). The three non-`visible` values stay genuinely distinct: `scroll` is
user-scrollable, `hidden` is a scroll container that moves only
programmatically, `clip` is not a scroll container.

Six commits have landed on `lynx` since #12, and the tip above is the last of
them: fork PR #14 required `Send` of `FontMetricsProvider` implementations and
fork PR #25 reverted it, restoring upstream's `Debug + Sync`. `Send` bought
exactly one thing — the right to *move* a `Device`, and with it a `Document`,
to the thread that would run it — and nothing does that: what crosses to
`bobcat-main` is a view's *sources*, and the document is built where it will
live. `Sync` is the bound Stylo itself needs, since the parallel traversal
shares one `Device` across Rayon workers by reference. Fork PR #13 corrects
`ElementData` reference documentation, fork PR #21 moves the `display`
longhand's initial value from `inline` to `Display::initial()`, which under the
`lynx` feature is `flex`. Fork PR #27 (2026-09-03) added a fork-only
`display: -lynx-text` value (`DisplayInside::LynxText`) naming one flattened
Lynx paragraph, the cascade's way of saying what Lynx says structurally
(`TextElement::OnNodeAdded` converts every added child; no author CSS can undo
it); it was removed on 2026-10-17, when a Lynx text element became a paragraph
by its kind (`CustomElement::is_lynx_text`), so a `<text>`'s subtree is inline
content rather than child boxes without any `display` value. Fork PR #30 moves `content` out of
`LYNX_INTERNAL_LONGHANDS` and into `lynx_properties.txt`, so the `lynx`
feature's public grammar carries the `content` longhand the `raw-text`
generated-text rule depends on. Read PR #21 against the paragraph above rather
than as a contradiction of it: the *initial* value is what an element computes
to with no declaration reaching it at all, while Lynx's `display: linear`
default is a UA-sheet declaration this embedder cascades. The `lynx` feature also enables css-values-5 `if()` and the
tree-counting functions `sibling-index()` / `sibling-count()`
(`style/queries/if_condition.rs`, `style/custom_properties.rs`; scope in
[style-assumptions.md](style-assumptions.md) §27). Confirm the tip with
`git -C vendor/stylo rev-parse --short HEAD` before trusting this line — the
gitlink moves and the prose does not.
