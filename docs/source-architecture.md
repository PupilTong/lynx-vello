# Unified source boundary

`bobcat-source` incorporated PR 31 (`ef34104`) and only the source adaptation
and consumer integration from PR 186 (`3e381d6`). It replaces `lynx-xml` and
`lynx-template-decoder`; the proposed `lynx-template-converter` was incorporated
as a module rather than introduced as another package. No HTTP server is added.
That native module was removed on 2026-12-10: native `.lynx.bundle` files are
not supported.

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
    ZIP["ZIP bytes + entry URL"] --> ZA
    subgraph Source["bobcat-source; deny unsafe code"]
        ZA["ZipSource: bounded decode and registration"] --> A
        XP["xml: borrowed sections"]
        WD["web: validated rkyv 0.7"] --> T["Shared WebTemplate and StyleInfo"]
        T --> A["runtime: PageSource and shared style lowering"]
        XP --> A
        XP --> B["runtime: one-shot browser registration"]
    end
    ZA --> R
    A --> R["Embedder-owned Resources"]
    B --> R
    R --> V["LynxView: runtime ownership unchanged"]
    classDef focus stroke:#d73a49,stroke-width:3px
    class T,A,B,ZA focus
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
`lynx.getCoreContext()` and, at the `start` message posted after the MTS
render, imports that URL, which the worker
requests through the view's ResourceFetcher like any other import. An absent background body leaves the BTS worker with its
built-in runtime only. Browser PageConfig remains host-owned.

