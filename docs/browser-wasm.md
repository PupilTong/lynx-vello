# Browser Wasm embedder

`crates/bobcat-wasm` is the `wasm-bindgen` browser embedder and npm facade for
`wasm32-unknown-unknown`. It builds with shared memory and uses crates.io
vello_gpu 0.4/wgpu 30. It runs the same core-owned QuickJS engine as native
Bobcat.

## Execution and ownership

The browser has three roles:

```text
browser UI thread
  BobcatCanvas Promise facade only
  └── creates Render Worker and transfers OffscreenCanvas

Render Worker
  initializes shared Wasm
  owns one Painter over the transferred canvas, for its whole life
  owns one SharedStylePool (built lazily on first load, reused across navigations)
  owns the opaque LynxView of the current page + the resource registry
  owns vello_gpu/wgpu/OffscreenCanvas
  └── core wasm_thread spawn, two Workers per LynxGroup
      ├── Lynx main/VM Worker (bobcat-main)
      │   ├── owner-thread-bound QuickJS realm per view
      │   ├── the realm's own document + Element PAPI
      │   └── one message sender on the worker-realm Worker
      └── worker-realm Worker (bobcat-workers)
          └── its own QuickJS runtime: one realm and one task
              per live Worker of any view in the group
  └── shared Stylo pool Workers (spawned once via SharedStylePool, reused across loads)
```

**The painter outlives the pages.** `BobcatRenderer` builds one `Painter` over
the transferred canvas at `create` and keeps it across loads, rebuilding it
only when it is missing or its draw target has failed. A `load` is
`painter.detach()` → drop the previous view → drop its group, which ends that
group's Lynx-main Worker and then its worker-realm one → build the new group
and view → `painter.attach(&view)`. The
canvas is deliberately *not* resized along the way: it already carries the
right resolution, and setting a canvas's size clears its bitmap, which would
blank the outgoing page's last frame while the next one boots. Detaching
leaves that frame on screen and still capturable; attaching imposes the
painter's metrics on the new view, so a page built at the wrapper's size lays
out at the canvas's.

The UI thread never instantiates Wasm and never owns an engine, document,
tree, scene, GPU object, or Rust session registry. Its public operations are
limited to canvas creation with `PageConfig` and its observation callbacks,
URL-based page loads with their `initData` and `globalProps`, font and
default-family registration, resize, error observation, disposal, and
automatic pointer and wheel forwarding from the attached HTML canvas.

The Render Worker calls `configure_wasm_workers` once, then sizes its
`OffscreenCanvas` to `FrameSize::for_viewport` before building its `Painter`
over it — a host that owns the surface's backing store has to size it before
it hands the target over. That core API configures the worker
bootstrap used by the engine-owned Lynx main Worker, the group's worker-realm
Worker, the wasm32 alarm Worker, and the renderer's shared Stylo
Rayon pool. The Wasm embedder does not take a document owner or initialize
Stylo itself. One Wasm instance owns one `BobcatRenderer`, one painter, one
lazily built `SharedStylePool`, and a
sequence of non-overlapping groups and views — none
until the first load, each later load dropping the current pair. Dropping the
view ends its task, which releases the realm, the document that realm created,
and every worker it made; dropping the group ends the Lynx-main Worker and,
after it, the worker-realm Worker whose only remaining sender the group holds,
and only then does replacement construction begin. Ending is all it is here:
under this target's `panic=abort` a trapped Worker never signals its join
handle, so wasm teardown says the goodbye and does not wait.
The public facade still creates one fresh Render Worker and Wasm instance per
`BobcatCanvas`, not per load.

Both engine Workers run the same execution model they do natively: a tokio
`current_thread` runtime with a `LocalSet` for their tasks, and a queue of jobs
the thread's top loop runs between two turns of that scheduler, JavaScript only
ever inside one. A synchronous stylesheet adoption re-enters `block_on` from
inside a job, which on this target is the same primitive it is natively — the
Worker is already inside one, with atomics — so nothing about the wait is
wasm-specific.

The Render Worker is not a member of the style pool, nor is `bobcat-main`:
`BobcatRenderer` builds one `SharedStylePool` (`StyleThreads::for_parallelism`)
on first load without `use_current_thread` and passes it to every subsequent
`LynxGroup::with_style_pool`, so its style Workers stay alive across page loads
and retire only when the renderer is disposed.

## Resource and script boundaries

Page sources keep their browser fetch policy in JavaScript. For
`load(url, styleSheetUrls)`, the Render Worker uses browser `fetch`, reads
each response stream with a 16 MiB bound, and registers the raw stylesheet and
entry-MTS bytes with the `bobcat-resources` system it owns
(`BobcatRenderer` holds one `Resources` for its whole life) under their final
response URLs, then calls `BobcatRenderer::load(entry_url, style_sheet_urls)`.
Core reads them through `ResourceFetcher`, validates UTF-8 strictly, and uses
the entry's final URL as the ESM entry specifier; it never receives a bundle
decoder. The entry is registered and completed verbatim: a raw script is
neither a Lynx nor a web-core product, so nothing gives it the imports
`bobcat-source` writes in front of a card's body (`MTS_CHUNK_PREAMBLE`), and a
raw main-thread script imports what it uses from `bobcat:runtime` and
`bobcat:element` itself. That 16 MiB bound is browser-embedder policy and crosses no part of the
resource protocol. The load also makes the entry URL the view's base URL and
the fetcher's, the base a relative `url(...)` in the page's CSS resolves
against.

Everything else a page names — its images — the resource system fetches
itself, in Rust, through the same Worker `fetch` (so the same origin, CORS,
credentials and HTTP-cache policy apply), and decodes in the Render Worker
with the browser's own decoders (`src/platform/decode.rs`):

- A still image, an animation's first frame, a refinement and the restore of an evicted image a
  frame wants again are `createImageBitmap` of the bytes as a `Blob`, with `imageOrientation:
  "from-image"`, `premultiplyAlpha: "premultiply"` and `colorSpaceConversion: "default"` — the
  EXIF orientation and colour management the `Image` element applied, and the premultiplied alpha
  the engine draws. An image larger than the size asked for is resized by a second
  `createImageBitmap` of the first, with `resizeWidth`, `resizeHeight` and `resizeQuality:
  "high"`, and the first is closed.
