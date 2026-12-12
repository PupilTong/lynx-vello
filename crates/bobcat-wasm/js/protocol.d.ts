// The messages the facade (`facade.ts`, on the page's main thread) and the
// Render Worker (`render-worker.ts`) post to each other. Both programs check
// against this one declaration. It is types only: where a message arrives,
// the event's data is cast to the sender's message type.

/**
 * The page configuration the facade validated. The Worker passes its fields
 * to `BobcatRenderer.create`.
 */
export interface PageConfigFields {
  defaultDisplayLinear: boolean
  defaultOverflowVisible: boolean
  enableCSSSelector: boolean
}

/** `0` mouse, `1` touch, `2` pen. */
export type PointerDevice = 0 | 1 | 2

/** `0` down, `1` move, `2` up, `3` cancel. */
export type PointerPhase = 0 | 1 | 2 | 3

/** One pointer event, in viewport CSS px. */
export interface PointerFields {
  /** W3C `MouseEvent.button`: `-1` when no button changed. */
  button: number
  /** W3C `MouseEvent.buttons`: the held buttons as a bitmask. */
  buttons: number
  defaultPrevented: boolean
  device: PointerDevice
  phase: PointerPhase
  pointerId: number
  x: number
  y: number
}

/**
 * One wheel event: position and scroll delta both in viewport CSS px. The
 * facade converts the browser's line and page units, so nothing downstream
 * knows what `deltaMode` the event carried.
 */
export interface WheelFields {
  defaultPrevented: boolean
  deltaX: number
  deltaY: number
  x: number
  y: number
}

// Facade → Render Worker.

/**
 * The first message. It transfers the canvas. Images are fetched and
 * decoded in the Render Worker itself, so nothing else crosses for them.
 */
export interface InitMessage {
  type: 'bobcat-init'
  canvas: OffscreenCanvas
  config: PageConfigFields
  /**
   * `BobcatCanvasOptions.devtools`: every view the renderer builds gets
   * `ViewSources::devtools`, so `devtoolsAttach` can reach its CDP backend.
   * A Wasm build without the `devtools` cargo feature refuses to start with
   * it set.
   */
  devtools: boolean
  devicePixelRatio: number
  height: number
  hardwareConcurrency: number
  measureFrameRate: boolean
  /**
   * Whether the page passed `onPerformanceEntry`. Only then is each view told
   * to observe Lynx performance entries; otherwise the engine assembles none.
   */
  observePerformance: boolean
  /**
   * The screen `SystemInfo` reports, in physical pixels: `screen.availWidth`
   * and `screen.availHeight` multiplied by `devicePixelRatio`, which is
   * web-core's own algorithm. Measured on the page's main thread, the one
   * thread `screen` exists on, and `NaN` where it does not — the engine then
   * refuses to start.
   */
  screenPixelWidth: number
  screenPixelHeight: number
  /**
   * The device size of the `device-*` media features, in CSS pixels:
   * `screen.width` and `screen.height`, the browser's own. `NaN` where
   * `screen` does not exist, which the engine refuses.
   */
  deviceWidth: number
  deviceHeight: number
  workerUrl: string
  width: number
}

/**
 * One `keydown` or `keyup`, the browser's own W3C `key` and `code` passed
 * through — except that a key the input method is composing with (its
 * `isComposing`, or `keyCode` 229) is `key: 'Process'`, as Chromium reports
 * it, whatever Safari or Firefox reported. `modifiers` is a bitmask: alt 1,
 * ctrl 2, meta 4, shift 8.
 *
 * No key carries the text it typed. The view is set to
 * `TextInputSource::Commands`: the facade's `<textarea>` proxy reports every
 * insertion, deletion and line break as a `beforeinput`, sent as a
 * `bobcat-edit`, and a `keydown`'s default action in the engine is then only
 * movement and select-all, so nothing is typed or deleted twice.
 */
export interface KeyFields {
  key: string
  code: string
  down: boolean
  repeat: boolean
  modifiers: number
}

/** A rectangle in viewport CSS px. */
export interface ViewportRect {
  x: number
  y: number
  width: number
  height: number
}

