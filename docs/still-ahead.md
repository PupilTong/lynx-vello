# Still ahead

Linked from the Workspace map of the root [AGENTS.md](../AGENTS.md).

What the runtime layer does not implement yet, each recorded with the code that
would host it:

- **The entry-name CSS guard, by ruling.** css-id scoping is implemented,
  and a lazy bundle's CSS is its `CSS` custom section, which the card adopts
  page-wide through `__LoadStyleSheet('CSS', bundleName)` and
  `__AdoptStyleSheet` (user ruling 2026-10-13: no isolation between a
  card's sheet and a lazy bundle's). Absent by that ruling: web-core's
  `l-e-name` / `:not([l-e-name])` entry-name guard, `__SetCSSId`'s
  `entryName` (ignored), and the adoption of a lazy container's own
  `StyleInfo` (registered, never adopted); a container built by an encoder
  older than lynx-stack #4142, whose CSS is in `StyleInfo` alone, is not
  supported (user ruling 2026-12-01). `__QueryComponent`/`QueryComponent`
  is not implemented (`docs/tracking/deviations.md`).
- **The sequential `lynx.fetchBundle` ordering case across MTS and BTS.**
  Concurrent in-flight `SourceRequest::Fetch` requests for the same resolved
  URL within a scope are now coalesced in `crates/bobcat-resources/src/sources.rs`
  (`Shared::in_flight_fetches`), so simultaneous MTS and BTS
  `lynx.fetchBundle` calls share one transport fetch and one container install
  and settle together instead of racing separate requests. However, the
  sequential case where BTS finishes `fetchBundle` and posts its patch before
  MTS calls `lynx.fetchBundle` remains open (unlike `web-core`'s pre-created
  `#bundleLoadCache` in `LynxViewInstance.ts`).
- **The list surface.** `crates/bobcat-core/src/main/tree/list.rs` carries
  what a UA sheet can say about `list` and `list-item`: the scroll axis, the
  `list-type` layout modes (`flow` = grid, `waterfall` = `grid-lanes`), cells
  virtualized by `content-visibility: auto` with a `100cqh` estimate fallback,
  the `span-count`/`column-count`/`sticky-offset`/
  `estimated-main-axis-size-px` `attr()` declarations, sticky cells under a
  `sticky="true"` list (`sticky-top`/`sticky-bottom` on either axis) and
  `item-snap`/`paging-enabled` scroll snapping. The span registration
  defaults to one; `span-count` takes precedence over `column-count`, and the
  track count is at least one. Sticky offsets are numeric pixels clamped at
  zero. Cell estimates feed `contain-intrinsic-size` directly, require
  nonnegative numbers, and yield to remembered sizes. Underneath it, the data
  protocol — `__SetAttribute(element, "update-list-info", …)` — delivers a
  compiled `<list>`'s cells as real element children. `<list>` is a
  `terminus::link::CustomElement` with five UI methods and the
  `scrolltoupper`/`scrolltolower`, `scrolltoupperedge`/`scrolltoloweredge`
  and `snap` events. Still missing: cell recycling, `layoutcomplete`,
  `scrollstatechange`, `scroll-event-throttle`, `need-visible-item-info`
  (`attachedCells`), `getScrollInfo` and the scrollbar rules
  (`docs/tracking/deviations.md`).
- **Gesture detectors and the arena.** `crates/terminus/src/painter/gesture.rs`
  has no fling or velocity, no `consume-slide-event`, no per-element
  `GestureDetector`/arena relations, no `auxclick` or `contextmenu`, and no
  boundary change for a still pointer that a scroll or a layout change moves
  under another node (`click`, `dblclick`, `:active`, `:hover`, the
  compatibility mouse events and the boundary events are built); `tapSlop` is
  the default 50 px rather than the page config's.
- **The rest of the `<image>` element surface.** `src`, `placeholder`,
  `mode`, `auto-size` and `blur-radius` work, `load` (with the bitmap's
  natural size) and `error` fire, non-bubbling, through the component-event
  queue, and an animated `src` plays under `loop-count` and `autoplay` with
  its four methods and three events; `cap-insets` does not.
