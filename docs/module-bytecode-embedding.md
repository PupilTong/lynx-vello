# Supplying module bytecode from an embedder crate

This page is for someone who builds an embedder crate outside this
repository, over `bobcat-core`, `bobcat-resources` and `bobcat-source`, and
needs the engine to run scripts it was not given as source text: for example
a `.lynx.bundle` whose scripts are another engine's bytecode, converted by a
tool the embedder runs in its own process.

## What the engine does and does not do

The engine:

- reads one input for this: a `.web.bundle` section, label 8
  (`ModuleBytecode`), whose entries are this engine build's QuickJS module
  bytecode by path (`docs/web-binary-template.md`, "ModuleBytecode");
- refuses that section unless the bundle is given to `BytecodeBundles`, whose
  constructor is `unsafe` (`crates/bobcat-source/src/container.rs`);
- registers each entry at the URL its path names and loads it wherever a
  realm loads module text (entry, `import`, `import()`, worker script,
  `require`, `__LoadLepusChunk`, `lynx.loadScript`).

The engine does not:

- read a `.lynx.bundle`, source or bytecode. One given to `PageSource`,
  `ContainerSources` or `BytecodeBundles` fails as a web-bundle decode error,
  and neither container installer (`BundleInstaller`, `BytecodeBundles`)
  installs one;
- contain a model, reader, writer, verifier or converter of any bytecode
  format, its own included. The tool that turns a native bundle into a
  `.web.bundle` with label 8 is the embedder's;
- keep source text beside module bytecode. A module that cannot be read has
  no source to fall back to.

## The entry: a `.web.bundle` given to `BytecodeBundles`

The converter writes a `.web.bundle` with a label-8 section. The embedder
makes one `BytecodeBundles`, decodes the page through it and gives the same
value as `ResourcesConfig::container_installer`, so a lazy bundle the page
fetches is accepted the same way:

```rust
// SAFETY: every bundle given to `bundles` comes from our converter, which
// writes only modules this engine build's compiler produced.
let bundles = unsafe { BytecodeBundles::new() };
let page = bundles.defer(&input, bytes)?;
let config = ResourcesConfig {
    container_installer: Some(Arc::new(bundles)),
    ..ResourcesConfig::default()
};
```

`BytecodeBundles` is `Copy` and offers `container_from_bytes`,
`page_from_bytes`, `defer` and `archive_page`, each the static entry point of
the same name (`ContainerSources::from_bytes`, `PageSource::from_bytes`,
`PageSource::defer`, `ZipSource::page`) with the section accepted, and
implements `vant::registry::ContainerInstaller`. Lynx XML behaves the same
through both.

Its `# Safety` contract, in plain words: every `.web.bundle` given to the
value, as a page or as a fetched container through its installer, either has
no label-8 section or has in it only modules for which the contract of
`ModuleBytecode::from_framed` holds. Bytes fetched from a source the embedder
does not control do not meet that unless the embedder checked them. A value
given as `container_installer` is offered every container the view fetches,
so the guarantee covers every URL the page can fetch from.

## The URL of each entry and the module it needs

An entry at path `p` is registered at `script_url(container, p)`
(`bobcat_source::script_url`, the rule a manifest path uses): `<P>/<p> S`,
with `P` the container URL's path, one leading `/` of `p` stripped, `S` the
container URL's `?#` suffix, nothing appended. Each script of a Lynx card is
asked for at a URL of the container URL rule (`docs/source-architecture.md`,
"One container URL rule"), so the converter writes each script at the path
that gives that URL, and in the shape that URL's source text would have:

