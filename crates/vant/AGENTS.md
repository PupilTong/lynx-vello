# crates/vant

Part of the agent guide; the root [AGENTS.md](../../AGENTS.md) holds the
mission, the standards and dependency policies, the workspace map, the
toolchain and testing. Read this file before reading or changing code under
`crates/vant`. Paths in backticks are relative to the repository root.

The resource policy every embedder shares, below `terminus` (design:
`docs/resource-cache-design.md`). It names no DOM, style, runtime or platform
type and depends only on `bytes`, `http`, `url`, `serde_json`, `thiserror`,
`rustc-hash` and `vello_common` (for `peniko::ImageData`). What lives here:

- **The embedder capability traits**, modelled on the web platform's Fetch and
  Cache APIs: `Fetch` (a transport: `fetch_blocking` answering `None` where the
  host cannot block, async `fetch`, `owns_http_cache`, `map_file`), `Store`
  (synchronous persistent bytes with `Meta`, `estimate`, `quota`, `touch`,
  `volatility` — `Durable`, `PurgedWhenIdle`, `EvictableAnytime` — and `map_body`),
  `AsyncStore` (the subset of `Store` the artifact tier uses, modelled on the
  web Cache API, every call but `volatility` a future that is `MaybeSend`),
  `ImageDecoder`, `media::Media` and `socket::Sockets` (below), and
  `Platform`, the bundle an embedder hands over: `into_parts` answers
  `PartsOf<Self>`, `Parts { fetch, decoder, media, sockets, bytes, artifacts }`
  (`sockets` defaults to `NoSockets` like `media` to `NoMedia`), the last two
  each an optional `Tier {
  store, budget }` — the HTTP byte tier's
  `Store`, and the derived-artifact tier's `ArtifactStore::Blocking(Store)` or
  `ArtifactStore::Async(AsyncStore)`, separate namespaces. Capabilities are
  traits with associated types, never `dyn`; `Threaded` is the cfg'd marker
  that requires `Send + Sync` natively and nothing on wasm32, and `MaybeSend`
  the one that requires `Send` natively and nothing on wasm32. `NoStore` is
  the `Store` and the `AsyncStore` of a host without one.
