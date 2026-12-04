# crates/bobcat-source

Part of the agent guide; the root [AGENTS.md](../../AGENTS.md) holds the
mission, the standards and dependency policies, the workspace map, the
toolchain and testing. Read this file before reading or changing code under
`crates/bobcat-source`. Paths in backticks are relative to the repository root.

The single owner of Lynx source parsing and adaptation: the always-available
`ZipSource` API for bounded ZIP decoding, entry selection through `PageSource`,
and resource registration. Native and Wasm embedders share that API; IO and
resource-scope lifetime stay the host's. The crate depends on `bobcat-core`
and `vant` and on no fetcher: every registration is written through
`vant::registry`'s traits (`&impl Register<PreparsedStyleSheet, ModuleBytecode>`,
or `&impl RegisterInBackground<PreparsedStyleSheet, ModuleBytecode>` for the
deferred path, with `bobcat_core::ModuleBytecode`, which a script decoder's
`Module` answer is registered as), which
`bobcat_resources::Resources` implements, and `bobcat-resources` is a
dev-dependency its tests boot cards with.

`xml` is the zero-dependency, zero-copy restricted envelope parser
(`engine-version`, `thread="main"` / `thread="background"`), retaining UTF-16
and UTF-8 error offsets. `web` decodes `SDRA WROF` on the unchanged rkyv 0.7
wire model. `native` decodes source-based flexible external `.lynx.bundle`
files into that same model and can explicitly encode a web bundle. It reads
no script bytecode itself: a script section that is not source text (a
`ROOT_LEPUS` that is not the known empty program, a `LEPUS_CHUNK` entry, a
`JS_BYTECODE` file, a `JsBytecode` custom section) is
`ConvertError::CodeCacheBundle` unless an embedder gives a `ScriptDecoder`
(see "Script sections that are not source text" below). Named
external modules are preserved and acquire no invented page root.
`PageSource::from_native_bundle` requires an explicit entry name, `from_bytes`
a `root` for binary page inputs. Every such associated function means "no
script decoder"; `BundleDecoder` offers each of them with one. A `.web.bundle` is read in place: bodies are
borrowed and copied once, into their registered text, and each `StyleInfo` is
lowered from its validated archive through the `StyleInfoRead` traits, never
deserialized into an owned tree on that path. The lowering (`lower_style.rs`)
writes a `Type` selector component through `bobcat_core::document_tag`, the
one Lynx-to-document tag table (`bobcat-core`'s `tree/tag_map.rs`, kept there
because this crate depends on `bobcat-core`): the Lynx `svg` is written as
`lynx-svg`, as web-core's decoder writes `x-svg`, and `input` and `textarea`
as `x-input` and `x-textarea`, as web-core's decoder writes them. Every `StyleInfo` reaches it
as components, a `.lynx.bundle`'s CSS included (`native/style.rs`); selector
text — a legacy JSON section's `selectorText`, a pseudo-class's argument —
is not mapped. `PageSource::defer` scans only
the section table, so a view boots from its `DeferredPage::view_sources` while
`register_in_background` decodes and registers the bundle through
`RegisterInBackground::register_in_background`
(`docs/source-architecture.md`, "Booting while the bundle is decoded").

