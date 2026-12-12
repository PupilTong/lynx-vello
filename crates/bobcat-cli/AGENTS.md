# crates/bobcat-cli

Part of the agent guide; the root [AGENTS.md](../../AGENTS.md) holds the
mission, the standards and dependency policies, the workspace map, the
toolchain and testing. Read this file before reading or changing code under
`crates/bobcat-cli`. Paths in backticks are relative to the repository root.

## The `cli` feature

The native `bobcat` product over `bobcat-core`, depending on it plus
`bobcat-resources` and `bobcat-source`. `bobcat -i file:///…` content-sniffs
and boots one web bundle or one raw Lynx XML source card; other URL schemes are
rejected at the boundary.

The CLI is an **embedder** of the opaque `bobcat_core::LynxGroup`, `LynxView`
and `Painter`: it owns argument parsing, local input IO, the `PageSource`
instance, the reference resource system with the extracted scripts/styles
registered, the winit window and event loop, device metrics, input translation,
the stdin prompt, and PNG writing — and nothing of the pipeline. It builds the
view from the group and the painter from the window on its own thread and
attaches them. Every event handler is a relay into the painter
(`dispatch_input`, `resize`, `set_occluded`, clock ticks in headless mode), and editing goes to the view
(`LynxView::edit`).

Text editing (`docs/editable-text-design.md`, E3): the newest
`EngineEvent::TextInputStateChanged` of a turn turns the window's input
method on (`set_ime_allowed`) exactly while an editing host is focused and
places its candidate window (`set_ime_cursor_area`, the caret or the first
composition character, as logical points). A key carries winit's
`KeyEvent.text` as its typed text: winit 0.30.13 queues no `KeyboardInput`
for a key its input method consumed, and no `Ime::Commit` for one it did not,
so no text is inserted twice. `cli/ime.rs` (`ImeBridge`) turns `WindowEvent::Ime`
into `SetComposition` (winit's byte cursor as UTF-16), `CommitText` and, on
`Disabled` mid-composition, `FinishComposition`; it holds winit's empty
`Preedit` back until the next event, since one comes right before every
`Commit` and only an empty `Preedit` that no `Commit` follows (sent before the
next other window event, or in `about_to_wait`) cancels the composition.

The window it hands `Painter::new` is the draw target and nothing else: frames
and lifecycle events wake the event loop through the injected `EventRequester`,
and that turn ends in `about_to_wait`, in this order: `view.pump()` services
resources and returns what the realm had to say, `painter.pump()` draws the
frame owed, and `view.pump()` runs again for what that draw reported (a
present's paint and pipeline entries). The first pump hands a commit's image
and module requests to the fetcher before the commit is drawn, so a card
whose first contentful frame needs pictures starts decoding them before its
first draw rather than after it. Winit's `RedrawRequested` is not
relayed. Drawing there coalesces a turn's events into one frame and keeps the
vsync wait out of winit's proxy-event drain, which iterates until empty. A
fatal event the first pump returns still lets the painter draw before the run
ends: the frame a view committed before a fatal event reaches the screen on
the turn that reports it. The loop always waits —
a realm timer is not its deadline to keep — and what wakes it for a *frame* is
the window's own display: while `Painter::owes_frame` holds, a `CVDisplayLink`
on the monitor the window started on posts one wakeup per refresh and stops
when nothing is owed. The link is not moved when the window lands on another
monitor, so frames stay paced by the startup display. A window `CoreVideo`
gives no link (no monitor reported for it, or a refused link) is paced by
`vsync::TimerVsync`: while a frame is owed the loop waits until one refresh
period of the startup monitor has passed (60 Hz when it reports no rate) and
calls `Painter::vsync` from that turn, since a held image commit's frame is
posted only from a vsync (`crates/bobcat-core/docs/painter.md`).

The window's monitor is its screen. `ViewSources::screen` is the monitor in
physical pixels and `ViewSources::device` is its logical size, what a browser's
`device-width` reads; no monitor is a start failure, never a fallback to the
viewport. A move or a scale-factor change that lands the window on another
monitor (winit's `MonitorHandle` equality, the display's UUID on macOS) calls
`Painter::refresh`, which `crates/bobcat-core/docs/painter.md` asks of a
window host on an output change and which costs the window one present.
Either event sends the monitor's logical size through
`LynxView::set_device_size` when it differs from the last size sent.
`SystemInfo` keeps the startup monitor. The headless CLI and `bobcat-server`
pass their capture size as both.

It renders one page: one group, one `create_lynx_view` given the author CSS and
entry MTS URL as a `ViewSources`, and the preserved `ScriptFinished` edge
consumed through `view.pump()`. Only an event for which `EngineEvent::is_fatal`
holds ends the run: `StartupFailed`, like a group or view construction
failure, as `CliError::StartView`, and any other fatal event (`Panicked`) as
`CliError::Script`. Every other event is printed to standard error and the run
goes on: `ScriptRunError`, `ListenerFailed`, `TimerFailed`, `WorkerThrew` and
`WorkerEnded`, and the realms' diagnostics as `[{source}] [{level}] {message}`.
A `ScriptSource` prints as `main` or as `worker <id> <url>`, so the BTS's lines
begin `[worker <id> bobcat:bts]`.
Headed mode builds its painter over the window; headless builds one over
`DrawTarget::Offscreen` and turns each synthetic vsync tick into one frame
(`Painter::post_frame`, the view's `pump` on every wakeup until
`Painter::frame_serviced`, the last pump after the frame was serviced, then
`Painter::draw_posted`), whether a frame becomes GPU work being the engine's
decision. Fields drop in the
order `vsync, painter, view, …, adapter, window`, so the display link stops before what
it wakes goes away and the surface is released before the last window handle.

Its resource system is `bobcat-resources`: the decoded input's scripts and
stylesheets registered under the input's own `file://` URL for a container
(`<input>/root.js`, `<input>/style-info.css`, …) and under
`bobcat-memory://lynx-xml/` URLs for XML, the input's own `file://` URL the
base every relative `url(…)` resolves against, and a disk tier under
the user's cache directory, so a page's images — beside the input, inline as
`data:`, or on the network — load and decode through the platform. A load
completing on the fetcher's driver thread wakes the event loop exactly as a
commit does. The input's bytes are held only until the view is open: the
install `Program::register` spawns keeps its own reference until the decode
is done, a headless session gives its `Program` up after `open_view`
(`Program::into_input`), and a headed one drops it at the end of
`start_view`. Nothing reads them again, since the registry holds what the
decode made.

Headed mode uses a native winit window with display-backed vsync and tracks
both logical viewport size and device-pixel ratio; headless mode uses a
configurable synthetic vsync rate, skips catch-up bursts after slow frames, and
retains its rasterizer, render texture and staging buffer across frames.
Both expose a GDB-like stdin command prompt (`continue`, `pause`, `frame`,
`screenshot`, `help`, `quit`; headless also `set/show vsync`), with editing
commands that drive a page without a keyboard: `tap X Y`, `key KEY [TEXT]`,
`compose TEXT [START END]`, `commit TEXT` and `show text-input` (the last
published `TextInputState` as one line), and the measurement commands
`frames N`, `wheel X Y DX DY` and `show memory [LABEL]` (below);
`tests/fixtures/editable.lynx.xml` is a page with one logging editing host.
`show accessibility` turns the view's accessibility on if it is off and
prints the tree once a full one has arrived: a line `accessibility: N nodes`,
then one line per node that `accesskit_consumer::common_filter` includes,
indented two spaces per depth, with its id, role, label, value, the actions
among `click`, `focus` and `scroll-into-view`, and its bounding box in device
pixels. `accessibility ACTION ID` sends that action for that node id through
`LynxView::accessibility_action`. Headless, `show accessibility` posts one
frame and then pumps until the tree exists; headed, it prints at once when
the tree exists and otherwise when the full tree arrives. The updates are
derived on the `bobcat-observer` thread and reach the prompt some time
after the entry that caused them, so a `show accessibility` right after an
action can print the tree from before it; the headless test repeats the
command until the change appears.
`tests/fixtures/accessible.lynx.xml` is a page for these two commands. Screenshots are
captured only through that live prompt — there is no one-shot startup flag —
and PNG readback happens only on a screenshot. Both modes capture only once
`Painter::awaits_pictures` is false or ten seconds have passed, so neither
reads a frame older than the document while a commit is held for the next
frame post (`Painter::capture` itself does not wait for one). Headless waits in the
command, pumping the view, and holds the commands that arrive meanwhile.
Headed queues the shot and takes it in `about_to_wait`, and the console
commands that arrive while a shot is queued are held (`ConsoleQueue`) and run
in their order after it, so a `quit`, or the end of standard input, after a
`screenshot` exits once the shot is written, and a `tap` after it reaches the
page after the capture. When the loop exits for another reason (the window
closed, a fatal event, a `quit` typed before a later `screenshot`), each shot
not taken is reported as not taken: the queued shots, then the `screenshot`
commands still held, in their order.

It must not duplicate runtime, DOM, layout, painting, or source-lowering
policy: missing MTS/PAPI support remains a precise `bobcat-core` QuickJS error.
`bobcat-source` lowers a decoded `StyleInfo` into
`bobcat_core::PreparsedStyleSheet`, flattening every `css_id` fragment in
reverse-topological order so imported fragments precede their importers and
guarding each scoped fragment's selectors with `:where([l-css-id="N"])`, and
each native embedder registers that sheet in `bobcat-resources` under the URL
it names in `ViewSources::style_sheets`. For XML, a present `<style>` body instead uses the fetcher's raw
CSS-text arm and the fixed page configuration is `false`/`false`/`true` for
default linear display, visible overflow, and selector support; a present
background section is registered under the native in-memory URL
`bobcat-memory://lynx-xml/app-service.js` and named in
`ViewSources::background_entry`, so the view's BTS Worker imports and runs it.

Accessibility (`cli/accessibility.rs`): `AccessibilityTree` is the
prompt's copy of the tree, an `accesskit_consumer::Tree` rebuilt from each
update with `tree: Some` and updated in place by the others, which it
ignores while it has no tree. In headed mode every
`EngineEvent::AccessibilityUpdate` goes to it and to `PlatformAdapter`, an
`accesskit_winit::Adapter` created with `Adapter::with_event_loop_proxy`
(its events reach the loop as `UserEvent::Accessibility`). The adapter
must exist before the window is first shown, so the window is created
hidden, the adapter is created, and the window is then made visible, all
before the view is built. An adapter event that arrives before the view
exists, which only a measured run's wait for its window can let happen
(below), is held and handled once the view exists. Every `WindowEvent` goes to
`Adapter::process_event` before the window's own handling. The three
adapter events: `InitialTreeRequested` turns the view's accessibility off
and on, so the next relevant update is a full tree; `ActionRequested` is
`LynxView::accessibility_action`; `AccessibilityDeactivated` turns it off
(`accesskit_macos` never sends it). `PlatformAdapter` forwards nothing
until the first `InitialTreeRequested`, then, after each
`InitialTreeRequested`, drops the updates without a tree until one with
`tree: Some` arrives, and forwards nothing after a deactivation: an adapter
whose placeholder tree is waiting for a full tree panics on a partial
update, and updates made before an off/on pair can still be pumped after
it. The adapter field drops before `window`, so the `NSView`'s AccessKit
subclass association is removed while the window still exists. Headed mode
has no automated test: it needs a window server and an assistive
technology.

## Measuring a card

`examples/measure.rs` is the CLI with a probe. It installs a counting global
allocator over `std::alloc::System` and passes `cli::run_measured` a
`MemoryProbe`, a function returning a `MemoryReading`. The allocator, every
`unsafe` block and every OS call are in the example: the library and the
`bobcat` binary have neither, and `bobcat` behaves as before.
`run_measured` takes the same arguments as `bobcat`.

Neither program changes the system allocator's settings (user ruling,
2026-12-11); a comparison between engines sets the same ones in the
environment of each, since libmalloc reads them only when a process starts.
They move the footprint a reading reports: on macOS 26.6.2, in libmalloc's
default mode the pages of freed blocks stay in the footprint, and
`malloc_zone_pressure_relief(NULL, 0)` returned 0 bytes on every benchmark
card. Started with `MallocLargeCache=0`, the same binary measured footprint
−9.3% at the first frame, −14.5% at `steady` and −9.0% at its peak, and
startup +1.3% (12 benchmark cards, headless at 390x844 and device-pixel
ratio 2, against the default mode).

A measured run's startup is the time from `decode-start` to the first frame
(headless) or the first contentful paint (headed). Before `decode-start` it
does, in this order and each followed by a reading, the steps that startup
leaves out:

- `fonts`: the system fonts scanned on the calling thread
  (`bobcat_core::preload_system_fonts`, which also maps the font files), not
  on the `bobcat-fonts` thread `bobcat` starts;
- `read`: the input file read (`page::Input::read`);
- `caches`: the resource system opened (`page::open_resources`: the disk
  caches' indexes read and the executor started), with nothing registered;
- headed only, `window`: the window created and shown, and `visible`: macOS
  reported it visible (`WindowEvent::Occluded(false)`). A window not visible
  10 s after it was shown ends the run with an error that says so and exit
  status 1; a locked screen shows no window.

From `decode-start` on, the run is the code `bobcat` runs, in its order: the
decode (`Program::decode`, `PageSource::defer` of the bytes, and
`Program::register`, which spawns the install on the resource system's
blocking pool), `start_group`, `create_lynx_view`, `Painter::new` and
`attach`, and the first frame. Headed, that code is
`MacApplication::start_view`, which `bobcat` calls in the turn that shows the
window. `bobcat` itself keeps its order: the `bobcat-fonts` thread, the read
and the decode before the event loop runs, then window, resource system,
registration, group, view and painter in one turn. The one other difference
of a measured window is its level, floating (`WindowLevel::AlwaysOnTop`,
below).

A headless run prints one line on standard output at `start` (before
anything else), `fonts`, `read`, `caches`, `decode-start`, `loaded` (the page
decoded and its install spawned), `group` (after `start_group`), `view`
(after `create_lynx_view`), `painter` (after `Painter::new`, which creates
the GPU device, and `attach`), `first-frame` (the first frame drawn) and
`closed` (painter, view, group and resources dropped, in the order the
headless session always drops them), and one more on each `show memory`:

```text
memory label=<label> elapsed_ms=<ms since start> heap_live=<bytes> heap_peak=<bytes> allocations=<count> footprint=<bytes> footprint_peak=<bytes> cpu_us=<µs> instructions=<count> cycles=<count>
```

`heap_live` is the bytes allocated and not freed; `heap_peak` the highest
`heap_live` since the previous reading; `allocations` the calls to `alloc`,
`alloc_zeroed` and `realloc` since the previous reading; `footprint` the
process footprint the OS reports (macOS `ri_phys_footprint` from
`proc_pid_rusage`, Linux `VmRSS`), absent on other platforms. The last four
are macOS only, from the same `rusage_info_v4`: `footprint_peak` the highest
footprint of the process's life (`ri_lifetime_max_phys_footprint`), `cpu_us`
the user and system CPU time of all its threads (`ri_user_time` and
`ri_system_time`, which count Mach absolute time units, converted with
`mach_timebase_info`), `instructions` and `cycles` its retired instructions
and CPU cycles (`ri_instructions`, `ri_cycles`; absent when the OS reports
0). On 2026-12-10 all four matched what `/usr/bin/time -l` reported for the
same process. Every value is an integer, so two runs compare with standard
text tools.

A headed run prints `start`, `fonts`, `read`, `caches`, `window`, `visible`,
`decode-start`, `loaded`, `group`, `view`, `painter`, and `first-paint` and
`first-contentful-paint`. The view is asked for its `paint`, `loadBundle`
and pipeline entries (`LynxView::observe_performance`) as soon as it exists,
and the two paint readings take their elapsed time from the entry's start:
the instant `terminus`'s painter takes right after the window's frame was
rendered and `Queue::present` returned (`note_presented` in
`crates/terminus/src/painter/mod.rs`), not the turn that delivers the entry.
A card that paints no text, image or SVG has no `first-contentful-paint`.
Observing `paint` also turns on the paint walk's contentful-paint detection
until the first contentful frame, which `bobcat` leaves off. The `loadBundle`
entry and the first pipeline entry print one line per timing mark, in time
order, named as `PerformanceEntry::lynx_fields` names them
(`loadBundleStart`, `mtsRenderEnd`, `layoutEnd`,
`hostPlatformTiming.composeStart`, `paintEnd`, the framework's marks, …):

```text
stage entry=<entry name> name=<mark> elapsed_us=<µs since start>
```

and a change of the window's occlusion prints `window occluded=<bool>
elapsed_ms=<ms>`: an occluded window draws nothing.

The three console commands, in either binary:

- `show memory [LABEL]` prints a reading labelled `LABEL` (default `memory`;
  one word, no `=`), headless or headed. In `bobcat` it prints a line saying
  that binary has no probe.
- `frames N` (1..10000) renders N frames one after another through the
  headless `frame` path and prints
  `frames count=<n> draw_us_median=.. draw_us_min=.. draw_us_max=.. turn_us_median=.. turn_us_min=.. turn_us_max=..`:
  `draw` is the `Painter::draw_posted` call, `turn` the whole frame (post,
  service, draw), in microseconds. Each frame is forced, so a still page is
  drawn every time.
- `wheel X Y DX DY` dispatches one wheel event at viewport CSS px X,Y with
  delta DX,DY.

The benchmark cards are the showcase's: `pnpm --filter @explorer/showcase
build` writes `packages/explorer-showcase/dist/benchmark/<id>.web.bundle`, one
per entry of `packages/explorer-showcase/benchmark/catalog.ts`. A measurement
at a 390x844 viewport and device-pixel ratio 2, the device pixels of the same
window on a Retina display, from the repository root:

```sh
printf 'frames 60\nshow memory steady\nquit\n' | cargo run --release -p bobcat-cli --example measure -- \
  -i "file://$PWD/packages/explorer-showcase/dist/benchmark/long-list.web.bundle" \
  --headless --viewport 390x844 --dpr 2
```

Timings are only meaningful from a `--release` build.

`crates/bobcat-cli/scripts/measure-cards.py` runs the example once per card,
one process each, with the fixed input `frames 60`, `show memory steady`,
`wheel 195 400 0 600`, `frames 30`, `show memory after-wheel`, `quit` and a
120 s limit per card, and prints one Markdown table row per card (heap and
footprint in MB, draw medians in µs, the first line of the card's standard
error). From the repository root, after a release build of the example and
the showcase build:

```sh
python3 crates/bobcat-cli/scripts/measure-cards.py [--binary PATH] [--cards DIR] [--viewport WxH] [--dpr RATIO] [CARD_ID ...]
```

`--startup` measures the headless startup and `--headed` (macOS) the
window's. The headless device-pixel ratio defaults to 2 in every mode. The
script copies the binary into a new empty temporary directory and runs it
from there: CoreText walks the executable's directory when its font registry
starts, and `target/release` holds many files. Each card gets one warm-up
run, which fills the disk code cache under `~/Library/Caches/bobcat` and is
discarded, then `--runs` runs (default 5), each a new process with
`-i CARD --viewport WxH` (`--startup` adds `--headless --dpr RATIO`). A run
waits for the end of startup, `first-frame` headless and
`first-contentful-paint` headed (or `first-paint` when none arrived
`--fcp-grace` seconds after it, default 5), waits `--settle` seconds
(default 2), then sends `show memory steady` and `quit`; a run that does not
reach the end of startup within `--timeout` seconds (default 30) is stopped
and noted. A locked screen shows no window, so `--headed` stops when `ioreg`
reports `CGSSessionScreenIsLocked` before a run. One row per card, medians
over the runs that reached the end of startup: startup (that reading less
`decode-start`, median and minimum, ms), headed also the same for
`first-paint`, the process CPU time (ms) and instructions (millions) between
`decode-start` and that reading, the footprint at that reading, at `steady`
and its peak up to `steady`, the heap at `steady` (MB), the runs that reached
the end of startup, and notes. `--json PATH` writes every reading, stage and
window line of every run, the warm-up included, with the one-minute load
average when it started.

```sh
python3 crates/bobcat-cli/scripts/measure-cards.py (--startup | --headed) [--runs N] [--settle S] [--timeout S] [--fcp-grace S] [--json PATH] [CARD_ID ...]
```

A window's first frame is presented only once the window is on screen. On
2026-12-10, in 144 runs with the window at the normal level while the machine
was in use (load average 14 to 55): in the 136 runs that presented, macOS
reported the window unoccluded a median 133 ms after `painter` (95 % within
148 ms) and the first compose began a median 7 ms after that; 7 runs' windows
were never reported unoccluded and presented nothing for 30 s (a warm-up
presented 46 ms after its window was reported unoccluded 25.7 s in); and 73
windows were covered again 0.05–4.9 s after showing. winit activates the app
when it launches and `set_visible` orders the window front;
`Window::focus_window` makes the same two calls (`activateIgnoringOtherApps`,
`makeKeyAndOrderFront`), and macOS 14 and later may decline the activation. A
measured run therefore creates its window at the floating level, above every
normal window whether or not the app was activated, and reports
`decode-start` only once macOS reports the window visible. No window is shown
while the screen is locked.

Measured on 2026-12-03 on an Apple-silicon Mac, release build, 390x844 at
device-pixel ratio 3, 24 cards, two runs:

- `heap_live` at `steady` was the same within 0.3 MB between the two runs on
  every card, and `footprint` within about 1.2 MB.
- The draw medians of `frames 60` in `bobcat` and in `measure` were the same
  within 2% on the four cards compared (complicated-text 5068 vs 5043 µs,
  colorful-view 987 vs 966, long-list 755 vs 763, image-animation 4778 vs
  4798): the counting allocator did not show in frame times.
- Frame times varied between runs: the still-frame draw median of the list
  cards came out at either about 0.77 ms or about 1.05 ms (long-list 763 then
  1080 µs; ten-thousand-long-list 788 then 1056 µs). A frame-time comparison
  therefore needs several runs per side; a heap comparison did not.
- The first run of a newly built binary reached `first-frame` on long-list
  after 1263 ms, against 73 ms in the runs after it. Discard the first run
  after a build.

## The `server` feature

Rust embedders can call `server::serve_with_native_modules(port, factory)`.
Embedders supplying external frames use `serve_with_view_factory` to build a
view-local resource fetcher and native modules sharing the frame producer. An optional per-view capture barrier finishes
pending host work while the view is pumped, before the final draw.
The capture thread calls the factory for each view and passes its modules to
`LynxGroup::create_lynx_view`. Only the factory crosses threads. The stock
`bobcat-server` uses `server::serve(port)`, which supplies an empty module list.

The `bobcat-server` HTTP screenshot **embedder** in the same crate, not runtime
infrastructure inside `bobcat-core`. It follows UI Judge's public capture
surface: `GET /health` and multipart `POST /screenshot/lynxml`,
`/screenshot/template`, `/screenshot/template/url`, `/screenshot/zip/upload`,
and `/screenshot/zip/url`. There is no JSON `/screenshot` route. All routes
require a safe `entry` path and route-specific `source`, `url`, or `file` part.
Viewports default to 800×600 at DPR 1, accept dimensions up to 8192 with at
most 2,621,440 pixels, and return JSON `{"url":"..."}` with
`Cache-Control: no-store` after uploading the BMP and original request parameters
to TOS as `{prefix}/{uuid}/screenshot.bmp` and `screenshot.json`. The server
requires `TOS_ACCESS_KEY`, `TOS_SECRET_KEY`, `TOS_BUCKET`, and `TOS_REGION` at
startup; optional endpoint, prefix, token, and internal V1 authentication settings
match UI Judge. Uploads run asynchronously after encoding, outside the capture
thread, with a 100-second deadline; upload failures return sanitized 502 errors.
Stored BMP output matches UI Judge's top-down 32-bit
BITMAPV4HEADER/BI_BITFIELDS layout, preserving alpha without a second white
composite. Multipart fields share a 10 MiB bound plus 64 KiB framing and a
10-second upload deadline; remote URLs are bounded to 8 KiB.
`/screenshot/template` and `/screenshot/lynxml` accept `screenshotSettleMs`
(default 16) and `timeoutMs` (default 60000); the other routes use 500 ms and
60000 ms and reject timing fields. JSON/query parameters, duplicate or unknown
fields, and snake_case aliases are rejected. `initData` and `globalProps` must
be objects; `.lynxml` entries reject `globalProps` even when empty. Non-empty
page-data objects remain explicit 422 errors: the server does not forward them
to its views yet, though `ViewSources` takes both as JSON text. See
`crates/bobcat-cli/SERVER.md` for examples.

Axum accepts HTTP requests concurrently, but a bounded FIFO of eight waiting
jobs feeds one dedicated capture thread — the embedder thread for each job. That
thread keeps a warm `LynxGroup` (sharing its `bobcat-main` thread, `bobcat-workers`
thread, both QuickJS runtimes built with `memory_limit: None` along with their
atoms, shapes, and GC heaps, and `StylePool`) and lazily initializes a
persistent `Painter` over `DrawTarget::Offscreen` beside it (retaining its GPU
device, rasterizer, and filter/vector texture caches), resizing the painter when
request dimensions change (`painter.resize`) and attaching it to each job's
fresh, non-`Send` `LynxView`; both stay on that thread, the view because it owns
the host's resource system and the painter because it owns the GPU target. It
settles on a plain frame interval, one frame per step (`painter.post_frame()`,
`view.pump()` on every wakeup until the view has serviced the post,
`painter.draw_posted(…)`), and returns its RGBA capture. An RAII session guard
detaches the painter (`painter.detach()`, clearing per-view frame, scroll,
gesture, image, and timing state) before dropping the view on every exit path;
healthy captures that saw no `WorkerEnded` retain the group and await
`LynxGroup::wait_idle()` (bounded by a 2 s drain timeout, guaranteeing zero live
views on `bobcat-main` and zero live worker realms on `bobcat-workers` so
`sharedObject` is cleared, without resetting QuickJS runtime heaps or GPU
caches) plus stale wakeup drain before the next job, while errors, timeouts, or
`WorkerEnded` discard the group and any `Render` or GPU failure discards the
broken painter so the next job rebuilds cleanly.
BMP encoding runs on Tokio's blocking pool after the view is gone, so it cannot
retain the view or hold the GPU lane. Queue saturation and an unavailable
worker are 503, input/render failures 422, encoding failures 500, and
capture/multipart upload timeouts 408. Of the engine's events, only one for which
`EngineEvent::is_fatal` holds fails a capture with 422: `StartupFailed` as a
start failure, `Panicked` as a script failure. A `ScriptRunError`, a BTS or
`Worker` realm's `WorkerThrew` or `WorkerEnded`, a listener or timer failure
and the realms' diagnostics are written to standard error and the page is
still captured. A capture-thread panic makes `/health` unavailable and
initiates graceful server shutdown.

Remote template/ZIP downloads follow UI Judge's public HTTP(S), no-credentials,
no-redirect policy, pin DNS results, and enforce 10 MiB/10-second bounds. XML
bytes and downloaded templates enter `PageSource`; archives use the shared
`ZipSource`, registering members at `zip:///` URLs in each job's resource
system without filesystem extraction. ZIP validation errors are 400;
unsupported source/rendering errors remain 422. Binary page inputs require a
`root` module; native `.lynx.bundle` files are not supported. It listens on all
IPv4 and IPv6 interfaces and has no auth, TLS, or CORS. Captures still require
trusted JavaScript: reusing a `LynxGroup` on the capture thread (even after
draining per-view realms with `wait_idle`) does not provide UI Judge's process
isolation, and page subresources use the ordinary resource transport.
`timeoutMs` cannot preempt synchronous QuickJS execution, GPU driver calls, or
synchronous view teardown. Source fetching, HTTP policy, BMP encoding,
queueing, and server lifecycle stay outside core.

`crates/bobcat-source/tests/web_core_e2e.rs` boots that corpus without this
server — the cards reach their own bitmaps and fonts through `file:` URLs the
build bakes in — and holds each card to a rendering **someone read the case
for and judged right**. Every card is in one of two lists: `verified.rs`, whose
cards have a golden beside the test, and `pending.rs`, whose cards have a
reason instead and deliberately no golden, because a picture of an unjudged
rendering reads as a decision. Two invariants keep that honest:
`no_pending_case_has_a_golden` and `unlisted_cases_are_an_error`. Comparing
against web-core's own screenshots was tried and dropped: the two stacks
rasterize text differently and several cases are about behaviour an image only
indirectly shows, so a pixel distance to chromium answers a question nobody
asked. Accepting a rendering is `PRIME_RADIANT_UPDATE_SNAPSHOTS=1` on one test,
after the reading, in the same change that moves the card to `verified!`.

A first screen is not the whole of most cases, so `web_core_e2e/driven.rs`
restates, per card, what upstream's Playwright spec drives — a tap, a drag or
a wheel turn at a viewport point, `updateData`, `updateGlobalProps`, `reload`,
`sendGlobalEvent`, a wait for a console line, a fresh start where upstream
opens one card in several tests — and the suite pins one more
golden per frame of that script (`<case>.<label>.png`). A script is not a
verdict: a pending card may carry one and still has no golden. The harness
boots every card the way upstream's shell does
(`web-core-e2e/shell-project/index.ts`: page data, the two native modules,
`/dist/` and `/resources/`), and a card that renders wrong is checked against
that file before the engine is blamed — four separate omissions there each
made a family of cards test nothing until they were found.
