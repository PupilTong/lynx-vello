# crates/quickjs-rust-bridge

Part of the agent guide; the root [AGENTS.md](../../AGENTS.md) holds the
mission, the standards and dependency policies, the workspace map, the
toolchain and testing. Read this file before reading or changing code under
`crates/quickjs-rust-bridge`. Paths in backticks are relative to the repository root.

An owner-thread-bound safe Rust wrapper around the pinned `vendor/quickjs`
submodule. It exposes QuickJS's two objects as two types: a `Runtime` (heap,
atom table, job queue, execution limits, registered module source) and the
`Context` realms created on it, as many as the host wants, all on the owning
thread. Realms share what the runtime owns and nothing else — a `Value` never
crosses between them, one registered module source compiles into a separate
instance per realm, native host modules are installed per realm under one
runtime-wide specifier namespace, and a *failure* belongs to a realm even
though the queue it came out of does not: a pending-job drain names the realm
it reports for, runs every queued job whichever realm queued it, and reports
only that realm's unhandled rejections. A sibling's stays queued for the
sibling's own next drain and is freed with that realm; a caller that has
reported one realm's failure can drop what that realm still has queued, since
one throw rejects a module's evaluation promise and everything awaiting it.

A runtime's collector starts on QuickJS's own schedule: an object allocation
that would take the heap past a threshold collects, and the threshold, 256
KiB at first, is set to 1.5 times the heap after each such collection.
`RuntimeOptions::gc_threshold` sets the first threshold instead and
`Runtime::set_gc_threshold` sets it at any time (`JS_SetGCThreshold`);
`Runtime::run_gc` collects and leaves the threshold as it was.