- An animated GIF, APNG or WebP plays: WebCodecs' `ImageDecoder` says what its frames are — the
  selected track's `frameCount` and `repetitionCount`, and each frame's `duration`, which needs
  every frame decoded once — and `decode({ frameIndex })` answers each frame as a `VideoFrame`,
  turned into an `ImageBitmap` at the first frame's decoded size and then closed. One
  `ImageDecoder` per animation stays open between its frames. Where `ImageDecoder` is missing, or
  refuses the type, an image is drawn as its first frame.

The answer is an `ImageBitmap` (`BrowserFrame`, `src/platform/frame.rs`),
which never passes through Wasm memory: the painter has it copy itself into
the texture it draws from, with WebGPU's `copyExternalImageToTexture`, in
sRGB and premultiplied, in the adoption that first describes it, and the
resource system then lets it go, which closes it. A copy of the bytes is
what the browser is handed: the Wasm memory is a `SharedArrayBuffer`, which a
`Blob` or an `ImageDecoder` cannot be built over. Every decode is a local task
on the Render Worker that completes on its event loop and wakes the page loop
through the engine signal; the painter draws nothing for a picture whose
frame is not there yet and draws it in the frame after it arrives. The main
thread holds no image and takes no part in decoding. The resource system's
diagnostics — an image that failed, a Worker without `createImageBitmap` —
reach `console.warn`.

A `<video>` is played by the browser's own `HTMLVideoElement`, which exists
only on the page's main thread (`docs/picture-source-design.md`, "Video").
The Render Worker posts the facade each instruction (`bobcat-media`: open,
`play`, `pause`, `loop`, `muted`, close), and the facade (`js/media.ts`) owns
one detached `<video>` per video: an `http(s)` source it loads itself, with
`crossOrigin = "anonymous"` so its frames may be read; anything else — a
registered resource, a `data:` URL — the resource system fetches and posts
as bytes, which the facade plays from a `blob:` URL. Each frame the element
presents (`requestVideoFrameCallback`, and the first at `loadeddata`, so a
paused video shows it) becomes a `VideoFrame`, transferred to the Render
Worker (`bobcat-media-frame`), where it is a `BrowserFrame` written with
`copyExternalImageToTexture` and closed when the painter has it. The
element's `loadeddata` (its natural size and `duration`), `ended` and `error`
come back as `bobcat-media-event`. The element plays its audio and paces the
frames against it. The browser's autoplay rules apply as they are: a `play()`
it rejects — an unmuted play outside a user gesture — is the video's
`error`, and nothing works around it.

SVG documents are the exception: the browser does not decode them through
`createImageBitmap`. Once preprocessing says the bytes are `image/svg+xml`,
the Render Worker parses them itself, inside the load's local task, with the
engine's own parser (`ImageEvent::parse_document`), and reports the parsed
document (`ImageReports::parsed_document`), exactly as the native targets
do on their decode pool (`docs/svg-lynx-component-design.md`, revision 4.1).
An `<svg content>`'s markup reaches the Render Worker as a document request
(`ResourceFetcher::request_document`) and is parsed in a local task of its
own. The Lynx main Worker (`bobcat-main`) parses nothing: when it applies the
report it builds the parsed markup as an isolated SVG document, records it,
shapes its text, and plans and paints the recording into one display list
(`docs/svg-dom-design.md`), so a large
SVG costs the Render Worker its parse time rather than the Worker that runs
the main-thread script. Nothing reaches the browser's main thread, and no
bitmap is allocated on the resource side: the Render Worker's
painter rasterises each vector draw into a texture of its own
(`crates/terminus/src/render/vector_textures.rs`), with the resident textures
bounded by a 32 MiB budget on wasm32 (64 MiB natively), and an evicted
texture is rebaked from the scene the frame carries. All three targets
therefore render an SVG the same way. The engine's SVG parse does not
decompress, so a body that is still gzip-compressed (a `.svgz` file served
without `Content-Encoding: gzip`, or registered as is) fails to load on every
target; this is a documented gap.

`loadLynxXml(url)` similarly fetches the source envelope once and decodes it
with the browser's replacement-mode UTF-8 `TextDecoder`, matching web-core's
raw XML loader. Rust's `bobcat-source::xml` parser validates and extracts the sections in
the Render Worker. The source uses `<lynx engine-version="...">` and
`<script thread="main">` / `<script thread="background">`; legacy
attribute spellings are rejected. Both scripts are registered the way
`bobcat-source` registers every card body: the main-thread script prefixed
with `MTS_CHUNK_PREAMBLE`, and the background-thread script as the `CommonJS`
chunk web-core runs it as, prefixed with `BTS_CHUNK_PREAMBLE`, each on the
body's own first line. A present stylesheet is registered as CSS
text and mounted as the view's one sheet by boot's first flush, before anything is styled;
the returned Promise uses the same engine-event completion path as `load`. The
exported `LYNX_XML_PAGE_CONFIG` supplies the source format's fixed
`false`/`false`/`true` display/overflow/selector defaults, while callers may
still pass an intentional host override to `BobcatCanvas.create`.

Both entry points are repeatable: a page's sources are its view's construction
inputs, so each call builds a fresh view and drops the one before it rather
than mutating a running page. Every source is fetched and registered before
that replacement, so a load that cannot fetch leaves the running page and its
cascade untouched. The outer Worker, OffscreenCanvas, Wasm module, page
configuration, latest device metrics, screen metrics, resource provider, font
containers, and default font family are the renderer's own and are reapplied to
each view it builds; the view, Lynx-main Worker, VM, and document are replaced. The
provider releases the current page's registered scripts and styles after its
startup outcome arrives, so repeated Blob-URL submissions do not accumulate
stale sources. Other page assets remain available until that page is retired.

The optional XML background section is reported under a URL derived from the
final XML response URL, but neither retained nor executed: Bobcat has no
background-thread realm yet, and says so explicitly.

The UI facade resolves relative script, stylesheet, and Lynx XML URLs against
the embedding document's `document.baseURI` before crossing the Worker boundary.
The Render Worker accepts only absolute URLs: resolving there against
`self.location` would incorrectly use the npm package/Worker URL as the base.
`load` names the entry URL as the view's `ViewSources::base_url`, and
`load_sources` parses `sources.base_url` — the input URL for `loadTemplate`
and `loadZip` — before it releases the previous page and gives the result to
the resource system's `set_base_url`, so the view and its fetcher resolve
against one base.

