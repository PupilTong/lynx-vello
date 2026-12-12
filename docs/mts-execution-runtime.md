# Boot microtasks and named Lepus chunks

This layer adds on-demand execution of local named Lepus chunks and defers
boot's final flush through ordinary JavaScript Promise scheduling. Runtime/PAPI
identifiers remain imports in the selected entry module. The existing QuickJS
bridge and outer checkpoint supply all required script execution capabilities.

## Boot calls and errors

Boot calls `processData`, then `renderPage` or the fallback `__RenderPage` engine
event synchronously. A processor's result goes directly to rendering, preserving
object and Promise identity without awaiting it. No jobs run between these
calls or between engine listeners.

Each hook has a JavaScript error boundary. A throwing processor reports and
supplies undefined to rendering; a throwing render hook reports and still
reaches the final flush. Boot dispatches through
`lynx.getEngine().dispatchEvent({ type: '__RenderPage', data })`.
The private engine context implements listener error reporting inside that
standard method and continues the walk. Function listeners receive the engine
as their receiver; object listeners retain their own receiver.
The base `EventTarget` retains its existing semantics.

Boot then runs:

```js
await Promise.resolve().then(() => __FlushElementTree());
```

The flush follows jobs already queued by the hooks. A job may enqueue another
job behind the flush: `render -> job 1 -> flush -> job 2` is expected. The await
keeps the flush in the boot completion/failure path; it does not await hook
results or drain jobs recursively inside a host callback. This flush is also
where boot waits, and the only place it does, on one thing: the view's listed
author stylesheets. Before anything is styled the first flush waits for every
one of them, success or failure, parking the job it runs in on each answer
that has not arrived and mounting them in listed order, so the first frame is
styled and listed order is cascade order. A sheet that failed to load, or that
the fetcher answered with something else, makes the flush throw
`loading stylesheet <url>: <reason>`, which fails the boot with
`StartupFailed(LynxViewError::Script(..))`; a flush the card makes itself
throws to the card. A release while that wait is parked throws there, which
fails the boot. The flush does not wait for a painter: before the first
binding it holds its frame and returns, the realm goes on running, and the
first entry after the binding publishes the newest commit and then reports
the finished boot as `ScriptFinished`. Until the sheets have
settled, the page epilogue's implicit commit does nothing rather than wait:
the epilogue runs after every entry, and a commit without the sheets would
publish an unstyled frame. The existing outer
checkpoint continues to report unhandled rejections and enforce its deadline,
and runs the runtime's queued jobs until the queue is empty, as a browser's
microtask checkpoint does: no job budget bounds it, and there is no incomplete
checkpoint for the next entry into the realm to resume instead of running its
own operation. Only a flush failure fails boot, the listed sheets it settles
included: a listed sheet that failed is kept, so the flush throws it even where
app code met it first and caught it. The entry's own evaluation, and a module
it imports, fail without failing boot: boot imports the entry inside a
`try`/`catch` that raises the error again as an unhandled rejection, which is
reported as `ScriptRunError`, and boot goes on to the render and this flush.
Later dirty mutations retain the existing page epilogue's commit behavior.

Named cross-thread calls continue to await through Worker `postMessage` RPC.
Neither boot scheduling nor local chunk loading changes that boundary.

## Named Lepus chunks

`ContainerSources` registers every non-entry Lepus chunk of a page's
container with the embedder's resource system, **verbatim**, at a resource URL
of its own — `<container URL path>/<name>.js`, the chunk name percent-encoded
the way a named stylesheet section's is (`named_chunk_url` in
`crates/bobcat-source/src/container.rs`), any `?`/`#` suffix of the container
URL kept. Nothing is prepended to it and nothing imports it. A chunk named
`main-thread` or `*__main-thread` is the exception: it is an MTS *section*,
registered for `lynx.loadScript` as `MTS_CHUNK_PREAMBLE`, `export default ` and
the body, or, for a `*__main-thread`, as `MTS_CHUNK_PREAMBLE` and a `CommonJS`
`module` object around the body, which runs in a function nested in the
module (`commonjs_module_source`). Either is an ES module, so
`__LoadLepusChunk` on one that compiles evaluates it once and calls its
default export with `this` =
`globalThis` and no arguments on every call (a `TypeError`, reported, when
that is not callable), and on one that does not compile reports a
`SyntaxError`. A Lepus chunk supplied as module bytecode (a `.web.bundle`'s label-8 entry at
`<name>.js`) is the same: its module's default export is the chunk's script
function, so the script runs on every call
(`docs/module-bytecode-embedding.md`). The root MTS
script, at `<container URL path>/root.js`, is the container's own text run as
the body of a function nested in a module whose top level is one line of
imports, `MTS_CHUNK_PREAMBLE`: `bobcat-source` writes the body between
`CHUNK_SCOPE_OPEN`, which ends the preamble's line with the body's first line
on it, and `CHUNK_SCOPE_CLOSE`, a line of its own (`mts_entry_source`, which
writes an XML card's main-thread script the same way;
`docs/lynx-xml-template.md`). No import of a chunk, no registration call, no
table.