| Script | Path | The module |
| --- | --- | --- |
| the main-thread entry | `root.js` | imports the names in `bobcat_core::MTS_CHUNK_IMPORTS` and is evaluated for its effects |
| a Lepus chunk or section `main-thread` / `*__main-thread` | `<name>.js` | imports the `MTS_CHUNK_IMPORTS` names; the script's value is the default export |
| any other Lepus chunk | `<name>.js` | imports the `MTS_CHUNK_IMPORTS` names; the default export is a function that runs the script with the `this` its caller gives |
| a background script at manifest path `p` (`/app-service.js` for the card's own) | `p` | imports the names in `bobcat_core::BTS_CHUNK_IMPORTS`, binds each name in `BTS_CHUNK_UNDEFINED` to `undefined`; the script's value is the default export |

`<name>` is the name as the container URL rule encodes it
(`form_urlencoded`, a space as `%20`). An entry at `root.js` makes the
container a page's entry as a Lepus `root` does, and an entry at
`app-service.js` makes the BTS boot load it as a manifest `/app-service.js`
does. A Lepus chunk module is evaluated once, by the first
`__LoadLepusChunk`, which then calls its default export with `this` =
`globalThis` on every call (`packages/bobcat-element/src/main-thread-runtime.ts`).
`MTS_CHUNK_PREAMBLE` and `BTS_CHUNK_PREAMBLE` are the same imports as source
text; a test renders the lists back to them (`crates/bobcat-core/src/esm.rs`).
The engine accepts a script at the module's own top level. `bobcat-source`
puts a statement script from source text in a function nested in the module
instead (`bobcat_source::mts_entry_source` and `bts_module_source`, between
`CHUNK_SCOPE_OPEN` and `CHUNK_SCOPE_CLOSE`), so the script's own
declarations of those names shadow the imports rather than redeclare them in
the module's scope, which is a `SyntaxError` (`docs/lynx-xml-template.md`); a
converter that compiles those functions' output accepts the same scripts.
The wrapped text's last line is `//# topLevelFunctionSourceUnused`
(`quickjs_rust_bridge::TOP_LEVEL_FUNCTION_SOURCE_UNUSED`), on which the
bridge's compile of the text (`Context::compile_module_framed` included) frees
the source text of the functions at the module's top level, so the module's
bytecode carries no copy of the script's text as that nested function's
source (`crates/quickjs-rust-bridge/AGENTS.md`). A converter that compiles
the text with this engine build gets the same bytes; one that compiles it
some other way keeps that copy unless it does the same. A function the
script defines keeps its own source, for `Function.prototype.toString`,
unless the runtime that compiles the module strips sources
(`RuntimeOptions::strip_source`). Module bytecode read from this section is
read as it was written.

An entry and a source script of the same container at one URL is
`SourceError::ConflictingSection`; a path that occurs twice in the section is
an error. There is no second URL for a bare name: a converter writes one
entry per URL it wants.

**The module name.** Each module is compiled under the URL string it is
registered at, `script_url(container, p).as_str()`. The container URL is the
one the embedder decodes the page under, or, for a fetched bundle, the URL
the view fetches it by, resolved against the view's base.

**One build, one target.** The bytes are bound to one engine build: the
engine id in the frame hashes the QuickJS and shim sources, the bridge
version, the bytecode format version, pointer width and byte order, so a
wasm32 build and a 64-bit native build of the same sources have different
ids. A bundle converted for one is refused by the other.

## `ModuleBytecode`

`bobcat_core::ModuleBytecode` is `quickjs_rust_bridge::ModuleBytecode`
(`crates/quickjs-rust-bridge/src/implementation/module_bytecode.rs`). It holds
framed bytes in an `Arc<[u8]>` and is `Clone + Eq + Hash + Send + Sync`. A
converter makes one in one of two ways:

- `ModuleBytecode::compile(&Context, name, source)` compiles module source
  text with this engine and frames the result. It is the safe constructor.
- `unsafe ModuleBytecode::from_framed(framed)` checks the frame and keeps the
  bytes. Bytes shorter than the frame, framed for another engine build, with
  a length other than the recorded one, or with an empty payload are an
  `InvalidInput` error.

`framed()` returns the framed bytes, as `from_framed` takes them and as a
label-8 entry holds them.

The `# Safety` contract of `from_framed`, in plain words: the payload inside
the frame is one module in this engine build's bytecode format, as
`JS_WriteObject` writes it; every part of it that `JS_ReadObject` trusts is
well formed; and the interpreter can run its functions without a memory
error. The stack size each function records is the one exception, because
the read computes it. Bytes this build's own compiler wrote meet the
contract.

The frame is 16 bytes in front of the payload: the engine id as a
little-endian `u64`, then the payload length as a little-endian `u64`
(`frame_bytecode` and `check_frame` in `crates/quickjs-rust-bridge/src/lib.rs`).
`quickjs_rust_bridge::bytecode_engine_id()` returns the engine id of the
running build; `quickjs_rust_bridge::frame_bytecode(payload)` writes a frame
around a payload (`crates/quickjs-rust-bridge/AGENTS.md`).

An embedder may store converted bundles, for example in its own persistent
cache. After an engine change the engine id differs and the stored bundle is
refused; the embedder then converts it again.

## Threads

The section is read where the bundle is decoded:

- `page_from_bytes`, `container_from_bytes` and `archive_page` decode on the
  calling thread, inside the call (`PageSource::decode` in
  `crates/bobcat-source/src/page.rs`, `ZipSource::page_decoding` in
  `crates/bobcat-source/src/archive.rs`).
- `defer` on a `.web.bundle` reads only the section table and the label-8
  entries' paths on the calling thread (`web::scan` in
  `crates/bobcat-source/src/web/mod.rs`); the entries become modules when
  `DeferredPage::register_in_background` decodes the bundle, on the resource
  system's background path: natively a thread of the `bobcat-resources`
  runtime's blocking pool (`Resources::register_in_background` and
  `executor::blocking` in `crates/bobcat-resources/src/lib.rs`), in the
  browser the thread that owns the `Resources`, in a local task.