The browser names no script engine at all. Core creates its realm inside the
Lynx main Worker, so the realm remains owner-thread-bound and uses Bobcat's
primitive-only host callbacks. Raw QuickJS values, realm handles, numeric DOM
ids, and host callbacks are not surfaced by the npm facade.

Startup is an asynchronous host boundary whose owned work runs on the Lynx
main Worker. `create_lynx_view` validates the fonts on the Render Worker and
hands the view's resource system its author sheets and its entry there, before
it returns; the answers cross to the view's task on the Lynx main Worker, which
waits for none of them. That task creates a
QuickJS realm at once, preloads `bobcat:runtime`, `bobcat:element` and the
timer and event-target modules, and evaluates
`bobcat:boot`. That module's first statement constructs its `Document` over the
page configuration written into it, which is what builds the page. It then uses
top-level await to import the entry by its URL — a module a task of the view
completes from the entry's answer — before it
calls a present `globalThis.renderPage` or dispatches `__RenderPage` on the
realm-local EventTarget returned by `lynx.getEngine()`, and finally flushes the
element tree. QuickJS drains its owned pending-job queue at each turn.
Dynamic imports request JavaScript modules through the same asynchronous
resource completions; unresolved imports and top-level await retain the boot
promise while the Render Worker goes on pumping the view. A timer deadline is
not the Worker's to wait out — the view's own task waits it out, through the
`bobcat-alarm` Worker on this target, and the commit that follows arms the
engine signal like any other publication. `LynxGroup::create_lynx_view` is
synchronous and returns a loading view; an unknown default font family is the
one startup failure it raises itself, before it has asked for anything. Normal
`LynxView::pump` turns report `ScriptFinished`
after boot succeeds or `StartupFailed` on resource, realm, or boot failure;
the browser load promise waits for that lifecycle outcome. No
browser microtask checkpoint or timer interception participates in completion;
the fallback listener is retained inside the preloaded runtime ESM rather than
by the browser.

Only an event for which `EngineEvent::is_fatal` holds — `StartupFailed` or
`Panicked` — fails `pump`: before `ScriptFinished` it rejects the load, and
after it the Render Worker reports it as `bobcat-error` and stops its loop.
Every other failure is written to the browser console without stopping the
page: `ScriptRunError`, `ListenerFailed`, `TimerFailed`, `WorkerThrew` and
`WorkerEnded` through `console.error`; a `ScriptReported` through
`console.warn` at level `"warn"` and `console.error` otherwise; a
`ConsoleMessage` through `console.error` or `console.warn` at those levels and
`console.log` otherwise, each diagnostic as `[{source}] [{level}] {message}`.
None of this is tied to animation frames, so a hidden document cannot strand
it. A load advances the loop's generation before replacing the native view, so
an old page cannot consume the new page's event.

There is no browser create/append/drop/flush/direct-stylesheet API. Element
mutation is reachable only from the fetched entry MTS module through the named
exports of `bobcat:element`. `registerFonts(bytes)`,
`registerFallbackFonts(bytes)` and `setDefaultFontFamily(family)` retain
wrapper state: faces are registered, and the family checked against them,
inside the call that builds a view, so all three must precede a load, and a
family nothing provides makes that load reject with the construction error
rather than through a lifecycle event. `setLocale(tag)` is wrapper state of
the same kind: the BCP-47 language of every page's text, set on the view's
text context at construction and checked there, so a tag that is not a
language makes the load reject too. It is what the per-script font fallback
is asked with, which matters once a fallback container holds faces for more
than one CJK language or the Local Font Access API has supplied them; the
browser is not asked for `navigator.language`, as web-core never reads it,
so a site that wants the user's language names it. The default family is what the generic
`system-ui`, `sans-serif` and `serif` name; a fallback container's families
shape text that no family of its own `font-family` covers, in any script — the
browser gives the engine no system fonts, so a script neither covers renders
as missing glyphs. The Pages site registers Roboto as the default and, where
the Local Font Access API exists and the user allows it, two faces of the
system's Chinese family as a fallback: the upright face nearest weight 400 and
the one nearest 700 (`packages/github-pages/src/system-fonts.ts`). Text of
another weight uses the nearer of the two. A face that Local Font Access
answers with a whole collection file is copied out into a font file of its
own first: macOS's PingFang.ttc is 78 MB, while its SC Regular and Semibold
faces are 13 MB each, and every registered byte stays in the Wasm memory,
which never shrinks. It asks before it builds the renderer, since fonts are
taken at construction, and after the Wasm module is loaded and instantiated,
which does not wait for the answer. Author stylesheets
reach core the way the entry module does — fetched and registered by the Render
Worker, named in the load, mounted as author-origin rules in listed order by
boot's first flush, which waits for every one of them before the document is
styled. The
stylesheet contract has a second arm for pre-parsed CSS. Raw JavaScript and
XML loads take the text arm; `loadTemplate` and `loadZip` decode binary containers
through `bobcat-source::PageSource` and register their lowered `StyleInfo` through
the pre-parsed arm. Source retrieval and adaptation remain embedder work,
with core receiving only `ViewSources` and its resource-fetcher contract.

`request_source` launches a browser task that resolves, fetches and validates
the requested source, then uses its concrete completion handle to answer the
task awaiting it directly. Neither turn polls source IO. Each page owns an independent
resource scope: boot scripts and styles remain registered until its startup
outcome arrives; ZIP images and other assets remain available for later frames.
Sources staged for the next page belong to a separate scope and are not cleared
when the current page completes.

The screen metrics a page reports as `SystemInfo` are measured by the facade,
on the page's own main thread: `devicePixelRatio`, and `screen.availWidth` and
`screen.availHeight` multiplied by it — web-core's own algorithm. They cross
the Worker boundary once, as `InitMessage.screenPixelWidth`/`screenPixelHeight`
and then two `f32`s to `BobcatRenderer::create`, and every view the renderer
builds reports them. They describe the screen rather than the canvas, so
resizing the canvas does not change them. `BobcatRenderer::create` refuses a
screen size that is not positive and finite, so a host that can read neither
fails to start instead of reporting its canvas as the screen.

