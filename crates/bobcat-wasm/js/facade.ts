import { MediaElements } from './media.ts'
import { NativeElementTree } from './native-elements.ts'
import { parsePerformanceEntry, type LynxPerformanceEntry } from './performance.ts'
import { TextInputProxy, keyFields } from './text-input.ts'
import type {
  EditCommand,
  EditMessage,
  ExplorerMessage,
  InitMessage,
  KeyFields,
  KeyMessage,
  LoadTimingFields,
  Operation,
  PageDataFields,
  PointerDevice,
  PointerFields,
  PointerMessage,
  PointerPhase,
  RenderWorkerMessage,
  RequestFields,
  TextInputFields,
  WheelFields,
  WheelMessage,
} from './protocol.d.ts'

const MAX_RENDER_DIMENSION = 8_192
const RENDER_WORKER_URL = new URL('./render-worker.js', import.meta.url)
const THREAD_WORKER_URL = new URL('./dom-worker.js', import.meta.url).href

const POINTER_DEVICE_MOUSE = 0
const POINTER_DEVICE_TOUCH = 1
const POINTER_DEVICE_PEN = 2
const POINTER_PHASE_DOWN = 0
const POINTER_PHASE_MOVE = 1
const POINTER_PHASE_UP = 2
const POINTER_PHASE_CANCEL = 3
const WHEEL_DELTA_MODE_LINE = 1
const WHEEL_DELTA_MODE_PAGE = 2
// This embedder's policy for the browser's abstract line unit, matching the
// native reference host's `WHEEL_LINE_CSS_PX`. Core accepts CSS pixels only.
const WHEEL_LINE_CSS_PX = 40

let initialization: Promise<void> | undefined

export * from './performance.ts'

export interface PageConfig {
  defaultDisplayLinear: boolean
  defaultOverflowVisible: boolean
  enableCSSSelector: boolean
}

/**
 * What a page's `NativeModules.ExplorerModule` asks the embedding page to do.
 * The module exists only in a bobcat-wasm build with the `explorer-module`
 * cargo feature; it runs on the Render Worker, which has no `document` and no
 * `localStorage`, and sends the page these.
 *
 * - `openSchema`: open the template `schema` names — the string the page's
 *   script passed to `openSchema`, as it passed it, never only white space.
 * - `store`: store the preference `value` under `key`, from
 *   `saveThemePreferences` or `saveToLocalStorage`. Each is ECMAScript's
 *   `String()` of the argument.
 * - `notice`: show a status for a call there is nothing else to do for.
 *   `emptySchema` is an `openSchema` without a URL, `noScanner` an
 *   `openScan`.
 */
export type ExplorerRequest =
  | { kind: 'openSchema'; schema: string }
  | { kind: 'store'; key: string; value: string }
  | { kind: 'notice'; notice: 'emptySchema' | 'noScanner' }

/** What a canvas keeps for every page it loads, beyond its metrics. */
export interface BobcatCanvasOptions {
  /**
   * Opt-in Explorer requests (`ExplorerRequest`), each delivered as its
   * message arrives. Without it they are dropped.
   */
  onExplorerRequest?: (request: ExplorerRequest) => void
  /**
   * Opt-in Painter-thread frame cadence, reported over 500 ms windows while
   * frames are rendered and once as `0` after 600 ms with no rendered frames.
   * Sparse updates (e.g. 100 ms timers) report wall-clock frames/sec across
   * short idle gaps without emitting spurious `0`s, and idle views schedule
   * zero Worker rAF wakeups. This is not a count of GPU presents; `null` means
   * Worker rAF is unavailable.
   */
  onFrameRate?: (fps: number | null) => void
  /**
   * Opt-in Lynx performance entries, each as the object Lynx native's
   * `onPerformanceEvent` hands a host: a page's `loadBundle`, every pipeline
   * that carried a `__lynx_timing_flag`, and the `first-paint` and
   * `first-contentful-paint` marks. Without it no view observes anything.
   */
  onPerformanceEntry?: (entry: LynxPerformanceEntry) => void
  /**
   * Show the page as HTML elements instead of drawing it on a canvas: one
   * element per box the engine laid out, inside a shadow root of the element
   * `BobcatCanvas.create` is handed, which must then be an `HTMLElement` that
   * can have a shadow root (a `<div>`, for example) and not a canvas. The
   * engine still styles, lays out, hit-tests and scrolls; the browser paints
   * the elements and lays out the text inside each box, so line breaks can
   * differ from the canvas. Needs a package built with the
   * `native-element-render` cargo feature (`scripts/build.ts
   * --native-element-render`); without it `create` rejects.
   */
  nativeElementRender?: boolean
}

/** What one load hands the page it builds. */
export interface LoadOptions {
  /**
   * This page's init data — what `useInitData()` and `lynx.__initData` read,
   * after the card's data processor: any JSON-serializable value, which the
   * engine carries as text and never reads.
   */
  initData?: unknown
  /**
   * `lynx.__globalProps` for this page: any JSON-serializable value, which
   * the engine carries as text and never reads.
   */
  globalProps?: unknown
  /**
   * Lynx's `openTime` for this load, as `Date.now()` Unix milliseconds: when
   * the user asked for the page — clicked Load, or navigated. It is what
   * `totalFcp` starts at; without it the load reports no `totalFcp`.
   */
  openTime?: number
}

/** web-core raw-loader defaults; callers may spread this object to override. */
export const LYNX_XML_PAGE_CONFIG: Readonly<PageConfig> = Object.freeze({
  defaultDisplayLinear: false,
  defaultOverflowVisible: false,
  enableCSSSelector: true,
})

// The machine's parallelism, raw. Core turns it into a pool with the same
// heuristic and the same cap a native view gets, so this side does no
// arithmetic of its own, and the cap is not restated here.
function hardwareConcurrency(): number {
  return Math.max(1, globalThis.navigator?.hardwareConcurrency ?? 1)
}

