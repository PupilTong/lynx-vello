import {
  domError,
  Event,
  EventTarget,
  installEventHandler,
  MessageEvent,
} from "bobcat:event-target";
import {
  connectionUrl,
  openEventStream,
  releaseConnection,
} from "bobcat-internal:network";

// The `bobcat:event-source` ESM: the HTML Standard's `EventSource` (§9.2,
// server-sent events) in a worker realm. It is imported for its effect, as
// `bobcat:timers` is: `bobcat:bts` imports it after `bobcat:timers`, and a
// plain worker script that wants `EventSource` imports it itself. It installs the global `EventSource` as it evaluates, and exports
// `__BobcatEventSourceEvent`, which the host calls in a job of the worker
// with each event of a connection. The MTS realm has no `EventSource`, and
// `lynx.EventSource`, native Lynx's own shape, is not this class.
//
// The host parses the URL against the view's base URL and hands the
// connection to the embedder's fetcher, which runs the reconnection loop and
// the stream parser (`crates/vant/src/event_stream.rs`); this module keeps
// the object's state and fires its events. An unparsable URL is thrown as
// `domError`'s `Error` named `"SyntaxError"`.
//
// The module's map from connection id to state keeps a source with
// listeners from being collected while its connection lives; the entry goes
// at `close()` and at the connection's failure.

const CONNECTING = 0;
const OPEN = 1;
const CLOSED = 2;

interface SourceState {
  source: EventSource;
  id: number;
  url: string;
  withCredentials: boolean;
  readyState: number;
  origin: string;
}

const sources: Map<number, SourceState> = new Map();

function readWithCredentials(init: unknown): boolean {
  if (init === undefined || init === null) return false;
  if (typeof init !== "object" && typeof init !== "function") {
    throw new TypeError("EventSource's eventSourceInitDict must be an object");
  }
  return Boolean(Reflect.get(init, "withCredentials"));
}

export class EventSource extends EventTarget {
  static readonly CONNECTING = CONNECTING;
  static readonly OPEN = OPEN;
  static readonly CLOSED = CLOSED;
  declare readonly CONNECTING: 0;
  declare readonly OPEN: 1;
  declare readonly CLOSED: 2;

  declare onopen: ((event: Event) => void) | null;
  declare onmessage: ((event: MessageEvent) => void) | null;
  declare onerror: ((event: Event) => void) | null;

  #state: SourceState;

  constructor(url: unknown, eventSourceInitDict?: unknown) {
    if (arguments.length === 0) {
      throw new TypeError("EventSource requires a URL");
    }
    super();
    const given = String(url);
    const withCredentials = readWithCredentials(eventSourceInitDict);
    const answer = openEventStream(given, withCredentials);
    if (typeof answer === "string") {
      throw domError(answer, `Failed to construct 'EventSource': the URL '${given}' is invalid`);
    }
    for (const name of ["open", "message", "error"]) {
      installEventHandler(this, name);
    }
    this.#state = {
      source: this,
      id: answer,
      url: connectionUrl(answer),
      withCredentials,
      readyState: CONNECTING,
      origin: "",
    };
    sources.set(answer, this.#state);
  }

  get url(): string {
    return this.#state.url;
  }

  get withCredentials(): boolean {
    return this.#state.withCredentials;
  }

  get readyState(): number {
    return this.#state.readyState;
  }

  close(): undefined {
    const state = this.#state;
    state.readyState = CLOSED;
    if (sources.delete(state.id)) {
      releaseConnection(state.id);
    }
    return undefined;
  }

  override get [Symbol.toStringTag]() {
    return "EventSource";
  }
}

for (const [name, value] of [
  ["CONNECTING", CONNECTING],
  ["OPEN", OPEN],
  ["CLOSED", CLOSED],
] as const) {
  Object.defineProperty(EventSource.prototype, name, { enumerable: true, value });
}

/**
 * One event of connection `id`, as the host reports it: `"open"` with the
 * origin of the response's final URL; `"message"` with the event's type
 * (`message` when the stream named none), data and last event ID;
 * `"reconnecting"` when the connection is lost and will be made again; and
 * `"failed"`, the last event of the connection.
 */
export function __BobcatEventSourceEvent(
  id: number,
  kind: string,
  first?: unknown,
  second?: unknown,
  third?: unknown,
): undefined {
  const state = sources.get(id);
  if (state === undefined) return undefined;
  const source = state.source;
  switch (kind) {
    case "open":
      if (state.readyState === CLOSED) return undefined;
      state.readyState = OPEN;
      state.origin = String(first);
      source.dispatchEvent(new Event("open"));
      break;
    case "message":
      if (state.readyState === CLOSED) return undefined;
      source.dispatchEvent(
        new MessageEvent(String(first), {
          data: String(second),
          origin: state.origin,
          lastEventId: String(third),
        }),
      );
      break;
    case "reconnecting":
      if (state.readyState === CLOSED) return undefined;
      state.readyState = CONNECTING;
      source.dispatchEvent(new Event("error"));
      break;
    case "failed":
      sources.delete(id);
      if (state.readyState === CLOSED) return undefined;
      state.readyState = CLOSED;
      source.dispatchEvent(new Event("error"));
      break;
  }
  return undefined;
}

Object.defineProperty(globalThis, "EventSource", {
  configurable: true,
  writable: true,
  enumerable: false,
  value: EventSource,
});
