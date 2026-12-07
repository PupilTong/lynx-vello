# crates/bobcat-resources

Part of the agent guide; the root [AGENTS.md](../../AGENTS.md) holds the
mission, the standards and dependency policies, the workspace map, the
toolchain and testing. Read this file before reading or changing code under
`crates/bobcat-resources`. Paths in backticks are relative to the repository root.

The cross-platform reference resource system: one `ResourceFetcher` for macOS,
Linux and the browser, which every shipped embedder uses. It is the worked
example of what the protocol expects, not part of the protocol. The policy it
applies is `vant`'s; what is here is the orchestration — `Resources<P:
vant::Platform>`, `ViewResources<P>`, the job executor, the image and source
pipelines, the video store, the background install holds, the view's network
connections — and the native reference adapters: `NativePlatform`
(`NativeFetch` over libcurl and `file:`, `NativeSockets` over tokio and
`rustls`, `FsStore` over a cache directory and
another over its `code` subdirectory, `NativeDecoder` over ImageIO/gdk-pixbuf,
`NativeMedia`: `AvMedia` over AVFoundation on macOS, `vant::media::NoMedia`
on Linux).
The crate has no browser platform: it compiles for wasm32 as orchestration
alone (local tasks through `wasm-bindgen-futures`, the `Date` clock through
`js-sys`), and the browser's `Platform` is `bobcat-wasm`'s
(`crates/bobcat-wasm/AGENTS.md`, "The browser platform"). Natively `Resources::new`
builds `DefaultPlatform` (`NativePlatform`) with no persistent store, and
`Resources<P>` defaults `P` to it; on wasm32 there is no default and no
`Resources::new`, so an embedder names its platform. An embedder with a disk
cache, its own HTTP stack or its own storage builds a `Platform` and passes
it to `Resources::with_platform`. Five things live here and nowhere else in
the workspace.

**Transports**: contents the embedder registers under any URL, kept in a
`vant::registry::Registry<PreparsedStyleSheet, ModuleBytecode>` per scope
(`Resources::register`, `register_text`, `register_style_sheet` and
`register_module_bytecode`, which are also its
`vant::registry::Register` implementation and add the stylesheet-cache
invalidation a registration change needs, or a `ContainerInstaller`'s
own `Registrar` for the sections of a container it recognized in a plain
`SourceRequest::Fetch`'s bytes — a decoded bundle's scripts registered as
`Registered::Text(Arc<str>)`, named sheets
and `StyleInfo` sheet, a browser-fetched script's bytes, a test's PNG), `data:`
URLs, `file:` URLs natively, and `http(s)` through the platform's own client:
libcurl loaded at runtime with `libloading` on macOS and Linux (no build-time
link, no bundled HTTP stack; a host without it gets a precise `Unavailable`;
`transport/curl.rs` pools up to 8 `curl_easy_reset` easy handles in LIFO order
for sequential reuse — concurrent bursts beyond 8 allocate fresh handles and
clean up excess handles on completion — and sets `CURLOPT_MAXCONNECTS = 2` so
at most 16 idle sockets are retained across the pool while preserving live
keep-alive connections, TLS sessions, and DNS entries across requests), and
the Render Worker's `fetch` in the browser.

**Connections** (`src/connections.rs`, `ResourceFetcher::connection`): each
`ViewResources` owns a table from `bobcat_core::network::ConnectionId` to
what keeps one connection running, the platform's `Socket` or the sender
whose drop ends an event stream's task. Only `connection` touches it, on the
embedder's thread: an open inserts, `Release` removes and so drops the socket
(no closing handshake) or ends the task, `SendSocket`/`CloseSocket` and
`Release` for an id not in it are ignored, and dropping the view's fetcher
drops every connection. `Sockets::open` is called inside the executor's
runtime context natively (`Resources::open_socket`), so a native adapter may
`tokio::spawn`, after the system's user agent and request timeout are set
on the request; the system keeps its `Parts::sockets` beside `media`, shared
by every scope. An event stream is one task (`Resources::spawn`) generic
over the platform's `Fetch`: HTML §9.2's loop over `vant::event_stream`
with the `HttpSettings` the system was built with; a refused response
(`judge`) and a futile failure (`InvalidUrl`, `InvalidRequest`,
`UnsupportedScheme`, `UnsupportedOperation`, `Unavailable` during `Open`)
fail it, any other network error and the end of the body reestablish it
after the parser's reconnection time with no backoff (tokio's timer
natively, `executor::sleep` in the browser). Its tests run the loop over a
scripted `Fetch` (`connections/tests.rs`); `tests/connections.rs` runs a
card's background script through a `ViewResources` against a
`tokio-tungstenite` server and a raw HTTP event-stream server on
`127.0.0.1`, with the harness `tests/support/mod.rs` shares with
`tests/source_startup.rs`, and needs the platform's libcurl as the
transport's own tests do.

**The native WebSocket client and streaming GET** (`transport/socket.rs`,
`transport/native.rs`, `transport/curl.rs`): `NativeSockets` is
`NativePlatform`'s `Sockets`, one task per connection on the executor's
runtime (built with `enable_io` for it): tokio's TCP stream, TLS for `wss:`
through `rustls` with the `aws-lc-rs` provider named explicitly (never the
process default) and the OS trust store (`rustls-platform-verifier`), one
`ClientConfig` per process, then `tokio-tungstenite`'s handshake and framing
(its `connect` and TLS features are off). `Resources::open_socket` sets the
system's `HttpSettings` `user_agent` and `timeout` on the `SocketRequest`
(`with_transport`); the client sends that `User-Agent` when it is not empty
and bounds the TCP connect, TLS and handshake together by that timeout. No
`Origin` or cookie header is sent, and any answer other than 101 fails the
connection. After `close` the client waits at most 60 s for the server's
Close frame; once a Close frame has been received it waits at most 2 s for
the server to close the connection and then drops it (Chromium's
`kClosingHandshakeTimeoutSeconds` and
`kUnderlyingConnectionCloseTimeoutSeconds`). Its tests run
against `tokio_tungstenite::accept_hdr_async` servers on `127.0.0.1`.
`NativeFetch::open_stream` runs one libcurl transfer per stream on a
`bobcat-event-stream` thread of its own (not the blocking pool, whose
bounded threads a long-lived stream would hold), using its own unpooled easy
handle (`curl_easy_cleanup` on completion or abort, never returned to the
`get` pool): the head is handed over at
the end of the final response's header block, each body chunk through a
bounded channel (`blocking_send`), with no total timeout and no body limit;
the progress callback ends the transfer within about a second of the
reader's drop, and when no head arrived within `Request::timeout`. The
AWS-LC C code reaches the link through `rustls`; `bobcat-cli`'s `reqwest`
already brought the same `rustls`, `aws-lc-rs` and verifier versions.

**Background installs**: `Resources::register_in_background(container,
install)` runs `install` with a `Registrar` off the embedder's thread (the
blocking pool natively, a local task in the browser) and holds every source
request for a URL whose path is the container's or under it until it has run;
a held load is then answered from the registry, a pre-parsed sheet or module
bytecode directly, or fails with the install's message, which is also noted.

**Module bytecode and registered text** (`bobcat_core::ModuleBytecode` and
`Registered::Text { text: Arc<str>, .. }`): bytecode is
registered with `register_module_bytecode` and answers a
`SourceRequest::Module` for its URL — an entry, an import, a worker script, a
synchronous load — with `LoadedSource::ModuleBytecode { module, url }` and no
fetch (`sources.rs`, `registered_answer`, which also answers a pre-parsed
sheet and `Registered::Text`). When no background install holds the URL, a
`Registered::Text` module request answers `LoadedSource::Module` directly
from its `Arc<str>` with no copy, no `fetch_job`, and no `preprocess` —
synchronously unless `CodeCache::plan_preload` (which takes the index mutex
synchronously to refresh `last_used` for resident entries and returns `None` when
no disk read or touch is due) returns preload work to run off the embedder's
thread without re-hashing; a `Registered::Text` stylesheet request similarly
answers `StyleSheetSource::Text` without fetching, while plain
`Fetch`/`Font`/local reads borrow its UTF-8 bytes as zero-copy `Bytes` via
`vant::registry::text_bytes`. `Registered::Text` skips `vant::preprocess`
U+FEFF BOM stripping (ECMAScript treats U+FEFF as whitespace so scripts are
unaffected; an XML `<style>` starting with U+FEFF reaches the CSS parser as
registered). Any other request for a
`ModuleBytecode` URL fails in the transport with `UnsupportedOperation`
("registered as module bytecode"), as one for a URL registered as a pre-parsed
sheet does. Neither this crate nor the engine checks bytecode bytes: the
embedder vouched for them when it made the value
(`ModuleBytecode::from_framed` is `unsafe`), and a response is never read as
bytecode. The registered URL should be the module name compiled into the
bytes, since a realm refuses a module whose inner name differs from the URL it
requested. The running
installs are `Installs` (`registry.rs`), kept beside the registry in the
scope's `Transports` because they wait on a tokio `watch` channel, and
resolution accepts a held URL whatever its scheme. `Resources` implements
`vant::registry::RegisterInBackground` with this method, which is how
`bobcat-source`'s `DeferredPage` reaches it.

**The `FetchIndex`**: the base URL relative stylesheet, fetch and image URLs
resolve against by URL rules (a font URL arrives absolute, and so does every
script URL: an entry or a synchronous load, which is how a lazy container's
section is loaded, resolved against the view's `ViewSources::base_url`, which
this must therefore equal; a worker script against `__Card__` — a container
page's container URL, otherwise the entry's response URL; an import against
its importer's), and the
map of URLs a plain `SourceRequest::Fetch` has **completed successfully** for
alongside each recorded payload size (`Option<u64>`), written after the
container installer ran. It is behind an `Arc` of its own rather than inside
the shared state, because `ViewResources::fetch_probe()` hands a reader of it
to `bobcat-main` and `bobcat-workers` while everything else here stays on the
embedder's thread — on wasm32 the shared handle is an `Rc`, and two mutexes
and a map of URLs are `Send + Sync` on every target. A new scope gets a fresh
one, like the fresh registry beside it; a failed fetch and a failed install are
never in it. Concurrent in-flight `SourceRequest::Fetch` requests for the same
resolved URL within a scope are coalesced in `Shared::in_flight_fetches`
(`sources::InFlightFetches`, a `Mutex<FxHashMap<Url, PendingFetch>>` tracking
waiters directly through each caller's `Destination` —
`Destination::Request(SourceCompletion)` on the runtime path — with an `Arc<()>`
generation token and no intermediate `watch` task): they share one transport
fetch and one `install_container` run, prune cancelled destinations
(`SourceCompletion::is_cancelled`) before transport and before
`install_container`, update `FetchIndex` before taking and completing waiters
outside the `InFlightFetches` mutex, give `Some(received)` and `Some(installed)`
only to the `timed: true` initiating request (joined and late `AlreadyFetched`
`timed: true` callers receive `size_bytes` with `received: None, installed:
None`), and remove the in-flight entry on settlement, failure, or full
cancellation so transient errors can be retried and late requests arriving after
completion answer directly from `FetchIndex`.

**A MIME-keyed preprocessing pipeline**: every payload is sniffed under the
context it is loaded as (`mime::SniffContext`, after WHATWG mimesniff's
context-specific sniffing: `images.rs` passes `Image`, where image magic beats
the label; `preprocess_fetched` passes `Other`, where a specific label is
trusted and image magic is read only for an unlabelled or placeholder-labelled
payload; in both a label beats a byte scan and a BOM names a charset), classified,
and treated by class — text transcoded to UTF-8 with its BOM removed so the
engine's strict validation sees what a browser's decoder would have produced,
JSON validated, images container-sniffed and header-probed for their intrinsic
size without decoding a pixel, the rest passed through.

**Tiered caching, applied from `vant`**: decoded bitmaps in the scope's
`ImageResidency` (`terminus::link::ImageResidency`, the engine's store type
over `vant::image::residency::Residency`) under a byte budget with every
view's working set pinned against eviction — a `ViewResources` carries its
`ViewKey` and releases its set when it drops; a bitmap whose upload a
painter's rasterizer holds leaves the tier when the painter says so
(`FrameImages::release`), is described by its descriptor from then on, and is
decoded again, off the painter's thread, only when a frame wants it
(`FrameImages::want`) because the rasterizer does not hold it either
— and fetched bytes in `vant::byte_cache::ByteCache`
over the platform's `Store` (`FsStore`: `<fnv64>.bin` beside `<fnv64>.json`
holding the key, length, last use and the HTTP record, temp-and-rename
writes, strays and broken halves swept at open, and `quota` returning `None`
without walking the directory so opening a tier performs a single `scan`) with RFC 9111 freshness,
`ETag`/`Last-Modified` revalidation, and the fetch cache modes mapped from
`CachePolicy`. A `Fetch` whose `owns_http_cache` is true — the browser's —
gets no byte tier in front of it; its HTTP cache plays that role, and
nothing it holds can be read back synchronously, so the image pipeline keeps
the encoded bytes of what it cannot restore. Stylesheet responses, including
pending loads and terminal (`RetryAdvice::Never`) failures, are shared by
resolved URL within a resource scope; retryable (`!RetryAdvice::Never`)
failures satisfy any joined waiters on that attempt and are replaced on the next
lookup. Preload hints populate that same cache; registration changes
invalidate the affected URLs. In-flight plain fetches
(`SourceRequest::Fetch`) are likewise coalesced per resolved URL within a scope
until they settle.

**The code cache's Store side.** The engine reads and fills the process-wide
`vant::artifact::Artifacts` (`crates/bobcat-core/docs/realm-boot.md`, "The code cache"); this
crate puts persistence behind it when the platform's `Parts::artifacts` is
present, in a `CodeCache` shared by every scope of one system that drives a
`vant::artifact::ArtifactCache` over a `Store` or a
`vant::artifact::AsyncArtifactCache` over an `AsyncStore`. Two things happen.
A script is **preloaded** before it is delivered: every stored variant of
exactly that text is admitted to the memory tier, so the realm's synchronous
lookup hits; a text under `bobcat_core::MIN_CACHED_SOURCE_BYTES` is not
hashed. Over a `Store`, `sources::prepare` does it on the pool thread that
prepared the text; over an `AsyncStore`, the load's task awaits it after
`prepare` answered and before the completion is delivered, natively and in
the browser. `ResourceFetcher::service_images` **flushes** once per embedder
turn: when the tier has artifacts queued and no flush is in flight (one
atomic load otherwise), over a `Store` one blocking-pool job natively —
inline in the browser — writes them, and the last scope's drop writes what is
still queued; over an `AsyncStore` the flush is a task (the executor
natively, `spawn_local` in the browser) and nothing is written on drop, so
what was compiled after the last serviced turn is compiled again next time.
An `AsyncStore` is opened by a task started with the system; the first
preload or flush awaits that open. Natively the
Store is an `FsStore` at `<DiskCacheConfig::dir>/code` under
`DiskCacheConfig::code_budget_bytes` (64 MiB at the default location); it
opens and fails separately from the byte tier, each failure a note, and
`FsStore::scan` leaves directories alone so the outer Store never sweeps the
inner one. A system with no disk cache — `Resources::new` — has no Store, and
its realms still share bytecode through the memory tier for the life of the
process. Several systems or processes over one directory are safe: entries
are content-addressed and each file is written by temp-and-rename. A body
lands before its record, so another Store's scan that runs between the two
sweeps the entry as a broken half; that costs one later recompile and nothing
else, because the index is a hint and every hit is verified.

**Platform image decoding** (raster images; SVG is parsed, below): no codec
is compiled in — `ImageIO` on macOS
(`CGImageSourceCreateThumbnailAtIndex` with a maximum pixel size, so a photo
shown small is decoded small), gdk-pixbuf on Linux (loaded at runtime;
`gdk_pixbuf_loader_set_size` from the header probe), and the Render Worker's
own `createImageBitmap` and WebCodecs `ImageDecoder` in the browser
(`bobcat-wasm`'s `platform::decode`), each asked to downsample during decode.
A decoder may answer frames of its own type instead of CPU pixels
(`vant::ImageDecoder::Frame`; `FrameOf<P>` names it for a platform `P`): the
browser's are `ImageBitmap`s. Everything in this crate that holds a decoded
image — the residency (`ImageResidency<FrameOf<P>>`), the animation store,
the completions, the `Id` pictures' slots — holds a `PictureFrame` of either
kind, and `ViewResources<P>`'s `FrameImages::PlatformFrame` is `FrameOf<P>`,
which the painter has write itself into a texture
(`bobcat_core::FrameWriter`). A platform frame is held until the painter
releases it, as CPU pixels are, and its bytes are counted from its size.
Natively the frame type is `Infallible` and nothing changes. Natively a load
is one task on the crate's own `current_thread` tokio runtime, built by
`Resources::new` and moved to a `bobcat-resources-driver` thread that drives
and shuts it down; its blocking pool (`max_blocking_threads = worker_threads`)
runs the transport read, the preprocessing and the decode, and a `Semaphore`
sized by `decode_parallelism` is acquired *before* a decode closure is
submitted, so a decode that has to wait holds no pool thread. A panic inside a
closure becomes that image's or source's reported failure. In the browser a
load is a local task instead. Either way completions are delivered through the
wakeup the embedder supplies and applied in the next `LynxView::pump` through
`service_images`.

**SVG documents are parsed here, in the decode's place**, on every target
(`docs/svg-lynx-component-design.md`, revision 4.1): once preprocessing
settles `ImageFormat::Svg`, the load runs the engine's parser
(`ImageEvent::parse_document`) through `images::parse_job`: natively under a
decode permit in a blocking closure of its own, in the browser inline in the
load's local task on the Render Worker, whose executor has no permits; the
platform decoder and the browser's `createImageBitmap` never see an
SVG. It completes as `Completion::ParsedDocument` and servicing reports it
through `ImageReports::parsed_document`; a document that does not parse is
an ordinary `Completion::Failed` with a note. `ViewResources::request_document`
(`images::request_document`) takes the markup of an `<svg content>` under the
synthetic `svg-content:` source the engine named and runs the same parse with
no resolution, transport or preprocessing; its completion
(`Completion::RequestedDocument`) is routed to the view that asked through
the residency's in-flight list of document requests. **Documents are parsed and
reported, never retained** (owner ruling 2026-10-11): the engine owns the
scene it encodes. A document request files no entry before, during or after
its parse, so two requests for one source are two parses and two reports
and `knows_image` stays false; a fetched document leaves only the
residency's parsed marker, so the URL stays known while a later request fetches
and parses it again. `is_resident` is false, `read` answers `None` (so the
memory tier, refinement and restore never see a document), and
`memory_used_bytes` counts no document. An image load sniffs in
`SniffContext::Image`, where SVG text labelled with a specific non-SVG type
such as `text/plain` is trusted as that type and is not an image
(`mime::sniff`).

`images.rs` is the pipeline's IO alone: what a request, a describe or a want
means is the residency's answer, every report is sent by `ImageResidency`, and
this module starts the load, the refinement or the restore it is told to and
feeds the completion back.

The frame describes each image at the size it draws it, and nothing it asks
blocks: a resident bitmap far larger than its draw is re-decoded at the drawn
size in the background and replaced; one drawn larger than it was decoded is
refined back up while the image has more to give; and one that was evicted and
whose upload the rasterizer does not hold either draws nothing, is wanted
(`FrameImages::want`), and is restored from the retained bytes or the disk
tier as a refinement job — off the embedder's thread, under a decode permit —
whose completion wakes the host, so the next adoption draws it with no commit.
A restore that fails leaves the source with nothing to draw and is not
retried. The store answers URL pictures only (`PictureKey::Url`): every
generation it answers is zero, it has no `PictureKey::Id` picture and so no
frame to take, and it hands the residency the URLs of the drawn set it is told
(`FrameImages::retain`). The browser's decode is a local task on the Render
Worker awaiting the browser's own promises; nothing waits on it. See
`docs/picture-source-design.md`.

Shape: `Resources` is the shared system (registry, caches, executor, decoder;
cheaply cloned, bound to the embedder's thread) and the only holder of the
executor, so the runtime shuts down — without waiting for work already picked
up — when the last clone of the last scope drops on that thread.
`Resources::builder` yields the per-view `ViewResources` that
`LynxGroup::create_lynx_view` takes, carrying that view's `ImageReports`.

**Animated images** (`animation.rs`, `docs/picture-source-design.md`
"Animated images"): a load of a container that may animate asks the decoder
for its frames (`ImageDecoder::frames_blocking`) inside the decode's closure,
under its permit; one with more than one frame keeps its encoded bytes and
gets a playhead under `vant`'s `PlayPolicy::stated`, one per URL per scope,
shared by every draw in every view. `describe` advances it and answers the
frame it is on (frame 0 is the residency's bitmap; frame *i* is decoded by
index at frame 0's decoded size, one decode in flight per source, under a
decode permit) at the playhead's step count as its generation, with the
instant the next frame is due as `next_change`. A describe is a draw; a
playhead stops when no view's `retain` set includes its URL and continues
from the same frame when one does again. While drawn a URL holds the frame
shown and the two after it (`AHEAD`), drops a frame passed, and drops the
frame shown on `release`; an animation of at most three frames keeps all of
them while drawn; held frames count in `memory_used_bytes`, not against the
bitmap budget. While a playhead runs the store arms a timer for its next
frame on its own executor — tokio's timer natively (the runtime is built
with `enable_time`), the Render Worker's `setTimeout` in the browser
(`executor::sleep`) — which completes as `Completion::Due` and wakes the
host; a frame due before it is decoded arms no timer, and its decode's
completion wakes the host. A frame decode that fails stops the playhead and
is noted. `ImageIO` answers every frame, from a source kept open per playing
animation (`decode/imageio.rs`, `Opened`: at most sixteen entries and 16 MiB
encoded bytes, keyed on the `Bytes` allocation, backed by zero-copy
`CFDataCreateWithBytesNoCopy` with a custom `CFAllocator` whose `deallocate`
callback drops a `Box<Bytes>` clone when CoreFoundation's retain count hits
zero; `decode` skips `Opened` and copies `&[u8]` with `CFDataCreate`, while
`decode_and_frames` decodes zero-copy from `Bytes` and seeds `Opened` only for
animated containers so `frames` and `decode_frame` share one `CGImageSource`,
and closed by `ImageDecoder::forget_frames` when the store's playhead stops), because a GIF
frame decoded from a fresh source costs time in proportion to its index; the browser's `ImageDecoder` keeps one open per
animation the same way (`bobcat-wasm`), and decodes every frame once when
asked for the frames, since `WebCodecs` states a frame's duration only on the
decoded frame. gdk-pixbuf answers one frame, explicitly, and so does a
browser without `ImageDecoder`. The fixtures in
`tests/fixtures/animated/` are written by `tests/animated_fixtures.rs`, which
checks them byte for byte; the store's tests (`animation_tests.rs`) run over a
test platform whose decoder reads APNG with the `png` crate and a test clock
(`Shared::set_clock_hook`), and include a golden through a presenting painter
(`tests/screenshots/animated/`).

**`Id` pictures playing a URL** (`animation.rs`, `images::playback`): a
`ResourceFetcher::request_playback` of a view's (`PlaybackRequest::Play`, one
of the four `Control`s, `End`) gives a picture a playhead of its own under the
policy asked for, beside the URL's shared one, over the same frames, which are
decoded once while any drawn playhead's window includes them. `describe` of
the `Id` advances its playhead and publishes the frame it then shows into the
picture's `PictureSlot` once per change (frame 0 from the residency, restored
when absent), which `take_frame` hands the painter; `retain` runs it while a
view's drawn set names the `Id`, and pins the URL's first frame in the
residency meanwhile. Each loop it completes is reported to the asking view's
`ImageReports::playback` (`LoopComplete`, then `FinalLoopComplete` after the
last of a finite count), and a report, a publish or a control wakes the host.
`End`, and the drop of the view that asked, release the picture's playhead
and slot. A source this store does not animate plays nothing. The load
reports a source with more than one frame through `loaded_animated`, so the
document's `ImageStatus::Bitmap` says it animates.

**Videos** (`src/media/`, `docs/picture-source-design.md` "Video"): a
`PlaybackRequest::Open` of a view's opens the `Id` picture with the
platform's player (`Platform::Media`, a `vant::media::Media<FrameOf<P>>`,
kept in `Shared` and shared by every scope; the pictures are each scope's
`MediaPictures`, beside `ImageState`). The source resolves as an image's
does; one the player reads itself (`Media::reads`) is handed over as a URL,
anything else, registered resources and `data:` URLs included, is fetched on
the blocking pool (a local task in the browser) and handed over as its bytes,
the open completing as `Completion::MediaSource`; commands made meanwhile are
sent once it is open. Each picture has a `Sink` (`media/mod.rs`, the
`MediaSink` handed to the player): the player gives it each frame on its own
thread; it keeps the newest and publishes it into the picture's slot while
the picture is drawn, waking the host when the slot owes a wake, and keeps
the player's events for `service_images`, which reports them to the view
that opened the picture as `PlaybackReport::Media`. A describe is a draw;
`retain` says whether any view draws it; `want` publishes the newest frame
again. An undrawn video keeps playing and publishes nothing; the macOS
player converts none of its frames then but the one it stops on. An open that
fails at once is reported in the same turn, and a `play` of a failed picture
reports the failure again. `PlaybackRequest::End`, and the drop of the
view, close the player. The macOS player (`media/avfoundation.rs`) is
`AVAssetReader` (BGRA video output, linear PCM audio output) on a
`bobcat-video` thread per video, timed by an `AVSampleBufferRenderSynchronizer`
that an `AVSampleBufferAudioRenderer` drives when the video has audio; it
reads `file:` URLs itself and stages `MediaSource::Bytes` by assigning a
temporary path under an RAII guard on open (no caller-thread disk IO) and
creating (`create_new`) and writing the bytes on `bobcat-video`, reporting any
staging write failure asynchronously as `MediaEvent::Failed` and unlinking any
created file when the worker exits. `AVPlayer` is not
used because it advances only while the process's main run loop runs. It is
reached through `objc2`'s `msg_send!`, macOS only, already in the tree
through wgpu's Metal backend; `debug_assertions` builds check every
message's argument and return encodings. Its tests play
`tests/fixtures/video/rgb.mp4` (the README there has the command that made
it); the store's run over a test player (`media/tests.rs`).

Recorded limits: an animated image animates only where the platform decoder
decodes frames by index (macOS, and browsers with `ImageDecoder`); no `region-to-decode`, no `blur-radius` post-processing, and none of the
`<image>` element surface past `src` — the pipeline serves whatever source
string the paint walk names, today `url(…)` layers and the source an
`<image>` presents through `Document::set_picture`. The macOS
decoder is type-checked against the Apple target but exercised only where
ImageIO exists; the Linux decoder and libcurl transport are tested for real
against the system libraries, and the browser path is linted for wasm32 and
exercised only in a browser, by `bobcat-wasm`'s local render check
(`crates/bobcat-wasm/scripts/render-check.ts`).