/**
 * The screen `SystemInfo` reports, in physical pixels — web-core's own
 * algorithm: the available screen size multiplied by `devicePixelRatio`.
 *
 * This thread is the page's main thread, the only one `screen` exists on, so
 * it is measured here and sent to the Render Worker rather than read there.
 * Read once, like web-core's. A browser that answers for neither gets `NaN`s,
 * which the engine refuses: the renderer does not start.
 */
function screenPixels(): { height: number; width: number } {
  const screen = globalThis.screen
  const ratio = globalThis.devicePixelRatio
  if (!screen || typeof ratio !== 'number') {
    return { height: Number.NaN, width: Number.NaN }
  }
  return {
    height: screen.availHeight * ratio,
    width: screen.availWidth * ratio,
  }
}

/**
 * The device size of the `device-*` media features, in CSS pixels: the
 * browser's own, `screen.width` by `screen.height`. Measured here for the same
 * reason as `screenPixels`, and `NaN` where `screen` does not exist, which the
 * engine refuses. `BobcatCanvas.setDeviceSize` replaces it later.
 */
function deviceSize(): { height: number; width: number } {
  const screen = globalThis.screen
  if (!screen) {
    return { height: Number.NaN, width: Number.NaN }
  }
  return { height: screen.height, width: screen.width }
}

function asError(error: unknown): Error {
  return error instanceof Error ? error : new Error(String(error))
}

function errorMessage(error: unknown): string {
  return asError(error).message
}

function documentUrl(input: string | URL): string {
  return new URL(String(input), document.baseURI).href
}

function fontBytes(data: ArrayBuffer | Uint8Array): Uint8Array {
  if (data instanceof ArrayBuffer) {
    return new Uint8Array(data)
  }
  if (data instanceof Uint8Array) {
    return new Uint8Array(data)
  }
  throw new TypeError('BobcatCanvas.registerFonts requires an ArrayBuffer or Uint8Array')
}

function validateMetrics(
  width: number,
  height: number,
  devicePixelRatio: number,
): void {
  const physicalWidth = width * devicePixelRatio
  const physicalHeight = height * devicePixelRatio
  if (
    Number.isFinite(width) &&
    Number.isFinite(height) &&
    Number.isFinite(devicePixelRatio) &&
    width > 0 &&
    height > 0 &&
    devicePixelRatio > 0 &&
    physicalWidth <= MAX_RENDER_DIMENSION &&
    physicalHeight <= MAX_RENDER_DIMENSION
  ) {
    return
  }
  throw new TypeError(
    `Bobcat viewport metrics must be finite, positive, and no larger than ${String(MAX_RENDER_DIMENSION)} physical pixels per axis`,
  )
}

/**
 * Serializes one load's `initData` or `globalProps` into the text the engine
 * carries. `undefined` means the page gets none; anything JSON refuses is the
 * caller's mistake, reported before the load crosses the Worker boundary.
 */
function pageDataText(
  name: keyof PageDataFields,
  value: unknown,
): string | undefined {
  if (value === undefined) {
    return undefined
  }
  let text: string | undefined
  try {
    text = JSON.stringify(value)
  } catch (error) {
    throw new TypeError(
      `Bobcat ${name} must be JSON-serializable: ${errorMessage(error)}`,
    )
  }
  if (text === undefined) {
    throw new TypeError(`Bobcat ${name} must be JSON-serializable`)
  }
  return text
}

/** A `Date.now()` reading as the protocol carries one: `NaN` for none. */
function unixMillis(value: number | undefined): number {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0
    ? value
    : Number.NaN
}

/**
 * The page data fields a load message carries. One the page is given none of
 * is left out: a page given none and a page given `undefined` are the same
 * page.
 */
function pageDataFields(options: LoadOptions): PageDataFields {
  if (options === null || typeof options !== 'object') {
    throw new TypeError('Bobcat load options must be an object')
  }
  const initData = pageDataText('initData', options.initData)
  const globalProps = pageDataText('globalProps', options.globalProps)
  return {
    ...(initData === undefined ? {} : { initData }),
    ...(globalProps === undefined ? {} : { globalProps }),
  }
}

/**
 * The `ExplorerRequest` one Explorer message carries, or `undefined` for a
 * message whose fields are not the protocol's.
 */
function explorerRequest(message: ExplorerMessage): ExplorerRequest | undefined {
  switch (message.type) {
    case 'bobcat-explorer-open-schema':
      return typeof message.schema === 'string'
        ? { kind: 'openSchema', schema: message.schema }
        : undefined
    case 'bobcat-explorer-store':
      return typeof message.key === 'string' && typeof message.value === 'string'
        ? { kind: 'store', key: message.key, value: message.value }
        : undefined
    case 'bobcat-explorer-notice':
      return message.notice === 'emptySchema' || message.notice === 'noScanner'
        ? { kind: 'notice', notice: message.notice }
        : undefined
  }
}

function pointerDevice(pointerType: string): PointerDevice {
  switch (pointerType) {
    case 'touch':
      return POINTER_DEVICE_TOUCH
    case 'pen':
      return POINTER_DEVICE_PEN
    case 'mouse':
    default:
      // Real browser input names one of the three values above. Treat an empty
      // value from a constructed PointerEvent as a non-scrolling mouse rather
      // than inventing another device kind at the native boundary.
      return POINTER_DEVICE_MOUSE
  }
}

interface ActivePointer {
  device: PointerDevice
  x: number
  y: number
}

/**
 * Where a client point lands in viewport CSS px, and the scale that carries a
 * client-space length there with it.
 */
interface ViewportMapping {
  scaleX: number
  scaleY: number
  x: number
  y: number
}

