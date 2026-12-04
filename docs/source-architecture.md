# Unified source boundary

`bobcat-source` incorporates PR 31 (`ef34104`) and only the source adaptation
and consumer integration from PR 186 (`3e381d6`). It replaces `lynx-xml` and
`lynx-template-decoder`; the proposed `lynx-template-converter` is incorporated
as a module rather than introduced as another package. No HTTP server is added.

## Before

```mermaid
flowchart LR
    XML["Lynx XML"] --> XP["lynx-xml"]
    XP --> CLI["CLI mapping and registration"]
    XP --> WASM["Wasm mapping and registration"]
    WB["Web bundle"] --> WD["lynx-template-decoder"] --> CLI
    NB["Native source external bundle"] --> NC["PR 31 converter"]
    NC --> EN["Encode web bytes"] --> WD
    P186["PR 186 bobcat-source adapter"] --> XP
    P186 --> WD
    classDef focus stroke:#d73a49,stroke-width:3px
    class CLI,WASM,EN,P186 focus
```

The adapters duplicate mapping, and composing native conversion with a page
loader would serialize and validate an intermediate binary unnecessarily.

## After

```mermaid
flowchart LR
    XML["XML text"] --> XP
    WB["Web bytes"] --> WD
    NB["Native external bytes"] --> ND
    ZIP["ZIP bytes + entry URL"] --> ZA
    subgraph Source["bobcat-source; forbid unsafe code"]
        ZA["ZipSource: bounded decode and registration"] --> A
        XP["xml: borrowed sections"]
        WD["web: validated rkyv 0.7"] --> T["Shared WebTemplate and StyleInfo"]
        ND["native: source decoding"] --> T
        T --> EN["Explicit native-to-web export"]
        T --> A["runtime: PageSource and shared style lowering"]
        XP --> A
        XP --> B["runtime: one-shot browser registration"]
    end
    ZA --> R
    A --> R["Embedder-owned Resources"]
    B --> R
    R --> V["LynxView: runtime ownership unchanged"]
    ND --> E["Reject bytecode unless a ScriptDecoder answers, and unsupported encodings"]
    classDef focus stroke:#d73a49,stroke-width:3px
    class T,A,B,E,ZA focus
```

The shared template is authoritative for decoded binary data. Its rkyv field
and enum order are unchanged. XML remains borrowed text; turning its verbatim
CSS into a restricted binary CSS model would lose source capabilities.

The two registration paths share parsing and URL mapping while retaining
explicit host policies. Native XML uses strict UTF-8 and private memory URLs,
while browser XML uses already replacement-decoded text and final-response
fragments. Both paths register the main-thread body prefixed with
`MTS_CHUNK_PREAMBLE` and the optional background body as the `CommonJS` chunk
web-core runs it as, prefixed with `BTS_CHUNK_PREAMBLE`, each on the body's
own first line, because the engine adds nothing to an entry; and they pass the
background body's URL as `ViewSources.background_entry`. Core starts the page's BTS worker after
the MTS entry import completes, and the MTS realm posts it that URL in its
first message, `initialize`. Its `bobcat:bts` bootstrap initializes
`lynx.getCoreContext()` and awaits an import of that URL, which the worker
requests through the view's ResourceFetcher like any other import. An absent background body leaves the BTS worker with its
built-in runtime only. Browser PageConfig remains host-owned.

Every card-body wrapper `bobcat-source` writes — `mts_entry_source`,
`bts_module_source` and a container's `main-thread`/`*__main-thread` section — is one
physical line with the body's first line on it. An error in a body therefore
reports the line it has in the container, and on any line after the first
the column too. On the body's first line the column is offset by the
prefix's length, which for a minified body written on one line is every
column it has. A `CommonJS` body is followed by one more line, its
`export default module.exports`, which moves none of the body's lines.

