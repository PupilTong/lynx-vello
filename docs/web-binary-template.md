# Lynx web binary template (`.web.bundle`)

Knowledge distilled from `/Users/akiwah/repos/lynx-stack` (`packages/web-platform/*`,
`packages/webpack/template-webpack-plugin`), verified against real bundles in
`packages/web-platform/web-core-e2e/dist/*.web.bundle`.

This is the **"web" target** template format. It is *not* the native
`.lynx.bundle` format (see [lynx-binary-template.md](lynx-binary-template.md)) —
the web platform never ships Lepus/QuickJS bytecode; its main-thread code is
plain JavaScript, and its CSS is pre-parsed into rkyv-serialized Rust structs.

`crates/bobcat-source/src/web` in this repo implements a native Rust decoder
for exactly this format.

Hand-written [Lynx XML markup templates](lynx-xml-template.md) are a **source
format**, not another `.web.bundle` encoding. The merged `encodeLynxXML()` path
lowers them to the ordinary binary container documented here. A separate raw
XML decode-worker bypass remains proposed in `lynx-stack#3390` and must not be
inferred from this wire specification.

## Two encodings, one target

`@lynx-js/template-webpack-plugin` `WebEncodePlugin` picks the encoding via the
`EXPERIMENTAL_USE_WEB_BINARY_TEMPLATE` env var:

- **JSON** (legacy/debug, env var set to `'false'`/`'0'`): the `TasmJSONInfo`
  object serialized as JSON — `{styleInfo, manifest, cardType, appType,
  pageConfig, lepusCode, customSections, elementTemplates}`.
- **Binary** (default): `encode(tasmJSONInfo)` from `@lynx-js/web-core/encode`
  (`ts/encode/webEncoder.ts`) → the format below.

## Binary container layout

All integers **little-endian u32** unless noted. Constants from
`packages/web-platform/web-core/ts/constants.ts`.

```
u32  magic0    0x41524453   bytes "SDRA"
u32  magic1    0x464F5257   bytes "WROF"
u32  version   1            (decoder rejects version > 1)
     repeated until EOF:
       u32  section_label
       u32  section_length  in bytes
       [section_length bytes of section data]
```

Section labels (`TemplateSectionLabel`):

| Label | Name | Payload encoding |
| --- | --- | --- |
| 1 | Manifest | binary string map |
| 2 | StyleInfo | rkyv-serialized `RawStyleInfo` (see below) |
| 3 | LepusCode | binary string map |
| 4 | CustomSections | UTF-16LE JSON |
| 5 | ElementTemplates | (reserved; current encoder never emits it, runtime ignores it) |
| 6 | Configurations | UTF-16LE JSON |
| 7 | CustomSectionsStyleInfo | rkyv-serialized `RawStyleInfoMap` (see below) |
| 8 | ModuleBytecode | binary module map; this repository's addition (see below) |

The current encoder writes sections in the order: Configurations, LepusCode,
CustomSections, StyleInfo, Manifest, then CustomSectionsStyleInfo. Label 7
was added by lynx-stack#4138 (merged as 75c770fe) and is written **only when
at least one custom section has `encoding: 'CSS'`**, so a bundle without one
stays byte-for-byte what older runtimes load; a runtime that predates the
label throws `Unknown section label` on a bundle that carries it. Decoders
must not rely on order (the reference decoder loops on labels), except that
`Configurations` is needed to interpret StyleInfo flags at runtime.

### Payload encodings

**Binary string map** (`ts/common/decodeUtils.ts` / `webEncoder.ts`):

```
u32 count
count × { u32 key_len, key_len bytes UTF-8 key,
          u32 val_len, val_len bytes UTF-8 value }
```

Used for `manifest` (chunk path → JS source) and `lepusCode`
(`root` + chunk names → main-thread JS source).

**UTF-16LE JSON**: `JSON.stringify` output written as one `u16` code unit per
JS char (i.e. UTF-16LE without BOM). Used for `Configurations` and
`CustomSections`.

- Configurations content: flat string map — `cardType`, `isLazy`
  (`"true"` when appType != `"card"`), plus every `pageConfig` entry stringified
  (`enableCSSSelector`, `enableRemoveCSSScope`, `defaultDisplayLinear`,
  `defaultOverflowVisible`, `enableJSDataProcessor`, `enableCSSInheritance`,
  …).