- A fetched container is decoded where the resource system runs
  `ContainerInstaller::install`: natively a thread of the same blocking pool
  (`prepare` run through `executor::blocking` in
  `crates/bobcat-resources/src/sources.rs`), in the browser the thread that
  owns the `Resources`, inside a local task (`wasm_bindgen_futures::spawn_local`
  in `sources.rs`).

No engine realm exists on any of these threads. The engine's realms live on
`bobcat-main` and `bobcat-workers` natively
(`crates/bobcat-core/src/main/lib.rs`,
`crates/bobcat-core/src/background/lib.rs`), and in the browser on the Lynx
main Worker and the worker-realm Worker (`crates/bobcat-wasm/AGENTS.md`). A
converter that calls `ModuleBytecode::compile` makes its own
`quickjs_rust_bridge::Runtime` and `Context` on the thread it runs on.

## Writing the fork's bytecode format

A converter that turns another format into this engine's bytecode needs the
format as data. The cargo feature `quickjs-rust-bridge/bytecode-abi`
provides it; the embedder enables it on its own dependency, since
`bobcat-core` re-exports none of it. It adds:

- `quickjs_rust_bridge::bytecode_abi` (`src/bytecode_abi.rs`):
  `format_version()` (`BC_VERSION`), `opcodes()` (indexed by opcode byte,
  short opcodes included: each `Opcode`'s name, size, stack effect and
  operand format name) and `atoms()` (indexed by atom number: each
  `BuiltinAtom`'s text and `AtomKind`). Each table is read once at run time
  from the compiled engine. The enum constants of the serialized layout are
  not exported: a writer hardcodes them with the layout and looks an opcode
  up by name.
- `RegExpCompiler`: `compile(pattern, flags)` takes the pattern as UTF-16
  code units and the flag letters and answers the engine's compiled regular
  expression bytes.

The engine id is the same with the feature on and off. The crate's
`AGENTS.md`, the paragraph on the `bytecode-abi` cargo feature, has the
details.

A `RegExpCompiler` is bound to the thread that made it, as a `Runtime` is.
QuickJS limits its stack use to 1 MiB (`JS_DEFAULT_STACK_SIZE`) below the
stack pointer where the runtime was made, so a thread that makes and uses one
needs 1 MiB of stack free below the point where `RegExpCompiler::new` ran. A
wasm embedder sets its own linker stack size; this repository's
`.cargo/config.toml` sets none for `wasm32-unknown-unknown`.

## What the engine checks

1. The refusal by default: every entry point other than `BytecodeBundles`
   refuses a `.web.bundle` with a label-8 section,
   `DecodeError::ModuleBytecodeRefused` (`crates/bobcat-source/src/web/mod.rs`).
   `PageSource::defer` refuses it when it is called, not later in the
   background.
2. The frame of each entry, in `from_framed`: engine id, recorded length,
   non-empty payload (`check_frame` in `crates/quickjs-rust-bridge/src/lib.rs`).
   A frame error refuses the container and names the entry's path.
3. The fork's read, `JS_ReadObject` with `JS_READ_OBJ_COMPUTE_STACK_SIZE`:
   it computes each function's stack size from its instructions and refuses
   a function whose size cannot be computed, and the value read must be a
   module (`qjs_read_cached_module` in
   `crates/quickjs-rust-bridge/src/shim.c`).
4. The module name at load: the name compiled into the bytes must equal the
   URL the module is loaded under, or every import and `require` of it fails
   with a `TypeError` (same function).

Nothing else is checked. `bobcat-source` does not read a module, so it
checks neither its name nor its imports when it decodes the bundle.

## The shipped embedders

`bobcat-cli` (`crates/bobcat-cli/src/cli/page.rs`,
`crates/bobcat-cli/src/server/capture.rs`) and `bobcat-wasm`
(`crates/bobcat-wasm/src/browser.rs`) decode the page through the static
`PageSource::defer` and `ZipSource::page` entry points and install
`BundleInstaller` as the container installer, so they refuse a bundle with a
label-8 section.