**The import wrappers of a card's bodies are this crate's.** The engine adds
nothing to a script, so every card body `bobcat-source` registers carries the
names its realm gives a card, on the body's own first line, so every line of
the body keeps its number (a column on the body's first line is offset by the
prefix's length): an MTS body — a container's root Lepus script, an XML
main-thread script — prefixed with `bobcat_core::MTS_CHUNK_PREAMBLE`
(`mts_entry_source`), and a BTS body prefixed with
`bobcat_core::BTS_CHUNK_PREAMBLE` in the shape its compiler calls for
(`bts_module_source`). An XML
background-thread script is a `.web.bundle`'s `CommonJS` shape, because
web-core runs it as its bundle's `/app-service.js`, through its chunk wrapper.
A container's `main-thread`/`*__main-thread` section — a Lepus chunk or a
string custom section of that name — is the MTS preamble, `export default `
and the body, because `ReactLynx` calls the expression's value
(`lynx.loadScript('main-thread', …)(entry)`). In a `.web.bundle` a
`*__main-thread` body is a `CommonJS` file instead, as a web library of
`@lynx-js/lynx-bundle-rslib-config` writes it, so it is the MTS preamble and
the `CommonJS` shape a BTS body has there (`commonjs_module_source`); the exact
name `main-thread`, and every name in a `.lynx.bundle`, stays an expression
(`docs/tracking/deviations.md`). Any other named Lepus chunk is
registered verbatim, since the realm compiles it as a function body over those
same names; a `.json` body is verbatim too, its URL telling the loader to
parse it.

**One `ContainerSources` for every container.** A `.web.bundle` or
`.lynx.bundle` is registered by one path whoever asked for it: a page
(`PageSource` holds one), a `<frame>`'s main bundle, and a container
`lynx.fetchBundle` fetched (`BundleDecoder`, the one `ContainerInstaller`)
all go through `ContainerSources::from_bytes` (or `from_native_bundle` with
an explicit native entry, aliased to `root.js` and registered under its own
name too). With `U` the container URL, `P` its path (one trailing `/`
dropped) and `S` its `?#` suffix, every name encoded by `form_urlencoded`
with a space as `%20` after one leading `/` is stripped:

| What | URL | Body |
| --- | --- | --- |
| Lepus `root`, or the explicit native entry | `P/root.js S` | `mts_entry_source` |
| Lepus chunk or string section `main-thread`/`*__main-thread` | `P/<name>.js S` | preamble + `export default ` + body; a `.web.bundle`'s `*__main-thread`: preamble + `commonjs_module_source`'s shape |
| any other Lepus chunk | `P/<name>.js S` | verbatim |
| any other string custom section | `P/<name>.js S` | `.json` verbatim, else `bts_module_source` |
| manifest path `p` | `P/<p> S` (no `.js`, `?`/`#` in `p` escaped) | the same choice by name |
| named stylesheet `k` | `P/custom_section/<k>.css S` | `PreparsedStyleSheet` |
| the container's non-empty StyleInfo | `P/style-info.css S` | lowered `PreparsedStyleSheet` |
| BTS boot (every container with an entry) | `U` with fragment `#background-thread` | `background_boot_source` |

`packages/bobcat-element/src/section-url.ts` writes the same strings for both
realms. The entry is the Lepus chunk literally named `root`; a container
without one (a lazy bundle) has no entry and no boot, and nothing guesses a
sole `*__main-thread` as one. A page's view names `<U>/root.js` as its entry,
`U#background-thread` as its BTS entry, `style-info.css` as its only listed
sheet and `U` as its `ViewSources::card_url`; a fetched container's StyleInfo
is registered, never asked for by a lazy component, and adopted only by a
`<frame src>` boot into the frame's shadow root. Scripts are collected per URL: one text at
one URL deduplicates, two texts — or a sheet URL a script also reaches — is
`SourceError::ConflictingSection`, and a URL that cannot be a base is
`SourceError::OpaqueContainerUrl`. The native decoder files each custom
source section `n` as both `custom_sections[n]` and manifest `/n`, so its
body is at `P/n.js` and at `P/n`: two modules, evaluated twice if a card asks
by both. Re-registering `U` with new bytes replaces what the new container
names and leaves any URL only the old one had. A page's non-root Lepus chunk
named `main-thread` or `*__main-thread` takes the section shape, an ES module,
so `__LoadLepusChunk` on it evaluates it once and calls its default export
with `this` = `globalThis` and no arguments on every call (a `TypeError`
when that is not callable), or reports a `SyntaxError` when it does not
compile, and a source-based `.lynx.bundle`
loaded with no explicit entry (a `<frame>`'s) has no `root.js`. These accepted
consequences are listed in `docs/source-architecture.md` "One container URL
rule". XML
(`bobcat-memory://lynx-xml/*`, the browser's response fragments) and ZIP's
`bobcat-memory://archive/` are outside this.

`PageSource`, browser response registration, shared StyleInfo lowering and all
three parsers are always available: the crate has no Cargo feature flags, so
every embedder including Wasm depends on the complete crate. IO and view
construction stay with the embedder; the browser's `loadLynxXml` accepts only
XML responses. Native XML keeps strict UTF-8 and private memory URLs; the
browser keeps replacement decoding, final-response fragment URLs and host
PageConfig. The two register the XML background script under different
URLs: native under `bobcat-memory://lynx-xml/app-service.js`, the browser's
`register_lynx_xml_response` at `<final-response-URL>#background-thread`, which
keeps the response URL as the base for that script's own relative imports.
Either way the URL is named in `ViewSources::background_entry`, so the view's
BTS Worker imports it. See `docs/source-architecture.md` for boundaries,
migration and parser resource bounds.

## Script sections that are not source text

`script_decoder.rs` holds the hook: `ScriptDecoder::decode(&EncodedScript)`
answers `DecodedScript::Source(String)` or `DecodedScript::Module(ModuleBytecode)`,
and `SectionKind` (`RootLepus`, `LepusChunk`, `JsBytecode`, `CustomSection`)
and `Completion` (`Discard`, `DefaultExport`, `ExportScript`) live beside it.
`EncodedScript` carries `section`, `name`, `bytes` and `module`, a
`ModuleShape` (`name`, `imports`, `undefined_names`, `completion`);
`EncodedScript`, `ModuleShape` and `Completion` are `#[non_exhaustive]`, so
an embedder cannot construct an `EncodedScript` or a `ModuleShape`.
`BundleDecoder` (`container.rs`) carries one optional decoder
(`BundleDecoder::new().with_scripts(Arc<dyn ScriptDecoder>)`), is the
`ContainerInstaller`, and offers every decode entry point that can meet a
native container: `container_from_bytes`, `container_from_native_bundle`,
`page_from_bytes`, `page_from_native_bundle`, `defer` and `archive_page`.

`native::decode_container` (`native/decode.rs`) finds the sections; it reads
only the container: a `ROOT_LEPUS` section's `u64` length and payload (the
known empty programs of an external layout are not offered), each
`LEPUS_CHUNK` entry's name, range, `u64` length and payload, each
`JS_BYTECODE` file's path, `u64` length and payload (an engine type other
than QuickJS, 2, is `UnsupportedBundle`), and each `JsBytecode` custom
section's `u64` length and payload. The payload is handed over as the
container stores it after that length; nothing here interprets it.
`native::decode` and `native::convert` keep refusing these sections.

`ContainerSources::from_parts` offers each section once per URL it is
registered under (the table in `docs/source-architecture.md`, "Script
sections that are not source text"), during construction, on the calling
thread. `ModuleShape::name` is that URL; `imports`, `undefined_names` and
`completion` are the role's shape (`Role::shape`), from
`bobcat_core::{MTS_CHUNK_IMPORTS, BTS_CHUNK_IMPORTS, BTS_CHUNK_UNDEFINED}`.
Thread contract: a page given to `BundleDecoder::defer`, `page_from_bytes`,
`page_from_native_bundle` or `archive_page` is decoded on the calling thread
inside that call; a fetched container is decoded where the resource system
runs `ContainerInstaller::install`, a thread of its blocking pool natively
and the thread that owns the `Resources` in the browser; no engine realm
exists on either, and `ScriptDecoder` is `Send + Sync`
(`docs/module-bytecode-embedding.md`).
A `Source` answer is registered through the wrapper a source section of that
role takes (`mts_entry_source`, `main_thread_section_source`, verbatim, or
`body_source`), so its conflicts and the code cache are the source path's. A
`Module` answer is registered as module bytecode (`ContainerSources::module_bytecode`,
`Register::register_module_bytecode`); text and module bytecode at one URL
conflict, equal module bytecode deduplicates. A decoder's `Err` is
`SourceError::DecodeScript { input, section, kind, reason }`, the section and
reason bounded as other diagnostics. Nothing checks a `Module` answer's
inner name: a module named other than its URL fails when it is loaded, with
a `TypeError`. There is no conversion cache and no async decode.

