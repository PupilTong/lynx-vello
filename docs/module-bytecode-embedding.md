# Supplying module bytecode from an embedder crate

This page is for someone who builds an embedder crate outside this
repository, over `bobcat-core`, `bobcat-resources` and `bobcat-source`, and
needs the engine to run JavaScript it cannot read itself: for example a
`.lynx.bundle` whose script sections are another engine's bytecode. It lists
what the engine offers and where each item lives, and links to the sections
that describe each one in full.

## What the engine does and does not do

The engine:

- parses the container (`crates/bobcat-source/src/native/decode.rs`,
  `native::decode_container`), finds each script section that is not source
  text, and hands over its payload as the container stores it;
- decides the URL each script is registered under and the role it has there
  (`crates/bobcat-source/src/container.rs`, `encoded_targets` and `Role`);
- states the module shape that URL needs, as a `ModuleShape`
  (`crates/bobcat-source/src/script_decoder.rs`);
- loads a module the embedder vouches for, wherever a realm loads module
  text (entry, `import`, `import()`, worker script, `require`).

The engine contains no model, reader, writer, verifier or converter of any
bytecode format, its own included. An embedder that needs one implements it
in its own crate.

## `ModuleBytecode`

`bobcat_core::ModuleBytecode` is `quickjs_rust_bridge::ModuleBytecode`
(`crates/bobcat-core/src/lib.rs`,
`crates/quickjs-rust-bridge/src/implementation/module_bytecode.rs`). It holds
framed bytes in an `Arc<[u8]>` and is `Clone + Eq + Hash + Send + Sync`.

| Method | What it does |
| --- | --- |
| `unsafe fn from_framed(framed)` | Checks the frame and keeps the bytes. Bytes shorter than the frame, framed for another engine build, with a length other than the recorded one, or with an empty payload are an `InvalidInput` error. |
| `fn compile(&Context, name, source)` | Compiles module source text with this engine and frames the result. It is the safe constructor. |
| `fn framed(&self) -> &[u8]` | The framed bytes, as `from_framed` takes them. |

The `# Safety` contract of `from_framed`, in plain words: the payload inside
the frame is one module in this engine build's bytecode format, as
`JS_WriteObject` writes it; every part of it that `JS_ReadObject` trusts is
well formed; and the interpreter can run its functions without a memory
error. The stack size each function records is the one exception, because
the read computes it. Bytes this build's own compiler wrote meet the
contract. Whoever calls `from_framed` takes responsibility for the rest.

The frame is 16 bytes in front of the payload: the engine id as a
little-endian `u64`, then the payload length as a little-endian `u64`
(`frame_bytecode` and `check_frame` in `crates/quickjs-rust-bridge/src/lib.rs`).
`quickjs_rust_bridge::bytecode_engine_id()` returns the engine id of the
running build; `quickjs_rust_bridge::frame_bytecode(payload)` writes a frame
around a payload. The id hashes the QuickJS and shim sources, the bridge
version, the bytecode format version, pointer width and byte order
(`crates/quickjs-rust-bridge/AGENTS.md`).

An embedder may store `framed()` bytes, for example in its own persistent
cache, and give them to `from_framed` later. After an engine change the
engine id differs, and `from_framed` refuses the stored bytes with an error;
the embedder then produces them again.

`bobcat_core::NativeModuleEsm` (`crates/bobcat-core/src/native_module.rs`)
carries the same type in its `module` field, so a native module's ES module
is supplied the same way.

The trust boundary is described in `docs/resource-cache-design.md`,
"Registered module bytecode", and in `crates/quickjs-rust-bridge/AGENTS.md`.

## Three levels of entry

| Level | Function or trait | File | When an embedder uses it |
| --- | --- | --- | --- |
| By URL | `Resources::register_module_bytecode(url, module)`; `Registrar::register_module_bytecode` and the `Register` trait's method of the same name | `crates/bobcat-resources/src/lib.rs`, `crates/vant/src/registry.rs` | It already knows the URL a realm will request, for example a module it compiled ahead of time or read from its own cache. |
| Per script section | the `ScriptDecoder` trait, given to `BundleDecoder::with_scripts` | `crates/bobcat-source/src/script_decoder.rs`, `crates/bobcat-source/src/container.rs` | It accepts Lynx containers (`.lynx.bundle`) whose script sections are not source text, and lets the engine decide URLs and shapes. |
| Per container | `vant::registry::ContainerInstaller`, set as `ResourcesConfig::container_installer` | `crates/vant/src/registry.rs`, `crates/bobcat-resources/src/lib.rs` | It accepts fetched containers of a format `bobcat-source` does not parse, and registers their parts itself through the `Registrar` it is given. |