`__LoadLepusChunk(path, options)` does the rest, in JavaScript
(`main-thread-runtime.ts`):

- a different component entry: `false`, as in native, without asking for
  anything;
- otherwise the chunk's URL is built here — `chunkURL`, the same string
  `named_chunk_url` writes — and loaded through `loadModuleSync`, the **same
  synchronous host loader a `require` uses**;
- a load the host cannot answer is a chunk this page does not carry: `false`;
- a load that answers a `SyntaxError` is a chunk that exists but does not
  compile: reported through `_ReportError`, and `true`;
- otherwise the body runs, an exception in it is reported and nothing more,
  and the answer is `true`.

The load parks the job the call runs in until the host answers: `bobcat-main`'s
tasks keep running, and no other job does — not this realm's promise jobs, and
not a sibling realm's. **A chunk is evaluated again on every call**, as
native's `TemplateEntry` does (`core/renderer/template_entry.cc`,
`core/runtime/lepus/bindings/renderer_functions.cc`): there is no chunk cache,
and the ESM module map never sees a chunk, because a chunk is not a module.

A chunk does not share the entry module's lexical scope. The host compiles it
as a **function body**, whose parameters are the bindings `MTS_CHUNK_PREAMBLE`
gives the entry — every `bobcat:element` export, and the `bobcat:runtime`
names `__Card__`, `lynx`, `console`, `SystemInfo`, `__globalProps`,
`NativeModules`, `_AddEventListener`, `_ReportError`, `_SetSourceMapRelease`,
`__OnLifecycleEvent`, `__LoadLepusChunk`, `__LoadStyleSheet` and
`__AdoptStyleSheet` — read at the call, so `__Card__`, `SystemInfo` and
`__globalProps` are the values the realm holds now. Plus this realm's
`globalThis`, which is how a chunk and the entry exchange anything. That is
what native does, where a chunk is a separate script evaluated in the same
context. A `var` at a chunk's top level is local to that call and declares no
global, and an `import` could not appear in a function body at all.

`MTS_CHUNK_PREAMBLE` is the chunk list and nothing more, and the engine adds
nothing to the entry: a card's entry carries the list because `bobcat-source`
registered it that way, and an entry that is not a card's body imports what it
uses itself. Boot imports the entry by the URL the view named it by, and a
task of the view completes that module from the pre-issued answer as the
fetcher gave it, from the fetcher's response URL, so `import.meta.url` is the
fetcher's answer, redirect included. Before it
completes the module, `MainThreadRuntime::complete_entry` calls
`bobcat:runtime`'s `__BobcatInitEntry` with the card URL — the view's
`ViewSources::card_url`, which a container page sets to its container URL,
or else that response URL — which names `__Card__` before the entry body
runs, so `chunkURL` builds a chunk's URL under the container rather than
under `root.js`. Nothing calls it for a chunk, which would overwrite
`__Card__` with its own URL.

Queued jobs remain the enclosing checkpoint's work: a job a chunk queues runs
at the checkpoint the entry is already inside, not inside the load. ReactLynx's
`__LoadLepusChunk('worklet-runtime', ...)` caller is in
`packages/react/runtime/src/worklet-runtime/bindings/loadRuntime.ts` of the
read-only `lynx-stack` checkout.

`lynx.loadScript(key, {bundleName})` in this realm is the *same* synchronous
load with a different answer: a named custom section of whichever container
`bundleName` names, answered as its value — the module's default export, a
JSON body's parsed value, a `CommonJS` body's `module.exports` — rather than
run as a function body. A lazy container's `main-thread` section is one
expression, so what comes back is the function ReactLynx calls
(`lynx.loadScript('main-thread', {bundleName})(entry)`), and unlike a chunk it
is evaluated **once per realm**, because a URL is one module per realm. A web
library's `*__main-thread` section is a `CommonJS` file, so what comes back is
its `module.exports`.
`lynx.fetchBundle` is what installed that container; see
`docs/worker-resources-runtime.md` "Lazy containers". Data/update/reload
policy remains separate.

## Validation coverage

A real QuickJS boot test verifies synchronous processor/render ordering,
Promise identity, and the committed width at the flush microtask: the first
render job's width is committed while the nested job's later style mutation
remains dirty. Further tests cover processor/render errors and per-listener
error reporting without interrupting delivery or running jobs between listeners.

Chunk tests verify that a chunk is loaded and run once per call — two calls,
two host requests, two evaluations — that it was given the same runtime and
PAPI bindings as the entry, the absence of duplicate global bindings, that its
`var` does not leak, a chunk this page does not carry (its request refused), a
foreign component entry (no request at all), and deferred jobs. A
source-container integration test exercises selected entry/chunk registration
and on-demand evaluation through the shipped resource host. JavaScript tests
cover the URL built, the parameter list, the bindings the body receives, a load
failure, a body that throws, a body that does not compile, and the argument
checks. No compiled fixture artifacts are added.
