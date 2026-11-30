# Link-time optimization

Two build modes, chosen by the Cargo profile (user decision, 2026-11-30):

| Profile | Rust | QuickJS's C objects |
| --- | --- | --- |
| `release`, and `bench`, which inherits it | fat LTO | full-LTO bitcode, optimized with the Rust code |
| `dev`, and `test`, which inherits it | no LTO between crates | machine code |

Build scripts and proc macros are linked without LTO in every profile.

## How it works

- The root `Cargo.toml` sets `lto = "fat"` and
  `rustflags = ["-Clinker-plugin-lto"]` in `[profile.release]`. rustc merges
  the Rust crates (and std) into one module, and writes it as full-LTO bitcode
  for the linker. `[profile.release.build-override]` sets the flags back to
  none. Profile `rustflags` is the unstable Cargo feature `profile-rustflags`,
  which the pinned nightly has. A `rustflags` entry in `.cargo/config.toml`
  would apply to the dev profile too.
- `quickjs-rust-bridge`'s `build.rs` adds `-flto=full` when Cargo's `PROFILE`
  is `release` (it is for `bench` as well). Cargo does not show a build script
  the profile's `rustflags`. C and Rust must both be full LTO: the linker does
  not inline between a full-LTO and a ThinLTO module.
- `bobcat-core`'s build script links its own copy of the bridge. Its
  `[build-dependencies]` entry turns on the bridge's `build-script` feature,
  which keeps the C objects machine code. The feature resolver keeps build
  dependencies apart, so the copy in the final program does not get it.
- With a C compiler other than Clang, `build.rs` prints a warning and QuickJS
  stays machine code. The Rust half is still fat LTO.

## Requirements

- **Clang's LLVM must not be newer than rustc's** (`rustc -vV`). The linker
  that reads the C bitcode comes from the Rust toolchain, and LLVM reads
  bitcode of its own version or an older one. A newer Clang fails at the link.
- **The linker must be LLD.**
  - macOS: `.cargo/config.toml` makes `.cargo/macos-linker.sh` the linker of
    both macOS targets. A link without plugin LTO goes to `cc` unchanged. For
    one with it, the script has `cc` use the Rust toolchain's `ld64.lld`,
    because Apple's `ld` cannot read LLVM 22 bitcode. It replaces the
    `-plugin-opt` arguments, which rustc passes on every target and `ld64.lld`
    rejects. It also passes `-u _rust_eh_personality`: the precompiled
    `compiler_builtins` names that symbol, and without `-u` its definition is
    gone by the time the object that needs it is loaded.
  - x86-64 Linux: rustc's default linker is already its own LLD.
  - Wasm: rustc's default linker is `wasm-ld`.
  - Any other target needs LLD set as its linker, or its release link fails on
    bitcode objects. No other target is set up.
- **Two more rules on macOS**, both in `build.rs`:
  - `-fno-stack-check`: Apple's Clang marks functions with a stack probe
    (`__chkstk_darwin`) that the LLVM in the Rust toolchain cannot compile, and
    the link aborts with `Unsupported stack probing method`.
  - The archiver is the Rust toolchain's `llvm-ar` (the `llvm-tools-preview`
    component in `rust-toolchain.toml`). Given LLVM 22 bitcode, Apple's `ar s`
    prints a warning, leaves the archive with no members and exits with
    success, so the first error is an undefined `qjs_*` symbol.
- **`MACOSX_DEPLOYMENT_TARGET = "11.0"`** in `.cargo/config.toml`, the version
  rustc uses on arm64, is for C and Rust alike. Without it cc-rs compiles C for
  the SDK's version. It applies to every profile, and raises x86-64 macOS from
  rustc's default of 10.12.

## Wasm

- **`bobcat-wasm`'s library target is `cdylib` alone.** Cargo runs LTO only
  when every crate type of a target supports it. With `rlib` beside `cdylib`
  it passes no `-C lto` and reports nothing, so until this change the package
  was built without LTO although the profile asked for ThinLTO.
- **ThinLTO in the linker does not work here.** `wasm-ld`'s ThinLTO import
  copies a source module's `wasm.custom_sections` metadata with each import
  (LLVM bug 38184). rustc's own ThinLTO removes that metadata; `wasm-ld` does
  not. `__wasm_bindgen_unstable` is then duplicated, and wasm-bindgen fails
  with `duplicate string enums`. Full LTO links each module once. Setting
  `CARGO_PROFILE_RELEASE_LTO=thin` for a wasm build brings the failure back.

## What it costs and gains

Measured on 2026-11-30 on one 10-core arm64 Mac with `nightly-2026-11-24`
(LLVM 23.1.6) and Homebrew Clang 22.1.3. Each build ran once and other load was
not ruled out, so times and memory are approximate. Memory is the peak of the
largest single process.

`bobcat`, native:

| | Rust ThinLTO (before) | Rust fat LTO | Fat LTO with QuickJS |
| --- | --- | --- | --- |
| Full build | 147 s | 219 s | 287 s |
| Rebuild after touching `bobcat-cli` | 48 s | 125 s | 180 s |
| Memory | 2.61 GB | 4.54 GB | 4.87 GB |
| Stripped size, bytes | 24,753,928 | 22,313,144 | 22,569,176 |

The wasm package, after `wasm-opt -Oz` and then after `gzip -9`, in bytes. The
Cargo time is without wasm-bindgen and `wasm-opt`:

| | Cargo | Size | Gzipped |
| --- | --- | --- | --- |
| No LTO (before, see "Wasm") | 114 s | 12,449,511 | 4,737,418 |
| Rust ThinLTO | 116 s | 14,042,089 | 5,038,280 |
| Rust fat LTO | 164 s | 13,316,991 | 4,787,824 |
| Fat LTO with QuickJS (now) | 205 s | 13,827,915 | 4,900,314 |

With Apple's Clang, relinking one bench binary with `-j1` peaked at 2.4 GB
(`terminus` `css`) to 4.1 GB (`bobcat-core` `script_boundary`), four of the 23
binaries measured. Links run in parallel up to Cargo's job count, so a machine
with many cores and little memory may need a lower `-j`.

`cargo codspeed build -m memory` takes more. On the same Mac, a build of
`paint` and `script_boundary` peaked at 17.7 GiB over all its processes, with
two links running: their linkers held 9.0 and 6.8 GiB, and their rustc
processes 1.9 GiB together. CI's memory benchmark job therefore builds with
`-j1`. Linux was not measured.

Speed, as instructions retired and cycles:

- Rust fat LTO against ThinLTO: `seldon`'s `flexbox` −1.4% and −1.9%,
  `terminus`'s `css` −1.2% and −1.2%. Neither was measured with QuickJS in the
  LTO.
- Native fat LTO with QuickJS against ThinLTO without it: `js_execution` +0.6%
  and +1.5%, `host_calls` −2.2% and +4.1%. Single `host_calls` cases moved by up
  to 15% in cycles, so this shows no speedup, and does not establish a slowdown.
- On wasm, in a small module with the same cases run in Node, time against
  ThinLTO without QuickJS: `host_calls` −3.6%, `js_execution` +0.7%.
- No frame time of a whole app was measured.

Calls are inlined in both directions: in `bobcat`, direct calls to the
`qjs_rust_*` hooks fell from 410 to about 200. Most of these calls are rare:
QuickJS's arena allocator calls `qjs_rust_malloc` only for an arena or a large
block, and the interpreter loop is all C.