The device size the `device-width`, `device-height` and `device-aspect-ratio`
media features read is a second measurement: `screen.width` and
`screen.height` in CSS pixels, what the browser's own `device-width` reads. It
crosses as `InitMessage.deviceWidth`/`deviceHeight`, `create` refuses one that
is not positive and finite, and every view the renderer builds takes it as its
`ViewSources::device`. The page decides it afterwards:
`BobcatCanvas.setDeviceSize(width, height)` (the `setDeviceSize` request, then
`BobcatRenderer::setDeviceSize`) replaces it for the current view and the
views the renderer builds later. The facade does not follow screen changes by
itself; a page that wants the browser's answer after a move to another screen,
or Lynx native's answer (the viewport), calls it.

## Native modules and page data

A view's native modules are Rust: `impl bobcat_core::NativeModule`, which
`BobcatRenderer` hands `LynxGroup::create_lynx_view` for every view it builds,
and which runs inside `LynxView::pump` on the Render Worker. The facade takes
no JavaScript handlers. A build without the `explorer-module` feature gives a
view none.

The one module the crate carries is `ExplorerModule` (`src/explorer.rs`),
compiled with the `explorer-module` cargo feature, which
`pnpm --filter bobcat-wasm build` turns on for the one package it builds; every
consumer of that package, the GitHub Pages demo and `scripts/render-check.ts`
included, has it. It declares the methods the Lynx Explorer homepage calls:
`openSchema`, `openScan`, `setThreadMode`, `openDevtoolSwitchPage`,
`saveThemePreferences`, `saveToLocalStorage`, `readFromLocalStorage` and
`getSettingInfo`. The Render Worker has no `document`, no `localStorage` and
no template loader of the page's, so the module reads and checks each call's
JSON arguments itself and sends the page three typed messages
(`js/protocol.d.ts`) for what only the page can do:

- `bobcat-explorer-open-schema` with `schema`, the string the card passed to
  `openSchema`, as it passed it, when it is a string that is not only white
  space;
- `bobcat-explorer-store` with `key` and `value`, ECMAScript's `String()` of
  the two arguments of `saveThemePreferences` or `saveToLocalStorage`
  (`'undefined'` for a missing one);
- `bobcat-explorer-notice` with `notice`: `emptySchema` for an `openSchema`
  whose first argument is not such a string, `noScanner` for `openScan`.

`setThreadMode` and `openDevtoolSwitchPage` write a `console.info` line on the
Render Worker, `openScan` a `console.warn` beside its notice, and
`readFromLocalStorage` and `getSettingInfo` do nothing: they exist so the
homepage's feature checks find them, and a module method has no synchronous
answer to give, so the homepage reads them as no stored value and no settings.
No method answers a callback; none of the Explorer's calls passes a function.

The facade turns each message into an `ExplorerRequest` —
`{ kind: 'openSchema', schema }`, `{ kind: 'store', key, value }` or
`{ kind: 'notice', notice }` — and hands it to the `onExplorerRequest` callback
of `BobcatCanvas.create`'s options, the shape `onPerformanceEntry` and
`onFrameRate` have. A message whose fields are not the protocol's is dropped
with a `console.warn`, a callback that throws is reported to `console.error`,
and a canvas created without the callback drops every request. The module is
the same for every page the canvas loads.

`load`, `loadLynxXml`, `loadTemplate` and `loadZip` each take an optional
`{ initData, globalProps }`: each any JSON-serializable value, which the facade
stringifies (a `TypeError` if JSON refuses it) and the engine hands the page
without reading, as its init data and as `lynx.__globalProps`. `undefined`
means the page gets none.

`packages/github-pages` passes `onExplorerRequest` for the Lynx Explorer
homepage it loads first. An `openSchema` request resolves what the page asked
for — an absolute URL, a relative path, or the
`file://lynx?local://<path>[?query]` scheme the Explorer's `navigateTo` builds,
whose path resolves against the document base — into the page's own entry field
and runs the same load the **Load template** button runs, so a bundle this
demo does not publish fails in the upload status like any other bad URL.

