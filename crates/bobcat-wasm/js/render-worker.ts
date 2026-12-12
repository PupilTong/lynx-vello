import initWasm, {
  BobcatRenderer,
  deliverMediaEvent,
  deliverMediaFrame,
} from '../pkg/bobcat_wasm.js'
import { createDisplayFrames } from './display-frame.ts'
import { createFrameRateTracker, type FrameRateTracker } from './frame-rate.ts'
import type {
  EditCommand,
  ExplorerMessage,
  FacadeMessage,
  InitMessage,
  LoadTimingFields,
  MediaRequestMessage,
  RenderWorkerMessage,
  RequestMessage,
  TextInputFields,
} from './protocol.d.ts'

declare const self: DedicatedWorkerGlobalScope

// Set by `initialize` and cleared by the `dispose` request. The page loop
// and the callbacks inside a request run only while it is set; TypeScript
// does not carry a check on a module variable into another function, so
// they read it with `!`.
let renderer: BobcatRenderer | undefined
let running = false
let initialized = false
let scriptCompletion: Promise<void> | undefined
let engineEventGeneration = 0
let requestQueue: Promise<void> = Promise.resolve()
let frameRateTracker: FrameRateTracker | undefined
// Whether the page asked for performance entries. When it did not, no view
// observes anything and no `setExtraTiming` is sent either.
let observePerformance = false

const MAX_SCRIPT_BYTES = 16 * 1024 * 1024
const MAX_STYLE_SHEET_BYTES = 16 * 1024 * 1024
const MAX_LYNX_XML_BYTES = 16 * 1024 * 1024

interface FetchedSource {
  bytes: Uint8Array
  url: string
}

// `BobcatRenderer.registerLynxXml` returns an untyped array; its Rust
// documentation names the slots.
type LynxXmlRegistration = [
  mainThreadScriptUrl: string,
  styleSheetUrl: string | null,
  backgroundThreadScriptUrl: string | null,
  compatibilityWarnings: string[],
]

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function postResponse(request: number, ok: boolean, error?: unknown): void {
  if (ok) {
    self.postMessage({
      type: 'bobcat-response',
      ok,
      request,
    } satisfies RenderWorkerMessage)
  } else {
    self.postMessage({
      type: 'bobcat-response',
      error: errorMessage(error),
      ok,
      request,
    } satisfies RenderWorkerMessage)
  }
}

function stopFrameRate(): void {
  frameRateTracker?.stop()
  frameRateTracker = undefined
}

function reportFatal(error: unknown): void {
  running = false
  stopFrameRate()
  self.postMessage({
    type: 'bobcat-error',
    message: errorMessage(error),
  } satisfies RenderWorkerMessage)
}

// The Worker's rendering clock: while the engine owes the
// timeline another frame it draws at the display's rate, because drawing
// faster than the compositor shows is waste. `requestAnimationFrame` is that
// rate where a Worker is given one; a frame-interval timer stands in where it
// is not. The canvas's document visibility is recorded on it as each
// `bobcat-visibility` arrives, outside the request queue: going hidden ends a
// wait for a display frame, showing the document ends a wait for the engine
// begun while it was hidden, and while it is hidden the loop waits for no
// display frame (`display-frame.ts`). The page loops give the painter the
// recorded visibility before each pump (`pumpPage`), at points where no load
// holds the renderer: a load advances the generation before it borrows the
// renderer, `servePage` checks the generation after each wait, and
// `waitForScriptCompletion` starts only after a load has returned and ends
// before the next one starts. The visibility therefore reaches the painter at
// the loop's next turn, also while a load waits in the request queue.
const FRAME_INTERVAL_MS = 16
const displayFrames = createDisplayFrames(self, FRAME_INTERVAL_MS)

// One durable wakeup carries everything the engine has to say: a lifecycle
// event to drain and a frame to draw. A commit resolves it and the same
// Worker turn presents — no frame clock stands between the two. The clock is
// only ever the continuation's: a frame the painter still owes — an
// animation, a swap chain that had no image to give, a commit the view holds
// for the painter's next frame post, which only a `vsync` posts — is taken at
// this display's rate, and the engine names no interval for it. While the
// document is hidden the loop waits for the engine, or for the document to be
// shown, whatever the painter owes, and the page goes on loading. A realm
// timer is not this loop's to wait out either: the engine waits its own out
// and arms this signal when the round it ran commits.
async function nextEngineWakeup(): Promise<number | undefined> {
  if (displayFrames.waitsForFrame(() => renderer!.owesFrame())) {
    return await displayFrames.next()
  }
  frameRateTracker?.markIdle()
  await displayFrames.waitForEngine(renderer!.waitForEngineEvent())
  return undefined
}