/**
 * One editing command for the view's focused editing host, from the
 * facade's `<textarea>` proxy: `terminus::link::editing::Command`'s variants a browser's
 * input events produce. Offsets and lengths are UTF-16 code units, as the
 * browser's own are.
 *
 * - `setComposition`: a `compositionupdate`'s text, with the selection inside it relative to its
 *   start (Chromium's `ImeSetComposition`). Empty text cancels the composition.
 * - `commitText`: a `compositionend`'s text when it differs from the last update sent; the caret
 *   lands `relativeCursor` units after its end.
 * - `finishComposition`: keep the composition as it is and end it — a `compositionend` whose text
 *   is the last update sent, or the proxy lost focus while composing and the browser did not end
 *   the composition itself.
 * - The rest: a `beforeinput` outside a composition — `insertText` and `insertFromPaste`
 *   (`insert`), `insertLineBreak` and `insertParagraph`, `deleteContentBackward` and
 *   `deleteByCut` (`deleteBackward`), `deleteContentForward`, `deleteWordBackward`,
 *   `deleteWordForward`.
 */
export type EditCommand =
  | { kind: 'setComposition'; text: string; selectionStart: number; selectionEnd: number }
  | { kind: 'commitText'; text: string; relativeCursor: number }
  | { kind: 'finishComposition'; keepSelection: boolean }
  | { kind: 'insert'; text: string }
  | {
      kind:
        | 'insertLineBreak'
        | 'deleteBackward'
        | 'deleteForward'
        | 'deleteWordBackward'
        | 'deleteWordForward'
    }

/**
 * One editing command. Queued with pointer and key input, so a `keydown`
 * posted before it reaches the engine first. The Worker answers nothing, and
 * drops a command the view cannot take yet (before its boot) or any more.
 */
export interface EditMessage {
  type: 'bobcat-edit'
  command: EditCommand
}

/** Key input. The Worker answers nothing. */
export interface KeyMessage extends KeyFields {
  type: 'bobcat-key'
}

/** Pointer input. The Worker answers nothing. */
export interface PointerMessage extends PointerFields {
  type: 'bobcat-pointer'
}

/** Wheel input. The Worker answers nothing. */
export interface WheelMessage extends WheelFields {
  type: 'bobcat-wheel'
}

/**
 * The host's marks around one load that the page's thread knows (Lynx's
 * `setExtraTiming`), as `Date.now()` Unix milliseconds, `NaN` for unset.
 * The Render Worker adds `prepareTemplateStart`/`End` itself, around the
 * fetch it runs, and reports all five once the view exists.
 */
export interface LoadTimingFields {
  openTime: number
  containerInitStart: number
  containerInitEnd: number
}

/**
 * The page data a load carries, each the JSON text the facade serialized and
 * Rust hands to the page unread: `initData` for the page's init data and
 * `globalProps` for `lynx.__globalProps`. A field a page is given none of is
 * absent.
 */
export interface PageDataFields {
  globalProps?: string
  initData?: string
}

/**
 * What each operation carries besides `type`, `operation` and `request`.
 * Every load carries its `PageDataFields` and its `timing`.
 */
export interface RequestFields {
  load: PageDataFields & {
    styleSheetUrls: string[]
    timing: LoadTimingFields
    url: string
  }
  loadLynxXml: PageDataFields & {
    timing: LoadTimingFields
    url: string
  }
  loadTemplate: PageDataFields & {
    timing: LoadTimingFields
    url: string
  }
  loadZip: PageDataFields & {
    bytes: Uint8Array
    timing: LoadTimingFields
    url: string
  }
  registerFonts: {
    bytes: Uint8Array
  }
  setDefaultFontFamily: {
    family: string
  }
  registerFallbackFonts: {
    bytes: Uint8Array
  }
  setLocale: {
    tag: string
  }
  setDeviceSize: {
    height: number
    width: number
  }
  resize: {
    devicePixelRatio: number
    height: number
    width: number
  }
  dispose: Record<never, never>
  /**
   * Attach a devtools session to the current view under `session`, a number
   * the facade allocated. Refused when no page is loaded, when a session is
   * open, and on a canvas created without `devtools`.
   */
  devtoolsAttach: {
    session: number
  }
  /**
   * Drop the session `session` names, if it is the open one. No
   * `bobcat-devtools-closed` follows.
   */
  devtoolsDetach: {
    session: number
  }
}

