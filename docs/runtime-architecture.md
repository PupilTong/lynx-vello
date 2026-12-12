# Runtime architecture

Bobcat exposes two runtime objects to an embedder: `bobcat_core::LynxView`,
which is a page, and `bobcat_core::Painter`, which is where a page's pixels
go. They are built separately on the same embedder thread and joined at
runtime by `Painter::attach`. The document, Element-PAPI tree, script realm,
and the commit/publish protocol are implementation state. An embedder supplies
only capabilities and OS facts:

- a `ViewSources` — the required base URL the view's entries and every
  realm's synchronous loads resolve against, page config, owned font bytes, an optional default font
  family, the required BCP-47 locale the per-script font fallback is asked with, author stylesheet URLs, the one entry MTS
  module URL, optional `init_data` and `global_props` JSON text, and the
  required `screen` metrics `SystemInfo` reports — and,
  as a separate argument, the builder of the view's
  `ResourceFetcher`, which is also its `FrameImages` and owns every byte and
  pixel the view ever loads (`crates/bobcat-resources` is the reference
  implementation all shipped embedders use);
- an `EventRequester`, the one wakeup the engine has for the embedder's
  thread. It is a platform type, not a trait object — `LynxGroup::new` is
  generic over it and the Lynx main thread holds it, so the wake is a direct
  call. One serves a whole group: its views paint on the thread that created
  it, and so wake one event loop. `NoWakeup` is the implementation for a host
  with no event loop to wake;
- a `DrawTarget`, at `Painter::new`: `DrawTarget::window(...)` over anything
  convertible into a `WindowTarget` — a `'static` surface target, so a shared
  window handle rather than a borrow — or `DrawTarget::Offscreen` for a
  windowless GPU target. A painter names it once and keeps it for its whole
  life; a view never has one at all;
- viewport/device metrics and normalized input events, both to the painter,
  which is the side that owns the surface;
- platform initialization, worker bootstrap, and file/network IO.

No clock is among them. The animation timeline is engine-owned, and so are the
realms' own timer deadlines: nothing about waiting is a host protocol.

The source tree mirrors the runtime's owners:

```text
crates/bobcat-core/src/
  view/lib.rs          LynxGroup, LynxView, ViewSources, DrawTarget, and the
                       vocabulary of the one thread boundary they cross
  link.rs              one view's link: ToMain, ViewNotice, Published, and
                       the outbox the main side publishes on
  lifetime.rs          what a view and a worker are made of alike: their tasks,
                       the token that ends them, and the owner's wait
  realm/mod.rs         open_realm, the one constructor every realm is opened
                       with, and the core every realm gets from it
  realm/child.rs       a realm's ShadowRealm children: the hook that
                       furnishes each, the list they live in, and what the
                       owner's epilogue does with them
  realm/owner.rs       the one driver a view's page and a worker share: the
                       entry boundary, the epilogue, module loads, future
                       settles, the end and the release
  realm/policy.rs      what a failure is reported as: one table per realm kind
  clock.rs             the one clock realm timers are armed against, and
                       `sleep_until`, which picks a waiter by target
  alarm.rs             wasm32 only: the bobcat-alarm thread that serves those
                       waits where tokio's timer cannot
  paint/lib.rs         Painter: attach/detach and the link to one view,
                       over terminus's presenting painter
                       (crates/terminus/src/painter/: the frame clock,
                       routing, composition and the adopted snapshot;
                       images.rs one commit's bitmaps, in draw order,
                       and their upload leases; gesture.rs input arbitration; graphics.rs
                       window GPU state)
  main/lib.rs          bobcat-main: the thread, the group task, and the style
                       pool and script runtime a group shares
  main/page.rs         one view's page: its tasks — the entry, commands,
                       metrics, worker events, fonts, timers, checkpoints —
                       and what a page adds to the realm driver
  main/quickjs.rs      owner-thread-bound QuickJS adapter
  main/runtime/lib.rs  realm/DOM integration, the document slot, the one member
                       that creates it and the tree members that drive it
  main/workers.rs      main-thread Worker construction and commands
  main/tree/lib.rs     Lynx document and UA component policy
  background/lib.rs    the group's worker realms: keys, commands, and the
                       one sender everything that names a worker holds
  background/thread.rs bobcat-workers and its second QuickJS runtime
  background/scope.rs  what one worker realm is made of
  observer/mod.rs      bobcat-observer: the group's handle on it
                       (ObserverHome), what a view holds of it (ObserverLink,
                       ObservedView) and the messages it is sent
  observer/thread.rs   the loop of bobcat-observer: one mirror and one
                       accessibility tree per observed view
  test_support.rs      the in-crate doubles a test drives a view with
  threads.rs           how a thread of this engine is joined, and how it
                       reports having trapped
```

Shared viewport and source vocabulary stays in `view` beside the public
handles; the link one view speaks over is `link.rs`, owned by neither side;
a stateful type whose owner is fixed lives under `paint` or `main`.
Construction sends `ViewSources` whole to the view's task on `bobcat-main`,
since nothing in it belongs on the embedder's thread. The task keeps the
Rust-side document inputs — the create-time viewport, the page configuration,
the validated text context and the group's style pool — as
`DocumentIngredients`, and collects the rest — the author sheets' answers,
the screen, the BTS entry, the page data, the processor name and the module
table — into one `RealmStartup` that opens the realm. The entry's answer is
not part of it: it is a task of the view (`load_entry`) that enters the realm
when its answer arrives. **Nothing waits for any of it before the realm
opens.** The page configuration, the screen and the BTS entry are written
into the boot module as literals; the sheets' answers go to the realm's
`DocumentSlot`, in listed order, and boot's first `__FlushElementTree` waits
for each and mounts it before the document is styled; the entry completes the
module boot imports it as, by its URL. `LynxView::update_data`,
`update_global_props` and `reload` reach the realm through `ToMain::PageUpdate`
afterwards and never touch any of it.

`ViewSources::screen` is the screen `SystemInfo` describes — `pixelRatio`,
`pixelWidth` and `pixelHeight` — as the embedder measured it: web-core's
algorithm (`devicePixelRatio`, and `screen.availWidth`/`availHeight`
multiplied by it) in a browser, the monitor the window is on natively. It is a
screen rather than a view, so the view's own viewport is not an answer to it.
It is required: a host with no screen to measure — a headless or offscreen
capture — names `ScreenMetrics::for_viewport(width, height,
device_pixel_ratio)` of its capture size explicitly (`pixel_ratio` is that
ratio, and the two sizes are the CSS size multiplied by it), and nothing in
the engine derives one on a host's behalf. It reaches the boot module as three
JavaScript number literals; nothing updates it afterwards, so a painter that
binds at other metrics leaves it alone. The BTS realm gets the MTS realm's
own `SystemInfo`: `__BobcatConnectBackground` posts it to the BTS in the
`initialize` message, and `bobcat:bts-runtime` builds its `SystemInfo` out of
it before it imports the BTS entry. The numbers are the ones the boot
module's literals read as, so a ratio an `f32` cannot hold exactly is the same
number in both realms. A worker at any URL other than `bobcat:bts` that
imports `bobcat:bts-runtime` is posted no `initialize`, and its `SystemInfo`
is the runtime constants alone.

`ViewSources::device` is a separate input: the `DeviceSize`, in CSS pixels,
the document's `device-width`, `device-height` and `device-aspect-ratio` media
features read. The embedder decides it. The browser and macOS embedders pass
the screen in CSS pixels (`screen.width`/`screen.height`, the monitor's
logical size), which is what the browsers web-core runs in match against; an
embedder that wants Lynx native's answer passes its viewport and replaces it
on each resize; a headless or offscreen capture passes its capture size. The
media features' resolution and `-webkit-device-pixel-ratio` stay the
document's device pixel ratio, the one the painter renders at, so a ratio
change keeps the device size in CSS pixels and a viewport change does not
touch it. `LynxView::set_device_size` sends `ToMain::DeviceSize`; the job that
applies it stores the size for a document not yet built and restyles the one
that exists, and its epilogue commits. It does not touch `SystemInfo`.

`ViewSources::init_data` and `global_props` are optional JSON text, and Rust
never reads it. `MainThreadRuntime::new` puts each behind a
`bobcat-internal:host` member of its own, `initData` and `globalProps`, which
hands the string over once, as a plain string. `bobcat:runtime` calls both as
it evaluates and parses them: the global props become `__globalProps` and
`lynx.__globalProps`, and the init data becomes `__BobcatInitData`, which boot
hands to `processData`. A value that was not given arrives as `undefined` and
is `{}` there, as in web-core. Text that is not JSON fails boot with
`StartupFailed`, naming the input, before the entry runs. The BTS receives
both from the MTS realm, in the `initialize` message: the global props as the
MTS realm holds them, and the init data as `processData` returned it.

The embedder's native modules reach the BTS realm in the `initialize` message
as well. `LynxGroup::create_lynx_view` reads each module's `name()`,
`methods()` and `esm()` once and encodes them as one length-prefixed record,
three fields per module, the third saying whether the module supplies an ES
module and whether the BTS imports it before its entry; the ES modules'
bytecode itself stays in one table per view that every worker realm's
`HostOutbox` carries, from which the worker driver completes an import of
`lynx:<name>` without a request (`crates/bobcat-core/docs/resource-protocol.md`);
`MainThreadRuntime::new` puts it behind the one-shot `bobcat-internal:host`
member `nativeModuleTable`, beside `initData` and `globalProps`.
`bobcat:runtime` reads it as it evaluates and never decodes it:
`__BobcatConnectBackground` posts it to the BTS in `initialize`, and
`bobcat:bts-runtime` builds `NativeModules` out of it before it imports the
BTS entry. So `initialize` carries the page's data, the BTS entry's URL, the
MTS realm's `SystemInfo` and this record, and the BTS's `WorkerStart` carries
none of the view's data: it differs from any other worker's only in its URL,
which its `ScriptSource` carries as every worker's does. A plain `Worker` is
posted no `initialize`, so its
`NativeModules` is empty. Every realm kind declares the host module
`bobcat-internal:native-modules`, with `invokeNativeModule` alone, so the
transport `bobcat:native-modules` links in each. The modules
themselves never leave the embedder's thread: a call arrives back as
`ViewNotice::NativeModuleCall` — the calling realm (`None` for the MTS realm,
the worker's key for a worker), the call's text and the indices of its
function arguments, nothing built — and `LynxView::pump` assembles the
`ModuleCall` there, over a weak handle `FrameDemand::reply` picks by that
caller: the calling worker's inbox, which `ViewNotice::WorkerCreated` already
registered, or the view's own command sender. It then hands the call to the
module of that name. An answer goes back as `WorkerMessage::ModuleCallback`,
which the worker delivers at once, or as `ToMain::ModuleCallback`, which the
MTS realm applies in the view's next command burst; both call
`bobcat:native-modules`' `__BobcatNativeModuleCallback` in the realm that made
the call. Because the MTS answer is a command, it waits while a job of the
view is parked on a synchronous wait, and after a fatal event a callback reads
as cancelled only once the view's task has ended. It is also the one command
sent outside the seat's counting `CommandSender`: the module's callback sends
it as it drops, on whichever thread that is, through the weak sender
`CommandSender::uncounted` hands out. A frame post's fence therefore does not
count it, and `Page::apply` leaves it out of the count of applied commands the
fence is compared with (see "Ordering guarantees").

Main asks for loads through the view's own `ViewNotice` channel, and
`LynxView::pump` is what hands each ask to the host's `ResourceFetcher`.
Fetched source bytes cross to `main`; the fetcher, caches, and decoded images
never do.

The dependency graph is:

`bobcat-cli` is one native embedder crate. Its independent `cli` and `server`
features gate the two modules and their optional dependencies; both are enabled
by default. The `bobcat` and `bobcat-server` binaries require `cli` and `server`
respectively. The product labels below name those two features of the same
crate, not separate crates. Both use the complete source/resource APIs.

```text
bobcat-cli    ─┬──▶ bobcat-source
               └──▶ bobcat-resources ─┐
bobcat-server ─┬──▶ bobcat-source     ├──▶ bobcat-core ──▶ terminus ─┬─▶ seldon
               └──▶ bobcat-resources ─┤          │              ├─▶ vendor/stylo
bobcat-wasm ──┬───▶ bobcat-resources ─┘          │              └─▶ vello_gpu/wgpu
              └───▶ bobcat-source
bobcat-source ────────────────────────────────────┘
                                                  └──▶ quickjs-rust-bridge

QuickJS ESM graph — an MTS realm, on bobcat-main's runtime
  bobcat:boot
    ├──▶ bobcat:element (Document class + flush binding)
    ├──▶ bobcat:timers (timer-global installation)
    ├──  const config = { defaultDisplayLinear: …, … }  five boolean literals
    ├──  export const document = new Document(config)  the realm's first
    │      └──▶ bobcat-internal:host.createDocument      statement
    │            └──▶ five booleans + DocumentIngredients ──▶ private terminus::link::Document<()>
    │   (the author sheets are mounted on this document, in listed order, by
    │    the first __FlushElementTree below, never by a statement here)
    └──▶ await import("<entry URL>")    completed by the view's `load_entry`
          │                               task from the pre-issued answer
          └──▶ the entry, with import.meta.url = its response URL; before
               completing it, the task calls __BobcatInitEntry(card URL) —
               ViewSources::card_url, else the response URL — which names
               __Card__
          ├──▶ bobcat:runtime (packages/bobcat-element/src/main-thread-runtime.ts)
          │     ├── named compatibility exports + engine EventTarget
          │     ├──▶ bobcat:cross-thread-context (MTS getJSContext)
          │     ├──▶ bobcat:diagnostics (packages/bobcat-element/src/diagnostics.ts)
          │     │     └──▶ bobcat-internal:host (reportScriptError, logScriptMessage)
          │     │           console and _ReportError, re-exported as module bindings
          │     └──▶ bobcat:event-target (packages/bobcat-element/src/event-target.ts)
          ├──▶ bobcat-internal (explicit import; Worker class in worker.ts)
          │     ├──▶ bobcat:event-target
          │     └──▶ bobcat-internal:host (createWorker, sendWorkerMessage, terminateWorker)
          └──▶ bobcat:element (packages/bobcat-element/src/element-papi.ts)
                └──▶ bobcat-internal:host (native named function exports)
                      └──▶ the document created above

QuickJS ESM graph — a worker realm, on bobcat-workers' runtime
  <URL> (the root module: the module at the worker's URL itself, loaded as
    │    the realm opens at its Start, the way import("<URL>") loads one;
    │    the engine writes nothing around it and installs no global scope)
    ├── a URL the realm has no    requested by the worker's epilogue through
    │   source for                its HostOutbox and completed by a
    │                             load_module task, under the request URL,
    │                             as any import is;
    │                             the script runs with import.meta.url = its
    │                             response URL, and imports bobcat:worker and
    │                             bobcat:timers itself when it uses them
    ├── an engine name            loaded by the realm's own loader, or
    │                             refused there with a ReferenceError; never
    │                             requested
    └── bobcat:bts                the BTS: a registered module (bts.ts)
          ├──▶ bobcat:worker (packages/bobcat-element/src/worker-runtime.ts)
          │     ├── the global scope: self, postMessage, close, name (read
          │     │   from workerName in its last statement), onmessage, console
          │     │   (no requestAnimationFrame)
          │     ├──▶ bobcat:event-target
          │     ├──▶ bobcat:diagnostics ──▶ bobcat-internal:host
          │     │     (reportScriptError, logScriptMessage), the global console
          │     └──▶ bobcat-internal:worker (postWorkerMessage, closeWorker,
          │                                   workerName)
          ├──▶ bobcat:timers ──▶ bobcat-internal:host (setTimer, clearTimer
          │                       only)
          ├──▶ bobcat:bts-runtime exports lynx; the `initialize` message
          │     fills SystemInfo and NativeModules (its table read through
          │     bobcat:record) before the entry is imported
          │     ├──▶ bobcat:native-modules (callNativeModule, the transport
          │     │     each NativeModules method calls) ──▶
          │     │     bobcat-internal:native-modules (invokeNativeModule)
          │     ├──▶ bobcat:diagnostics (console, lynx.reportError; the
          │     │     console export is the global one)
          │     └──▶ bobcat:cross-thread-context ──▶ bobcat:event-target
          ├──▶ await import(lynx:<name>) for each module the table flags
          │     esm-before-entry, in order: completed by the worker driver
          │     from the view's bytecode, no host request
          └──▶ at `start`, the entry URL `initialize` names, when the view
                named one: HostOutbox → view resource host → worker
                completion
  A realm in which bobcat:worker never ran has no global scope: a message
  posted to it is dropped, with nothing reported.
  Both runtimes register the same twenty-six built-ins (esm.rs BUILTIN_MODULES),
  and a realm's host modules decide which of them link. Here bobcat:element,
  bobcat:runtime and bobcat-internal fail at link with a SyntaxError: they
  import bobcat-internal:host members only an MTS realm has. In an MTS realm
  bobcat:worker, bobcat:bts-runtime and bobcat:bts fail to load with a
  ReferenceError: they import bobcat-internal:worker, the last two through
  bobcat:worker, which it does not declare.
  bobcat:native-modules links in both: every realm kind declares
  bobcat-internal:native-modules. Any other bobcat: or bobcat-internal: name,
  one no runtime registered and no realm declared, fails its import or
  require in the realm with a ReferenceError and is never sent to the
  fetcher.

bobcat-cli ──▶ bobcat-source + winit
bobcat-wasm ──▶ bobcat-source + wasm-bindgen + wasm_thread
bobcat-server ──▶ axum multipart + reqwest + bobcat-source + BMP V4 encoding
```

## Animation timeline

The engine owns it. `crate::paint::FrameClock` is private to `bobcat-core`,
concrete, and constructed with the `Painter`: there is no trait, no type
parameter, and no constructor that takes one. It reads the platform's monotonic
clock through `crate::clock::ClockInstant` — `std::time::Instant` natively and
`web_time::Instant` on Wasm, the same split `quickjs-rust-bridge` already uses.
Its epoch is a *view's* construction rather than the painter's: `attach`
rebases it onto the view's timeline epoch, so a painter that changes views does
not restart the new one's animations at whatever the painter's own age happens
to be, and a painter attached to a fresh view reads exactly what it would have
before. A host that arranges nothing gets running animations, because arranging
nothing is the only option.

No host has a better reading to offer. Presentation runs on
`PresentMode::AutoVsync`, so the swap chain paces frames, and the engine
samples *after* the acquire that waits on it (below). A browser's
`requestAnimationFrame` timestamp is not the improvement it looks like: it is
taken on the page's main thread, before the Render Worker is woken, and on a
different time origin than the Worker's own `performance.now()`.

**The frame's one reading.** `draw` and an offscreen `post_frame` each call
`FrameClock::now_seconds` exactly once and pass that `f64` to everything the
frame resolves — `service_gesture_clock` for armed `longpress` deadlines on
the painting side, and the frame post that carries the same reading to the
main thread's `advance_animations` — so a gesture and an animation in the
same frame cannot disagree about when the frame is. Input arrival is the one
other reading, taken in `dispatch_input` at the moment the event arrives.
Every pass also writes its reading into the view's scroll mailbox as the
painter's clock, which every job on the main thread starts at (below).

**Where the reading is taken.** A window frame is `WindowGraphics::acquire`,
then `render_and_present`. Acquiring first is deliberate: under
`AutoVsync` the swap chain hands over an image only once one is free, so
`acquire` is the call that blocks, and every image in flight is another display
refresh between that wait and scan-out. Sampling the clock after it puts the
whole frame on the near side of the pipeline — what is sampled is the frame
being produced for the next refresh, not one produced a pipeline-depth earlier.
The wait is the embedder's own turn spent waiting for its display, and it
touches no document and takes no lock. A frame whose compose key and
animation samples equal those the window presented twice in a row takes no
image at all (`Painter::begin_draw`): its reading is taken without the wait,
it samples, ticks and posts as any frame does, and it renders and presents
nothing. The first unchanged frame after a change still acquires and presents
once more, because a present the swap chain rejected shows only at the next
acquire (`docs/terminus-architecture.md`), so a plateau (the unchanged frames
after a change) shorter than two frames saves nothing: a composition that
changes every second vsync renders on every vsync. One kind of frame renders
at a reading taken before its acquire: a frame `begin_draw` handed out without
an image, whose compose key changed before `Painter::finish_draw` (a gesture
tick that scrolls, for example), is acquired by `finish_draw` and rendered at
the reading `begin_draw` took, so the acquire's wait falls between its reading
and its render. An
offscreen painter has no swap chain
and samples immediately; the reading its `post_frame` took rides in the
`PostedFrame` it answers, and `draw_posted` draws at that same instant.

`terminus` itself reads no clock: `now` is a parameter to
`Document::advance_animations`. That is what lets the painting side decide
the instant, not the document.

Advancing an animation runs where the document is — the Lynx main thread,
its only home. A window painter's draw posts one frame request,
`FramePost { now, seq }`, into the view's `ScrollMailbox` per frame while the
latest committed frame reports an animation it cannot compose alone (see
"Composite animations compose; the rest tick"); an offscreen `post_frame`
posts one on every call. A window's `vsync` posts one too while main holds a
commit for it (image reports a bound view applied since its last commit),
once the last post the painter sent to that view has been serviced.
Posts coalesce — the latest `now`, the greatest `seq` — and one
payload-free `ToMain::Posted` marker in the command FIFO stands for all of
them until main takes them, so a main thread inside a long job accumulates
nothing. At the marker the page takes the post, and after the last command of
that burst it advances the timeline once — a Stylo animation-only traversal
of just the animating elements, no JavaScript involved — and commits what
changed. The `seq` is what an offscreen host waits on, in its own loop
(`Painter::frame_serviced`): the epilogue publishes the newest serviced
sequence number on the view's watch after the commit it implies, and wakes
the host through its `EventRequester`, so a host waiting on that number finds
the frame already published when it reads the acknowledgement. The published frame's `animations_active`
flag is what keeps the loop sustained: `owes_frame` keeps answering yes, the
embedder keeps taking a turn per display frame, and each one that owes the
main thread a tick posts a frame, until a commit reports the timeline idle.
Starting and cancelling animations belong to the style flush the main thread
already runs at `__FlushElementTree`.

**Every job starts at the painter's clock.** The realm driver's `enter_entry`
(`realm/owner.rs`) is the body of every job `enter` and `enter_holding`
queue, told whether the entry may hold its commit for the next frame post
(an `enter` job may not), and `enter_now`, which `Page::open_realm` runs
inline once it has stored the realm, calls it for an entry that may not hold.
`enter_entry` runs the page's `before_operation` hook, which reads the clock the painter
last wrote into the mailbox — lock-free, an `AtomicU64` of the `f64` bits —
and calls `Document::sync_animation_clock` before the entry's operation
runs: the timeline moves to that instant (never back) and every live
animation and transition is promoted at an anchored start, iterated and
ended, with nothing re-cascaded and nothing committed; the next tick
re-cascades whatever moved. A sync that ends one re-cascades the ended
element at once, because the end changes what a commit shows. This is
HTML's order — timelines are current before a task's style change events —
and it is what lets a restyle while an exported curve covers the element (a
transition retargeted or reversed, `animation-play-state: paused`) compute
from the instant the painter showed rather than from the last frame main
ticked, which may be arbitrarily old. While a commit is held for the
painter's next frame post, the same hook lays the document out ahead of the
operation of an entry that cannot hold, and an entry that may hold lays it
out before it dispatches an event whose name a listener in the document is
registered for (and so before it reads the `<svg>` box a `load` carries) or
runs a timer that came due (`crates/bobcat-core/docs/painter.md`), so script
reads the geometry the held commit will show. JavaScript runs in a view's realm
without the hook in two places: `Page::open_realm` starts the boot module
before it runs `enter_now`, and the disposal exchange of an ended view runs
as `after_end` jobs.

A fresh `Pending` start is still not anchored by the flush that creates it:
the first frame after it is what starts it, and the driver shifts the pending
start time onto that frame's reading (see
`crates/terminus/src/style/animation.rs`); a job's sync carries the start with the
clock rather than anchoring it. A tap that starts a four-second animation
after ten idle seconds plays all four seconds.