function applyOcclusion(): void {
  const occluded = displayFrames.takeOcclusion()
  if (occluded !== undefined) {
    renderer!.setOccluded(occluded)
  }
}

function pumpPage(): boolean {
  applyOcclusion()
  return renderer!.pump()
}

// One Explorer message, built by the engine's `ExplorerModule` on this
// Worker, on its way to the page (`js/protocol.d.ts`).
function postExplorerMessage(message: ExplorerMessage): void {
  self.postMessage(message satisfies RenderWorkerMessage)
}

// The view's newest `TextInputState`, built by the engine as the protocol's
// `TextInputFields`, on its way to the facade's `<textarea>` proxy.
function postTextInputState(fields: TextInputFields): void {
  self.postMessage({
    ...fields,
    type: 'bobcat-text-input',
  } satisfies RenderWorkerMessage)
}

// One performance entry, written by the engine as Lynx's
// `onPerformanceEvent` JSON on this Worker; the facade parses it.
function postPerformanceEntry(entry: string): void {
  self.postMessage({
    entry,
    type: 'bobcat-performance',
  } satisfies RenderWorkerMessage)
}

// One instruction for a video the engine opened, on its way to the
// facade's `<video>` (`js/media.ts`). An open's bytes are a copy the engine
// made for this message, so their buffer is transferred.
function postMediaRequest(message: MediaRequestMessage): void {
  const transfer =
    message.op === 'open' && message.bytes !== null ? [message.bytes.buffer] : []
  self.postMessage(message satisfies RenderWorkerMessage, transfer)
}

// One `bobcat-edit` as the engine's flat call: the command's name, its text,
// and two numbers whose meaning the name decides (`src/text_input.rs`).
function applyEdit(command: EditCommand): void {
  switch (command.kind) {
    case 'setComposition':
      renderer!.edit(
        command.kind,
        command.text,
        command.selectionStart,
        command.selectionEnd,
      )
      break
    case 'commitText':
      renderer!.edit(command.kind, command.text, command.relativeCursor, 0)
      break
    case 'finishComposition':
      renderer!.edit(command.kind, undefined, command.keepSelection ? 1 : 0, 0)
      break
    case 'insert':
      renderer!.edit(command.kind, command.text, 0, 0)
      break
    default:
      renderer!.edit(command.kind, undefined, 0, 0)
      break
  }
}

async function initialize(message: InitMessage): Promise<void> {
  if (initialized) {
    throw new Error('Bobcat Render Worker was initialized more than once')
  }
  initialized = true
  displayFrames.setHidden(message.hidden)
  await initWasm()
  renderer = await BobcatRenderer.create(
    message.canvas,
    message.width,
    message.height,
    message.devicePixelRatio,
    message.screenPixelWidth,
    message.screenPixelHeight,
    message.deviceWidth,
    message.deviceHeight,
    message.workerUrl,
    message.hardwareConcurrency,
    message.config.defaultDisplayLinear,
    message.config.defaultOverflowVisible,
    message.config.enableCSSSelector,
    postExplorerMessage,
    postTextInputState,
    message.observePerformance ? postPerformanceEntry : undefined,
    postMediaRequest,
  )
  applyOcclusion()
  observePerformance = message.observePerformance
  running = true
  if (message.measureFrameRate) {
    const report = (fps: number | null): void => {
      self.postMessage({ type: 'bobcat-frame-rate', fps } satisfies RenderWorkerMessage)
    }
    if (typeof self.requestAnimationFrame === 'function') {
      frameRateTracker = createFrameRateTracker(report)
    } else {
      report(null)
    }
  }
  self.postMessage({ type: 'bobcat-ready' } satisfies RenderWorkerMessage)
}

function absoluteUrl(input: string): string {
  // The UI facade resolves relative URLs against document.baseURI. A Worker
  // cannot reconstruct that base and must reject accidental relative input.
  return new URL(String(input)).href
}

// The Render Worker applies the browser's URL, fetch, CORS, cache and
// credentials policy; registration is the caller's, so a page's bytes reach
// the engine's registry only once every one of its sources has arrived.
async function fetchSource(
  kind: string,
  url: string,
  limit: number,
): Promise<FetchedSource> {
  const response = await fetch(absoluteUrl(url))
  if (!response.ok) {
    throw new Error(
      `Could not fetch ${kind} ${response.url || url}: ${String(response.status)} ${response.statusText}`,
    )
  }
  return {
    bytes: await readBoundedBytes(response, limit),
    url: response.url || absoluteUrl(url),
  }
}

