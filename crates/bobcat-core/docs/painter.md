# bobcat-core: Painter, frames, pacing and images

Part of the agent guide for `crates/bobcat-core`; the index
[crates/bobcat-core/AGENTS.md](../AGENTS.md) lists the other topics, and the
root [AGENTS.md](../../../AGENTS.md) holds the mission, the standards and
dependency policies, the workspace map, the toolchain and testing. Paths in
backticks are relative to the repository root.

The core depends on `terminus` and re-exports one seam: the `input` module
republishes `terminus::link::Point2D` and
`terminus::link::input::{InputEvent, InputKind, PointerId, PointerKind, PointerPhase}`.
Wheel deltas there are viewport CSS pixels; converting physical-pixel, line or
page units is embedder policy. No document, node or hit-test result crosses.

**`Painter` is a standalone public object, not the view's**:
`Painter::new(DrawTarget, width, height, device_pixel_ratio)` builds one over a
target before any view exists, `attach(&view)` points it at a view, `detach()`
releases it. It holds only a watch receiver and a `Weak` on the view's seat
(the view's command sender plus its handle on the host's resource system, as
one releasable thing), so a view dropped under a painter leaves it showing and
capturing its last frame. One interactive painter per view, one *live* view per
painter: a second `attach` is `EngineError::PainterAttached`, refused by the
seat's weak count, which `Painter::attach` is the only place to downgrade; a
seat whose view is gone needs no `detach`. Attaching drops everything derived
from the previous view — adopted snapshot, scroll intents, gesture arena,
resolved pixels, the target's compose key, since commit ids restart at one
per document — rebases the frame clock onto the view's timeline
epoch, seeds the frame-post sequence past what has been serviced, and writes
its metrics into the seat's watch: **the painter owns device metrics**, and
that write is also what binds the view. Until then the view runs its realm and
holds what it commits; the first entry after the write publishes the newest
commit, at the painter's size, and then the `ScriptFinished` a boot that
finished meanwhile owes (`docs/realm-boot.md`). Detaching resets the same
minus the target and leaves the watch alone, so the last frame stays up while
the next page loads and the view it left goes on publishing. An offscreen
painter still captures that frame, which its target keeps. A window painter
renders a capture from its adopted frame, and detaching drops that frame, so a
detached window painter refuses a capture until it is attached and adopts a
frame again.