It owns the QuickJS C build and the narrow unsafe FFI shim, realm/value
lifetime and affinity checks, exact ECMAScript string conversion, exception
sanitization, pending-job pump, synchronous preloaded source/native-module
loader, loaded-module namespace access, and module-evaluation Promise state,
and one root-module load (`Context::load_module`): QuickJS's `JS_LoadModule`
of one name with the name as its own base, which evaluates a graph whose
sources the realm has under the call and otherwise defers the load as an
`import()` does, answering the promise the load settles.
It also owns one synchronous load-and-compile entry, which is what a realm's
`require` is written over: `register_synchronous_loader` exports a
`loadModuleSync(url, parameters)` on a native module, backed by a host `FnMut`
that answers one URL at a time. The bridge holds only the mechanism — it
resolves nothing, caches nothing, and stays ignorant of URLs and media types,
which of CommonJS, JSON and an ES module a source is read as being the host's
answer beside the response URL and the text, or, where the host declines to
say, QuickJS's own syntax detection over that text. What it does own is the
order: the response URL is copied and the text compiled (under that URL, in a
wrapper of the caller's parameter list), JSON-parsed, or copied into the
realm's own source table and compiled as a module *before* anything of the
file is evaluated, which is the first point author code can run and so the
first point another load can reach the host. What the host callback answers
is parked on the realm and lent to the shim until the shim releases it
(`QjsRequireRelease`): a module's text and bytecode once they are copied into
the source table, a CommonJS or JSON file's once it is compiled or parsed, in
every case before anything of the file runs. The release drops the parked
text, module bytecode and cached bytes, so the realm keeps none of them while
the file runs. A module is linked during that compile, so the imports it
pulls in are loaded — each through the same host callback, each answer
released once it is copied — before its own evaluation starts. A module
whose evaluation throws fails the load with that throw and leaves no
rejection behind: QuickJS runs every module body as an async function, so
the throw rejects that body's promise, each failing module's on the path
and the evaluation promise, and the shim forgets every rejection the
evaluation recorded with the thrown value (`qjs_rejections_forget_since`),
so a caller that catches it has handled it.
A realm keeps its copy of a module's text, whether `complete_module` or a
synchronous load put it there, only until it has made the module: a realm
compiles a source once, so the shim frees the text then, and a flag, not the
text, says the source was answered. The text stays while the compile can
still fail, a failed read of cached bytecode included, since such a read
falls back to the text. A source the runtime registered keeps its text for
every realm that compiles it. Of the text, the compiled module keeps what
QuickJS keeps per function: each function's own source, which
`Function.prototype.toString` returns and `JS_WriteObject` writes into the
bytecode, unless the runtime strips sources (`RuntimeOptions::strip_source`).

**A text whose last line is `TOP_LEVEL_FUNCTION_SOURCE_UNUSED` keeps no
source for its top-level functions.** A writer that wraps a script in a
function of its own, to give the script a scope, ends the text with a line
that is exactly `TOP_LEVEL_FUNCTION_SOURCE_UNUSED`
(`//# topLevelFunctionSourceUnused`), as `bobcat-source` does for every card
body it wraps: that function's source would be a second copy of the whole
script that no script reads. It is a line comment, so it changes nothing for
any other engine, and neither the JavaScript grammar nor QuickJS's parser is
touched. The shim reads it
(`qjs_top_level_source_unused`, `shim.c`) after every compile of host text —
a module completed or registered as text, whether compiled, captured or the
text a failed cached read falls back to; a module a synchronous load
compiles; `compile_module_bytecode`; and `Context::evaluate` — and on a text
whose last line it is calls the fork's `JS_StripTopLevelFunctionSource`
(`vendor/quickjs/quickjs.h`) on the result before anything evaluates it,
captures it or writes it with `JS_WriteObject`. That call frees the source
text of every function whose bytecode is in the constant pool of the
compile's top-level function: the functions, arrows and class constructors
and methods no other function encloses. They read as `JS_STRIP_SOURCE`
functions do (`Function.prototype.toString` gives the native-code form) and
every function nested in them keeps its source. A comment elsewhere in the
text, a last line that differs by one character, and a trailing line end
after it do nothing. The `CommonJS` wrapper a synchronous load compiles
(`qjs_require_compile`) is the shim's own, so its top-level functions' source
— the wrapper's, and any function a file that closes the wrapper early
defines beside it — is freed always, with no comment in the file.
Bytecode read back from a cache was written stripped; an embedder's module
bytecode (`ModuleCode::Bytecode`) is read as it was written. The comment's
one spelling is `build.rs`'s `TOP_LEVEL_FUNCTION_SOURCE_UNUSED`, which the
build script passes to the shim's C build as a define and to the crate as the
environment variable `lib.rs` exports it from; `bobcat-core` re-exports it.
JavaScript-level `eval`, `Function` and `ShadowRealm.prototype.evaluate` do
not read it. Nothing ties it to the `devtools` feature: `bobcat-core`'s
devtools (`crates/bobcat-core/src/devtools`) serves the `Runtime`, `DOM`,
`CSS`, `Overlay` and `Target` domains, has no `Debugger` domain, and
describes a function by its `name` (`runtime/remote.rs`), never by its
source. `tests/top_level_source.rs` covers it.

**Bytecode of host-loaded scripts goes out and comes back in**
(`docs/resource-cache-design.md`, "PR2"). The bridge compiles in two places
for text a host fetched — a realm-local module when it is first linked, and a
synchronous load — and each can keep the bytecode of its compile or read
bytecode instead of compiling. `Context::complete_module_with(name, url,
text, ModuleCode)` is `complete_module` with the choice: `Compile` (what
`complete_module` does), `Capture` (compile, and queue the bytecode for
`Context::take_compiled`), `Cached(bytes)` (read the bytes; if they are not
this module, compile the text and capture), `Bytecode(&ModuleBytecode)` (read
the module's bytes and nothing else: the module has no text, and bytes
`JS_ReadObject` refuses, a value that is not a module, or a module compiled
under another name fail every import of the name with a
`TypeError` naming it — the shim marks such a source `strict` and keeps the
refusal as its error — rather than falling back). A strict source's bytes are
read with the fork's `JS_READ_OBJ_COMPUTE_STACK_SIZE`, which computes every
function's stack size from its instructions instead of taking the one the
bytes record, and refuses the read when that computation fails; a `Cached`
read and the runtime's own `register_module_bytecode` read as they always
have. `Context::compile_module_framed` is `compile_module_bytecode` with the
frame added (`frame_bytecode`, public for a writer outside the crate), which
is what `Cached` and `Bytecode` read, and `is_framed_bytecode` is the frame
check alone. `Bytecode` takes a `ModuleBytecode` (below) and not bytes, so no
safe caller hands the trusting read bytes nobody vouched for. The
synchronous loader's counterpart is `register_synchronous_loader_with_code`,
whose host callback is also told the wrapper's parameter list and answers a
`RequiredCode { source, cached, capture }`; JSON is never read from bytecode
nor captured. A
`Compiled { kind, name, bytecode }` names what the compile baked in: a
module's name, or a CommonJS wrapper's response URL with its parameter list
(`CompiledKind::CommonJs`). The bytes are the bridge's own framing — its
`bytecode_engine_id()` and the payload length ahead of `JS_WriteObject`'s
output — and a caller stores and returns them whole. What the rules are:

- **A read never fails a load**, except a `Bytecode` completion's, which has
  no text to fall back to. Bytes with another engine id or length, bytes
  `JS_ReadObject` rejects, a value of the wrong kind, and a module read under
  another name all fall back to the text with capture on, leaving no pending
  exception. An import that cannot be loaded is not such a failure: the read
  module's import list is the text's own, so it fails exactly as the text
  does.
- **The frame is a guard, not a checksum.** `JS_ReadObject` trusts its input:
  it reads what another build wrote as if this one had. The frame turns away
  truncated bytes and another build's before any read; bytes damaged in place
  are the caller's to detect (`vant`'s stored entries carry a CRC-64). A read
  that does fail part-way through a module leaves nothing behind: the fork's
  `JS_ReadModule` releases both of the module's references on failure, which
  frees it and takes it off the realm's loaded-module list, and a module that
  was read whole and then refused is released the same way
  (`qjs_drop_read_module`).