/** Owns the DOM EventTarget half of the browser input bridge. */
class CanvasPointerInput {
  #active = new Map<number, ActivePointer>()
  #canvas: HTMLElement
  #disposed = false
  #height: number
  #holdsTextFocus: () => boolean
  #onRelease: () => void
  #previousTouchAction: string
  #send: (values: PointerFields) => void
  #sendKey: (values: KeyFields) => void
  #sendWheel: (values: WheelFields) => void
  #width: number

  constructor(
    canvas: HTMLElement,
    width: number,
    height: number,
    send: (values: PointerFields) => void,
    sendWheel: (values: WheelFields) => void,
    sendKey: (values: KeyFields) => void,
    onRelease: () => void,
    holdsTextFocus: () => boolean,
  ) {
    this.#canvas = canvas
    this.#height = height
    this.#holdsTextFocus = holdsTextFocus
    this.#onRelease = onRelease
    this.#previousTouchAction = canvas.style.touchAction
    this.#send = send
    this.#sendKey = sendKey
    this.#sendWheel = sendWheel
    this.#width = width

    // Transferring drawing control does not transfer the canvas's DOM events.
    // The embedder owns touch panning so the engine can arbitrate tap vs scroll.
    canvas.style.touchAction = 'none'
    canvas.addEventListener('pointerdown', this.#onPointerDown)
    canvas.addEventListener('pointermove', this.#onPointerMove)
    canvas.addEventListener('pointerup', this.#onPointerUp)
    canvas.addEventListener('pointercancel', this.#onPointerCancel)
    canvas.addEventListener('lostpointercapture', this.#onLostPointerCapture)
    // Not passive: a forwarded wheel is prevented, so the listener has to be
    // allowed to prevent it.
    canvas.addEventListener('wheel', this.#onWheel, { passive: false })
    // Keys reach the canvas only while it has focus, which takes a
    // `tabindex` the embedding page decides on; nothing is prevented.
    canvas.addEventListener('keydown', this.#onKey)
    canvas.addEventListener('keyup', this.#onKey)
    // While the text proxy holds focus, a press on the canvas must not move
    // it (and end an open composition): the engine decides whether the press
    // blurs its host, and the proxy follows the state it publishes.
    canvas.addEventListener('mousedown', this.#onMouseDown)
  }

  get width(): number {
    return this.#width
  }

  get height(): number {
    return this.#height
  }

  resize(width: number, height: number): void {
    this.#width = width
    this.#height = height
  }

  /** Ends every live sequence, so a page that survives keeps no stale one. */
  reset(): void {
    for (const [pointerId, active] of this.#active) {
      this.#releaseCapture(pointerId)
      if (!this.#disposed) {
        this.#send({
          button: -1,
          buttons: 0,
          defaultPrevented: false,
          device: active.device,
          phase: POINTER_PHASE_CANCEL,
          pointerId,
          x: active.x,
          y: active.y,
        })
      }
    }
    this.#active.clear()
  }

  dispose(): void {
    if (this.#disposed) {
      return
    }
    this.#disposed = true
    this.#canvas.removeEventListener('pointerdown', this.#onPointerDown)
    this.#canvas.removeEventListener('pointermove', this.#onPointerMove)
    this.#canvas.removeEventListener('pointerup', this.#onPointerUp)
    this.#canvas.removeEventListener('pointercancel', this.#onPointerCancel)
    this.#canvas.removeEventListener(
      'lostpointercapture',
      this.#onLostPointerCapture,
    )
    this.#canvas.removeEventListener('wheel', this.#onWheel)
    this.#canvas.removeEventListener('keydown', this.#onKey)
    this.#canvas.removeEventListener('keyup', this.#onKey)
    this.#canvas.removeEventListener('mousedown', this.#onMouseDown)
    this.reset()
    this.#canvas.style.touchAction = this.#previousTouchAction
  }

  #onPointerDown = (event: PointerEvent) => {
    if (
      this.#disposed ||
      !this.#validPointerId(event.pointerId) ||
      this.#active.has(event.pointerId)
    ) {
      return
    }
    const device = pointerDevice(event.pointerType)
    if (device === POINTER_DEVICE_MOUSE && event.button !== 0) {
      return
    }
    const message = this.#message(event, device, POINTER_PHASE_DOWN)
    if (message === undefined) {
      return
    }
    this.#active.set(event.pointerId, {
      device,
      x: message.x,
      y: message.y,
    })
    try {
      this.#canvas.setPointerCapture(event.pointerId)
    } catch {
      // Capture is an interaction guarantee, not a reason to drop the down.
      // A detached or concurrently-cancelled pointer may reject the request.
    }
    this.#send(message)
  }

  #onPointerMove = (event: PointerEvent) => {
    const active = this.#active.get(event.pointerId)
    if (this.#disposed || active === undefined) {
      return
    }
    const message = this.#message(
      event,
      active.device,
      POINTER_PHASE_MOVE,
      active,
    )
    if (message === undefined) {
      return
    }
    active.x = message.x
    active.y = message.y
    this.#send(message)
  }

  #onPointerUp = (event: PointerEvent) => {
    const active = this.#active.get(event.pointerId)
    this.#finish(event, POINTER_PHASE_UP)
    if (active !== undefined && !this.#disposed) {
      this.#onRelease()
    }
  }