`bobcat-core` deliberately does not re-export `terminus`. The lower-layer crates
remain independently usable libraries, but an application embedding Bobcat
cannot reach them through a running view.

## Startup boundary

Source/container IO is embedder work. `bobcat-core` does not fetch, decode, or
interpret `.web.bundle` containers or Lynx XML envelopes and has no public
decoder/parser types for either format.

For the native file and HTTP products, `bobcat-source` owns the shared
container-to-runtime mapping while each embedder owns resources, transport,
and execution:

1. `bobcat-cli` reads one local input, while `bobcat-server` reads one
   `file://`, `http://`, or `https://` input for each accepted capture job;
2. `bobcat-source::PageSource` content-sniffs Lynx XML and web bundles, uses
   the shared parsers, lowers bundle
   `StyleInfo` directly to a `PreparsedStyleSheet`, and produces the
   corresponding `PageConfig`, source URLs, and payloads;
3. the embedder registers `lepusCode.root` or the XML main-thread body as the
   entry MTS module in its `bobcat-resources` instance, alongside the bundle
   stylesheet on the pre-parsed arm or an XML `<style>` body on the CSS-text
   arm; that resource system also owns every later file/network fetch, cache,
   and image decode;
4. the embedder starts a `LynxGroup` for that page and calls
   `create_lynx_view` with the `bobcat-resources` per-view builder and the
   resulting `ViewSources`, then builds a `Painter` over its draw target and
   attaches it to that view.

All embedders use the complete source crate without feature flags. Binary
page inputs require a `root` module; native bytecode remains unsupported.

`bobcat-server` keeps HTTP handling concurrent but sends accepted captures
through a bounded FIFO to one dedicated capture thread. For each job that
thread is the embedder owner: it creates a fresh `LynxGroup` for that job,
constructs its non-`Send` `LynxView`, builds an 800×600 DPR-1
`DrawTarget::Offscreen` `Painter` beside it and attaches the two, owns all GPU
work, settles the page on a plain frame interval — one frame per step:
`painter.post_frame()`, `view.pump()` on every wakeup until
`painter.frame_serviced(…)`, then `painter.draw_posted(…)` — captures tightly
packed RGBA8, and destroys both.
The group owns the Lynx main thread, QuickJS runtime, and Stylo pool, all
released with that job's view; no runtime is shared across capture jobs and
the server adds no separate rendering owner. The HTTP side then encodes the
frame as an uncompressed BMP on Tokio's blocking pool after compositing over
white, so CPU encoding neither retains the view nor occupies the GPU lane.
A worker panic makes health fail and initiates server shutdown; queue saturation fails
admission rather than creating unbounded GPU work. This is a trusted-page
embedder: the public core deliberately exposes no QuickJS interrupt, and
`timeoutMs` cannot preempt synchronous script execution, a blocking GPU call
on the capture/embedder thread, or synchronous view teardown while it joins
the Lynx main thread.

The browser reference embedder uses the shared `register_lynx_xml_response` adapter inside
its Render Worker after fetching one XML URL. Native and browser XML adapters
register the optional background script and pass its URL as
`ViewSources.background_entry`; `bobcat:bts` imports that entry after
initializing `lynx.getCoreContext()`. Worker ESM imports use the view's
ResourceFetcher; MTS top-level await is part of startup readiness, and the BTS
entry's is not. Compiled
bundle factories still need the module/init shell from a later stack layer.

`LynxGroup::new` awaits the shared style pool. A script runtime that
`build_runtime` could not build does not fail the group: each view reports it
as `StartupFailed` when its realm would open, and each `Worker` as `Failed`.
`create_lynx_view` sends the view's half of its link to the group's thread and
builds the host's fetcher on the calling thread. It is synchronous — nothing it
builds can block — and returns a loading view. Attachment, native-module and
font failures are returned by construction; everything else is a lifecycle
event on the view it returns.

