# Editable text: `contenteditable` in the engine, IME bridged per host

Status: design ruled 2026-10-14; series E1–E5 implemented (sections below).

## Ruling

Editable text is laid out, painted and edited **inside the engine** (route B,
the Chromium/WebKit/Clay/Flutter model). The host platform contributes only
what an engine cannot: the input method (composition, candidates,
autocorrect) and the clipboard. The alternative, an OS-native text field composited above the engine's
rendered surface, was surveyed and rejected: the committed frame cannot produce the
"everything painted above this element" region such a view would need to mask
itself with, and every project that tried it (Flutter, Lynx native, Compose
Multiplatform) carries a fallback path for exactly that case.

Other rulings that shape the design:

- `terminus` follows the **browser standard**: HTML `contenteditable`, the
  Selection/caret model, `beforeinput`/`input` (`InputEvent.inputType`,
  `data`, `isComposing`), `compositionstart`/`compositionupdate`/
  `compositionend`, `focus`/`blur`. Lynx's `x-input`/`x-textarea` and their
  `lynxinput`-shaped events are a layer *over* this, as web-core wraps a real
  `<input>`.
- The engine-side command set is Chromium's (`ImeSetComposition`,
  `ImeCommitText`, `ImeFinishComposingText`, `SetCompositionFromExistingText`,
  `DeleteSurroundingText`, `ExtendSelectionAndDelete`,
  `SetEditableSelectionOffsets`) and the published state is Chromium's
  `TextInputState` (type, mode, action, whole value, selection, composition,
  caret and composition character bounds). Both are proven on five platforms.
- Value authority races (a stale script write overtaking a keystroke) are
  **not managed**: last write wins.
- **No event is cancelable from script** (user ruling 2026-10-19, keeping the
  2026-08-17 one): `beforeinput` and the other editing events are dispatched
  not cancelable, an edit always applies, and the `keydown` and pointer
  editing default actions run whatever a listener does. A Lynx event object
  has no `preventDefault`, and web-core's root listeners are
  `passive: true`. The embedder's `InputEvent::default_prevented` is the only
  veto; a Rust component that ever needs one sets a `canceled` flag on `terminus`'s
  `EventWalk` beside its stop flag (`docs/tracking/deviations.md`).
- Pointer events over an editing host are routed exactly like any other
  element's; the engine, not the host, turns them into caret placement.
- Text features that need a real native control (inline prediction,
  password autofill) are out of scope for this series.

## Why the host can answer the OS synchronously

Chromium waits up to 1.5 s for `firstRectForCharacterRange:`; WebKit waits 1 s
for the autocorrection context. Both waits exist because the editor lives in another
process. Here the editor (bobcat-main) and the host thread share a process
and already share `Arc<CommittedFrame>`, so the host receives a complete
`TextInputState` on every change through the view's notice queue and answers
every synchronous OS query from it with no wait.

## Architecture

```
          bobcat-main (Document, realm)                 host thread (Painter, LynxView::pump)
 ┌─────────────────────────────────────────┐    ┌──────────────────────────────────────────┐
 │ terminus::link::editing                             │    │ embedder IME client                       │
 │  • editing host = contenteditable elem   │    │  macOS: winit Ime + KeyEvent.text         │
 │  • Selection/Cursor over the host's      │    │  wasm:  hidden <textarea> proxy in facade │
 │    paragraph (its own, or its anonymous  │    │  headless: test driver                    │
 │    box's), offsets via its source map    │    │                                           │
 │  • composition range                     │    │                                           │
 │  • commands (insert, delete, move, …)    │◀───│ LynxView::edit(Command)    (counted FIFO) │
 │  • TextInputState snapshot per change    │───▶│ ViewNotice::TextInputState(TextInputState)│
 │ paint::text paints caret/selection/      │    │ Painter unchanged: text is painted content│
 │   composition underline from that state  │    └──────────────────────────────────────────┘
 └─────────────────────────────────────────┘
```

### Editing host (`terminus`)

- An element is an **editing host** when its `contenteditable` attribute is
  present and not `"false"` (case-insensitive). `"true"`, `""` and
  `"plaintext-only"` are all treated as plain-text editing in this series;
  rich-text editing of nested inline elements is deferred.