This XML path carries no binary template, so it has no `manifest` scripts. A
binary template's are registered as ES modules *under* the container URL —
`<U>/app-service.js` for `/app-service.js` — by `ContainerSources`, the one
registration path every container takes (a page through `PageSource`, a
`<frame>`'s main bundle, a fetched lazy bundle through `BundleDecoder`), and
the BTS boot script it writes at `U#background-thread` starts the card with
`lynx.requireModule('/app-service.js')` when the container carries that path,
which initializes the `{init}` object the body answers with: Lynx Core's
chunk initialization protocol, in `bobcat:lynx-modules`.

## One container URL rule

With `U` the container URL, `P` its path (one trailing `/` dropped) and `S`
its `?#` suffix, `ContainerSources` (`crates/bobcat-source/src/container.rs`)
registers, and `packages/bobcat-element/src/section-url.ts` builds:

| What | URL | Body |
| --- | --- | --- |
| Lepus `root`, or the explicit native entry | `P/root.js S` | `mts_entry_source` |
| Lepus chunk or string section `main-thread`/`*__main-thread` | `P/<enc name>.js S` | `MTS_CHUNK_PREAMBLE` + `export default ` + body; a `.web.bundle`'s `*__main-thread` is `MTS_CHUNK_PREAMBLE` around a `CommonJS` body |
| any other Lepus chunk | `P/<enc name>.js S` | verbatim |
| any other string custom section | `P/<enc name>.js S` | `.json` verbatim, else `bts_module_source` |
| manifest path `p` | `P/<p> S`, no `.js`, `?`/`#` in `p` escaped | the same choice by name |
| named stylesheet `k` | `P/custom_section/<enc k>.css S` | `PreparsedStyleSheet` |
| non-empty page StyleInfo | `P/style-info.css S` | lowered `PreparsedStyleSheet` |
| BTS boot (an entry and a non-empty manifest) | `U` with fragment `#background-thread` | boot text |

A `.lynx.bundle`'s script sections that are not source text are registered
by the same rule, only through a script decoder; see "Script sections that
are not source text" below for their rows.

`enc` is `form_urlencoded` with a space as `%20`, after one leading `/` is
stripped. The entry is the Lepus chunk named `root`; a container without one
has no entry. One URL with one text is one registration; two texts at one URL,
or a stylesheet URL a script also reaches, is
`SourceError::ConflictingSection`, and a URL that cannot be a base is
`SourceError::OpaqueContainerUrl`. A page's view names `<U>/root.js` as its
entry, `U` as its `card_url` (so `__Card__` is the container) and its
`style-info.css` as its one listed sheet; a fetched container's StyleInfo is
registered, adopted only by a `<frame src>` boot into the frame's shadow root,
and never by a lazy component. XML and ZIP keep their own `bobcat-memory://`
URLs.

Accepted consequences, each a change from the two paths this replaced:

- A page's BTS bodies moved from *beside* its input URL to *under* it, so a
  relative `requireModule('/x.js')` no longer reaches a host file beside the
  template; an absolute URL still loads as it is.
- A relative `new Worker` URL in a container page joins `U`, the card URL,
  rather than the entry's URL.
- A `.lynx.bundle` custom source section `n` is filed by the decoder as both a
  section and the manifest path `/n`, so it is registered at `P/n.js` and at
  `P/n`; a card that asks by both evaluates it twice.
- Registering `U` again with new bytes replaces what the new container names
  and leaves any URL only the old one had.
- A page's non-root Lepus chunk named `main-thread` or `*__main-thread` takes
  the section shape, which the host loads as an ES module rather than as a
  function body. `__LoadLepusChunk` on it therefore evaluates a section that
  compiles once, then calls its default export with `this` = `globalThis`
  and no arguments on every call, reporting a `TypeError` when the default
  export is not callable, and reports a `SyntaxError` for one that does not
  compile. It answers `true` either way, for both section shapes. A `.lynx.bundle`'s main-thread sources
  are sections, loaded through `lynx.loadScript`.
- A source-based `.lynx.bundle` loaded as a `<frame>` without an explicit
  entry has no `root.js`, since nothing guesses one.

## API and dependencies

| Module / adapter (always available) | API | Dependencies |
| --- | --- | --- |
| XML | `xml::parse` | Parser itself uses only std |
| Web | `web::decode`, wire types | rkyv 0.7, bytecheck, JSON and errors |
| Native | `native::decode`, `native::convert` | Web model plus cssparser |
| ZIP resources | `ZipSource::{from_bytes, page, register_with}` | Bounded ZIP reader, URLs and resource registration |
| Runtime adaptation | `PageSource`, `register_lynx_xml_response` | Core, resources and URLs |
| Script decoder hook | `ScriptDecoder`, `BundleDecoder` | Core's `ModuleBytecode` and preamble names |

`bobcat-source` has no Cargo feature flags. CLI, server, Wasm and tooling all
depend on the complete crate, including both binary parsers, rkyv, core and
resources. Core's source dependency remains dev-only for bundle fixtures.
The browser's `loadLynxXml` API still accepts XML; availability of the full
source API does not change that endpoint's input contract. Transport, text
decoding policy, font/image resources and view construction remain outside
the format parsers.

Migration:

- `lynx_xml::parse` → `bobcat_source::xml::parse`.
- `lynx_template_decoder::{decode, ...}` → `bobcat_source::web::{decode, ...}`.
- `lynx_template_converter::convert` → `bobcat_source::native::convert`.
- Native consumers should prefer `native::decode` when they want the decoded
  template, avoiding a native → web bytes → decoded web round trip.
- `PageSource::from_bytes` requires the binary page's `root` entry. Native
  external libraries normally have named modules instead; use
  `PageSource::from_native_bundle(input, bytes, entry_name)` to explicitly
  select one. Selection does not implement runtime chunk imports or execute
  its paired background chunk. The low-level decoder retains all named modules.

Source custom sections retain their original names and `{content: source}`
descriptors in `WebTemplate.custom_sections`, alongside the existing script-map
adaptation. Native-to-web conversion serializes those descriptors instead of
replacing them with an empty CustomSections object. Native CSS sections retain
their aggregate StyleInfo representation and also become
`WebTemplate.custom_sections_style_info` entries, one `StyleInfo` per section
name with the fragment under css id 0 — the shape of the web encoder's
`CustomSectionsStyleInfo` section (label 7, lynx-stack#4138), which
native-to-web conversion writes for them instead of JSON descriptors. Each
named fragment includes only reachable imports, in the same cascade order as
the aggregate sheet, and no stylesheet text is synthesized. A web bundle's
label 7 decodes into the same field; a legacy JSON
`{encoding:"CSS", content:{ruleList}}` descriptor from an encoder before
lynx-stack#4138 is still lowered (`crates/bobcat-source/src/custom_style.rs`).

The native decoder normalizes boolean-only `enableQueryComponentSync` and
`enableJSDataProcessor` fields before web configuration stringification, so a
native string `"true"` cannot turn into an enabled flag after conversion.
`PageSource` passes the JS-processor flag through `PageConfig.enable_js_data_processor`;
see [data lifecycle](data-lifecycle-runtime.md). `ContainerSources`
(`crates/bobcat-source/src/container.rs`) registers decoded named CSS at
`<container>/custom_section/<encoded name>.css` in the embedder's existing
resource registry — for a page through `PageSource`, for a fetched lazy
container through `BundleDecoder`. MTS requests those URLs through the ordinary stylesheet
loader; see [named stylesheet loading](named-styles-runtime.md) and
[worker resources](worker-resources-runtime.md) "Lazy containers".
Source decoding executes no scripts and fetches no lazy bundles.

### Reading a `.web.bundle` in place

`ContainerSources::from_bytes` reads a `.web.bundle` where it lies
(`web::Sections`): each string-map body is borrowed from the bundle and
copied once, into the text registered for it, and the registry shares that
text rather than copying it again. The `StyleInfo` and
`CustomSectionsStyleInfo` sections are validated in their archived form and
lowered from it through the read traits in `web/style_info.rs`
(`StyleInfoRead` and the rest, implemented by the owned model and its
archived form alike), so no owned rule tree is built and dropped around a
lowering. Only the five page flags are read from `Configurations`
(`web/config.rs`). It fails exactly where `web::decode` fails, which
`container.rs`'s tests hold it to over every compiled fixture and thousands of
damaged ones; `web::decode` keeps building the owned `WebTemplate` for the
converter, the examples and the tests.

### Booting while the bundle is decoded

`PageSource::defer(input, bytes)` returns a `DeferredPage`. For a
`.web.bundle` it reads only the header, every section's label and length,
`Configurations` and the `LepusCode` keys (`web::scan`), which is all its
`view_sources` needs. `DeferredPage::register_in_background(resources)` then
hands the whole decode, lowering and registration to
`vant::registry::RegisterInBackground::register_in_background` —
`bobcat_resources::Resources` implements it — which runs it on the resource system's
blocking pool natively (a task of the Render Worker in the browser) and holds
every source request for a URL under the container until it has run. The
embedder creates its group, view and painter meanwhile; the view's first loads
of `root.js`, `style-info.css` and the BTS boot wait for the install and are
answered from what it registered, or fail with its decode error. One
difference from `PageSource::from_bytes`: a `StyleInfo` section is listed as
the author sheet whether or not it holds a rule, since that is known only
after the decode, and one that holds none is registered as an empty sheet.
Lynx XML and native bundles are decoded by `defer` itself. The CLI, the
capture server and `bobcat-wasm`'s `loadTemplate` boot this way, and so does
the web-core e2e golden suite.

```sh
cargo run -p bobcat-source \
  --example convert -- input.lynx.bundle output.web.bundle
```

## ZIP packages

`ZipSource` is an always-available source API for native and Wasm embedders.
The host supplies bytes; `from_bytes` validates and decompresses the archive,
`page(entry_url)` selects the UTF-8 decoded pathname and uses `PageSource` to
parse it, and `register_with(resources, entry_url)` consumes the archive bytes
into the host's registry. The entry origin supplies the resource root. URL
segments are encoded individually, preserving literal `%`, `#` and `?` names.
A private `bobcat-memory://archive/` origin supports local packages without IO;
an original HTTP origin lets absolute resource URLs match packaged files.

The parser accepts stored/deflated single-disk ZIPs, with 64 MiB compressed,
128 MiB actual expanded output and 4096 entries. It bounds central-directory
metadata before the ZIP dependency builds its index, rejects duplicate names
before that index can deduplicate them, validates UTF-8 relative paths, rejects
symlinks and verifies each member through the ZIP reader's CRC check. ZIP64
archive directories are not accepted under this small-package contract.

Registration lasts for the view's lifetime rather than just script boot,
because images can be requested later. `Resources::new_scope` gives a replacement
view separate registrations, base URL, images and completion queues while
sharing the executor, the platform decoder and the disk cache. Hosts choose
when to retire that scope; parsing never constructs a view or performs
network/file IO.
The browser only transports ZIP bytes to this API; it has no archive-specific
CacheStorage or service-worker route.

## Review fixes and trust boundaries

- Native attribute selectors now retain their brackets in the shared wire
  model. Identifier and string escaping preserve literal punctuation and
  newlines instead of changing selector meaning.
- CSS tokenization rejects nesting at 64 levels before recursing. CSS variable
  fallback restoration limits recursion and all appended expansion work to
  1 MiB per declaration; depth alone does not prevent exponential expansion.
- Native top-level and custom payload ranges cannot overlap. Otherwise many
  descriptors could copy the same large body repeatedly. Custom headers are
  decoded once, scanned for bytecode, then used to decode their payloads.
- Native Lepus value nesting remains bounded at 128; counted allocations are
  checked against bytes remaining. Legacy Lepus is an explicit error. Script
  bytecode is an explicit error unless a script decoder is given, which then
  receives each payload; only the exact known inert external-root stubs are
  skipped either way.
- Web StyleInfo validation and decoding run on the calling thread on every
  platform (for a deferred page that is the thread the resource system runs
  the install on). The 1 MiB section cap bounds the archive copy;
  `ArchiveValidator::with_max_depth` bounds recursive byte checking to 72
  subtree levels before deserialization. The returned tree still has a
  64-level rule cap (the extra subtree allowance covers containers and leaf
  data). No decoder thread or unsafe archive access is used. Tests cover a
  populated boundary tree and an 8000-level archive on a 256 KiB caller,
  plus the same real fixtures on native and Wasm.
  XML retains its UTF-8-boundary and borrowing
  invariants, tested with 20,000 deterministic mutations.

Unsupported native CSS encodings remain errors rather than partially converted
stylesheets. The native external decoder does not promise full native-card or
bytecode compatibility. Native conversion still exports the established web
wire format, including named external modules rather than inventing a root.

## Script sections that are not source text

A `.lynx.bundle` can carry a script as something other than source text:
`ROOT_LEPUS` (other than the empty program an external layout carries), the
entries of `LEPUS_CHUNK`, the files of `JS_BYTECODE`, and custom sections
whose encoding is `JsBytecode`. `bobcat-source` reads none of these
payloads. Without a script decoder such a container is
`ConvertError::CodeCacheBundle`, as before, and `native::decode` and
`native::convert` always refuse it, because the web format needs source.

An embedder that knows a payload format implements one trait and installs it
on the one value every decode entry point and the container installer share:

```rust
pub trait ScriptDecoder: fmt::Debug + Send + Sync + 'static {
    fn decode(&self, script: &EncodedScript<'_>) -> Result<DecodedScript, String>;
}

let bundles = BundleDecoder::new().with_scripts(Arc::new(MyDecoder));
let page = bundles.defer(&input, bytes)?;
let config = ResourcesConfig {
    container_installer: Some(Arc::new(bundles.clone())),
    ..ResourcesConfig::default()
};
```

`BundleDecoder` offers `container_from_bytes`, `container_from_native_bundle`,
`page_from_bytes`, `page_from_native_bundle`, `defer` and `archive_page`, each
the associated function of the same name with the decoder; those associated
functions (`PageSource::from_bytes` and the rest) mean "no script decoder".
`BundleDecoder::new()` with no decoder is what `BundleInstaller` was.

The engine keeps what it knows: the container format, where each section is
registered, and the module the realm needs there. Each section is offered to
`decode` once per URL it is registered under, when the container is
constructed (`ContainerSources` construction, so `PageSource::from_bytes`,
`defer` for a native bundle, and the installer's `install`), on the thread
that constructs it. `EncodedScript` carries:

| Field | Meaning |
| --- | --- |
| `section` | `SectionKind::{RootLepus, LepusChunk, JsBytecode, CustomSection}` |
| `name` | `root` for `ROOT_LEPUS`; the chunk name, the file path or the custom section name otherwise |
| `bytes` | the payload as the container stores it after its `u64` length |
| `module` | the `ModuleShape` a `Module` answer must have; a `Source` answer ignores it |

`ModuleShape` carries:

| Field | Meaning |
| --- | --- |
| `name` | the URL it is registered under; a `Module` answer must carry it as its module name |
| `imports` | per specifier, the names the module must import and bind |
| `undefined_names` | names the module must bind to `undefined` |
| `completion` | `Discard`, `DefaultExport` (the script's completion value is the default export) or `ExportScript` (the default export is a function that runs the script, with the `this` its caller gives) |

`EncodedScript`, `ModuleShape` and `Completion` are `#[non_exhaustive]`: an
embedder cannot construct an `EncodedScript` or a `ModuleShape`.
`docs/module-bytecode-embedding.md` is the page for an embedder crate that
supplies a decoder.

The rows, with `P`, `S` and `enc` as in "One container URL rule", MTS the
`bobcat_core::MTS_CHUNK_IMPORTS` and BTS the `bobcat_core::BTS_CHUNK_IMPORTS`
with `BTS_CHUNK_UNDEFINED` (the names the two preambles bind, as data):

| Section | URL | Shape | A `Source` answer is registered as |
| --- | --- | --- | --- |
| `ROOT_LEPUS`, or a Lepus chunk `root` | `P/root.js S` | MTS, `Discard` | `mts_entry_source` |
| a Lepus chunk `main-thread` / `*__main-thread` | `P/<enc name>.js S` | MTS, `DefaultExport` | the section shape |
| any other Lepus chunk | `P/<enc name>.js S` | MTS, `ExportScript` | verbatim |
| a `JsBytecode` custom section, whatever its name | `P/<enc name>.js S` | MTS, `DefaultExport` | the section shape |
| a `JS_BYTECODE` path `p` named `main-thread` / `*__main-thread` | `P/<p> S` | MTS, `DefaultExport` | the section shape |
| any other `JS_BYTECODE` path `p` | `P/<p> S` | BTS, `DefaultExport` | `bts_module_source` (a `.json` path verbatim) |
| the Lepus chunk, or `*__main-thread` custom section, named as the explicit native entry | also `P/root.js S` | MTS, `Discard` | `mts_entry_source` |

A `JsBytecode` custom section is main-thread code whatever its name: the
encoder writes only main-thread sections in that encoding (`WebEncodePlugin`
in `@lynx-js/template-webpack-plugin` reads the tag as "the main thread
section"). It is registered at `P/<enc name>.js S` only, where a source
section `main-thread` is also filed as the manifest path `/main-thread`. A
`JS_BYTECODE` `/app-service.js` makes the BTS boot load it, as the source
path does. `ExportScript` is what `__LoadLepusChunk` needs: it loads the
chunk's module (evaluated once) and calls its default export with `this` =
`globalThis` on every call, so the script runs on every call, as native's
does. A Lepus chunk compiled from source is a function body over every
`bobcat:element` export plus the runtime bindings; a module answer binds
only the MTS list.

The answer:

- `DecodedScript::Source(body)`: the script's source, registered through
  the wrapper the table names, which is the one a source section of that
  role takes. Its conflicts, and the code cache, are the source path's.
- `DecodedScript::Module(ModuleBytecode)`: the finished module with the shape
  above, registered with `Register::register_module_bytecode` and listed in
  `ContainerSources::module_bytecode`. Text and module bytecode at one URL
  are `SourceError::ConflictingSection`; equal module bytecode at one URL is
  one registration.
- `Err(reason)`: the whole container is refused, as
  `SourceError::DecodeScript { input, section, kind, reason }`, which names
  the section, its kind and the reason, each bounded as other diagnostics are.

Who vouches for a `Module` answer: the embedder. `ModuleBytecode` is the
bridge's type (`bobcat_core::ModuleBytecode`); its safe producer is
`ModuleBytecode::compile`, and `ModuleBytecode::from_framed` is `unsafe`
because the engine does not verify module bytecode (`docs/resource-cache-design.md`,
"Registered module bytecode"). `bobcat-source` does not read the answer
either, so it does not check the module name: a module whose inner name is
not its URL fails when it is loaded, with a catchable `TypeError`, as that
section of the design states. There is no conversion cache, no decoder
identity in any key, and no asynchronous decode. The API names no bytecode
format; a decoder for one lives with the embedder that needs it.

`crates/bobcat-source/tests/script_decoder.rs` pins the offers per fixture,
runs four hand-written cards (`packages/reactlynx-test-fixtures/bytecode-cards`,
encoded by `scripts/bytecode-bundles.ts`) end to end with `Source` and with
`Module` answers against their source twins, and covers the refusals.

## Original consolidation validation

These results describe the original consolidation before removal of source
feature flags. Current CI tests the complete source API on native and compiles
that same API for Wasm; there is no longer a feature-subset matrix.

- Default source suite: 121 tests and 2 doctests passed, including native
  conversion, malformed input, selector escaping, keyframes and font faces.
- CLI unit suite: 17 passed. CLI headless rendering and core bundle boot:
  3 tests each passed after granting GPU access outside the sandbox.
- Native source/CLI Clippy and browser-target Clippy passed.
- Worker/config JavaScript tests: 7 passed.
- Workspace all-target check, formatting, diff whitespace and benchmark-feature
  parity checks passed. The entire unrelated workspace test suite was not run.
- The local production `react-externals/dist/comp-lib.lynx.bundle` was rejected
  as `CodeCacheBundle` at `./App.js__main-thread`, as required. Successful
  native conversion is covered by synthetic source fixtures; the vendored
  web fixtures remain unchanged real encoder outputs.