The targets of those local paths are published beside the page. The build
copies `@explorer/showcase`'s menu bundles to `showcase/menu/<name>.web.bundle`
and, for each `@lynx-example/<category>` the showcase depends on, that
package's whole `dist/` but its `.lynx.bundle` files to `showcase/<category>/`
— the web bundles and the `static/` images and fonts a demo names relative to
itself, which only resolve if the tree is published as the package ships it. The category list is
read from the showcase's own dependencies, and the packages are located with a
`createRequire` rooted at its manifest, because pnpm's strict layout keeps them
under its `node_modules`. The demos whose packages ship no web bundle,
`animation/animate`, `layout/relative` and `lazy-bundle` (its `main` and
`standalone` pages and the `standalone` page's producer bundle), are compiled
from the packages' own sources by the showcase's `rsbuild.examples.config.ts`
into `dist-examples/<category>/` and published at `showcase/<category>/` too;
`fetch` is not, since its `lynx.fetch` is not implemented. A local path names
`.lynx.bundle`, which is what a native Explorer loads; Bobcat loads only the
`.web.bundle` beside it, so `fetch` fails and the upload status reports it. The query is kept
on that URL.

A `store` request writes `localStorage` under a `bobcat-explorer:` prefix, and
nothing reads it back. The `emptySchema` notice shows "The page asked to open
an empty URL" in the upload status, and the `noScanner` notice says there that
the browser demo has no camera scanner.

The page passes its loads the page data typed into the source panel's
**initData** and **globalProps** tabs (`src/page-data.ts`), beside the page
source in both workspaces. Each editor takes a JSON object or nothing. A load
with any other text does not start, and shows the editor with its error;
Lynx native reads JSON that is not an object as an empty one
(`LynxViewDataManager::ParseData`). The two are scoped as they are in Lynx:

- `initData` belongs to one page. A load from the panel passes it, and the
  navigation stack keeps its text with the page it was passed to, so back and
  forward pass it again and show it in the editor. An `openSchema` request
  passes none, and empties the editor.
- `globalProps` belong to the host. Every load passes what the editor holds
  when it starts: the panel's, the navigation stack's and `openSchema`'s.

A tab's mark compares its editor with what the page on the canvas was given:
filled for the same value, hollow for one that needs a load, and an
exclamation mark for text that is not a JSON object. Data reaches a page only
through a load. Loading the URL on show again replaces its navigation entry,
so trying several values leaves one entry.

Both editors start empty and nothing stores them. web-core's Explorer hands
its view a `theme`, but the homepage also reads `screenWidth`/`screenHeight`
and switches to a two-column landscape layout whenever the width exceeds the
height, which is the wrong shape for this preview canvas. With no
`globalProps` the page renders its portrait single-column layout and its
default theme.

## Pointer and wheel input

`transferControlToOffscreen()` transfers drawing control, not the DOM canvas's
event target. `BobcatCanvas` therefore retains the `HTMLCanvasElement` and
listens for active `pointerdown`/`pointermove`/`pointerup`/`pointercancel`
sequences itself. It accepts the primary mouse button and every touch or pen
contact, captures each accepted pointer until release, and treats unexpected
capture loss as cancellation. Hover-only moves stay on the UI thread. The
facade temporarily sets `touch-action: none` because Bobcat's gesture router,
not the embedding page, arbitrates tap against content scrolling; disposal
restores the previous inline value and removes every listener.

Client coordinates are mapped through the canvas's current bounding rectangle
into the latest logical viewport size, in CSS pixels. The UI sends that small,
flat input record to the Render Worker without waiting for a response. Input
shares the same ordered Worker queue as load and resize, so it cannot re-enter
the Wasm wrapper while an asynchronous view replacement owns it and a pointer
following resize is interpreted in the metrics installed before it.

No timestamp crosses the seam. `BobcatRenderer::dispatchPointer` constructs
core's `InputEvent` and calls the canvas painter's `dispatch_input`, which
stamps the event's arrival from the engine's own clock — the same clock its
frames read — so a press after a long idle period cannot derive its `longpress`
deadline from the last rendered frame, and nothing has to agree on a time
origin. A mouse is reported to the Worker and to the engine as the mouse it
is, `PointerKind::Mouse`, as `bobcat-cli`'s macOS host reports it; a
primary-button drag still scrolls, because the engine's drag recognizer
latches a mouse too (user ruling 2026-10-13). Each load releases active
captures before replacing the view; disposal stops input before terminating the
Worker.

`wheel` is forwarded over the same queue, as `bobcat-wheel`, and dispatched by
`BobcatRenderer::dispatchWheel`. The facade normalizes the delta to viewport
CSS pixels first: pixel mode takes the same canvas-box scale as a position,
line mode is 40 CSS pixels per line, and page mode is the viewport's own width
and height. The browser's sign is already core's, so none is flipped. A
ctrl-held wheel belongs to the browser's zoom gesture and is neither forwarded
nor prevented; every other wheel is forwarded and `preventDefault()`ed, because
the Worker answers nothing and this side cannot learn synchronously whether the
engine consumed the scroll — the canvas owns wheel scrolling outright, as
`touch-action: none` gives it touch panning.

## Keys and text input

`keydown` and `keyup` on the canvas, while the embedding page has made it
focusable (a `tabindex`) and it has focus, cross as `bobcat-key`: the
browser's own W3C `key` and `code`, `repeat`, and a modifier bitmask (alt 1,
ctrl 2, meta 4, shift 8), dispatched by `BobcatRenderer::dispatchKey` through
the same ordered queue as pointer input. A key never carries the text it
typed, and a key the input method is composing with (`isComposing`, or
`keyCode` 229) crosses as `key: 'Process'`, Chromium's own report.

Text reaches a `contenteditable` host through one hidden `<textarea>`
(`js/text-input.ts`), the technique Monaco, CodeMirror 5 and Flutter web use
for the input method and the clipboard, which only a focused text control
receives (`docs/editable-text-design.md`, E4):

- **Engine → page.** `BobcatRenderer::pump` hands the newest
  `TextInputState` of a turn to the Render Worker's `postTextInputState`
  (the last `BobcatRenderer::create` argument) as one plain object, which
  the Worker posts as `bobcat-text-input` (`TextInputFields` in
  `js/protocol.d.ts`: whether a host is focused, its value, selection and
  composition in UTF-16 units, its caret, border box and composed
  characters in viewport CSS px, and its `inputmode`, `enterkeyhint` and
  input type as HTML keywords). A load that replaces a view whose host was
  focused posts one with `host: false`.