Every card-body wrapper `bobcat-source` writes — `mts_entry_source`,
`bts_module_source` and a container's `main-thread`/`*__main-thread` section — is one
physical line with the body's first line on it. An error in a body therefore
reports the line it has in the container, and on any line after the first
the column too. On the body's first line the column is offset by the
prefix's length, which for a minified body written on one line is every
column it has. A `CommonJS` body is followed by one more line, its
`export default module.exports`, which moves none of the body's lines. A
text that runs its body in a function nested in the module (every shape but
`main-thread`'s) ends with a last line of its own,
`//# topLevelFunctionSourceUnused`, on which the bridge keeps no source text
for that function (`crates/quickjs-rust-bridge/AGENTS.md`).

This XML path carries no binary template, so it has no `manifest` scripts. A
binary template's are registered as ES modules *under* the container URL —
`<U>/app-service.js` for `/app-service.js` — by `ContainerSources`, the one
registration path every container takes (a page through `PageSource`, a
`<frame>`'s main bundle, a fetched lazy bundle through `BundleInstaller`), and
the BTS boot script it writes at `U#background-thread` starts the card with
`lynx.requireModule('/app-service.js')` when the container carries that path,
which runs the body in `bobcat:lynx-modules`, as lynx-core's `requireModule`
runs it through web-core's chunk wrapper.

## One container URL rule

With `U` the container URL, `P` its path (one trailing `/` dropped) and `S`
its `?#` suffix, `ContainerSources` (`crates/bobcat-source/src/container.rs`)
registers, and `packages/bobcat-element/src/section-url.ts` builds:

| What | URL | Body |
| --- | --- | --- |
| Lepus `root` | `P/root.js S` | `mts_entry_source` |
| Lepus chunk or string section `main-thread`/`*__main-thread` | `P/<enc name>.js S` | `main-thread`: `MTS_CHUNK_PREAMBLE` + `export default ` + body; `*__main-thread`: `MTS_CHUNK_PREAMBLE` around a `CommonJS` body |
| any other Lepus chunk | `P/<enc name>.js S` | verbatim |
| any other string custom section | `P/<enc name>.js S` | `.json` verbatim, else `bts_module_source` |
| manifest path `p` | `P/<p> S`, no `.js`, `?`/`#` in `p` escaped | the same choice by name |
| named stylesheet `k` | `P/custom_section/<enc k>.css S` | `PreparsedStyleSheet` |
| non-empty page StyleInfo | `P/style-info.css S` | lowered `PreparsedStyleSheet` |
| BTS boot (an entry and a non-empty manifest) | `U` with fragment `#background-thread` | boot text |
| a `.web.bundle`'s module bytecode entry `p` (label 8) | `P/<p> S`, as a manifest path | its `ModuleBytecode` |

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

A module bytecode entry is read only through `BytecodeBundles`, whose
constructor is `unsafe`; every other entry point refuses a `.web.bundle` that
has the section (`DecodeError::ModuleBytecodeRefused`). An entry at
`P/root.js S` is the container's entry as a Lepus `root` is, and one at
`P/app-service.js S` is required by the BTS boot as a manifest
`/app-service.js` is. An entry and a text at one URL are
`SourceError::ConflictingSection`. `bobcat_source::script_url` is the rule for
an entry's URL, whose string is the name the module must be compiled under
(`docs/module-bytecode-embedding.md`).

Accepted consequences, each a change from the two paths this replaced:

- A page's BTS bodies moved from *beside* its input URL to *under* it, so a
  relative `requireModule('/x.js')` no longer reaches a host file beside the
  template; an absolute URL still loads as it is.
- A relative `new Worker` URL in a container page joins `U`, the card URL,
  rather than the entry's URL.
- Registering `U` again with new bytes replaces what the new container names
  and leaves any URL only the old one had.
- A page's non-root Lepus chunk named `main-thread` or `*__main-thread` takes
  the section shape, which the host loads as an ES module rather than as a
  function body. `__LoadLepusChunk` on it therefore evaluates a section that
  compiles once, then calls its default export with `this` = `globalThis`
  and no arguments on every call, reporting a `TypeError` when the default
  export is not callable, and reports a `SyntaxError` for one that does not
  compile. It answers `true` either way, for both section shapes.

## API and dependencies

| Module / adapter (always available) | API | Dependencies |
| --- | --- | --- |
| XML | `xml::parse` | Parser itself uses only std |
| Web | `web::decode`, wire types | rkyv 0.7, bytecheck, JSON and errors |
| ZIP resources | `ZipSource::{from_bytes, page, register_with}` | Bounded ZIP reader, URLs and resource registration |
| Runtime adaptation | `PageSource`, `register_lynx_xml_response` | Core, resources and URLs |
| Module bytecode section | `BytecodeBundles`, `script_url` | Core's `ModuleBytecode` |

`bobcat-source` has no Cargo feature flags. CLI, server, Wasm and tooling all
depend on the complete crate, including the binary parser, rkyv, core and
resources. Core's source dependency remains dev-only for bundle fixtures.
The browser's `loadLynxXml` API still accepts XML; availability of the full
source API does not change that endpoint's input contract. Transport, text
decoding policy, font/image resources and view construction remain outside
the format parsers.

Migration:

- `lynx_xml::parse` → `bobcat_source::xml::parse`.
- `lynx_template_decoder::{decode, ...}` → `bobcat_source::web::{decode, ...}`.
- `PageSource::from_bytes` requires the binary page's `root` entry.

A web bundle's `CustomSectionsStyleInfo` section (label 7, lynx-stack#4138)
decodes into `WebTemplate.custom_sections_style_info`, one `StyleInfo` per
section name with its rules under css id 0, and no stylesheet text is
synthesized; a legacy JSON `{encoding:"CSS", content:{ruleList}}` descriptor
from an encoder before lynx-stack#4138 is still lowered
(`crates/bobcat-source/src/custom_style.rs`).

`PageSource` passes the JS-processor flag through `PageConfig.enable_js_data_processor`;
see [data lifecycle](data-lifecycle-runtime.md). `ContainerSources`
(`crates/bobcat-source/src/container.rs`) registers decoded named CSS at
`<container>/custom_section/<encoded name>.css` in the embedder's existing
resource registry — for a page through `PageSource`, for a fetched lazy
container through `BundleInstaller`. MTS requests those URLs through the ordinary stylesheet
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
examples and the tests.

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
Lynx XML is decoded by `defer` itself. The CLI, the capture server and
`bobcat-wasm`'s `loadTemplate` boot this way, and so does the web-core e2e
golden suite.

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
symlinks and verifies each member through the ZIP reader's CRC check. Since
zip 9.0.1 the ZIP reader also fails a read once an entry's output passes the
uncompressed size the entry declares (zip-rs/zip2#1022), so
`ZipSource::decode` (`crates/bobcat-source/src/archive.rs:55-97`) returns
`ZipSourceError::Read` for such an entry. ZIP64 archive directories are not
accepted under this small-package contract.

Registration lasts for the view's lifetime rather than just script boot,
because images can be requested later. `Resources::new_scope` gives a replacement
view separate registrations, base URL, images and completion queues while
sharing the executor, the platform decoder and the disk cache. Hosts choose
when to retire that scope; parsing never constructs a view or performs
network/file IO.
The browser only transports ZIP bytes to this API; it has no archive-specific
CacheStorage or service-worker route.

## Review fixes and trust boundaries

- `{{--name}}` fallback restoration in a legacy JSON named stylesheet
  (`crates/bobcat-source/src/custom_style.rs`) limits recursion to 64 levels
  and all appended expansion work to 1 MiB per declaration; depth alone does
  not prevent exponential expansion.
- Web StyleInfo validation and decoding run on the calling thread on every
  platform (for a deferred page that is the thread the resource system runs
  the install on). Section length is not capped: the bundle is already in
  memory and the aligned copy is linear in it. `ArchiveValidator::with_max_depth` bounds recursive byte checking to 72
  subtree levels before deserialization. The returned tree still has a
  64-level rule cap (the extra subtree allowance covers containers and leaf
  data). No decoder thread or unsafe archive access is used. Tests cover a
  populated boundary tree and an 8000-level archive on a 256 KiB caller,
  plus the same real fixtures on native and Wasm.
  XML retains its UTF-8-boundary and borrowing
  invariants, tested with 20,000 deterministic mutations.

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