// Fetch the complete source once, then use the platform default decoder:
// UTF-8 with replacement for malformed byte sequences, matching web-core's
// raw Lynx XML loader. Shared parsing and section mapping remain in Rust's
// bobcat-source adapter.
async function fetchLynxXml(
  url: string,
): Promise<{ source: string; url: string }> {
  const requestedUrl = absoluteUrl(url)
  const response = await fetch(requestedUrl)
  if (response.status !== 200) {
    throw new Error(
      `Could not fetch Lynx XML ${response.url || url}: expected HTTP status 200, received ${String(response.status)} ${response.statusText}`,
    )
  }
  const bytes = await readBoundedBytes(response, MAX_LYNX_XML_BYTES)
  return {
    source: new TextDecoder().decode(bytes),
    url: response.url || requestedUrl,
  }
}

async function readBoundedBytes(
  response: Response,
  limit: number,
): Promise<Uint8Array> {
  const declaredLength = Number(response.headers.get('content-length'))
  if (Number.isFinite(declaredLength) && declaredLength > limit) {
    throw new Error(`Response exceeds the ${String(limit)} byte limit`)
  }

  if (response.body === null) {
    const bytes = new Uint8Array(await response.arrayBuffer())
    if (bytes.byteLength > limit) {
      throw new Error(`Response exceeds the ${String(limit)} byte limit`)
    }
    return bytes
  }

  const reader = response.body.getReader()
  const chunks: Uint8Array[] = []
  let length = 0
  try {
    while (true) {
      const { done, value } = await reader.read()
      if (done) {
        break
      }
      length += value.byteLength
      if (length > limit) {
        await reader.cancel('Bobcat response exceeded its byte limit')
        throw new Error(`Response exceeds the ${String(limit)} byte limit`)
      }
      chunks.push(value)
    }
  } finally {
    reader.releaseLock()
  }

  const bytes = new Uint8Array(length)
  let offset = 0
  for (const chunk of chunks) {
    bytes.set(chunk, offset)
    offset += chunk.byteLength
  }
  return bytes
}

async function waitForScriptCompletion(): Promise<void> {
  while (running && renderer !== undefined && !pumpPage()) {
    const vsyncTimestamp = await nextEngineWakeup()
    if (vsyncTimestamp !== undefined && running && renderer !== undefined) {
      renderer.vsync()
      frameRateTracker?.recordFrame(vsyncTimestamp)
    }
  }
  if (!running || renderer === undefined) {
    throw new Error('Bobcat was disposed before the script completed')
  }
}

// The page's whole life after boot: every wakeup drains the engine's events
// and draws the frame it asked for.
async function servePage(generation: number): Promise<void> {
  const isCurrent = () =>
    running && renderer !== undefined && generation === engineEventGeneration
  while (isCurrent()) {
    const vsyncTimestamp = await nextEngineWakeup()
    if (isCurrent()) {
      if (vsyncTimestamp !== undefined) {
        renderer!.vsync()
        frameRateTracker?.recordFrame(vsyncTimestamp)
      }
      pumpPage()
    }
  }
}

function trackScriptCompletion(request: number): void {
  const generation = engineEventGeneration
  const completion = waitForScriptCompletion()
  scriptCompletion = completion
  void completion.then(
    () => postResponse(request, true),
    (error: unknown) => postResponse(request, false, error),
  )
  // Construction returns a loading view. Normal pump turns service its
  // resource requests and deliver either ScriptFinished or StartupFailed.
  // A failed page remains replaceable, so its event loop stays available.
  void completion
    .catch(() => undefined)
    .then(() => servePage(generation))
    .catch(reportFatal)
}

// Lynx's `prepareTemplateStart`/`End` for one load: from the moment this
// Worker takes the request to the moment its sources are fetched and
// registered, just before the view is built. The fetch runs here, not on the
// page's thread, so this is where it is timed; `Date.now()` reads the same
// wall clock on both. A ZIP's bytes arrive already read, so its span is the
// registration alone.
interface PrepareTiming {
  start: number
  end: number
}

