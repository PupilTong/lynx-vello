# bobcat-core: Network connections, `WebSocket` and `EventSource`

Part of the agent guide for `crates/bobcat-core`; the index
[crates/bobcat-core/AGENTS.md](../AGENTS.md) lists the other topics, and the
root [AGENTS.md](../../../AGENTS.md) holds the mission, the standards and
dependency policies, the workspace map, the toolchain and testing. Paths in
backticks are relative to the repository root.

**A worker realm has the WHATWG WebSockets Standard's `WebSocket` and the
HTML Standard's `EventSource` (§9.2) as globals**, the standards' behaviour
and not native Lynx's shims (standards-policy bucket 1). Like `bobcat:timers`,
the modules that install them are imported for their effect by the script
that wants them: `bobcat:bts` imports `bobcat:websocket` and
`bobcat:event-source` after `bobcat:timers`, so the BTS has both, and a plain
`Worker` script that wants one imports that module itself; without the
import the name is a `ReferenceError`. The MTS realm and
`ShadowRealm` children have neither, and no host module for them: there is
no main-thread route. `lynx.EventSource`, lynx-core's class that native Lynx
and web-core both carry, is not built (`docs/tracking/deviations.md`).

`bobcat_core::network` (`crates/bobcat-core/src/network.rs`) is the protocol
between a realm and the embedder's `ResourceFetcher`, the same kind of seam
as `native_module.rs` and `resource.rs`. The IO-free parts are `vant`'s:
`vant::socket` (`SocketRequest::new`, `validate_close`, `SocketMessage`,
`SocketClose`, `SocketSink`) and `vant::event_stream` (`Event`, `Parser`,
`request`, `judge`). The adapters that make the connections are an
embedder's (`crates/bobcat-resources`, `crates/bobcat-wasm`).

## The public surface

- `ConnectionId`: `Copy + Eq + Hash + Debug`, the worker's key and a number
  the realm's table counts up from one. Its fields are private.
- `ConnectionRequest`: `OpenSocket { id, request: vant::SocketRequest,
  events: SocketEvents }`, `SendSocket { id, message: vant::SocketMessage }`,
  `CloseSocket { id, code: Option<u16>, reason: String }`,
  `OpenEventStream { id, request: EventStreamRequest, events:
  EventStreamEvents }` and `Release { id }`.
- `EventStreamRequest { pub url: url::Url, pub with_credentials: bool }`.
- `SocketEvents` implements `vant::SocketSink` (`opened(&self, protocol,
  extensions)`, `message(&self, SocketMessage)`, `sent(&self, bytes)`,
  `closed(self, SocketClose)`), plus `is_cancelled(&self)`. Dropping it before
  `closed` reports `SocketClose::abnormal()` (1006, not clean).
- `EventStreamEvents`: `opened(&self, url: &Url)` with the response's final
  URL, `event(&self, vant::event_stream::Event)`, `reconnecting(&self)`,
  `failed(self)` and `is_cancelled(&self)`. Dropping it before `failed`
  reports `failed`. `opened` sends `url.origin().ascii_serialization()`, the
  `origin` of every `MessageEvent` of the stream.
- `ResourceFetcher::connection(&self, request: ConnectionRequest)`, whose
  default drops the request (`docs/resource-protocol.md`).

Both event types are `vant::platform::MaybeSend`: an adapter may call them
from its own thread on native. Each call posts a `WorkerMessage::Connection`
into the worker's message queue through a weak sender, with the
`PipelineRegistry`'s `js_blocking_stamp` as its `enqueued`, the way a
native-module callback's answer is posted. An event for a worker that is
gone is discarded without error, and `is_cancelled` answers whether that is
so.

## The route

1. Realm to embedder. `network::install` registers
   `bobcat-internal:network` in every worker realm, from the `host_modules`
   closure `boot` passes to `realm::open_realm`
   (`crates/bobcat-core/src/background/thread.rs`), over the realm's
   `Connections` table. The table holds the worker's key, its `HostOutbox`
   and a weak sender to the worker's own message queue (`WorkerStart::inbox`),
   and builds `SocketEvents` and `EventStreamEvents` itself. A member sends a
   request as `ViewNotice::Connection(Box<ConnectionRequest>)`
   (`crates/bobcat-core/src/link.rs`) through `HostOutbox::notify`.
2. `LynxView::pump` (`crates/bobcat-core/src/view/lib.rs`) hands it to
   `ResourceFetcher::connection` on the embedder's thread. `Release` is
   handed over in every state of the view, so a failed view that stays on
   screen still lets the fetcher drop its connections. The other four
   requests are handed over while the view has not failed and its token is
   not cancelled; otherwise `pump` drops them, and a dropped open request
   reports a failure through its events' `Drop`.