  #onMouseDown = (event: MouseEvent) => {
    if (!this.#disposed && this.#holdsTextFocus()) {
      event.preventDefault()
    }
  }

  #onPointerCancel = (event: PointerEvent) => {
    this.#finish(event, POINTER_PHASE_CANCEL)
  }

  #onLostPointerCapture = (event: PointerEvent) => {
    const active = this.#active.get(event.pointerId)
    if (this.#disposed || active === undefined) {
      return
    }
    const message = this.#message(
      event,
      active.device,
      POINTER_PHASE_CANCEL,
      active,
    )
    this.#active.delete(event.pointerId)
    if (message !== undefined) {
      this.#send(message)
    }
  }

  /**
   * The browser's own W3C `key` and `code`, passed through unchanged. Only
   * keys the canvas itself has focus for come here; while the engine has an
   * editing host focused, the text proxy has focus and sends its own.
   */
  #onKey = (event: KeyboardEvent) => {
    if (this.#disposed) {
      return
    }
    this.#sendKey(keyFields(event))
  }

  #onWheel = (event: WheelEvent) => {
    if (this.#disposed) {
      return
    }
    // A ctrl-held wheel is the browser's own zoom gesture. It stays the page's:
    // nothing is forwarded, and nothing is prevented.
    if (event.ctrlKey) {
      return
    }
    // A wheel has no active sequence to fall back on, so a canvas box that
    // cannot be mapped drops the event.
    const mapped = this.#mapClient(event.clientX, event.clientY)
    if (mapped === undefined) {
      return
    }
    let deltaX: number
    let deltaY: number
    switch (event.deltaMode) {
      case WHEEL_DELTA_MODE_LINE:
        deltaX = event.deltaX * WHEEL_LINE_CSS_PX
        deltaY = event.deltaY * WHEEL_LINE_CSS_PX
        break
      case WHEEL_DELTA_MODE_PAGE:
        deltaX = event.deltaX * this.#width
        deltaY = event.deltaY * this.#height
        break
      default:
        // Pixel mode: page CSS px, which the canvas's own box carries into the
        // viewport exactly as it carries a position.
        deltaX = event.deltaX * mapped.scaleX
        deltaY = event.deltaY * mapped.scaleY
        break
    }
    if (!Number.isFinite(deltaX) || !Number.isFinite(deltaY)) {
      return
    }
    if (deltaX === 0 && deltaY === 0) {
      return
    }
    // The browser's positive delta already means "scroll offset increases",
    // which is the engine's convention too, so no sign is flipped here.
    const defaultPrevented = event.defaultPrevented === true
    // Read above, before this call: the Worker answers nothing, so the facade
    // cannot learn synchronously whether the engine consumed the scroll. The
    // canvas owns wheel scrolling outright, the way `touch-action: none`
    // makes it own touch panning.
    event.preventDefault()
    this.#sendWheel({
      defaultPrevented,
      deltaX,
      deltaY,
      x: mapped.x,
      y: mapped.y,
    })
  }

  #finish(event: PointerEvent, phase: PointerPhase): void {
    const active = this.#active.get(event.pointerId)
    if (this.#disposed || active === undefined) {
      return
    }
    const message = this.#message(event, active.device, phase, active)
    this.#active.delete(event.pointerId)
    this.#releaseCapture(event.pointerId)
    if (message !== undefined) {
      this.#send(message)
    }
  }

  #message(
    event: PointerEvent,
    device: PointerDevice,
    phase: PointerPhase,
    fallback?: ActivePointer,
  ): PointerFields | undefined {
    const mapped = this.#mapClient(event.clientX, event.clientY)
    const position = mapped ?? fallback
    if (position === undefined) {
      return undefined
    }
    return {
      button: event.button,
      buttons: event.buttons,
      defaultPrevented: event.defaultPrevented === true,
      device,
      phase,
      pointerId: event.pointerId,
      x: position.x,
      y: position.y,
    }
  }

  /**
   * Maps a client point through the canvas bounds into viewport CSS px, and
   * reports the scale that mapping applies. Nothing when the element has no
   * finite, non-empty box, or when the result is not finite.
   */
  #mapClient(clientX: number, clientY: number): ViewportMapping | undefined {
    const bounds = this.#canvas.getBoundingClientRect()
    if (
      !Number.isFinite(clientX) ||
      !Number.isFinite(clientY) ||
      !Number.isFinite(bounds.left) ||
      !Number.isFinite(bounds.top) ||
      !Number.isFinite(bounds.width) ||
      !Number.isFinite(bounds.height) ||
      bounds.width <= 0 ||
      bounds.height <= 0
    ) {
      return undefined
    }
    const scaleX = this.#width / bounds.width
    const scaleY = this.#height / bounds.height
    const x = (clientX - bounds.left) * scaleX
    const y = (clientY - bounds.top) * scaleY
    if (!Number.isFinite(x) || !Number.isFinite(y)) {
      return undefined
    }
    return { scaleX, scaleY, x, y }
  }

  #releaseCapture(pointerId: number): void {
    try {
      if (
        typeof this.#canvas.hasPointerCapture !== 'function' ||
        this.#canvas.hasPointerCapture(pointerId)
      ) {
        this.#canvas.releasePointerCapture(pointerId)
      }
    } catch {
      // The browser may already have released capture while dispatching up or
      // cancel. The sequence is complete either way.
    }
  }

  #validPointerId(pointerId: number): boolean {
    return (
      Number.isInteger(pointerId) &&
      pointerId >= 0 &&
      pointerId <= 0xffff_ffff
    )
  }
}

interface PendingRequest {
  reject: (reason: unknown) => void
  resolve: () => void
}

class RenderWorkerClient {
  #fatalError: Error | undefined
  #fatalListeners = new Set<(error: Error) => void>()
  #nextRequest = 1
  #pending = new Map<number, PendingRequest>()
  #ready: Promise<void>
  #rejectReady!: (error: Error) => void
  #resolveReady!: () => void
  #readySettled = false
  #worker: Worker
  /** The `<video>` elements of the videos the Render Worker opened. */
  #media: MediaElements
  #onExplorerRequest: BobcatCanvasOptions['onExplorerRequest']
  #onFrameRate: BobcatCanvasOptions['onFrameRate']
  #onPerformanceEntry: BobcatCanvasOptions['onPerformanceEntry']
  /** The canvas's text proxy, once the canvas exists. */
  onTextInput: ((state: TextInputFields) => void) | undefined
  /** The elements of a view shown as HTML elements. */
  nativeElements: NativeElementTree | undefined