Every entry point first polls the link, adopting the newest `Published` with
the bitmaps it draws before noticing a view that has gone, so a commit published
in the release turn is still adopted. A commit whose bitmaps could not be
described in the same step — there was no store to ask — is not adopted, because
a frame indexes its store's bitmaps by draw order. The painter retains the newest frame and runs input routing,
gestures, compositor scrolling, composition and presentation inside the
embedder's own calls; vsync touches the OS only there. Commands needing the
live tree go to `bobcat-main`, which answers by publishing a later frame, so a
long JavaScript task cannot stop scrolling or re-presentation; only commits
publish, so a half-applied batch is unobservable. A scroll recomposes the
retained frame without a commit; the painter posts its offsets into the view's
`ScrollMailbox`, main adopts them at the marker with `scroll_to`, and recommits
only past a slot's `ScrollSlot::encode_window` or when the committed slot finds
the offset `recenter_due`. Embedders provide input, device metrics, OS initialization, a draw
target and IO primitives, and relay OS facts in
(`Painter::{dispatch_input, resize, set_occluded, refresh, pump, tick, capture}`
and `LynxView::pump`); they never start or steer the pipeline. An occluded
window draws nothing, and its `vsync` posts no frame for a held image commit
(below), so a host whose platform drops a window's contents calls `refresh()`
to have them drawn again. A window host also calls `refresh()`
when it learns of an output, adapter, display-mode or HDR change, since the
painter owns the surface and wgpu drops the present status: a window that has
presented an unchanged composition twice acquires no swap-chain image, so only
a refresh makes its next frame acquire, find a swap chain gone out of date and
present again. Engine events are
enqueued and wake the host through the group's `EventRequester` for the next
`LynxView::pump`: `ScriptFinished` (entry-module boot, reported once a
painter has bound the view and a frame is published), `StartupFailed`
(source/configuration/boot failure), `ScriptRunError` (main-thread app code
that threw, or a host call into the realm that failed — the entry's
evaluation, a module load, a `Future` settle, a page update, an animation
frame — during boot or after it), `ListenerFailed` (a listener that threw
during event delivery), `TimerFailed` (a `setTimeout` or `setInterval`
callback that threw when it came due), `WorkerThrew` (code in a worker's
realm threw, BTS included, and the worker still runs; a worker script or
imported module that cannot be loaded is reported here too), `WorkerEnded` (a
worker ended without being told to: its realm
could not be built, or the worker thread trapped), `Panicked` (the engine
panicked while it served the view), and the two diagnostics, `ScriptReported`
(a `lynx.reportError`, at level `"warn"`, `"error"` or `"fatal"`) and
`ConsoleMessage` (at the console method's name), each carrying the
`ScriptSource` of the realm that made it; a `"fatal"` report is a diagnostic
like the others and ends nothing. The three script failures are separate by
the kind of entry they happened in, also where the code that failed was a
continuation that entry resumed, and none of them is fatal: the realm goes
on, the walk continues, a repeating timer stays armed, and later events and
timers are delivered as normal. The two worker events are not fatal either;
each carries the worker's `ScriptSource` (`Worker { id, url }`, whose `url` is
`bobcat:bts` for the BTS),
is reported before the creating realm's `Worker` object dispatches its `error`
event, so no listener there suppresses it, and is reported only while the
script still holds that worker's key: never after `terminate()`, and never for
`close()`. `EngineEvent::is_fatal` names the events that end the view
(`StartupFailed` and `Panicked`); `LynxView::pump` ends a view on exactly
those, and an embedder asks it rather than matching variants. Every panic is
reported through one constructor, `EngineEvent::from_panic`, which the MTS
table's Panic row in `realm/policy.rs` names, from the driver's `trapped` (a
job or a task of the view, an input dispatch included), `finish_view` (the
group thread reaping the view's task) and the Wasm panic hook. A host member
that panics is among them: `ScriptEngine` catches the panic before the bridge
would turn it into the exception "the host function panicked", shows the
script that exception, and resumes the panic at the realm's next checkpoint,
normally the one that ends the entry that called the member, so catching the
exception does not stop it and the view ends as it does on Wasm. A worker's
host member that panics ends that worker the same way (`WorkerEnded`). A frame
the engine wants drawn rides the same wakeup, and the `Painter::pump`
answering it draws it.

**A host takes two turns per wakeup, and they are different calls.**
`LynxView::pump` alone advances the resource protocol past the startup sources
`create_lynx_view` already handed over: it hands each
`RequestSource` to the fetcher, gives it its `service_images` moment, names
every source the last paint walk discovered and every playback request the
`image` and `video` components made, drains the image inbox back to
`bobcat-main`, and returns the turn's lifecycle events — after a fatal event,
nothing further. `Painter::pump` draws the frame owed and asks the host for
nothing, so a host that wants an image to arrive takes the view's turn. Pacing
is the embedder's and the engine names no interval for it: after each turn
`owes_frame` answers whether a frame is still owed — a running animation, a
swap chain that had no image to give, a commit the turn did not draw — and the
host takes it at **its own next display frame**, whatever its display clock is
(a `CVDisplayLink` on the window's monitor, `requestAnimationFrame` in a
Worker). `is_animating` is the narrower fact, answered for any target, that an
offscreen host asks instead. **A realm timer is not the host's to wait out**:
every live realm, a view's and a worker's alike, has a `serve_clock` task
holding one pinned sleep on that realm's next deadline, re-armed only when the
deadline moves and fed by the watch that realm's epilogue publishes. Natively
that sleep is tokio's own time driver; on wasm32, where tokio's reads
`std::time::Instant` and would panic, `src/alarm.rs` serves it — one
process-wide `bobcat-alarm` Worker holding a heap of deadlines and the wakers
waiting on them, parked with `park_timeout`, started by the first
`LynxGroup::new` on the embedder's thread — and `crate::clock::sleep_until`
picks between the two by `cfg`. **One clock across threads**: every instant
is `terminus::link::clock::ClockInstant`, which `crate::clock` re-exports.
Natively it is `std::time::Instant` and nothing else; on wasm32 each Worker's
`web_time::Instant` starts from its own `performance.timeOrigin`, so
`bobcat-main`, `bobcat-workers` and `bobcat-alarm` each align their clock to
the embedder thread's as their first statement (one NTP-style exchange, which
`LynxGroup::new` answers with `SpawnerClock::answer`) and add that offset to
every later reading. A thread that must be aligned is spawned by the
embedder's thread: a Worker does not start until its creator returns to its
event loop, which an engine thread parked in its scheduler never does. A
draw that fails is the return value of
`Painter::{pump, tick, capture}`, reported once because there is no recovering
a lost surface; there is no `RenderFailed` event.

