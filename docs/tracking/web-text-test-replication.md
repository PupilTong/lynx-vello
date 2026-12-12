# Replicating lynx-stack's web-platform text tests

Status of the native port of every text-related test in `lynx-stack`'s
`packages/web-platform`, and the engine gaps that port exposes.

Unlike its neighbours in this directory, this file is a **status tracker**, not
research: every row below is backed by a test in this repository that runs
today. It supplements [`css-text.md`](css-text.md), which stays the property
survey.

Last re-assessed against `main` at 22d9ac1c (2026-09-14).

## The reference is `web-core`

[`AGENTS.md`](../../AGENTS.md) sets the compatibility target: a `.web.bundle`
must "render and behave the same as [it does] under `web-core` today", and
explicitly *not* by "reimplementing Android/iOS native platform code paths".
Where native Lynx and `web-core` disagree, the replicas assert `web-core`.
[Native ↔ web conflicts](#native--web-conflicts) lists every disagreement found.
Four of them were put to the user and decided *against* the default: the
truncation marker gate, see
[A0](#a0-truncation-marker-gating--ruled-not-a-gap); `tail-color-convert`, see
[A1](#a1-tail-color-convert--ruled-not-a-gap); `text-maxline="1"` geometry,
see [F](#f-recorded-deviations-not-gaps); and white space in a `text`, see
[conflict 9](#9-white-space-in-a-text).

## The suite

| File | Cases | Passing | Gap-ignored |
| --- | --- | --- | --- |
| [`crates/seldon/tests/web_text_replication.rs`](../../crates/seldon/tests/web_text_replication.rs) | paragraph algorithm: clamping, cut points, tail fitting, word-break | 19 | 2 |
| [`crates/bobcat-core/src/main/tree/web_text_replication.rs`](../../crates/bobcat-core/src/main/tree/web_text_replication.rs) | the `<text>` element, its UA sheet and its attributes | 46 | 4 |
| [`crates/bobcat-core/src/main/runtime/web_text_replication.rs`](../../crates/bobcat-core/src/main/runtime/web_text_replication.rs) | the Element PAPI: content, restyle, truncation, layout events | 17 | 0 |
| [`crates/terminus/tests/web_text_replication.rs`](../../crates/terminus/tests/web_text_replication.rs) | relayout, percentage sizing, scroll targets, glyph, atom and inline-background paint | 27 | 0 |
| [`crates/terminus/tests/web_text_screenshots.rs`](../../crates/terminus/tests/web_text_screenshots.rs) | golden screenshots — the originals' own oracle, for the cases whose claim is visual | 12 | 0 |
| [`crates/bobcat-source/tests/web_text_css_replication.rs`](../../crates/bobcat-source/tests/web_text_css_replication.rs) | text CSS across the `.web.bundle` wire | 10 | 0 |
| **Total** | | **131** | **10** |

A gap-ignored test asserts the `web-core` behavior and is marked
`#[ignore = "GAP: …"]` naming the cause with a `file:line`. It is a real
assertion, never weakened — run any file with `-- --ignored` and every one of
the 12 fails on the assertion its own string names, so no ignore is masking a
test that would now pass. Six of the 12 are marked `DEVIATION` instead: they
assert `web-core` against a ruling that this engine follows native Lynx, and
are listed in [F](#f-recorded-deviations-not-gaps).

### Screenshots

The lynx-stack originals are overwhelmingly Playwright full-page screenshot
diffs at `maxDiffPixelRatio: 0`. Metric assertions are the right oracle for
layout but show nothing about what the text *looks* like, so
`web_text_screenshots.rs` restores the originals' oracle for the eleven cases
whose claim is visual — per-run colour on one line, mixed sizes on one baseline,
an atomic box drawn inline, a gradient running down real letterforms, a literal
newline breaking where it is written, and custom truncation content laid in at
the clamp in its own colour while a paragraph that fits shows none of it. A
twelfth, `inline-text-background`, replicates no original: no web-elements
fixture puts a background on inline text, so it pins the *behaviour* the
reference implies instead
(conflict [8](#8-inline-text-background-geometry)). Refresh with
`PRIME_RADIANT_UPDATE_SNAPSHOTS=1 cargo test -p terminus --test web_text_screenshots`.

**A golden is committed only where the frame is right.** Where a case renders
wrongly today it appears here only if the fixture can be built so the defective
element is absent; a case whose whole frame is wrong gets no test in that file
at all, because an `#[ignore]`d screenshot test is self-healing —
`assert_golden` writes a missing PNG and fails only on that first run
(`crates/prime-radiant/src/golden.rs:100-103`), so the next run would pass against a
golden of the defect. Those visual claims are carried by `#[ignore]`d metric
siblings instead.

### Where the originals came from

230 cases were catalogued across `web-elements/tests/web-elements.spec.ts`
(`x-text`, `x-textarea`, and the text-adjacent `layout`/`scroll-view` cases),
`web-core-e2e/tests/reactlynx.spec.ts`, `web-core/tests/*`, and the compiled
cards under `web-tests/dist/`. 85 became 118 of the 127 tests above — a case
splits where it carries independent claims, and a visual case is replicated
twice, once as a metric and once as a golden. The other nine replicate no
catalogued case: the inline-background group, which pins behaviour the
reference implies but no fixture pictures, plus the two positioned-child
replicas in [B](#b-atomic-inline-boxes--closed), which pin behaviour web-core
gets from the browser rather than from a fixture of its own. The remaining 145
are out of scope, for the reasons in [Not replicated](#not-replicated).

## What closed since the first assessment

The suite was first written against the branch point 6cac1d42 and scored 55
passing / 35 gap-ignored. Re-run unchanged against 22d9ac1c, 24 commits later,
it scored **67 / 23**: twelve gaps closed, no regressions. (The table above
reads 115 / 12 because later rounds added the screenshots, closed the coverage
holes below and closed further gaps; the twelve closures are that round's
engine delta.)

**All twelve trace to one commit**, d19cbea2 *"feat(terminus): render element text
content and migrate raw-text to CSS" (#227)*, in two clauses:

- `text[text] { content: attr(text); }` added to the UA sheet
  (`crates/bobcat-core/src/main/tree/text.rs:126`) closed the **largest gap in the
  original assessment**: a `text` attribute written on a `<text>` element used to
  be inert, and since the ReactLynx compiler collapses a static text child into
  exactly that call, a typical card's whole body measured `0×0`. Four closures.
- The `input.goal.commits()` branch into `seldon::compute::compute_inline_box_layout`
  (`crates/terminus/src/layout/text_block.rs:640-659`) closed the **atom-never-committed**
  defect: an atomic inline box used to be laid out under `LayoutInput::measure`,
  which writes no layout, so `place_and_hide` copied an unwritten zero and every
  `<view>`/`<image>` inside a `<text>` ended the pass `0×0`. Eight closures.

30632acb (#231), the other candidate, closed nothing here — its only effect was
to invalidate half of one gap's cited cause, the `display: contents` wrapper
row, since closed by the `inline-truncation` wiring below. None of #211–#226 or
#228–#235 changed a single result.

### Closed after the 22d9ac1c assessment

Four rows closed after that re-assessment. Two are written up where the gap
they closed is listed — the nested-run gradient fill in [D. Paint —
closed](#d-paint--closed) (#249, one terminus row) and the overflow-driven ellipsis
in [A2](#a-truncation--what-remains-open) (#250, one seldon row, which also
re-labelled two `text-maxline="1"` tests GAP → DEVIATION). The third had no row
of its own to close into, so it is written up here; the fourth — the custom
`<inline-truncation>` wiring, which closed an [E](#e-absent-surfaces) absent
surface and the `display: contents` wrapper row
[B3](#b-atomic-inline-boxes--closed) with it — has the section
after this one to itself.

- **`@font-face` → shaping** — was the last bullet of [E. Absent
  surfaces](#e-absent-surfaces). A card-declared family now reaches shaping over
  the seam the rest of the resource system already uses:
  `StyleEngine::take_font_face_requests`
  (`crates/terminus/src/style/engine.rs:209`) reports each `@font-face` rule the
  stylist collected once, as a family plus its `src` components in author order;
  `Document::take_font_face_requests` / `Document::register_font_face`
  (`crates/terminus/src/layout/mod.rs:213`, `:223`) are the embedder's two calls, and
  no IO happens in `terminus`; the page's epilogue spawns one `load_font_face`
  (`crates/bobcat-core/src/main/page.rs:968`) per request over
  `SourceRequest::Font` (`crates/bobcat-core/src/resource.rs:131`);
  `bobcat-resources` serves that request through the existing transports with no
  charset decode and no UTF-8 check
  (`crates/bobcat-resources/src/sources.rs:267-268`); and
  `TextContext::register_font_face` (`crates/seldon/src/text/context.rs:76`)
  files the blob under the **declared** family rather than the name inside the
  font file. `a_font_face_declared_family_shapes_the_text_that_names_it`
  (`crates/terminus/tests/web_text_replication.rs:1068`) is no longer `#[ignore]`d and
  drives the whole seam, standing in for the embedder by reading the `file:` URL
  it was handed off the disk.

  What the seam deliberately does **not** do, each stated in a comment at the
  code:

  | Limit | Where it is stated |
  | --- | --- |
  | `local()` sources are skipped — naming a platform-installed face needs a font enumerator this engine does not have, and the native Harmony loader refuses it too. They are still *reported*, so an enumerator would only have to change the loader. | `crates/bobcat-core/src/main/page.rs:965-967` |
  | A rule whose every `src` fails is dropped **silently**: nothing is waiting for a declared face, so the runs naming its family keep the fallback they already had. No log — the workspace has no logging facade — and no `EngineEvent`, whose every variant is either fatal or something a realm said. | `crates/bobcat-core/src/main/page.rs:957-963` |
  | A relative `url()` does not resolve, because a document's base URL is `about:blank` (`crates/terminus/src/tree/document.rs:26`) — pre-existing, not introduced here. An unresolved URL serializes empty and is dropped rather than handed to a fetcher that could only fail. | `crates/terminus/src/style/engine.rs:135-137` |
  | Shadow-scoped sheets are not walked: their rules live in a scoped `AuthorStyles` rather than in the stylist's origins, and no scoped sheet in this engine carries an `@font-face` yet. | `crates/terminus/src/style/engine.rs:206-208` |
  | `format()` / `tech()` hints and the matching descriptors (`font-style`, `font-weight`, `font-stretch`, `unicode-range`) are ignored. The first source that loads wins and registers under the declared family, so multiple faces for one family cannot be selected between — the CSS Fonts Level 4 §7 matching that [`css-at-rules.md`](css-at-rules.md) asks for is still absent. | `crates/terminus/src/style/engine.rs:94-103`, `crates/seldon/src/text/context.rs:65-72` |

### Custom `<inline-truncation>` content, and the `display: contents` wrapper

Closed by *"feat(text): lay an `<inline-truncation>` subtree in at the clamp"*.
The paragraph algorithm was already complete in `seldon`; what was missing was
the wiring above it, in two places. The UA sheet gave the tag `display: none`
with nothing to lift it, and `crates/terminus` passed `None` for `TextBlock::new`'s
truncation slice.

- `text > inline-truncation { --lynx-inline-truncation: 1; }`
  (`crates/bobcat-core/src/main/tree/text.rs`, with the property registered
  beside it) flags a `text`'s **own** `inline-truncation` child, which is a text
  scope by its element kind. That is web-core's scope — `XTextTruncation.ts`
  queries `:scope > inline-truncation` — so a marker written through a wrapper
  or outside a paragraph is hidden (`:not(text) > inline-truncation { display: none; }`).
- `crates/terminus` keys on the flag rather than on the tag
  (`is_truncation_marker`, `crates/terminus/src/layout/text_block.rs:142`), collects
  the **first** such child's subtree as a second flow
  (`collect_block`, `:160`) and hands it to the paragraph (`:475-476`). The two
  flows share one box-id space, so one measurement pass, one placement pass and
  one fingerprint serve both, and
  `SourceItem::Truncation(i)` resolves through
  `Document::text_block_truncation_sources`
  (`crates/terminus/src/layout/mod.rs:283`, read at
  `crates/terminus/src/paint/text.rs:175`) so the marker paints in its own subtree's
  colours.

There is **no `x-show-inline-truncation` counterpart**. web-core lifts the
`display: none` with that state once a clamp is found to overflow; here the
child is a text scope unconditionally and `TextBlock::truncation_visible`
(`crates/seldon/src/text/block/mod.rs:1101`) decides whether its content is laid
in. The rendering is the same; the state is not observable in the cascade.
Only the **first** such child is content, matching web-core, which slots only
the first.

The same commit closed the `display: contents` wrapper row: `place_and_hide`
used to hide every consumed child's whole subtree, which zeroed an atom under a
wrapper and left the wrapper's own slot unwritten, so the rounding walk stopped
there. A consumed element holding a placed atom now keeps an **empty** layout
instead of a hidden one (`crates/terminus/src/layout/text_block.rs:760,:842-862`),
which preserves paint order and keeps the walk descending. Four ignored tests
un-ignored at the tree layer, one at the terminus layer, and three new tests added
(one at the tree layer, two at the terminus layer).

The originals' own oracle for this feature was a picture, so the same commit
carries one:
`a_custom_truncation_marker_is_laid_in_at_the_clamp_in_its_own_colour`
(`crates/terminus/tests/web_text_screenshots.rs`) draws both
`x-text/text-maxline-with-custom-truncation` and its control
`x-text/text-no-maxline-do-not-show-inline-truncation` in one Ahem frame —
three kept squares, a red marker square in the fourth, an empty fifth the
retreat's two-unit floor freed, and a second paragraph that fits and therefore
shows no marker at all.

## Gaps and ruled deviations

### A0. Truncation marker gating — ruled, not a gap

**Ruled (user, 2026-09-14): the engine's gating is the intended behavior.**
`crates/seldon/src/text/block/truncate.rs:95` (the maxline retreat) and `:135`
(the `Tail` decision) both guard on `style.overflow == TextOverflow::Ellipsis`.
`text-overflow`'s initial value is `clip` and the Lynx UA sheet never declares
it, so a bare `text-maxline` or `text-maxlength` clamps with **no marker**; with
`text-overflow: ellipsis` the marker appears. Do not "fix" this.

The nine tests that were gap-ignored on it now assert it, each in two passes —
one under the fixture's own declarations and one with `text-overflow: ellipsis`
— so both sides of the gate stay covered and neither pass can hold vacuously.

What the references do, kept on record in every one of those tests:

| Attribute | native Lynx | `web-core` | this engine |
| --- | --- | --- | --- |
| `text-maxline` | gates on `text-overflow` | **unconditional** (`x-text.css:216-230,:239-241`; `XTextTruncation.ts:349-366`, which never reads it) | gates — **matches native, diverges from `web-core`** |
| `text-maxlength` | **unconditional** (Android `TextRenderer.java:126-135`: "Ellipsis will be appended disregarding the overflowing mode.") | **unconditional** (`x-text.css:191-194`) | gates — **matches neither reference** |

`AGENTS.md` names `web-core` as the compatibility target, so the maxline row is a
knowing divergence from it and the maxlength row is a Lynx-vello-specific
behavior. Both are deliberate outcomes of the ruling, not oversights, and both
reverse by deleting one condition.

CSS `text-overflow: ellipsis` as the real W3C single-line overflow marker is a
**different** feature, and it is implemented in its own right — see
[A2](#a-truncation--what-remains-open) below, now closed: an overflowing
`white-space: nowrap` line is cut at the clip edge with neither Lynx attribute
taking part. The engine therefore reaches the marker by two independent routes,
and un-conflating them stays correct under this ruling.

### A1. `tail-color-convert` — ruled, not a gap

**Ruled (user, 2026-09-15): this engine implements native Lynx's semantics,
not `web-core`'s.** The attribute is a boolean whose default is *false*, and
false means the truncation marker wears the colour of the inline run the cut
landed in; `true` swaps the marker's fill for the establishing element's colour
and nothing else — the dots keep the cut run's font, shadow, stroke and
decorations, so no geometry moves. Native references:
`lynx/js_libraries/types/skills/text.md:71-76`, Android
`TextRenderer.convertTailColor`, iOS
`LynxTextRenderer.m overrideTruncatedAttrIfNeed`, both of which rewrite the
foreground of an ellipsis span that is already built out of the cut run.

`web-core` inverts the default — it treats the marker as a pseudo-element of the
outer box, so the dots take the block's style unless `="false"` selects a
separate measured path (`XTextTruncation.ts:88-104`, `x-text.css:200-241`). That
is deliberately not replicated; see [conflict 3](#3-tail-color-convert-default).

The wiring: the `text` tag's own component reflects the attribute into the
registered `--lynx-tail-color-convert` integer, set only by the literal `true`
that ReactLynx's `tail-color-convert={true}` reaches the DOM as — an
attribute-to-CSS mapping lives in its own tag's `CustomElement`, never in a
shared name-keyed dispatcher (user ruling, 2026-09-21), so the reflection is a
`attribute_changed_callback` reaction raised by the `__SetAttribute` write
itself (`crates/bobcat-core/src/main/tree/text.rs`, the `Text` component and
`UA_RULES`);
`LynxTextStyle::tail_color_convert` reads it back
(`crates/seldon/src/style/text.rs:67`); `SourceItem::Ellipsis` names the content
run the dots were shaped in (`crates/seldon/src/text/block/mod.rs:65`), so the
painter resolves them through that run's element and redirects only
`RunPaint::fill_style` when the block converts
(`crates/terminus/src/paint/text.rs:116`, `:151-187`,
`crates/terminus/src/layout/style.rs:282`).

Tests: `tail_color_convert_reflects_only_the_literal_true`
(`crates/bobcat-core/src/main/tree/text.rs:386`) pins the reflection,
`the_truncation_marker_wears_the_cut_run_s_colour_until_the_block_converts`
(`crates/terminus/tests/web_text_replication.rs:260`) pins both painted colours, and
`the_truncation_tail_keeps_the_cut_run_s_font_under_the_native_default`
(`crates/seldon/tests/web_text_replication.rs:1523`) pins the geometry the
colour-only rule implies. Its `web-core` twin
`the_truncation_tail_takes_the_block_style_not_the_cut_runs`
(`crates/seldon/tests/web_text_replication.rs:1471`) stays `#[ignore]`d and is
now labelled `DEVIATION:` rather than `GAP:`, so the divergence stays visible
and reversible.

### A. Truncation — what remains open

| # | Gap | Cause |
| --- | --- | --- |
| A4 | `ellipsize-mode` is inert | `crates/bobcat-core/src/main/tree/text.rs` — the `Text` component observes `text-maxline`, `text-maxlength` and `tail-color-convert`, and nothing else; `a_text_observes_its_three_limit_attributes_and_nothing_else` pins that list. Carried by no test of its own. |

**A2 — the overflow-driven ellipsis path — is closed.** A `white-space: nowrap`
line wider than its measure is cut at the clip edge under
`text-overflow: ellipsis`, which is css-ui `text-overflow` in its own right:
neither `text-maxline` nor `text-maxlength` takes part, and the clamp path
never saw the case because the one line had consumed all of its source.
`TextBlock::overflow_cut`
([`crates/seldon/src/text/block/mod.rs:778-876`](../../crates/seldon/src/text/block/mod.rs))
compares the line's visible advance against the constraint, keeps the widest
prefix that still leaves room for the dots — shaped once in the run at that
boundary by `measure_dots` (`:878-899`) — and hands the result to
`truncate::plan` (`mod.rs:649`) as a third cut candidate beside the two clamps
(`crates/seldon/src/text/block/truncate.rs:28-40,132-140`), so `ellipsis_count`,
`truncated()` and the existing `CutPlan` path all hold unchanged. With
truncation content present the cut retreats until the freed width covers it;
under `text-overflow: clip` nothing is cut and the line simply overflows, which
is what the property asks for.

The path is restricted to a nowrap paragraph whose breaking left **exactly one
line**. A cut drops every line past the one it falls in, which is right for the
single unbroken line `nowrap` normally produces and wrong for the several a
preserved newline can still leave, so that shape is left uncut rather than half
served. `an_overflowing_nowrap_line_is_marked_by_text_overflow_ellipsis`
(`crates/seldon/tests/web_text_replication.rs:1256-1290`) is un-ignored and
passes.

### B. Atomic inline boxes — closed

Nothing is open here. The four rows are recorded because each names a
coordinate system or a box edge that is easy to lose again.

**B1 is closed.** `place_and_hide` used to write an atom's paragraph-space
origin straight into `location`, which every reader takes as relative to the
establishing element's *border* box: the frame builder adds it to that
element's own border-box offset (`resolve_child`,
`crates/terminus/src/visual/build.rs:753-762`) while adding the content-box inset
only to the glyphs (`push_paragraph`, `:810-815`, and the `DisplayMode::Text`
branch of `collect_in_context`, `:916-927`). An atom therefore landed short by
the block's border plus padding — `location == (0,0)` under 10px of padding.
Placement now converts the space it is given into the space it is read in
(`crates/terminus/src/layout/text_block.rs`, `place_and_hide`): the element's
content-box origin, plus the paragraph origin, plus the atom's own margin —
and nothing else, an in-flow atom's `position: relative` insets being ignored
(see the third defect below). A `display: contents` carrier and a nested text scope both keep
an empty layout at `(0, 0)` (`:842-862`), so an atom under either stays in the
establishing element's border-box space and the same conversion answers for it.

That fix needed the establishing element's own border and padding *during* its
own pass, which the element's layout slot cannot supply: a parent writes a
child's layout only once that child's `compute_layout` has returned, so the
slot still holds the previous pass's box, or on a first flush none at all.
`BlockBox` (`crates/terminus/src/layout/text_block.rs:544-594`) resolves both from
style against the same inline basis the box wrapper used, and takes the size
from the output the pass just produced. The out-of-flow pass below it was
reading exactly that stale slot, so **every absolutely positioned child of a
`<text>` got a `0x0` box at `(0, 0)` on the first flush** and the layout cache
kept that answer for every later one; the same pass was also adding the block's
border twice to the static position. Both are fixed, and
`an_out_of_flow_child_of_a_text_resolves_against_the_blocks_padding_box`
(`crates/terminus/tests/web_text_replication.rs`) is the guard.

**B2 is closed**, in two independent halves that the one fixture
`x-text/inline-image-padding-and-margin` asserts together.

- *Margin.* Phase 2 of `compute_text_block_layout` used to hand the paragraph
  `output.size`, the atom's border box, so a margin reached neither the advance
  nor the placement. It now hands over the **margin** box
  (`margin_box`, `crates/terminus/src/layout/text_block.rs:593-605`) and placement
  steps the border box back in by the same margins, which are resolved from
  style on the probe and the commit path alike (`:660`) — a measurement writes
  no layout, so a margin read back from a slot would be the previous pass's,
  and a size that moved between a probe and its commit would poison both the
  width memo and the committed break. `auto` is zero, a negative margin shrinks
  the advance without letting a box dimension go below zero, and a baseline
  moves down with the margin box's top edge, so an atom that reports no
  baseline still sits with its bottom *margin* edge on the line's — CSS's rule
  and `web-core`'s, and a ruled deviation from native's border edge, recorded
  in [F](#f-recorded-deviations-not-gaps).
- *Padding.* An inline `image` now has none:
  `text > image, text > wrapper > image, inline-text > image, … { padding: 0 !important; }`
  (`crates/bobcat-core/src/main/tree/text.rs`'s `UA_RULES`). That is the
  cascade spelling of what web-core does structurally — the authored host is
  `display: contents !important` and the box on the line is a shadow
  `::part(img)` built from an inherited property list `padding` is not on
  (`x-text.css:69-82`, `:120-135`). Native drops it too, by its own route:
  `TextLayoutTextra::HandleInlineImageProps`
  (`core/renderer/ui_wrapper/layout/textra/text_layout_textra.cc:448-537`)
  fills a placeholder's `ImageProps` from the specified width and height, the
  four margins, the border radius and `vertical-align`, and reads `padding`
  nowhere — so this is not a native-versus-web choice, only a difference of
  mechanism. It is the text block's one UA-origin `!important`, recorded
  in [`deviations.md`](deviations.md) and pinned by
  `the_ua_sheet_is_important_free_apart_from_the_recorded_exceptions`. A `view` inside a
  `text` keeps its padding: web-core leaves that one a real `inline-flex` box.

A third defect was found and closed with them, carried by no `#[ignore]`d test
because no catalogued fixture covers it: a `position: relative` or `sticky`
child of a `<text>` was treated as out of flow, so it left the line entirely
and was laid out by the absolute pass. The paragraph's four position tests are
now one `out_of_flow` helper (`crates/terminus/src/layout/text_block.rs:115-133`),
`Absolute | Fixed` only — the split `Document::layout_rect`
(`crates/terminus/src/layout/mod.rs:321-331`) and every seldon algorithm already
use. A relative atom advances the line, breaks with it and is placed exactly
where a static one would be: **its own insets are ignored**, which is a
native-versus-web-core conflict the user ruled for native on 2026-09-17 and
which [`deviations.md`](deviations.md) carries in full. In short, native's
`CalcRelativePosition` runs only over a `LayoutAlgorithm`'s `inflow_items_`
(`lynx/core/renderer/starlight/layout/layout_algorithm.cc:215-228`,
`position_layout_utils.cc:38-71`) and a `<text>` has a `measure_func_`, so it
builds no such algorithm (`layout_object.cc:684-696`); web-core instead
inherits the browser's shift, `x-view` being `position: relative`
(`web-elements/src/elements/common-css/linear.css:142`) and inline-flex inside
a text (`XText/x-text.css:90-93`). A relative *scope* (a nested
`text`/`inline-text`, or a `display: contents` carrier) generates no box at
all, so its insets never applied under either rule.
`a_relative_atom_stays_in_the_line_and_only_absolute_leaves_it`
(`crates/terminus/tests/web_text_replication.rs`) covers all four values and the
ignored inset. Worth knowing: native Lynx's default `position` is `relative`
(`lynx/core/renderer/starlight/style/default_layout_style.h:65`), where this
engine's — like web-core's, which declares `position` on `list-item` alone —
is the CSS initial `static`, so this path is reached by authored CSS rather
than by every element; on native, honouring the insets would therefore fire for
*every* atom.

**B3 is closed** by the `inline-truncation` wiring: the post-placement hide loop
used to exempt only slots that were themselves atoms, so `hide_subtree` zeroed
the atom a `display: contents` wrapper held. A consumed element holding a placed
atom now keeps an empty layout instead — see [Custom `<inline-truncation>`
content](#custom-inline-truncation-content-and-the-display-contents-wrapper).

**B4 is closed.** The frame builder used not to descend past a text block's
paragraph when that block was the paint root or its own stacking context:
`build_stacking_context` pushed the paragraph and returned, so an atomic inline
box or an out-of-flow child inside it was never emitted, while the in-context
path did descend. It now pushes the paragraph and falls through to the same
collection walk (`crates/terminus/src/visual/build.rs:563-569`), which is also the
in-context order — element box, paragraph, then the descent. The glyphs stay
unique because `collect_child` (`crates/terminus/src/visual/build.rs:829-872`) drops
text nodes and the layout slots `place_and_hide`
(`crates/terminus/src/layout/text_block.rs:723`) hid, so an absorbed nested scope
reaches no second record.
`a_boxed_child_paints_from_a_text_block_that_is_its_own_context`
(`crates/terminus/tests/web_text_replication.rs:1232`) now runs in CI.

### C. Shaping

| # | Gap | Cause |
| --- | --- | --- |
| C1 | *Closed by the parley 0.12 upgrade:* a run's `line-height` was taken from the style of the **next** span | Parley 0.11's `shape/mod.rs:127-128` advanced `item.style_index` before flushing the pending item, so the last span's `line-height` governed every line — observed as a truncation flow's `line-height` rewriting lines *before* the cut. Parley 0.12 resolves each span's own box once per layout (`layout/style_metrics.rs`), so `a_runs_line_height_is_not_taken_from_the_span_after_it` (`crates/seldon/tests/web_text_replication.rs`) runs; its second half keeps the defect's own shape under a strut lower than both runs. |
| C2 | *Ruled, not a gap (user, 2026-10-16):* a `<text>` keeps its leading spaces | A `<text>` does no CSS white-space processing, as on every native backend: its paragraph is built with `WhiteSpaceProcessing::Verbatim` (`crates/seldon/src/text/paragraph/content.rs`), as every Lynx paragraph is, so leading spaces, space runs, tabs and newlines all stay. `collapsible_whitespace_is_removed_at_the_start_of_a_line` keeps asserting web-core's 110 and is ignored as a DEVIATION; `leading_spaces_stay_in_a_text_the_way_native_lynx_keeps_them` asserts the 130 (`crates/seldon/tests/web_text_replication.rs`). The CSS inline formatting context (`seldon::text::inline`) processes with `WhiteSpaceProcessing::Css`, which removes the sequence. See [F](#f-recorded-deviations-not-gaps) and [conflict 9](#9-white-space-in-a-text). |

### Parley traps, re-checked on 0.12

Every workaround the paragraph core carried for parley 0.11, read against the
0.12 source:

| Trap | 0.12 | What the core does now |
| --- | --- | --- |
| A trailing blank line after a final newline, or after a box overflowed onto the last line, adds height | Still committed; after a newline it now carries an empty run and counts in `Layout::height` | `capture_lines` still drops it, except the empty last line a verbatim `<text>` keeps on purpose (`SourceMap::final_empty_line`) |
| An `InlineBox` shares its byte with the character after it | Unchanged (`index` is a byte position) | Cuts still compare in unit space; the sided `byte_to_unit`/`unit_before` lookups stay |
| `LineMetrics::advance` stale after `align(Justify)`; content widths read justified advances | Gone: justification is a per-line amount applied as the line is read, and content widths never see it | Content widths are still read before alignment, which is now merely harmless; `text-align: justify` does not parse under `lynx` anyway |
| An empty build shapes a substitute space with a style index nobody pushed | Unchanged (`analysis.rs` analyses `" "` for empty text and the builder pushes a default style) | The short-circuit to `Layout::default()` stays |
| `break_lines` needs both max advances set | Unchanged (`BreakerState` defaults both to zero) | The clamp path still sets both |
| C1, a run's `line-height` from the next span | Fixed | Closed, above |
| Only one overflowing space hangs; the rest start the next line | Fixed: a whole sequence hangs (CSS Text 4 §4.3.2, `layout/whitespace.rs`) | The `<text>` space-run widening (`SpaceRun`) is deleted |
| A wrap opportunity before `\n` swallows the forced break (`"a \nb"` on one line) | Fixed: a mandatory break is taken before any wrap opportunity | The custom line-break override is deleted; the paragraph takes `CHROMIUM_LINE_BREAK_OVERRIDE` as parley ships it |
| No `vertical-align` for inline boxes; no CSS line boxes | Fixed: CSS 2.2 §10.8.1 line boxes with a strut (style 0) and inline-box alignment | The contribution and placement tables (`position.rs`) and the inline formatting context's own line boxes (`inline/line_boxes.rs`) and line `shift` are deleted |

### Parley 0.13

What parley 0.13 changed under the paragraph core, and what the core does so
that it reports what it reported on 0.12:

| Change | What the core does |
| --- | --- |
| `Layout::align` is gone: the breaker aligns as it drops, by `Layout::set_alignment`, which building resets to `Start` | Every break sets the consumer's alignment first (`Paragraph::break_lines`). A justified paragraph with preserved tabs settles its tab stops unjustified and is broken once more, justified; a justified `<text>` with inline-truncation content and a `text-maxline` breaks its natural lines at `Start`, since the cut frees width measured off them, and justifies them only where no cut is taken (`TextBlock::natural_alignment`, `Paragraph::realign`); a truncated display layout is broken aligned |
| An in-flow `InlineBox` is an inline object: a U+FFFC in the text, at its index, shaped in the style that holds it, which is also its `vertical-align` parent | The core's normalized text keeps no U+FFFC; building a layout inserts one before each box's byte, in a copy of style 0 with no letter-spacing and no line height (`shape::object_style`), and `shape::Objects` maps the layout's bytes back for every reader (`capture_lines`, the cluster walks, the tab pass, `OffsetMap`). The copy's line-breaking values are the text's before the box, the `text-wrap-mode` 0.12's breaker lagged onto a box |
| `Layout::inline_boxes_mut` is gone | `edit_inline_box` per box, which also places its object: constant work per box per break |
| Empty text shapes no substitute space: one line with no item, the strut's | The second break that aligned the substitute space as a zero-wide line is deleted |
| `Layout::height` no longer leaves out a last line with no item | Nothing: the line after a final newline still carries an empty run, so it counted on 0.12 too, and the itemless line 0.12 committed after a box overflowed a line's start is gone (`capture_lines` dropped it, and the size was read off the reported lines) |
| No letter-spacing after a cluster whose first character is default-ignorable (Blink's rule) | Inline box edge clusters, whose advance is their letter-spacing, are made of non-default-ignorable enclosing marks of the variation selectors' classes (`crates/seldon/src/text/inline/edge.rs`); other text takes parley's rule — see below |

Not reproduced, as parley's own change:

- Text with letter-spacing loses it after a default-ignorable character — a ZWSP, a ZWJ, a soft hyphen, a variation selector (`a_negative_letter_spacing_keeps_the_intrinsic_widths_of_two_breaks`).
- The bidi resolver ends a paragraph at every paragraph separator, a `\n` among them (UAX #9 P1), which can let trailing preserved spaces hang in right-to-left text (`right_to_left_content_keeps_the_intrinsic_widths_of_two_breaks`); a box's object is a bidi neutral rather than taking the level of the run before it.
- A box is an atom of the text: one too wide for its line at the line's start no longer ends the line at once (a `\n` after it ends the same line; a space after it hangs), and one that overflows can take an earlier emergency opportunity of `overflow-wrap` (`overflow_wrap_anywhere_keeps_the_intrinsic_widths_of_two_breaks`); a line holding nothing but a zero-size box takes the strut.
- Parley's one-pass content widths now count an empty layout's indent and measure a box as an atom (`a_positive_indent_…`, `a_hanging_indent_…`): the cases where they differ from the two breaks moved, never the two breaks' answer.
- Shaping moved to HarfRust 0.15; a font whose descender is positive is read as its magnitude; the shaping context across a box is its U+FFFC, so cursive joining no longer runs across an atomic box.

### Parley 0.14, not taken (2026-12-12)

The API port is small: `StyleRunBuilder::push_style` takes a `parent`
(`None` is what 0.13 did), `LayoutContext::style_run_builder` takes no text,
and `InlineBox` has no `kind`. With it, every `seldon` test passes but
three. Two are on behaviour 0.14 corrects: a box that starts between the two
regional indicators of one flag keeps the opportunity between the flags
after it (the last approximation listed in
`crates/seldon/src/text/inline/edge.rs`), and trailing white space of
left-to-right text in a right-to-left paragraph is reset to the paragraph
level and hangs at the end edge (UAX #9 L1, the limit recorded in
`docs/tracking/deviations.md` with
`an_rtl_container_sets_the_paragraph_level`). The third is
`a_box_s_edges_keep_their_advance_inside_arabic_text`, on the change that
holds 0.14 back (below).

What holds it back: 0.14 applies no letter-spacing inside a run of a cursive
script (CSS Text 4 §8.2.1; Arabic, Syriac, N'Ko, Mongolian and three more),
and an inline box edge cluster's mark has the `Inherited` script, so next to
Arabic text it joins the Arabic run and its advance, written as
letter-spacing, is dropped. On Ahem, `ب` + a box with 10px start and end
edges around `بب` + `ب` lays out 60px wide on 0.13 and 40px on 0.14; with
spaces around the box, 80px and 60px. Taking 0.14 needs another way to give
an edge its advance in cursive text. The 0.13 widths are asserted by
`a_box_s_edges_keep_their_advance_inside_arabic_text` in
`crates/seldon/tests/inline_boxes.rs`.

Parley 0.14 gives a cluster an advance beyond its glyphs in three ways
only: letter-spacing, which a cursive run moves onto word separators
(`parley-0.14.0/src/layout/spacing.rs:99-112`); word-spacing, on a cluster
that starts with U+0020 or U+00A0
(`parley_engine-0.14.0/src/shape/cluster.rs:163`); and an atomic box's
width. Each way around the cursive rule was tried or traced on 2026-12-12,
and none is taken:

- A mark with the edge marks' classes and a script of its own. U+0488,
  U+0489 and U+A670 are Cyrillic enclosing marks (Me, ccc 0, Joining_Type
  T, bidi NSM, CM, Extend, the same as U+20DD), so an edge cluster made of
  one is a Cyrillic run and keeps its letter-spacing; with it the 60px and
  80px above hold. But the itemizer gives a Common or Inherited character
  the script of the character before it
  (`parley_engine-0.14.0/src/itemize.rs:178-185`), so the spaces, digits
  and punctuation after such an edge, up to the next character with a
  script of its own, become Cyrillic too: letter-spacing applies to them,
  and a character the font lacks falls back through the Cyrillic fallback
  family (`parley-0.14.0/src/shape/mod.rs:271-274`; U+060C ARABIC COMMA
  after a box's end edge, for one). Measured: `ب` + a box
  with 10px edges around `بب` + `1ب`, letter-spacing 5px, is 75px wide; the
  paragraph without the box is 50px, so the 20px of edges are there and the
  `1` took 5px of letter-spacing an Arabic run does not give it. Putting the
  script back needs a mark of the cursive script after the carrier (Arabic,
  Syriac, N'Ko, Mongolian, Mandaic and Hanifi Rohingya have one, Phags-pa
  none). After an end edge, that mark puts two inserted characters between
  the box's last character and the next one, and the line-break override
  sees only two characters back (`LineBreakContext`,
  `parley_engine-0.14.0/src/break_overrides.rs:11-18`), so the Chromium
  rules that read that last character would have to be decided when the
  paragraph is built and carried in a choice among three end marks.
- U+00A0 between two U+200D. The joining forms on both sides hold (U+200D
  is join-causing) and U+00A0 keeps the letter-spacing in a cursive run,
  but U+00A0 is bidi CS rather than NSM, so an end edge between Arabic and
  Latin text takes the embedding level instead of the Arabic run's; it adds
  a justification opportunity; its line-break class is GL; and U+200D,
  unlike a joining-transparent mark, gives a letter the joined form even
  when the letter on the other side of the edge does not join.
- An atomic box (U+FFFC with the edge as its width). Its width is not
  letter-spacing, but the builder sets a soft wrap opportunity on both
  sides of every box (`parley-0.14.0/src/builder.rs:609-616`), which only
  the pair override can take back and which cannot tell an edge's U+FFFC
  from an atom's, and the shaper passes the neighbours the raw text as
  context (`parley_engine-0.14.0/src/shape/shaper.rs:390-391`), where U+FFFC
  is Joining_Type U, so the letters on both sides lose their joined forms.

What 0.14 changes in the two corrected tests: in
`a_box_starting_at_a_regional_indicator_keeps_the_flags_paired`, `🇺` + a
box with a 10px start edge around `🇸🇫🇷` at 35px lays out two lines, the
box's fragments at 10–30px on the first and 0–20px on the second; in
`an_rtl_container_sets_the_paragraph_level`, `aa bb` in a 30px right-to-left
container hangs the space after `aa` (advance 10) at 0–10px, with `aa` at
10–30px. `cargo update -p parley` also moves the `icu_*` crates from 2.3 to
2.4.

Two more facts about taking it. parley, parley_engine, parley_data,
parley_emoji and fontique 0.14 and parlance 0.1.2 declare
`rust-version = "1.96"`, and the workspace declares 1.95. And taking 0.14
removes read-fonts 0.46 and skrifa 0.49 from the lockfile
(`cargo update -p parley --dry-run` with the requirement at 0.14): only
parley 0.13 needs them (parley_engine 0.13 reads fonts with skrifa 0.49,
fontique 0.13 and harfrust 0.15 with read-fonts 0.46), while parley 0.14
depends on no skrifa, and its fontique 0.14 and harfrust 0.16 use read-fonts
0.47, the version skrifa 0.50 (glifo, terminus) uses.

### D. Paint — closed

A gradient-valued `color` on a **nested** run used to be ignored: the tile the
ramp filled from was one paragraph-level decision taken from the establishing
element's own style, so a solid-coloured block resolved no tile at all and every
nested run's gradient fell back to a solid fill.

The tile is now per run, because `color` is a per-run property
(`crates/terminus/src/paint/text.rs:107-126`, `:215-269`): the establishing element
keeps its padding box, and a nested element gets the union of its own line
fragments — each fragment's advance horizontally, its line box vertically. That
is the area `web-core`'s `color: transparent; background-clip: text` rewrite
paints over (`packages/web-platform/web-core/src/style_transformer/rules.rs:259-291`).
A nested scope that only *inherits* the gradient gets a union of its own rather
than the ancestor's tile, which is also what `web-core` does:
`--lynx-text-bg-color: inherit` plus `background-image: var(--lynx-text-bg-color)`
applies on every nested `x-text` (`x-text.css:7-31`).

Asserted by `a_gradient_color_on_a_nested_run_fills_only_that_run`
(`crates/terminus/tests/web_text_replication.rs:923`), which was the gap-ignored test
for this row and now runs.

A `background-color`/`background-image` on a nested scope used to paint nothing
at all for the same structural reason: the scope has no layout box, so there was
no box to paint a background into. Since the 2026-09-16 ruling it paints as an
**inline box's** background — one fragment per line, each spanning that
scope's own glyphs horizontally and the font's content area vertically — which
is what `web-core` gets by making a nested `x-text`/`inline-text` a
`display: inline` box (conflict [8](#8-inline-text-background-geometry)).
Six replicas assert it, from
`a_nested_scope_s_background_paints_behind_its_own_fragments_only`
(`crates/terminus/tests/web_text_replication.rs`), with the golden
`inline-text-background` beside them.

That ruling narrows one older claim. An `inline-truncation` marker still gets
no *box* — its slot stays empty, so nothing paints across the clamp line — but
a background declared on it now paints behind the marker's own fragment, as any
other inline scope's does.
`a_shown_truncation_marker_paints_its_runs_and_a_background_behind_them_only`
asserts both halves: blue behind the marker's own units, and nowhere left of the
cut, past the paragraph, or on the line above it.

### E. Absent surfaces

Each blocks replicas that could not be written at all.

- **The `layout` / `layoutchange` event.** *Closed 2026-10-20.* `layoutchange`
  is delivered over `terminus`'s ResizeObserver primitive by the adapter in
  `crates/bobcat-core/src/main/layout_change.rs`, and a `text`'s `layout` is a
  component event built from `terminus`'s text layout report list and
  `Document::text_lines`. `widening_a_text_dispatches_a_layoutchange_carrying_its_geometry`
  and `a_wrapping_text_reports_its_line_count_and_line_ranges` are un-ignored and
  pass; the first now also asserts the `dataset` the detail carries
  (`docs/tracking/deviations.md`).
- **`__AddClass`** and the `enableCSSSelector=false` cascade.
- **Text selection.** *Opened 2026-10-20.* A `text-selection` text holds the
  document's selection (`getSelectedText`, `setTextSelection`, the pointer
  gesture); no replica has been written against it yet.
- **Editable text controls.** No `<input>` or `<textarea>`; 54 catalogued cases
  are specified but unwritable.
- **`scrollIntoView`** and its CSSOM-View alignment computation. *Since
  2026-10-10 an entry point exists* (`Document::scroll_into_view`,
  `crates/terminus/src/scroll/into_view.rs:188`, and the `scrollIntoView` UI method
  on every element); the replicas have not been written against it yet.

### F. Recorded deviations, not gaps

- *Closed 2026-10-15, reversing the 2026-09-14 ruling:* `display: none` on a
  `text`. The UA sheet used to write `text { display: -lynx-text !important }`,
  which outranked an author's `display: none` too, so no `text` element could
  be hidden. The sheet declares no `display` for a text now, and the
  `-lynx-text` value itself was removed on 2026-10-17: a text tag is a
  paragraph by its element kind under every `display` but `none` and
  `contents` (`docs/style-assumptions.md` §D.15, `docs/tracking/deviations.md`).
  `display: none` hides a block text or an inline run as it does in both
  references. The replica
  `display_none_removes_a_text_block_and_an_inline_run_alike` runs.
- **A3. `text-maxline="1"` is a one-line clamp, not a one-line shape.**
  **Ruled (user, 2026-09-15): this engine follows native Lynx here.** Android
  builds the `StaticLayout` at the available width and calls `setMaxLines(1)`
  (`TextRenderer.shouldBeSingleLine()`,
  `lynx/platform/android/lynx_android/src/main/java/com/lynx/tasm/behavior/shadow/text/TextRenderer.java:181-184,231-245`),
  and iOS gives a container of the same size a `maximumNumberOfLines`
  (`lynx/platform/darwin/ios/lynx/shadow_node/text/LynxTextRenderer.m:1009-1031`),
  with the tail ellipsize reached only under `text-overflow: ellipsis`. So
  `text-maxline="1"` clamps the paragraph as it normally wraps, and neither
  `white-space: nowrap` nor a fill-available cap is forced. `web-core`'s
  `x-text[text-maxline="1"]` pair (`x-text.css:216-241`) — `nowrap` plus
  `max-width: -webkit-fill-available` — is therefore **not** replicated, and a
  one-line clamp stops at the last word boundary that fit rather than running
  to the parent's edge. The 09-14 marker ruling ([A0](#a0-truncation-marker-gating--ruled-not-a-gap))
  is unaffected: the marker stays gated on `text-overflow`. Two replicas assert
  `web-core` and stay `#[ignore]`d, marked DEVIATION rather than GAP —
  `a_single_line_clamp_caps_the_block_to_its_parent_s_available_width` (the
  88px cap) and
  `a_one_line_clamp_fills_the_available_width_instead_of_breaking_at_a_word`
  (the 384 ink), both in
  `crates/bobcat-core/src/main/tree/web_text_replication.rs`. Their passing
  sibling `a_one_line_clamp_keeps_the_nested_run_s_colour_and_the_parent_s_weight`
  keeps the card's style claim in CI.
- **A1. The truncation marker wears the cut run's colour.**
  **Ruled (user, 2026-09-15): this engine follows native Lynx here**, whose
  `tail-color-convert` defaults to false; `web-core` inverts that default. The
  full record is [A1](#a1-tail-color-convert--ruled-not-a-gap) above. The
  `web-core` replica `the_truncation_tail_takes_the_block_style_not_the_cut_runs`
  (`crates/seldon/tests/web_text_replication.rs:1471`) stays `#[ignore]`d and
  marked DEVIATION rather than GAP; its passing sibling
  `the_truncation_tail_keeps_the_cut_run_s_font_under_the_native_default` keeps
  the native geometry in CI.
- **`position: relative` insets on an atomic inline box are ignored.**
  **Ruled (user, 2026-09-17): this engine follows native Lynx here.** The atom
  stays in flow — it advances the line and breaks with it, only `absolute` and
  `fixed` leaving a paragraph — but `left`/`top`/`right`/`bottom` move nothing.
  Native applies relative offsets only to a `LayoutAlgorithm`'s in-flow items
  (`CalcRelativePosition`, one caller,
  `lynx/core/renderer/starlight/layout/layout_algorithm.cc:215-228` over
  `position_layout_utils.cc:38-71`), and a `<text>` returns at its
  `measure_func_` before any algorithm is built (`layout_object.cc:684-696`);
  `web-core` inherits the browser's shift instead, `x-view` carrying
  `position: relative`
  (`web-elements/src/elements/common-css/linear.css:142`) and being
  `display: inline-flex !important` inside a text (`XText/x-text.css:90-93`).
  No fixture pictures this, so there is no `#[ignore]`d `web-core` replica to
  mark DEVIATION; the native rule is asserted positively by
  `a_relative_atom_stays_in_the_line_and_only_absolute_leaves_it`
  (`crates/terminus/tests/web_text_replication.rs`), and reversing the ruling is one
  term in `place_and_hide`.
- **A baseline-less atom sits with its bottom *margin* edge on the baseline.**
  The one deviation here that runs the other way: **ruled (user, 2026-09-17)
  for CSS and `web-core` against native**. Native puts the bottom *border* edge
  on the baseline and lets `margin-bottom` hang below it —
  `GetOffsetFromTopMarginEdgeToBaseline` returns
  `GetLayoutMarginTop() + offset_height_` when a box reports no baseline
  (`lynx/core/renderer/starlight/layout/layout_object.cc:1118-1124`;
  `offset_height_` is the border-box height, `layout_object.h:170`) — so a 40x60
  atom with `margin-bottom: 8px` makes a 68px line here and a 60px one there.
  Asserted by the `.down` block of
  `an_atoms_margins_reach_the_line_and_step_its_border_box_in`
  (`crates/terminus/tests/web_text_replication.rs`); see
  [`deviations.md`](deviations.md).
- **C2. A `<text>` keeps its white space verbatim.**
  **Ruled (user, 2026-10-16): this engine follows native Lynx here**
  ([conflict 9](#9-white-space-in-a-text)). Three replicas assert `web-core`'s
  collapsing and stay `#[ignore]`d, marked DEVIATION rather than GAP, each with
  a passing native companion:
  `collapsible_whitespace_is_removed_at_the_start_of_a_line` (companion
  `leading_spaces_stay_in_a_text_the_way_native_lynx_keeps_them`, seldon),
  `a_text_nested_in_a_text_is_an_inline_run_that_scopes_only_its_own_colour`
  (companion `a_nested_text_run_keeps_the_markup_s_newlines_in_a_text`) and
  `adjacent_text_siblings_are_separate_blocks_and_collapse_their_own_newlines`
  (companion
  `adjacent_text_siblings_are_separate_blocks_that_keep_their_own_newlines`),
  both in `crates/bobcat-core/src/main/tree/web_text_replication.rs`. Nine
  more replicas there whose claim is not the collapsing carry the fixture's
  indentation the way a compiled card does — as the literal text the browser's
  collapsing leaves — and say so in their doc comments.
- `var()` inside an `@font-face` descriptor is not substituted. Correct per
  css-variables-1 §3; the browser `web-core` runs on behaves identically.
- `x-text`, `inline-image` and `inline-text` are `web-core`'s *HTML* mappings of
  Lynx tags, not Lynx tags. The PAPI mints `text`, `image` and `raw-text`.

## Coverage holes — closed

A re-assessment found four places where the suite reported green on something it
did not actually cover. All four are now closed; they are recorded because the
failure mode is easy to reintroduce.

- **Custom `<inline-truncation>` was carried by zero ignored tests**, and
  `truncation_content_is_skipped_entirely_when_no_maxline_is_declared` passed for
  a reason `web-core` does not share: `web-core` skips the subtree because the
  block is not in the overflowing-maxline state, whereas here
  `inline-truncation { display: none }` was unconditional, so the test would
  still have passed with the whole feature deleted. That negative case is kept
  and now asserts the engine's own rule — the child is a text scope either way,
  and the paragraph's two measures are what differ. Its **positive twin**, the
  same paragraph with a `text-maxline` it overflows, is what pins the feature;
  it and four more replicas (three at the tree layer, one at the terminus layer) now
  pass, and three further tests were added on top. See
  [Custom `<inline-truncation>` content](#custom-inline-truncation-content-and-the-display-contents-wrapper).
- **`@font-face` → shaping** is now carried by a test in the terminus file — written
  ignored against the gap, un-ignored when the loader seam closed it above — and
  the `bobcat-source` module doc states that its nine green tests cover the wire
  and lowering only.
- **`scrollIntoView` could not be carried by a test** when this was written.
  There was no entry point in `crates/terminus/src/scroll/`, so a test could only
  re-implement CSSOM-View inside itself and assert nothing about the engine.
  The entry point now exists (`Document::scroll_into_view`, 2026-10-10), and
  the replicas remain to be written against it; the two
  `a_text_block_is_a_*_axis_scroll_target_like_a_view` tests pin scroll-target
  geometry and say explicitly that they do not pin alignment.
- **The four `text/set-native-props-*` cases are out of scope** (user,
  2026-10-21). They test web-core retargeting a `setNativeProps({text})` push
  onto a text's leading `raw-text` child; this engine writes the `text`
  attribute on the element, which `text[text] { content: attr(text); }`
  renders in place of its children, and does not support the retargeting. Their
  replicas and their e2e cards were deleted. Still genuinely absent: a direct
  MTS selector PAPI, `__AddClass`, and any rect field in `nodeFields`, so the
  geometry half of the SelectorQuery case stays blocked.

## Native ↔ web conflicts

`AGENTS.md` resolves these to `web-core` by default. Conflicts 1, 3, 7 and 9
were put to the user and decided the other way; conflict 8 was put to the user and
confirmed as `web-core`; the rest stand as `web-core`.

### 1. Truncation marker gating

| | Behavior | Evidence |
| --- | --- | --- |
| native | The `text-maxline` ellipsis appears **only** under `text-overflow: ellipsis`; the default `clip` clamps with no tail | Harmony `text_shadow_node.cc:63-66,:162-164`; Android `TextRenderer.java:185-200`; iOS `LynxTextRenderer.m:1013-1021` |
| web-core | **Unconditional.** `text-overflow` is never read in JS; maxline ≥ 2 uses `-webkit-line-clamp`, maxline = 1 has the stylesheet declare `text-overflow: ellipsis` itself | `x-text.css:207-210,:216-230,:239-241`; `XTextTruncation.ts:349-366` |
| lynx-vello | Gated — **matches native** | `truncate.rs:95,:135` |

**Decided (user, 2026-09-14): the gating stays.** So on `text-maxline` this
engine follows native rather than the stated compatibility target, and on
`text-maxlength` — which both references leave ungated — it follows neither. See
[A0](#a0-truncation-marker-gating--ruled-not-a-gap).

### 2. The ellipsis glyph

Native uses one `…` (U+2026); `web-core` uses three ASCII periods. This engine
follows the web form, with the web slow path's 3-unit retreat.

### 3. `tail-color-convert` default

| | Behavior | Evidence |
| --- | --- | --- |
| native | A BOOL defaulting to **false**: the truncation marker keeps the attributes of the run the cut landed in, and `true` rewrites only its foreground colour | `lynx/js_libraries/types/skills/text.md:71-76`; Android `TextRenderer.convertTailColor`; iOS `LynxTextRenderer.m overrideTruncatedAttrIfNeed` |
| web-core | Defaults to **true**: the marker is a pseudo-element of the outer box and takes the block's whole style, and `="false"` selects a separate measured path that splices the dots into the cut run | `XTextTruncation.ts:88-104`; `x-text.css:200-241` |
| lynx-vello | A boolean defaulting to false, converting the fill colour only — **matches native** | `crates/bobcat-core/src/main/tree/text.rs:26-41`; `crates/terminus/src/paint/text.rs:151-187` |

**Decided (user, 2026-09-15): native wins.** Absent from the native C++ core, the
attribute exists only in the Android/iOS shadow nodes; the ruling takes their
reading rather than the compatibility target's. See
[A1](#a1-tail-color-convert--ruled-not-a-gap).

### 4. Inline image sizing

Native sizes an `<image>` in a `<text>` from its **specified** CSS width/height,
with indefinite → 0 and no intrinsic sizing; the web target resolves `auto` to
the image's intrinsic size (`css-text.md`).

### 5. `line-height` scope

Native's textra applies `line-height` paragraph-wide; the web applies it
per-run. This engine follows the web
(`crates/seldon/src/text/paragraph/style.rs`).

### 6. The `text` attribute with children present

Native uses an element's own `text` only when `childCount == 0`, and redirects
the write into the first child when that child is a `raw-text`. `web-core`
reflects unconditionally. Since #227 this engine follows `web-core`.

### 7. `text-maxline="1"` geometry

| | Behavior | Evidence |
| --- | --- | --- |
| native | A one-line clamp of the paragraph as it normally wraps: the layout is built at the available width and told to keep one line | Android `TextRenderer.java:181-184,231-245`; iOS `LynxTextRenderer.m:1009-1031` |
| web-core | A one-line *shape*: `white-space: nowrap` on the inner box and `max-width: -webkit-fill-available` on the host, so the line never breaks and runs to the parent's edge | `x-text.css:216-241` |
| lynx-vello | Clamped — **matches native** | `crates/seldon/src/text/block/mod.rs` truncation path; the UA sheet declares neither |

**Decided (user, 2026-09-15): the clamp stays.** See
[F](#f-recorded-deviations-not-gaps).

### 8. Inline-text background geometry

| | Behavior | Evidence |
| --- | --- | --- |
| native | Fills the **line box**: an inline `text`'s background is a span over the paragraph's characters, drawn from the line's top to its bottom | Android — `InlineTextShadowNode.buildStyledSpan` attaches a `BackgroundColorSpan` for the colour and a `LynxTextBackgroundSpan` for the image (`platform/android/lynx_android/src/main/java/com/lynx/tasm/behavior/shadow/text/InlineTextShadowNode.java:97-105`), and the latter's `drawBackground` sets the drawable's bounds to `(start, top, end, bottom)` — the line's own top and bottom (`LynxTextBackgroundSpan.java:23-39`). iOS sets `NSBackgroundColorAttributeName` on the attributed string (`platform/darwin/ios/lynx/base/LynxTextStyle.m:269`), which `NSLayoutManager` fills over the line fragment |
| web-core | The **inline box's** background area, one fragment per line over the font's content area — ascent above the baseline, descent below — because a nested `x-text`/`inline-text` is `display: inline` and the browser paints it as css-backgrounds-3 says | `packages/web-platform/web-elements/src/elements/XText/x-text.css:52-67`, which adds nothing to that but `background-clip: inherit` |
| lynx-vello | One fragment per line over the content area — **matches web-core** | `crates/terminus/src/paint/text.rs`'s `inline_background_fragments`; `crates/terminus/src/paint/walker.rs`'s `paint_inline_backgrounds` |

**Decided (user, 2026-09-16): inline-text backgrounds are supported, and follow
web-core.** The observable difference is the half-leading: with `line-height`
larger than the font's content area, the web leaves the leading unpainted and
native does not. Two approximations are recorded with the implementation rather
than as gaps: each fragment is painted as a whole box, so `border-radius` rounds
every fragment (`box-decoration-break: clone` where the web default is `slice`,
and the fork has no property to say otherwise), and an atomic inline box inside
a scope is unioned into its fragment on both axes where a browser would let a
taller atom overflow the band.

### 9. White space in a `text`

| | Behavior | Evidence |
| --- | --- | --- |
| native | None processed: the string reaches the platform engine as written, so space runs, leading spaces, tabs and newlines all stay; a tab stops every 20px on Android; `white-space` parses as `normal` or `nowrap` only, and under `nowrap` Android deletes everything from the first newline; a newline that ends the text leaves an empty last line in Android's `StaticLayout`, counted in the measured height | `lynx/core/renderer/dom/fiber/raw_text_element.cc:16-46`; `lynx/core/renderer/css/parser/enum_handler.cc:76-89`; Android `BaseTextShadowNode.java:494-498`, `TextRenderer.java:720`, `TextRenderer.java:850-867`; iOS `LynxBaseTextShadowNode.m:240-249`, `LynxTextRenderer.m:1024-1025`; textra `text_layout_textra.cc:569-575` |
| web-core | css-text-3 in the browser: runs collapse, a space at a line start is removed, and only `raw-text` keeps newlines (`white-space-collapse: preserve-breaks`) | `packages/web-platform/web-elements/src/elements/XText/x-text.css:261-265` |
| lynx-vello | Verbatim — **matches native** (Android for tabs, the `nowrap` cut and the empty last line) | `WhiteSpaceProcessing::Verbatim` in `crates/seldon/src/text/paragraph/content.rs`, `TabStops::Native` in `crates/seldon/src/text/paragraph/tab.rs`, the UA rule in `crates/bobcat-core/src/main/tree/text.rs` |

**Decided (user, 2026-10-16): a `text` follows native.** `<markdown>`'s
paragraphs are standard inline formatting contexts, not `text`, and keep
collapsing. Replicas whose
claim is the browser's collapsing are DEVIATIONs with native companions (F);
replicas whose claim is something else write the fixture's indentation the way
a compiled card carries it, which the tree replication file's module doc
explains. Two follow-up rulings (user, 2026-10-16) also follow native:
`white-space: pre`, `pre-wrap`, `pre-line` and `break-spaces` on a `text`
wrap with every line shown, as native's dropped keyword leaves them, and only
`nowrap` cuts at the first newline; and a newline that ends the text adds an
empty last line, as Android's does (iOS and Harmony unconfirmed). Whether
iOS's one-line limit marks the hidden lines with a tail ellipsis stays
unconfirmed (`docs/tracking/deviations.md`, Text layout).

## Not replicated

- **`x-textarea` / `x-input` (75 cases).** Blocked on an editable-text
  subsystem that does not exist. **Ruled out of scope (user, 2026-09-14): not
  to be built.** The catalogue stands as their specification if that reverses;
  the rows worth transcribing first are `x-textarea/min-height-max-height`
  (content-driven height under min/max), `placeholder-font-size` (the
  precedence matrix), `x-input/type-value-do-not-show-input`, and
  `attribute-maxlength-change-do-not-change-value` (commit ordering).
- **`x-markdown` (36 cases).** `markdown` is a real Lynx element, but its text
  layout is delegated to a non-vendored third-party library (Serval/lynxtextra)
  through a platform `CustomMeasureFunc`, while the web implementation is an
  independent markdown-it + DOMPurify + shadow-DOM reimplementation. The two
  share no layout code, so neither is evidence about a parley-based pipeline.
  Already filed "Rare" in [`components.md`](components.md).
- **The `*-no-js` fixtures.** They exercise the browser's custom-element upgrade
  fallback (`raw-text:not(:defined)::before { content: attr(text) }`). There is
  no upgrade phase here; their rendered result duplicates
  `x-text/text-attribute-text`, which is replicated.
- **Selection screenshot cases.** Their oracle is the browser's UA `::selection`
  highlight after a Playwright `selectText()`.
- **Encoder-internal cases** — HTML tag-name remaps, `::placeholder` selector
  rewriting, SSR HTML strings, and losses inside `@lynx-js/css-serializer` that
  happen before the wire format exists.

## Reproducing

```bash
cargo test -p seldon --test web_text_replication
cargo test -p terminus --test web_text_replication
cargo test -p bobcat-source --test web_text_css_replication
cargo test -p bobcat-core --lib web_text_replication
```

Append `-- --ignored` to any of them to run the gap list.