- **The proxy.** Made the first time a host is focused and appended to the
  canvas's document body: transparent, `position: fixed` over the caret
  (mapped through the canvas's client box, following scrolls and resizes),
  not hit-tested, out of the tab order, never auto-capitalized, corrected or
  spell-checked. While a host is focused it has focus and holds the host's
  value and selection, except during a composition, which is the browser's
  to draw into it. When no host is focused it is blurred and hidden, and a
  focusable canvas gets focus back.
- **Page → engine.** Every `beforeinput` outside a composition is prevented
  and sent as `bobcat-edit` with one `EditCommand` (`insert`,
  `insertLineBreak`, the deletions); a composition is a `setComposition`
  per update and, at its end, a `finishComposition` when the end's text is
  the last update's, a `commitText` of it otherwise. The Render Worker queues the
  command with the keys and pointers and calls `BobcatRenderer::edit`,
  which reads it back into `terminus::link::editing::Command` and hands it to
  `LynxView::edit`, dropping it while the view cannot take edits (before
  boot). The textarea's own keys go out as `bobcat-key`, and its handling of
  the keys the engine moves the selection for (arrows, Home, End,
  ctrl/meta-A) is prevented.
- **One path per edit.** Every view the renderer builds is set to
  `TextInputSource::Commands` (`LynxView::set_text_input_source`), so a
  `keydown`'s default action in the engine is only movement and select-all:
  a Backspace deletes once, by its `beforeinput`.
- **Focus.** The engine's focus decides the proxy's. A state that newly
  focuses a host focuses the textarea, and a canvas `pointerup` focuses it
  again when the user had moved focus elsewhere in the page while the host
  stayed focused. While it has focus the canvas's `mousedown` is prevented,
  so a press on the canvas does not take focus from it (which would end an
  open composition) and the engine decides whether the press blurs its host.
  Focus that leaves the textarea for something else finishes an open
  composition and leaves the engine's focus alone.

`EditContext` is the recorded follow-up, with the limitations listed in the
design document.

## Synchronization and rendering

The private document lives on the Lynx main Worker outright, owned by the
realm that created it; commits publish
an immutable frame the Render Worker composes, and changes travel the other
way as ordered commands. A JavaScript turn therefore cannot expose partial
mutation or stall the last published frame. One lost-wake-safe event signal
carries everything back from the Lynx main Worker: it wakes a Promise whenever
core queues an engine event *or* wants a frame drawn, and the Render Worker's
loop answers each wakeup with one `BobcatRenderer::pump`. That stays one
method and takes both turns in order — `Painter::pump` draws the frame the
canvas painter owes, then `LynxView::pump` services the host's resources and
hands back the lifecycle events. The painter goes first deliberately: the
frame a view committed before a fatal event reaches the canvas on the turn
that reports it, with nobody left to ask for another frame.
The same signal is what this Worker arms for *itself*, because the
painter draws here and wakes nobody on its own: a pointer or a resize that
arrives while the loop is parked applies immediately and then arms the signal
so the turn it owes actually happens. A frame the turn leaves owed is not
armed at all — `owesFrame()` says so, and the loop takes it at the next
display frame instead, which is `requestAnimationFrame` where a Worker is
given one. No frame clock stands between a commit and the canvas. The clock is
the continuation's alone: while `owesFrame()` reports that the painter still
has a frame to put on the canvas, the loop waits for the next display frame
instead of the engine signal —
`requestAnimationFrame` where a Worker is given one, a frame-interval timer
where it is not — because drawing faster than the compositor shows is waste. A
realm timer is not this loop's to wait out either: the engine waits its own
out and arms this signal when the entry it ran commits.
An animation therefore crosses nothing. `pump` takes no argument: the animation
timeline is core's own `web_time` clock, read once per frame on the Render
Worker after the canvas surface hands over an image. `requestAnimationFrame`'s
`DOMHighResTimeStamp` would be taken on the page's main thread, before this
Worker is woken and on a different time origin than its `performance.now()`,
so it is not the better reading it appears to be. Script completion therefore
does not poll and does not depend on a frame clock, so a hidden page cannot
strand a `load` Promise merely by suspending drawing. The UI facade, nested VM Worker startup, and built-in
QuickJS adapter impose no wall-clock deadline on loading or execution. Fetch,
VM initialization, and script errors are still reported normally; work that
never completes remains pending until the worker fails or the view is
disposed.

The release Wasm build uses `panic=abort`. Script-visible node IDs and mutation
preconditions are checked before entering the DOM, producing JavaScript errors
without a Rust panic. An unexpected internal panic remains fatal. Nothing
unwinds, so a one-time, process-wide panic hook reports it before the Worker
aborts, and both engine Workers register with it: each reporter names its own
thread. A panic on the Lynx-main Worker reaches every view on it as a
`Panicked`, which ends the view. A panic on the worker-realm Worker reaches the creator of
every worker still on it as that worker's `Failed`, and sets a flag the
Lynx-main Worker reads before each `Start`, so a `new Worker` constructed after
the trap fails at once with an `error` event instead of being sent to a thread
that will never read it. Native builds report the same way once the worker
thread's loop unwinds. One race remains on both targets: a `Start` sent before
the flag was set and not yet read by the worker thread when it traps is in no
report table, so that worker's creator hears nothing, and if it is the BTS the
view's release waits for its `disposed` indefinitely.

JavaScript `postMessage` is only the browser host boundary: initial canvas
transfer, URL-based requests, resize, lifecycle, and result/error delivery. On
the canvas path it is not a serialized DOM mirror or reconciliation protocol.
The native element mode below adds one message that is: the element
operations the painter sends its host.

### Native element mode (`native-element-render`)

The cargo feature `native-element-render` (off in the default package) lets a
page be shown as HTML elements instead of a canvas. The engine still styles,
lays out, hit-tests, routes gestures and scrolls on its Workers; the Render
Worker's painter is built over `DrawTarget::native_elements` and creates no
GPU device (`crates/terminus`'s `native` module, `docs/terminus-architecture.md`,
"Native element output").

- Build: `node scripts/build.ts --native-element-render` in
  `crates/bobcat-wasm` passes `explorer-module,native-element-render` to the
  one wasm-pack call. The default build passes `explorer-module` alone.
- Facade: `BobcatCanvas.create(element, { nativeElementRender: true })` takes
  any `HTMLElement` that is not a canvas. The init message then has no
  canvas and carries `nativeElementRender: true`; the canvas path's init
  message is unchanged. `BobcatRenderer::create` takes
  `canvas: Option<OffscreenCanvas>` and a trailing
  `native_elements: Option<Object>`, so its signature is the same with and
  without the feature; a build without the feature refuses a sink with an
  error that names the feature, and passing both or neither is an error.
- Worker side: `BrowserElements` (`src/native_elements.rs`) implements the
  host by calling one method of the sink `createNativeElementSink`
  (`js/native-elements.ts`) per host call, with primitive arguments only: an
  element is its `NodeId` bits as a number (exact below 2^53; `0` is none), a
  kind is `0` Box, `1` Inline, `2` Text, a style is `Style::write_css`'s text.
  The sink collects one turn's operations in one flat array and posts it as
  one `bobcat-native-elements` message at `flush`; an empty turn posts
  nothing, and `clear` is posted at once, dropping operations still waiting.
- Page side: the facade's `NativeElementTree` applies each message inside an
  open shadow root of the element, in a container sized to the viewport that
  takes no pointer events, so input still reaches the element the facade
  listens on. A Box is a `<div>` with `position: absolute; box-sizing:
  border-box` at `left = rect.x - parent_border.x`, `top = rect.y -
  parent_border.y` and the engine's width and height, styled by the
  engine's CSS text; an Inline is a `<span>`; a Text is a Text node. Every
  Box being positioned, `z-index` applies to each and siblings paint in the
  positioned order; the UA sheet gives Lynx elements `position: relative`
  (`crates/bobcat-core/src/main/tree/ua_sheet.rs`), so this matches the
  engine for them, but a box the engine treats as non-positioned (an author
  `position: static`) paints in the engine before its positioned siblings
  and ignores `z-index` outside flex and grid items, while the browser
  paints it with them in tree order and applies its `z-index`. A
  replaced image element gets an `<img>` as its first child, its source
  resolved against the URL of the latest load (`document.baseURI` before
  any). A computed `overflow-x`/`overflow-y` of `scroll` or `auto` is
  written as `hidden`, and the engine's scroll offsets are written to
  `scrollLeft`/`scrollTop`, so the page never scrolls an element itself.

Not working in this mode: image sources the engine serves from its own
registry (a ZIP's members, registered blobs) do not load in an `<img>`; the
browser lays out the text inside each box, so line breaks can differ from
parley's; transform and opacity animations sampled on the painter do not reach
the elements between commits; `position: fixed` / `sticky` re-anchoring under
scroll, canvas placeholders, video frames, and filters or masks HTML cannot
express are not handled. The shadow root stays on the element after
`dispose` (a shadow root cannot be removed), only the container is removed.
`scripts/native-elements.test.ts` tests the sink and the tree over a fake
DOM; nothing has run this mode in a browser yet.

The workspace pins `wasm_thread` to the upstream `spawn_from_worker` change.
The crates.io release forwards nested spawns to a parent protocol handler that
an explicitly-created Render Worker does not have; the pinned implementation
creates the nested module Worker directly. Core selects
`wasm_thread::Builder` with `cfg(target_arch = "wasm32")`; native builds select
`std::thread::Builder`.

## Linear memory

Every Worker of an instance runs on one shared `WebAssembly.Memory`: 32 MiB
initial, 1 GiB maximum (`.cargo/config.toml`). A shared memory never shrinks,
so the initial size is memory every page keeps whether it uses it or not. The
allocator is the standard library's for this target, `dlmalloc` behind one
spin lock: it takes the initial memory above the static data (about 2.2 MB
with the Render Worker's 1 MiB stack) as its first chunk, and past it grows
memory by the 64 KiB page an allocation needs, every other allocating thread
spinning on the lock during each `memory.grow`.

Measured on 2026-12-08 in Chrome at 390×844, device-pixel ratio 3: 32 MiB
holds the Explorer homepage and 26 of the 32 showcase bundles without
growing; the heaviest, ten-thousand-long-list, ends at 86.9 MB. With no
initial size, page-at-a-time growth delayed first paint by 3–6% on the cards
whose heap grows by tens of megabytes; with 32 MiB only the first paint of
ten-thousand-long-list stayed slower than with a fixed 128 MiB, by 2.9% (28
rotated runs, p = 0.007). An allocator of our own that grows memory 2 MiB at a
time removed that difference and let light pages use 14–22 MB; by user ruling
of 2026-12-08 the standard library's allocator was kept instead.

Each Worker core spawns takes its stack and its TLS block from that heap when
it starts. The stack is sized per thread: core writes the size a thread asks
for into its Worker script's URL fragment (`#stack-size=<bytes>`), which
`js/dom-worker.ts` passes to wasm-bindgen's `initSync`; a thread that asks for
none gets wasm-bindgen's 2 MiB. Stylo's workers ask for the 512 KiB its
traversal is written for (`STYLE_THREAD_STACK_SIZE_KB`, their native size too)
and `bobcat-alarm` for 256 KiB. `bobcat-main` and `bobcat-workers` keep
2 MiB, since QuickJS allows itself 1 MiB of stack below the point where its
runtime was created. Linear memory has no guard page, so a thread that
overflows its stack writes over the heap below it instead of faulting; a size
here is the most the thread may ever use. When a thread's work returns,
`js/dom-worker.ts` calls `__wbindgen_thread_destroy`, which frees its stack
and TLS block, before the Worker closes: every load ends the previous group's
two Workers, and without the call each load kept their 4 MiB. Heap values
the thread kept in thread-locals stay allocated, because the standard library
runs no thread-local destructors on this target, so no engine thread may end
with a thread-local that reaches page state. The trap reporters
(`crates/bobcat-core/src/threads.rs`) are the case that did: each view's
reporter on `bobcat-main` holds its outbox, from which the page's committed
frames, image registry, performance records and resource scope are
reachable, and it now leaves the list when the view's task ends, as the
worker thread's does when that thread's loop returns. Before that, every load
kept the previous page: 0.2 MB a load for the Explorer homepage, about 2 MB
after a page of 5,000 list items. Over 30 loads of the homepage the live heap
now stays at 12.0–12.1 MB and memory at 32 MiB; what an ended thread still
leaves is about 1 KB of its own thread-locals.

## Build and isolation

Build the browser package with:

```sh
pnpm --filter bobcat-wasm build
```

The build script probes Clang by compiling a Wasm object with the complete C
target-feature set, including `-mbulk-memory-opt`, and then verifies `llvm-ar`
can archive that object before starting Cargo. Apple clang has no WebAssembly
backend; on macOS install Homebrew LLVM (`brew install llvm`). The script finds
the standard Homebrew locations automatically. Set `BOBCAT_WASM_LLVM_BIN` to
another LLVM `bin` directory, or set `CC_wasm32_unknown_unknown` and
`AR_wasm32_unknown_unknown` to override the compiler and archiver explicitly.

The package invokes `wasm-pack` for the `web` target. Release builds use the
workspace-pinned Binaryen 132 `wasm-opt` with `-Oz`; the build rejects any
other version rather than falling back to wasm-pack's older downloaded copy.
Every Rust/LLVM feature in `.cargo/config.toml` has an explicit Binaryen
counterpart, including threads, bulk memory, extended const, multivalue,
nontrapping float-to-int, reference types, SIMD, relaxed SIMD, sign extension,
and tail calls. Generated glue and Wasm live under
`crates/bobcat-wasm/pkg/`. The facade and the two Worker entries are
TypeScript in `crates/bobcat-wasm/js/`; after wasm-pack the build
emits them with TypeScript 7 into `dist/`, the facade's declarations included
— after, because the Workers are typed against the glue it generates. Neither
directory is checked in.

The `wasm32` target disables Parley's `complex-scripts` feature, while native
targets retain it. This keeps grapheme segmentation, shaping, and ordinary
Unicode line breaking, but omits ICU's CJK and Southeast Asian segmentation
dictionaries from the browser binary. Chinese and Japanese ordinary line
breaking remains available; Thai, Khmer, Lao, and Myanmar text can instead
fall back to cluster-level emergency breaks in constrained boxes, and their
intrinsic minimum width can be larger than with dictionary segmentation.

The browser target enables `parking_lot_core/nightly`; with Wasm atomics this
selects atomic wait/notify instead of the generic Wasm parker that panics on
contention. The workspace's pinned nightly and `.cargo/config.toml` rebuild
the threaded standard library and enable the Chrome-135 target feature set.

Shared memory and Wasm threads require a cross-origin-isolated page:

```text
Cross-Origin-Opener-Policy: same-origin
Cross-Origin-Embedder-Policy: require-corp
```

`packages/github-pages/src/coi-service-worker.ts`, built to
`coi-service-worker.js` beside the page, provides those headers
for the demo. With `require-corp`, remote scripts and future image/font/bundle
resources must satisfy CORS or a compatible Cross-Origin-Resource-Policy.

The Pages shell exposes its Canvas and Lynx XML workspace views through the
`tab` query parameter. The XML view loads `demo.lynx.xml` into a text editor and
submits edits through a same-origin Blob URL. It creates and transfers the DOM
canvas only for the first render, registering its font container and default
family once. Every submit is one `loadLynxXml` on that warm canvas, rebuilding
only the native `LynxGroup` and its one `LynxView`; the Render Worker,
OffscreenCanvas, Wasm instance, Stylo worker count, and retained font bytes
stay — the Stylo workers themselves belong to the group and are rebuilt with
it. The Blob URL is
revoked only after `loadLynxXml` settles.

Synchronous GPU readback remains absent because browser WebGPU map completion
is Promise-driven; native capture blocks on device polling. Browser capture
requires a separate asynchronous facade API.

## Rendering check

The one check that draws the browser build in a browser is a local command:

```sh
pnpm --filter bobcat-wasm build
node crates/bobcat-wasm/scripts/render-check.ts
```

It serves the package's `pkg/` and `dist/` and a Lynx XML card from
`127.0.0.1` with the COOP/COEP headers above, so the page is
cross-origin isolated and a secure context, starts Google Chrome headless
(`--headless=new --enable-unsafe-webgpu`) with its DevTools protocol on a
port of its own, and reads screenshots back over Node's `WebSocket`, with no
browser-automation dependency. The card draws a still PNG it generates (an
opaque half and a half at 50 % alpha) in an `<image>`, `fast-forever.gif` in
an `<image>`, and `rgb-twice.gif` (from
`crates/bobcat-resources/tests/fixtures/animated/`, two plays stated) twice:
as a CSS `background-image`, a URL picture that plays the file's count, and
as an `<image loop-count="1">`, a picture of the element's own. An `<image>`
without `loop-count` loops forever whatever the file states, so a check
that a picture comes to rest needs one of those two. The check asserts that
the still image's two halves are the expected colours over the white page,
that both finite pictures rest on the last frame — blue over its left half,
green on its right — in four screenshots spread over 750 ms, longer than
that frame is shown within a loop, and that the looping one is seen in both
of its colours. A fifth cell is a muted, looping `<video>` of
`crates/bobcat-resources/tests/fixtures/video/rgb.mp4` (red, green, blue,
0.4 s each, H.264 tagged BT.709), which the card plays as it renders; a
muted play needs no gesture. Once its first frame is drawn every screenshot
of the cell is one of the clip's three colours, and all three are seen. `--repeat <n>` runs it that many times, each in a fresh
browser, and fails if any run does; a failed run prints the console of the
page and of every Worker it started (`--console` prints it always), which is
where the resource system's notes go. `--package <dir>` serves another
build's `pkg/` and `dist/` (an older build fails the animation checks and
passes the still one), `--out <dir>` keeps the screenshots, and `CHROME` or
`--chrome` names the browser, by default where macOS installs Google
Chrome.

CI does not run it. It needs a WebGPU adapter in headless Chrome, and the
engine refuses to run without one; CI's Ubuntu runner has no GPU, and
running the check there on a software adapter has not been tried.

Source mapping and registration live in the complete `bobcat-source` crate,
including its XML and web binary parsers, with no Cargo feature flags.
The `loadLynxXml` API continues to accept XML responses only.
The one-shot response adapter preserves final-URL fragments and reports
background presence without registering its body. Host PageConfig stays authoritative.

`loadTemplate(url)` fetches XML or a binary web bundle with a 16 MiB response
bound and delegates decoding, configuration and StyleInfo registration to
`PageSource`. A native `.lynx.bundle` and a missing root entry retain the
shared parser's errors. The renderer uses the input URL as the resource
base and the bundle configuration for that view; subsequent raw XML loads
still use the host configuration.

Both Pages tabs use the same two-column workspace. Canvas provides an optional
local ZIP picker and an entry template URL field. Without a ZIP, clicking
**Load template** calls `loadTemplate` to fetch the URL directly; relative URLs
resolve against the document base URL. A `zip:///` URL requires a selected ZIP.
With a ZIP selected, the entry can be a `zip:///` URL, a ZIP-root-relative path,
or a full URL whose decoded pathname exactly matches an archive member. Pages
passes the ZIP bytes and absolute entry URL to `loadZip`; relative paths receive
a `zip:///` base. The Render Worker delegates decoding,
entry selection and resource registration to the platform-independent
`bobcat-source::ZipSource`; Pages contains no ZIP parser or storage layer.
The COOP/COEP service worker remains responsible only for browser isolation.

`ZipSource::page` applies `PageSource` to the selected member (strict UTF-8 XML,
or a web binary with a root entry). `register_with`
moves the files into `bobcat-resources` under the entry URL's origin and their
ZIP-root paths. Relative resources resolve from the entry's directory; matching
absolute URLs also use the registry, while other URLs follow the embedder's
ordinary transport policy. The shared decoder enforces 64 MiB compressed,
128 MiB actual decompressed output and 4096 entries, rejecting unsafe paths,
duplicates and symlinks. Stored/deflated, single-disk ZIPs are supported;
ZIP64 archive directories are outside this bounded package format.

Each browser page receives a separate `Resources::new_scope()`. Registrations
stay alive for delayed image loads, and image caches and completion queues
cannot leak an old ZIP's images into a replacement using the same paths. IO
workers, the browser image decoder and native disk cache remain shared. The
previous page stays usable if ZIP or template parsing fails before replacement;
retiring a view releases its scope once outstanding resource work completes.
ZIP tests live in bobcat-source and run in native CI and the existing Wasm test
step. CI's `browser` job builds the site on every run and, on a push to
`main`, its `deploy-pages` job publishes that same build.

The **Expand** button sits in the preview heading outside the canvas and hides
the active source panel. **Restore** or Escape returns to the split layout,
preserving the selected ZIP, entry text and XML edits. Both tabs share the
expanded state, and the existing ResizeObserver resizes the warm canvas.
Narrow screens stack the source and preview panels vertically.