- CustomSections content: `Record<string, { type?: 'lazy', encoding?:
  'JsBytecode' | 'CSS', content: string | object }>`. Since lynx-stack#4138 a
  section with `encoding: 'CSS'` (`{encoding:"CSS", content:{ruleList}}` in the
  encoder's input) **no longer appears in this JSON**: `webEncoder.ts` takes it
  out and writes it into label 7 instead. Bundles from older encoders still
  carry it here; `bobcat-source` keeps reading that legacy form
  (`crates/bobcat-source/src/custom_style.rs`, recorded in
  [deviations](tracking/deviations.md)). Both forms are lowered for
  [MTS loading and adoption](named-styles-runtime.md).

### StyleInfo: rkyv-serialized CSS

Encoded by Rust (wasm) in `packages/web-platform/web-core/src/template/template_sections/style_info/`
with **rkyv 0.7**, default features (`size_32` ⇒ archived `usize`/lengths are u32),
via `rkyv::to_bytes::<_, 1024>` and read back with `rkyv::from_bytes_unchecked`.
rkyv is a *root-at-the-end* format: the archived root struct sits at the end of
the buffer.

Data model (field order matters — it defines the archived layout):

```rust
RawStyleInfo   { css_id_to_style_sheet: HashMap<i32, StyleSheet>,  // Fnv hasher in source; hasher irrelevant to wire format
                 style_content_str_size_hint: usize }
StyleSheet     { imports: Vec<i32>, rules: Vec<Rule> }
Rule           { rule_type: RuleType, prelude: RulePrelude,
                 declaration_block: DeclarationBlock, nested_rules: Vec<Rule> }
RuleType       { Declaration = 1, FontFace = 2, KeyFrames = 3 }        // #[repr(i32)] in source
RulePrelude    { selector_list: Vec<Selector> }   // for KeyFrames: single selector holding prelude text; FontFace: empty
Selector       { simple_selectors: Vec<OneSimpleSelector> }
OneSimpleSelector      { selector_type: OneSimpleSelectorType, value: String }
OneSimpleSelectorType  { Class=1, Id=2, Attribute=3, Type=4, Combinator=5,
                         PseudoClass=6, PseudoElement=7, Universal=8, UnknownText=9 }
DeclarationBlock       { declarations: Vec<ParsedDeclaration> }
ParsedDeclaration      { property_id: CSSProperty, value_token_list: Vec<ValueToken>,
                         is_important: bool }
CSSProperty    { id: CSSPropertyEnum, unknown_name: Option<String> }   // unknown_name set iff id == Unknown
CSSPropertyEnum  // #[repr(u32)], 216 variants: Unknown=0, Top=1 … OffsetDistance=215
                 // canonical name list = STYLE_PROPERTY_MAP in css_property.rs
ValueToken     { token_type: u8, value: String }   // token_type from web-core's css_tokenizer
```

**`is_important` is dead on the wire.** The encoder hard-codes it `false`, and
`@lynx-js/css-serializer` appends ` !important` to the declaration *value*
instead (`toString(node.value) + (node.important ? ' !important' : '')`), so the
marker arrives as ordinary value tokens — a `!` delimiter plus an `important`
ident. A consumer that hands the raw value to a CSS value parser does not merely
lose the importance: the marker is not part of any value grammar, so the whole
declaration fails to parse and is dropped, letting a later normal declaration
win. `ParsedDeclaration::value_and_importance()` splits it back out at token
level; `value_text()` stays wire-faithful.

`css_id_to_style_sheet` keys are the per-entry CSS fragment ids (`cssId`);
`imports` model `@import` between fragments (flattening uses Kahn topological
sort in `flattened_style_info.rs`). Both drive scoping: each style rule of a
fragment is repeated once per fragment that imports it, transitively and
itself included, with `:where([l-css-id="N"])` on the subject compound for
every importer `N` other than 0 (`style_info_decoder.rs:193-221`). This
engine's `crates/bobcat-source/src/lower_style.rs` preserves the same
matching and cascade order in compact form: a rule whose importers include 0
keeps only its unchanged selector (the guarded copies web-core adds beside it
match a subset of the same elements), and any other scoped rule emits each
selector once with a single `:where([l-css-id="1"],[l-css-id="2"],...)` guard
listing all transitive importers in ascending id order.

### CustomSectionsStyleInfo: the CSS custom sections, rkyv-serialized

`raw_style_info_map.rs` in the same directory, encoded by `encodeCSSMap`
(`ts/encode/encodeCSS.ts`) with the same rkyv 0.7 settings:

```rust
RawStyleInfoMap { name_to_style_info: HashMap<String, RawStyleInfo> }  // FnvHashMap in source
```

One entry per `encoding: 'CSS'` custom section, keyed by the section name.
Each value is an ordinary `RawStyleInfo` holding the section's rule list under
css id `0` only (`createRawStyleInfo({ '0': ruleList })`), with its
`style_content_str_size_hint` computed per entry before serialization. A
section is one stylesheet, so no `l-css-id` guard applies to it. web-core's
decoders accept the label and skip it for now
(`ts/server/decode.ts`, `ts/client/decodeWorker/decode.worker.ts`).
`bobcat-source` decodes it into `WebTemplate::custom_sections_style_info`
(`crates/bobcat-source/src/web/style_info.rs` `StyleInfoMap`) under the
StyleInfo bounds — the 1 MiB section cap, one validation level more for the
map, and the 64-level rule depth per entry — and registers each entry at
`<container>/custom_section/<encoded name>.css`.

At runtime the wasm `decode_style_info(buffer, entry_name, enable_css_selector,
transform_vw, transform_vh, transform_rem)` deserializes `RawStyleInfo`, runs
`StyleInfoDecoder` (selector rewriting to HTML — e.g. type selectors become
`[lynx-tag="…"]`-style rules — plus vw/vh/rem transforms) and re-serializes a
`DecodedStyleData { style_content: Option<String>, font_face_content:
Option<String>, css_og_… map }` back over the wasm boundary.

### ModuleBytecode: label 8, this repository's addition

Upstream defines labels 1 to 7 (`TemplateSectionLabel` in
`packages/web-platform/web-core/ts/constants.ts`), and its encoder
(`ts/encode/webEncoder.ts`) does not write label 8: a converter outside this
repository writes it, for a bundle whose scripts are this engine build's
QuickJS module bytecode. Its payload has the binary string map's framing with
byte values:

```
u32 count
count × { u32 path_len, path_len bytes UTF-8 path,
          u32 length, length bytes: one framed module }
```

Each value is one module as `quickjs_rust_bridge::ModuleBytecode::framed()`
returns it: the build's `u64` engine id, the `u64` payload length, then the
payload. A path that occurs twice is an error.

- **URL.** An entry at path `p` is registered at the URL a manifest path of
  the same string gets: `<container path>/<p>` with one leading `/` of `p`
  stripped and the container URL's `?#` suffix kept, nothing appended
  (`bobcat_source::script_url`). There is no second URL for a bare name. An
  entry at `root.js` is the container's entry, one at `app-service.js` is
  required by the BTS boot, and an entry at a URL a source script of the same
  container also has is a conflict.
- **Module name.** Each module is compiled under the URL string it is
  registered at (`script_url(..).as_str()`). The engine compares that name
  with the URL it loads the module under, and a module compiled under another
  name fails at load with a `TypeError`.
- **Refused by default.** Every decode entry point refuses a bundle with this
  section (`DecodeError::ModuleBytecodeRefused`), `PageSource::defer` and the
  container installer `BundleInstaller` included. Only
  `bobcat_source::BytecodeBundles`, whose constructor is `unsafe`, reads it;
  it checks each entry's frame (engine id, length, non-empty payload) and
  nothing else. See [module-bytecode-embedding.md](module-bytecode-embedding.md).

## Runtime decode pipeline (reference implementation)

`packages/web-platform/web-core/ts/server/decode.ts` `decodeTemplate()`:

1. Check magic0/magic1, read version (must be ≤ 1).
2. Loop `label + length + content` to EOF.
3. Configurations → UTF-16LE → `JSON.parse` → `config`.
4. LepusCode → binary string map → `lepusCode: Record<string, Uint8Array>`.
5. CustomSections → UTF-16LE → `JSON.parse`.
6. StyleInfo → wasm `decode_style_info(...)` (flags read from `config`).
7. Manifest / ElementTemplates / CustomSectionsStyleInfo → ignored
   server-side; unknown labels → error.

An XML document compiled by `encodeLynxXML()` enters exactly this pipeline;
downstream decoders cannot and need not know its source format. The proposed
buildless raw-XML loader instead bypasses this binary pipeline: it translates
source to the JSON-artifact shape and enters the worker's section-message
assembly path. Its grammar and the two paths' differing CSS fallback rules are
documented in [lynx-xml-template.md](lynx-xml-template.md).

## Where things live (lynx-stack repo)

| Path | What |
| --- | --- |
| `packages/web-platform/web-core/ts/constants.ts` | Magic + section labels |
| `packages/web-platform/web-core/ts/encode/webEncoder.ts` | Binary encoder + `TasmJSONInfo` type |
| `packages/web-platform/web-core/ts/encode/encodeCSS.ts` | styleInfo → Rust `RawStyleInfo` builder; `encodeCSSMap` → `RawStyleInfoMap` |
| `packages/web-platform/web-core/ts/server/decode.ts` | Reference decoder |
| `packages/web-platform/web-core/ts/common/decodeUtils.ts` | Binary string map |
| `packages/web-platform/web-core/src/template/template_sections/style_info/*.rs` | rkyv CSS data model |
| `packages/web-platform/web-core/binary/{encode,client,server}` | Prebuilt wasm |
| `packages/webpack/template-webpack-plugin/src/WebEncodePlugin.ts` | Web-target emit plugin |
| `packages/web-platform/web-core-e2e/dist/*.web.bundle` | Real binary fixtures |

Rust crates already in lynx-stack: `web-core` (wasm: encode/client/server,
includes the CSS tokenizer + style transformer), `web_elements`, and the SWC
ReactLynx transform plugins under `packages/react/transform`.