Its `width`, `height` and `device_pixel_ratio` are the **create-time
viewport**: the metrics this view's document is built at and works at until a
painter binds to it. They are not validated, because no draw target is built
from them; the painter's own metrics are, by `Painter::new` and
`Painter::resize`, and they supersede these the moment one attaches. A
create-time viewport equal to the painter's is the one that costs nothing —
see [Document and rendering ownership](#document-and-rendering-ownership) for
what a mismatch costs.

**The view's startup sources are requested inside `create_lynx_view`.** The
entry and the BTS entry are resolved first, against `ViewSources::base_url` by
URL rules (so `main.js`, `./main.js` and `/main.js` are all relative URLs), and
replaced by the WHATWG serialization of the result: a base that is not an
absolute URL, or an entry that does not resolve against it, is a zero-fetch,
synchronous `EngineError::InvalidUrl` naming the string that failed. The
parsed base then crosses to `bobcat-main` in the attachment, and every realm of
the view resolves its synchronous loads against it. The base itself is not
handed to the fetcher, which resolves stylesheets and fetches against a
base of its own; an embedder must give it the same one, and every embedder in
this workspace does. Fonts
and the default family come next, validated against a `terminus::link::TextContext` of
their own: they are a text context's business, no document exists yet, and an
unknown default family is therefore a zero-fetch, synchronous
`EngineError::UnknownFontFamily` rather than a later `StartupFailed`. The
locale is set on that same context, last, so that its language-specific
fallback keys reach the fallback containers registered before it, and a tag
that is not a language is refused the same way, as
`EngineError::InvalidLocale`. Every view names a locale, so every view
builds that context here, and building it is also where the platform's fonts
are discovered, once per process, when no earlier context has.
`bobcat_core::preload_system_fonts()` runs the discovery ahead of it, on whichever thread the embedder calls it from; it
is process-wide and idempotent, and a context built while it is still running
waits for it. The platform's per-script fallback is asked only for a
character the run's own families lack, once per (script, language) for the
process (seldon's `TextContext::cover`); `set_locale` itself asks for
nothing. `LynxGroup::preload_text(locale, scripts)` runs the same discovery,
then pays those first asks for the scripts the host names, synchronously on
the calling thread. Then each
author stylesheet in the order the view listed them, by the string it was
listed as, then the entry, by its resolved URL, handed straight to
`ResourceFetcher::request_source` on the embedder's own thread — the fetcher
was built a few statements earlier in this same call — with the answering
one-shots crossing to `bobcat-main` inside the attachment. That is what makes
the IO and the view's whole boot overlap the embedder's next act, which in
every embedder is building this view's painter: the reference fetcher queues
its job on its own pool (a browser task on Wasm) and needs nothing from the
view, and `bobcat-main` opens the realm, runs the entry and encodes its first
frame without a host turn. Every *later* source request rides a
`ViewNotice::RequestSource` carrying the request and the right to answer it,
which `LynxView::pump` hands to the fetcher: imports, `adoptStyleSheet`,
worker scripts, fonts and plain fetches.

**Order of completion is the fetcher's; order of use is the view's.** The
entry is read by a task of the view's owner as its answer arrives. The author
sheets are read by boot's first `__FlushElementTree`, one at a time and in the
order the view listed them, whatever order they were answered in, so **the
cascade order between several listed sheets is the listed order**, as in
web-core. The first failure to reach the realm ends the view, and later ones
are not reported.

Either way the fetcher resolves the URL — a stylesheet's against its own base;
the entry's, like every script request's, is already absolute — fetches bytes
and validates UTF-8, or
supplies a pre-parsed stylesheet. Completion consumes the handle and answers
the one-shot minted with the request, which wakes whichever task was awaiting
that source — a stylesheet or entry on `bobcat-main`, a worker script on
`bobcat-workers` — without a turn anywhere else. The handle contains that
sender and a clone of the view's `CancellationToken`: no erased callback,
retained resource Future, `SourceLoads` or `EventWaker` is needed. The
fetcher itself is owned by value and needs neither `Send`, `Sync` nor
`'static`. A view's task awaits no IO on any other view's behalf, so a sibling
can boot or handle events while this view loads.

**No startup source parks anything before the first flush.** `createDocument`
builds the document and returns. Boot's first `__FlushElementTree` is where the
author sheets are settled, **before the document enters the style pipeline**:
for each sheet in listed order it parks the job on that sheet's answer —
`JsThread::wait`, the view's token as the biased first arm, and no wait at all
for an answer already in hand — and mounts it with the same code
`adoptStyleSheet` mounts an answer with. The sheets need no task of their own:
the fetcher answers the one-shots from its own pool, so nothing on
`bobcat-main` has to run for them to arrive. Until every listed sheet has
settled the epilogue's implicit commit (`commit_if_dirty`) does nothing, and
never waits: it runs after every entry, and parking there would stop the group
on any of them, while a commit without the sheets would publish an unstyled
frame. Nothing is lost by skipping it, because boot's own flush is what commits
the first frame and it settles the sheets first. So a view publishes nothing —
no frame and no `ScriptFinished` — until every listed sheet has loaded or
failed. Boot imports the entry by the URL
`create_lynx_view` resolved, which is absolute, so the module normalizer maps
it to itself. The entry's task (`load_entry`) awaits
its answer and completes that module with it, exactly as the fetcher answered
it and exactly as an ordinary import is completed: the module is
registered under the request URL, which is the name its errors carry, and
answered from the fetcher's response URL, which is its `import.meta.url` and
the base its relative imports resolve against. Boot's `import` finds it in the
registry if it was completed first, and is resumed by the completion
otherwise; the entry's own request is answered by `load_entry` and never
reaches the fetcher a second time, so the epilogue skips it. Nothing is added
to the entry: the imports a card's MTS body is given, `MTS_CHUNK_PREAMBLE`,
are `bobcat-source`'s to prepend, which it does to every card body it
registers, on the body's own first line, so a line of the entry is the line
its errors report. An entry that is not a card's body imports what it uses
itself. The only
thing boot waits on is inside its first flush: the listed sheets. While that
flush is parked on one no other job of the group runs, as for any synchronous
host member; the sheets were requested inside `create_lynx_view`, so the wait
is for IO already in flight, and the painter's construction overlaps it. The
flush does not wait for a painter: before the binding it holds its frame and
returns, and the realm goes on (see
[Document and rendering ownership](#document-and-rendering-ownership)).

Failures are reported by where they happen. An entry that fails to load is
read as such by `load_entry` before any of it runs, and the embedder is told
`StartupFailed` carrying the fetcher's own error; an answer that is not a
script, or a script whose response URL is not an absolute URL, is
`StartupFailed(LynxViewError::Script(..))` naming the URL. That response URL
becomes `__Card__` — the base every `new Worker` URL is joined to, boot's
`bobcat:bts` included — unless the view named a `ViewSources::card_url`, as a
container page does with its container URL. Neither completes the entry's module: the view has
ended. A sheet that fails to load,
or that the fetcher answered with something other than a stylesheet, makes
`__FlushElementTree` throw `loading stylesheet <url>: <reason>`: boot's own
flush rejects boot, so the embedder is told
`StartupFailed(LynxViewError::Script(..))` naming the sheet — after a
`ScriptRunError` with the same message, from the entry whose checkpoint
returned that rejection — and a flush the card makes itself throws to the
card. `DocumentSlot` keeps the first listed sheet that failed and throws it
from every later settle, so a card that settled the listed sheets first, by
an `adoptStyleSheet` or its own flush inside the entry's evaluation, and
caught the failure still leaves boot's own flush to fail the boot with it.

**An entry that throws does not fail the boot.** The entry is app code: boot
imports it inside a `try`/`catch` whose `catch` raises the error again as a
rejection nothing handles, so the checkpoint of the entry that ran the
`catch` reports it once — `ScriptRunError` from `load_entry`, `load_module`
or `settle_future`, `TimerFailed` or `ListenerFailed` where the entry's
top-level `await` resumed in a timer or a worker event — and boot goes on to
connect the BTS, render and flush, so `ScriptFinished` still follows its
flush. A native MTS whose top-level script throws also goes on to render the
page. What fails boot's own evaluation is the engine's code alone:
`bobcat:runtime` reading page data that is not JSON, the document's
construction, connecting the BTS, and the flush. `processData` and render
hook failures never reach it either: `main-thread-runtime.ts` catches them
and reports a `ScriptReported`. What Rust
keeps for itself is `DocumentIngredients` — the create-time viewport, the
`PageConfig`, the validated text context and the group's style pool — which
`MainThreadRuntime::new` puts in the realm's `DocumentSlot`.

The response carries a loaded source or error. Main owns the boot outcome:
`ScriptFinished` reports success; `StartupFailed(LynxViewError)` reports resource,
encoding, realm or boot failure exactly once through `LynxView::pump` — a font
failure is not among them, having already refused the construction.
A failed view asks its host for nothing more, sources and images alike.
Its resolved entry URL is the module specifier.
`ScriptRunError` reports main-thread app code that threw, or a host call into
the realm that failed, during boot or after it; like listener and timer
failures, it is non-fatal and the realm goes on. `Panicked` reports an engine
panic and, with `StartupFailed`, is what `EngineEvent::is_fatal` names: the
two events that end a view. A host member that panics is an engine panic too:
the bridge cannot unwind through `QuickJS`, so `ScriptEngine` keeps the panic,
the script is shown the exception "the host function panicked", and the
realm's next checkpoint — normally the one that ends the entry that called
the member — resumes the panic, whether or not the script caught that
exception. Every main notification requests a host turn
through `EventRequester`.

Dropping a loading view cancels its `CancellationToken`, detaches its image
inbox, and then closes its command channel; boot never enters QuickJS after the
cancel. The token is cancelled synchronously on the embedder's thread, so a host
still holding a completion reads cancellation without waiting for a turn. A burst
queued behind the release is discarded rather than applied: the view's one
command consumer reads the token itself at each wake, before applying anything,
and the release is cancelled before the command sender drops so that read
already says released. Wake order is not what does it — a command already queued
wakes that consumer ahead of the owner. A burst already inside the entry when the
cancel lands finishes. A fetcher checks the completion handle before
queued IO and after IO, skipping unnecessary decoding. IO and JavaScript already
executing may finish; cancelled completions are discarded. Dropping an unanswered
completion for a live view reports a resource failure, including when a worker
exits before answering. Other views and their group remain alive; the last
group/view handle joins the group's threads.

Source requests select a module or stylesheet payload. A
`SourceRequest::Module` — the entry, an import, a worker script or a
synchronous load — carries an absolute URL Rust resolved, in its WHATWG
serialization; a font carries the absolute URL the document resolved; a
stylesheet or fetch carries the URL as it was named, and the fetcher resolves
it against its own base, which must equal `ViewSources::base_url`. The fetcher owns transport policy. That call, the optional
`preload_source` hint, `request_image`, `request_document`, `service_images`
and the `FrameImages` supertrait are the whole protocol. Every method is synchronous — no transport
future crosses this interface, and core
names none of a fetcher's own transport API. The protocol carries no
response-size limit; each fetcher owns the bound for the response it
materializes.

An engine thread is `jobs.rs`'s `JsThread`: a tokio `current_thread` runtime
with a `LocalSet`, and a FIFO of jobs its top loop runs *between* two turns of
that scheduler. The split is the execution model. **Tasks wait and route**; they
never run JavaScript, touch a document or borrow the shared `ScriptRuntime`.
**Jobs are the only place any of that happens**, and because the loop calls them
outside every `block_on`, a job may block: `JsThread::wait` is a fresh
`block_on` over the same `LocalSet`. While a job is parked on one, the
scheduler keeps going — channel reads, lifecycle signals, acknowledgements,
resource routing, other realms' timers — and no other job runs. Jobs pushed
meanwhile queue behind the parked one and run in order once it returns, which is
why an entry may hold both its borrows across its own wait.

A view is a set of tasks on that `LocalSet`, one per thing it can wait for, and
tokio owns the polling, parking and waking. `serve_view` is the owner and has
exactly one wait of its own — the view's end; it queues the realm-opening job
before it spawns anything and waits for none of the view's sources;
`load_entry` completes the entry when its answer arrives; `consume_commands` is
the one ordered consumer of the command channel; `consume_metrics` settles the
page once per change of the painter's metrics; `consume_worker_events` is the
one ordered consumer of this view's workers, which, as `consume_commands` does,
runs what is queued when it reads as one entry, each event delivered by its
own call and checkpoint, and stops at an end served meanwhile; the epilogue
spawns one
`load_module` per resource load an import produced, one `settle_future` per
`Future` a `.then` asked the realm to settle, and one `load_font_face` per
`@font-face` rule a mounted sheet declared; `serve_clock` owns the realm's one
pinned sleep and watches the runtime-wide checkpoint generation. Nothing is
spawned per input: an ordered stream stays serial because one consumer reads it
with `while let Some(x) = rx.recv().await`.

Every one of them reaches the realm through `enter` in `realm/owner.rs`, the
one JavaScript execution boundary, which a view's page shares with every worker
(see [Realm construction and driving](#realm-construction-and-driving)). It
queues a job and answers with what that job returned. The job runs the owner's
`before_operation` hook, which on a page moves the document's animation clock
to the painter's (see "Animation timeline") and lays out what a held commit
owes (see "Every job starts at the painter's clock"), then one synchronous operation
under the borrows of the shared runtime and the realm, and then the epilogue.
The epilogue is one function for both kinds of owner: the steps both have are
written in it once, and what only a page has is a hook of the page's
`RealmOwner` impl, run at a fixed place among them. For a page the order is —
due timers first, because whatever just ran may have armed or
cleared one and its mutation should ride the same frame (the page's hook also
ends the batch those callbacks ran, which runs the collection their removals
may have made due); the commit next, so the frame exists before anything
implying it — unless the entry was entered as one that may hold (a burst of
image reports alone, or a component-event delivery) and ran no JavaScript and
applied no frame post, in which case a bound view holds that commit for the
painter's next frame post (`crates/bobcat-core/docs/painter.md`); then the
`<text>` `layout` reports
that commit left, drained into the component events (`queue_text_layout_events`); then the resize
observations that commit moved, updated here and, when an entry was queued,
posted as one fresh entry (`Page::post_resize_notifications`), which runs the
observers' handlers and then dispatches `layoutchange` at each element the
document's `layoutchange` observer recorded (`notify_resize_observers`;
posted before the intersection delivery, as HTML gathers resize observations
before it updates intersection observations); then the intersection observations that commit — or a scroll
adopted inside the encode window, which commits nothing — moved, updated here
and, when a threshold was crossed — or when the Lynx exposure service holds
changes, as it does after `lynx.stopExposure`/`resumeExposure` — posted as
one fresh entry, which runs the observers' handlers and then delivers the
exposure changes those handlers recorded: each `uiappear`/`uidisappear`,
then each `bobcat:exposure` record event at its element — those the
`uiappear`/`uidisappear` listeners queued included — under one microtask
checkpoint per realm called (`Checkpoint::Deferred`), out of which that
realm's Lynx layer sends one `exposure` and one `disexposure` list to its
background thread; then the two
batches of engine-decided events the entry may have
left owing — the `contentvisibilityautostatechange` events that commit decided,
and the component events the entry produced (an `<image>`'s `load`/`error`, a
`<dialog>`'s `cancel`/`close`, an overlay's `showoverlay`/`dismissoverlay`,
a `<text>`'s `layout`),
each posted as one fresh entry rather than run here, so a handler's own
mutation gets a commit of its own; component events are posted once the
commit ran, or while it is held for a frame post, so an image's `load` runs
before the frame that shows it, measures the box that frame will show (the
delivery lays the document out before it dispatches a name a listener is
registered for, or runs a due timer) and has its
handler's mutation committed with the image, unless an entry that cannot
hold is already queued ahead of the delivery and commits first (see
"Ordering guarantees") — the boot report, the
frame-post acknowledgement, the module requests the operation left other than
the MTS entry's own, the futures it asked to settle, the `@font-face` loads its
sheets declared, the next timer deadline republished only when it moved, and
finally the checkpoint generation as of this entry. The resize, intersection
and exposure deliveries a held image report's box owes therefore run after
its `load`: the epilogue that finds them is that of an entry that laid the
box out — the delivery, when it laid out for a listener, or the entry that
commits — and they are posted behind the delivery, unless a delivery of the
same kind already queued ahead of the `load`'s delivers them (see "Ordering
guarantees"). A report whose own entry commits has them posted by that
entry's epilogue, ahead of the `load`. The commit, the text
layout drain, the two observation updates and the four posts are the page's
`after_timers` hook; its `mark_booted(true)` makes the boot report owed
(`BootReport`, `main/boot_report.rs`), and
its `after_boot` sends `ScriptFinished` once a frame is published and then
the acknowledgement; and the font loads are its `after_settles`.
`Settles::settle` is the epilogue alone, for a wake that carries no operation
of its own; `Settles` is one blanket impl over every `RealmOwner`.
`Page::open_realm` is a job too, and the one before the realm exists that does
not go through `enter`, because the realm it would enter does not exist until
it returns; it runs the first epilogue itself once it has stored the realm.
After the end, the disposal exchange the page runs as its `before_release` hook
and the release of the realm are `after_end` jobs, which run past the latch and
the epilogue because the view has already ended. A command opens a burst: the
rest of what is already queued goes with it, bounded by the length the count
was taken from, so a host's whole round of input is one entry, one commit and
one acknowledgement rather than one of each per command. A burst of image
reports alone is one entry whose commit waits for the next frame post, so the
reports of one display frame are one commit. A `ToMain::Posted`
marker in the burst adopts the painter's scroll offsets where it stands. The
frame post it took carries a fence — how many commands the view had been sent
before the post — and is applied once, after the last command of the first
burst that has applied that many, so the events a painter pass dispatched and
the host's own updates run before the frame its acknowledgement implies, even
when the marker was collected ahead of them. A `ToMain::ModuleCallback`, a
native module's answer to the MTS realm, is in neither count: it is sent
outside the seat's counting sender, and the burst that holds one applies it
without counting it as applied. The consumer awaits that burst's job before
reading the channel again, so what arrives meanwhile is one later burst.

**Nothing of a view is served outside a job.** Opening the realm is that
view's first job, queued before its own tasks exist, so a burst that arrived
before the realm did is a job queued behind it and finds a document. The cost
is that a frame post is acknowledged by a job too: while any job of the group
is parked — an entry's `adoptStyleSheet` or `require` among them — the
acknowledgement waits with it. Boot parks for its startup sources only
inside its first flush, on the listed author sheets that have not arrived; the
entry is a task of the view that enters the realm when its answer arrives.

That checkpoint watch is a runtime-wide `u64` bumped inside
`ScriptEngine::checkpoint`. The promise-job queue belongs to the runtime rather
than to any realm, so a view whose import finished inside a *sibling's* entry
into JavaScript has to settle what its own realm owes; the checkpoint arm of
`serve_clock` is how it learns to, and comparing the generation against the one
the epilogue recorded is what keeps a page's own entries from waking it. The
generation is also bumped, by a job, whenever a view task on `bobcat-main` or a
worker task on `bobcat-workers` ends, whether it returned or panicked: a task
that ended part-way through may have left the shared queue with work in it, and
a panic inside one of its jobs is caught there, after which the task returns
normally. The bump settles every other realm on that runtime once; it does not
drain the queue itself.

An end is one signal rather than a message anything has to race. A view and a
worker are both built from `lifetime.rs`'s `Lifetime`: the `JoinSet` holding
that object's tasks, the `CancellationToken` that ends them, a thread-local
latch, two report latches, and the deadline and checkpoint generation that
object's one `serve_clock` task reads. The driver's `end` — the command channel
closing, a cancelled load, a startup failure, a panic in any task — sets the
latch synchronously, cancels the token and withdraws the armed deadline, and
the call that did so then runs the owner's `on_end` hook: a page's acknowledges
whatever frame post was pending — one a burst applied and the epilogue has not
acknowledged yet, or one a marker took that no burst has applied — so a painter
blocked on it is released rather than left waiting for a frame that will never
come; what the mailbox still holds is dropped with the page. That holds for
every way a view ends, a `StartupFailed` or a `Panicked` as much as a release.
Every entry point returns at once when the latch is set; the owner (`run_owner`
in `realm/owner.rs`), whose one wait is the token versus the next task to
finish, then mirrors a cancellation that came from another thread onto that
latch, aborts and awaits every task of the view — which is what makes it the
last owner of the page — runs the page's JavaScript disposal, and drops the
realm in a job of its own. Why a view ended is recorded nowhere: what the
embedder was told is whatever was reported before the end, and a release is the
token having been cancelled from outside. A report that ends the object — a
view's `StartupFailed`, a worker's `Failed` or `Closed` — goes through the
driver's `terminal` and the lifetime's terminal latch, so the first is the only
one sent. A panic is the one end that owes a report whatever was reported
before it, `Panicked`, through a panic latch of its own that the terminal latch
does not gate, and the payload rides the `JoinError` the set yields.

## Public and private boundaries

The public facade is two handles. `LynxView` is the page: it owns the host's
resource system, and its `pump` is the only call that advances the resource
protocol — hand out the source asks, give the fetcher its `service_images`
moment, name the sources the last walk discovered, write the completed loads
back, and return the lifecycle events the turn produced. `Painter` is where
pixels go: input, resize, occlusion, refresh, offscreen ticks, capture, and a
`pump` that draws the frame it owes. Neither exposes a tree getter, document
getter, script-realm handle, decomposition method, or way to mount a
stylesheet or start a second entry module. `LynxView<F>` carries only the
view-owned `ResourceFetcher` type. The embedder's event-loop wakeup is a
separate group constructor generic held by `bobcat-main`, not another owner or
thread represented in either handle.

The following types are private to `bobcat-core`:

- the link — `ToMain`, `ViewNotice`, and `Published`;
- `MainThreadRuntime`, its `DocumentSlot` and `DocumentIngredients`, and its
  Element-PAPI host implementation;
- `LynxDocument`, `Viewport`, and `new_document`;
- the concrete QuickJS realm adapter.

This prevents an embedder from bypassing commit ordering, mutating the tree
beside JavaScript, reaching the main-thread document at all, submitting a
scene independently of the painter, or evaluating code directly in the view's
realm. A `Painter` is public, but everything it holds of a view is
non-owning — a `watch` receiver, and a `Weak` on the view's seat, which holds
the view's command sender and its handle on the host's resource system — so it
is a second *observer* rather than a second way to drive a view.

## The core-owned JavaScript engine

The script engine is not an injected capability. `bobcat-core` owns its
`QuickJS` runtimes and every realm on them outright, behind the crate-private
`main::quickjs::ScriptRuntime`/`ScriptEngine`, which are created on the thread
that owns them and never leave it — deliberately not `Send`, and unnameable
outside the crate.

A group has two runtimes, on two threads. `bobcat-main` carries one realm per
view: same heap, same atom table, same job queue, no value crossing between
them, and each with its own global object and native modules.
`bobcat-workers` — owned by the group, started by `LynxGroup::new` beside
`bobcat-main` and joined by the group handle's drop after it — carries the
other, with one task and one realm per live worker. It is an independent
runtime environment rather than something `bobcat-main` offloads work to:
`bobcat-main` holds one sender on it, sends three messages (start a context,
post to a context, stop a context) and receives events back.
The one other thing that crosses is a flag `bobcat-workers` sets when it traps,
which `bobcat-main` reads before each `Start`. Separating
them is the whole point of a worker: script that must not stop the thread that
owns the document. Because `QuickJS` binds a runtime to one thread, that
separation is also what makes "a worker cannot touch the document" structural
— there is no path from a worker realm to a `LynxDocument`, and no value of
either runtime can be named by the other.

A group can have a third thread, `bobcat-observer`
(`crates/bobcat-core/src/observer/`), with no QuickJS runtime and no realm. It
derives what a consumer of a view's DOM needs — the accessibility tree now
(`crates/bobcat-core/docs/accessibility.md`; the design is
`docs/observer-design.md`) — away from the thread that owns the document. It
exists only while a view of the group is observed:
`LynxView::set_accessibility_active(true)` takes an `ObserverLink` from the
group's `ObserverHome` on the embedder thread, which starts the thread when
no link is alive, and sends the link to the view's `DocumentSlot` on
`bobcat-main`; the last link dropped joins the thread. The embedder thread
starts it, as it starts the group's other threads, because on wasm32
`bobcat-main` is a Worker that never returns to its event loop and so cannot
start another Worker. A group in which nothing is observed has no thread, no
channel and no mirror, and its documents record nothing. While a view is
observed its document records DOM operations and the paint-order build
records the box tree (`Document::observe`, `Document::set_box_tree_recorded`).
At the end of each settled entry (`settle_entry`, after `commit_if_dirty`)
`bobcat-main` sends one `ToObserver::Commit` on a `std::sync::mpsc` channel:
the operations taken from the document, the `Arc<CommittedFrame>` when its
commit id is new, and the scroll offsets the document adopted from the
painter when they changed, all of it immutable. The observer applies them to
a `Mirror` of its own and derives from the mirror and the frame, so it never
reads a `Document`; it posts the result on the view's `HostOutbox` as
`ViewNotice::AccessibilityUpdate`, which wakes the embedder. Nothing else
sends to it, and it sends nothing to `bobcat-main`.

Both threads open a realm through one constructor, `realm::open_realm`. It
creates the realm on that thread's runtime, enables module loading, and
installs the core every realm has under `bobcat-internal:host`: the
display-frame demand, the timer pair, the three `Future` members,
`fetchResource`, the two members `bobcat:module` is written over,
`requestModule`, and the two
`bobcat:diagnostics` is written over, `reportScriptError` and
`logScriptMessage`. They reach the view through the `HostOutbox` the caller
passes, whose token is the view's for an MTS realm and the worker's own for a
worker realm, so a synchronous wait in either ends with the realm that asked,
and a worker realm's diagnostics reach the host from its own thread, with no
message to the main-thread realm. The realm's other
host modules are a parameter of the same call: the document, stylesheet,
startup, nested-page (`framePage`, `resetFrame`, `closeRealm`) and `Worker`
members for an MTS realm, `bobcat-internal:worker` for a worker realm, and
`bobcat-internal:native-modules` for both, which `native_module::install`
installs with the same one member in each. So is what the realm's
`ShadowRealm` children get beyond the core, a `ChildHostModules`: an MTS
realm passes its document members and `Worker` members over a worker owner of
each child's own, a worker realm nothing. The
constructor names no realm kind. It is told two things: the key the realm's
display-frame demand is reported under, `None` for an MTS realm and the
worker's key for a worker realm, and the `ScriptSource` its `ScriptReported`
and `ConsoleMessage` carry, `Main` for
an MTS realm and, for a worker realm, `Worker { id, url }`: the id of its
key and its script URL, whatever that URL is. Since
both runtimes register
every built-in module, these host modules are also what decides which
built-ins a realm can link. The core ends with the TC39 `ShadowRealm`
constructor, so every realm kind has it as a global; each `new ShadowRealm()`
is a child realm that `realm/child.rs` furnishes with the same core over
tables of its own and then its owner's `ChildHostModules`, keeps in the realm
core's `ChildRealms` and leaves to the owner's epilogue to service (see
below). An MTS realm's child therefore has the page realm's document members
over the same document — with its startup strings answering `undefined` and
no `bobcat-internal:native-modules` — as the same code, and `Worker` members
of its own, whose workers report on the view's one worker channel and are
delivered to the child (`main/workers.rs`'s routes, read by
`dispatch_worker_event`) and end when the child is freed: `createPage` and `flushElementTree` do not know which realm
calls them, and the only difference is the child's `retired` flag, which its
`closeRealm` sets. A `frame` is a custom-element ability: the `frame`
component (`main/tree/frame.rs`) builds a nested page `page[part=page]` in
its shadow root for each card — the first in `constructed`, each later one
when `resetFrame` frees the last — and queues its connections as
`ComponentEvent::Frame`, which the runtime dispatches at the frame as the
internal events `bobcat:frameconnected`/`bobcat:framedisconnected`;
`bobcat:element` files its own listener for both on every frame it creates,
so the listener table calls the realm that holds the frame's handle, at any
depth, and it hands the change to `bobcat:frame`. What makes a child is
`bobcat:frame` (`packages/bobcat-element/src/frame.ts`), when a `frame`'s
`src` is written or a frame with a `src` is connected again: it resolves `src`
against the view's base (`resolveUrl`), fetches that URL, creates the child,
and calls `bobcat:frame-boot`'s `boot` in it, which reads the nested page
(`framePage`), makes it the child's page root (`__BobcatUsePageRoot`), mounts
the card's sheet on the frame's shadow root (`adoptStyleSheet(url,
shadowRoot)`), runs the card's `root` with the frame's `data` and
`global-props`, dispatches the frame's `load` at the nested page (a bubbling,
composed synthetic event, which the realm holding the frame's handle hears
retargeted to the frame) and connects the card's own BTS — a `Worker` at `bobcat:bts`
the child creates, its entry `U#background-thread` — whose `initialize`
carries the view's native module table; later writes `bobcat:frame` hands the
running child as its `updateData`/`updateGlobalProps`, which post to that BTS
too. A new `src` or a disconnection calls the child's `dispose` with a
`done` of the frame's own. The child stops its card's exposure with
`sendEvent` — `switchExposure(0, 1, ids)` over the elements its realm
registered, which only it knows — lets go of its own frames' cards, and —
at once when the stop answered `0` and none of those cards waits, otherwise
once the next intersection delivery entry has dispatched the stop's records
at its still-live elements and its flush has posted the last `disexposure`
list — disposes of its BTS (`closeRealm` follows once that is acknowledged;
the child is kept while its worker runs) and calls `done`, which runs
`resetFrame`, freeing the old card's nested page with everything under it
and the shadow root's sheets — the old card's stopped elements with them —
and building the next card's page. A load of the frame waits for that reset
(see `crates/bobcat-core/docs/frame.md`, "The frame's lifecycle"). A worker realm's child has the
core alone.

### Realm construction and driving

There are two kinds of realm: a view's MTS realm on `bobcat-main`, and one
worker realm per `new Worker` on `bobcat-workers`. The BTS is a worker realm:
boot creates it as `new Worker("bobcat:bts")`, and the URL `bobcat:bts` is all
that sets it apart from any other worker (see
[Workers, modules and the boot module](#workers-modules-and-the-boot-module)).
Both kinds are opened by `realm::open_realm` (`realm/mod.rs`), driven by the
one driver in `realm/owner.rs`, and report their failures through the tables
in `realm/policy.rs`. What differs between them is what the opening call is
passed and what the realm's owner — a `Page` (`main/page.rs`) for the MTS
realm, a `Worker` (`background/thread.rs`) for a worker realm — adds to the
driver. The worker column names where the URL `bobcat:bts` makes a
difference.

| | MTS realm | worker realm |
| --- | --- | --- |
| Opened by | `Page::open_realm`, the view's first job | `Worker::boot`, the worker's first job, queued as its `Start` is served |
| Root module | `bobcat:boot`, which Rust generates: the page configuration, the screen and the BTS entry's URL as literals, the `Document`, `try { await import(<entry URL>) } catch`, then the BTS, the render and the first flush | the module at its URL itself, loaded the way `import(<URL>)` loads one, with nothing written around it and no global scope installed first. The BTS's URL is `bobcat:bts`, which imports `bobcat:worker` and `bobcat:timers` first; a script at any other URL imports them itself when it uses them |
| Entry completed by | `load_entry`, from the answer `create_lynx_view` asked for | the driver's `load_module`, as every import is: the load of the root module in `Worker::boot` raises the request, and that job's epilogue asks the host through the worker's `HostOutbox`. A URL under the engine prefixes never becomes a request: the realm's own loader loads it or refuses it. `bobcat:bts` is such a URL, and it imports the BTS entry the `initialize` message names once that message has arrived, as an ordinary import |
| Core members on `bobcat-internal:host` | `requestScriptFrame`, `setTimer`/`clearTimer`, `waitFuture`/`takeFuture`/`settleFuture`, `fetchResource`, `resolveUrl`, `resolveModuleUrl`/`loadModuleSync`, `requestModule`, `reportScriptError`/`logScriptMessage`, and the global `ShadowRealm`, whose children get the same members (`requestScriptFrame` a no-op) | the same |
| Host members of its kind | on `bobcat-internal:host`: the document, tree, attribute, readback, stylesheet (`hasStyleSheet`, `preloadStyleSheet`, `adoptStyleSheet`), event-name, startup-string, nested-page (`framePage`, `resetFrame`, `closeRealm`) and `Worker` members | `bobcat-internal:worker`: `postWorkerMessage`, `closeWorker`, `workerName`, the same members at every URL |
| `ShadowRealm` children's host members | the page realm's, over the same document and as the same code, the `Worker` members over a worker owner of the child's own (its workers are delivered to it, keep it while they run and end with it); startup strings `undefined`, no `bobcat-internal:native-modules`; `closeRealm` retires the child, after which its `dropElement` and `releaseElement` are silent | the core alone |
| Startup strings | `initData`, `globalProps`, `initialProcessor` and `nativeModuleTable`, one-shot members `bobcat:runtime` reads as it is evaluated | none. The `initialize` message the MTS realm's `__BobcatConnectBackground` posts to the BTS carries `initData`, `updateData`, `processorName`, `cacheData` and `globalProps` as the MTS realm processed them, the BTS entry's URL, the MTS realm's `SystemInfo` and the view's native module table. A worker at any other URL is posted no `initialize` |
| `SystemInfo` | `ViewSources::screen`, written into the boot module as three number literals: a `bobcat:runtime` export and `lynx.SystemInfo` | the BTS's is the MTS realm's own, from `initialize`: `bobcat:bts-runtime` builds its export, `lynx.SystemInfo` and a global `SystemInfo` out of it before the BTS entry is imported, so both realms report the numbers boot's literals read as. A worker at any other URL is posted no `initialize`, and a `bobcat:bts-runtime` it imports reports the runtime constants alone |
| `NativeModules` | `bobcat-internal:native-modules` with `invokeNativeModule` alone; `NativeModules` is `undefined`, and there is no native module API over the transport (see `docs/tracking/deviations.md`). The view's module table is the startup member `nativeModuleTable`, which `bobcat:runtime` posts to the BTS unread | the same host module. The BTS's table is the one `initialize` carries, which `bobcat:bts-runtime` builds `NativeModules` from before the BTS entry is imported; a worker at any other URL is posted none, and its `NativeModules` is empty |
| `console` | a module binding: `bobcat:runtime` re-exports the `console` of `bobcat:diagnostics` | the global `console` `bobcat:worker` installs; `bobcat:bts-runtime` exports the same object |
| Creates Workers | yes: `createWorker`, `sendWorkerMessage`, `terminateWorker`, and the `bobcat-internal` class over them | no |
| Frame demand key, `ScriptSource` | `None`, `Main` | the worker's key; `ScriptSource::Worker { id, url }`, the id of that key and the worker's script URL, which `WorkerOwner::start` on `bobcat-main` and `Worker::boot` on `bobcat-workers` each write from the key and the URL. Rust has no check that tells the BTS apart: its `url` is `bobcat:bts` |

The native module transport is the same in every realm. A call names the realm
that made it, and `LynxView::pump` answers it through the view's command FIFO
(`ToMain::ModuleCallback`) for the MTS realm and through the worker's inbox for
a worker. Only the BTS is posted a table that names modules, so the
`NativeModules` of a worker at any other URL, if it imports
`bobcat:bts-runtime`, is an empty object. `pump` checks the module and method a
call names against the view's modules, not against the caller's table, so code
in any other worker or in the MTS realm that imports the internal module
`bobcat:native-modules` directly can still call a module the view has.

**One built-in table.** Both runtimes are built by `esm.rs`'s `build_runtime`,
which registers the same twenty-six built-ins, `BUILTIN_MODULES`, and reserves
the two engine prefixes `bobcat:` and `bobcat-internal:` on the runtime. The
host modules a realm declares decide which built-ins it can link: importing a
host module the realm does not declare fails with a `ReferenceError`, and
importing a member its host module lacks fails at link with a `SyntaxError`. A
name under either prefix that no runtime registered and no realm declared fails
where it was asked for — an `import`, or a `require` through `loadModuleSync` —
with a `ReferenceError` (`module '<name>' is not preloaded`), in the bridge's
own loader, and is never sent to the fetcher. `bobcat-internal`, the `Worker`
class, has no colon and is covered by neither prefix; both runtimes register
it, so it is never fetched either. The prefixes are the module loader's check
alone. `createWorker` asks the host for nothing and checks no prefix: the realm
loads a `new Worker` URL as the worker's root module through the loader, which
loads a registered name such as `bobcat:bts`, refuses an unregistered one as
above, and raises a module request for any other URL the realm has no source
for. The startup requests `create_lynx_view` makes, stylesheets, fonts and
fetches are not checked.

**The driver.** An owner supplies the driver a `RealmOwner` impl: where its
`Lifetime`, its runtime, its realm and its `HostOutbox` are, where its reports
go (an `EngineEvent` to the host for a page, a `WorkerPayload` to the creating
realm for a worker), which table its failures are read from, and the hooks
below. The functions in `realm/owner.rs` are the rest, written once:

- `spawn` starts a task of the owner under a guard that ends the owner if the
  task unwinds;
- `enter` queues one job and answers with what its operation returned,
  `enter_holding` queues one its caller marks as one that may hold its commit
  for the next frame post, and `enter_entry` is that job's body, which
  `enter_now` runs inline for an entry that may not hold: it returns
  `None` for an owner that has ended, borrows the shared runtime (`None` for a
  runtime that was never built), borrows the realm (`None` before it opened
  or after its release), runs the owner's `before_operation` hook with the
  runtime and that mark — a page's moves the document's animation clock to
  the painter's and starts the entry in the realm's commit policy
  (`CommitPolicy`, `main/runtime/commit_policy.rs`), which records the
  checkpoint generation of an entry that may hold and, while a commit is
  held, lays the document out unless the entry may hold; a worker has none —
  then the operation, and then the epilogue;
- `end` sets the lifetime's latch once, and the call that set it runs the
  owner's `on_end` hook: for a page the end of a held commit (it clears
  `Published::commit_held`) and the acknowledgement of a pending frame post,
  nothing for a worker;
- `terminal` sends an event that ends the owner through the lifetime's
  terminal latch and then ends it, and `trapped` sends the table's Panic row
  through the panic latch and then ends it;
- `run_owner` is the owner task's tail: the lifetime's wait, `end`, the reap
  of every task, the owner's `before_release` hook — the page's JavaScript
  disposal, nothing for a worker — and a job that releases the realm;
- `after_end` is a job against the realm after the end, with no latch and no
  epilogue, which `before_release` and the release run as.

`Settles`, which `serve_clock`, the unwind guard and `run_job` in
`lifetime.rs` are written over, is one blanket impl over every `RealmOwner`.

The epilogue's steps and their order are the contract, for both owners:

1. nothing, for an owner that has ended — by its operation, or by a task
   that ran during a synchronous wait inside it;
2. the due timers, each callback that threw reported under Timer: on a page
   the realm's timers and then the end of the batch they ran, which runs the
   collection their removals may have made due; on a worker none once its
   script has called `close()`;
3. nothing more, for an owner that ended while those callbacks ran: a
   callback parked on a synchronous wait lets the thread's tasks run, and a
   `Terminate`, a release or a panic in another task of the owner may end it
   there. The callbacks of the batch after that one still run, and what they
   threw is still reported;
4. `after_timers`: on a page the commit — skipped while a listed sheet is
   outstanding or has failed, and held for the next frame post by an entry
   entered as one that may hold that ran no JavaScript and applied no frame
   post — and the posted content-visibility and component-event
   deliveries; on a worker a `close()`, which ends it with
   `Closed` through `terminal`;
5. nothing more, for an owner that step ended;
6. the boot report, until the root module has settled: a root module that
   settled is marked booted in one call that carries whether it was
   fulfilled (`mark_booted`, which on a page makes the report owed for a
   module that finished and leaves no report to make for one that
   rejected), while a worker's mark releases the posts its consumer held; a
   root module that rejected is also reported under the page's
   `BOOT_REJECTION` scene on a page — a worker's `BOOT_REJECTION` names
   none, because the entry the rejection happened in has already reported
   it;
7. nothing more, for an owner that report ended;
8. `after_boot`: on a page `ScriptFinished`, while the report is owed and a
   frame is published — this entry's commit or an earlier one's, never a
   frame held while no painter has bound the view — and then the frame-post
   acknowledgement, after both the commit and the boot report;
9. the module requests the operation left, each asked of the host through the
   owner's `HostOutbox` and spawned as a `load_module`, except the one
   `entry_name` names, which is the MTS entry alone, answered by `load_entry`.
   A worker names none: its script is one of these requests, raised by the
   load of its root module (a worker whose URL is an engine name raises none,
   because its realm's loader loads that root module);
10. the futures a `.then` asked the realm to settle, each spawned as a
    `settle_future`, then each `ShadowRealm` child's, as a
    `settle_child_future`;
11. what the realm's `ShadowRealm` children left unhandled, one rejection per
    child, and then what the realm itself left beside them, each reported
    under ShadowRealm; skipped for a realm with no children;
12. `after_settles`: on a page one `load_font_face` per `@font-face` rule the
    sheets mounted by the operation declared; on a worker, the arming of
    the thread's owed boot collection;
13. the release of every child nothing needs any more, outside every
    JavaScript call;
14. the next timer deadline, the earliest of the realm's own and every
    child's, republished only when it moved;
15. the checkpoint generation, last, so it names the generation this entry ran
    the shared job queue up to, which is what `serve_clock` compares a bump
    against to tell this owner's entries from a sibling's.

**`ShadowRealm` children.** A child has no entries of its own: its code runs
inside the owner's entries, so the owner's epilogue services it at the steps
above. Its timers run in step 2 beside the realm's own, through the owner's
`run_due_timers` — a page settles the removals a child's callback made in the
same batch, and a worker that called `close()` runs a child's no more than its
own. Its module requests (step 9, after the realm's) are asked of the host
through the owner's `HostOutbox` and completed in the child by a
`load_child_module`, and its future settles (step 10) delivered into it by a
`settle_child_future`; each task finds the child by its key when it enters,
and drops what it carries for a child released meanwhile. Step 11 reads the
children's rejections because an entry's checkpoint reports for the owner's
realm alone and leaves a child's queued for the child, and the owner's beside
them because a child's operation can leave one in the parent — an
`importValue` that rejects when the child's module load completes. Step 13
frees a child once no `ShadowRealm`, wrapped function or pending
`importValue` of another realm refers to it, no timer of its is armed, no
load or settle of its is in flight and no worker of its own is running (a
retired child goes all the same); it is the only place a child is freed
while its owner lives, because freeing a realm collects the whole runtime and
no JavaScript call may be under it. A child the hook could not furnish is kept
retired until that step. Otherwise the children go with the realm core, after
the owner's realm. Each operation on a child takes it out of the list and puts
it back, so a `new ShadowRealm()` in the child's own code adds a grandchild to
the same flat list without meeting a borrow of it.

Each "nothing more" skips every later step, not only the reports: an owner
that has ended asks the host for nothing, spawns nothing and re-arms no timer
deadline its end withdrew. A worker its creator terminated while a timer's
callback was parked therefore does not report the `Closed` of a `close()` that
callback made first.

The engine forces a collection in two cases, and the epilogue schedules a
deferred one when needed. On the MTS realm, only a batch whose uncollected
removals reach `HIGH_WATERMARK_REMOVALS` (2048) runs a synchronous collection in
`finish_batch` as a safety ceiling; ordinary batches below that threshold
report their pending removals at the end of the epilogue (`after_settles`) to
the group's coalesced `DeferredGc` scheduler, which runs `JobKind::GarbageCollect`
during post-publish idle slack (`DEFERRED_COLLECTION_DELAY`, debounced across
active `begin_frame`/`vsync` bursts up to `SOFT_WATERMARK_REMOVALS` or
`DEFERRED_COLLECTION_MAX_AGE`) so `CommittedFrame` reaches `Painter` without
stalling on `JS_RunGC`. And freeing any realm's QuickJS context,
which releasing an MTS realm or any worker realm does — and so does the
epilogue's release of a `ShadowRealm` child, the one collection an epilogue
can cause — is followed by a
collection of the whole runtime that realm was on: the bridge's
`qjs_context_free` runs it, because a realm's global object is cyclic and only
a collection reaches its finalizers. That collection covers every realm on the
runtime, so releasing one view or worker also collects what the other realms
on that runtime left unreachable. The worker runtime has no removal-driven
trigger: between two realm releases it is collected only on QuickJS's own
allocation pressure, and, on a native build, once after its first BTS entry
has loaded (below).

On a native build neither runtime collects while the group's first view
boots. QuickJS starts a collection when an object allocation would take its
heap past a threshold, 256 KiB at first and 1.5 times the heap after each
collection, so a boot that grows a realm to 20 MB collects the whole heap
about ten times. Both runtimes are built with the threshold at
`BOOT_GC_THRESHOLD` (64 MiB, `main/quickjs.rs`) instead, and `ScriptRuntime`
keeps it there until the boot ends: on `bobcat-main` when an MTS realm has
booted (in the epilogue that finds its boot module settled,
`Page::after_settles`: that is after a frame was published only if a painter
had bound the view by that epilogue, whose `commit_if_dirty` publishes the
held frame before the boot check, and otherwise the newest commit is still
held and no frame has been published), on `bobcat-workers`
when a BTS has marked `loadBackgroundEnd` (its entry evaluated). The boot's
end owes one collection: the page reports it to `DeferredGc` beside its
pending removals, so it waits for idle as they do (a page that ends first
pays it in its `before_release` collection, and any other page's settle
while it is owed reports it again). On `bobcat-workers` the owed collection
is the thread's, not the worker's that ended the boot: every worker's settle
while it is owed arms one `JobKind::GarbageCollect` job
`DEFERRED_COLLECTION_DELAY` later if none is scheduled (`OwedCollection`, `background/thread.rs`), which
runs in the realm of the worker that settled last, a failure reported under
`Scene::Collect`, or, when that worker ended inside the delay, on the
runtime alone, followed by a bump of the checkpoint generation; the
`FinalizationRegistry` jobs it queued then wait for the next checkpoint of
any realm on the runtime. The first collection that goes
through `ScriptRuntime::run_gc` — the owed one, a removal-driven or safety
collection, the one a page's `before_release` runs — sets the threshold to
1.5 times the heap it leaves
(`malloc_size`, read from `JS_ComputeMemoryUsage`), which is QuickJS's own
rule after a collection, and from then on the runtime is on QuickJS's
schedule, a later view's boot included. The collection the bridge makes
when it releases a realm (`JS_RunGC` in `qjs_context_free`, above) does not
go through `run_gc`: it neither ends the boot nor moves the threshold. A
heap that reaches the cap is collected by QuickJS as usual, which sets the
threshold to 1.5 times what that collection leaves. A BTS whose entry never
settles never marks `loadBackgroundEnd`, so the worker runtime's boot does
not end and, with no removal-driven collection on that thread, it keeps the
cap until that collection of QuickJS's own. 64 MiB is the smallest of 16,
32 and 64 MiB at which no boot collection is left on the ten-thousand-row
list, whose BTS heap reaches about 31 MB; the boot's cyclic garbage stays
until the owed collection (4 to 6.5 MB of heap at that card's first frame,
as measured 2026-12-11), and the peak heap and footprint do not change.

A `wasm32` build has no boot cap: both runtimes are on QuickJS's schedule
from their creation and owe no collection (`QuickJsConfig::default` leaves
`gc_threshold` unset there). Every Worker of an instance runs on one shared
`WebAssembly.Memory`, which never shrinks (`docs/browser-wasm.md`), so the
garbage a boot kept until its owed collection would raise the memory's
high-water mark for the life of the page.

`load_module` waits for its answer outside any job and reads it with
`module_answer`, the one reading of an answer to a module request, which
`load_entry` uses too: a script is its response URL and its body (a
`LoadedModule`: the text of `LoadedSource::Module`, or the `ModuleBytecode`
of `LoadedSource::ModuleBytecode`), and an answer of another kind is the text
`the fetcher returned a <kind> for <url>`.
A failed load is the fetcher's own error, which `module_answer` does not
read: a module `load_module` completes, an import or a worker's own script,
carries its text, and `load_entry` carries the `LynxViewError` itself and
makes the text of an answer of another kind a `Script` error. `load_entry`
alone also refuses a script answered from a response URL that is not an
absolute URL, as a `Script` error naming both URLs, because the entry's
response URL becomes `__Card__` — the base every `new Worker` URL is joined
to — for a view that named no `ViewSources::card_url`. A completion the fetcher dropped without answering is
`unanswered_source()`'s failure, through `await_source`. `load_module` then
enters the realm and completes the module under the name it was requested
by: from the response URL, which becomes the module's `import.meta.url` and
the base of its own imports, or with `module '<url>': <reason>`, which
rejects the load that was waiting for it in the realm.
`ScriptEngine::complete_module` replaces a NUL in that text with U+FFFD and
fails a response URL that contains one, because the bridge would refuse
either without completing the module. `settle_future` waits for its
operation and enters the realm to hand the outcome over. What either entry
returns is reported under Module or Future.

A panic that unwinds an owner's own task — `serve_view` or `serve_worker` — or
a whole engine thread is not the driver's to report, because the `Rc` of the
owner that task held is dropped with it. The thread reports it from its own
table of who to tell: `finish_view` and, on Wasm, the panic hook on
`bobcat-main`; `finish_worker_task`, `report_thread_trap` and, on Wasm, the
panic hook on `bobcat-workers`. `report_thread_trap` is the whole thread
trapping: it sets the flag `bobcat-main` reads before each `Start` and sends
`Failed` to the creator of every worker still live there. A panic on
`bobcat-observer` is caught around its loop and sent to every view attached
to it as `EngineEvent::Panicked` with the row `policy::observer_panic`, which
ends the view; the thread sets its own `trapped` flag, which
`ObserverLink::attach` reads before it attaches another view. Each of these builds
its event with the Panic row of its realm kind's table, the row `trapped`
reports through.

**Failure reports.** What a failure is reported as is looked up by the scene it
happened in, in the owner's realm kind's table. `policy::report` reads the
row: a row that ends the owner reports through `terminal`, and any other is
sent as it is. The Panic row of each table is a function of its own, and so is
the MTS table's Disposal row, so nothing that takes a scene can produce
either. A row's prefix is written before the failure's message as
`<prefix>: <message>`; where it is "none" the caller has already named what
failed.

The MTS table, whose events go to the view's host:

| Scene | Event | Ends the view | Prefix | Reported by |
| --- | --- | --- | --- | --- |
| Open | `StartupFailed` | yes | none | `Page::open_realm`: a runtime that was never built, the realm's construction (`opening the MTS realm`), boot's own module (`booting the MTS entry`); `load_entry`, for an entry the fetcher could not load, one it answered with something other than a script or from a URL that is not absolute, and naming the entry (`booting the MTS entry`), each a `LynxViewError` that `StartupFailed` carries as it is, through `terminal` rather than through the row; the epilogue, for a rejection of boot's own module, as `booting the MTS entry` |
| Boot | `ScriptRunError` | no | none | `load_entry`: the entry's evaluation, a module it imports included |
| Module | `ScriptRunError` | no | `loading an imported module` | `load_module` |
| Future | `ScriptRunError` | no | `settling a future` | `settle_future` |
| Timer | `TimerFailed` | no | none | the epilogue |
| Listener | `ListenerFailed` | no | none | an input event (`ToMain::DispatchEvent`) and its editing default action, an editing command's events (`ToMain::Edit`), a batch of component events, what a worker said (`consume_worker_events`) |
| Frame | `ScriptRunError` | no | none | `ToMain::Vsync` |
| HostCall | `ScriptRunError` | no | none | `ToMain::PageUpdate`, `ToMain::ModuleCallback` |
| Collect | `ScriptRunError` | no | none | `DeferredGc::run_due`: what the checkpoint after the collection ran, a `FinalizationRegistry` callback among it |
| ShadowRealm | `ScriptRunError` | no | `in a ShadowRealm` | the epilogue: a rejection a `ShadowRealm` child left unhandled, or the realm itself beside its children |
| Disposal | `ListenerFailed` | no: the view has already ended | none | the page's `before_release`, the JavaScript disposal |
| Panic | `Panicked`, through `EngineEvent::from_panic` | yes, through the panic latch | `the Lynx main thread panicked` | `trapped`, `finish_view`, the Wasm panic hook |

`EngineEvent::is_fatal` names exactly `StartupFailed` and `Panicked`, which
`LynxView::pump` ends a view on, and a unit test pins that an MTS row ends the
view exactly when its event is fatal. `processData` and render hook failures
are in neither table: `main-thread-runtime.ts` catches them and reports a
`ScriptReported` diagnostic, and boot goes on.

The worker table, whose events go to the realm that created the worker:

| Scene | Payload | Ends the worker | Prefix | Reported by |
| --- | --- | --- | --- | --- |
| Open | `Failed` | yes | none | `Worker::boot`: a runtime that was never built, a realm that could not be opened |
| Boot | `Errored` | no | `running the worker's script` | `Worker::boot`, for the load of the root module in the boot job: an engine name the loader refused, or a registered root that threw as it was evaluated |
| Module | `Errored` | no | `loading a worker module` | `load_module`: an import, and the worker's own script — one that could not be loaded or was answered with something other than a script, and one that throws as it is evaluated |
| Future | `Errored` | no | `settling a worker's future` | `settle_future` |
| Timer | `Errored` | no | `running a worker's timer callback` | the epilogue |
| Listener | `Errored` | no | `delivering a message to a worker` | a posted message |
| Frame | `Errored` | no | `running animation callbacks` | a vsync, through `bobcat:animation-frame` |
| HostCall | `Errored` | no | `running a native module callback` | a native module's answer |
| Collect | `Errored` | no | `collecting garbage` | the collection owed once a BTS entry has loaded, as on the MTS table |
| ShadowRealm | `Errored` | no | `running a ShadowRealm job` | the epilogue, as on the MTS table |
| Panic | `Failed` | yes, through the panic latch | `the worker thread panicked` | `trapped`, `finish_worker_task`, `report_thread_trap`, the Wasm panic hook |

The MTS realm that created the worker reports an `Errored` to the host as
`WorkerThrew` and a `Failed` as `WorkerEnded` (see the worker errors below),
and neither is fatal to the view. `close()` is not a failure: step 4 of the
epilogue reports `Closed` through `terminal`, so it shares the terminal latch
with `Failed`, and the first of the two is the one sent.

The epilogue reports the rejection of a root module on the MTS realm alone,
as Open, the page's `BOOT_REJECTION`, because the root modules are different
code. The MTS boot module is the engine's: it catches what the entry's
evaluation throws, and `main-thread-runtime.ts` catches what `processData` and
the render hooks throw, so what rejects it is `bobcat:runtime` reading page
data that is not JSON, the document's construction, connecting the BTS, or
boot's own flush — something the engine could not make ready, which is what
Open means in both tables. A worker's root module is the module at its URL,
and a worker's `BOOT_REJECTION` names no scene. Only the host holds that
load's promise, so a checkpoint of the realm reports its rejection as it
reports every rejection nothing handles: the checkpoint that ends the entry
the load settled in reports it under that entry's row — Boot for the boot job,
Module for the completion of the script or of a module it imports, Timer
for a timer — or drops it with the other leftovers of the one failure that
entry reported. The epilogue reads the load only to learn that it has
settled, so a failure of the root module is reported once, and the worker
goes on running. For a root that throws as it is evaluated that is what HTML's
"run a worker" does. With a script that could not be loaded the worker goes on
too, where HTML never runs a worker whose script fetch failed
(`docs/tracking/deviations.md`). For the BTS that module is `bobcat:bts`,
which imports nothing of the app's as it is evaluated: the BTS entry is
imported later, by the loader `bobcat:bts` hands `bobcat:bts-runtime`, once
`initialize` has arrived, and what the entry throws is reported through the
worker global's `reportError`, not as a rejection of the root module.

A listed stylesheet has no row of its own. The listed sheets are settled by
boot's first `__FlushElementTree`, one at a time in listed order, and nothing
is committed before them. A sheet that failed to load, or that the fetcher
answered with something else, makes that flush throw `loading stylesheet
<url>: <reason>`, which rejects boot's own module: the Open row, a
`StartupFailed(LynxViewError::Script(..))` naming the sheet, and the view ends
without a `ScriptFinished`. A card that settles the listed sheets first — an
`adoptStyleSheet` or a `__FlushElementTree` of its own inside the entry's
evaluation — sees the failure thrown to it, reported under the row of the
entry it ran in if it does not catch it; `DocumentSlot` keeps that first
failure and throws it again from boot's own flush, which fails the boot the
same way.

**Bundle paths.** The MTS realm and the BTS name a bundle's paths by one
rule (`bobcat:section-url`): every body hangs under its container's URL — for
the page, `__Card__`, its `ViewSources::card_url` — the MTS realm naming the
page's own chunks there, and the BTS a path of a registered or lazy
container (`bobcat:lynx-modules`). `bobcat-source`'s `ContainerSources`
registers exactly those URLs, for a page and a fetched container alike.

### Workers, modules and the boot module

The main realm can explicitly import `Worker` from `bobcat-internal`:

```js
import { Worker } from "bobcat-internal";
const worker = new Worker("./worker.js", { type: "module", name: "data" });
worker.onmessage = event => { /* event.data */ };
worker.postMessage({ command: "start" });
// worker.terminate();
```

Every construction opens its own context on the existing `bobcat-workers`
thread. The class is an `EventTarget` with `onmessage` and `onerror`; it is
neither installed on `globalThis` nor available inside a worker. Modules are
the only script kind, also when `type` is omitted; explicit `classic` is
rejected.

A message crosses as a **structured clone**: the host-function boundary
serializes the value with the engine's own serializer (`JS_WriteObject` with
object references, never bytecode and never shared memory), the bytes cross the
existing channel inside a `HostValue`, and the receiving realm rebuilds the
value with `JS_ReadObject`. Preserved: `undefined`, `NaN` and `-0`, `Date`,
`BigInt`, `ArrayBuffer` and typed arrays, cycles and shared references (two
properties naming one object still name one object on the other side), and the
`Number`/`String`/`Boolean`/`BigInt` wrapper objects. A message that is itself
a fixed-length `ArrayBuffer` skips the serializer: it crosses as
`HostValue::Bytes` and arrives as a fixed-length `ArrayBuffer` with the same
bytes (`crates/quickjs-rust-bridge/AGENTS.md`). Refused, because this
first version does not extend the engine's serializer: functions, `Symbol`s,
`Map`, `Set`, `RegExp`, `Error`, `DataView`, and accessor properties. `toJSON`
is never consulted: structured clone has no such hook, so an object carrying
one is refused for the method it holds rather than replaced by its result. A
refusal is thrown synchronously **at the `postMessage`/`dispatchEvent` call**,
in the realm that wrote the value — a `TypeError` for an unsupported object
class or a non-value property, an `InternalError` for an unsupported tag — and
the host is never dispatched to at all, so nothing partial is sent.

Transfer lists, credentials options, and worker-local
`onerror` remain unsupported. `messageerror` is absent because the reader
cannot fail on what the same build's writer produced.

```text
main realm: new Worker(url)
  └── WorkerStart { key, name, url (joined to __Card__),
                    messages: mpsc receiver, events: this view's sender,
                    token, sources: the worker's HostOutbox }
           ────────────────────────────────▶ bobcat-workers: one task per worker
worker realm: the load of its root module, in its boot job
  └── ViewNotice::RequestSource ──▶ LynxView::pump ──▶ request_source
      (through its HostOutbox; not   │ SourceRequest::Module(url)
       for an engine name)           └── SourceCompletion answers the worker's
                                         load_module task
main realm: postMessage / terminate ───────────────▶ that worker's own task
main realm: Worker message/error handler ◀── WorkerEvent { key, payload }
```

The script URL is resolved in Rust, before anything is started: `createWorker`
joins every specifier by URL rules — not import-specifier rules, so `worker.js`
and `?v=2` are relative URLs, and an absolute URL such as `bobcat:bts` joins to
itself — to the creating view's `__Card__`, its `ViewSources::card_url` (a
container page's container URL) or else its entry response URL, which the
realm passes as the third argument; Rust does not keep it. A URL that
does not resolve allocates no key, sends no `Start` and requests nothing, and
`new Worker` throws HTML's synchronous `SyntaxError`. There is one kind of
worker. The BTS is the dedicated worker whose URL is `bobcat:bts`, and Rust
has no check that tells it apart: every worker is named
`ScriptSource::Worker { id, url }`, and the BTS's `url` is `bobcat:bts`.
Whether a URL is requested from the host is
the answer of the realm's module loader, as for any import, and `createWorker`
neither asks the host for anything nor checks a prefix. No `Start` carries the
view's data: the MTS realm posts it to the BTS in the `initialize` message.
Fetching and UTF-8 validation remain fetcher policy. Multiple worker requests
are preserved without coalescing. The host is asked by the worker itself, as
its realm boots; messages posted before the root module's load has settled are
held by the worker. The worker's realm opens as its `Start` is served, with the
view's realm as the model, and loads the module at the worker's URL as its root
module, the way `import(<URL>)` loads one: the engine writes nothing around the
script and installs no global scope before it. For a URL the realm has no
source for, that load raises one module request, which the epilogue of the
worker's boot job sends through the worker's `HostOutbox`, once. A task of the
worker awaits the answer: it needs no main-thread turn and cannot be held
behind a long main-thread script. That task completes the module under the
request URL, from the response URL, and the worker's message consumer holds
what is posted until the root module's load has settled, which is what HTML
does. A script that cannot be loaded (the fetch failed, the answer was not a
script, or the response URL cannot name a module) rejects that load in the
realm, as a throw at the script's top level does, and is reported the same
way: once, as `WorkerThrew`, under `loading a worker module`, the one context
every completion of a module reports under. The worker stays until it is
terminated or collected, as a worker constructed over an engine name nothing
registered does; HTML never runs such a worker
(`docs/tracking/deviations.md`). A runtime that never came up fails the worker
at its `Start`, and nothing is requested. A worker told to terminate before its
script arrives never runs it: the completion of the script is a job, and a job
of a worker that has ended does nothing. That is the ordering an import has,
and the script has no other: its completion job either ran before the worker's
message consumer read the `Terminate`, or does nothing. The end cancels the
worker's token, which every request the worker made carries, so the host reads
an outstanding request as cancelled. The consumer starts beside the worker's
first job, the one that opens its realm, rather than after it: that job can be
queued behind another realm's job parked on a synchronous wait, and a
`Terminate` read meanwhile ends the worker at once; the job then opens nothing
and requests nothing. So after `new Worker(url).terminate()` the host sees no
request for `url` or one, depending on which of the two messages the worker
thread reads first. A URL that is an engine name raises no request: the realm's
own loader loads a registered name such as `bobcat:bts` or `bobcat:timers`, or
refuses any other with a `ReferenceError`, which the worker reports as
`WorkerThrew` and keeps running. The worker's token is independent of the view,
so its cancellation cannot race ahead of JS disposal.

A worker script imports its global scope itself. `bobcat:bts` begins with
`import "bobcat:worker"; import "bobcat:timers";`, and a plain worker script
that wants `self`, `postMessage`, `onmessage`, `close`, `name` or `console`
writes `import "bobcat:worker";`, and one that wants `setTimeout` and its
companions `import "bobcat:timers";`. A script that uses them without the
import throws a `ReferenceError`, reported as `WorkerThrew` like any other
throw; nothing guards against that. The engine itself constructs only the
BTS; a plain `Worker` comes from MTS code that imports `bobcat-internal`, or
from tests. What is posted is delivered through `bobcat:worker`, so a realm
in which that module has not run has nothing that receives a message: the
post is dropped and nothing is reported. The test is the module having run,
which the host learns from its read of `workerName`, the module's last
statement, and not the realm having an instance of it: a graph that failed
to load, or is still loading, leaves its modules compiled but never linked,
and the namespace of such a module cannot be read.

Worker keys are allocated once per group on main and never reused. A worker's
whole state is its own task; `bobcat-main` keeps two things per worker. One is
the sending end of its message channel, and only while that worker runs — a
worker that closed itself or failed is forgotten where the realm learns of it,
when that event is dispatched. The other is its `ScriptSource`,
`Worker { id, url }` over the key and the worker's script URL, recorded when
the key is allocated, before the `Start` is sent, and removed
at `terminate()` or at that same dispatch; a worker that fails before it is
started, and so never had a channel here, has one too. The `Start` carries no
source: the worker thread writes the same value from the key and the URL the
`Start` carries, with no branch on the URL. A source prints as `main` or as
`worker <id> <url>`, so the BTS's is `worker <id> bobcat:bts`. MTS keeps
`WeakRef<Worker>` values for event routing; a JS `FinalizationRegistry`
releases an unreachable Worker's sending handle.
A reachable Worker survives collection. Explicit `terminate()` uses the same
release path and unregisters its finalizer. Both stop the context between tasks
and discard queued messages without interrupting synchronous JavaScript.
Releasing the MTS realm closes its remaining senders naturally. Host callbacks
reference their channel owner weakly, so finalizers queued during realm release
cannot retain it. Worker entry/import completions use the Worker's independent
token and become cancelled when that Worker ends.

Worker errors still produce a nonfatal host event, one of two. A worker's
`Errored` — something its realm ran threw, whichever entry it was, and the
worker still runs — is `EngineEvent::WorkerThrew`; its `Failed` — its realm
could not be built, or `bobcat-workers`
trapped, before or after it was started — is `EngineEvent::WorkerEnded`. A
failure of a worker's root module — its own source that could not be loaded
or was not a script, a throw at its top level, a dependency
that could not be loaded or that threw, a rejected top-level await — is one
`Errored`, reported by the entry it happened in (the boot job, the completion
of the script or of a module it imports, a timer); the worker's own read of
the root module's load only learns that the load has settled. The two events
both carry the `ScriptSource` recorded for the key, which `dispatch_worker_event`
reads before it forgets an ended worker, and both are reported before the
realm's JS dispatches the `Worker`'s `error` event, so `preventDefault()` there
does not suppress them. A key without a source reports neither: a worker the
script stopped with `terminate()`, or whose `Worker` object was collected, is
reported to no one, as the JS dispatch drops its events too, and a `close()`
is no event at all. Delivering a worker's own end removes its source too, so
a worker reports its end once: a trap that reaches a worker after its
`Failed` or `Closed` was delivered is reported to no one. The source table is
kept apart from `live`, so a worker created after the trap, which never
entered `live`, still reports its `WorkerEnded`. A private JS close notification lets MTS disposal finish when
BTS already closed or failed.
MTS keeps its Worker reference after that Worker ends; a post to an ended
Worker is dropped by the host, as a browser drops `postMessage` to a terminated
worker, and nothing accumulates in a queue for it.
An application listener that throws during a DOM event dispatched from Rust
reports `ListenerFailed`. A JS `EventTarget` listener — a Context event, a
`Worker` `message` or `error` event, an engine event — follows the DOM's
inner-invoke rule instead: the throw is reported and the walk continues with
the next listener, through `lynx.reportError` and the host's
`reportScriptError` (a nonfatal `ScriptReported` from `ScriptSource::Main`) in
the MTS realm, and through the worker global's `reportError`, hence the parent
`Worker`'s `error` event and a nonfatal `WorkerThrew`, in a worker realm. The
BTS treats an animation-frame, `queueMicrotask` or `lynx.fetchBundle`
callback that throws as the same uncaught exception; its `lynx.reportError`
is a diagnostic instead, a `ScriptReported` from the BTS's `ScriptSource`
sent to the host by the BTS realm itself.

Each MTS boot starts one BTS Worker named `lynx-bg` once its entry import has
settled, whether the entry succeeded or threw.
Boot constructs it through the same `bobcat-internal` class, using the engine
URL `bobcat:bts`, the only thing in which the BTS differs from another worker.
All workers use the same
protocol, and each one's root module is the module at its URL. BTS `lynx` is an ESM export from
`bobcat:bts-runtime`; neither MTS nor BTS sets `globalThis.lynx`. A BTS
application has the bindings it needs, `lynx` included, as imports of
`bobcat:bts-runtime`, without a dependency back to the bootstrap that starts
it. A card body — a compiled bundle's body, or an XML page's background-thread
script — has them from the `BTS_CHUNK_PREAMBLE` `bobcat-source` prefixed it
with, and runs in a function nested inside that module, so its own
declarations of those names shadow them, as in web-core's chunk wrapper, and
it holds no `import` declaration; a raw entry imports them explicitly.
`bobcat:bts` is a registered module (`packages/bobcat-element/src/bts.ts`)
that is the BTS realm's root module, as every worker's root module is the
module at its URL, so nothing is fetched to start the BTS, and its `Start`
is built like any other worker's. It imports `bobcat:worker` and
`bobcat:timers` first, which is where the BTS's global scope and timers come
from. The bootstrap passes a loader,
`async ({ entry }) => { if (entry !== undefined) await import(entry); }`, to
its JS initializer and returns, without a top-level `await`, so the root
module finishes and the first message is delivered. That message is the
`initialize` the MTS realm's `__BobcatConnectBackground` posts: the page's
data, the view's `background_entry` (which boot's source names as a JSON
literal, `undefined` when the view named none), the MTS realm's own
`SystemInfo`, and the view's native module table as the record the MTS
startup member `nativeModuleTable` answered. It initializes BTS inputs,
`SystemInfo` and `NativeModules` included; the loader runs at the `start`
message, which the MTS realm posts from a microtask after its render, so the
render's first-screen event arrives before it. Later messages are held and
delivered right after the entry has evaluated, before any job it queued
(`crates/bobcat-core/docs/workers.md`). XML takes exactly this path. Without an entry,
the same initialization message supplies the Context and app/native-app
environment, then BTS acknowledges it.

Workers use the same asynchronous ESM loader as main. Each discovered module
gets a source completion on the view's existing host channel; its final response
URL becomes the base for dependencies. A per-worker boot watch gates posted
messages until the worker's root module, the module at its URL, settles. The BTS runtime separately holds
its messages on the application import Promise; completions and timers continue.
Cancellation follows the worker's own token; source completions never travel
through the MTS realm. Handled import failures leave the worker usable; a BTS
startup failure reaches the MTS failure binding. ReactLynx compiled-module and
lazy-bundle execution remain a later layer over this resource transport; see
[Worker resource loading](worker-resources-runtime.md) for the actual caller
contract. There is no separate source-text request/callback protocol. The runtime
cost remains one worker realm per view, with no additional OS thread or runtime.

MTS `lynx.getJSContext()` and BTS `lynx.getCoreContext()` return stable
`CrossThreadContext extends EventTarget` instances. Their native Lynx contract
requires a string type and a data property, captures the public envelope, returns `0`
for accepted peer sends, and carries a fixed CoreContext/JSContext origin.
`postMessage` sends a `message` event; null and undefined data are retained.
Listeners require a string/function, ignore DOM options and receive undefined
as their receiver. Ordinary EventTarget behavior is unchanged. See
[events and diagnostics](events-diagnostics-runtime.md) for the contract,
BTS GlobalEventEmitter, ordered host global events and nonfatal reports.

The MTS Context exists during entry evaluation. Runtime JS projects the public
Context fields before queuing; payload objects remain references until Worker
connection posts the messages in FIFO order. Worker `postMessage` performs the
structured-clone copy, for early and connected sends alike — so what a Context
event carries is whatever that transport preserves, and a value it refuses
throws at the `dispatchEvent` call. That pre-connection queue is only for
messages the MTS entry itself produces, before boot constructs the Worker; it
is not a holding area for anything else. The worker's task queues what
is posted until its entry has evaluated. Worker release, source cancellation
and `WorkerThrew` / `WorkerEnded` reporting apply to BTS too, from the
`ScriptSource::Worker` whose URL is `bobcat:bts`. `ScriptFinished` means MTS
boot finished: the
entry module evaluated, its top-level await settled, and its first flush
committed — and a frame is published, once a painter has bound the view. The
BTS Worker's state — still importing its entry, its
entry threw, or it ended — is no part of that, so a BTS entry whose top-level
await never settles does not keep the view from becoming ready.
A BTS entry that throws is reported like any worker script: the worker
realm's `reportError` surfaces it at the `Worker`'s `error` event and as a
nonfatal `WorkerThrew`, and BTS stays up and still takes messages.
No BTS failure ends the view.
`LynxView::pump` records readiness before returning `ScriptFinished`, and
`is_ready()` exposes that state. Host global events require that observed MTS
boot and return
`EngineError::NotReady` otherwise, without buffering them.

The BTS runtime exposes stable `lynx.getApp()` and `lynx.getNativeApp()`
objects. MTS `__OnLifecycleEvent(data)` sends the existing Context event;
the BTS listener calls the current `app.OnLifecycleEvent(data)` with the app
as receiver. Separate runtime Worker messages carry `publishEvent`,
`publicComponentEvent`, `callDestroyLifetimeFun` and `callLepusMethod`, so
these calls do not become application Context events. Context and runtime
messages share the MTS queue before Worker connection.

String `__AddEvent` handlers, including an empty string, now publish an event
snapshot to BTS. The snapshot is the event's own fields with its two stop
methods destructured out and its element handles replaced by values; the copy
itself is the transport's, taken at send time. Target identities contain
`dataset`, `id` and `uid`; no
element handle or propagation method crosses the boundary. Catch forms still
stop the MTS walk before publishing. BTS reads the app hook at each delivery,
and each publish hook retains early calls until its first installation.
Handler names remain opaque. The component call preserves its explicit
component ID, but current Element PAPI creation has no `__CreateComponent`
or component metadata, so its string handlers use `publishEvent`. An owner
unique ID is not a framework component ID. Global handler fan-out remains
pending with the existing native event path.

`lynx.getNativeApp().callLepusMethod(name, data, callback?)` passes object
arguments directly to worker-global `postMessage`; primitive arguments are
ignored. MTS reads the current `globalThis[name]`, invokes it with that global
receiver and awaits the result before posting its reply through
`Worker.postMessage`. BTS removes the callback ID on receipt and invokes
the callback in a Promise job with one result argument. Missing methods yield
undefined; null remains null. Failed calls, rejected results and values the
transport refuses report through the existing Worker error path without
success callbacks,
including calls without a callback. An unresolved call does not block later
requests, and each reply selects its own callback.

This follows `web-worker-rpc/src/Rpc.ts`'s `await handler(...message.data)` and
callbackify's `.then(callback)`, with web-core's `Background.ts` named global
lookup. It deliberately omits native QuickContext's nested job drain: the await
continuation snapshots the result before any later nested jobs. The full upstream
RPC registry, synchronous SharedArrayBuffer path and transfer-list support are
unnecessary for this single asynchronous endpoint.

Rust never parses a runtime envelope, selects a named method or flushes a reply
queue. The realm checkpoint and the QuickJS bridge's call path are unchanged;
the Worker transport is the structured clone described above, so undefined
members, nonfinite numbers, negative zero, BigInts and cyclic objects all
survive a call and its reply. No custom value codec or extra deep clone sits on
top of it: a value the serializer refuses throws at the call, and transfer
lists remain outside this endpoint's scope.

An explicit JS `lynx.getEngine().dispatchEvent({type: "__DestroyLifetime"})`
starts MTS's disposal Promise: post `dispose`, await the BTS `disposed` reply,
then terminate the Worker. BTS calls its current `app.callDestroyLifetimeFun`,
reports a throw and replies after the ordinary Promise boundary. MTS teardown
uses this same Promise, so repeated notifications do not repeat app cleanup.
The page owner evaluates the ordinary `bobcat:dispose` ESM and continues routing
Worker events until its TLA completes before releasing MTS. See
`destruction-runtime.md` for the Worker and object finalization boundaries.

Its script surface covers:

- register a Rust-backed named function export in a native ESM module;
- register a module under an exact preloaded module specifier, as UTF-8
  source or as the bytecode the bridge compiled it to
  (`Context::compile_module_bytecode`), which a realm reads back instead of
  compiling — how every built-in arrives, compiled by `bobcat-core`'s
  `build.rs`;
- start an ESM entry and retain its evaluation promise until it settles;
- take module source requests, complete them, and resume suspended imports;
- call a named export of an already-loaded source module;
- run a collection.

The callback boundary carries only `quickjs-rust-bridge`'s primitive
`HostValue`/`HostArgument`. Objects, symbols,
functions, raw VM values, and DOM handles cannot cross it. Bobcat registers its
private callbacks as named exports of the native `bobcat-internal:host` ESM —
the document member `createDocument`, the tree and attribute
members, the two listener members (`listenerOpened`, `listenerClosed`, which
file per-element registrations in the document's listener table), the
synthetic dispatch pair (`dispatchEvent`, which runs the routed dispatch's
own body for an event `__CreateEvent` made — the components' walk, and every
realm the listener table invites, the calling one included, called
re-entrantly with no checkpoint — and answers nothing, and
`timelineMilliseconds`, which that event is stamped with), the
exposure switch (`switchExposure`, over the comma-joined ids of the elements
the calling realm registered, answering the records it queued), the two
timer members, and the three worker
members — then preloads three kinds of ESM source: the core-owned
`bobcat:runtime` named compatibility exports, the embedded `bobcat:element`
named Element-PAPI exports, and the fetched entry under the URL boot imports
it by, answered from its resolved URL.
`bobcat:element`
imports its native operations directly; nothing is installed as
`globalThis.bobcat`. The entry is completed as the fetcher answered it: a
card's entry carries its runtime and Element-PAPI import declarations because
`bobcat-source` wrote them in front of its body. Event delivery travels back
through the loaded `bobcat:element` namespace's `__BobcatDispatchEvent` export,
once per listening realm per dispatch — the host's one walk over the path
calls each realm the listener table says listens, at the path's top step
(`MainThreadRuntime::dispatch`) — carrying the whole event path, which each
realm walks over the steps it holds handles for,
as its step count and two node ids per step, and everything else as primitives: whether the event bubbles — which decides how
much of that path the bind pass runs on, and whether the `global-bindEvent`
pass runs at all — the event's `timestamp`, and a numeric detail kind followed
by the numbers that kind spends (a position and an optional wheel delta plus
four numbers per touch point for a routed input event; an intrinsic size for an
`<image>`'s `load`; none at all for its `error`, and none for an element's
`uiappear`/`uidisappear`, whose detail the realm reads from the target's own
attributes).

Because `bobcat-internal:host` resolves from any module in the realm, a card
can reach `createDocument` too. Constructing a second `Document` is refused,
which fails that card's boot, and that refusal is the only one in this area:
every tree and attribute member takes the realm's document unconditionally,
because no JavaScript runs in the realm before the boot module's first
statement creates it and nothing releases it while the realm lives.

Ordinary ECMAScript `import(specifier)` loads JavaScript ESM asynchronously,
including computed specifiers, static dependencies, re-exports, cycles and
nested dynamic imports. Core normalizes absolute and relative URLs against the
importing module's response URL; bare specifiers are limited to the built-ins.
Import attributes, JSON modules, import maps and Lynx component-bundle imports
are outside this JavaScript-module path.

`bobcat:module` is the synchronous one. Both realm kinds can
`import { createRequire } from "bobcat:module"` and call
`createRequire(import.meta.url)` for Node's `require`. It is a source module in
`packages/bobcat-element`, and the algorithm — cache, `module` object, cycles,
eviction, `require.resolve` — is JavaScript in it. Two host members on
`bobcat-internal:host` carry what is not: `resolveModuleUrl(base, specifier)`,
the same normalizer an `import` resolves through, and
`loadModuleSync(url, parameters)`, which resolves `url` against the view's
`ViewSources::base_url` by URL rules — in every realm of the view, a worker's
included, and an absolute URL resolves to itself — requests the result as the
same `SourceRequest::Module` and answers the source compiled — the wrapper function
of a CommonJS file, or the parsed value of a JSON one — so source text never
becomes a value in the realm. That load parks the job it runs in on the answer
the way stylesheet adoption does: the engine thread's tasks keep running, no
other job does, and no promise job runs. The wait's other arm is the requesting
realm's cancellation token: a view's is written by the embedder's release from
the embedder's own thread, a worker's by the in-band `Terminate` its message
consumer reads while the job is parked. A response URL whose path ends in
`.json` is parsed as JSON; everything else is compiled as CommonJS in Node's
wrapper, named by the response URL. The compile happens before the compiled
script is evaluated, which is what keeps the borrowed source buffers safe from
a file whose text closes the wrapper early and loads again from there. The
CommonJS cache is per realm and is not the ESM module map. Every source module
also carries `import.meta.url`: the response URL where the realm fetched one,
the registered name for a built-in, and the source name for a module evaluated
directly.

`bobcat:future` is one host-backed operation a realm can read either way. A
`Future` is a number — the id the host's per-realm table registered a Rust
future under — because only primitives and structured clones cross the
boundary. `wait(timeout?)` is the one synchronous park beside stylesheet
adoption: it parks the job it runs in, so the engine thread's tasks keep
running, no other job does, and no promise job runs. The wait's first and
biased arm is the requesting realm's cancellation token — a view's written by
the embedder's release from the embedder's own thread, a worker's by the
in-band `Terminate` its message consumer reads while the job is parked — and
the optional deadline is behind it. A deadline that passes throws a
`TimeoutError` and cancels nothing: the operation goes on, and the same Future
still answers a later read. `then` is the asynchronous way: it converts the
Future into one Promise, the owner's epilogue spawns a task that awaits the
operation, and that task enters the realm to deliver what it settled to,
rejecting with an `Error` carrying the host's reason. A `wait` after that
conversion is a `TypeError`, because the delivery is a job and a job cannot run
inside another job's wait. The class is the `packages/bobcat-element` source
module `future.ts`, over three host members — `waitFuture(id, timeoutMs)`,
`takeFuture(id)` and `settleFuture(id)`. Both realm kinds have all three. Two
production operations are registered in it. One is `fetchResource(url)`'s plain
host fetch — the member `lynx.fetchBundle`'s `{wait, then}` handle is written
over, one Future per fetch, except for a URL the fetcher's `fetch_probe` says
this view already fetched, which answers `true` and registers nothing. The
other is `requestModule(url)`'s source, which `lynx.requireModuleAsync` asks
for: it never becomes a value, and while its settle is delivered a
`loadModuleSync` of that URL takes it instead of requesting it
(`crates/bobcat-core/docs/resource-protocol.md`). A test-only `testFuture`
producer exercises the table itself.

The bridge keeps built-in sources on the shared runtime and entry/imported
sources on each realm. A missing module creates one `SourceRequest::Module` per
normalized URL in that realm. The boundary's epilogue spawns one task per
queued request, and `LynxView::pump` forwards each through
`ResourceFetcher::request_source`. An import's IO never blocks a job. The
answer resolves that task, whose completion registers the source or the cached
load error, resumes import continuations, and drains promise jobs. Repeated
imports share the same module namespace and evaluation within a realm; sibling
views can load the same URL independently, and a sibling's checkpoint is what
tells a view its own import may have finished inside it.

The QuickJS fork adds unlinked compilation and a module-load deferrer. Before
linking or evaluating an import, it walks the static graph with an attempt-local
visited set, so missing sources can suspend without partially linking a cycle.
The bridge retains the original promise continuation on its owning context and
releases it when the context is destroyed. Loaded module code is not replayed
when another dependency arrives. Fetch/encoding errors reject with `TypeError`;
parse and evaluation failures preserve their JavaScript exception. A handled
rejection leaves the realm usable. A link failure (an import of a name a module
does not export, a host-module member a realm lacks) is not remembered: as
ECMA-262 `Link()` does, the modules left on the linking stack go back to
unlinked and the next import links them again, and the fork releases the
bindings the failed attempt took before it fills them again, so a graph that
fails to link any number of times is still freed whole with its realm.

Boot stays pending while top-level await needs resources or timers. A host
`LynxView::pump` keeps the resources moving; the timers need nothing from a
host, because the view's task waits its own realm's deadlines out.
The boot promise tracks only MTS evaluation, and only the engine's own code
rejects it: the entry's import is caught inside boot. Its rejection sends
`StartupFailed`; `ScriptFinished` is published after it fulfills, boot's
first flush commits and a frame is published, which waits for a painter's
binding.
Imports started after boot use the same loading path. Dropping a view cancels
its completion handles and releases its suspended continuations.

The final `bobcat:boot` module imports the lifecycle helpers from
`bobcat:runtime`, `Document` and `__FlushElementTree` from `bobcat:element`,
and `bobcat:timers` for its effect. The runtime parses the initial JSON before entry execution. The
generated boot body has this order:

```js
const config = {
  defaultDisplayLinear: true,
  defaultOverflowVisible: true,
  enableCssSelector: true,
  enableJSDataProcessor: false,
  enableCssInheritance: false,
};
export const document = new Document(config);
__BobcatInitializeMTS({
  enableJSDataProcessor: config.enableJSDataProcessor,
  systemInfo: screenMetrics,
});
let data = lynx.__initData;
// the entry's URL, as the view named it; what the entry throws is raised
// again as a rejection nothing handles, and boot goes on
try { await import("app:///main.js"); } catch (error) { void Promise.reject(error); }
const { Worker } = await import("bobcat-internal");
data = __BobcatProcessInitData(data);
__BobcatConnectBackground(new Worker("bobcat:bts", { name: "lynx-bg" }), data);
__BobcatRenderPage(data);
await Promise.resolve().then(() => __FlushElementTree());
```

The screen's three numbers, the page configuration's five switches and the
entry's URL are written into it as literals — facts Rust owns, passed as
primitives, with no JSON the realm parses and hands back. `new Document(config)` builds the
document and mounts nothing: the first `__FlushElementTree` mounts the author
stylesheets, in listed order, before it styles the document. The entry's `import` asks the fetcher for
nothing: a task of the view completes that name from the answer
`create_lynx_view` already asked for, answered from its response URL. That
task calls `__BobcatInitEntry` with the response URL before it completes the
module, so `__Card__` is that URL before the entry's body runs, and a `new Worker` URL
resolves against it — the realm passes it to `createWorker`, and Rust joins
the two by URL rules. An
entry that could not be loaded is never completed: `load_entry` fails the
boot with `StartupFailed` before any of it runs, and the import is released
with the realm.

The retained argument survives entry initialization replacing `lynx.__initData`.
Processing, the BTS snapshot and MTS render run synchronously. Boot then awaits
a flush queued with `Promise.resolve().then`, preserving the ordinary microtask
boundary; it does not drain Promise jobs between lifecycle hooks.
The first Worker message, `initialize`, initializes BTS data; the second,
`start`, posted from a microtask after the render, loads the entry. JS holds
the messages after `initialize` and delivers them in order right after the
entry has evaluated, before any job it queued, success or failure; import
failure reports through the same Worker channel. Host updates require observed
MTS boot, with no caching or replay before it, and are accepted while the BTS
entry still loads. See
[data lifecycle](data-lifecycle-runtime.md) for the inputs and readiness contract.

The global `renderPage` function remains a compatibility path, not a boot
requirement. An entry may instead register its renderer on the stable,
realm-local EventTarget returned by `lynx.getEngine()`. Rust evaluates one boot
module; it does not issue a second native lifecycle call after evaluating the
entry.

The engine EventTarget retains JavaScript listeners and receives render, update,
component-removal and global-props lifecycle events. The remaining MTS `getCoreContext`
and `getNative` sinks retain and deliver nothing. They make chunks installable before
Bobcat has the corresponding runtime subsystems; they do not install runtime
bindings on `globalThis`, create a background `lynxCoreInject` realm, or hide
missing Element PAPI members such as `__AddClass`.

The host-facing boot boundary is synchronous, but the graph is fully ESM and
supports top-level await. QuickJS drains its owned pending-job queue until the
boot module's evaluation promise settles before returning. An entry whose TLA
remains pending without another queued job is rejected rather than reported as
finished; a persistent JavaScript event loop remains a later runtime feature.

The realm, its configuration, its values, and its entry points are all
private; the only script surface an embedder sees is the sanitized
`script::ScriptError` a failure is reported with. The engine sets no execution
deadline; the underlying bridge retains an opt-in timeout for its direct users
and tests.

## Document and rendering ownership

The document belongs to a *realm*, and the realm creates it, out of a
configuration it holds. `bobcat:element` exports `class Document`; the boot
module is written with the view's five page switches as boolean literals and
constructs one over that record; and that constructor calls
`createDocument(defaultDisplayLinear, defaultOverflowVisible,
enableCssSelector, enableJSDataProcessor, enableCssInheritance)`, which reads
the five `HostValue::Boolean` arguments — Rust genuinely needs these fields — and builds
a `LynxDocument` out of them plus the `DocumentIngredients` that never reached
the realm: the create-time viewport, the validated `terminus::link::TextContext` and the
group's `StylePool`. It never waits and mounts no author stylesheet; the first
`__FlushElementTree` mounts those, in listed order. The construction runs
under a catch, because this member runs the UA cascade behind one call: a
panic in it fails the boot naming the phase that panicked, where any other
host member's panic ends the view as `Panicked`. A missing or
non-boolean switch and a realm that already has a document both throw, and the
throw rejects the boot module's own `new Document(config)`, which fails the
boot and ends the view — so nothing asks again, and the embedder is told
`StartupFailed(LynxViewError::Script(..))` naming the reason.

The document then lives exactly as long as the realm. The boot module's
exported binding holds the object, nothing in the realm releases it, and there
is no release member, no registry over the `Document`, and no answer a host
member gives without a document. That is deliberately not the path elements
take: cards genuinely unroot handles, and deferred idle / high-watermark
collection frees what they named.

Release is the view's task ending. Dropping the `LynxView` closes its command
channel; the task reaps ordinary view work, awaits MTS JS disposal, then drops
the `MainThreadRuntime`, whose fields drop
in declaration order — the `engine` field first, which holds the context's
`Rc`, so the realm is freed with it; freeing it takes the host functions the
realm held and their clones of the
`Rc<RefCell<DocumentSlot>>` with it, and the runtime's own `slot` handle drops
after that, which is when the `LynxDocument` drops. JavaScript goes first, then the Rust
object it named; the field order and its comment are the whole mechanism, and
no `Drop` impl stands behind them. Remaining Worker channels close with MTS,
and the frames watch closes with the same return; an attached painter keeps
showing the last frame it drew.

**There is no window in which a view has a task but no document.** Opening the
realm is the first job of the view, queued before any of its tasks is spawned
and before anything has been fetched, and the boot module's first statement is
what creates the document — so a command that arrived earlier is a job queued
behind that one and finds a document when it runs. Nothing is buffered, replayed
or dropped for want of one. The painter's metrics are not a command at all:
they are observed state on a watch the document reads for itself, so a
`Document` is already at the painter's size if one has attached.

**A flush waits for the listed sheets, and for nothing else.** Before
anything is styled, the first `__FlushElementTree` settles the view's listed
author sheets, as [Startup boundary](#startup-boundary) describes: one park per
sheet whose answer has not arrived, in listed order, and a throw naming the
sheet if one failed. Until then `commit_if_dirty` skips, so no frame is
committed without them. Their IO overlaps the painter's construction, and
every frame held for the binding below carries them.

**The painter's metrics bind the view.** `ViewSeat` carries a
`watch<Option<Viewport>>`, `None` until a painter writes it; `Painter::attach`
writes it, an attached `Painter::resize` writes it again, and
`Painter::detach` leaves it alone. It is a watch rather than a command because
only the newest metrics mean anything and the realm reads them where no
command is applied: `createDocument` builds at them when a painter attached
before the realm opened, and every entry's commit adopts them, so the first
entry after the binding, whatever it is, publishes.

Until the first write the document works at the create-time viewport:
`createDocument` reads the watch and builds at whichever of the two it finds,
every epilogue's `commit_if_dirty` reads it again and adopts it, and readbacks
before the binding answer at the create-time size. What a commit made before
the binding does **not** do is publish: the frame is held in the realm's
`DocumentSlot`, newest only, because a painter composes at its own size and has
no way to tell that the frame it adopted predates the metrics it just named.

`__FlushElementTree` therefore commits, and then either publishes — if a
painter has bound — or holds that frame and returns, as the epilogue's commit
does. Boot's first flush is no exception, so the realm goes on while the
embedder builds its painter: the deliveries boot's epilogue posted after that
commit (a content-visibility delivery builds list cells), timers, image
events, worker messages and commands all run, and each entry's commit
replaces the held frame. A painter's write wakes `consume_metrics`, which settles the page, and
the first epilogue after the write — that settle's, or that of an entry
queued ahead of it — adopts the painter's metrics in `commit_if_dirty`: if they
moved the viewport the held frame is discarded and the document is committed
again, which is the resize path, and otherwise the held frame goes out, so
what is published is at the painter's size either way. A painter that detaches
leaves the last metrics behind, so a view moved to the background goes on
publishing.

`ScriptFinished` keeps its meaning: it is reported once boot has finished
**and** a frame is published, after that frame. A boot that finishes while the
view is unbound leaves the report owed (`Page::mark_booted(true)`,
`BootReport` in `main/boot_report.rs`), and
`Page::after_boot` makes it in the first epilogue that finds a frame in the
watch. So **a view no painter ever binds publishes no frame and reports no
`ScriptFinished`**, and never becomes ready; its realm still runs — its timers
fire and its posted jobs run, as a page nobody paints still runs in a browser
— and no other view of its group waits behind it. One more task of the view
consumes the watch, `consume_metrics`, and settles the page once per change:
that is what commits a resize with no JavaScript behind it.

`terminus::link::Document<T>` privately owns its style/layout state, retained commit
builder and display list; that DOM-side painter is distinct from the
embedder-thread `bobcat_core::Painter` that composes a published frame.
In Bobcat the payload is `()` and the core adds
the permanent `page` root plus Lynx UA defaults from `PageConfig`.

It also defines the three components the engine owns — `raw-text`, `image` and
the blur view — each in its own module (`tree::raw_text`, `tree::image` and
`tree::blur_view`, which own the component, its UA rules, and its tests
together). Lynx writes a
text run as an attribute (`__CreateRawText(value)` sets `text` on a `raw-text`
element) while everything downstream — Parley shaping, line breaking, the
glyph painter — speaks the W3C text node, so the component observes `text` and
reflects its value into one text node, updating that node in place and
carrying none at all for an empty value. The UA sheet supplies the display
policy the reflection needs: `text` is a flex container, `wrapper` is
`display: contents`, and a `raw-text` dissolves into the `text` it is written
inside, into a tag that is not a Lynx tag as loose text (boxed into anonymous
items, a ruled deviation from web-core), and generates no box under any other
Lynx tag.

`image` is the same shape of join for pictures: Lynx names one as an attribute
(`__CreateImage` then `src`), while everything downstream speaks replaced
content, so the component reflects `src` and `placeholder` into the
element's sources (`tree::image_sources`), which present the picture the
element shows on its replaced box (`Document::set_picture`), and an empty or
removed value into no source at all. Its UA rules give the tag a
border box, suppress every child, and — the one load-bearing declaration —
`contain: size`, which is the CSS spelling of Lynx's rule that an `<image>`
box is sized by its style and never by its bitmap. Native gives the tag no
platform layout node unless it carries `auto-size`, leaving starlight to
measure it as a childless leaf that is zero on every non-definite axis, and
web-core buys the same from the browser with `contain: strict` on `x-image`;
the replaced-content path would otherwise size it like an `<img>`.

The blur view is the third join, and the shallowest: `blur-radius` becomes a
`backdrop-filter: blur(…)` presentational hint, so a property the cascade, the
stacking pass and the painter's backdrop bake already implement does all the
work. One component is installed under both tag names — native registers
`blur-view`, web-core registers `x-blur-view` and a compiled `.web.bundle`
writes that one verbatim — and the radius enters the cascade as a CSS length
rather than through web-core's `parseFloat`, so `rpx`, `em` and `vw` resolve
where web-core would have dropped them (a user ruling, recorded in
`docs/tracking/deviations.md`). The tag has no UA rules of its own: both names
are in the shared container list and in the `defaultOverflowVisible` rule,
because native's `LynxUIBlurView` extends `LynxUIView`.

```text
private Document<()>
  ├── DOM + Stylo arenas
  ├── layout/text state
  ├── ImageRegistry          (source names and load states; no pixels)
  └── private terminus paint::Painter (main-thread commit builder)
        ├── retained Arc<CommittedFrame>   (paint tables + scroll-slot table +
        │                                   the split scene: per-space fragments
        │                                   and the compose program over them;
        │                                   the publish unit)
        └── reusable walk/build scratch
```

A commit — style flush, layout, paint-order build, scene encode — runs where
the document is and ends by publishing one immutable `Arc<CommittedFrame>` on
the view's `watch<Published>`.
The painter is a compositor over the published frame: it routes input and
recognizes gestures against the frame's tables, uploads the scene, submits,
presents, and captures. The public `EventRequester` trait describes the host
wakeup — implemented by the platform and named at `LynxGroup::new`, one per
group — and it
does not expose the engine that consumes it. There is no frame-scheduling
capability: a commit records that it wants a frame and wakes the embedder,
whose next `Painter::pump` draws it — no OS frame callback is asked for or
waited on.

Images are the host's `ResourceFetcher` and nothing else; no container
sniffing, codec, cache, byte budget or eviction policy exists in `bobcat-core`
or `terminus`. The paint walk names each source it meets; the view reports those
names to the host on its own turn and asks for each
(`request_image`), the fetcher answers through the view's
`ImageReports` with the intrinsic size, and the document records the load and
recommits. An SVG document is not decoded but parsed by the fetcher, with the
engine's own parser, and reported as the parsed document
(`ImageReports::parsed_document`); the markup of an `<svg content>` reaches
the fetcher the same turn as a document request (`request_document`), under
the synthetic source the document filed it as. A frame that names a source not yet loaded paints nothing for it,
the same not-yet-loaded state a browser shows. Each `LynxView::pump` gives the
fetcher a moment of its own (`service_images`) to forward loads that completed
elsewhere, before the sources that turn discovered are named. A painter asks
the host for no load; it only *asks the store*, through the seat it holds a
`Weak` of, which carries the view's handle on the store the view owns.
Adopting a commit is that question: the painter resolves the frame's images
once per commit, off the swap-chain window, each with the `ImageSizeHint` of
its largest draw in the frame — the size a host decodes to. **Nothing it asks
blocks**: the painter never decodes and never waits for a decode or for I/O.
It asks `FrameImages::describe` what each source draws as — the bitmap's
descriptor, with its pixels when the store holds them — and holds those pixels
only until the rasterizer has its upload, one for every draw of the source
whatever the sampler. Then it leases the upload, drops the pixels and tells
the store it may drop its own (`FrameImages::release`); the composed list and
the filter bakes are only ever lent the pixels. A source whose pixels the store
dropped draws from its leased upload. When that is not there either, the
frame draws nothing for the source and the painter tells the store it is
wanted (`FrameImages::want`), once; the store restores it on its own executor
and wakes the host as a finished load does. Every adoption — every
`poll_link`, which every painter entry point runs first — describes the wanted
sources again, and one whose pixels have arrived recomposes the frame and
re-bakes the `filter`s that draw it; no commit is involved, and the document
never learns of the eviction or the restore. The same adoption serves a
picture an element owns (`PictureKey::Id`, put on the element with
`Document::set_picture`): a producer on any thread publishes its frames into a
`PictureSlot` and wakes the host, and the painter, which describes such a
picture at every adoption, takes the newest frame when its generation moved,
writes it into the picture's one texture in place and owes one frame. A
picture that names the instant it next changes
(`FrameImage::next_change`) is described again at every adoption and does not
keep the display link running; the painter arms no timer, and the store that
named the instant wakes its host at it. The drawn set the store is told
(`FrameImages::retain`) is the adopted commit's pictures, which the walk
culled to the encode window, so a producer whose picture is not in it may
stop. A capture is refused while a drawn picture is
wanted and unanswered (`Painter::awaits_pictures`); the hosts that capture
take their turns until it is not, under a deadline of their own.
`awaits_pictures` is also true while main holds a commit for the next frame
post, and posts that frame itself once the last post to the attached view was
serviced, so a host's capture does not read a frame older than the image
reports main has applied. `capture` itself does not wait for a held commit: a
caller that captures between frame posts of its own without asking, as the
test harnesses do, reads the frame the painter adopted.
A commit whose bitmaps cannot be described in the same step is not adopted,
because a frame indexes its store's bitmaps by draw order and a frame over
another commit's table would draw the wrong images; that is also why a released
view's last frame stays drawable only if the painter adopted it while the view
was still there — from then on its leases keep the uploads. `crates/bobcat-resources`
is the reference implementation of all of this, and `LynxView::prefetch_images`
warms sources ahead of the walk that would discover them. A Lynx `<image>`
rides the same rails: its `src` binds a source, which is what asks the host
for it.

## Commit, publish, and visibility

The document has one owner for its whole life: the realm on the engine-owned
Lynx main thread, whose boot module created it out of the configuration it read
and the inputs that thread kept. That thread is the only committer.

A view spans two threads and one link. The embedder's own thread — whichever
one created the view's `LynxGroup` — owns the window, captures input, creates
the surface (the one call macOS allows nowhere else), owns the host's whole
resource system, and owns everything that
draws. The Lynx main thread owns the realm, and through the realm the document.

The link is three `tokio::sync` channels, none of them addressed, because
there is nobody else on the wire: the embedder's thread holds one sending end
and two receiving ends, and the task serving that view holds the others. A
sibling's traffic is not on this path at all, so no message names its view and
no receiver has to defer one.

- `ToMain`, an mpsc FIFO in: `PageUpdate`, `DispatchEvent`, `Edit`, `Vsync`,
  `Posted`, `ImageEvents`, `ModuleCallback`. `Edit` is one editing command
  for the focused editing host (`LynxView::edit`: an input method's
  composition or commit, a selection), counted and ordered with the painter's
  routed input. A FIFO because the order two commands
  arrive in is what they mean. `LynxView` holds the one strong sender, inside
  the seat an attached `Painter` holds only a `Weak` of, so a painter can never
  keep a released view's task alive. That sender is a `CommandSender`, which
  counts what it sends on the embedder's thread; the count at a frame post is
  the post's fence. `ModuleCallback` alone is sent outside it — by a native
  module's callback as it drops, on whichever thread that is, through a weak
  handle on the same channel (`CommandSender::uncounted`) — and is in no
  count.
- `ScrollMailbox` on the same seat, main holding an `Arc` of its own: what the
  painter *posts* rather than sends — the latest offset per scroll container
  (with where it came to rest, if it did), one coalesced frame post
  (`FramePost { now, seq }`: the latest `now`, the greatest `seq`), and the
  painter's clock. The first post since main's last take sends the one
  payload-free `ToMain::Posted` marker; later ones ride it. So the painter never
  waits for main and a busy main accumulates one entry per container, not one
  message per frame. A `std::sync::Mutex` guards the posts (never held across
  a wait or a send, and main's side is one swap), and the clock is an
  `AtomicU64` read lock-free at the start of every job.
- `watch<Option<Viewport>>` on the same seat, written by the attached painter:
  the device metrics, which are observed state rather than history and are
  deliberately not a command — the realm reads them where no command is
  applied, as it builds the document and at every entry's commit.
- `ViewNotice`, an mpsc FIFO back, drained by `LynxView::pump`: `Engine(event)`,
  `RequestImages(sources)`, `RequestSource { request, completion }`, and
  `TextInputState(state)` — the focused editing host's value, selection,
  composition and geometry, sent from a page's epilogue after its commit when
  it differs from the last one sent, which `pump` hands the host as
  `EngineEvent::TextInputStateChanged` (not once the view has failed), and
  `AccessibilityUpdate(update)` — the accessibility tree's changed nodes,
  sent by `bobcat-observer` from what that epilogue sent it while the view's
  accessibility is active, which `pump` hands on as
  `EngineEvent::AccessibilityUpdate`
  (`crates/bobcat-core/docs/accessibility.md`). Only
  what a host must *act* on rides here.
- `watch<Published>`, read by any observer and by the painter in particular:
  the newest committed frame, the listener-name set, the newest serviced
  frame post, and whether main holds a commit for the next frame post
  (`commit_held`, written by the page's `CommitPolicy` and cleared at the
  page's end, and read by the painter's `FramePosts`). Observed state rather
  than history — a painter wants the latest and never the ones it slept
  through.

One typed wakeup goes back to the embedder alongside them, and a view's worker
realms report on a fourth channel that belongs to the view rather than to the
link.

That main thread belongs to the `LynxGroup`, not to any one view. A group owns
it along with the one QuickJS runtime every view's realm is opened on and the
one Stylo pool every view's document restyles with; `create_lynx_view` is the
only way to build a view, because naming the group is the only way to say
which thread it runs on. One group per thread and one thread per group: the
handle is `!Send` and `!Sync`, so the thread that creates a group is the
thread every view in it paints on.

Views in a group take turns rather than run at once. Each has a set of tasks
of its own on that thread's `LocalSet`, one per thing it can wait for, so a
view waiting for its entry parks on its own channels and nothing it waits for
holds up a sibling — but every entry into a realm is one job on that thread's
one queue, and the jobs run one at a time. A view parked on a synchronous
stylesheet therefore holds up every *realm* on the thread while holding up no
task of any of them. A second view costs no second heap,
no second module graph and no second set of Stylo workers, at the price of
the two never restyling in parallel. The assumption that buys is that a
person drives one view at a time. A host that needs two pages genuinely
parallel gives them a group each, on a thread each. The pool in particular
*must* be the group's rather than any view's: rayon takes the calling thread
over as index zero of the first pool built on it and refuses a second one
there forever, so one thread can only ever build one pool.

Dropping a view cancels its source work, detaches its image inbox, and closes
its command channel, which ends ordinary view tasks. The owner awaits MTS JS
disposal over the existing Worker inbox, then releases the realm and document;
remaining Worker senders close with it. The thread keeps serving its siblings. The group's two threads
are joined when the group handle and the last view built from it are both
gone — a view holds its group alive as its last field, so the embedder may
drop them in either order.

```text
the thread that created the LynxGroup (AppKit main, or a Render Worker)
  window lifecycle, input capture, surface creation
  LynxView — the host's resource system, and the only turn that services it
  Painter — attached to that view; everything below runs inside the
  embedder's own calls:
    input routing + gesture recognition (against the adopted frame)
    scroll intents, dispatch, frame posts
    compose: upload scene, acquire, present
    capture, offscreen ticks
  ── ToMain mpsc ──▶                  ◀── ViewNotice mpsc ──
  ── ScrollMailbox ──▶
      (offsets per container, one frame post, the clock;
       the first post since a take queues the Posted marker)
  ── watch<Option<Viewport>> ──▶      ◀── watch<Published> ──
      (the painter's metrics;               (frame, listener names,
       the first write binds)                newest serviced frame post)
                                      ◀── EventRequester wakeup ──
      Lynx main thread — the group's, shared by every view in it
                    (one task per wait; one runtime, one style pool)
                    the realm owns its document
                    PAPI mutations: plain &mut
                    __FlushElementTree: commit, then publish — or, before
                      the first binding, hold the frame and return
                      style → layout → build → encode
```

The surface is built on that thread and stays there:
`create_surface` from a window handle panics off the macOS main thread, and
the same thread is the one that will acquire, render and present into it. That
is why the target is an argument to `Painter::new` rather than something
attached later, and why a `Painter` is `!Send`. A view whose painter has
*detached* goes on running — it commits and publishes, and nothing draws — and
a painter may outlive the view it was watching, going on showing and capturing
the last frame it drew. A view no painter has bound **yet** is the other case:
it runs and commits, holds its newest frame, and publishes it in the first
entry after one binds, followed by the `ScriptFinished` of a boot that has
finished. A frame's
vsync wait lands inside the embedder's own turn, which is why the
embedder draws where a wait for the display is acceptable rather than inside
every input relay. Nothing about this differs by platform any more: the
browser, where `wgpu`'s handles are not `Send` under shared memory and an
`OffscreenCanvas` cannot be transferred on again, always had exactly this
shape, and the Render Worker is simply the thread that constructs both.

A commit writes its frame into the watch, over whatever the painting side has
not read; the listener-name set and the newest serviced frame post sit in
the same `Published` value, while lifecycle events and resource asks ride the
`ViewNotice` FIFO in order. Frames stay off that FIFO deliberately: a queue of
them would retain every intermediate scene, while a watch bounds the frames in
flight at one however far the main thread runs ahead. The painter adopts one
snapshot per pass — `poll_link`, run first by every entry point — and reads the
name replica, the pending-redraw bit, and the frame out of it for the rest of
that pass, so composing and hit-testing take no lock at all; the only lock a
pass takes is the mailbox's, to post, and only when it has something to post. The
snapshot is *taken* rather than only read when the watch reports a change: a
completed `changed()` has already marked the value seen, so a flag alone would
skip exactly the state an offscreen wait was woken for. `Receiver::has_changed`
is never used either — it errors once the sender is gone, and the last frame a
view published before its task ended is still the frame the painter must draw.
Every publication from the
main thread wakes the embedder through its `EventRequester`, always after the
state it announces is in place, and the `Painter::pump` that answers is the
turn that draws it. Telling the painter whether a name is routed
(`ViewOutbox::set_name_routed`) is the one exception that wakes nobody: the
painter reads the set at the start of its next routing pass, which is a turn
the host was taking anyway.
A frame the painter asks of *itself* wakes nothing either — it is asked
inside one of the embedder's own calls, and the turn that embedder is already
in is the turn that answers it. Nothing announces the main thread's exit:
dropping its end of the link closes the channels, which is the same fact, and
the painter notices a view that has gone on its next poll and detaches itself.
The view's own goodbye is its command channel closing, which is what its
command consumer ends the view on.

Every entry into a realm — input dispatches, scrolls, resource updates,
frame posts, a module completion, a timer coming due, a metrics change,
a sibling's checkpoint — ends with a commit when anything went stale, which is
what makes the recorded contract true: script must flush after mutating, and
nothing guarantees the tree is *not* flushed at other times. A half-applied
JavaScript turn is still unobservable, because the epilogue runs after the
operation rather than inside it. A windowed painter
never waits on the main thread and never skips a frame: it always has the
latest adopted frame to compose and hit-test, however busy that thread is.
No call a host can make on a painter waits on it either. An offscreen host,
with no display to pace against, still wants a frame that carries everything
it sent before, and gets one in three calls that each return at once:
`Painter::post_frame` delivers a synthetic vsync and posts a frame,
`Painter::frame_serviced` reads whether the view has acknowledged that post
(or never will: the view's task has gone), and `Painter::draw_posted` draws.
The wait between the post and the draw is the host's own, in its own loop,
and that loop also calls `LynxView::pump`. That is the reason the wait is not
inside the painter: a main-thread job that adopts a stylesheet, requires a
module or waits a `Future` is parked on an answer `pump` gives, the frame post
is queued behind that job, and `pump` runs on the thread a blocking wait
would hold — each side would wait for the other. The view wakes the host
through its `EventRequester` both when it asks for something and when it
services a post, so that wakeup is what the loop sleeps on, and the host
chooses its own deadline. A post that sends no marker, because one is already
queued, still answers its own sequence number, and its fence holds it back
until main has applied every command the seat's `CommandSender` sent before
it, so the acknowledgement the host waits for implies them and the frame is
deterministic. A native module's answer to the MTS realm
(`ToMain::ModuleCallback`) is not sent through that sender, and the
acknowledgement does not imply one sent before the post ("Ordering
guarantees" below).

## Scroll composes; main adopts at the marker

The frame is baked *unscrolled*: the walker's layer-stack pushes become a
compose program tagged with the compose space each shape rides — its path of
scroll, sticky, anchored and animation nodes in the frame's one space tree — the content
between them lands in per-space scene fragments, and replaying the program
with a set of per-slot offsets reproduces exactly what a monolithic encode at
those offsets would have produced. A user scroll therefore never waits for a
commit — or the main thread at all. The painting side arbitrates
consumption against the published slot table, keeps the consumed offsets as
*scroll intents*, and recomposes and re-hit-tests at those offsets
immediately; the intents are what the screen shows, and main learns them from
the mailbox (below), never from a per-event command. When a frame publishes, an intent the frame's own offset
already equals has served its purpose and drops; the rest re-clamp to the
new bounds. The arbitration is `terminus`'s own chain walk (`drive_chain`) over
each slot's published policy — `overscroll-behavior` fences the reach, the
engine's `scroll-capture-x` / `scroll-capture-y` (`nearest [forward |
backward]?` per axis) visits the container above first, for the named delta
sign, ordered afresh per axis on every step,
fling frames included — and
each step lands per css-scroll-snap-1 from the slot's published snap
positions: a wheel tick steps to the next position, a drag is raw until its
release, when a `ScrollEnd` decision settles every container the drag moved
from where it found it. A frame's adoption also re-snaps every snapping
container no drag is holding, which is how the initial layout and a
relayout come to rest on a position. A container that stood on a snap
area's position in the frame being replaced goes to that same area's
position in the new one (css-scroll-snap-1 §4.1.3), not to the position
nearest its old offset: `poll_link` reads which area each container stands
on while the outgoing frame is still at hand (`ScrollIntents::leave`), and
the rebase moves the ones at rest (`follow_snapped`) before the at-rest
rule. A container a drag, a fling, a bounce back or a glide has is not
moved, and a request the frame brings for the first time replaces what was
read for its container. The document does the same for its own offset in
the commit, so the frame is baked around the position the painter arrives
at.

Inertia is the same walk on the painter's clock (`terminus/src/painter/inertia.rs`): the
intents measure a drag's release velocity from the drag's own steps, and
each display frame the fling's distance since the last is chained from the
slot the drag latched as a fling step, decaying on `painter/motion.rs`'s curve
until what is left is under a physical pixel — aimed, on a snapping axis, at
the position its whole travel would settle on. A slot published with
`overscroll-behavior: contain-bounce` lets the intents stand past its edge:
a drag stretches it on the rubber band, a fling overshoots at the overshoot
decay, and once nothing holds it a bounce back per frame brings it home on
the critically damped spring. A drag's release on a snapping axis does not
jump to its snap position: it *glides* there on the same spring, starting
at the release velocity when the position is within one scrollport (limited
so the curve cannot pass it), where a fling aimed at it would spend most of
its time on its last pixels; a farther position is still reached by the
aimed fling. A drag's step stops whatever is moving on its chain and takes
over, and a wheel step that moves a gliding container ends its glide where
the wheel put it. The router decides what it always did, no event is
involved, and nothing waits on the main thread — a stretch composes the
edge's own content, and what the painter posts for it is the edge, since
every posted offset on a bounded axis is clamped to the committed range. A
slot published with `overscroll-behavior: circular` (the `circular` axes, on
an axis whose content overflows) has no edge at all: its intent stands
anywhere on an unbounded
line, every drag, fling or wheel step on it is absorbed whole (so nothing
chains past it and no fling meets a wall), its snap positions repeat every
period (the scrolling area's extent, `ScrollSlot::wrap_period`), and each
rebase brings it back into one period, moving the drag origins and glide
targets that refer to it by the same whole periods. `terminus` normalizes it
wherever the frame composes, bakes, hit-tests or samples, and replays the
container's content one period back while the scrollport straddles the
seam; the painter posts it modulo the period and unclamped, and the
document, which admits the whole period on such an axis
(`ScrollBox::admit`), holds it as it stands, so through the seam main holds
the offset the screen shows.

A script-facing scroll is a **request** the committed frame carries to the
painter (`crates/terminus/src/scroll/request.rs`, CSSOM-View's
`scrollTo({behavior})`), because the document is not the only writer of an
offset: a plain `scroll_to` would be overwritten by the painter's next post,
and a smooth scroll has nothing on the main thread to animate it.
`Document::scroll_to_with` records the latest request per container with a
serial from one counter per document; an instant one also moves the
document's offset at once, a smooth one leaves it. The paint build copies
the pending request into the container's `ScrollSlot`, re-admitted against
the built geometry (clamped to the built range, or normalized into the built
period on a circular axis). The painter handles each serial once, when it
adopts the frame that first carries it: whatever was moving the container
stops, an instant request puts the live offset on the target, and a smooth
one glides there from rest (to the snap position the target settles on, for
a snapping container; on a circular axis along the shorter arc of the
circle, through the seam when that is shorter). Every post for the
container from then on names the newest
serial the painter has handled there — the per-slot epoch — and main drops
a post naming an older serial than the pending request, which the painter
made before it saw the request, and acknowledges the request with one that
names it. `<viewpager>`'s `selectTab` is the first caller.

Every writer of an intent — a chain step, a fling step, a bounce back, a
glide, a settle, a snap on adoption, a request on adoption, a rebase's
re-clamp — goes through one write that
records the container among the pass's changed ones (and a drag's release
records every container it let go). `publish_scroll` posts them: at the top of
every send of the pass, of the frame post and of the `Vsync` delivery, and at
the end of `dispatch_input`, `draw` and `draw_posted`. An entry carries the clamped
offset, the pass's clock, the newest request serial the painter has handled
for the container, and a `rest` when nothing holds, flings, bounces or
glides the container any more — a drag let go without a fling, a spent
fling, a landed bounce or glide, a snap after a commit. A pass with nothing changed and no
frame to post takes no lock.

At the marker main takes the whole mailbox in one swap, writes each offset
into the document with `scroll_to` — which recommits at once for an offset
past the committed window — and, when the committed slot finds the offset
`recenter_due` (past half the window's remaining headroom toward an edge,
the rule beside `encode_window`), marks the windows stale once, so the entry's
commit re-bakes them centered on it; no script involvement anywhere. Then
`Document::advance_scroll_timelines` re-samples the scroll-driven animations
those containers drive that the committed frame does not sample itself, and
re-cascades — and so commits — only the elements whose sample moved. A document-side read — `boundingClientRect` included —
sees the offset from the marker on. The encode is windowed: each slot's fragments cover one
scrollport past its committed offset per scrollable axis
(`ENCODE_WINDOW_SCROLLPORTS`). A committed frame indexes its slots by node at
commit, so neither the painter's lookups nor main's check scan the table.

### Anchored boxes compose; a fallback flip commits at the marker

css-anchor-position-1 lays an anchor-positioned box out against its anchors'
*remembered* scroll offsets (§3.3), so a scroll between its default anchor
and its containing block relays nothing out. What follows the anchor is the
box's **anchored node** in the space tree (`crates/terminus/src/visual/anchored.rs`),
the outermost node of its own, enclosing its box space: every record of the
box — box, clip, group layer, content, filter entries — composes through it.
Its map is the default scroll shift `Tr(L · mask(snap(live) −
snap(remembered)))`, `live = Σ own(sticky) − Σ offset(scroller) + fixed`
summed over the scroll and sticky slots between the default anchor and the
containing block and read at the offsets the compose uses, `fixed` covering
the ancestors the frame has no slot for, `snap` the scroll node's
device-pixel snap, `mask` zeroing the axes the box does not compensate in,
`L` its containing block's linear map into viewport px. Both displacements
are snapped alike — here and in main's fit test — so a box whose scrollers
have not moved since its recalculation point has a shift of exactly zero.
The same node carries `position-visibility`: while a predicate hides the box
its map is the zero affine, so the box and its containing-block descendants
draw nothing, hit nothing and bake nothing, without touching computed
`visibility`. A descendant that escapes that chain (a `position: fixed` box
whose containing block is outside it) composes through the slot's
**visibility node** instead, opened on the fixed-containing-block context
the box hands its descendants: the same zero map while hidden, the identity
otherwise, so draw and hit agree for every descendant. Each sample evaluates the predicates from the frame alone —
`anchor-valid` fixed at commit; `anchor-visible` maps the anchor's border box
and each clip between it and the containing block through their live spaces
(a hidden anchored box's zero map makes a box anchored to it hide too, the
slots being sampled anchor-first); `no-overflow` shifts the margin box, and
the inset-modified containing block's carried edges (`seldon`'s
`AnchorOutcome::carried_edges`), by the shift. A filter bake holding a record
an anchored node hides re-bakes on the timeline when that slot's probe reads a
space a transform curve moves (`AnchoredSlot::reads_timeline`). The
painter samples every anchored slot per composed frame, the main thread per
hit test; that is the whole per-frame cost, bounded by the anchored boxes and
the few slots and clips between each and its anchor. Culling bounds an
anchored node by its scrollers' encode windows and its stickies' ranges.

A shift can also push a box with position options out of its inset-modified
containing block, which §6.5 answers with a fresh fallback determination —
layout, so main's. No new message carries it: the painter posts every offset
it moves (above), a flip only happens when one moves, and at the marker, after
`advance_scroll_timelines`, main calls
`Document::redetermine_scrolled_fallbacks`: for each box with options it
recomputes the shift at the adopted offsets and, when the box went from
fitting to overflowing since the last check, flags it and invalidates its
layout, so the entry's commit determines again with every option — the
current one included — reading its anchors at the current offsets, and
records them as its new remembered offsets (also when it keeps the current
option). At most one re-determination per
adopted offset, none while the box stays on one side of its edge, and nothing
at all for a page without anchor-positioned boxes (one `is_empty` test).
`Document::render` asks the same question first, for a document driven
without the marker.

### Ordering guarantees

- A command never reaches main ahead of the scroll state of its own pass: the
  publish precedes every send, and either the marker is already queued ahead of
  the command or the publish queues it now.
- Main may see state *newer* than an event it is dispatching: the take at the
  first marker adopts every post made since, including a later pass's. That is
  a browser's behaviour too: offsets sync at the frame.
- The marker precedes its pass's `Vsync` (rAF): HTML runs the scroll steps
  before the animation frame callbacks.
- A frame post is applied after the last command of the first burst that
  reaches its fence, the count of commands sent before it. So the events a
  pass dispatched, and a `PageUpdate` or image report the host sent first,
  run before that frame, and an animation a listener starts begins on it,
  even when main collected the marker in an earlier burst than those
  commands. A `ToMain::ModuleCallback` is in neither count: the seat's count
  of commands sent (`CommandSender::sent`), which the painter reads at a
  post, never includes one, because a native module's answer is sent through
  a weak handle that does not count, and `Page::apply` leaves one out of the
  count of applied commands. So an answer applied before a post does not make
  main apply that post's frame one command early, and a frame post never
  waits for an answer.
- Image reports a burst applied alone are committed by the first frame post
  applied after them, or earlier by any entry not marked as one that may hold
  — every entry but such a burst and a component-event delivery, a `Settle`
  that a sibling view's checkpoint queues on the same `bobcat-main` included —
  and by one of those two that runs JavaScript; the `load`/`error` they
  settled run in an entry of their own before that commit, as an image's
  `load` task runs before the rendering that shows it in a browser, and the
  resize, intersection and exposure deliveries the reports' boxes owe run
  after it. The exception is any entry not marked as one that may hold that
  is already queued behind the burst, ahead of the delivery that dispatches
  the `load`, for example a resize, intersection or content-visibility
  delivery an earlier entry posted, a `Settle` (the painter's metrics, a
  sibling view's checkpoint), a timer, a worker message, a module load, a
  future's settle, an `@font-face` load, a deferred garbage collection, a
  memory reading or a devtools call. It lays the document out and commits
  first, so the image is shown before its `load` runs and the
  listener's change is a commit of its own; the deliveries it finds for the
  boxes it laid out are posted behind the `load`'s and run after it, unless
  one of the same kind is already queued ahead of the `load`'s delivery,
  which delivers them before it. Script that runs while they are held reads
  the geometry they gave: the entry it runs in lays the document out first.
- An offscreen frame stays deterministic: `post_frame` posts and marks, the
  host waits for `begin_frame_serviced(seq)` (`frame_serviced`), which the
  fence makes imply every command the seat's `CommandSender` sent before the
  post, and `draw_posted` draws. A native module's answer to the MTS realm
  sent before the post is not one of them. When the post sends
  no marker, because one is queued, the burst that takes the post and
  reaches its fence can be one main collected before the answer was sent;
  main then acknowledges the post at the end of that burst and applies the
  answer in a later one. `post_frame` delivers its `Vsync` before its frame
  post, so its rAF callbacks run before that post's frame work.
- Reattaching a painter (unchanged): a new painter shows the committed
  `slot.offset`, which can be behind the document when an adoption inside the
  window never committed.
- A script-facing scroll (`Document::scroll_to_with`) is never undone by a
  post the painter made before it saw the request: main drops a post naming
  an older request serial than the container's pending one. A
  `scroll-initial-target` the render honours is such a request too (an
  instant one, carried by the frame the same render publishes), so a new
  target moves the screen even when the painter holds an offset of its own
  for the container, as it does after a user scroll main adopted without a
  commit. Scrolls the document makes otherwise on its own account (a snap
  or chain the document runs) record no request and can still be
  overwritten by a later post.
- A request stays in the committed frame until the next commit after its
  acknowledgement. A painter attached in between starts with no handled
  serials, so it carries the request out again: an instant one lands on its
  target once more, a smooth one glides there from the committed offset.
- Scroll events, a wheel's quiet period and `scrollend` on detach are not
  implemented: a detaching painter drops what it had not posted.

### One render path: a scroll frame recomposes the committed fragments

There is one path from a committed frame to pixels. Every presented frame is
one flat display list: `compose_into` replays the commit's compose program —
pre-encoded per-space fragments plus the push/pop ops over them — with each
scroll slot translated by the offset the painter holds for it. Nothing is
retained per scroller. The encode windows hold more than the target shows —
a scrollport's worth of headroom on each side — and the rasterizer turns
every path it is given into strips whether or not it lands on the target, so
the replay leaves out what cannot reach the target at that instant: each
fragment is cut, when its commit seals it, into chunks of a few items that
close their own layers, each with a bound on its ink, and a chunk, an image
draw or a push whose bound under its compose transform misses the target
(cut to the pushes open around it) is not appended, the push with everything
up to its pop. A scroll frame's cost is therefore that of what it shows.
Retained per-scroller textures were tried and removed: measured per scroll
frame they were slower than flat recomposition, and every commit re-baked all
of them. Retained textures of static subtrees were measured under the
sparse-strip rasterizer as well and not adopted: sampling their texels every
frame cost more than the strip generation they saved.

A scroll container is no stacking context by itself, as on the web and in
web-core (whose `scroll-view` is `position: relative` with no `z-index`;
`list` is one through its own `contain: layout`). Native Lynx scroll views are
compositing boundaries that cap a descendant's `z-index`; this engine does
not follow that. A scroller's content therefore need not be contiguous in the
compose program: a positioned or `z-index` descendant sorts in the enclosing
stacking context, and every record it produces still names the scroller's
scroll space and clip, which is all composition, culling and hit testing
read.

No frame materializes a whole composition beside its fragments (that would be
a content-proportional second encoding): `scene()` borrows the single fragment
of the common whole-frame shape and answers `None` for every other, and
consumers needing a flat scene compose one on demand.

### The one optional pre-step: `filter: blur()` and `backdrop-filter` bakes

That render path has exactly one conditional step in front of it, and one test
selects it: `CommittedFrame::filter_groups()` is empty for every frame of every
page that neither blurs nor filters a backdrop, and `compose_and_render` then
behaves exactly as above. When it is not empty, each entry is baked offscreen
and filtered before the frame composes, and the composition draws one texture
per entry.

The commit side stays device-free. A `FilterGroup` is σ and a rect in *device*
pixels plus a range of compose-program ops, and the two properties differ only
in what those mean.

For a **`filter: blur()` group** the rect is already 3σ larger than the group's
content on every side, so the bake's clamp-to-edge sampler reads the
transparent black filter-effects-1 specifies; the range is the ops the group
encloses, bracketed by `PushFilter`/`PopFilter`.

For a **`backdrop-filter` entry** the rect is exactly the element's transformed
border box — filter-effects-2 crops the Backdrop Root Image to it *before*
filtering, and the property enlarges no ink overflow, so there is no margin —
and the sampler is `MirrorRepeat`, which reflects the backdrop back in at that
crop rather than smearing an edge row or darkening toward a transparent
border. The range points **backwards**: from the content start of the
element's nearest Backdrop Root ancestor (`filter`, `opacity < 1`, `mask`,
`clip-path`, `mix-blend-mode`, `backdrop-filter`, a current `opacity` animation
at any reading, exported or not, or the root) to the element's own scope open —
exactly what was painted before it inside that root. What that prefix was
painted *over* belongs to the image as well. A group's own pixels start empty,
so a backdrop inside one bakes over transparent black. Under the document
root's image lies the canvas, which is the colour the painter clears its
target to (`paint::CANVAS`) and no op of the program, so an entry whose
Backdrop Root is the document's (`FilterGroup::reads_canvas`) bakes over that
colour, and is recorded even when nothing was painted before the element.
Baked without it the texture is transparent where the page painted nothing
and translucent wherever the blur spreads painted content toward such a
place, and the op's source-over fill leaves the unfiltered pixels showing
there. A `will-change` naming one
of those properties is a Backdrop Root per the spec and is deliberately not one
here, since no group layer is opened per `will-change` element (recorded in
`docs/tracking/deviations.md`); the current `opacity` animation, which Web
Animations treats as `will-change: opacity`, already paints a group. Its one
op, `PushBackdrop`, has no matching pop; it sits innermost in the element's own
layers and before any of its items, so the element's `opacity`, `clip-path`,
`mask-image` and `filter` apply to the backdrop and to the element together,
and an element carrying both properties has its filtered backdrop baked
*inside* its own blur group.

Neither op encodes anything without a texture, which is what lets one program
serve both jobs: with a texture the bracket is one `draw_image` and the range
is skipped, or the backdrop is one fill through the element's own rounded
border box; without one the group's range replays raw and the frame is simply
**unblurred**, and the backdrop op draws nothing so the **unfiltered**
backdrop it sits on is what shows. `Document::scene()` and any consumer with
no GPU take that fallback by construction.

CSS clips a filter's *output* by the ancestors' `overflow` clips, not its
input, and the walker does the same. A group scope opens outside the clips its
enclosing scope's items pushed and its items push their chains again inside
it; for a scope whose element has `filter` or `backdrop-filter` — both
contain their positioned descendants, so every chain inside extends the
element's own — the chain is cut at that element's chain. The links between
the enclosing such scope's chain and this one are the scope's output clips,
ordinary `Push` ops outside its own layers, and its items push only the links
below. So an ancestor's clip cuts the texture, the
raw fallback and the backdrop once, after the filter; content just past the
edge still blurs ink back inside it; and a nested backdrop reads its root's
content uncut by the root's ancestors. Every other group re-pushes whole
chains, which lets a fixed descendant of an `opacity` group escape the
group's ancestors' clips. Every pushed link is cut to the region the items
inside it can put ink in — each item's layer bound, carried into the link's
space through the scroll windows, sticky ranges and curve reaches between
them, grown by 2 CSS px — pushed as a plain rect where the cut stays clear of
the link's rounded corners and as the link's whole shape otherwise
(`paint::walker::plan_clip_pushes`, a second prepass over the walk's stack
discipline). The chain restarts around every group, so a page of small faded
boxes inside one page-sized `overflow` clip pushes that clip once per box.
The rasterizer intersects a plain clip's coverage into the strips of
everything drawn inside it (`render::sparse`): uncut, a rounded link builds
its whole outline's strips at every push and every draw inside it is
intersected with them, while a cut that stays clear of the corners is an
axis-aligned rectangle, which costs no strips and keeps the rectangle fast
path for the draws inside it. A link kept as an isolated layer around a
blend allocates its texture over the cut rather than the whole link.

The device side is `terminus::link::render::blur::FilterTextures`, one per
rasterizer (`render::raster::Raster`), owned beside it by `Headless` and by
the painter's `WindowGraphics`. Its cache holds one commit's bakes,
taken over one canvas colour, and each entry re-bakes on its own two
conditional readings. The painter's scroll
generation counts when some op in the entry's range and the entry's own space
differ in their innermost scroll or sticky node, a node on one path and not
the other. A blurred scroller's content slides under the blur, and a backdrop
inside a scroller slides over what was painted outside it. A blurred box inside
a scroller re-bakes nothing: its range is its own content, and the scroller's
clip is an output clip outside it, so a scroll moves the texture under a still
clip. The timeline reading counts when a curve moves or fades some op in the
range relative to the entry. For a backdrop that is another element's curve in
its prefix, or its own element's transform curve. For a blur group it is a
curve on its own content; the element's own curves change no baked pixel — a
transform moves the texture across the ancestors' clips outside the range,
and an opacity-only curve applies where the texture is drawn. An entry whose
range draws a backdrop's texture also takes on that backdrop's two conditions:
an element with both properties draws its backdrop inside its own blur group,
and a child's backdrop range opens with its root's. So a tick re-bakes only
the entries that read it. Commit ids
restart per document, so a target pointed at a second document must `forget`
the cache, the same obligation it already has for its own compose key. Bakes
happen in increasing order of range end, so every texture an entry's own range
draws already exists when it bakes; each bake is a `Raster::render_to_texture`
into a texture of its own, bound under a texture id (`Raster::bind_texture`)
that the composite render draws it by.

Filter memory is page-complexity-linear, so it is capped: 8192 device px per
texture side and, in total area, a quarter of one texture that long on both
sides (`MAX_FILTER_AREA`), shared by both kinds of
entry and consumed in program order. An entry past the cap gets no texture and
takes the unfiltered fallback — the fallback is the budget's enforcement
mechanism, not an error path.

Neither property is exported as a composite curve, so an animated one
recommits and re-bakes every tick.

## Composite animations compose; the rest tick

The same compose machinery carries animations. At commit, an element whose
animation set moves only `opacity`/`transform` (see
`docs/tracking/css-animation.md` for what else refuses) publishes an
`AnimationSlot` curve on the frame: a clone of the set's stylo `Animation`s,
which the painter samples with stylo's own `progress_at`/`sample_at`. The
curve is one animation node in the frame's compose space tree, between the
scroll and sticky nodes around and inside the element, so clips, scroll
containers and sticky boxes in the animated subtree compose at their place on
the path and refuse nothing. Each presented frame samples the curve at the
frame clock: the element's group alpha is replaced, and the transform delta
against the committed bake is the node's map, applied to everything whose path
passes through it — fragments, layer pushes, clips, image draws, filter bakes,
and hit tests. Between commits the compositor animates alone. A curve with a
transform track stays on the main thread, its opacity values included, when
its element's extent exceeds three viewport areas, and when an enclosing
composited group cannot bound it — a scale through 0 on the group's side, or a
curve of its own without a reach. An animation on a scroll progress timeline
exports the same way and samples its source's offset instead of the clock
(below).

The encode stays screen-bounded while content moves. Each transform track
carries its reach — per op, the range its parameters take over the curve's
whole domain, read off stylo's computed keyframes and a transition's own
endpoints and timing function — and culling pulls the viewport back through it, so a list of rows each running its own animation
encodes the rows that can reach the list's window, and the clips and encode
windows inside a moving subtree bound as usual. A list holding an op the reach
does not model (matrix, skew, 3D rotation) or a mismatched remainder stylo
decomposes has no reach; the extent cap alone bounds its encode. Composition
samples only the curves and sticky boxes the program references.
`has_live_curves` says the program references a curve that reads the document
timeline, which is what makes the painter recompose every frame; a curve on a
scroll timeline alone moves only when an offset does, and a scroll bumps the
painter's compose key by itself. `has_exported_curves` says any curve exported,
which is what makes an input's hit test sample at the input's instant; a
scroll timeline's curve samples the hit's offsets whatever the instant.

The side effects Web Animations gives an in-effect `opacity`/`transform`
animation are keyed on the animation, not on its export: a stacking context
for either, a composited group and a Backdrop Root for `opacity`, and the
containing block of absolute and fixed descendants for `transform`. The
driver keeps them as two node bits and relayouts positioned descendants only
when the transform bit flips, so paint order and containment are the same on
both sides of a hand-over between the compositor and the main thread.

A window painter's frame post narrows accordingly: it is made per frame only
while the committed frame reports `needs_main_ticks` — something animating
that could not export — and, once a finite curve runs past its end, per frame
until the commit of its finish restyle is adopted. There an infinite exported
animation involves the main thread zero times per frame. An offscreen
`post_frame` does not narrow: it posts a frame on every call, so a headless
host ticks the main thread each frame. An animation **frozen** by
css-contain-2 §4 narrows it all the way to nothing: an element in a skipped
subtree (`content-visibility: hidden`, or a non-relevant
`content-visibility: auto` box) does not advance its timeline, so the commit
reports neither `animations_active` nor `needs_main_ticks` for it and
`owes_frame`/`is_animating` stay false — a page whose only animations are
frozen is idle, and the host stops reading its display clock for it entirely.
The reveal — a style change, or the relevance flip the commit itself makes —
reactivates it in that same commit, and the first frame post after it is
where the animation resumes, from exactly the progress the freeze found (the
driver carries its start times by every interval it slept through; see
`crates/terminus/src/style/animation.rs`). The reveal's commit ticks it on the main
thread; its curve exports from the commit of that first tick, once the start
times are carried. The painter samples through the same stylo functions the
main thread's cascade calls, so while a curve is inside its domain the sampled
values are bit-equal to the ones a commit's cascade produces at the same
instant whenever both sides iterate from the same animation state; start times
the main thread accumulates over several ticks can differ in the last bit for
durations that are not binary fractions. A sampled transform folds by the
builder's own f32 fold onto the parent's committed world, so the element's
world matches a commit's bit for bit relative to that parent world, and
composed geometry agrees to f32 rounding. Past the domain's end — its first
animation's end — the two need not agree: an animation's contribution can be
replaced by the base value there, which only a commit knows, so the compositor
holds the domain's last instant until the commit of the finish restyle is
adopted — at least one frame, since that commit follows an asynchronous
frame post. Pending and running transitions export beside the animations —
inserted after them, so a transition wins its property as the `Transitions`
origin does, and ending the domain at `start_time + duration` — because every
job syncs main's clock to the painter's before it runs: a restyle that
retargets or reverses one while a curve covers the element reads its progress
at the instant the painter showed, not at the last tick. A `transform`
transition's reach runs from its `from` to its `to` over its timing function's
eased range (the fork's `PropertyAnimation::{from, to, timing_function}`), so
it culls like a keyframes curve and exports inside a composited group.

A scroll-driven animation (scroll-animations-1) has no clock at all: stylo
cascades the sample `Document::resolve_timelines` writes after each layout
pass. It asks for no frame post and keeps `animations_active` false. When it
exports, its curve carries the binding the commit resolved — source, axis and
the timing normalized into scroll-offset px — and after the build's walk each
binding is bound to its source's scroll slot (an element's own slot, and a
later-painted source's, do not exist yet when its curve is built). The
compositor samples it at compose time from the offset it composes that slot at,
clamped to the scroll range (a `contain-bounce` stretch is no offset; on a
circular axis a scroll progress timeline first reads an offset through the
seam at its representative nearer the range, `offset − period` when the
period's end is nearer than `max_offset` (`ScrollSlot::unwrap`, the rule main
samples with through `ScrollBox::unwrapped_offset`), and a view progress
timeline reads the offset modulo its period) and
unsnapped, through the `iteration_progress` main writes the sample with, then
stylo's `sample_at` — so a drag or a fling moves it with no commit and no frame
post, and at rest the painter owes nothing. A filter bake whose range such a
curve moves re-bakes on every scroll, since its source need not ride the
range's paths. The export refuses a property contributed at the commit that
some offset in the scroll range would leave with no contribution (a scroll
timeline has no hand-back). Every other scroll-driven animation re-samples when
the marker adopts its source's offset (`Document::advance_scroll_timelines`,
which skips the elements whose committed curve samples a slot), so while its
source moves the main thread runs one animation-only restyle and one commit per
adopted scroll, one frame behind the painter's scroll (scroll-animations-1
§5.1 allows it), and nothing at rest. See
[tracking/css-animation.md](tracking/css-animation.md#scroll-driven-animations).

## Native and Wasm spawning

`LynxGroup::new` starts the group's two engine threads, and `create_lynx_view`
hands each view to a task on the first of them. The core selects the thread
builder at compile time:

```text
not wasm32  -> std::thread::Builder
wasm32      -> wasm_thread::Builder
```

Both engine threads are a `jobs.rs` `JsThread` — a tokio `current_thread`
runtime with a `LocalSet`, plus the job queue its top loop drains between two
turns of that scheduler — and both need to wait out their realms' timer
deadlines. Natively they enable tokio's time driver. On wasm32 that driver reads `std::time::Instant`, which
panics there, so `crate::clock::sleep_until` is served instead by `alarm.rs`:
one process-wide `bobcat-alarm` `wasm_thread` Worker holding a heap of
deadlines and the wakers waiting on them, parked with `park_timeout`, which
needs no clock the platform does not have. It is started by the first
`LynxGroup` creation, on the embedder's thread and before the group's own two, for
the same reason a group starts those eagerly — a card's first `setTimeout`
must wait out its own delay rather than a Worker's cold start. Not by
`bobcat-main`: a Worker does not start until the thread that created it
returns to its event loop, and an engine thread parked in its scheduler never
does. Each of the three aligns its monotonic clock to the embedder thread's as
its first statement (`crate::clock`), since every Worker's
`performance.timeOrigin` is its own. The tokio feature set follows: `rt`, `sync` and `macros`
everywhere, `time` only under `cfg(not(target_arch = "wasm32"))`.

On Wasm, `configure_wasm_workers(worker_script_url)` is the OS bootstrap
seam. It configures the default `wasm_thread` worker script and nothing else;
the core then uses that same target-specific spawn path for each group's Lynx
main Worker, its worker-realm Worker, the alarm Worker, and the Stylo
Rayon Workers. Stylo pool creation
belongs to the core, not the browser facade — the facade only says how many
workers to create, as the `StyleThreads` argument to `SharedStylePool::new`
(or `LynxGroup::new`).

Wasm and native follow the same ownership model: every `LynxGroup` spawns and
owns one Lynx-main Worker and one worker-realm Worker — the Render Worker is
the thread that created the group, so it is where the painting happens — and
dropping a view ends its task, which releases that view's realm, document and
workers, while dropping the last of the group's handles is what joins the
Lynx-main Worker and then, once its senders are gone with it, the worker-realm
one.
Independent groups are
not a process-global singleton. The npm facade keeps at most one live view,
in one group, per `BobcatRenderer`, and **one `Painter` for the canvas across
all of them**: `create` builds no group and no view, and each `load` detaches
the painter, replaces both the view and its group, and re-attaches. The
painter, Render Worker, transferred
canvas, Wasm instance, and wrapper state are retained; the canvas is not
resized on a load, so the previous page's last frame stays up while the next
one boots. A page gets a group of its own
because the script runtime is the group's, so a page loaded twice would
otherwise register its entry module a second time under a name the previous
load already took. Replacement construction therefore cannot overlap the old
view's teardown.

Nothing about Stylo is process-wide any more. `LynxGroup::new` builds one Rayon
style pool on `bobcat-main` as its first act of startup (taking over `bobcat-main`
as index zero via rayon's `use_current_thread`), while `LynxGroup::with_style_pool`
attaches to a caller-held `SharedStylePool` built without `use_current_thread`
(used by `bobcat-wasm` so one set of style Workers is reused across sequential
navigations). Each `StylePool` carries a per-pool traversal lock so sequential
groups reusing a `SharedStylePool` cannot overlap during asynchronous
teardown, while independent pools still restyle in parallel. The process-wide
traversal mutex that serialized independent views is gone. `terminus::link::MAX_STYLE_THREADS` (six) is a hard
ceiling, not a preference: Stylo indexes its per-traversal thread-local
storage by Rayon thread index into an array that long, and counts its own six
the same way.

The browser UI thread is a JavaScript coordinator only. It creates an
embedder/Render Worker and transfers an `OffscreenCanvas`. That Worker owns
the Wasm `LynxView`, its `Painter`, the vello_gpu/wgpu objects, and the resource
provider; core creates
its owner-thread-bound realm inside the nested Lynx main Worker, and the
realm's own boot module creates the document there. No direct
create/append/drop/flush DOM API is exposed to JavaScript.

## Frame walkthrough

1. `LynxGroup::new` starts both of the group's threads — `bobcat-workers`
   first, then `bobcat-main`, which is handed one sender on it — and waits for
   `bobcat-main`'s report that the group's Stylo pool is built; its QuickJS
   runtime is built first, and one that failed is each view's
   `StartupFailed` rather than the group's error. `create_lynx_view` validates the fonts and default family into a
   `terminus::link::TextContext`, creates the view's link, builds the per-view
   `ResourceFetcher` on the calling thread, hands that fetcher each author
   stylesheet in the order the view listed them and then the entry, sends the far half of the
   link — the text context and the answers among it — to that thread, and
   returns a loading view synchronously. The embedder then builds a `Painter`
   over the `DrawTarget` it named and attaches it, which imposes the painter's
   metrics on the view and is what releases its first frame.
2. The view's task queues one job before it spawns anything and waits for
   nothing: that job opens the realm, installs the host members, and evaluates
   `bobcat:boot` — all of it while the embedder is still building its painter,
   because none of it needs a host turn. Ordinary `LynxView::pump` turns hand
   the fetcher every *later* request instead, and its completions answer the
   tasks awaiting them.
3. Boot constructs the realm's `Document` over the page configuration written
   into it — which builds the private document from the create-time viewport,
   the text context and the style pool — and then imports the entry by its
   URL. Nothing parks for a startup source before the first flush: a task of
   the view completes the entry's module when the entry's answer arrives, and
   boot's first `__FlushElementTree` waits for each listed author sheet and
   mounts it, in listed order, before the document is styled, so several
   sheets cascade in listed order and no frame is published without them.
   `ScriptFinished` or `StartupFailed` reports the outcome through the
   lifecycle event path. Dropping the view cancels its pending resource work
   and ends any wait boot is inside; other views continue.
4. `__FlushElementTree` commits — style flush, layout, paint-order build,
   scene encode — publishes the `Arc<CommittedFrame>` on the view's
   `watch<Published>`, and wakes the embedder through its `EventRequester`.
   Before a painter has bound the view the frame is held instead, and the
   first entry after the binding publishes the newest one.
5. The host answers with two turns. `Painter::pump` adopts the newest
   `Published` together with the pixels it draws and produces the frame: the
   `FrameClock` is sampled once, gesture deadlines resolve against it, the
   adopted scene is uploaded if it is new, and the frame
   presents. `LynxView::pump` then services the host's resource system and
   hands back the lifecycle events. While the latest frame reports an
   animation it cannot compose alone, each painter turn
   posts the main thread one frame request carrying that reading, and the loop
   sustains without any JavaScript and without waking anyone: `owes_frame`
   answers yes, and the embedder takes the next turn at its own display frame
   — a `CVDisplayLink` on the window's monitor natively, `requestAnimationFrame`
   in a Worker. The engine names no interval, and an offscreen host, which has
   no display to pace against, reads `Painter::is_animating` instead.
6. The successful boot notification remains queued behind the same wakeup;
   the awakened host observes it through `LynxView::pump`, which hands it back
   with whatever else the turn produced. A draw that fails is the return value
   of `Painter::pump`, `draw_posted` or `capture`, reported once and never again. No
   realm or tree object crosses the boundary.

## Validation matrix

```sh
cargo check -p bobcat-core
cargo check -p bobcat-core --target wasm32-unknown-unknown
cargo check -p bobcat-source
cargo check -p bobcat-cli --no-default-features --features cli
cargo check -p bobcat-cli --no-default-features --features server
cargo check -p bobcat-wasm --target wasm32-unknown-unknown
cargo check -p bobcat-wasm --target wasm32-unknown-unknown --features explorer-module
cargo check --workspace --all-targets
```

The three wasm32 lines take no `--all-targets`, and CI's `browser` job lints
that target with `--lib` for the same reason: `bobcat-core`'s library builds
there — its tokio features are target-gated, with `time` enabled only off
wasm32 — while its *dev* dependency asks for `rt-multi-thread`, which does not
compile for wasm32 at all and which feature unification would drag into any
build that includes dev targets.

## Named stylesheets

Boot initializes the JS runtime's `__Card__` with the card URL —
`ViewSources::card_url`, which a container page sets to its container URL, or
else the entry response URL — before importing the entry. JS resolves the card
alias into a CSS resource URL under it.
`__LoadStyleSheet` answers `null` for a URL the fetcher's
`ResourceFetcher::style_sheet_probe` says it does not hold (a synchronous,
registry-only check), and otherwise sends an optional
`ResourceFetcher::preload_source` hint and returns a JS handle associated only
with the URL. Each `__AdoptStyleSheet` sends
an ordinary stylesheet request and synchronously mounts its response before
returning. The fetcher owns pending loads, caching and failures; core holds only
that call's response receiver. An unfinished request parks the job the adoption
is running in until completion or view cancellation: no JavaScript job runs
meanwhile, this realm's or a sibling's, while `bobcat-main`'s tasks — the ones
that route that very response among them — carry on. The embedder supplies text
or preparsed styles without exposing that choice to JS. Cache
ownership and synchronous failures are described in
[named stylesheet loading and adoption](named-styles-runtime.md).

## Data lifecycle

Initial preprocessing, update/reset, global-property snapshots and reload use
the existing MTS command and Worker links. Boot reads the processor switch from
PageConfig and the metrics from Viewport. The initial processor name crosses the
startup-data binding as a string, without serialization or source interpolation.
JS owns BTS initialization and sends its snapshot through postMessage.
Host updates are accepted once MTS boot finished and otherwise return
`NotReady`; the BTS still loading never refuses one. See
[data and global-property lifecycle](data-lifecycle-runtime.md) for the call
order, input ownership, live ESM bindings and framework boundary.