3. Embedder to realm. `consume_messages` turns each `WorkerMessage::Connection`
   into a `JobKind::Connection` job (`deliver_connection`), delivered at once
   and never held behind the worker's boot, as a native-module answer is. The
   job does nothing when the worker's `closing` flag is set, or when the
   table no longer has the id. A terminal event (`closed`, `failed`) takes
   the id out of the table and sends `Release` before JavaScript runs. Then
   `network::deliver` calls `bobcat:websocket`'s `__BobcatSocketEvent` or
   `bobcat:event-source`'s `__BobcatEventSourceEvent` (`Export::SocketEvent`,
   `Export::EventSourceEvent`) with primitives: an id, an event name, and
   strings, numbers, a boolean, or the message bytes as `HostArgument::Bytes`
   (a new `ArrayBuffer`). The TypeScript builds the `Event`, `MessageEvent`
   and `CloseEvent` objects (`bobcat:event-target`). A failure of that call is
   `Scene::Connection`, a nonfatal `WorkerThrew` "delivering a network event
   to a worker"; a listener that throws is reported by `EventTarget` as
   always.

## `Release`

`Release { id }` means the realm is done with this id: the fetcher removes
its entry and drops the connection. The realm sends it exactly once per id,
at the first of: the job that delivers the id's terminal event (`closed`
for a socket, `failed` for an event stream), whether or not the JavaScript
side still knows the id; `EventSource.close()` (`releaseConnection`); and the
drop of the realm's table when the realm is torn down (the worker
terminated or collected, `close()` in the worker, the view destroyed), for
every id still in it. After it the realm ignores every event for the id. The
fetcher's table lives on the embedder's thread and changes only through
these requests, never from an adapter's thread.

## The host members

All answer a `DOMException` name as a string where the standard throws one,
and throw the bridge's `InternalError` for an argument of the wrong type.
`packages/bobcat-element/src/native.d.ts` declares them.

- `openSocket(url, ...protocols)`: the protocols arrive as separate
  strings. `vant::SocketRequest::new` against the view's base URL
  (`HostOutbox::base`); every refusal is `"SyntaxError"`. Answers the id.
- `openEventStream(url, withCredentials)`: the URL parsed against the view's
  base URL, `"SyntaxError"` when it does not parse. Answers the id.
- `connectionUrl(id)`: the serialized absolute URL, `ws:`/`wss:` for a
  socket, which the `url` attribute answers.
- `sendSocket(id, data)`: a string or a fixed-length `ArrayBuffer`; answers
  the byte length (UTF-8 for text), which `bufferedAmount` rises by. A socket
  that is closing or released sends nothing and still answers the length.
- `closeSocket(id, code, reason)`: `vant::validate_close` first, in every
  state: `"InvalidAccessError"` for a code other than 1000 or 3000 to 4999,
  `"SyntaxError"` for a reason over 123 UTF-8 bytes. Then the first close of a
  live socket sends `CloseSocket`; any later one does nothing.
- `releaseConnection(id)`: removes the id and sends `Release`; an id already
  gone is ignored.

## The classes

- **Errors.** No realm has `DOMException`. Where the standard throws one,
  `bobcat:event-target`'s `domError` throws an `Error` whose `name` is the
  `DOMException` name (`SyntaxError`, `InvalidAccessError`,
  `InvalidStateError`), so a card's `catch` reads `error.name`. It is not an
  instance of the realm's `SyntaxError` class, and has no `code`.
- **`binaryType`** is always `"arraybuffer"`: the engine has no `Blob`, a
  binary message is an `ArrayBuffer`, and assigning `"blob"` or any other
  value leaves the attribute unchanged.
- `WebSocket.send` copies an `ArrayBuffer` or `ArrayBufferView`'s bytes at
  the call. `bufferedAmount` falls when the adapter reports `sent` and is not
  reset at close. An unclean close fires `error` before `close`.
- Each module keeps a map from id to its object's state, so an object with
  listeners is not collected while its connection lives; the entry goes at
  the terminal event, and for an `EventSource` also at `close()`.

## Settling

An open connection keeps nothing from settling. Nothing in the engine counts
pending work: `bobcat-server`'s capture (`crates/bobcat-cli/src/server/capture.rs`,
`settle`) waits for `ScriptFinished`, the pictures and a fixed settle time,
and neither armed timers nor unanswered native-module callbacks are counted;
connections are not either.

## Tests

- `crates/bobcat-core/src/network/tests.rs`: the table and the event types
  without a realm.
- `crates/bobcat-core/src/background/thread.rs` (its `tests` module): a
  worker realm's script against the requests it sends and the events posted
  back, a binary round trip, close's argument checks, an abnormal close, and
  the releases at teardown.
- `crates/bobcat-core/tests/network.rs`: a view whose fetcher echoes a
  socket and serves a stream, one with the default `connection`, and one
  that fails after a socket opened and still hands the fetcher its
  `Release`.
- `crates/bobcat-resources/tests/connections.rs`: the same classes end to end
  through `bobcat-resources`' `ViewResources`, its native WebSocket client
  and libcurl event stream, against servers on `127.0.0.1`.
- `packages/bobcat-element/test/websocket.test.ts` and
  `event-source.test.ts`: the classes over a stand-in host module.