export type Operation = keyof RequestFields

/**
 * One facade operation. The `bobcat-response` that carries the same `request`
 * number settles it.
 */
export type RequestMessage<O extends Operation = Operation> = {
  [P in O]: {
    type: 'bobcat-request'
    operation: P
    request: number
  } & RequestFields[P]
}[O]

/**
 * One frame of an open video, made of what its `<video>` presented
 * (`requestVideoFrameCallback`, or `loadeddata` for the first) and
 * transferred: the Render Worker owns it from here and closes it.
 */
export interface MediaFrameMessage {
  type: 'bobcat-media-frame'
  /** The number the Render Worker's `bobcat-media` messages carry. */
  player: number
  frame: VideoFrame
}

/**
 * What an open video's `<video>` reported: its first frame (`loadeddata`),
 * with its natural size and its `duration` in seconds (`NaN` or `Infinity`
 * for none); its end (`ended`, which a looping element never fires); or a
 * failure, an `error` event or a rejected `play()`, as `source` (the
 * element could not load the source: `MEDIA_ERR_NETWORK`,
 * `MEDIA_ERR_SRC_NOT_SUPPORTED`) or `playback` (anything else).
 */
export type MediaEventFields =
  | { event: 'firstframe'; width: number; height: number; duration: number }
  | { event: 'ended' }
  | { event: 'error'; kind: 'source' | 'playback'; message: string }

export type MediaEventMessage = { type: 'bobcat-media-event'; player: number } & MediaEventFields

/**
 * One CDP request for the session `session` names, as JSON text the Render
 * Worker passes to the backend unread. Queued with pointer and key input,
 * which keeps it from reaching the Wasm wrapper while a load holds the
 * renderer. The Worker answers nothing, and drops a message for a number that
 * is not the open session.
 */
export interface DevtoolsSendMessage {
  type: 'bobcat-devtools-send'
  session: number
  message: string
}

export type FacadeMessage =
  | InitMessage
  | DevtoolsSendMessage
  | EditMessage
  | KeyMessage
  | MediaEventMessage
  | MediaFrameMessage
  | PointerMessage
  | RequestMessage
  | WheelMessage

// Render Worker → facade.

/** `BobcatRenderer.create` resolved. */
export interface ReadyMessage {
  type: 'bobcat-ready'
}

/**
 * A fatal failure. The facade rejects every pending operation and terminates
 * the Worker.
 */
export interface ErrorMessage {
  type: 'bobcat-error'
  message: string
}

// The Explorer messages. A build with the `explorer-module` cargo feature
// gives every view `NativeModules.ExplorerModule` (`src/explorer.rs`), which
// runs on the Render Worker and sends these for what only the page can do.
// A build without the feature sends none.

/**
 * `ExplorerModule.openSchema(schema)`: open the template `schema` names.
 * `schema` is the string the page's script passed, as it passed it, and is
 * never only white space.
 */
export interface ExplorerOpenSchemaMessage {
  type: 'bobcat-explorer-open-schema'
  schema: string
}

/**
 * `ExplorerModule.saveThemePreferences(key, value)` or
 * `saveToLocalStorage(key, value)`: store a preference. Each field is
 * ECMAScript's `String()` of the argument, `'undefined'` for a missing one.
 */
export interface ExplorerStoreMessage {
  type: 'bobcat-explorer-store'
  key: string
  value: string
}

/**
 * A status the page shows for a call it has nothing else to do for:
 * `emptySchema` is an `openSchema` whose first argument was not a string or
 * only white space, `noScanner` an `openScan`.
 */
export interface ExplorerNoticeMessage {
  type: 'bobcat-explorer-notice'
  notice: 'emptySchema' | 'noScanner'
}

export type ExplorerMessage =
  | ExplorerOpenSchemaMessage
  | ExplorerStoreMessage
  | ExplorerNoticeMessage