- **The media capability** (`media.rs`): `Media<F>`, a platform's video
  player, generic over the decoder's frame type (`Platform::Media:
  Media<<Self::Decoder as ImageDecoder>::Frame>`): `reads(url)` says whether
  `open` is handed a URL (`MediaSource::Url`) or the bytes the caller fetched
  (`MediaSource::Bytes`; `http` and `https` by default), and
  `open(source, MediaSettings { looping, muted }, sink)` answers a
  `MediaPlayer` (`play`, `pause`, `set_loop`, `set_muted`, `command` for a
  `MediaCommand`; dropping it closes the video). The player hands a
  `MediaSink<F>` (`Threaded`) each new frame as a `PictureFrame<F>` with its
  `ImageDescriptor`, asks it `wants_frames`, and reports `MediaEvent`s:
  `FirstFrame { width, height, duration }`, `Ended`, `Failed(MediaError)`
  with a `MediaErrorKind` (`Source`, `Playback`, `Unsupported`). `NoMedia`
  is the player of a platform with none: every open fails with
  `Unsupported` (`NO_MEDIA_MESSAGE`), and it reads every URL so nothing is
  fetched for it. The policy of what an element does with these is not
  here.
- **The streaming GET** (`platform.rs`): `Fetch::open_stream(request)`
  answers a `ResponseHead { url, status, headers }` and the transport's
  `Fetch::Stream`, a `ByteStream` whose `chunk()` future answers the next
  body bytes, `None` at the end of the body, or a `Failure`; dropping the
  stream aborts the transfer. The future resolves when the header block of
  the final response has been received, redirects followed up to
  `Request::max_redirects`, before any body byte; `Request::timeout` bounds
  the time to that head and not the body, and `Request::max_body` does not
  apply. A transport without streaming names `NoStream` (uninhabited) and
  keeps the default `open_stream`, which fails with `UnsupportedOperation`
  during `Open`. Every future is `MaybeSend`. `Request::include_credentials`
  is the Fetch standard's credentials mode "include" (an `EventSource` built
  with `withCredentials`; `false` everywhere else): the browser's transport
  maps it to `RequestCredentials::Include`, and the native one, whose
  libcurl keeps no cookie store, ignores it.
- **The WebSocket capability** (`socket.rs`, WHATWG WebSockets Standard):
  `Sockets` (`Threaded`) opens a `SocketRequest` with a `SocketSink` and
  answers its `Socket` at once (`send(SocketMessage)`, `close(code,
  reason)`, which starts the closing handshake; dropping it ends the
  connection without one). The sink (`MaybeSend`) is told `opened(protocol,
  extensions)`, each `message(SocketMessage::Text | Binary)`, `sent(bytes)`
  when bytes of an earlier send reached the network (what lowers
  `bufferedAmount`), and once `closed(SocketClose { code, reason, was_clean
  })`, which consumes it. `SocketRequest::new(url, base, protocols)` is the
  constructor's steps that need no network: parse against the base, `http`
  to `ws` and `https` to `wss`, any other scheme, a non-null fragment, a
  protocol that is not an RFC 7230 token (`mime::is_token`) or that repeats
  (case-sensitive) refused with a `SocketRequestError`, each a `SyntaxError`
  for the caller to raise. The request also carries what the connection is
  made with, as `Request` does for HTTP: `user_agent()` (empty sends none)
  and `timeout()`, the bound on the TCP connect, TLS and the handshake
  together (`DEFAULT_CONNECT_TIMEOUT`, 30 s), both set by
  `with_transport(user_agent, timeout)`; a browser adapter ignores them.
  `SocketClose::ABNORMAL_CODE` (1006) and `SocketClose::NO_STATUS_CODE`
  (1005, a Close frame with no code) are the close codes an adapter
  reports itself. `validate_close(code, reason)` is the argument
  check of `close()`: `CloseError::InvalidCode` (`InvalidAccessError`)
  unless the code is 1000 or in 3000..=4999, `CloseError::ReasonTooLong`
  (`SyntaxError`) past 123 UTF-8 bytes. `NoSockets` is the capability of a
  platform with none: every open calls `closed(SocketClose::abnormal())`
  (1006, no reason, not clean) at once and answers a `NoSocket` that does
  nothing. The `WebSocket` object and its states are not here. `open` is
  called on the embedder's thread by `bobcat-resources`' connection table
  (`ResourceFetcher::connection`), natively inside its executor's tokio
  runtime context, so a native adapter may `tokio::spawn` from it; the
  answered `Socket` stays on that thread.
- **The `EventSource` processing model** (`event_stream`, HTML Standard
  §9.2), here because the crate already holds the Fetch-side WHATWG
  algorithms (`data_url`, `mime`). Pure and synchronous, reading no clock:
  `request(url, last_event_id, timeout, max_redirects, user_agent,
  with_credentials)` builds a connection's `Request` (`Accept:
  text/event-stream`, `CachePolicy::NoStore`, `include_credentials` from
  `withCredentials`,
  `Last-Event-ID` when the ID is non-empty and a valid header value);
  `judge(&ResponseHead)` answers `Verdict::Open` for status 200 with a
  `Content-Type` of essence `text/event-stream` and `Verdict::Fail` (no
  reconnection) otherwise; `Parser::feed(bytes, &mut events)` interprets the
  body in chunks split anywhere (UTF-8 with U+FFFD for invalid sequences, one
  leading BOM per stream dropped, CRLF/LF/CR lines, the `data`, `event`, `id`
  and `retry` fields and dispatch at an empty line exactly as §9.2.6 says,
  an unterminated last event discarded) into `Event { kind, data,
  last_event_id }`. `last_event_id()` and `reconnection_time()`
  (`DEFAULT_RECONNECTION_TIME` 3 s, as in Chromium and WebKit, set by
  `retry`) survive `reconnected()`, which resets the rest and seeds the ID
  buffer with the last event ID as Chromium and WebKit do. The connection
  loop, the reconnection timer and reconnecting on a network error are the
  caller's.
- **The tiers**: `memory::MemoryCache` (LRU by stamp under a byte budget with a
  pinned working set), `byte_cache::ByteCache<S: Store>` (the HTTP byte tier:
  RFC 9111 `plan` over a stored response, index rebuilt from `Store::scan` and
  treated as a hint, budget `min(configured, Store::quota)` so `open` needs no
  separate usage scan, LRU by `last_used`, `touch` rate-limited to once per
  24 h per entry, an entry larger than the budget refused, and every `Store` IO
  call run with the index mutex released using non-blocking `writing`/`deleting`
  sets and entry generations (optimistic reads with post-read `still_current`
  generation and `meta.record` verification, non-blocking concurrent `store`, and
  bounded one-pass `clear`)), and `http`
  (`StoredResponse`, freshness, revalidation
  headers, the JSON record a `Store` keeps beside a body).
- **The derived-artifact tier** (`artifact`, the code cache's storage; the
  crate never names QuickJS): `Artifacts`, the process-wide memory tier
  (`Artifacts::global()`, `Send + Sync` on every target, LRU under a byte
  budget) that an engine reads synchronously at the moment it would compile
  and inserts what it compiled into; and the persistence a resource system
  puts behind it — `preload(SourceDigest)` admits every stored variant of a
  source before its text is delivered, `flush` writes what was inserted
  since. An admitted artifact stays for the loads that planned to read it:
  each preload that found it, in the store or already resident, counts one
  read (the resident check and the count are one step under the memory
  tier's lock), and the last `get` of those takes it out of memory, because
  the engine copies what it reads and the store keeps it for the next
  delivery. A planned read never made leaves it resident until the budget
  trims it. One an engine `insert`s stays until the budget trims it. Two
  drivers share the tier's IO-free decisions (one index type
  whose methods answer the IO to do and take its result): both
  `ArtifactCache<S: Store>` and `AsyncArtifactCache<A: AsyncStore>` release
  the index lock across every `Store`/`AsyncStore` IO call (and across
  encoding/decoding), following the same overlap rules (two preloads of one
  source both read; a key whose put or delete is in flight is not written
  again; a read that fails deletes only the indexing it was issued for), and
  both expose `plan_preload(SourceDigest, SystemTime) -> Option<PreloadPlan>` and
  `run_preload(PreloadPlan)` over the shared `Index` (`plan_preload` refreshes
  `last_used` in memory for resident variants even within the 24h touch window
  and returns `None` when no disk read or touch is due). A key is a `SourceDigest` (128-bit
  SipHash-1-3 of the text) and a `Variant` (what the derivation bakes in
  beyond the text) under an `EngineId`; a stored entry is `magic | format |
  engine | source | variant | length | crc64 | payload`, and `decode` is the
  only way a payload leaves a Store. Entries are content-addressed, so two
  processes writing one key write the same bytes and there is no shared index
  file; they expire 15 days after their last use, under a byte budget, and
  all at once when the `EngineId` changes.
- **The registry** (`registry`): contents the embedder already holds, served
  under a URL of its choosing. `Registry<S, M>` maps a normalized URL to a
  `Registered<S, M>` — bytes with an optional media type, validated UTF-8 text
  (`Text { text: Arc<str>, media_type }`, whose UTF-8 bytes can be borrowed as
  zero-copy `Bytes` via `text_bytes`), a stylesheet the
  host already parsed, or module bytecode of the host's script engine — and is
  generic over that stylesheet type `S` and that module bytecode type `M`,
  since this crate names no style type and no engine. It never reads a
  registered module: it holds one and hands back clones (`M: Clone`), and
  whether its bytes can be trusted is settled by the host type before it is
  registered. A stylesheet answers only a stylesheet request and a module
  only a module request; a later registration of any form replaces an earlier
  one under the same URL. `Register<S, M>` (`register`, `register_text`,
  `register_style_sheet`,
  `register_module_bytecode`) is what a registration is written through, and
  `RegisterInBackground<S, M>` adds running an install off the calling thread
  while every source request under the container URL is held; a source parser
  takes these and names no fetcher. `Registrar<S, M>` is `Register` over a
  registry alone, which is what a `ContainerInstaller<S, M>` — the hook that
  registers the sections of a container found in a plain fetch's bytes —
  writes through on whichever thread the load finished. The holds a
  background install places are not here: they wait on a tokio channel, so
  they are the orchestrator's.
- **Image residency** (`image::residency`): `Residency<W, F = Infallible>`, the
  synchronous, IO-free state of every image source a host was asked for —
  loading with its waiters `W`, loaded, the parsed-document marker, failed —
  over the decoded-bitmap `MemoryCache` of `PictureFrame<F>`s. `F` is the
  decoder's platform frame type: a platform frame (an `ImageBitmap` in the
  browser) is held, released, evicted and restored exactly as CPU pixels
  are — held until the caller's rasterizer holds its upload, then dropped,
  its descriptor kept, decoded again when wanted — and counted at four
  bytes a pixel. `Described::Resident` carries the frame and its
  descriptor. A host asks what a request means
  (`Requested`: report now, join, or start a load at a bound), feeds every
  completion back (`loaded`, `parsed`, `failed`, `refined`, …) and is handed
  the waiters to tell; a frame's `describe` answers `Described::Resident` with
  the `Refinement` to start when the bitmap is far from the drawn size,
  `Described::Absent` with the `ImageDescriptor` (`vant::image`) of the bitmap
  last inserted for the source when it was evicted or released, or
  `Described::Unavailable`, and never starts a restore. `want(source, hint)`
  answers the `Refinement` that restores an absent bitmap, once while one is in
  flight, for a caller whose rasterizer holds no upload either; a restore that
  fails leaves the entry loaded and described as unavailable. `release(sources)`
  drops bitmaps from the tier, pinned or not, for a caller whose rasterizer
  holds them; the entries stay loaded. Each view has
  a `ViewKey` and its own working set, and the tier pins **the union of
  every view's set** (`retain(view, frame)`, `release_view`), so one view's
  frame never unpins another's. It stores waiters and never calls them.
- **Animated-image playback policy** (`image::animation`,
  `docs/picture-source-design.md` "Animated images"): `ImageFrames` (what a
  decoder says of an image's frames: stated delays and `Loops::Infinite` or
  `Loops::Plays(n)`, total plays; `ImageFrames::still()` is one frame),
  `Timeline` (the played delays: a stated delay of 10 ms or less is 100 ms,
  `played_delay`), `PlayPolicy` (loop count and whether it starts paused;
  `PlayPolicy::stated` is the CSS image's, the file's own count) and
  `Playhead`. Pure and synchronous, reading no clock: time is a `Duration`
  since an origin the caller picks. A playhead runs only while drawn
  (`set_drawn`) and playing; a control surface drives it with the four
  `Control`s (`control`: `Restart`, `Pause`, `Resume` — from the first frame
  after a `Stop` or the final loop — and `Stop`, which moves the `position`
  to the first frame with the loops reset while the `frame` shown stays, so
  `steps` does not move); `advance`
  moves at most one frame, only onto a frame its caller says is ready, so no
  frame is skipped and N loops complete exactly N times (`loops_completed`,
  `Step::Advanced { looped }`, `Step::Finished`); after the last loop of a
  finite count the last frame stays. `steps` is the picture's generation.
  `Step::loops_done` is what a step owes a control surface's loop events: a
  completed loop, and whether it was the final one.
  `ImageDecoder` answers frames through `frames_blocking`/`frames`,
  `decode_frame_blocking`/`decode_frame` (whose defaults answer one frame),
  and `decode_and_frames_blocking` (whose default calls `decode_blocking` and
  `frames_blocking` when `format.may_animate()`, and which decoders such as
  `NativeDecoder` override to decode frame 0 and inspect animation metadata
  from one container handle);
  its blocking decodes answer CPU pixels (`Bitmap`) and its asynchronous ones
  a `DecodedImage<Self::Frame>` — a `Bitmap` or a `PlatformBitmap` of the
  decoder's own frame type (`ImageDecoder::Frame`, `Threaded`; `Infallible`
  for a decoder with none, whose asynchronous defaults wrap the blocking
  answers);
  one animation's frames are asked of one `Bytes` allocation in playing order,
  so a decoder may keep state keyed on it until `forget_frames`;
  `ImageFormat::may_animate` (GIF, PNG, WebP) is which containers are asked.
- **The vocabulary**: `CachePolicy`, `mime`, `preprocess`, `image_header`,
  `data_url`, `image` (`ImageSizeHint`, `Bitmap`, `PlatformBitmap`,
  `DecodedImage`, `PictureFrame` — CPU pixels or a platform frame, which
  `terminus` re-exports — `ImageDescriptor` with `platform` minting a
  descriptor for a frame that has no blob, `frame_bytes`, `DecodeError`,
  `target_size`, `wants_refinement`, `bounded`), and `error`
  (`ResourceError`, `ResourceErrorKind`, `ResourceErrorPhase`, `RetryAdvice`,
  `Failure`), which `bobcat-core` and `terminus` re-export at their old paths.
  `mime::sniff` and `preprocess::preprocess` take a `mime::SniffContext`
  (WHATWG mimesniff §8): under `Image`, raster image magic overrides any
  label, and SVG text is typed SVG only when no specific label or
  `image/svg+xml` was declared; under `Other`, a specific (non-placeholder)
  label is returned without reading image magic.

Not here: the load orchestration (the IO of `images.rs`, `sources.rs`, the
background install holds), which is `bobcat-resources`'s, the dispatch of
image reports, which is `terminus`'s `ImageResidency`, and every adapter — the native
ones are `bobcat-resources`'s and the browser's are `bobcat-wasm`'s.