**Image reports commit at the painter's next frame post.** `LynxView::pump`
sends a turn's image reports as one `ToMain::ImageEvents`, and the page
applies them in an entry of their own as they arrive. While a painter has
bound the view, that entry holds the commit it owes for the next frame post,
so the completions of one display frame are one commit
(`DocumentSlot::commit_if_dirty`, user ruling 2026-12-11). An entry holds only
when its caller entered it as one that may (`owner::enter_holding`) — a burst
whose commands are all `ImageEvents`, and any component-event delivery (an
image's `load` or `error`, a dialog's, an overlay's, a `<text>` layout, focus,
a selection change) — and only when no JavaScript ran over it and it applied
no frame post. JavaScript is a change of the runtime's checkpoint generation
over the entry: a listener counts, and so does a timer that came due in the
epilogue. Every other entry commits as before, and its commit carries what was
held: one of those two that ran JavaScript or applied a frame post, and every
entry its caller did not mark as one that may hold — the boot entries, a
burst with any other command, a timer, a worker or BTS message, a module
load, a future's settle, a `@font-face` load, a garbage collection, a memory
reading, a devtools call, the resize, intersection and content-visibility
deliveries, and a `Settle`, which the painter's metrics (its binding, a
resize) queue and so does a checkpoint of another view's script on the same
`bobcat-main`. With two views on one thread, then, a held commit seldom waits
for its frame post: the other view's next script entry commits it. While a
frame committed before the binding waits to be
published, an entry commits and publishes rather than holds, and an unbound
view commits and holds its frame as before. A held commit is in the view's
`Published` as `commit_held`, which a publication clears and the page's end
clears too. A view whose painter detached keeps a commit it held until a
painter attaches, whose binding's entry commits, or until another entry
commits; what the reports settled is delivered meanwhile.

The page's side of this is one state, `CommitPolicy`
(`src/main/runtime/commit_policy.rs`, whose header is its transition table):
the view is `Unbound`, keeping its newest commit for the binding, or `Bound`
with no hold, a hold, or a hold whose layout the current entry still owes;
beside it the entry's eligibility, the checkpoint generation an entry that
may hold began at, which a frame post clears. The binding, an entry's start,
a layout for script, a frame post, the entry's end, its settle and a commit
are its events, and what they answer (lay out, hold, commit, publish) is
done by `DocumentSlot::perform`. It and the page's end (`Page::on_end`),
which clears the flag, are the only writers of `commit_held`. The end is not
an event of the policy: a fatal report ends the view from inside an entry
that holds the realm, and nothing settles after it.

**While a commit is held, script reads the geometry the held commit will
show.** The read-back members never lay out (ruling 2026-09-16), so the entry
does, at the hook every entry passes through before its operation
(`RealmOwner::before_operation`): an entry that cannot hold lays the document
out (`Document::layout`) before its operation, so a page update, an input
listener, an animation-frame callback, a timer and a worker or BTS message
read the box the held reports gave, as each did when every report committed
in its own entry. An entry that may hold defers that layout until it
dispatches an event whose name some listener in the document is registered
for, before the dispatch and before it reads the `<svg>` box a `load` carries,
or until a timer came due in its epilogue. A burst, and a delivery of events
no listener in the document is registered for, lay nothing out, which is what
keeps a burst of reports one layout; the test is the name, not the event's
path, so one `load` listener anywhere in the page makes every image's delivery
lay out. An entry that cannot hold commits at its end, so its layout ahead
repeats work only where its own operation changes the layout again.