- **The rest of the `<video>` element surface.** `src`, `loop`, `muted` and
  `object-fit`, the `play` and `pause` UI methods and the `firstframe`,
  `ended` and `error` events are built (`docs/picture-source-design.md`,
  "Video"). Not built: the `volume`, `speed`, `mode` and
  `timeupdate-interval` attributes (ignored), the `stop` and `seek` UI
  methods (code 3), and the `playing`, `paused`, `stopped`, `timeupdate`,
  `looped` and `buffering` events (never fired). `play` answers at once
  rather than when playback starts. Linux has no player, so every video
  there fires `error`; on macOS a video's orientation (its track's
  `preferredTransform`) is not applied.
- **UI methods other than `boundingClientRect`, `scrollIntoView`,
  `scrollTo`/`scrollBy`, `focus`/`blur`, `selectTab`, a swiper's `scrollTo`,
  a `scroll-view`'s `scrollTo`/`scrollBy`/`getScrollInfo`, a `list`'s
  `scrollToPosition`/`scrollBy`/`getScrollContainerInfo`/`getVisibleCells`,
  an `x-refresh-view`'s `finishRefresh`/`finishLoadMore`/`autoStartRefresh`,
  a scroll coordinator's `setFoldExpanded`, a `text`'s `getTextBoundingRect`,
  an `image`'s four animation methods, a `video`'s `play`/`pause`
  and a dialog's `show`/`showModal`/`close`/`requestClose`.** Those dispatch
  by name (`boundingClientRect`, `scrollIntoView`, CSSOM-View's
  `scrollTo`/`scrollBy` and `focus`/`blur` on every element, where `focus`
  focuses a `contenteditable` editing host and `focus` and `blur` answer
  code 0 and change nothing on an element that is not one, `selectTab` on
  the two pager tags only, `scrollTo({index, smooth})` on `x-swiper` only,
  the three scroll methods on `scroll-view` only, where they shadow the
  standard two, the five list methods on `list` only, whose `scrollBy`
  shadows the standard one, the refresh view's three on `x-refresh-view`
  only, `setFoldExpanded` on `scroll-coordinator` and `x-foldview-ng` only,
  `getTextBoundingRect`, `getSelectedText` and `setTextSelection` on `text`
  only, the animation methods on `image` only, `play` and `pause` on `video`
  only, the dialog's on `dialog` only) through
  `__InvokeUIMethod`; every other name — a `scroll-view`'s
  `takeContentScreenshot`,
  a `list`'s `getScrollInfo`, a scroll coordinator's
  `getScrollInfo`, a `video`'s `stop` and `seek`, `requestUIInfo`,
  `takeScreenshot` (no pixel readback) and the rest of the per-component
  catalog — answers code 3, `METHOD_NOT_FOUND`. The rect itself ignores
  transforms and never flushes. The focus model has no `tabindex`, no
  `:focus-within`, no `:focus-visible` and no sequential focus navigation.
- **The text `layout` event.** The per-line ranges `seldon`'s
  `TextBlock::lines` reports have no delivery path.
- **`rpx`-aware view/device policy** and the rest of the `<list>` component
  (cell recycling, `layoutcomplete`, `scrollstatechange`; the layout mapping,
  virtualization, sticky cells and snapping are UA rules already, and the
  scroll events and five UI methods are built).
- **Animated image frames off macOS.** Only `ImageIO` decodes an animated
  image's frames by index; gdk-pixbuf and the browser's `Image` decoder answer
  the first frame (`docs/picture-source-design.md` step 5 takes up the
  browser). No `region-to-decode` and no `blur-radius` post-processing.
- **Canvas for cards** (`crates/bobcat-core/docs/canvas.md`, "Cards"). The
  engine gives cards no canvas API and no canvas globals. The Canvas 2D API
  exists as `canvas*` host members of `bobcat-internal:host` in every realm
  kind, declared in `packages/bobcat-element/src/canvas-host.d.ts`; a canvas
  moves between a view's realms by token (`canvasDetach`/`canvasAttach`),
  and a `canvas`'s `transferControlToOffscreen` UI method answers such a
  token through `__InvokeUIMethod` and the background thread's
  `SelectorQuery.invoke`. A card-facing API is an embedder's to write, in
  the ES module of a `NativeModule` (`lynx:<name>`, `NativeModule::esm`),
  which writes itself:
  - the class layer and Web IDL's argument conversions, since a member
    converts nothing;
  - a `DOMException` to throw the exception names the members answer,
    since no realm has one;
  - the values the members do not read back: `fillStyle`, `strokeStyle`,
    `shadowColor` and `font`;
  - `canvasDrop` of an entry once its object is collected, through a
    `FinalizationRegistry`.

  What the engine lacks for that route:
  - an image source other than a canvas, an image bitmap or raw RGBA8
    pixels: nothing decodes an image from a URL or from bytes;
  - `lynx:` modules in the MTS realm: `bobcat-main`'s runtime reserves the
    prefix (`crates/bobcat-core/src/esm.rs`, `build_main_runtime`), so the
    route covers the BTS and `Worker`s;
  - an `esm()` from the browser embedder: no native module `bobcat-wasm`
    registers supplies one and `BobcatCanvas.create` has no option that takes
    one, while `bobcat-core`'s `esm` path is the same on wasm32.
- **The rest of the canvas surface** (`crates/bobcat-core/docs/canvas.md`,
  `docs/terminus-architecture.md` "Canvas 2D context"). Not built:
  - A bitmap of a network image: `canvasBitmapFrom` takes a canvas or an
    image bitmap and `canvasBitmapFromPixels` RGBA8 pixels, with no `Blob`
    or URL source. It would decode through the platform decoder
    (`vant::ImageDecoder`; `BrowserDecoder` on wasm32) into a
    `terminus::link::html::canvas::Image`, from a host member in
    `crates/bobcat-core/src/canvas/members.rs`.
  - Encoding a canvas (HTML's `toDataURL`/`toBlob`/`convertToBlob`):
    nothing encodes an image. It would read the bitmap back as
    `canvasGetImageData` does (`Context2d::read_image_data`) and need an
    encoder; `vant::Platform` has a decoder and no encoder.
  - A `2d` context mode on the `<canvas>` element itself: the element has
    context modes `none` and `placeholder` only
    (`crates/terminus/src/html/canvas/mod.rs`); a `2d` mode would bind a
    `terminus::link::html::canvas::OffscreenCanvas` to the element's
    picture.
  - `x-canvas`, web-elements' deprecated wrapper: no component is defined
    for the tag (`crates/bobcat-core/src/main/tree/`).
  - The `bitmaprenderer`, `webgl`, `webgl2` and `webgpu` contexts: a
    context would be a new mode of the canvas entry in
    `crates/bobcat-core/src/canvas/mod.rs` over its own `Surface` texture
    (`crates/terminus/src/render/canvas.rs`, which is private to `terminus`,
    as the 2D context's is).
  - The context's `filter`, `letterSpacing`, `wordSpacing`, `fontKerning`,
    `fontStretch`, `fontVariantCaps`, `textRendering` and `lang`
    attributes; `small-caps` parses and is not drawn. They are
    `terminus::link::html::canvas::Context2d` state
    (`crates/terminus/src/html/canvas/context2d/`) with no host member.
  - Ink bounds for a bitmap color glyph (`sbix`/`CBDT` emoji): it draws,
    and `measureText` reads ink bounds from glyph outlines alone, so it
    adds none (`ink_bounds` in
    `crates/terminus/src/html/canvas/context2d/text.rs`).
  - A test that runs the wasm32 canvas path: the Render Worker's op queue
    (`terminus::link::render::canvas::drain`), which renders every canvas
    replay and readback on wasm32, and the parked `canvasGetImageData`
    wait (`crates/bobcat-core/src/canvas/mod.rs`, `ReadWait`) are compiled
    and run by no test.
- **Import maps, import attributes, JSON *ESM* modules and Lynx component-bundle
  imports.** Lazy containers themselves are implemented — `lynx.fetchBundle`
  plus `lynx.loadScript` on both threads, registered by the same
  `ContainerSources` a page is — and so is `require`'s own `.json` parse.
- **`nativeApp.loadScriptAsync`.** Its one caller is lynx-core's own
  `requireModuleAsync`, and this engine does not run lynx-core: the BTS's
  `lynx.requireModuleAsync` is implemented without it
  (`packages/bobcat-element/src/lynx-modules.ts`). `nativeApp.readScript`
  stays absent by design, because source text never becomes a JavaScript
  value here.
- **`AbortSignal.any`'s weak dependent set.** A dependent signal is held
  strongly by each of its sources until that source aborts
  (`packages/bobcat-element/src/abort.ts`). The standard's weak set, with
  its rule that a dependent stays only while it has `abort` listeners or
  abort algorithms, matters once something makes a dependent per request
  over a long-lived source; nothing here does, since there is no `fetch`.
  Building it means a `WeakRef` per dependent in the source and a strong
  reference from the source while the dependent has listeners.
- **What `WebSocket` and `EventSource` do not do yet.** Both are globals of
  every worker realm that imports `bobcat:websocket` and
  `bobcat:event-source`, the BTS included (`crates/bobcat-core/docs/network.md`).
  Not done:
  - The MTS realm and `ShadowRealm` children have neither class:
    `network::install` runs only in a worker realm's boot
    (`crates/bobcat-core/src/background/thread.rs`), and a worker's child gets
    no host module beyond the realm core (`crates/bobcat-core/src/realm/child.rs`).
    A main-thread route would be a `ChildHostModules` member set and an MTS
    host module beside `crates/bobcat-core/src/network.rs`.
  - No `Blob`, so `binaryType` is always `"arraybuffer"`
    (`packages/bobcat-element/src/websocket.ts`).
  - `Event`, `MessageEvent` and `CloseEvent` are exports of
    `bobcat:event-target` and not globals, and no realm has `DOMException`:
    `domError` throws an `Error` named after it
    (`packages/bobcat-element/src/event-target.ts`).
  - `lynx.EventSource`, lynx-core's class that native Lynx and web-core both
    carry, is not built
    (the BTS `lynx` object in
    `packages/bobcat-element/src/background-thread-runtime.ts` would carry
    it); which shape
    it takes is not ruled (`docs/tracking/deviations.md`).
  - A URL resolves against the view's base URL (`HostOutbox::base`,
    `crates/bobcat-core/src/network.rs`), not against the worker script's
    URL as the standards' API base URL of a worker would.
  - The native WebSocket client (`crates/bobcat-resources/src/transport/socket.rs`)
    connects directly with no proxy, sends no `Origin` and no cookie header,
    negotiates no extension, and limits an incoming message to tungstenite's
    defaults (64 MiB a message, 16 MiB a frame).
  - A native event stream holds one `bobcat-event-stream` OS thread for its
    life, and `withCredentials` has no effect there: this libcurl keeps no
    cookie store (`crates/bobcat-resources/src/transport/native.rs`).
  - Reconnection waits the stream's reconnection time with no backoff
    (`crates/bobcat-resources/src/connections.rs`, `run_event_stream`).
  - The browser adapters (`crates/bobcat-wasm/src/platform/socket.rs`,
    `fetch.rs`'s `open_stream`) are compiled and linted for wasm32 and run by
    no test, and `BrowserSockets` reports `sent` as soon as the browser's
    `send` accepted a message, so `bufferedAmount` falls then.
- **The rest of accessibility** (`crates/bobcat-core/docs/accessibility.md`).
  `bobcat-core` publishes AccessKit tree updates and runs `Click`, `Focus`
  and `ScrollIntoView`; `crates/bobcat-cli`'s headed mode on macOS hands
  them to `AppKit` through `accesskit_winit`, and its prompt prints the
  tree and runs the actions. Not built: the Windows and Linux adapters,
  which need a headed mode on those platforms first; in
  `crates/bobcat-wasm` the DOM mirror Chrome's assistive technology would
  read; `LynxAccessibilityModule`, the UI methods
  `requestAccessibilityFocus`, `fetchAccessibilityTargets` and `innerText`,
  and the events `activeElement`, `a11y-mutations` and
  `accessibilityaction`; text runs (`Role::TextRun`, character geometry) in
  `crates/terminus/src/accessibility/`; and rectangles for inline content,
  which has no `ElementBox` item in the box tree. The Lynx
  `accessibility-*` attributes and `a11y-id` are not supported, by ruling
  (2026-12-09): authors use WAI-ARIA `role` and `aria-*` attributes, which
  `crates/terminus` reads.
- **Devtools.** A first Chrome DevTools Protocol backend exists behind the
  `devtools` features of `crates/bobcat-core`, `crates/terminus` and
  `crates/quickjs-rust-bridge` (`docs/devtools-design.md`; the code is
  described in `crates/bobcat-core/docs/devtools.md`). Not built yet:
  - Transports and adapters (Chrome DevTools over WebSocket, Lynx DevTool over
    DebugRouter): the embedders', `crates/bobcat-cli` and `crates/bobcat-wasm`.
    No embedder enables the feature yet.
  - Screenshot, screencast and input injection: they need the `Painter` on
    the embedder thread, which the backend does not reach.
  - Breakpoints: the pinned QuickJS (`vendor/quickjs`) has no debugger API.
  - `awaitPromise` and side-effect-free evaluation (`throwOnSideEffect`) in
    `Runtime.evaluate` and `Runtime.callFunctionOn`
    (`crates/bobcat-core/src/devtools/runtime.rs`).
  - A Proxy's target and handler, and Map and Set entries, as structured
    data: they need a function in the QuickJS fork, exposed by
    `crates/quickjs-rust-bridge/src/implementation/devtools.rs`.
  - Editing the document or styles from the frontend
    (`crates/terminus/src/devtools/dom.rs` and `css.rs`, with their JSON in
    `crates/bobcat-core/src/devtools/dom.rs` and `css.rs`).
  - Style sheets announced as `CSS.styleSheetAdded`, with style sheet ids and
    source ranges on rules (`crates/terminus/src/devtools/css.rs`, over
    `crates/terminus/src/style/matched.rs`).
  - Console messages produced before attach or before `Runtime.enable`, kept
    and replayed (the realm's `ConsoleTap`, `devtools/runtime.rs`).
  - Interrupting running script (`Runtime.terminateExecution`), through the
    bridge's `InterruptHandle`.
  - `ShadowRealm` child realms as separate execution contexts; they share
    their parent's `ConsoleTap` (`crates/bobcat-core/src/realm/child.rs`).
  - The Network, Performance, Memory and Application panels: further domain
    files under `crates/bobcat-core/src/devtools/`.
- **The rest of native element output.** A painter can present to a
  `NativeElementHost` behind the `native-element-render` features of
  `crates/terminus`, `crates/bobcat-core` and `crates/bobcat-wasm`
  (`docs/terminus-architecture.md`, "Native element output";
  `docs/browser-wasm.md`, "Native element mode"). Not built yet:
  - A host on another platform (UIKit or Android views): an embedder's,
    implementing `bobcat_core::native::NativeElementHost`. The browser's
    HTML host is the only one.
  - Text laid out by the engine: the platform lays out the text inside the
    box the engine sized, so its line breaks can differ from parley's.
    Sending parley's lines would go in `crates/terminus/src/native/record.rs`
    and a new host call in `crates/terminus/src/native/mod.rs`.
  - Transform and opacity curves and scroll-driven animations the painter
    samples, which reach the host only at the next commit:
    `Painter::present_native` in `crates/terminus/src/painter/mod.rs`.
  - `position: fixed` and `sticky` re-anchoring under scroll: a fixed box
    inside a scroll container scrolls with it on the host
    (`crates/terminus/src/native/record.rs`, `native/present.rs`).
  - An atomic box whose box parent is an Inline entry is placed relative to
    an element that has no frame (`crates/terminus/src/native/record.rs`).
  - `PictureKey::Id` pictures (frame-written pictures, video frames) and
    canvas placeholders are sent no source
    (`crates/terminus/src/native/record.rs`); in the browser, image sources
    the engine serves from its own registry (a ZIP's members, registered
    blobs) do not load in an `<img>` (`crates/bobcat-wasm/js/native-elements.ts`).
  - Filters, masks and other paint the platform cannot express from the
    longhands `crates/terminus/src/native/css.rs` sends; the fork's `lynx`
    property set (`vendor/stylo/style/properties/lynx_properties.txt`) has
    no `perspective-origin`, `backface-visibility`,
    `outline-offset` or `overflow-wrap` longhand, so none is sent.
  - The face text is drawn with: the engine shapes text with the face its
    default family resolves to (the fonts an embedder registered), while the
    CSS text sent carries the computed `font-family`, so the browser can
    draw another face and break lines differently
    (`crates/terminus/src/native/css.rs`).
  - Work a native painter does not need: the paint walk still records its
    display list and compose program, the record is rebuilt in full at every
    commit, and a DOM text node's data is copied into an `Arc<str>` per
    commit because `Node` stores a `Box<str>` (`crates/terminus/src/paint/`,
    `crates/terminus/src/native/record.rs`).

See `docs/tracking/` for the behavior surface each of these is scoped against,
and `.claude/agents/` for the subsystem-scoped agent personas set up for this
work.

See `docs/runtime-architecture.md` for the runtime dependency graph, feature
boundary, private paint pipeline, and frame walkthrough;
`docs/style-architecture.md` and `docs/layout-architecture.md` contain the
style/layout ownership rules.