  constructor(
    worker: Worker,
    options: Pick<
      BobcatCanvasOptions,
      'onExplorerRequest' | 'onFrameRate' | 'onPerformanceEntry'
    >,
  ) {
    this.#onExplorerRequest = options.onExplorerRequest
    this.#onFrameRate = options.onFrameRate
    this.#onPerformanceEntry = options.onPerformanceEntry
    this.#worker = worker
    this.#media = new MediaElements((message, transfer = []) => {
      if (this.#fatalError === undefined) {
        this.#worker.postMessage(message, transfer)
      }
    })
    this.#ready = new Promise((resolve, reject) => {
      this.#resolveReady = resolve
      this.#rejectReady = reject
    })

    worker.addEventListener('message', this.#onMessage)
    worker.addEventListener('messageerror', this.#onMessageError)
    worker.addEventListener('error', this.#onError)
  }

  get error(): Error | undefined {
    return this.#fatalError
  }

  get ready(): Promise<void> {
    return this.#ready
  }

  #fail(error: unknown): void {
    if (this.#fatalError !== undefined) {
      return
    }
    this.#fatalError = asError(error)
    if (!this.#readySettled) {
      this.#readySettled = true
      this.#rejectReady(this.#fatalError)
    }
    for (const pending of this.#pending.values()) {
      pending.reject(this.#fatalError)
    }
    this.#pending.clear()
    this.#worker.terminate()
    this.#media.dispose()
    for (const listener of this.#fatalListeners) {
      listener(this.#fatalError)
    }
  }

  #onError = (event: ErrorEvent) => {
    this.#fail(event.error ?? new Error(event.message))
  }

  #onMessageError = () => {
    this.#fail(new Error('Bobcat Render Worker sent an unreadable message'))
  }

  #onMessage = (event: MessageEvent) => {
    const message = event.data as RenderWorkerMessage
    if (message?.type === 'bobcat-frame-rate') {
      try {
        this.#onFrameRate?.(message.fps)
      } catch (error) {
        console.error('Bobcat frame rate callback threw', error)
      }
      return
    }
    if (message?.type === 'bobcat-performance') {
      const entry = parsePerformanceEntry(message.entry)
      if (entry === undefined) {
        console.warn('Bobcat received an unreadable performance entry', message.entry)
        return
      }
      try {
        this.#onPerformanceEntry?.(entry)
      } catch (error) {
        console.error('Bobcat performance entry callback threw', error)
      }
      return
    }
    if (message?.type === 'bobcat-text-input') {
      this.onTextInput?.(message)
      return
    }
    if (message?.type === 'bobcat-media') {
      this.#media.handle(message)
      return
    }
    if (message?.type === 'bobcat-native-elements') {
      this.nativeElements?.apply(message.ops)
      return
    }
    if (message?.type === 'bobcat-ready') {
      if (!this.#readySettled) {
        this.#readySettled = true
        this.#resolveReady()
      }
      return
    }
    if (message?.type === 'bobcat-error') {
      this.#fail(new Error(message.message))
      return
    }
    if (
      message?.type === 'bobcat-explorer-open-schema' ||
      message?.type === 'bobcat-explorer-store' ||
      message?.type === 'bobcat-explorer-notice'
    ) {
      const request = explorerRequest(message)
      if (request === undefined) {
        console.warn('Bobcat received an unreadable Explorer message', message)
        return
      }
      try {
        this.#onExplorerRequest?.(request)
      } catch (error) {
        console.error('Bobcat Explorer request callback threw', error)
      }
      return
    }
    if (message?.type !== 'bobcat-response') {
      return
    }

    const pending = this.#pending.get(message.request)
    if (pending === undefined) {
      return
    }
    this.#pending.delete(message.request)
    if (message.ok) {
      pending.resolve()
    } else {
      pending.reject(new Error(message.error))
    }
  }

  // `dispose` is the one operation without fields, so it alone may omit them.
  request(operation: 'dispose'): Promise<void>
  request<O extends Operation>(
    operation: O,
    values: RequestFields[O],
  ): Promise<void>
  request(
    operation: Operation,
    values: RequestFields[Operation] = {},
  ): Promise<void> {
    if (this.#fatalError !== undefined) {
      return Promise.reject(this.#fatalError)
    }
    const request = this.#nextRequest
    this.#nextRequest = request === 0xffff_ffff ? 1 : request + 1
    const result = new Promise<void>((resolve, reject) => {
      this.#pending.set(request, { reject, resolve })
    })
    try {
      this.#worker.postMessage({
        type: 'bobcat-request',
        operation,
        request,
        ...values,
      })
    } catch (error) {
      // The Promise executor above stored this entry synchronously.
      const pending = this.#pending.get(request)!
      this.#pending.delete(request)
      pending.reject(error)
    }
    return result
  }

  dispatchPointer(values: PointerFields): void {
    if (this.#fatalError !== undefined) {
      return
    }
    try {
      this.#worker.postMessage({
        type: 'bobcat-pointer',
        ...values,
      } satisfies PointerMessage)
    } catch (error) {
      this.#fail(error)
    }
  }

  dispatchKey(values: KeyFields): void {
    if (this.#fatalError !== undefined) {
      return
    }
    try {
      this.#worker.postMessage({
        type: 'bobcat-key',
        ...values,
      } satisfies KeyMessage)
    } catch (error) {
      this.#fail(error)
    }
  }

  dispatchEdit(command: EditCommand): void {
    if (this.#fatalError !== undefined) {
      return
    }
    try {
      this.#worker.postMessage({
        type: 'bobcat-edit',
        command,
      } satisfies EditMessage)
    } catch (error) {
      this.#fail(error)
    }
  }

  dispatchWheel(values: WheelFields): void {
    if (this.#fatalError !== undefined) {
      return
    }
    try {
      this.#worker.postMessage({
        type: 'bobcat-wheel',
        ...values,
      } satisfies WheelMessage)
    } catch (error) {
      this.#fail(error)
    }
  }

  subscribeFatal(listener: (error: Error) => void): () => boolean {
    this.#fatalListeners.add(listener)
    if (this.#fatalError !== undefined) {
      listener(this.#fatalError)
    }
    return () => this.#fatalListeners.delete(listener)
  }

  close(): void {
    const closed = new Error('Bobcat Render Worker was closed')
    for (const pending of this.#pending.values()) {
      pending.reject(closed)
    }
    this.#pending.clear()
    this.#worker.removeEventListener('message', this.#onMessage)
    this.#worker.removeEventListener('messageerror', this.#onMessageError)
    this.#worker.removeEventListener('error', this.#onError)
    this.#worker.terminate()
    this.#media.dispose()
  }
}