While a commit is held the painter wants a frame: `is_animating` is true, and
so is `owes_frame` on a window. A window posts the frame at its next `vsync`,
not in a draw, which runs at every wake, so **a window host calls `vsync`
while `owes_frame` is true**, from its display clock or, when it has none,
from a turn of its own about once per display period (`bobcat-cli`'s macOS
host without a display link); an offscreen painter's next `post_frame`
carries it, and a headless host that asks `is_animating` posts one.
`awaits_pictures` is true while a commit is held and posts that frame
itself. Each posts only once the last post the painter sent to the view it
is attached to has been serviced, so one is outstanding at most; the count
is the attached view's because each view counts the posts it serviced from
zero and a painter moves between views (`bobcat-wasm` attaches one painter
to every page it loads). So a host that takes its turns until
`awaits_pictures` is false before it captures, as the CLI and
`bobcat-server` do, neither reads a frame older than the document nor waits
for a frame it will not post. `capture` itself does not wait for a held
commit and is not refused for one — it reads the frame the painter adopted —
because the test harnesses capture right after a frame post of their own
without asking, and a refusal for a held commit would fail them whenever an
image report reached main in between. A held
commit is the attached view's: a painter that lets go of its view, by
`detach` or because the view is gone, wants no frame and awaits nothing for
it. The painter keeps these facts as one value, `FramePosts`
(`src/paint/frame_posts.rs`, whose header is its transition table): the post
numbering, and for the attached view the last post sent to it and whether it
holds a commit, or `Released` once the painter has let go of its view.
**Occlusion defers a held commit**: an occluded window owes no frame and
its `vsync` does nothing, so the commit, and the work done at commit —
resize, intersection and `<text>` layout events, exposure,
`request_wanted_images` — waits until the window is visible again or another
entry commits; `awaits_pictures` still posts the frame. `bobcat-wasm` occludes its painter
while the canvas's document is hidden, because a browser gives a hidden
document's Workers no animation frames.