// The host's five marks, once the view exists to take them. A load entry the
// engine already reported is reported again with `fcp` and `totalFcp`.
function reportExtraTiming(timing: LoadTimingFields, prepare: PrepareTiming): void {
  if (!observePerformance) return
  renderer!.setExtraTiming(
    timing.openTime,
    timing.containerInitStart,
    timing.containerInitEnd,
    prepare.start,
    prepare.end,
  )
}

// A view is its page: its sources are construction inputs, so loading a page
// builds a fresh native view and drops the previous one. Sources are fetched
// and registered before that happens, so a load that cannot fetch leaves the
// running page untouched.
async function replaceNativeView(
  request: number,
  load: () => Promise<void>,
  timing: LoadTimingFields,
  prepare: PrepareTiming,
): Promise<void> {
  if (scriptCompletion !== undefined) {
    try {
      await scriptCompletion
    } catch {
      // A failed page is still replaceable by the next submission.
    }
  }
  scriptCompletion = undefined
  // Advancing the generation first is what keeps the outgoing page's wakeup
  // loop off the renderer while the load owns its mutable borrow.
  engineEventGeneration += 1
  try {
    await load()
  } catch (error) {
    // A template parse failure leaves the previous native view alive. Resume
    // its event loop after advancing the generation for this attempted load.
    void servePage(engineEventGeneration).catch(reportFatal)
    throw error
  }
  reportExtraTiming(timing, prepare)
  trackScriptCompletion(request)
}

async function dispatchRequest(message: RequestMessage): Promise<void> {
  if (renderer === undefined) {
    throw new Error('Bobcat Render Worker is not initialized')
  }

  const { operation, request } = message
  // The span ends when the operation's sources are in hand: before the
  // view is built, and before waiting out the previous page's boot.
  const prepareStart = Date.now()
  const prepare = (): PrepareTiming => ({ start: prepareStart, end: Date.now() })
  switch (operation) {
    case 'loadZip': {
      await replaceNativeView(
        request,
        () =>
          renderer!.loadZip(
            message.url,
            message.bytes,
            message.initData,
            message.globalProps,
          ),
        message.timing,
        prepare(),
      )
      break
    }
    case 'loadTemplate': {
      const entry = await fetchSource('template', message.url, MAX_SCRIPT_BYTES)
      await replaceNativeView(
        request,
        () =>
          renderer!.loadTemplate(
            entry.url,
            entry.bytes,
            message.initData,
            message.globalProps,
          ),
        message.timing,
        prepare(),
      )
      break
    }
    case 'load': {
      const sheets: FetchedSource[] = []
      for (const url of message.styleSheetUrls) {
        sheets.push(await fetchSource('stylesheet', url, MAX_STYLE_SHEET_BYTES))
      }
      const entry = await fetchSource('script', message.url, MAX_SCRIPT_BYTES)
      // Raw script loads register CSS text; loadTemplate delegates bundled
      // StyleInfo registration to the shared source adapter instead.
      const styleSheetUrls = sheets.map((sheet) =>
        renderer!.registerStyleSheet(sheet.url, sheet.bytes),
      )
      // The entry is registered verbatim. A raw script is neither a Lynx nor
      // a web-core product, so nothing prepends the imports a card's body is
      // given: it imports what it uses from `bobcat:runtime` and
      // `bobcat:element` itself.
      const entryUrl = renderer.registerScript(entry.url, entry.bytes)
      await replaceNativeView(
        request,
        () =>
          renderer!.load(
            entryUrl,
            styleSheetUrls,
            undefined,
            message.initData,
            message.globalProps,
          ),
        message.timing,
        prepare(),
      )
      break
    }
    case 'loadLynxXml': {
      const { source, url } = await fetchLynxXml(message.url)
      const [
        mainThreadScriptUrl,
        styleSheetUrl,
        backgroundThreadScriptUrl,
        compatibilityWarnings,
      ] = renderer.registerLynxXml(url, source) as LynxXmlRegistration
      for (const warning of compatibilityWarnings) {
        console.warn(`Bobcat source warning: ${warning}`)
      }
      await replaceNativeView(
        request,
        () =>
          renderer!.load(
            mainThreadScriptUrl,
            styleSheetUrl === null ? [] : [styleSheetUrl],
            backgroundThreadScriptUrl,
            message.initData,
            message.globalProps,
          ),
        message.timing,
        prepare(),
      )
      break
    }
    case 'registerFonts':
      renderer.registerFonts(message.bytes)
      postResponse(request, true)
      break
    case 'setDefaultFontFamily':
      renderer.setDefaultFontFamily(message.family)
      postResponse(request, true)
      break
    case 'registerFallbackFonts':
      renderer.registerFallbackFonts(message.bytes)
      postResponse(request, true)
      break
    case 'setDeviceSize':
      renderer.setDeviceSize(message.width, message.height)
      postResponse(request, true)
      break
    case 'setLocale':
      renderer.setLocale(message.tag)
      postResponse(request, true)
      break
    case 'resize':
      renderer.resize(
        message.width,
        message.height,
        message.devicePixelRatio,
      )
      postResponse(request, true)
      break
    case 'dispose':
      running = false
      stopFrameRate()
      await renderer.dispose()
      renderer.free()
      renderer = undefined
      postResponse(request, true)
      self.close()
      break
    default:
      throw new Error(`Unknown Bobcat Render Worker operation: ${operation}`)
  }
}

