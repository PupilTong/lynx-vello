# crates/bobcat-core

Part of the agent guide; the root [AGENTS.md](../../AGENTS.md) holds the
mission, the standards and dependency policies, the workspace map, the
toolchain and testing. Read this file before reading or changing code under
`crates/bobcat-core`. Paths in backticks are relative to the repository root.
Its topics are listed under Topics below; read the ones a task touches.

The unified native runtime core. Source layout follows the ownership
boundaries. `main/` is everything on the Lynx main thread: `page.rs`'s view
page and what it adds to the realm driver, `quickjs.rs`'s script engine,
`runtime/` for realm integration, `workers.rs` for the `Worker` class, `tree/`
for Lynx page policy.
`background/` is the `bobcat-workers` thread and its worker realms. `view/` is
the public view facade, `paint/` the `Painter` facade: its link to one view
(the publication watch, the seat's mailbox, the events it sends to main) and
Lynx's gesture policy (`LYNX_GESTURES`) with the provenance of the scroll
physics. The engine half it wraps — the input router, the scroll kinematics
and the motions run over the scroll intents (Lynx's `autoScroll` among them),
the image protocol and the GPU target — is `terminus`'s `painter/`, reached
through `terminus::link::painter`. `link.rs` is
the one channel set a view spans its two threads with, `jobs.rs` the engine
thread itself — its scheduler and its job queue — `lifetime.rs` the task set,
token and latches a view and a worker are both built from, `realm/` the one
constructor every realm is opened with (`mod.rs`'s `open_realm`, which
installs the `RealmCore` members and then the host modules its caller
passes), a realm's `ShadowRealm` children (`child.rs`), the one driver a
view's page and a worker share (`owner.rs`) and the
table per realm kind their failures are reported by (`policy.rs`), `timers.rs`
and `clock.rs`/`alarm.rs` the timer machinery both realm kinds share,
`future.rs` the per-realm table the `Future` class is written over, `fetch.rs`
the one member a realm fetches a URL through, `esm.rs` the built-in module
table both runtimes register (`BUILTIN_MODULES`), `build_runtime` that
registers it, and the engine's module names and reserved prefixes, `script.rs`
the sanitized error a failure is reported with, `style.rs` the
`PreparsedStyleSheet` vocabulary, `resource.rs` the host protocol,
`network.rs` the public `network` module (a worker realm's connections,
`docs/network.md`), `performance/` the public `performance` module — the Lynx-shaped
`PerformanceEntry` types, the per-view `PipelineRegistry` every thread of a
view writes its marks into, the host members both realm kinds' `lynx.performance`
is written over, the two job monitors in `monitors.rs` (the long task
monitor `run_job` times every job for, and the JS blocking monitor over the
enqueue instants `WorkerMessage`s carry), and the memory monitor in
`memory.rs` (each script runtime and the document's element arena read by
its own thread on the monitor's interval); all three off unless the
embedder turns them on, and reported to it alone; `resource.lazyBundle`
entries, which `fetch.rs`'s `fetchResource` times (one relaxed load while
nobody observes `resource`, a `timed` flag on `SourceRequest::Fetch` and the
fetcher's `FetchOutcome` otherwise), reported to the embedder and to the BTS
of the realm that fetched; and each `<frame>` card's completed load, which
`LynxView::pump` writes as JSON and sends the card's realm as the frame's
`loadmetrics` (`ToMain::FrameLoadMetrics`, `bobcat:frame-boot`'s
`__BobcatLoadMetrics`); see
`docs/performance-observation-design.md`, and `main/runtime/pipelines.rs` for
the main-thread flush binding — and
`threads.rs` what the engine's threads are spawned and joined with
(`ThreadBuilder`, `ThreadJoin`), and `observer/` the `bobcat-observer` thread: the per-group thread
that runs while a view's DOM has a consumer, started on the embedder thread,
the messages it receives and its loop (`docs/accessibility.md`).

## Topics

- [Public surface and the two engine threads](docs/public-surface.md) — the
  public surface and the two engine threads (`jobs.rs`, `lifetime.rs`,
  `realm/owner.rs`).
- [Resource protocol, stylesheets and ESM loading](docs/resource-protocol.md) —
  the resource protocol, stylesheets and ESM loading (`esm.rs`).
- [Realm, document and boot](docs/realm-boot.md) — the realm (`open_realm`), the
  document, boot, the boot report (`main/boot_report.rs`) and the code cache
  (`code_cache.rs`).
- [Painter, frames, pacing and images](docs/painter.md) — the `Painter`, frames,
  pacing and images, the commit image reports hold for the painter's next
  frame post (`main/runtime/commit_policy.rs`, `paint/frame_posts.rs`), and
  the placeholder canvases' presenter (`paint/canvas_pictures.rs`).
- [Workers, the BTS and cross-thread messages](docs/workers.md) — Workers
  (`main/workers.rs`), the BTS and cross-thread messages.
- [The host module, realm construction and ShadowRealm](docs/host-module.md) —
  the host module, `open_realm` (`realm/`) and `ShadowRealm` children
  (`child.rs`).
- [Network connections](docs/network.md) — `bobcat_core::network`
  (`network.rs`): the worker realms' `WebSocket` and `EventSource`, the
  `bobcat-internal:network` members, the route through
  `ResourceFetcher::connection` and back as `WorkerMessage::Connection`,
  and what `Release` means.
- [The frame element](docs/frame.md) — the `tree::frame` component and the
  `bobcat:frame`/`bobcat:frame-boot` modules.
- [The Element PAPI runtime](docs/element-papi.md) — the Element PAPI members
  that answer with a list, `__SetInlineStyles`, `__CreateList` and the list
  placeholder members (`createPlaceholders`, `releaseElement`), `__SetCSSId`
  and `Document::drop_element`.
- [Events, observers, exposure and layout events](docs/events.md) — events, the
  IntersectionObserver primitive and the realms' binding of it
  (`main/intersection.rs`) under `lynx.createIntersectionObserver`, Lynx
  exposure (`main/exposure.rs`) and layout events (`main/layout_change.rs`).
- [Page policy: tags, text and the UA sheet](docs/page-policy.md) — Lynx page
  policy in the `tree` module (`tree/lib.rs`, `ua_sheet.rs`): tags, text, the
  UA sheet, the sources of the `image` and `svg` elements
  (`tree/image_sources.rs`), the Lynx `svg`'s document tag `lynx-svg`, the
  Lynx `input`/`textarea`'s `x-input`/`x-textarea`, and the mapping
  (`tree/lynx_svg.rs`, `tree/text_field.rs`, `tree/tag_map.rs`) and the `video`
  element (`tree/video.rs`), which `bobcat-core` owns and `terminus` does
  not.
- [Accessibility](docs/accessibility.md) — the accessibility tree on a view:
  `LynxView::set_accessibility_active`, `LynxView::accessibility_action` and
  `EngineEvent::AccessibilityUpdate`, the observer thread that derives the
  updates (`observer/`), the messages the document thread sends it and the
  publishing point in `settle_entry`, the Lynx vocabulary given to
  `terminus` as DOM data (the `tap` activation name, the default `role`
  attributes of `image`, `lynx-svg`, `list` and `list-item`;
  `main/tree/accessibility.rs`), the actions
  (`main/runtime/accessibility.rs`), the `accessibility-*` attributes not
  supported by ruling, and what is not built.
- [Devtools](docs/devtools.md) — the `devtools` cargo feature's CDP backend
  (`devtools/`, `main/runtime/devtools.rs`): the session and sink, message
  routing to `bobcat-main` and to workers, the `Target`, `Runtime`, `DOM`,
  `CSS` and `Overlay` domains, the hook sites and their cost, the lifetime
  rules, and what is not done.
- [The Canvas 2D API](docs/canvas.md) — the canvas members of
  `bobcat-internal:host` in every realm kind, called by the built-in
  modules and an embedder's native-module ES module (`lynx:<name>`); the
  engine gives cards no canvas API: the per-realm table (`canvas/`),
  `canvasTransferControl` in the MTS realm, moving a canvas between realms
  by token, the `transferControlToOffscreen` UI method, the per-entry flush
  and commit, pixel reads, the color and font strings (parsed by
  `terminus`'s 2D context), and the deviations. A
  change to a canvas member's name, parameters or answer changes what
  embedder modules are written against: update
  `packages/bobcat-element/src/canvas-host.d.ts` and the member list in
  `docs/canvas.md` in the same change.