- **Editing is decoupled from the text container** (user rulings
  2026-10-19). A host keeps the layout its element kind and its `display`
  give it, and its text is edited in whichever paragraph that is:
  - a Lynx `<text contenteditable>` (such as `x-textarea`'s editor, E5)
    keeps its Lynx paragraph — verbatim white space,
    `text-maxline`/`text-maxlength` truncation — in its own
    `TextStore::Block`;
  - a block container (an engine sheet's `display: block`, such as
    `x-input`'s editor, E5) keeps its own standard inline formatting context,
    `TextStore::Flow`;
  - any other element — a flex, grid, linear or relative `view` or `div` —
    lays its loose text out in the anonymous block box around it
    (`terminus::tree::anonymous`, #434), whose standard inline formatting context
    is the paragraph. The host is that box's container.

  No `display` is forced: a `display: none` host is hidden and cannot be
  focused. The UA sheet only defaults white space, with no `!important`:
  `[contenteditable]:not([contenteditable="false" i]) { white-space: pre-wrap; }`,
  so typed spaces and line breaks show; a `<text>` ignores it, being
  verbatim, and an author `white-space: normal` collapses what the host
  shows while its value keeps every character.
- Content model in this series: the host's text is the concatenation of its
  direct text-node children, in content-walk order. The first edit
  normalizes the host to exactly one text node. Element children inside a
  host are not edited and make the host read-only for commands that would
  cross them (recorded limitation).
- Selection and caret are parley `editing::{Cursor, Selection}` values over
  the host's committed paragraph layout, refreshed after every relayout
  (`Selection::refresh`). The layout's bytes are not the value's: collapsed
  white space, an inline box's edges and a truncation tail move them. The
  paragraph's source units are the value's UTF-16 units, so every
  conversion goes value byte → UTF-16 unit → layout byte and back through
  the paragraph's own source map (`seldon::text::paragraph::OffsetMap`).
  Offsets published to the host are UTF-16 code units into the host's
  value.
- `Document` gains a minimal **focus model**: one focused element, `focus(node)`
  / `blur()`, `focus`/`blur` dispatched non-bubbling (and `focusin`/`focusout`
  bubbling) through the existing component-event path. Only editing hosts that
  are being rendered are focusable in this series.
- Painting (`paint::text`): selection highlight behind the glyphs, the caret
  (`caret-color`, falling back to `color`), and a thin solid underline under
  the composition range. Caret blink is deferred (needs a painter-side toggle;
  a main-thread timer would recommit every 500 ms).

### Commands (`terminus::link::editing::Command`, applied on bobcat-main)

Chromium's set plus the local editing actions a keyboard produces:

| Command | Effect |
|---|---|
| `SetComposition { text, selection }` | replace the composition (or the selection when none) with `text`; selection inside it |
| `CommitText { text, relative_cursor }` | delete the composition, insert `text`, place the caret |
| `FinishComposition { keep_selection }` | commit the composition as-is |
| `SetCompositionFromExistingText { range }` | mark committed text as the composition |
| `DeleteSurrounding { before, after }` | delete UTF-16 units around the selection |
| `ExtendSelectionAndDelete { before, after }` | widen then delete |
| `SetSelection { range }` | UTF-16 selection |
| `SelectFromPoint { point, extend }` / `SelectWordAtPoint` / `SelectLineAtPoint` | pointer placement, host-local CSS px |
| `Insert(text)`, `InsertLineBreak`, `DeleteBackward`, `DeleteForward`, `DeleteWordBackward`, `DeleteWordForward`, `Move(Granularity, Direction, extend)`, `SelectAll` | keyboard editing |

Every command that changes the value dispatches `beforeinput` (not
cancelable, see the ruling) then `input` with the standard `inputType`;
composition commands dispatch the `composition*` events, and `isComposing` is
true on inputs inside one.

### `TextInputState` (published to the host)

```
TextInputState {
  host: Option<NodeId>,            // None = nothing editable focused
  input_type: Text | Password | …, // from the element layer's attributes later
  input_mode, enter_key_hint,       // HTML inputmode / enterkeyhint attributes
  value: String,                    // whole value
  selection: Range<u32>,            // UTF-16
  composition: Option<Range<u32>>,  // UTF-16
  caret: Rect<f32>,                 // viewport CSS px, committed geometry
  editable_bounds: Rect<f32>,       // host border box, viewport CSS px
  composition_bounds: Vec<Rect<f32>>// one per UTF-16 unit of the composition
}
```

Published as `ViewNotice::TextInputState` after every commit in which it
changed, drained in `LynxView::pump` on the host thread. Geometry is the
committed one (main's adopted scroll offsets); it lags a fling by one mailbox
take, which only moves the candidate window, never the text. The per-frame
geometry query over `CommittedFrame` is the recorded follow-up if that matters.

### Host → engine

`LynxView::edit(Command)` on the host thread sends a counted
`ToMain::Edit(..)`, so it is ordered with pointer input and acknowledged by the
next frame post (E2 named it after `terminus::link::editing::Command`, which it carries
as it is, rather than `ime`/`ImeCommand`: the same call carries a host's own
selection and editing commands). Keyboard keys travel as `InputKind::Key` (PR
#407) with the **text the key typed** (`text`, since E3), which main inserts
as the key's **default action** when an editing host is focused — never the W3C `key` value. A host whose platform
reports a key's text through its input method instead (a browser's
`beforeinput`) sends the key with `text: None` and the text as one
`CommitText`, so it is inserted once. A host whose platform reports deletions
and line breaks that way too sets the view's
`TextInputSource::Commands` (E4), after which a `keydown` only moves the
selection and selects all. Keys the IME consumed arrive as `Edit`
commands; a browser's `keydown` for them carries `key = "Process"`, and
winit's macOS backend sends no key event for them at all (E3).

## Series (one PR each, not stacked)

| PR | Crates | Scope | Depends on |
|---|---|---|---|
| **E1** | terminus, bobcat-core (UA sheet) | editing host, focus model, selection/caret/composition state, commands, caret + selection + composition painting, `TextInputState`, unit tests + goldens | — |
| **E2** | bobcat-core, bobcat-element (dom: two small additions) | `ToMain::Edit`, `LynxView::edit`, `ViewNotice::TextInputState` → `EngineEvent::TextInputStateChanged`, standard events into the realm (`EventDetail::{Input, Composition, Focus}` with string data), no cancellation channel (ruled 2026-10-19), pointer → caret placement and keyboard default actions on the main thread | E1, #407 |
| **E3** | bobcat-cli (macOS) | winit `Ime` → commands, `set_ime_allowed` / `set_ime_cursor_area` from the state, `KeyEvent.text` insertion, headless driver | E2 |
| **E4** | bobcat-wasm (bobcat-core: the text-source flag) | hidden `<textarea>` proxy in the facade (`beforeinput`/`composition*` → `bobcat-edit` → `LynxView::edit`), keyboard focus, `TextInputState` → `bobcat-text-input`; `EditContext` recorded as the follow-up | E2 |
| **E5** | bobcat-core (components), bobcat-element | `x-input` / `x-textarea`: UA shadow tree with a plain-text editing host, attributes (`value`, `placeholder`, `type`, `maxlength`, `confirm-type`, `disabled`, `readonly`, `input-filter`, `send-composing-input`; `x-textarea`'s `min-height`, `max-height`), `lynxinput`/`confirm`/`selection`/`focus`/`blur` in web-core's shape, methods (`setValue`, `getValue`, `focus`, `blur`, `setSelectionRange`, `select`) | E2 |

Deferred after E5, in the order the survey ranks them: clipboard (needs a host
notice pair), caret blink, `::selection` colors, rich-text hosts, undo/redo,
spellcheck markers, the `EditContext` path for the browser host (E4).
Platforms the engine does not support (iOS, Android, Windows) are out of
scope.

## Native vs web-core conflicts recorded for E5

Recorded in `docs/tracking/deviations.md` ("`x-input` / `x-textarea`"),
web-core followed in each: `send-composing-input` off by default (native
on); `maxlength` 140 by default (native unlimited) and counted in UTF-16
units without native's whole-cluster rule; `input-filter` removes what
matches (native keeps what matches); a textarea confirms only with
`confirm-enter` (native: whenever `confirm-type` is not the default);
`getValue` of a field not focused answers the selection it kept, a caret at
the end when it never had one (native `-1`);
`selection` fires for selected ranges only (native: every change).

One follows native instead (2026-10-19): `x-textarea` enforces
`maxlines`, which web-core does not read. The Lynx tags `input` and
`textarea` are the fields, as in web-core and native (user ruling
2026-11-26, reversing the 2026-10-19 ruling that kept them as HTML names;
"Tags" below).

## E1: what was built

`terminus::link::editing` (`crates/terminus/src/editing/`; `paragraph.rs` resolves a host's
paragraph and converts offsets), the UA rule in
`crates/bobcat-core/src/main/tree/ua_sheet.rs` (`EDITING_HOST_RULE`), the
caret, selection and composition painting in `crates/terminus/src/paint/text.rs`
and `walker.rs`, and the offset bridge in `seldon`
(`crates/seldon/src/text/paragraph/offsets.rs`). No host code, no realm
code.

Public surface:

- `Document::{is_editing_host, focus, blur, focused, take_focus_events}`;
  `editing::{FocusEvent, FocusEventKind}`.
- `Document::{prepare_editing, commit_editing, apply_editing}`;
  `editing::{Command, Granularity, Direction, PreparedEdit, EditOutcome,
  EditEvent, EditEventKind}`.
- `Document::text_input_state`; `editing::{TextInputState, InputType,
  InputMode, EnterKeyHint}`.
- `seldon::text::paragraph::OffsetMap` (`display_text`, `source_len`,
  `cut_byte`, `truncated`, `unit_to_byte`, `unit_to_byte_or_end`,
  `byte_to_unit`, `unit_before`), from `TextBlock::offset_map` and
  `InlineFlow::offset_map`.

### Choices made where the design left one

- **Focus events stay in `terminus`.** `focus`/`blur` queue `FocusEvent`s
  (`blur`, `focusout`, `focus`, `focusin`, each with its `relatedTarget`) on
  the document, drained by `Document::take_focus_events`, the shape of
  `take_document_requests`. `bobcat-core`'s `ComponentEvents` is not touched:
  its drain dispatches every entry into the realm, and E1 wires nothing to
  the realm. E2 drains the queue into its dispatch with no `terminus` change.
- **Focus fixup fires nothing.** A focused host that leaves the document
  (the removal path) or stops being a host (`contenteditable` removed or set
  to `"false"`) loses focus with no event, as HTML's focus fixup rule says.
  `focus()` on the focused element is a no-op that answers `true`, and puts
  the caret at the start of the value, as browsers do for `element.focus()`
  (since 2026-10-19 only for a host never focused nor written; any other
  restores the selection it retained, `Document::host_selection`).
  A host inside a shadow tree counts as connected through its shadow host, so
  E5's UA shadow trees can be focused.
- **`:focus` is the focused host.** `focus`/`blur` set and clear
  `ElementState::FOCUS`; `:focus-within` and `:focus-visible` still match
  nothing.
- **Points are host border-box CSS px.** `SelectFromPoint` and the other
  pointer commands take the point relative to the host's border-box origin,
  the space `bounding_client_rect` puts the host in; `terminus` subtracts the
  border and padding.
- **`CommitText`'s `relative_cursor` is Blink's**: relative to the end of the
  inserted text (`0` = just after it), in UTF-16 units, clamped to the value.
- **Event order follows UI Events and Input Events Level 2.**
  `compositionstart`, then per update `beforeinput` (`insertCompositionText`),
  `compositionupdate`, the change, `input`; `compositionend` alone at the
  end. A commit with text is `insertCompositionText` (Chromium), not Safari's
  `deleteCompositionText` + `insertFromComposition`. No `beforeinput` is
  cancelable here (the ruling above; Level 2 makes all but
  `insertCompositionText` cancelable). `Insert` during a composition ends it
  first (`compositionend`, then `insertText`). `DeleteSurrounding` reports
  one `beforeinput`/`input` pair for both sides (`deleteContentBackward` when
  anything before the selection goes, else `deleteContentForward`) where
  Blink reports two;
  `ExtendSelectionAndDelete` is `deleteContentBackward`. `deleteByCut` and
  `insertFromComposition` are not produced.
- **The prepare/commit seam.** `prepare_editing` computes the replacements,
  the selection and composition after them, and the event list, touching
  nothing but layout. `PreparedEdit::commit_index` says how many events go
  before the change. `commit_editing` refuses (`applied: false`) when the host
  lost focus or its value changed since the edit was prepared, so a listener
  that rewrote the value wins (last write wins). E2 dispatches the first part,
  commits, dispatches the rest.
- **Layout-reading commands lay out first.** Pointer placement, movement and
  the cluster and word deletions run `Document::layout` before they measure,
  as an editor must; offset-only commands do not. After a value change the
  selection is held as byte offsets until the next layout pass rebuilds the
  parley selection from them (`Selection::refresh` otherwise).
- **Normalization unlinks, never frees.** The first value change gives the
  whole value to the first text child and unlinks the others (their owner,
  such as a script handle, still owns them); a host with no text child gets a
  new one, owned by the host.
- **Selections are lenient, deletions exact.** `SetSelection` and
  `SetComposition`'s selection round an offset inside a surrogate pair down
  to the character's start and clamp past the end; `DeleteSurrounding` and
  `ExtendSelectionAndDelete` refuse a range that would split a pair.
- **`TextInputState`** carries the selection as `start ≤ end`; `caret` is the
  focus's caret box, 1 CSS px wide; `composition_bounds` gives each UTF-16
  unit the box of the grapheme cluster it belongs to (both halves of a pair
  share one). An empty host that establishes its own paragraph has one
  empty line (below), and its caret is that line's; the caret of a host with
  no paragraph is one used line tall (`line-height`, `normal` as 1.2 ×
  `font-size`). Geometry is the last committed layout's;
  `text_input_state` runs no pass.
- **Painting.** The selection highlight is a UA constant (`#B4D5FE`), painted
  over inline backgrounds and under shadows and glyphs; the caret only shows
  for a collapsed selection; the composition underline is 1 CSS px in the
  text colour, half the descent under the baseline.
- **The paragraph of a host** (`Document::paragraph_node_of`): the host
  itself when it establishes a paragraph (a Lynx text element, a block
  container), else the anonymous block box of its first text child, whose
  container is the host. A host with element children can have several
  boxes; it is read-only, so the first one serves its selection.
- **An empty host is one line tall.** A paragraph an editing host
  establishes (a Lynx text element's, a block container's) that has no
  content — no text and no atomic box; for an inline formatting context
  also text white space processing collapses to nothing — lays out exactly
  one empty line of the strut: the host's own font and `line-height` (CSS
  2.2 §10.8.1). The host is that line tall and the caret sits on it, as an
  HTML `<input>` or `<textarea>` is never shorter than one line;
  `Document::paragraph_line_count` answers 1. The layout host sets
  `strut_line_when_empty` on `BlockStyle`/`InlineFlowStyle` from
  `editing::has_line_if_empty`: the element is an editing host
  (`contenteditable`), or carries the node bit
  `Document::set_has_line_if_empty` sets. Blink's
  `LayoutBlock::HasLineIfEmpty` is the same pair: an editable root, or a
  style flag its text control inner editor's UA style sets. The bit is
  for a text control's editor, which `disabled` and `readonly` make
  `contenteditable="false"`: the field component sets it once on its
  editor, so an empty field stays one line tall while it cannot be
  edited, as native measures a field at its editor's height (user ruling
  2026-10-20). It is no second kind of editing host: it decides
  layout alone, and focus, commands and the UA rule still read
  `contenteditable`. Either input is a shaping input, so a change to the
  attribute or the bit invalidates the element's layout and rebuilds its
  paragraph. Parley (since 0.13) breaks empty text into one line with no item,
  whose box is style 0's, the strut (parley 0.12 shaped a substitute space
  there, which the core aligned and reported as no content); the line is
  zero wide, so `text-align` puts it and the caret at the start, the exact
  centre or the end, and it selects and hits nothing. Every other empty
  paragraph still lays out no line.
  (The editors' shadow sheet once asked for this with `min-height: 1lh`,
  which the fork's `lynx` grammar does not parse.)
- **A host with no paragraph.** A host that establishes no paragraph of its
  own — a flex, grid, linear or relative host — and is empty, or holds only
  white space, which such a container does not render (css-flexbox-1 §4),
  has none: it is edited on value offsets alone (a cluster is one code
  point there, a word or line move goes to the value's end), its caret sits
  at the content box's origin, one used line tall, and the walker paints
  that caret with the host's own box.
- **Offsets through the source map.** A value byte becomes a UTF-16 unit
  (`offsets.rs`), then a layout byte (`OffsetMap::unit_to_byte_or_end`); a
  layout byte becomes a unit read as a start (`byte_to_unit`) or, for a
  range's end, as an end (`unit_before`), then a value byte. A unit inside
  a collapsed white-space span lands on the byte the span emitted, and a
  layout byte there reads back as the span's first unit, so a caret placed
  between two collapsed spaces is shown on the one space and, once a layout
  pass has placed it, reported at the span's start. An inline box's edge
  bytes read as the unit after them, and a character move that only
  crossed an edge cluster steps on. Under `-webkit-text-security` every
  layout character is a mask standing for one character of the value, one
  or two units, so a caret is placed, moved and deleted by masks and a
  unit inside a masked surrogate pair lands on the pair's mask.
- **Trust is structural.** A paragraph's units are the value's when every
  child of the host is a text node, no generated `content` replaces them,
  and every run of the paragraph is the host's own
  (`EditableParagraph::shows_value`). Otherwise — generated `content`, an
  element child's text — every command but `SetSelection` and `SelectAll`
  is refused, and `text_input_state` reports a parley selection over such a
  paragraph collapsed at the value's end. A paragraph that is only stale
  behind the session's own change needs no exception: the change leaves
  the selection as value offsets until the next layout pass places it, and
  the commands that measure lay out first.
- **A truncation cut is per offset.** A `<text>`'s `text-maxline`/
  `text-maxlength` cut leaves bytes at and past `OffsetMap::cut_byte`
  showing the tail, no value text, and a `nowrap` `<text>` shows nothing
  after its first line. A command that must measure there — a move, a
  cluster or word deletion, a pointer placement landing on the tail — is
  refused; offset-only commands still apply, and a selection the layout
  cannot show stays held as value offsets and is painted at the end of
  what the layout shows.
- **Focus needs rendering.** `focus` refuses a host that is `display: none`
  or inside an element that is; a host no flush has styled yet is
  accepted. After every layout pass a focused host that is no longer
  rendered loses focus with no event, as HTML's focus fixup rule says.
- **`SetComposition` with empty text and no composition** deletes a range
  selection, as Blink's third case in `InputMethodController::SetComposition`
  does (for IMEs such as IBus-Anthy): no composition event, one
  `beforeinput`/`input` pair of `deleteContentBackward` (Blink's
  `DeleteSelection` and `TypingCommand::GetInputType` for
  `kDeleteSelection`), then the selection placed `selection` UTF-16 units from
  where the deleted range began (`SetEditableSelectionOffsets`). A collapsed
  selection changes nothing.

### Limitations

- **`caret-color` is not read.** The stylo fork compiles `caret-color` for
  Gecko only (its longhand has no `servo_pref`), so the caret is always the
  text colour (`caret-color: auto`). Enabling it is a fork change.
- **Read-only hosts.** A host with an element child refuses every
  value-changing command. A nested `contenteditable` inside a host is
  flattened into the outer paragraph and has no paragraph of its own.
- **Hosts whose paragraph shows other text are read-only.** Generated
  `content` leaves only `SetSelection` and `SelectAll` working, and past a
  truncation cut nothing that measures works (see above).
- **Collapsed white space snaps.** Under an author `white-space` that
  collapses, a caret between collapsed characters is shown on the one the
  run emitted and, after a layout pass, reported at the run's start; a
  deletion before it takes one of the value's characters.
- **A host's own scroll offset is not applied** to pointer points and
  geometry of a host that is itself its paragraph.
- **Clusters are parley's.** Cluster deletion and movement follow parley's
  shaping clusters, which depend on the font: with a face that lacks a
  combining mark, `e` and U+0301 can be separate clusters.
- **Visual, left-to-right movement.** `Character` and `Word` moves are
  visual; `Backward` means left. Right-to-left text moves visually too, which
  is the reverse of logical order there.
- **A trailing newline makes no line in an inline formatting context.** As
  in CSS, such a paragraph ending in `"\n"` has no empty last line box; the
  caret after it is placed on parley's empty trailing line, below the host's
  box (Chromium inserts a `<br>` there; a plain-text host here does not). A
  `<text>` host shows that empty last line, as native Lynx does.
- **Tabs.** A preserved tab advances to the paragraph's next tab stop: every
  8 space advances in an inline formatting context (`tab-size` is fixed at 8,
  the property being disabled under `lynx`), every 20px in a `<text>`.
- **No transforms in geometry.** `TextInputState` geometry, like
  `bounding_client_rect`, ignores transforms.
- **Not built yet:** caret blink, `::selection`, clipboard, undo. (The
  realm wiring of the focus and edit events is E2, below; `selectionchange`
  is built, see "Selection change events" below.)

## E2: what was built

The realm and host wiring of E1's kernel, in `bobcat-core` and
`packages/bobcat-element`: `crates/bobcat-core/src/main/runtime/editing.rs`
(the default actions, the edit and focus dispatches, the routing account, the
`TextInputState` publication), `LynxView::edit`, `ToMain::Edit`,
`ViewNotice::TextInputState`, `EngineEvent::TextInputStateChanged`, the new
detail kinds in `main/runtime/lib.rs` and `element-papi.ts`, and two small
`terminus` additions: `Document::has_editing_hosts` (removed 2026-10-21 with the
read-only selection, which routes the press unconditionally) and
`EventDetail::{Input, Composition, Focus}`.

Public surface:

- `LynxView::edit(&self, command: bobcat_core::editing::Command) ->
  Result<(), EngineError>` (`NotReady` before MTS boot or after the end, like
  the page updates).
- `EngineEvent::TextInputStateChanged(Box<bobcat_core::editing::TextInputState>)`.
- `bobcat_core::editing::{Command, Direction, Granularity, TextInputState,
  InputType, InputMode, EnterKeyHint}` (re-exports of `terminus::link::editing`).
- `terminus::link::Document::has_editing_hosts`; `terminus::link::event::EventDetail::{Input,
  Composition, Focus}`.

### How an edit runs

`MainThreadRuntime::apply_edit` is the one path for every editing command,
whatever produced it (`ToMain::Edit`, a `keydown`'s default action, a press's
caret placement): `prepare_editing`; dispatch `events()[..commit_index]` at
the host, bubbling and composed; `commit_editing`; stop if the commit refused
(a listener moved the focus or rewrote the value); dispatch the rest. Every
dispatch is the kernel's one `MainThreadRuntime::dispatch` (#448–#451): it
asks the listener table whether any realm or component hears the name and
builds no path when none does, then walks the path once, components at their
steps and each invited realm called once at the top. No event is cancelable
(the ruling above): `__BobcatDispatchEvent` keeps its signature, answers
nothing, and its event object has no `cancelable`, `defaultPrevented` or
`preventDefault()`. A listener that throws is reported as `ListenerFailed`
and stops nothing.

New detail kinds: `DETAIL_INPUT` (5: `inputType`, `data` or null,
`isComposing`), `DETAIL_COMPOSITION` (6: `data`), `DETAIL_FOCUS` (7: the
`relatedTarget`'s id or null). Each puts its W3C members on the event object
and leaves the `detail` `{}`, as `DETAIL_KEY` does. The Rust constant for the
pointer/wheel/touch kind was renamed `DETAIL_POSITION` to match the realm's.

### Choices made where the brief left one

- **The command is `edit`, not `ime`.** `LynxView::edit(Command)` carries
  `terminus::link::editing::Command` unchanged, which holds the keyboard and selection
  commands as well as Chromium's IME set.
- **Focus events are drained right after the press, not in the epilogue.**
  `terminus` queues focus events only from `Document::focus`/`blur`, which only the
  press default action calls, and HTML runs the focus update inside the
  `mousedown` default action, before the `mouseup` and `click` of the same
  burst; draining in the epilogue would deliver `focus` after them. The fixup
  rule (a removed or uneditable host) fires nothing, so nothing else can queue
  one. A future `focus()`/`blur()` element method (E5) drains its own.
- **Routing: an editing account in the painter's name set, by state.** The
  painter forwards an event only when its name is in the published routed
  set. Since #449 that set is derived from `terminus`'s listener table and the
  components' observed names in one function, `DocumentSlot::routes_given`;
  the editing account (`RouteAccount`, a bit per route in
  `DocumentSlot::route_accounts`) is one more term of it. A route flipping
  goes out through `DocumentSlot::change_names` after the waiting last
  removals (`apply_pending_last_removals`), the path an observed name's
  change takes, so each name moves only where the union changes, in order
  with the table's own changes. The kernel is not a registrant in the
  listener table: a row of its would be an invitee the dispatch has no realm
  to call for. The routes:
  - `pointerdown` and `click` while `Document::has_editing_hosts` (a counter
    `terminus` kept in the `contenteditable` setters and `free_node`); since the
    read-only selection (2026-10-21) from the page's first epilogue on,
    with no counter ("Read-only text selection" below);
  - `keydown` while `Document::focused()` is some;
  - `pointermove`, `pointerup` and `pointercancel` only while a mouse drag
    that placed a caret is held, opened by the press and closed when the
    drag ends (release, cancellation, a move with the button up, the focus
    moved, the next press) — `MainThreadRuntime::set_pressed`.

  The first two are synced by the page's epilogue before its commit
  (`DocumentSlot::sync_editing_routes`); the drag route is written inside
  the press's own job. The replica is a `watch` write with no
  acknowledgement and no wakeup, and `Painter::dispatch_input` polls the
  link before it routes, so every event the painter decides after the write
  sees it; one decided before it was filtered against the old set and never
  crossed. For a drag that means the first moves can be lost (the first one
  that crosses extends to its own position, so the selection catches up), and
  a release decided that early leaves the drag held until the next move with
  the button up or the next press. Likewise keys typed before the epilogue of
  the tap that focused a host are not routed. No hosted-node table reaches
  the committed frame. An event routed only on this account invites no realm
  and builds no path (the dispatch's own `hears` gate); `deliver_input_event`
  gates the default action on the account itself (`editing_routes(name)`),
  so it runs whether or not anything heard the event.
- **Touch and pen focus on the tap, a mouse on the press.** A mouse's
  primary `pointerdown` focuses the host and places the caret, as a
  browser's `mousedown` does. A finger's or pen's does it on the `click` the
  release produces (`deliver_input_event`, after `dispatch_click`, at the
  release target and position), as touch
  browsers do, so a drag the scroller consumed — which produces no `click`
  — does not focus the host it began on.
- **Multi-click counts presses, not clicks, for a mouse.** A browser selects
  the word on the second `mousedown`, so the main thread counts primary
  presses on the same host within `DOUBLE_CLICK_MILLISECONDS` (500 ms)
  itself, rather than reading `dispatch_click`'s count, which lands after the
  release. Two presses select the word, three or more the line. For touch
  and pen the same count runs over taps.
- **Only a mouse drags a selection.** A held mouse button's `pointermove`
  extends; a finger or pen dragging over a host is the scroll gesture, as on a
  touch browser.
- **A press outside every editing host blurs the focused one**, as a press on
  an unfocusable area does in a browser.
- **Keyboard mapping.** As the brief lists, plus meta-ArrowUp/ArrowDown to the
  value's start and end (`Granularity::Document`, the macOS binding), and
  Backspace/Delete doing nothing with ctrl or meta held rather than deleting
  one character. No platform-specific bindings (ctrl-arrow word movement,
  emacs keys on macOS).
- **`TextInputState` is compared every epilogue while a host is focused**,
  after the commit, so a geometry-only change (a relayout, a scroll the page
  adopted and committed) is published as well; nothing is computed while
  nothing is focused and nothing was.

### Limitations

- **No shift-click extension.** `InputKind::Pointer` carries no modifiers, so
  a press cannot say shift is held; extending by shift-click needs that field
  in `terminus::link::input` and every host filling it in.
- **No listener stops an edit or an editing default action** (the ruling):
  a browser's `beforeinput`, `keydown`, `pointerdown` or `mousedown` listener
  could.
- **A touch drag that scrolls nothing still taps.** This engine's `click`
  has no movement slop (only a consumed scroll or a cancel suppresses it), so
  a finger dragged over a host outside any scroller focuses it on release.
- **`relatedTarget` is not retargeted.** An element of a UA shadow tree
  reports `null` rather than its host.
- **`LynxView::edit` before boot is refused** (`NotReady`), as the page
  updates are.
- **A typed key's text was its W3C `key` value.** E3 replaced that with the
  text the host reports with the key (below).

## E3: what was built

The key-text contract in `terminus` and `bobcat-core`, the macOS window's input
method in `bobcat-cli` (`crates/bobcat-cli/src/cli/ime.rs`, `macos.rs`), and
editing commands in the CLI prompt (`command.rs`, `headless.rs`).

Public surface:

- `terminus::link::input::InputKind::Key::text: Option<Arc<str>>` and
  `InputEvent::with_text`; `InputEvent::key` builds a key that typed nothing.
- `terminus::link::event::EventDetail::Key::text`, read by the engine alone: the realm's
  `KeyboardEvent` is unchanged (`DETAIL_KEY` carries no text, W3C has no such
  member).
- `key_command(key, text, modifiers)`: the typed text is inserted when it is
  some, non-empty, free of control characters, and ctrl and meta are not
  held. The named-key check on `key` is gone; `key` still selects Enter,
  Backspace, Delete, the arrows, Home/End and ctrl/meta-A.

### What winit 0.30.13 sends on macOS

Read from `src/platform_impl/macos/view.rs` in the winit crate:

- **With the input method allowed, a plain printable key is one
  `KeyboardInput` and no `Ime` event.** `keyDown:` calls
  `interpretKeyEvents:` (lines 466-474), which calls `insertText:`; that
  queues `Preedit("")` + `Commit` only while there is marked text (lines
  411-415), so a key with no composition queues nothing there, and
  `keyDown:` then queues the `KeyboardInput` (lines 479-497). Its
  `KeyEvent.text` is the key's text (`event.rs` `create_key_event`, line 154:
  the logical key's text on a press).
- **A key the input method consumed queues no `KeyboardInput`**: a preedit or
  a commit during that `keyDown:` suppresses it (lines 479-490), unless
  `doCommandBySelector:` asked for the key (lines 420-438). `keyUp:` is also
  suppressed while a preedit is open (lines 503-517).
- **With the input method not allowed** `interpretKeyEvents:` is not called,
  no `Preedit`/`Commit` can be queued, and the `KeyboardInput` carries the
  text; the only `Ime` event is `Disabled`, when `set_ime_allowed(false)`
  turns off an input method that had been composing (lines 880-896).
- `KeyEvent.text` is `"\r"`, `"\t"`, `"\u{8}"` and `"\u{1b}"` for Enter,
  Tab, Backspace and Escape (`keyboard.rs` `NamedKey::to_text`), so the
  engine skips control characters.
- `set_ime_purpose` does nothing on macOS (`window_delegate.rs` line 1570);
  `set_ime_cursor_area` converts to logical points and is answered from
  `firstRectForCharacterRange:` whatever range is asked (view.rs lines
  376-390).

So the macOS host passes `KeyEvent.text` as the key's `text` in every case
(the brief's `None` while the input method is allowed would have typed
nothing: no `Commit` follows a plain key), and a key's text cannot be
inserted twice: whenever the input method produced text in a `keyDown:`,
winit sends no `KeyboardInput` for it.

### The empty preedit before a commit

winit sends `Preedit("", None)` immediately before each `Commit` (both from
one `insertText:`, lines 412-413), and also alone when a composition is
emptied (`setMarkedText:` with an empty string, `unmarkText`). E1's empty
`SetComposition` cancels the composition and removes its text, so forwarding
the first kind would fire `compositionend` and delete the composition before
the commit, and the commit would then insert at a plain caret. `ImeBridge`
holds an empty preedit back: a `Commit` that follows drops it, and anything
else — a non-empty preedit, `Disabled`, any non-`Ime` window event, or the
end of the event-loop turn (`about_to_wait`) — sends the cancellation first.
Both events of a commit come from one `keyDown:`, so the turn cannot end
between them. An empty preedit while nothing is composed is never sent: with
no composition the engine's empty `SetComposition` would delete a selected
range. The resulting events for a dead key (Option-e, e) are
`compositionstart`, `beforeinput`/`compositionupdate`/`input` of `´`, then
`beforeinput`/`compositionupdate`/`input` of `é` and one `compositionend`.

### The macOS host

- `EngineEvent::TextInputStateChanged` (the newest of a turn) calls
  `set_ime_allowed(state.host.is_some())`, and while a host is focused
  `set_ime_cursor_area` with the first composition character's box, or the
  caret when nothing is composed. The rectangles are passed as
  `LogicalPosition`/`LogicalSize`: the view's CSS px are the window's logical
  points (its viewport is the physical size divided by the scale factor), and
  winit converts whatever it is given to logical points itself.
- `WindowEvent::Ime`: a non-empty `Preedit(text, cursor)` is
  `SetComposition { text, selection }`, winit's byte cursor converted to
  UTF-16 units (a hidden cursor is a caret at the end); `Commit(text)` is
  `CommitText { text, relative_cursor: 0 }`; `Disabled` during a composition
  is `FinishComposition { keep_selection: false }`; `Enabled` sends nothing.
  A focus that moves to another host or to none forgets the composition.
- Modifiers: Option is `alt`, Command `meta`, Control `ctrl`, which is what
  `key_command` expects of macOS (Option-arrow by word, Command-arrow to the
  line edge or the value edge, Option-Backspace by word).
- The prompt has the headless commands below too.

### The CLI's editing commands

`tap X Y` (a finger down and up at viewport CSS px), `key KEY [TEXT]`
(`keydown` with `TEXT` as its text, then `keyup`), `compose TEXT [START END]`
(`SetComposition`, UTF-16 selection, default a caret at the end),
`commit TEXT` (`CommitText`), and `show text-input`, which prints the last
published state as one `text-input: value=… selection=… composition=…
caret=…` line (`text-input: none` when nothing editable is focused); a word
may be double-quoted to hold spaces or be empty. All five wait for the
first script commit, as `frame` does. `crates/bobcat-cli/tests/fixtures/
editable.lynx.xml` is a page with one host that logs every editing event to
the console; `headless_cli.rs`
`the_editing_commands_type_compose_and_commit_into_a_host` drives it (tap,
type `ab`, compose `x`, commit `y`) and checks the states (`abx` with
composition `2..3`, then `aby`) and the event order.

### Limitations

- **The browser embedder types nothing by keys until E4.** `bobcat-wasm`
  builds its keys with `InputEvent::key`, whose `text` is `None`; E4's
  `<textarea>` proxy sends the text as input-method commands.
- **Candidate-window placement uses committed geometry**, so it lags a
  relayout or a scroll by one published state, and winit answers
  `firstRectForCharacterRange:` with the one rectangle for every range
  asked, so a candidate window for a later character of a long composition
  sits at its first.
- **An engine-side end of a composition is not told to the input method.**
  When the engine ends a composition the host did not (a click elsewhere in
  the same host, a script's write), the input method keeps its marked text;
  winit 0.30 has no call to discard it short of `set_ime_allowed(false)`,
  which only a focus change makes here. Chromium calls `unmarkText`
  in that case.
- **`unmarkText` cancels.** winit reports `unmarkText` and an emptied
  composition alike, as an empty preedit, so both remove the composed text;
  Chromium finishes (keeps) the composition on `unmarkText`.
- **No `keydown` for a key the input method consumed.** winit sends none,
  where a browser sends `keydown` with `key = "Process"`.
- **winit drops a command key that commits.** A key that both commits a
  composition and then asks for a command (Korean input committing with an
  arrow or Enter) loses the command: `doCommandBySelector:` returns early
  after a commit (lines 426-428). That is winit's choice, not this host's.
- **Ctrl-A selects all on macOS**, as `key_command` does on every platform,
  where Cocoa's text system moves to the line start; Command-Backspace does
  nothing rather than deleting to the line start. No per-platform bindings,
  as E2 recorded.
- **`set_ime_purpose` is not called**: winit's macOS backend ignores it, so
  a password host still gets the input method.

## E4: what was built

The browser host: `crates/bobcat-wasm/js/text-input.ts` (the proxy and its
pure mapping), its wiring in `js/facade.ts` and `js/render-worker.ts`, the
messages in `js/protocol.d.ts`, `BobcatRenderer::edit` and the state
forwarding in `src/browser.rs`, the flat-call reader in `src/text_input.rs`,
and one core addition, the text-source flag.

Public surface:

- `bobcat_core::editing::TextInputSource::{Keys, Commands}` (default
  `Keys`), `LynxView::set_text_input_source(source) -> Result<(),
  EngineError>`, carried as a counted `ToMain::TextInputSource`. Unlike
  `edit` it is taken before boot: it is a setting of the view's main thread,
  queued like every command, so a key routed after the call is decided by
  it. `NotReady` only once the view has ended.
- `bobcat_core::editing::Rect` (re-export of `terminus::link::Rect`, the type of
  `TextInputState`'s geometry).
- Facade → Render Worker `bobcat-edit { command: EditCommand }`; Render
  Worker → facade `bobcat-text-input` (`TextInputFields`: `host`,
  `inputType`, `inputMode`, `enterKeyHint`, `value`, `selectionStart`/`End`,
  `composition` `{start, end}` or `null`, `caret`, `editableBounds`,
  `compositionBounds`, CSS px and UTF-16 units). `BobcatRenderer.create`
  takes a `postTextInputState` function after `postExplorerMessage`, and
  `BobcatRenderer.edit(kind, text, first, second)` is the flat seam the
  Render Worker turns an `EditCommand` into.

### The text-source flag

`key_command` took the typed text from the key (E3), and Backspace, Delete
and Enter were the `keydown`'s default actions whatever the text. A browser
reports the same Backspace twice: as the `keydown` and as the textarea's
`beforeinput` `deleteContentBackward`. So the deletion has to come from one
path, and the `beforeinput` path is the one that also carries the
deletions no key reports, such as a cut. With
`TextInputSource::Commands`, `key_command` answers only movement (the
arrows, Home, End, with their modifiers) and ctrl/meta-A; text, Enter,
Backspace and Delete are `None`, and the proxy's commands do them. The
browser host sets it on every view it builds, right after
`create_lynx_view`, before the painter is attached. `Keys` stays the default,
so the macOS host and the headless driver are unchanged.

### The proxy

- **Lifetime and placement.** One `<textarea>`, made the first time a state
  says a host is focused and appended to the canvas's document body;
  `position: fixed`, `opacity: 0`, `pointer-events: none`, `white-space: pre`,
  `autocapitalize`/`autocomplete`/`autocorrect` off, `spellcheck=false`,
  `tabindex=-1`. It sits over the caret, mapped from viewport CSS px through
  the canvas's client box, 1 px wide and a caret tall, and follows a scroll
  (a capturing `scroll` listener on the document) and `BobcatCanvas.resize`.
  `inputmode` is the host's, or the one its input type implies (`email`,
  `search`, `tel`, `url`; `number` → `decimal`); `enterkeyhint` is the
  host's.
- **Mirroring.** Each state writes the value and the selection when they
  differ — except while a composition is open, when writing either would end
  it in the browser. A state with `host: false` blurs and hides the
  textarea and, when the textarea had focus and the canvas is focusable (a
  `tabindex`), focuses the canvas.
- **`beforeinput` outside a composition** is always prevented, so the
  textarea never holds text the engine does not, and maps to one command:
  `insertText` and `insertFromPaste` (its `data`, or its `dataTransfer`'s
  plain text) → `insert`; `insertLineBreak`, `insertParagraph` →
  `insertLineBreak`; `deleteContentBackward`/`Forward`,
  `deleteWordBackward`/`Forward` → the deletions; `deleteByCut` →
  `deleteBackward` when the textarea selects anything. Everything else
  (`historyUndo`, `insertReplacementText`, drops, line deletions,
  transposition) is prevented and dropped.
- **Compositions.** `compositionstart` records where the composition begins
  (the textarea's selection start). A `compositionupdate` fires before the
  browser changes the textarea, so its text is held and sent as
  `setComposition` at the `input` that follows, with the textarea's
  selection there relative to the composition's start (clamped into it); an
  update equal to the last one sent is not sent again. `compositionend`
  whose text is the composition last sent — Chromium's commit is a final
  update, its `input`, then the end — is `finishComposition`, so the realm
  sees `compositionend` alone, as on a native page; any other text (a
  commit that differs from the last update, an update whose `input` never
  came) is `commitText { text: data, relativeCursor: 0 }`, and empty text
  cancels. A `beforeinput` during a composition is left alone: Input Events
  Level 2 makes it non-cancelable.
- **Keys.** The textarea's `keydown`/`keyup` go out as `bobcat-key`, with no
  text; a key the input method is composing with (`isComposing`, or
  `keyCode` 229) goes as `key: 'Process'`, as Chromium already reports it,
  so a Safari or Firefox arrow inside a composition does not also move the
  engine's caret. The textarea's own handling of a key the engine moves for
  (arrows, Home, End, ctrl/meta-A) is prevented, so its selection does not
  drift; no page listener can cancel that key in the engine, whose default
  action always runs (the E2 ruling).
- **Focus.** A state that newly says a host is focused focuses the textarea
  at once. The facade's canvas `pointerup` asks the proxy too: it focuses
  the textarea when a host is focused and the textarea is not (the user
  tabbed away or clicked another control, and pressed the canvas again), so
  typing reaches the host the engine still has focused. A later state does
  not take focus back. While the textarea has focus, the canvas's
  `mousedown` is prevented, so a press does not move focus off it (which
  would end an open composition) and the engine alone decides whether the
  press blurs its host.
- **Focus leaving the proxy** (Tab, another control) leaves the engine's
  focus as it is, as a browser keeps a document's focused element when the
  window loses focus; a composition the browser left open is sent as
  `finishComposition { keepSelection: false }`. Browsers usually end it
  themselves first, with a `compositionend`, which is committed instead.
- **The engine's blur** forgets the open composition before blurring the
  textarea, so a `compositionend` the browser fires on that blur is not
  committed into whatever the engine focuses next.
- **Render Worker.** `bobcat-edit` goes through the same ordered queue as
  `bobcat-key` and pointer input, so a `keydown` posted before it reaches the
  engine first. `BobcatRenderer::edit` reads the flat call back into a
  `Command` (`src/text_input.rs`) and drops it while the view refuses edits
  (`NotReady`: before boot, after the end); a call the protocol does not
  describe is an error, which the Worker reports as fatal like any other
  facade bug. `pump` forwards only the newest state of a turn.

### Limitations

- **The textarea's events, not a text model.** E4 maps `beforeinput` and
  the composition events as above, which describe an edit against the
  textarea rather than against the engine's value. The recorded follow-up is
  the `EditContext` API (`window.EditContext`, Chrome 121+), made for canvas
  editors: it reports text updates as ranges against a text model the page
  owns and takes the selection and character bounds from it — exactly
  `TextInputState` — with the textarea kept for the other browsers. No
  feature detection is shipped.
- **A page cannot stop an edit.** No engine event is cancelable from script
  (the E2 ruling), so neither a `keydown` nor a `beforeinput` listener stops
  the proxy's insertion, deletion or line break; a native browser's page
  could cancel either.
- **`deleteByCut` reaches the realm as `deleteContentBackward`**, and copy
  and cut work only because the textarea's selection mirrors the engine's.
  Undo, redo and drag-and-drop do nothing.
- **Candidate-window placement is approximate**: the textarea's font is not
  the host's, so a long composition's candidate window drifts from the
  engine's composed text; and it is committed geometry (E3).
- **An engine-side end of a composition is not told to the browser**, as on
  macOS (E3): a click elsewhere in the same host leaves the browser's
  composition open, and its later `compositionend` is committed when its
  text differs from the last update sent.
- **A password host is a plain textarea**: `inputType` crosses but a
  `<textarea>` has no password mode, so the input method may learn and
  suggest.
- **The proxy has no accessible name** and is not announced as the host;
  accessibility of editing hosts is not built.

## E5: what was built

`x-input` and `x-textarea` as Lynx elements over the kernel:
`crates/bobcat-core/src/main/tree/text_field.rs` (the component, its UA and
shadow rules, its tests), the event and focus plumbing in
`main/runtime/editing.rs` and `main/runtime/lib.rs`, the `getValue` decoder in
`packages/bobcat-element/src/element-papi.ts`, end-to-end tests in
`main/editing_tests.rs`, and three small `terminus` additions.

Public surface:

- `terminus::link::Document::set_host_value(host, value, selection)`: a script's write to
  a field's value — written as one text node, no event owed, and for the
  focused host the composition ended and the selection placed (UTF-16,
  rounded down inside a pair, clamped).
- `terminus::link::Document::has_focus_events()`.
- `terminus::link::Document::host_selection(host)`: a host's selection in UTF-16
  units, the session's while focused and otherwise the one it retained
  (2026-10-19). A host keeps its selection while it is not focused, as a
  browser's text control does: losing focus retains it, `set_host_value` on
  a host that is not focused replaces it, and `focus` restores it, clamped
  to the value; a host never focused nor written gets a caret at 0.
- `TextInputState::input_type` is read from the host's `type` attribute with
  `<input type>`'s keywords (`password`, `search`, `email`, `number`, `tel`,
  `url`; anything else `Text`).
- `bobcat-core`: three `ComponentDetail` shapes for the field events —
  `Value`, `Input` and `Selection` — queued as `ComponentEvent::Detailed`
  like `<x-markdown>`'s; a new dependency, `regex-lite`, for `input-filter`.

### Choices made where the brief left one

- **Tags: the four Lynx element names, and the Lynx tags `input` and
  `textarea` mapped onto two of them** (user ruling 2026-11-26, reversing
  the ruling of 2026-10-19). `x-input`, `x-input-ng`, `x-textarea` and
  `x-textarea-ng` are web-core's element names (`XInput.ts`,
  `XTextarea.ts`) and the `-ng` aliases its tag map sends to them
  (`constants.ts:105,107`); a compiled bundle writes these verbatim, and
  each is its own document tag here. The Lynx tags `input` and `textarea`
  are mapped to the document tags `x-input` and `x-textarea`, as web-core's
  tag map does (`constants.ts:104,106`), by `bobcat-core`'s
  `tree/tag_map.rs`, at creation, at the tag read (`__GetTag` answers
  `input` or `textarea`) and in a `StyleInfo` type selector. Native Lynx
  registers its fields under the same names (`LynxUIInputAutoRegistry.m`,
  `LynxUITextAreaAutoRegistry.m`, with `x-input-ng`/`x-textarea-ng` mapped
  onto them in `LynxUIOwner.m`). The document tags `input` and `textarea`
  define no field, and HTML's own form controls are not built
  (`docs/tracking/components.md`, `docs/tracking/deviations.md`). The
  `raw-text` rules list the document tags `x-input` and `x-textarea`.
- **The host is the field's box**, not web-core's `display: contents` host
  with an inner `<input>` that inherits a dozen box properties through
  `::part`. The editor fills the host's content box (a row flex box with
  the line centred for `x-input`, a column for `x-textarea`); 14px is
  web-core's default size. A press in the host outside the editor — padding,
  above or below the line — focuses the editor
  (`tree::focus_delegate`, called by the press when the target is in no
  editing host: HTML's `delegatesFocus` for this component), and places the
  caret from that point, clamped into the paragraph.
- **Two editors** (user rulings 2026-10-19). The single line is the
  browser's: `x-input`'s editor is a `div` the engine shadow sheet
  (`Document::add_engine_shadow_stylesheet`) makes `display: block`, so its
  own standard inline formatting context lays the line out, as a browser
  lays out an `<input>`'s inner editor; no Lynx text semantics reach it
  (it is no Lynx text element, and no `text` rule matches it). The lines of
  a textarea are Lynx text: `x-textarea`'s editor is a Lynx `<text>`,
  created with the tag `tree::text` defines as a Lynx text element
  (`CustomElement::is_lynx_text`), so its Lynx paragraph lays them out —
  verbatim white space, Lynx's `text-*` properties, the empty last line
  after a trailing line break — and Lynx text behaviours such as `maxlines`
  (below) are counted on it; Lynx text attributes can be carried there
  later. The shadow sheet gives it `color: inherit` over `text`'s UA
  `color: initial`, as web-core's inner `<textarea>` inherits the field's
  colour (`x-textarea.css`). The placeholder's text is a `display: block`
  `div` for both kinds: it is never edited. (Before the 2026-10-19 rework
  the editing-host UA rule forced `display: -lynx-text` on every host.)
- **Single line.** The single-line editor is `white-space: pre` and the
  textarea's `pre-wrap` (which its Lynx paragraph reads as "wrap", keeping
  white space verbatim anyway), from the shadow sheet, which outranks the
  UA rule's `pre-wrap` default. The value never holds a line break: after each
  edit the component removes `\n` and `\r` (an `<input>`'s value
  sanitization), so a paste is one line and Enter's `insertLineBreak`
  leaves the value as it was and fires `confirm`.
- **The placeholder is CSS.** `#placeholder`, after the editor, is shown by
  `.editor:empty ~ #placeholder`, absolutely positioned over the content box
  (`padding: inherit` from the host), `pointer-events: none`; its colour,
  size, weight and family are custom properties the host declares from typed
  `attr()` (grey and `normal` by default; an absent size or family is
  invalid at computed-value time, so the placeholder inherits the host's).
  The component writes only the text. The block holding it is the field's
  `::placeholder` (2026-10-19): it carries `pseudo="-webkit-input-placeholder"`
  (`terminus::link::PLACEHOLDER_PSEUDO_ID`, Blink's name for the element behind
  `::placeholder` in its UA shadow trees), which `terminus` reports to Stylo as
  the element implementing the host's `::placeholder`, so an author's
  `.hint::placeholder { color: red }` reaches it, over the attribute
  defaults the box carries (an outer context's normal declaration wins, CSS
  Scoping §3.3) — web-core's `.target::placeholder` card renders the same.
  css-pseudo-4 §4.2 restricts an author's `::placeholder` declarations to
  the `::first-line` properties, `opacity`, `text-align`, `text-overflow`
  and the white-space properties, which Stylo enforces on every author
  declaration for the block, the shadow sheet's included; the block's layout
  (`display: block; flex: 1 1 auto; min-width: 0; overflow: clip`, its
  `white-space`) is therefore in the UA sheet as `x-input::placeholder`
  rules, which the restriction exempts. Native Lynx's `::placeholder` carries
  only `color`, `font-size`, `font-family`, `font-weight` and `font-style`
  (`pseudo_element.cc`'s `PlaceHolderPseudoElementStyleNames`); Chrome,
  under web-core, restricts nothing.
- **Events are derived from the editor's standard events, heard in Rust.**
  An editing host inside a UA shadow tree dispatches its edit and focus
  events non-composed (`is_shadow_content` in `runtime/editing.rs`): the
  realm's path loses every shadow step, so no realm listener hears them —
  web-core stops its inner `<input>`'s `input` at its `#form` for the same
  reason — and the Rust walk delivers them to the field at its shadow root.
  The component runs on `input` (bubble pass), `compositionend`, `focus`,
  `blur` and the engine-only `selectionchange` (capture pass), which the
  runtime fires at the host after every command it applied. Each Lynx event
  is queued at the field element through `ComponentEvents::queue_detailed`,
  the path `<x-markdown>`'s events take, with its detail read at that moment
  as one `ComponentDetail` shape: `Value` (`{value}`: `focus`, `blur`,
  `confirm`), `Input` (`{value, textLength, cursor, isComposing,
  selectionStart, selectionEnd}`, UTF-16 units, `textLength` computed when
  the runtime expands the detail into extras) or `Selection`
  (`{selectionStart, selectionEnd}`). It is dispatched under the Lynx name
  (`input`, not web-core's `lynxinput`), not bubbling, as web-core's
  `commonComponentEventSetting` fires it; the path's composed flag changes
  nothing, since the target is the field element and not a node of its
  shadow tree.
  `input` fires once per edit that changed the value since the last one
  reported (the focused editor's last reported value and selection are one
  slot, not a per-element table), so an edit `maxlength` or a filter undid
  fires nothing.
- **`maxlength` and the filters run after the edit**, the component's only
  option since its handler runs after the commit: line breaks, then
  `maxlength` — the excess over the limit taken back from the end of what
  the edit inserted (its `data`, a composition's at `compositionend`), never
  half a surrogate pair, so a value already over the limit is not cut by a
  deletion — then the `number` filter (digits and the last `.`), then
  `input-filter`, each moving the caret by what it removed before it, and
  the result written with `set_host_value`. None runs during a composition.
- **`maxlines` follows native** (web-core reads no such attribute). On an
  `x-textarea`, a positive whole number of lines (`parseFloat`, truncated;
  absent, unreadable or below 1 is no limit, as Android's `maxLinesFilter`
  reads `maxLines <= 0`). It runs last in the same after-the-edit pass:
  the corrected value is written, `Document::layout` runs, and when the
  editor's paragraph has more lines than the limit
  (`Document::paragraph_line_count`, new in `terminus`) the longest prefix of
  what the edit inserted that lays out in the limit is kept, found by
  bisection over the inserted characters with one layout pass per probe
  (Android's `maxLinesFilter` bisects the same way; iOS trims from the end
  of the value), and the caret goes after it. Characters, so never half a
  surrogate pair. Wrapped lines count, and so does the empty line the Lynx
  paragraph shows after a trailing line break, so Enter at the end of the
  last allowed line is taken back. Only the insertion is taken back: a
  deletion never cuts a value already over the limit, a script's write is
  never cut, and an edit whose whole insertion goes leaves the value as the
  rest of the edit left it (a replaced selection stays deleted). An editor
  with no committed paragraph (not rendered) is not checked. This is not
  `text-maxline`: the value stays visible and editable. iOS also caps the
  text container at `maxlines` lines, which hides overflow from a script
  write; that is not built.
- **`min-height` and `max-height` on `x-textarea` are UA CSS**
  (2026-10-19). web-core binds each attribute to its inner `<textarea>`'s
  inline style (`XTextareaAttributes.ts`, `bindToStyle`); the host is the
  field's box here, so the UA sheet clamps the host's own box with
  `x-textarea[min-height] { min-height: attr(min-height type(<length>),
  0px) }` and `max-height` with `none` (typed `attr()` directly in the
  property). An absent attribute matches no rule, and one that is no
  `<length>` takes the fallback, the value the field has without it (the
  common UA block's `min-height: 0`; without the fallback the declaration
  would be invalid at computed-value time and `min-height` would become
  `auto`); `rpx` parses. An author's own `min-height`/`max-height` on the host
  outranks the attribute (author beats UA), whereas in web-core only the
  attribute reaches the inner box; that difference is accepted.
- **`input-filter` on `regex-lite`.** web-core hands the pattern to
  `new RegExp`; ECMAScript's `\uXXXX` is translated to `\x{XXXX}`, and a
  pattern the small engine cannot compile (lookaround, backreferences)
  filters nothing. `setInputFilter` writes the same pattern (the editor's
  `pattern` attribute, where web-core writes it too), so the last write
  wins.
- **Methods.** `focus()` restores the selection the field kept since it
  lost focus or a script last wrote its value (a never-focused field gets
  the caret at the end) and queues the Lynx `focus` inside the call, so a
  `setSelectionRange` in the same job reports after it; the standard focus events it leaves in `terminus` are
  dispatched from the entry that delivers component events
  (`has_component_events` asks `has_focus_events`). `setSelectionRange`
  and `select` act only on a focused field.

### Limitations

- A `password` field shows one disc per character (the shadow sheet's
  `-webkit-text-security: disc`), where Blink shows one per UTF-16 code
  unit: an emoji is one disc here, two in a browser. The paragraph
  normalizer masks the text and its source map keeps every offset in the
  value's units, so editing reads the value as typed.
- The single-line field does not scroll to follow the caret; text past its
  width is clipped.
- No intrinsic width: an unsized field in a row is as wide as its text.
- `readonly` fields cannot be focused (editing is off, as for `disabled`).
  Either way an empty field stays one line tall.
- Not built: `line-spacing`, `auto-height`, `linechange`, `autocomplete`, `spell-check`,
  `getTextBoundingRect` on a field, `placeholder-font-style` and the
  `-x-placeholder-*` aliases.
- `linechange` is deferred: web-core names it only in a doc comment
  (`XTextarea/index.ts`) and never fires it, so it has no web-core detail
  shape; native fires `line` with `{line}` (the laid-out line count, `-1`
  when `maxlines` refused input; `LynxUITextArea.m`, `LynxUITextArea.kt`,
  `ui_textarea.cc`), and the typings declare neither. Which name and
  detail to follow is a native-vs-web-core question for the user. The
  count itself is cheap (`paragraph_line_count` after the pass `maxlines`
  already runs).
- HTML's own `<input>` and `<textarea>` form controls are not implemented;
  the Lynx tags `input` and `textarea` are the fields (see "Tags").
- The standard `beforeinput` and composition events of a field are not
  visible to script at the field's host (web-core lets `beforeinput` and the
  composition events through; no Lynx event names them).

## Selection change events (2026-10-20)

The Selection API's `selectionchange` at the document, and Lynx's `<text>`
`selectionchange` (`bindselectionchange`) over it.

### The document's selection and its flag (`terminus`)

- The document has one selection, the Selection API's, and it is the focused
  editing host's session selection: `Document::selection()` answers
  `DocumentSelection { host, anchor, focus }`, the two boundary points apart
  as UTF-16 offsets into the host's value (`focus < anchor` is backward), and
  `None` while nothing is focused. This is a simplification: a browser keeps
  the document's ranges after a script's `blur()`, here a session ending ends
  the document's selection. A host's retained selection (`host_selection`) is
  a text control's own and is not the document's.
- `EditingState::selectionchange_pending` is the "has scheduled
  selectionchange event" flag. It is set when `focus` creates a session (not
  when the host was already focused); when a session ends (`unfocus`,
  `drop_focus` — a blur, focus moving on, the fixup rule); when
  `commit_editing` applies an edit that changes the value or leaves a
  selection other than the one held; and when `set_host_value` on the
  focused host changes the value or leaves offsets other than its pending
  ones. A `SetSelection` to the range already held sets nothing, whether the
  session holds it as value offsets or, after a layout pass, in the
  paragraph (read back through the paragraph's source map for the
  comparison). A value write to a focused host whose selection is held in the
  paragraph counts as a change. A layout pass that places pending offsets
  changes none of them and sets nothing.
- `has_pending_selectionchange()` reads the flag; `take_selectionchange()`
  clears it and answers whether it was set.

### The W3C event (`bobcat-core`)

- `has_component_events` answers `true` while the flag is set, so the page's
  epilogue posts the component-events entry: this engine's "queue a task".
  Any number of changes before the entry runs owe one event.
- `dispatch_component_events`, after the focus events and before the queued
  component events, takes the flag and fires `selectionchange` at the
  document node: not bubbling, not cancelable (no event is), not composed,
  `EventDetail::None`. The document node has no element, so no component
  runs at it. A listener that moves the selection again sets the flag again,
  and the entry's epilogue posts another entry.
- The engine-only `selectionchange` that `apply_edit` fires at the host after
  every applied command is unchanged and separate: it runs components alone
  (the text field reads its Lynx `selection` from it), and no realm hears it.

### The realm surface (`bobcat-element`)

- `createDocument` answers the document node's id, and `class Document` is
  that node's handle: indexed in `handlesByNodeId` as the page handle is, and
  never registered for collection (the boot module's export holds it for the
  realm's life). It has `addEventListener` and `removeEventListener`, and
  `__AddEventListener(document, …)` works on it as on any handle.
- There is no `document` global: a script reaches the boot module's
  `document` export, as web-core's main-thread Worker has no `document`
  either. `targetInfo` and `datasetOf` answer the document node without the
  host's attribute members, which accept elements alone; the element walks
  that read a parent's handle (`SelectorQuery`'s `path` and `index`,
  `adoptUnder`, query roots) stop at the page as before.

### Lynx's `<text>` `selectionchange`

- Fired at `text` and `inline-text` (web-core's `XText` and `InlineText`
  both carry `XTextSelectionEvents.ts`; `inline-truncation` does not), only
  while something listens for `selectionchange` on the element, with
  web-core's detail `{start, end, direction}`: the smaller and larger
  boundary offset into the element's whole text content (every text node of
  its subtree, tree order, UTF-16 units), `"forward"` when anchor ≤ focus.
  A collapsed selection, one outside the element, or none is the empty
  record `{-1, -1, "forward"}`. Deduped as web-core does: a record equal to
  the last one sent is not sent again, and the empty record only after a
  non-empty one. Not bubbling, composed (`ComponentEvents::queue_detailed`).
- `tree::text::report_selection_changes` runs right after the W3C event, in
  the same entry, over the host's `text`/`inline-text` ancestors and every
  element of `DocumentSlot::text_selection_reports`, the per-document table
  of the last non-empty record per element (an entry leaves with the empty
  record or when nothing listens any more).
- One difference from web-core: the host's value is its direct text
  children, so an `inline-text` *inside* the host never holds a boundary and
  reports the empty record, where a browser's selection can enter it and
  web-core fires offsets at it. A `text` around a host that is a nested
  `inline-text` counts the text before the host, as web-core does.

### Not built

- Selection handles and `::selection` painting. Selection of read-only text
  is built: see the next section.

## Read-only text selection (2026-10-20)

A `<text text-selection="true">` is selected by a pointer, holds the
document's selection without being focused or editable, and so fires the
same two `selectionchange` events; `getSelectedText()` and
`setTextSelection(...)` read and set that selection.

### The document's selection, generalized (`terminus`)

- The document's one selection (`EditingState::session`) lives in a **selection host**: the focused
  editing host, as before, or a **selectable element** selected without focus. `Session::focused`
  says which. `Document::focused()` answers only a focused session's host; `Document::selection_host()`
  answers either.
- An element is selectable when the used value of its `user-select` is not `none` and it
  establishes a committed paragraph. The stylo fork enables css-ui-4's `user-select` for the Lynx
  grammar (`auto | text | none | contain | all`, no prefixed alias), and
  `Document::is_user_selectable(node)` resolves the used value off the computed styles of the last
  flush as css-ui-4 "Content Selection" says: the nearest flat-tree ancestor-or-self whose computed
  value is not `auto` decides (`none` under `none`), the root's `auto` is `text`, a text node takes
  its parent's, and an element no flush has styled counts as `auto`. `contain` and `all` select as
  `text` does: a selection never leaves its paragraph anyway, and `all`'s atomic selection is not
  built. `Document::selectable_root_of(node)` answers `None` when `node` cannot be selected, and
  otherwise the nearest inclusive ancestor, through `parent_id`, that is rendered and has a
  paragraph, when that root can be selected too: the paragraph root's used value is what the
  session needs, so a nested scope opting in under a `none` root selects nothing, and one opting
  out under a `text` root keeps its own text from starting a selection.
- `Document::begin_selection(root)` starts a session in a selectable `root` — collapsed at offset 0,
  as value offsets the next layout pass places — after blurring a focused editing host (with its
  focus events: a browser's mousedown on non-focusable content blurs the focused element). A session
  already in `root` is kept. `Document::clear_selection()` ends a session that is not a focused
  host's. Both set the `selectionchange` flag when they change the selection.
- **The selection text** of a session (`Document::session_text`) is what its offsets index: a focused
  host's value (its direct text children) as before, or, for a selectable root, the **source text of
  its paragraph**: every run of the flattened content in order — DOM text and generated `content`
  such as a `raw-text` carrier's — with one U+FFFC per atomic inline box (an inline `image` or
  `view`), so its UTF-16 units are exactly the paragraph's source units, the units
  `getTextBoundingRect` and `text_range_boxes` already use. It is rebuilt on demand by the same
  flatten walk layout uses (`layout::text_block::source_text`), never stored, so a read-only text
  costs nothing while unselected. For a selectable root `EditableParagraph::shows_value` is true by
  construction, so every pointer and movement command works over nested `inline-text` runs and
  atoms; the value-changing and composition commands are refused (`Context::writable` is false
  for anything but a plain-text editing host).
- `DocumentSelection { host, anchor, focus }` is unchanged in shape: for a selectable root its
  offsets are source units.
- `Document::selected_text(root)` answers the selected text when the selection lies in `root`
  (atoms as U+FFFC), `None` otherwise. `Document::text_content_offset(paragraph, unit)` turns a
  source unit into an offset of the paragraph's text content, atoms counting none
  (`seldon::text::paragraph::OffsetMap::boxes_before`), for web-core's `range.toString()` offsets.
- Lifetime: a selectable root's session ends, with the flag set and no event, when the root leaves
  the document, stops being rendered or loses its paragraph (the focus fixup rule's shape,
  `fix_up_selection`, run where `fix_up_focus` ran) and, after the layout pass that shows it, when
  its used `user-select` became `none`; and when the root is freed. A layout pass refreshes the
  held parley selection in the new layout. Focusing an editing host replaces the root's session.
- Painting: the highlight paints for either kind of session (`EditingPaint::of`); the caret and the
  composition underline only for a focused one. The highlight colour stays the UA constant.

### Pointer gesture (`bobcat-core`, a browser's over `user-select`)

- A press whose target is in no editing host and delegates no focus asks
  `selectable_root_of(target)`: a root found gets `begin_selection` and then the press's command —
  the caret at the point, the word on the second quick press, the line on the third
  (`MainThreadRuntime::press`, the same count as an editing host's) — and a held mouse drag extends
  the selection (`pointermove` on the drag route). No root found clears the selection, as a press on
  the page's non-selectable area collapses a browser's selection.
- The slot routes `pointerdown` and `click` on the editing account from the page's first epilogue
  on (`RouteAccount::Pointer`, which replaces the route that was gated on the editing-host count):
  `user-select` resolves to `text` at the page, so no document state says nothing can be selected,
  and a press outside everything is what blurs and clears. The press reaches this thread with no
  realm listener, one default-action entry per press. A finger's or pen's tap collapses the
  selection at the point.
- **Touch selection is not built**: not a touch browser's long press that selects the word with
  handles, and not native's, where a long press begins a one-character selection at the point that
  the finger then drags out, a tap clears it, and handles adjust it (`AndroidText.java:113-140,
  977-1060`, `LynxTextView.m:657-736`). The supported platforms have no touch screen, and routing
  `longpress` on the selection account would make the painter synthesize it for every long hold on
  the page and suppress that hold's `tap` (the gesture router's gate is name-level). The mouse
  gesture follows web-core (`x-text.css:147-181` maps the attribute to `user-select`, and the
  browser's gesture is the rest).

### `text-selection`, the events and the methods (`tree::text`)

- `text-selection` is two UA rules in `tree::text`, web-core's `x-text.css:147-181` shape:
  `text, inline-text, inline-truncation { user-select: none }`, and
  `text[text-selection]:not([text-selection="false" i])` with the `text`, `inline-text` and
  `inline-truncation` inside it `user-select: auto`, the parent's used value. web-core's selector is
  `[text-selection]`, presence alone, so there `text-selection="false"` (what
  `setElementPropertyOrAttribute` writes for `false`) selects too; native parses the boolean
  (`UIText.java:256`, `LynxUIText.m:719`). The boolean reading is kept, recorded in
  `deviations.md`. An author's own `user-select` works the same way on any element: a `view`
  holding loose text is selectable by default, as in a browser, and `user-select: none` on an
  ancestor turns a `text-selection` text off, as it does in web-core. `custom-text-selection`,
  `custom-context-menu`,
  `selection-background-color`, `selection-handle-color` and `selection-handle-size` are native-only
  and not built.
- The Lynx `selectionchange` record of a selectable root: offsets into its text content, every
  text run and generated run counted, atoms counting none (web-core's `range.toString().length`;
  native counts the placeholder character, `AndroidText.java:482-490`). An `inline-text` inside the
  root reports when both boundary points lie within its own source range
  (`Document::inline_source_range`), as offsets into its content; `report_selection_changes` asks
  every listened-to `inline-text` under a selectable root as well as the root.
- `getSelectedText()` answers `{selectedText}`, the selected text of this element's own selection
  (atoms as U+FFFC, iOS's attachment character), `""` when the selection is elsewhere or collapsed
  (`UIText.java:417-427`, `LynxUIText.m:809-812`).
- `setTextSelection({startX, startY, endX, endY, showStartHandle?, showEndHandle?})`: the four
  numbers are CSS px from the element's border-box origin (native subtracts padding and border
  itself; `SelectFromPoint` takes border-box points). Any of them negative clears the selection and
  answers success with no data, as both natives do. Otherwise the selection is begun in the element
  (blurring a focused host), the anchor placed at the start point and the focus extended to the end
  point; a selection that collapses is widened to one character, backward at the text's end and
  forward elsewhere (native's `startIndex == endIndex` rule). The answer is `getTextBoundingRect`'s
  `{boundingRect, boxes}` over the selected range plus `handles`, two `{x, y, radius}`: the start
  box's bottom-left and the end box's bottom-right in viewport CSS px with native Android's
  `RESPONSE_TOUCH_RADIUS` (50). The handle flags are read and ignored: no handle is painted.
  Code 4 for a missing or non-numeric coordinate, code 8 when the element has no paragraph.
- A nested `text` establishes no paragraph, so neither method applies to it (code 8 for
  `setTextSelection`, `""` for `getSelectedText`).

### Limitations

- One paragraph: a selection never crosses into another element, where a browser's can; and the
  paragraph root's used `user-select` decides for the whole paragraph, so `all`'s atomic selection
  and a nested scope's own value are not honoured beyond "`none` starts no selection".
- A DOM change under a selected read-only text keeps the parley selection's layout positions after
  the next pass, which may not be the same text.
- No clipboard, no context menu, no handles, no `::selection` colours, no `selection-background-color`.