export default function init(): Promise<void> {
  initialization ??= Promise.resolve().then(() => {
    if (!globalThis.crossOriginIsolated) {
      throw new Error(
        'Bobcat threads require a cross-origin-isolated browsing context',
      )
    }
    if (typeof globalThis.SharedArrayBuffer !== 'function') {
      throw new Error('Bobcat threads require SharedArrayBuffer support')
    }
  })
  return initialization
}

/**
 * A Worker-owned Bobcat view attached to one HTML canvas. Active
 * `pointerdown`/`pointermove`/`pointerup`/`pointercancel` sequences on the
 * canvas, its `wheel` events, and its `keydown`/`keyup` events while it has
 * focus (give it a `tabindex` for that), are captured and forwarded to the
 * native input router automatically.
 *
 * While the page has a `contenteditable` host focused, a hidden `<textarea>`
 * appended to the canvas's document body has keyboard focus instead: its
 * keys, its `beforeinput` and its input method's compositions are the
 * host's text (`text-input.ts`).
 *
 * With `BobcatCanvasOptions.nativeElementRender` the element is any
 * `HTMLElement` that is not a canvas, and the page is shown as HTML elements
 * in its shadow root (`native-elements.ts`); input reaches the engine the
 * same way.
 */
export class BobcatCanvas {
  #client: RenderWorkerClient
  #disposed = false
  #fatalError: Error | undefined
  /**
   * Lynx's `containerInitStart`/`End`: `create` from its call to its
   * Worker's ready, as `Date.now()` readings. A canvas is initialized once,
   * so only its first load reports them; a later page reuses the container
   * and reports none rather than marks from long before it was opened.
   */
  #containerInit: { start: number; end: number } | undefined
  #nativeElements: NativeElementTree | undefined
  #pointerInput: CanvasPointerInput
  #textInput: TextInputProxy
  #unsubscribeFatal: () => void

  onerror: ((error: Error) => void) | null = null