- **A capture is the bytes of an unlinked module** whether the compile was
  linked or not (`JS_WriteObject` writes names, never resolutions), so one
  capture serves an `import` and a `require` alike. `import.meta.url` is set
  after the compile or the read and is no part of the bytes.
- `bytecode_engine_id()` hashes a build-time digest of the QuickJS and shim
  sources (`build.rs`, `QJS_ENGINE_SOURCES_DIGEST`), the crate version,
  `BC_VERSION` as a scratch `JS_WriteObject` reports it, pointer width and
  byte order. Whether a runtime strips source text is not in it:
  `Context::strips_source` reports that, and a caller that caches keys on it.

**Module bytecode an embedder vouches for is `ModuleBytecode`**
(`src/implementation/module_bytecode.rs`): framed bytes in an `Arc<[u8]>`,
`Clone + Eq + Hash + Send + Sync`, whose `Debug` prints only the length. The
engine does not check what is inside the frame; whoever makes one takes
responsibility for it. There are two constructors:

- `unsafe fn ModuleBytecode::from_framed(bytes)` checks the frame alone and
  refuses, with an `InvalidInput` error, bytes shorter than the frame, bytes
  framed for another engine build and bytes whose length differs from the
  length the frame records: a stale build's bytes are an error, never
  undefined behaviour. Its `# Safety` contract is the payload's: one module in
  this build's bytecode format, structurally valid in every respect
  `JS_ReadObject` trusts, whose functions the interpreter can run without a
  memory error; stack sizes are excepted, since the read computes them. Bytes
  this build's compiler wrote satisfy it.
- `ModuleBytecode::compile(&Context, name, source)` is the safe one: it
  compiles module source text with this engine (`compile_module_framed`).

A realm reads one wherever it reads module text. `Context::complete_module_bytecode(name,
url, &ModuleBytecode)` completes a realm-local module as `complete_module`
does, through the `Bytecode` strict source above, with no text; a synchronous
load answers `RequiredSource { body: RequiredBody::ModuleBytecode(..), .. }`
instead of `RequiredBody::Text(Arc<str>)`, and the load is a module's whatever its
`kind` says, for a `loadModuleSync` and for an import linked inside one
(`QJS_REQUIRED_MODULE_BYTECODE`, `qjs_complete_required`). The response URL is
its `import.meta.url`; the module name compiled into the bytes must be the
name it is completed under (an import's normalized name, a `require`'s
requested URL), and a module with another inner name fails every import and
`require` of it with the strict source's `TypeError`. Module bytecode is never
captured, and a synchronous load answering it ignores the `cached` bytes and
the `capture` flag its `RequiredCode` carries.

**The `bytecode-abi` cargo feature exports what an external writer of
bytecode cannot get elsewhere**, and nothing more: no reader, writer,
verifier or converter of bytecode is in this crate, with or without it, and
`bobcat-core` re-exports none of it (an embedder enables
`quickjs-rust-bridge/bytecode-abi` itself). It adds two things:

- `quickjs_rust_bridge::bytecode_abi` (`src/bytecode_abi.rs`): the pinned
  fork's format as data, read at run time from the compiled engine itself:
  `format_version()` (`BC_VERSION`), `opcodes()` (the opcode table of the
  final bytecode, indexed by opcode byte, short opcodes included: each
  opcode's name, size, stack effect and operand format name) and `atoms()`
  (the built-in atoms, indexed by atom number from the null atom: each
  atom's text and kind). With the feature `build.rs` compiles the
  checked-in `src/bytecode_abi.c` in place of `quickjs.c`; it includes
  `quickjs.c` and answers the engine's own `opcode_info` (through
  `short_opcode_info`), the names from `quickjs-opcode.h` expanded as
  `enum OPCodeEnum` and `enum OPCodeFormat` expand it, `js_atom_init`, and
  each atom's kind from a new runtime's atom table (`JS_AtomGetKind`).
  Each Rust table is built once, so there is no copy of the engine's data
  to keep equal to it. The enum constants of the serialized layout (tags,
  closure and variable kinds, flags, limits) are not exported: a writer
  hardcodes them with the layout it already hardcodes, and looks an opcode
  up by name. Without the feature the C build is the same five sources,
  and the engine id (`bytecode_engine_id`) is the same either way.
- `RegExpCompiler` (`src/implementation/regexp_compiler.rs`): the engine's
  own regular expression compiler (`JS_CompileRegExp`), on a runtime of its
  own with one realm made by `JS_NewContextRaw`, bound to the thread that
  made it as a `Runtime` is. `compile(pattern, flags)` takes the pattern as
  UTF-16 code units (an unpaired surrogate compiles differently from
  U+FFFD) and the flag letters, answers the compiler's bytes, and refuses
  an invalid pattern or invalid flags with `ErrorKind::Syntax`. It keeps no
  cache. QuickJS limits its stack use to the runtime's stack size below the
  stack pointer where the runtime was made, `JS_DEFAULT_STACK_SIZE`, 1 MiB
  (`vendor/quickjs/quickjs.h`; `JS_NewRuntime` in `quickjs.c` sets it and
  the stack top), checked by `lre_check_stack_overflow`
  during a compile: a thread that makes and uses one needs that much stack
  free below the point where `RegExpCompiler::new` ran.

`bytecode_engine_id()` is the value an external writer records with tables
or cached bytes it derived from this build, to detect another engine build.
It is the same with the feature on and off: `build.rs` hands
`export_engine_sources_digest` the same files either way.

A runtime can also reserve module-name prefixes
(`Runtime::reserve_module_prefix`), which checks a name at two places. The
loader looks a name up in the realm's own sources, the runtime's registered
sources, the pending loads and the realm's native modules; a reserved name
found in none of them fails the import in that realm with a `ReferenceError`
instead of becoming a module request or a call of the synchronous loader.
`loadModuleSync` makes the same check itself, after its lookup of a module the
realm already has an instance of, because a top-level `require` does not pass
through the loader. Which prefixes are reserved is the host's choice.

Every heap allocation made by the C shim or the five compiled QuickJS C
translation units is redirected through a private C ABI into Rust's global
allocator; a fixed aligned prefix supplies the size required for matching
`realloc`/`free` and QuickJS memory accounting. QuickJS's `snprintf` and
`vsnprintf` calls are likewise redirected to a crate-private wrapper around the
pinned, allocator-free `nanoprintf` header, so native and Wasm builds share one
integer/string formatter without importing libc `stdio`, `FILE`, locale, or
another heap. All targets compile the C sources against the same crate-private
`stdlib`/`stdio`/`inttypes`/`string`/`math` declaration facade: host allocation
and the audited C gaps route to Rust, stack and basic memory operations remain
compiler builtins, and the bridge-unexposed `FILE`/standard-stream diagnostic
API is compiled out rather than modelled as a platform ABI.

In the `release` and `bench` profiles `build.rs` compiles the C sources to
full-LTO bitcode, which the linker optimizes together with the Rust code. The
`build-script` feature keeps them machine code for a copy that is linked into a
build script, as `bobcat-core`'s is: a crate with this one in its
`[build-dependencies]` must turn it on. `docs/lto.md` has the rules and what
fails without them.

The realm deliberately does not install JavaScript shared-memory primitives:
both `Atomics` and `SharedArrayBuffer` are absent, while ordinary
`ArrayBuffer`, typed arrays, and `DataView` remain available. This does not
disable Rust-side atomics used for interruption or host synchronization.
Because QuickJS formerly coupled its process-global class-ID mutex to the same
feature, the bridge allocates its three class IDs (host-function owner,
`ShadowRealm` instance, realm link) in one Rust `OnceLock` initializer and
registers them separately in each runtime, preserving concurrent native realm
creation.

A realm can also carry the TC39 **`ShadowRealm`** built-in
(`Context::install_shadow_realm`), implemented in the shim over public QuickJS
API only. `new ShadowRealm()` makes a fresh child context on the same runtime
and hands it, synchronously, to the host's hook (HostInitializeShadowRealm) as
a `Context` of its own: the host owns every child, installs whatever it should
have, and keeps it for as long as it should live; an `Err` from the hook is a
`TypeError` in the parent. `evaluate` is the child's own `%eval%` called
indirectly (a fresh lexical environment per call, after a compile-only parse
so a parse failure is a `SyntaxError` and anything thrown a `TypeError`), and
`importValue` is the child's own module load, deferred through the child's
loader like any import of its. Values cross only as primitives and wrapped
functions; every boundary error is a fresh `TypeError` of the realm whose code
reached the boundary, carrying the original's `message` only when it is an
`Error` with a string data property, and an interrupt stays uncatchable on the
far side. JavaScript holds a child only through a C-counted **token**, never
an untraced `JS_DupContext`: its context goes NULL as the first step of
`qjs_context_free`, so a released realm is a `TypeError` at every crossing
rather than memory something points at, and
`Context::is_referenced_across_realms` reports whether a `ShadowRealm`, a
wrapped function or a pending `importValue` still needs the realm.
No `Value` crosses realms in Rust; a child's code runs under the parent
entry's execution limits.

**One JS value is shared across realms by reference: the runtime's shared
object.** `Context::register_host_module_shared_object(module, export)` adds
one null-prototype object as a host-module export, and every realm of the
runtime it is added to gets the same reference, so what one realm stores on
it — functions included — another reads and calls as itself, with no host
function in between. The shim keeps it while any realm it was added to is
alive and counts those realms down in `qjs_context_free`; the next realm it
is added to after the last of them gets a new, empty object. A function one
realm stored there and another calls runs in the realm that made it, inside
the caller's entry. `bobcat-core` adds it to every worker realm as
`bobcat-internal:worker`'s `sharedObject`, and nowhere else.

It also owns the **host-function seam**: `Realm::function`,
`define_global_function`, and `register_host_module_function` back a JS
callable with a Rust `FnMut`, dispatched through one C trampoline
(`JS_NewCFunctionData` + a realm-owned callback table reached via the context
opaque). Host callbacks speak `HostArgument` in and `HostValue` out:
undefined/null/bool/number/string, an opaque structured clone
(`JS_WriteObject`'s bytes) for any other value the serializer accepts, and
the bytes of a bare `ArrayBuffer` (below). Functions, symbols, and
ill-formed UTF-16 strings are rejected on the way in rather than lossily
converted, element identity crosses as plain numbers, and handle objects
never leave JavaScript. Their `FnMut` closure is borrowed through a `RefCell`, so reentry
is refused rather than aliasing it; `function_reentrant` and
`register_host_module_function_reentrant` take an `Fn` closure instead, which a
nested call runs again (`bobcat-core`'s `dispatchEvent` is the one user);
`function_leaf` and `register_host_module_function_leaf` (`QJS_HOST_LEAF`,
`qjs_host_leaf_trampoline`) register non-reentrant leaf callbacks whose fixed
`ArrayBuffer` arguments borrow QuickJS storage directly without copying
(guarded by `HostTable::in_leaf_host_call`, which panics on any QuickJS
re-entry during the call). The guard is enforced at compile time via
`mod raw_guard` in `src/lib.rs`, which encapsulates the raw
`QjsRuntime`/`QjsContext` pointers (`GuardedRuntime`, `GuardedContext`) so they
remain private even to the rest of `src/lib.rs`: every QuickJS entry obtains its
pointer through `.rt()` or `.ctx()` (which always invoke
`assert_not_in_leaf_call()`), while `.raw_for_drop()` and
`.raw_in_host_dispatch()` exist strictly for `Drop` teardown and `host_dispatch`
identity matching. A
`Context` is an `Rc` handle whose state is all interior, so the methods a
call into a realm uses (`evaluate`, `call`, `property`, `set_property`,
`big_int_decimal`, `module_namespace`, `member`, `call_member`, the
module-loading members and the host-function registrations) take `&self`: a host function may call into any realm of the
runtime, its own included, while a call further up the stack holds that
realm. A panicking callback becomes a JS exception and leaves the slot usable.
Returned `String`, `Structured`, and `Transferred` bytes (and failure messages)
park in `HostTable::return_bytes` until the C trampoline copies them into
QuickJS; `HostTable::trim_return_bytes` clears `return_bytes` and drops any
buffer whose capacity exceeds `MAX_RETAINED_RETURN_BYTES` (64 KiB) at the start
of `host_dispatch` and in `Runtime::run_gc`.

**`ArrayBuffer` bytes cross as `HostArgument::Bytes(&[u8])` /
`HostValue::Bytes(Box<[u8]>)`.** The rule (`qjs_host_is_fixed_array_buffer`
in `shim.c`): an argument that is itself an object of QuickJS's
`ArrayBuffer` class (a subclass instance included) and not resizable. A
typed array, a `DataView`, an `ArrayBuffer` inside another value and a
resizable `ArrayBuffer` stay `Structured`, as before. A caller that means a
view's bytes passes `view.buffer` with `byteOffset`/`byteLength` as further
arguments. The class ID, which `quickjs.h` does not export, and each realm's
intrinsic `resizable` getter are read in `qjs_context_new` before any code of
the realm runs, so no getter the realm's code installed runs during
describing.

- **Inbound is one copy for general/reentrant host functions, zero copies for
  leaf host functions.** Regular and reentrant host functions copy each fixed
  `ArrayBuffer` into a `js_malloc`'d block freed after dispatch, because any
  non-leaf host function can call into its realm while holding the slice and
  mutate, `transfer`, or `resize` the buffer. Leaf host functions
  (`function_leaf` / `register_host_module_function_leaf`) run through
  `qjs_host_leaf_trampoline` in two passes: Pass 1 checks all arguments
  left-to-right (preserving first-refusal `TypeError` ordering for detached
  buffers and non-cloneable values without retaining buffer pointers), and Pass 2
  resolves `JS_GetArrayBuffer` right before `host_dispatch` with no further
  QuickJS calls before Rust runs and `HostTable::in_leaf_host_call` guarding
  against re-entry, so Rust borrows QuickJS's buffer storage directly.
  `to_value` copies into an owned box.
- **A detached buffer** is the `TypeError` `JS_GetArrayBuffer` throws, at the
  call, and the host function is not called: the same refusal
  `JS_WriteObject` makes of one. An empty buffer is `Bytes(&[])`.
- **A returned `HostValue::Bytes` is adopted, not copied**: `write_result`
  hands the box to `qjs_host_build`, which makes it the storage of a new
  `ArrayBuffer` with `JS_NewArrayBuffer` and `qjs_rust_bytes_free`
  (`allocator.rs`) as its free function, the box's length in the opaque.
  QuickJS frees through it on detach, on a transfer to another length and in
  the finalizer; the finalizer of a detached buffer passes null, which it
  ignores. Such a buffer is not resizable (`js_array_buffer_resize` refuses
  an external one), and its storage is not counted against the runtime's
  memory limit (`JS_ComputeMemoryUsage` does count it). An empty box becomes
  an ordinary empty buffer.
- **Bytes lent into a call** (`HostArgument::Bytes` through `call_member`, or
  `HostValue::as_argument`) are copied into a new `ArrayBuffer`
  (`JS_NewArrayBufferCopy`). So a bare `ArrayBuffer` posted to another realm
  arrives as an `ArrayBuffer` with equal bytes, fixed-length.
- `SharedArrayBuffer` is not exposed to JavaScript (`globalThis` has none),
  and its class is not `ArrayBuffer`'s, so it never crosses as bytes.

**A message can be written with a transfer list, and read with one
replacement per listed object.** The fork adds three C functions
(`quickjs.h`): `JS_SetUncloneable(ctx, obj, transferable)` sets two bits on
the object (`is_uncloneable`, `is_transferable`, in the byte `is_HTMLDDA`
uses, so `JSObject` does not grow); `JS_WriteObjectTransfer(ctx, &len, obj,
flags, transfer, n)` writes as `JS_WriteObject` does, except that each
`transfer[i]` is written as the tag `BC_TAG_TRANSFER` and the index `i`,
wherever and however often `obj` holds it; `JS_ReadObjectTransfer(ctx, buf,
len, flags, values, n)` reads that tag as `values[i]`, and an index `>= n` is
a `SyntaxError`. `JS_WriteObject`/`JS_ReadObject` are the same functions with
`n = 0`.

- **An uncloneable object is refused by every write it is not listed in**:
  `TypeError: uncloneable object`, from `JS_WriteObject` (every structured
  argument of every host function) and from `JS_WriteObjectTransfer` alike.
  The writer tests the bit once per object, before the object reference
  lookup, and searches the list only for a marked object; a value with no
  marked object costs one bit test per object, with or without a list.
- **The list is checked before anything is written**: every entry must be an
  object marked with `transferable` true and must appear once, else
  `TypeError: value is not transferable` or `TypeError: duplicate
  transferable`. Marking an object again with `transferable` false keeps it
  uncloneable and keeps it out of any list (an object whose host state has
  moved out). These three messages are the refusals that HTML calls a
  `DataCloneError`; the bridge does not know `DOMException`, so the layer
  above maps them by message.
- **Slot `i` is list entry `i`**, whether or not the message holds it, so a
  stream has as many slots as the list has entries. A listed object is not
  added to the writer's object reference list and a slot adds nothing to the
  reader's object table, so reference indices agree on both sides; the
  positions that held one listed object read as one value.

The bridge exposes this in three pieces:

- `Context::register_host_module_function_with_transfer(module, export,
  arity, message_index, f)` (and `function_with_transfer`) makes a host
  function with its own C trampoline, `qjs_host_transfer_trampoline`; the
  trampoline every other host function uses is unchanged. Argument
  `message_index` is the message and `message_index + 1` its list:
  `undefined` or an array, else a `TypeError`. The list is read first (an
  array read, which can run the realm's code). With an empty list the message
  is described as any argument is (`Structured`, `Bytes` or a primitive); with
  a non-empty one it is written by `JS_WriteObjectTransfer` and handed to `f`
  as `HostArgument::Transferred(TransferredBytes)` with `slots()` equal to
  the list's length, whatever the message is. The list's own argument is
  handed as `HostArgument::Number(length)`. A refusal throws at the call and
  `f` is not called. The trampoline changes nothing in the realm: which
  object each slot was is known to the realm's own code, which passes the
  embedder's ids as further primitive arguments in list order, and moving
  the host state out is `f`'s, after the write succeeded. `message_index` is
  at most 253 (`QuickJS` keeps a function's length in eight bits).
- `Context::register_host_module_transfer_members(module, mark, reviver)`
  adds two C functions as exports, neither of which crosses into Rust:
  `mark(object, transferable)` is `JS_SetUncloneable`, and
  `reviver(fn)` stores, once per realm, the function a delivery calls per
  slot. A second `reviver` call is a `TypeError`.
- Delivery: `Revival::new(transferred, &descriptors)` pairs a stream with one
  primitive (or structured) `HostArgument` per slot, and
  `HostArgument::Revive(&revival)` is lent into any call (`call_member`, a
  host-module export call). The realm builds each descriptor, calls its
  reviver with it in slot order, and reads the stream with the answers as the
  slots' values. No reviver, a reviver that throws, or a descriptor that
  cannot be built fails the call before the stream is read. A
  `HostArgument::Transferred` lent as it is reads with no replacements, so a
  stream with slots fails at its first slot (`SyntaxError: invalid transfer
  slot`).

**The stream is never visible to JavaScript as bytes.** It exists only in a
`TransferredBytes`/`TransferredClone`, which have no byte accessor, and is
read only by `JS_ReadObjectTransfer` inside the shim, so a script cannot hand
the reader a stream it made. `TransferredBytes` is a pointer and two `u32`s
so that `HostArgument` stays 24 bytes and `HostValue` 32 (a static assertion
holds both; one more word on either slowed every host call, the primitive
ones included, in `benches/host_calls.rs`), and the trampoline refuses a
stream longer than `u32::MAX` bytes with a `RangeError`.

A closure's lifetime follows its JS function object rather than the realm: the
closure sits at its own stable heap address, which a companion JS object holds
and the collector hands back through a finalizer, so nothing is indexed,
recycled, or aliasable by a stale reference, and discarding a function drops
its closure. Without this a realm registering a handler per element per update
(events, worklets) would accumulate every closure it ever made. The finalizer
only *records* the address; the drop happens at the next `&mut Realm` entry
point, because a handler may own a `Value` whose `Drop` calls `JS_FreeValue`
and re-entering QuickJS from inside its own GC is unsound. Capturing a
same-realm `Value` is therefore safe, but forms a reference cycle that leaks
the realm unless the function is collected first. The same holds one level up
for `ShadowRealm` children: a child `Context` is freed when the host drops its
last handle, so a child kept by its parent's hook is freed with the parent,
while a child kept from a closure the child itself owns (one of its own host
functions, or its own hook) is a cycle that leaks it. The token counts that
`is_referenced_across_realms` reads are updated by finalizers, so a
`ShadowRealm` or wrapper that is only cyclic garbage still counts until
`Runtime::run_gc` has collected it. The crate must remain
independent of Bobcat, the DOM, resources, and runtime policy — it knows
nothing about Lynx.

A host function, a module normalizer or a require loader may drop the last
handle of the realm it is running in. After such a closure returns, the bridge
reads only the raw `JSContext`: a host function's failure is handed back in
its result and thrown by the trampoline (`qjs_host_failure`), and the two
module callbacks hold a strong count across the closure and answer a static
message when the realm is gone. Three C frames that hold a `QjsContext *`
across author code read the context opaque again before using it:
`qjs_require_evaluate` after the evaluation, `qjs_require_module` after its
linked compile fails and after the evaluation, and the transfer trampoline
after it has read its transfer list. A NULL opaque there is the exception
`"this realm is being released"`, with nothing of the freed realm read.

**The `devtools` cargo feature adds debugger reflection**
(`src/implementation/devtools.rs`, and the `QJS_BRIDGE_DEVTOOLS` block of
`shim.c`, which `build.rs` defines only with the feature). Without it the
crate has none of the code below. Five `Context` entries read a value and run
no JavaScript for any input — no getter, no `Proxy` trap, no
`toString`/`toJSON`, no global binding the realm's code can replace:

- `object_class(value) -> Option<ObjectClass>`, tested in this order:
  `Proxy`, `Array`, `Error`, `Promise(PromiseState)` (pending, or fulfilled or
  rejected with the result read from the promise's slot, which marks no
  rejection handled and reports none), then by class ID
  `TypedArray { length }`, `Map`, `Set`, `Date` and `RegExp`, then `Function`
  or `Object`; `None` for a primitive. A class ID is the engine's, so a
  subclass instance is its base class and a prototype's `constructor.name`
  changes nothing. A typed array's `length` is its element count, read with
  `JS_GetTypedArrayBuffer` only once the class ID says it is one; a detached
  or out-of-bounds view is 0, and the `TypeError` that reports it is cleared.
- `own_properties(object, OwnKeys) -> Reflected<Vec<OwnProperty>>`: every own
  string and symbol key, enumerable or not, with its flags and either its value
  or its getter and setter as `Value`s. A symbol key carries the symbol and its
  description text, empty for `Symbol()` as for `Symbol("")`, which the public
  C API does not tell apart. `OwnKeys::NonIndexed` leaves out the canonical
  array-index keys (`"0"` to `"4294967294"`): `JS_GetOwnPropertyNames` lists
  them first, then string keys, then symbol keys, so the shim walks the key
  table from its end and stops at the first index key, and no index key is
  boxed, converted or read. `JS_GetOwnPropertyNames` itself still builds the
  whole key table, one atom per element of an array or typed array.
  `own_property(object, name)` reads one key, `None` when it is not an own
  property.
- `prototype(object) -> Reflected<Option<Value>>`.
- `describe(value, DescribeLimits) -> String`: `JS_PrintValue`, which reads
  object shapes, array storage and Map/Set records directly; a limit of 0 is
  none. A symbol is written `Symbol(description)`, as browsers write it, not
  `JS_PrintValue`'s `Symbol("description")`.

**A `Proxy` is recognised before anything reads it**, by its class ID, and the
three object reads then answer `Reflected::Proxy`. `quickjs.h` does not export
class IDs, so the shim reads them once per runtime, at the first of these calls
(not at runtime or realm creation), off objects made in a temporary realm on
the same runtime that no code has run in (`JS_NewContextRaw` with the `Proxy`,
`Map`/`Set`, `Date`, `RegExp` and typed-array intrinsics): a `Proxy`, a `Map`,
a `Set`, a `Date`, a `RegExp`, and a `Uint8ClampedArray` and a `Float64Array`,
the first and last of the contiguous typed-array class range `quickjs.c` tests
(`JS_CLASS_UINT8C_ARRAY` to `JS_CLASS_FLOAT64_ARRAY`). It then frees that realm
and runs the collector. All of the IDs are recorded, or none. That realm has
no context opaque, which the rejection tracker, the module loader and the host
trampolines already treat as a released realm. Non-proxy exotic objects
(arrays, typed arrays, String objects, module namespaces) are read through
their native exotic methods.

Three more entries run JavaScript by definition: `json_stringify(value) ->
Option<String>` (`JS_JSONStringify`, the intrinsic, not the realm's `JSON`;
`None` when the result is `undefined`), `json_parse(text) -> Value`
(`JS_ParseJSON`), and `function_with_values(name, arity, handler)`, a host
function whose `Fn(&Context, &[Value])` handler is handed its realm and
the call's arguments as `Value`s through its own trampoline
(`qjs_host_value_trampoline`, `QJS_ARG_VALUE`). The handler is re-entrant (a
handler that needs state uses interior mutability) and can call a function
`Value` through `Context::call` on the realm it is handed; a throw from that
call is the handler's `Err`. Its slot holds the realm through a `Weak`, so the function
makes no realm → function → handler → realm cycle; a handler that keeps a
`Value` holds the realm through it, and a call that reaches it from another
realm of the runtime throws.