A `BundleDecoder` is itself a `ContainerInstaller`. An embedder that uses the
second level gives a clone of the same `BundleDecoder` as its installer, so a
page and a fetched lazy bundle are decoded alike:

```rust
let bundles = BundleDecoder::new().with_scripts(Arc::new(MyDecoder));
let page = bundles.defer(&input, bytes)?;
let config = ResourcesConfig {
    container_installer: Some(Arc::new(bundles.clone())),
    ..ResourcesConfig::default()
};
```

`BundleDecoder` offers `container_from_bytes`, `container_from_native_bundle`,
`page_from_bytes`, `page_from_native_bundle`, `defer` and `archive_page`
(`docs/source-architecture.md`, "Script sections that are not source text").

## `ScriptDecoder`

```rust
pub trait ScriptDecoder: fmt::Debug + Send + Sync + 'static {
    fn decode(&self, script: &EncodedScript<'_>) -> Result<DecodedScript, String>;
}
```

`EncodedScript`, `ModuleShape`, `Completion` and `SectionKind` are
`#[non_exhaustive]`: an embedder reads an `EncodedScript` and a `ModuleShape`
and cannot construct either, and a `match` on `Completion` or `SectionKind`
needs a wildcard arm (one that returns `Err` is the safe choice).

`EncodedScript` has these fields:

| Field | Meaning |
| --- | --- |
| `section` | the `SectionKind`: `RootLepus`, `LepusChunk`, `JsBytecode` or `CustomSection` |
| `name` | `root` for `ROOT_LEPUS`; the chunk name, the file path or the custom section name otherwise |
| `bytes` | the payload as the container stores it after its `u64` length |
| `module` | the `ModuleShape` a `Module` answer must have |

`ModuleShape` has these fields. Each one is a requirement on a
`DecodedScript::Module` answer:

| Field | A `Module` answer must |
| --- | --- |
| `name` | be compiled under this name, which is the URL the script is registered under |
| `imports` | import, from each specifier, the names listed for it and bind them |
| `undefined_names` | bind each of these names to `undefined` |
| `completion` | `Discard`: discard the script's completion value; `DefaultExport`: export the completion value as the default export; `ExportScript`: export as default a function that runs the script with the `this` its caller gives |

Which shape each section and URL gets is the per-role table in
`docs/source-architecture.md`, "Script sections that are not source text".
The import lists are `bobcat_core::MTS_CHUNK_IMPORTS`,
`bobcat_core::BTS_CHUNK_IMPORTS` and `bobcat_core::BTS_CHUNK_UNDEFINED`.

The two answers:

- `DecodedScript::Source(String)`: the script's source text. The engine
  ignores `module` and wraps the text itself, as it wraps a source section of
  the same role (`Role::source` in `crates/bobcat-source/src/container.rs`).
- `DecodedScript::Module(ModuleBytecode)`: a finished module of the shape
  above, registered as module bytecode at that URL.

An `Err(reason)` refuses the whole container as
`SourceError::DecodeScript { input, section, kind, reason }`
(`crates/bobcat-source/src/page.rs`); nothing of the container is registered.

`decode` is called once per pair of section and target URL. A section that is
both a chunk and the explicit native entry is offered twice, once at its own
URL with its own shape and once at `root.js` with the entry's shape. The
engine keeps no cache of answers: each time a container is constructed from
bytes, every section is offered again, also when the same bytes were decoded
before. Only native containers reach a decoder; a `.web.bundle` and Lynx XML
never do.

## Threads

`ScriptDecoder` and `ContainerInstaller` are both
`fmt::Debug + Send + Sync + 'static`, because the engine calls them on
different threads:

- A native-bundle page given to `BundleDecoder::defer`, `page_from_bytes`,
  `page_from_native_bundle` or `archive_page` is decoded on the calling
  thread, inside that call (`PageSource::defer_decoding`,
  `PageSource::decode` in `crates/bobcat-source/src/page.rs`;
  `ZipSource::page_decoding` in `crates/bobcat-source/src/archive.rs`). A
  `.web.bundle` page is decoded later on the resource system's background
  path, without a decoder.
- A fetched container is decoded where the resource system runs
  `ContainerInstaller::install`. Natively that is a thread of the
  `bobcat-resources` runtime's blocking pool (`prepare` run through
  `executor::blocking` in `crates/bobcat-resources/src/sources.rs`; the pool
  in `crates/bobcat-resources/src/executor.rs`). In the browser it is the
  thread that owns the `Resources`, the Render Worker in `bobcat-wasm`,
  inside a local task (`wasm_bindgen_futures::spawn_local(run(..))` in
  `sources.rs`); a slow decode there delays that thread's other work.

No engine realm exists on any of these threads. The engine's realms live on
`bobcat-main` and `bobcat-workers` natively
(`crates/bobcat-core/src/main/lib.rs`,
`crates/bobcat-core/src/background/lib.rs`), and in the browser on the Lynx
main Worker and the worker-realm Worker (`crates/bobcat-wasm/AGENTS.md`). A
decoder that calls `ModuleBytecode::compile` makes its own
`quickjs_rust_bridge::Runtime` and `Context` on the thread it runs on.

## Writing the fork's bytecode format

A decoder that converts another format into this engine's bytecode needs the
format as data. The cargo feature `quickjs-rust-bridge/bytecode-abi`
provides it; the embedder enables it on its own dependency, since
`bobcat-core` re-exports none of it. It adds the `bytecode_abi` module (the
format version, the opcode table and the built-in atom table, read at run time
from the compiled engine) and `RegExpCompiler`
(`crates/quickjs-rust-bridge/AGENTS.md`, the paragraph on the `bytecode-abi`
cargo feature).

A `RegExpCompiler` is bound to the thread that made it, as a `Runtime` is.
QuickJS limits its stack use to 1 MiB (`JS_DEFAULT_STACK_SIZE`) below the
stack pointer where the runtime was made, so a thread that makes and uses one
needs 1 MiB of stack free below the point where `RegExpCompiler::new` ran.

A wasm embedder sets its own linker stack size. This repository's
`.cargo/config.toml` sets, for `wasm32-unknown-unknown`, target features and
the link arguments `--shared-memory`, `--initial-memory=134217728`,
`--max-memory=1073741824`, `--import-memory` and the `__heap_base`,
`__data_end` and TLS exports; it sets no stack size.

## What the engine checks

For a `ModuleBytecode`, the engine checks exactly three things:

1. The frame, in `from_framed`: engine id, recorded length, non-empty
   payload (`check_frame` in `crates/quickjs-rust-bridge/src/lib.rs`).
2. The fork's read, `JS_ReadObject` with `JS_READ_OBJ_COMPUTE_STACK_SIZE`:
   it computes each function's stack size from its instructions and refuses
   a function whose size cannot be computed, and the value read must be a
   module (`qjs_read_cached_module` in
   `crates/quickjs-rust-bridge/src/shim.c`).
3. The module name at load: the name compiled into the bytes must equal the
   name the module is loaded under, or every import and `require` of it fails
   with a `TypeError` (same function).

Nothing else is checked. `bobcat-source` does not read a `Module` answer, so
it does not check the module name or the shape at decode time.

## The shipped embedders take no decoder

`bobcat-cli` and `bobcat-wasm` accept no script decoder: no parameter,
feature or trait injects one. Each constructs `BundleDecoder::new()` in one
place and routes the page, the archive page and the container installer
through that value:

- the `bobcat` CLI: `Program::from_bytes` in
  `crates/bobcat-cli/src/cli/page.rs`, kept in the `bundles` field;
- `bobcat-server`: `run_capture_worker` in
  `crates/bobcat-cli/src/server/capture.rs`, once per capture thread, passed
  to `capture_page`, `prepare_source` and `resources_config`;
- the browser: `BobcatRenderer::create` in `crates/bobcat-wasm/src/browser.rs`,
  kept in the `bundles` field.

An embedder crate that needs a decoder follows the same layout with
`BundleDecoder::new().with_scripts(..)` in that one place.