The `load` and `error` the reports settled are not held with the commit:
they are delivered by the component-event entry the burst's epilogue posts,
before the frame that shows the image unless another entry commits in
between (below). That is the order of the browser and of web-core. In
HTML's "update the image data" the task that ends the fetch (a DOM
manipulation task for an image already available) sets the request
completely available and fires `load`, and "update the rendering" paints at
the next rendering opportunity; web-core re-dispatches the inner `<img>`'s
`load` from that task (`lynx-stack/packages/web-platform/web-elements/src/elements/XImage/ImageEvents.ts:45-60`),
and its capture listener runs the MTS handler there and posts the BTS's
(`lynx-stack/packages/web-platform/web-core/ts/client/mainthread/elementAPIs/WASMJSBinding.ts:223-258`). A
listener's changes are committed with the image by its own entry, because
that entry runs JavaScript, and the listener runs after the deferred layout
above, so a handler that measures reads the box the held commit will show.
The resize, intersection and exposure deliveries the reports' boxes owe
(`layoutchange`, an `IntersectionObserver`'s callback, `uiappear` and
`uidisappear`) are found by the epilogue of an entry that has laid those
boxes out — the delivery, when it laid out for a listener, or the entry that
commits — and run in entries of their own after it, so they come after the
`load`, as a browser runs its resize and intersection observers in the
rendering update that follows the `load` task (web-core's `layoutchange` is a
`ResizeObserver` and its exposure an `IntersectionObserver`). A report whose
own entry commits instead — a burst that carries another command, or one in
which script ran — has them posted by that entry's epilogue, ahead of its
`load`.
In a third case the image is shown before its `load` runs: any entry that
cannot hold and is already queued behind the burst, ahead of the delivery
that dispatches the `load`, runs first, lays the document out and commits
what was held, and the listener's change follows as a commit of its own. Such
an entry is, for example, a resize, intersection or content-visibility
delivery an entry before the burst posted, a `Settle` (the painter's metrics,
a sibling view's checkpoint), or a timer, a worker message, a module load, a
future's settle, an `@font-face` load, a deferred garbage collection, a
memory reading or a devtools call queued behind the burst before it ran. A
component-event delivery is not one: while one is queued the burst posts
none, and the queued one dispatches the `load`. The resize,
intersection and exposure deliveries that entry finds for the boxes it laid
out are posted behind the `load`'s delivery and run after the `load`, unless
a delivery of the same kind is already queued between the two: that one is
not posted again, and it delivers them ahead of the `load`.
Native Lynx differs: it sets the bitmap on the platform view and then sends
`load` to the JavaScript thread
(`lynx/platform/darwin/ios/lynx/ui/image/LynxUIImage.mm:820-878`).

**The draw target is an argument to `Painter::new`, named once and kept for
that painter's whole life**: `DrawTarget::window(...)` takes anything
convertible into `WindowTarget` — a `'static` surface target, so a windowing
embedder passes a shared handle (`Arc<winit::Window>`) and a browser an owned
canvas — and `DrawTarget::Offscreen` asks for a windowless GPU target. Either
is built inside `Painter::new`, on the thread that will draw into it, the only
thread macOS lets a surface be created from. No target is attached later and no
painter has none; what a painter points at later is a view. An offscreen target
is refused on Wasm at construction rather than hanging, since building one
blocks the calling thread on a device request that thread's own event loop
would have to answer. `FrameSize::for_viewport` exposes the physical size
`Painter::new` and `Painter::resize` will compute, for a host that must size a
canvas's backing store first.

**Images are entirely the embedder's**; core fetches, decodes, caches and
retains no pixel of its own. A view's one resource system — its
`ResourceFetcher`, which is also its `terminus::link::FrameImages`, owned by the
`LynxView` as an `Rc` and read by an attached painter through the view's seat —
is asked for one image at a time by source string (the `url(…)` value CSS
produced, or a replaced element's source): named through `request_image`,
answered through `ImageReports` with the intrinsic size layout needs, given its
moment in every `LynxView::pump` through `service_images` (where a host whose
loads complete off-thread forwards them into the reports), and asked
synchronously when a painter adopts a commit, with a
`terminus::link::ImageSizeHint` — the largest device-pixel extent the frame
draws that source at, computed per draw under its transform and unioned per
source — so a host decodes to the draw rather than to the file. **A drawn
bitmap has one copy.** The painter first asks what each source draws as
(`FrameImages::describe`, which must not block on a decode): the bitmap's
`ImageDescriptor` — blob id, size, layout, what the rasterizer keys an upload
on — with its pixels when the store holds them. It keeps those pixels only
until the rasterizer holds its upload — one per bitmap, whatever the samplers
the frame draws it with; then it takes a lease on that upload, drops its
reference and tells the store it may drop its own (`FrameImages::release`). A leased upload
is not released under the GPU byte budget, so the frame — a dropped view's
last one included — stays drawable with no pixel on the CPU; the lease ends
when the painter adopts a commit that no longer draws the source, forgets the
view or drops. `FrameImages::read`, the call that may block on a restore, is
made only for a source whose pixels the store dropped and whose upload the
rasterizer does not hold: a source drawn again after its lease ended and its
upload was released, or a render that found neither an upload nor the pixels it was lent, after which
the next adoption describes the commit again. `describe` and `release` have
default bodies — `describe` is a `read`, `release` drops nothing — because
keeping every bitmap is a complete policy; a store with only `read` and
`retain` behaves as before. No container
sniffing, codec contract, cache policy or byte budget lives in `bobcat-core` or
`terminus`: the sizing vocabulary (`ImageSizeHint`, `Bitmap`, `target_size`) and
every cache policy are `vant`'s, which both re-export, and
`crates/bobcat-resources` is the reference orchestration over `vant` that every
shipped embedder uses. What the engine fixes about a host's image store is
`terminus::link::ImageResidency` (re-exported at the `bobcat-core` root):
`vant::image::residency::Residency` over `ImageReports`, which supplies
`MAX_RENDERABLE_DIMENSION` and sends every report itself, once per
transition, so a host runs the IO and cannot forget or reorder a report.
`FrameImages::retain` — the sources one resolve pass met, in
paint order — carries **no default body**, so every store writes its working
set where someone can see it rather than inheriting a silent no-op.
`LynxView::prefetch_images` warms sources ahead of the walk that would discover
them.

**A store's frames may be of the host's own type.** `FrameImages::PlatformFrame`
names it, bounded by `FrameWriter`: the frame writes itself into a texture the
painter created (`docs/picture-source-design.md`, "Writer"). A view's seat holds
its store as `FrameImages<PlatformFrame = F::PlatformFrame>`, so a `Painter<P>`
attaches only to views whose fetcher names `P`. `Painter::new` builds the
`Painter<Infallible>` every native host uses; `Painter::with_platform_frames`
builds one for another type — the browser's `Painter<BrowserFrame>`, whose
frames are `ImageBitmap`s (`crates/bobcat-wasm`).

**An SVG document is parsed by the host, where it decodes bitmaps**
(`docs/svg-lynx-component-design.md`, revision 4.1, ruled 2026-10-10). A
fetched SVG is parsed by the fetcher with the engine's own parser,
`terminus::link::ImageEvent::parse_document` (re-exported as `ImageEvent`; the markup
parse in `terminus`'s `tree/xml/markup.rs`, under the SVG-image policy of
`svg/image.rs`, which needs no fonts), and reported through
`ImageReports::parsed_document(source, Arc<VectorDocument>)`, or `failed`
when it does not parse; the report applies through
`MainThreadRuntime::apply_image_events` like every other, where `terminus`
builds the document as an isolated SVG document cascaded by stylo, records
it, shapes its text, and plans and paints the recording into one display
list (`docs/svg-dom-design.md`), so the registry, the natural-size
relayout and the `load`/`error` follow the path every other report takes.
The markup an `<svg content>` hands the document (`Document::insert_image_document`)
reaches the host the same way: the page's epilogue calls
`MainThreadRuntime::settle_entry`, whose first step, before its commit, drains
`Document::take_document_requests` into one `ViewNotice::RequestDocuments`
beside `RequestImages`, and `LynxView::pump` hands each
`(source, bytes, kind)` to `ResourceFetcher::request_document` after
`service_images` and the image requests (nothing for a failed view; the
trait's default does nothing, so on a host without document support an
`<svg content>` stays pending). Nothing on `bobcat-main` parses, on any
target, and `bobcat-core` has no SVG parser dependency of its own. The
`JsThread` runtime runs no blocking work and is dropped plainly at group
teardown (`DetachingRuntime` went with the engine-side parse).

## Placeholder canvases (`paint/canvas_pictures.rs`)

The `<canvas>` element, its context mode and `transferControlToOffscreen()`
are `terminus`'s (`terminus::link::html::canvas`, defined with
`Document::define_html_elements`); this crate owns the parts that are not a
DOM concept. `create_lynx_view` makes one `CanvasPictures` per view, kept
in the view's seat and in its `ViewOutbox` (`ViewOutbox::canvases`), with
a weak, uncounted handle on the view's command channel
(`ViewOutbox::main`).

- `paint::canvas_pictures::transfer_control_to_offscreen(outbox, document,
  canvas)` runs on `bobcat-main`: it calls `terminus`'s, registers the
  answered `CanvasFrames` in the view's `CanvasPictures`, and answers a
  `Transferred { width, height, presenter }`, or `InvalidState`. The MTS
  realm's `canvasTransferControl` member calls it, and the realm's canvas
  table commits through the presenter at the end of each entry that
  changed the canvas (`docs/canvas.md`).
- `CanvasPresenter` is `Send` and `Clone`, and holds its registry entry
  weakly; the entry holds the element's link weakly, the view's
  `EventRequester` and the weak command handle.
  `commit(&mut terminus::link::html::canvas::OffscreenCanvas)` is HTML's update of
  the placeholder: the canvas replays what it recorded and its texture is copied, on the GPU, into the
  texture the picture draws from (`OffscreenCanvas::commit`, over `terminus`'s
  `Surface::commit`), and only then is the new generation published, so the
  painter never draws a commit half copied. Nothing queues. When the commit
  owes a wake it calls `EventRequester::request_event`; when it owes a
  resize it sends one `ToMain::CanvasResized`, which carries no pixels, is
  sent outside the seat's `CommandSender` and is not counted by a frame
  post's fence, and on which main calls `update_placeholders`. After the
  element is freed or the view is gone a commit does nothing and wakes
  nobody.
- The painter adopts through `ViewImages`, built per poll over the seat's
  `CanvasPictures` and its store: a registered picture is described from
  its link (`CanvasFrames::describe`: the newest commit's generation, no
  pixels), has no frame to take and is never wanted from the store; every
  other picture is asked of the store unchanged, and `retain` and `release`
  go to the store. The painter draws the picture's texture once its
  written generation is the described one. A canvas never transferred has
  no entry, so the store answers `None` for it; a placeholder with nothing
  committed describes as `None`. Neither draws or makes
  `Painter::awaits_pictures` true. The picture's texture is leased by the
  element's link until the element is freed, so the bitmap budget never
  releases it. Entries of freed canvases are dropped at the next
  registration.
- On wasm32 the canvas GPU steps of every engine thread queue for the
  thread that holds the device: `LynxViewGroup::new` registers the group's
  `EventRequester` as the queue's waker, and `Painter::pump` applies the
  queue first in each turn (`terminus::link::render::canvas::drain`).

Tests: `paint/canvas_tests.rs`, through a real view and an offscreen
painter.