self.addEventListener('message', (event) => {
  const message = event.data as FacadeMessage
  if (message?.type === 'bobcat-init') {
    void (async () => {
      try {
        await initialize(message)
      } catch (error) {
        reportFatal(error)
      }
    })()
  } else if (message?.type === 'bobcat-pointer') {
    const dispatch = () => {
      if (!running || renderer === undefined) {
        return
      }
      try {
        // No timestamp: core stamps the event's arrival from the same clock
        // its frames read, so nothing has to agree on a time origin.
        renderer.dispatchPointer(
          message.x,
          message.y,
          message.pointerId,
          message.device,
          message.phase,
          message.button,
          message.buttons,
          message.defaultPrevented,
        )
      } catch (error) {
        reportFatal(error)
      }
    }
    // Input shares the facade-operation queue so it cannot re-enter the Wasm
    // wrapper while an async native-view load owns its mutable borrow.
    requestQueue = requestQueue.then(dispatch)
  } else if (message?.type === 'bobcat-wheel') {
    const dispatch = () => {
      if (!running || renderer === undefined) {
        return
      }
      try {
        renderer.dispatchWheel(
          message.x,
          message.y,
          message.deltaX,
          message.deltaY,
          message.defaultPrevented,
        )
      } catch (error) {
        reportFatal(error)
      }
    }
    // The same queue as pointer input, for the same reason.
    requestQueue = requestQueue.then(dispatch)
  } else if (message?.type === 'bobcat-key') {
    const dispatch = () => {
      if (!running || renderer === undefined) {
        return
      }
      try {
        renderer.dispatchKey(
          message.key,
          message.code,
          message.down,
          message.repeat,
          message.modifiers,
        )
      } catch (error) {
        reportFatal(error)
      }
    }
    // The same queue as pointer input, for the same reason.
    requestQueue = requestQueue.then(dispatch)
  } else if (message?.type === 'bobcat-edit') {
    const dispatch = () => {
      if (!running || renderer === undefined) {
        return
      }
      try {
        applyEdit(message.command)
      } catch (error) {
        reportFatal(error)
      }
    }
    // The same queue as key input, so a `keydown` the facade posted first
    // reaches the engine first, and for the same reason as pointer input.
    requestQueue = requestQueue.then(dispatch)
  } else if (message?.type === 'bobcat-visibility') {
    displayFrames.setHidden(message.hidden)
  } else if (message?.type === 'bobcat-media-frame') {
    // Outside the request queue: a frame touches only its video's picture,
    // never the renderer a load may be borrowing, and waiting would hold a
    // decoder buffer for nothing. A frame of a video closed since is closed
    // there.
    deliverMediaFrame(message.player, message.frame)
  } else if (message?.type === 'bobcat-media-event') {
    // Outside the request queue for the same reason: a report is kept for
    // the host's next turn, which it wakes.
    if (message.event === 'firstframe') {
      deliverMediaEvent(message.player, message.event, message.width, message.height, message.duration, '', '')
    } else if (message.event === 'error') {
      deliverMediaEvent(message.player, message.event, 0, 0, 0, message.kind, message.message)
    } else {
      deliverMediaEvent(message.player, message.event, 0, 0, 0, '', '')
    }
  } else if (message?.type === 'bobcat-request') {
    const dispatch = async () => {
      try {
        await dispatchRequest(message)
      } catch (error) {
        postResponse(message.request, false, error)
      }
    }
    // Every facade operation shares one queue. In particular, resize and font
    // requests must not re-enter an async native load while it temporarily
    // owns `&mut BobcatRenderer` across WebGPU surface attachment.
    requestQueue = requestQueue.then(dispatch)
  }
})