  private constructor(
    client: RenderWorkerClient,
    canvas: HTMLElement,
    width: number,
    height: number,
    containerInit: { start: number; end: number },
    nativeElements: NativeElementTree | undefined,
  ) {
    this.#client = client
    this.#containerInit = containerInit
    this.#nativeElements = nativeElements
    const pointerInput = new CanvasPointerInput(
      canvas,
      width,
      height,
      (values) => client.dispatchPointer(values),
      (values) => client.dispatchWheel(values),
      (values) => client.dispatchKey(values),
      () => this.#textInput.press(),
      () => this.#textInput.holdsFocus,
    )
    this.#pointerInput = pointerInput
    this.#textInput = new TextInputProxy({
      canvasBounds: () => canvas.getBoundingClientRect(),
      createTextarea: () => {
        const textarea = canvas.ownerDocument.createElement('textarea')
        canvas.ownerDocument.body.append(textarea)
        return textarea
      },
      // Only a canvas the embedding page made focusable takes keys of its
      // own; any other leaves focus where the textarea's blur puts it.
      focusCanvas: () => {
        if (canvas.tabIndex >= 0) {
          canvas.focus({ preventScroll: true })
        }
      },
      sendEdit: (command) => client.dispatchEdit(command),
      sendKey: (values) => client.dispatchKey(values),
      viewport: () => ({
        height: pointerInput.height,
        width: pointerInput.width,
      }),
    })
    client.onTextInput = (state) => this.#textInput.update(state)
    this.#unsubscribeFatal = client.subscribeFatal((error) => {
      this.#fatalError = error
      this.#pointerInput.dispose()
      this.#textInput.dispose()
      if (typeof this.onerror === 'function') {
        this.onerror(error)
      }
    })
  }

  static async create(
    canvas: HTMLElement,
    width: number,
    height: number,
    devicePixelRatio: number,
    pageConfig: PageConfig,
    options: BobcatCanvasOptions = {},
  ): Promise<BobcatCanvas> {
    const containerInitStart = Date.now()
    await init()
    if (options === null || typeof options !== 'object') {
      throw new TypeError('BobcatCanvas.create options must be an object')
    }
    const nativeElementRender = options.nativeElementRender === true
    if (nativeElementRender) {
      if (
        typeof globalThis.HTMLElement !== 'function' ||
        !(canvas instanceof globalThis.HTMLElement) ||
        (typeof globalThis.HTMLCanvasElement === 'function' &&
          canvas instanceof globalThis.HTMLCanvasElement)
      ) {
        throw new TypeError(
          'BobcatCanvas.create with nativeElementRender requires an HTMLElement that is not a canvas',
        )
      }
    } else {
      if (
        typeof globalThis.HTMLCanvasElement !== 'function' ||
        !(canvas instanceof globalThis.HTMLCanvasElement)
      ) {
        throw new TypeError('BobcatCanvas.create requires an HTMLCanvasElement')
      }
      if (typeof canvas.transferControlToOffscreen !== 'function') {
        throw new Error('This browser does not support OffscreenCanvas transfer')
      }
    }
    if (pageConfig === null || typeof pageConfig !== 'object') {
      throw new TypeError('BobcatCanvas.create pageConfig must be an object')
    }
    validateMetrics(width, height, devicePixelRatio)
    const config = {
      defaultDisplayLinear: pageConfig.defaultDisplayLinear,
      defaultOverflowVisible: pageConfig.defaultOverflowVisible,
      enableCSSSelector: pageConfig.enableCSSSelector,
    }
    for (const [name, value] of Object.entries(config)) {
      if (typeof value !== 'boolean') {
        throw new TypeError(`Bobcat pageConfig.${name} must be a boolean`)
      }
    }

    const screen = screenPixels()
    const device = deviceSize()

    const offscreen =
      !nativeElementRender && canvas instanceof globalThis.HTMLCanvasElement
        ? canvas.transferControlToOffscreen()
        : undefined
    const surface: Pick<InitMessage, 'canvas' | 'nativeElementRender'> =
      offscreen === undefined ? { nativeElementRender: true } : { canvas: offscreen }
    let client: RenderWorkerClient | undefined
    let worker: Worker | undefined
    let nativeElements: NativeElementTree | undefined
    try {
      worker = new Worker(RENDER_WORKER_URL, {
        name: 'bobcat-render',
        type: 'module',
      })
      client = new RenderWorkerClient(worker, options)
      if (nativeElementRender) {
        nativeElements = new NativeElementTree(canvas, width, height, document.baseURI)
        client.nativeElements = nativeElements
      }
      worker.postMessage(
        {
          type: 'bobcat-init',
          ...surface,
          config,
          deviceHeight: device.height,
          devicePixelRatio,
          deviceWidth: device.width,
          height,
          hardwareConcurrency: hardwareConcurrency(),
          measureFrameRate: options.onFrameRate !== undefined,
          observePerformance: options.onPerformanceEntry !== undefined,
          screenPixelHeight: screen.height,
          screenPixelWidth: screen.width,
          workerUrl: THREAD_WORKER_URL,
          width,
        } satisfies InitMessage,
        offscreen === undefined ? [] : [offscreen],
      )
      await client.ready
    } catch (error) {
      nativeElements?.dispose()
      client?.close()
      worker?.terminate()
      throw new Error(
        `Bobcat Canvas initialization failed; replace the canvas before retrying: ${errorMessage(error)}`,
        { cause: error },
      )
    }
    return new BobcatCanvas(
      client,
      canvas,
      width,
      height,
      {
        start: containerInitStart,
        end: Date.now(),
      },
      nativeElements,
    )
  }

  get error(): Error | undefined {
    return this.#fatalError
  }

  #request<O extends Operation>(
    operation: O,
    values: RequestFields[O],
  ): Promise<void> {
    if (this.#disposed) {
      return Promise.reject(new Error('This BobcatCanvas has been disposed'))
    }
    if (this.#fatalError !== undefined) {
      return Promise.reject(this.#fatalError)
    }
    return this.#client.request(operation, values)
  }

  /**
   * The page a load is about to show: the URL an image source of a view shown as HTML
   * elements resolves against.
   */
  #showing(url: string): void {
    if (this.#nativeElements !== undefined) {
      this.#nativeElements.baseUrl = url
    }
  }

  /** The marks this side knows for one load: see `LoadTimingFields`. */
  #loadTiming(options: LoadOptions): LoadTimingFields {
    const container = this.#containerInit
    this.#containerInit = undefined
    return {
      openTime: unixMillis(options?.openTime),
      containerInitStart: unixMillis(container?.start),
      containerInitEnd: unixMillis(container?.end),
    }
  }

  /**
   * Fetch a page's author stylesheets and its main-thread entry script, then
   * show it.
   *
   * The entry is a raw ES module, run as it was fetched: nothing is prepended
   * to it, so it imports what it uses — `lynx` and the rest from
   * `bobcat:runtime`, the Element PAPI from `bobcat:element` — itself. A
   * compiled card goes through `loadTemplate` or `loadZip`, and an XML
   * envelope through `loadLynxXml`, which give its scripts those imports.
   *
   * A native view is its page, so this builds a fresh one and drops the view
   * before it. Stylesheets cascade in the order given and all mount before the
   * entry script runs. The Promise resolves after Bobcat's boot sequence and
   * rejects on fetch, VM initialization, or evaluation failure, leaving the
   * previous page running if the fetch was what failed. Relative URLs resolve
   * against this document's base URL. Nothing here imposes a deadline.
   *
   * `options.initData` becomes the page's init data, `options.globalProps`
   * its `lynx.__globalProps`, and `options.openTime` its Lynx `openTime`.
   */
  async load(
    url: string | URL,
    styleSheetUrls: readonly (string | URL)[] = [],
    options: LoadOptions = {},
  ): Promise<void> {
    if (!Array.isArray(styleSheetUrls)) {
      throw new TypeError('BobcatCanvas.load styleSheetUrls must be an array')
    }
    this.#pointerInput.reset()
    this.#textInput.reset()
    const entryUrl = documentUrl(url)
    this.#showing(entryUrl)
    await this.#request('load', {
      ...pageDataFields(options),
      styleSheetUrls: styleSheetUrls.map(documentUrl),
      timing: this.#loadTiming(options),
      url: entryUrl,
    })
  }

  /**
   * Fetch, parse, and show a single-file Lynx XML source envelope: the same
   * load as `load()`, with the envelope's sections as the sources. Its
   * optional background script runs as a module in the page's BTS worker
   * after the main-thread entry loads, with `lynx.getCoreContext()`
   * available. Unlike `load()`'s raw entry, both scripts are card bodies:
   * each has its thread's `lynx`, `console` and the rest in scope without
   * importing them, the main-thread script the Element PAPI too, and the
   * background script the `module` and `exports` of web-core's chunk
   * wrapper. Page configuration remains the host's `BobcatCanvas.create`
   * choice; `LYNX_XML_PAGE_CONFIG` supplies web-core's raw-loader defaults.
   */
  async loadLynxXml(url: string | URL, options: LoadOptions = {}): Promise<void> {
    this.#pointerInput.reset()
    this.#textInput.reset()
    const entryUrl = documentUrl(url)
    this.#showing(entryUrl)
    await this.#request('loadLynxXml', {
      ...pageDataFields(options),
      timing: this.#loadTiming(options),
      url: entryUrl,
    })
  }

  /**
   * Fetch, decode, and show a binary web bundle (root entry). Uses the
   * container's page configuration and resolves relative resources against
   * its response URL. A native `.lynx.bundle` is rejected by the shared
   * parser.
   */
  async loadTemplate(url: string | URL, options: LoadOptions = {}): Promise<void> {
    this.#pointerInput.reset()
    this.#textInput.reset()
    const entryUrl = documentUrl(url)
    this.#showing(entryUrl)
    await this.#request('loadTemplate', {
      ...pageDataFields(options),
      timing: this.#loadTiming(options),
      url: entryUrl,
    })
  }

  /**
   * Decode local ZIP bytes with bobcat-source and load the selected entry.
   * `entryUrl` must be absolute: its decoded pathname selects the member and
   * its origin maps the ZIP resources. XML is strict UTF-8; binary bundles
   * require root. The shared loader limits input to 64 MiB, output to 128 MiB,
   * and 4096 entries.
   */
  async loadZip(
    data: ArrayBuffer | Uint8Array,
    entryUrl: string | URL,
    options: LoadOptions = {},
  ): Promise<void> {
    if (!(data instanceof ArrayBuffer) && !(data instanceof Uint8Array)) {
      throw new TypeError('BobcatCanvas.loadZip requires an ArrayBuffer or Uint8Array')
    }
    if (data.byteLength > 64 * 1024 * 1024) {
      throw new RangeError('ZIP exceeds the 64 MiB compressed size limit')
    }
    this.#pointerInput.reset()
    this.#textInput.reset()
    this.#showing(String(entryUrl))
    await this.#request('loadZip', {
      ...pageDataFields(options),
      bytes: new Uint8Array(data),
      timing: this.#loadTiming(options),
      url: String(entryUrl),
    })
  }

  /** Retain font faces for every page this canvas loads. Call before a load. */
  async registerFonts(data: ArrayBuffer | Uint8Array): Promise<void> {
    await this.#request('registerFonts', { bytes: fontBytes(data) })
  }

  /**
   * Map CSS system-ui, sans-serif, and serif to a family for every page this
   * canvas loads. A name nothing provides makes the next load reject.
   */
  async setDefaultFontFamily(family: string): Promise<void> {
    if (typeof family !== 'string' || family.trim() === '') {
      throw new TypeError(
        'BobcatCanvas.setDefaultFontFamily requires a non-empty family name',
      )
    }
    await this.#request('setDefaultFontFamily', {
      family: family.trim(),
    })
  }

  /**
   * Retain font faces every script falls back to, for every page this canvas
   * loads: they shape the text no family of its own font-family covers. Call
   * before a load.
   */
  async registerFallbackFonts(data: ArrayBuffer | Uint8Array): Promise<void> {
    await this.#request('registerFallbackFonts', { bytes: fontBytes(data) })
  }

  /**
   * Name the language of every page this canvas loads, as a BCP-47 tag such
   * as `zh-Hant` or `ja`: what the per-script font fallback is asked with, so
   * a Han character no family of its own font-family covers is set in the
   * face that language calls for. A tag that is not a language makes the
   * next load reject. Call before a load.
   */
  async setLocale(tag: string): Promise<void> {
    if (typeof tag !== 'string' || tag.trim() === '') {
      throw new TypeError('BobcatCanvas.setLocale requires a non-empty tag')
    }
    await this.#request('setLocale', { tag: tag.trim() })
  }

  async resize(
    width: number,
    height: number,
    devicePixelRatio: number,
  ): Promise<void> {
    validateMetrics(width, height, devicePixelRatio)
    // Messages from one Window reach the Worker in order: updating the input
    // map before posting resize means a following pointer is expressed in the
    // viewport the Worker will install before it dispatches that pointer.
    this.#pointerInput.resize(width, height)
    this.#nativeElements?.resize(width, height)
    this.#textInput.reposition()
    await this.#request('resize', { devicePixelRatio, height, width })
  }

  /**
   * Replaces the device size the `device-width`, `device-height` and
   * `device-aspect-ratio` media features evaluate against, in CSS pixels.
   * The page decides it: the browser's screen, which `create` measures, the
   * viewport, as Lynx native evaluates them, or any other size. `SystemInfo`
   * keeps the values it started with.
   */
  async setDeviceSize(width: number, height: number): Promise<void> {
    if (
      !Number.isFinite(width) ||
      !Number.isFinite(height) ||
      width <= 0 ||
      height <= 0
    ) {
      throw new TypeError(
        'BobcatCanvas.setDeviceSize requires a finite, positive width and height',
      )
    }
    await this.#request('setDeviceSize', { height, width })
  }

  /** Releases pointer capture/listeners and terminates the Render Worker. */
  async dispose(): Promise<void> {
    if (this.#disposed) {
      return
    }
    this.#disposed = true
    this.#pointerInput.dispose()
    this.#textInput.dispose()
    try {
      if (this.#fatalError === undefined) {
        await this.#client.request('dispose')
      }
    } finally {
      this.#unsubscribeFatal()
      this.#client.close()
      this.#nativeElements?.dispose()
    }
  }
}