/**
 * The view's `TextInputState`: everything the facade's `<textarea>` proxy
 * mirrors. Geometry is viewport CSS px from the last committed layout;
 * offsets are UTF-16 code units into `value`.
 */
export interface TextInputFields {
  /**
   * Whether an editing host is focused. When it is not, every other field
   * is its default and the proxy hides.
   */
  host: boolean
  /** HTML's `<input type>` keyword; `'text'` for a `contenteditable` host. */
  inputType:
    | 'text'
    | 'password'
    | 'search'
    | 'email'
    | 'number'
    | 'tel'
    | 'url'
  /** The host's `inputmode` keyword, or `''` when it names none. */
  inputMode:
    | ''
    | 'none'
    | 'text'
    | 'decimal'
    | 'numeric'
    | 'tel'
    | 'search'
    | 'email'
    | 'url'
  /** The host's `enterkeyhint` keyword, or `''` when it names none. */
  enterKeyHint:
    | ''
    | 'enter'
    | 'done'
    | 'go'
    | 'next'
    | 'previous'
    | 'search'
    | 'send'
  /** The whole value. */
  value: string
  /** The selection, `selectionStart <= selectionEnd`. */
  selectionStart: number
  selectionEnd: number
  /** The composition range, or `null` when nothing is being composed. */
  composition: { start: number; end: number } | null
  /** The caret at the selection's focus, 1 CSS px wide. */
  caret: ViewportRect
  /** The host's border box. */
  editableBounds: ViewportRect
  /** One box per UTF-16 unit of the composition. */
  compositionBounds: ViewportRect[]
}

/**
 * The view published a new `TextInputState`: the newest of a Worker turn,
 * and one with `host: false` when a load replaced a view that had a host
 * focused.
 */
export interface TextInputMessage extends TextInputFields {
  type: 'bobcat-text-input'
}

/**
 * One Lynx performance entry, as the JSON text Lynx native's
 * `onPerformanceEvent` hands a host. Posted only when the init message set
 * `observePerformance`.
 */
export interface PerformanceMessage {
  type: 'bobcat-performance'
  entry: string
}

/**
 * One instruction for a video the engine opened, which the facade plays in a
 * detached `<video>` of its own (`js/media.ts`); `player` names the video in
 * every message about it, both ways.
 *
 * - `open`: a new `<video>` paused at its start, of `url`, or of `bytes` (with `mediaType`) when
 *   the engine fetched them itself, which the facade plays from a `blob:` URL.
 * - `play`, `pause`: `HTMLMediaElement.play()` and `pause()`.
 * - `loop`, `muted`: the element's `loop` and `muted`.
 * - `close`: the video is gone; the element is emptied and let go of.
 */
export type MediaRequestMessage = { type: 'bobcat-media'; player: number } & (
  | {
      op: 'open'
      url: string
      bytes: Uint8Array | null
      mediaType: string | null
      looping: boolean
      muted: boolean
    }
  | { op: 'play' | 'pause' | 'close' }
  | { op: 'loop' | 'muted'; value: boolean }
)

/**
 * One CDP response, error or event the view's devtools backend wrote for the
 * session `session` names, in the order it wrote them. The facade drops one
 * for a number that is not its open session.
 */
export interface DevtoolsMessage {
  type: 'bobcat-devtools'
  session: number
  message: string
}

/**
 * The session `session` names ended without a `devtoolsDetach`: a load
 * replaced its view, or the view ended. Posted after every `bobcat-devtools`
 * of the session.
 */
export interface DevtoolsClosedMessage {
  type: 'bobcat-devtools-closed'
  session: number
}

/** The outcome of the request with the same number. */
export type ResponseMessage =
  | {
      type: 'bobcat-response'
      ok: true
      request: number
    }
  | {
      type: 'bobcat-response'
      error: string
      ok: false
      request: number
    }

export type RenderWorkerMessage =
  | { type: 'bobcat-frame-rate'; fps: number | null }
  | DevtoolsClosedMessage
  | DevtoolsMessage
  | ErrorMessage
  | ExplorerMessage
  | MediaRequestMessage
  | PerformanceMessage
  | ReadyMessage
  | ResponseMessage
  | TextInputMessage
