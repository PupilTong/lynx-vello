// A check of the browser target's devtools session: a Lynx XML card loaded
// into a `BobcatCanvas` created with `devtools: true` in a real Chrome with
// WebGPU, a session attached with `attachDevtools`, CDP requests sent through
// it, and the answers and screenshot pixels asserted on.
//
//   pnpm --filter bobcat-wasm build --devtools
//   node crates/bobcat-wasm/scripts/devtools-check.ts [--package <dir>]
//     [--chrome <path>] [--out <dir>] [--repeat <n>] [--console]
//
// The check is local: it needs a WebGPU adapter in headless Chrome, and CI's
// Ubuntu runner has no GPU. It runs on `browser-harness.ts`.
//
// The page does the protocol's bookkeeping itself (request ids, answers
// matched to requests, events, `onClose` counts), so every answer is read in
// the order the backend wrote it and Node only reads results through
// `Runtime.evaluate`.
//
// The box sets `box-sizing: content-box` because Lynx's UA sheet makes a
// `view` border-box, and every length of the card is a whole CSS px, so the
// box model and the pixels sampled are exact at a device pixel ratio of 1.
// The highlight colour is opaque, so the content box shows exactly it. The
// browser gives the engine no system fonts, so the page registers the
// vendored Ahem face for the card's one text.
//
// A `<text>`'s string is not a DOM text node in this engine:
// `__CreateRawText` makes a `raw-text` element whose `text` attribute holds
// the string, and the check reads it there.

import { mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

import {
  at,
  type ChromeSession,
  checkOptions,
  delay,
  evaluate,
  type Image,
  near,
  openPage,
  packageFile,
  poll,
  printConsole,
  readPng,
  type Rgb,
  runRepeated,
  screenshot,
  type Served,
  TYPES,
} from './browser-harness.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const ahem = path.resolve(here, '../../seldon/tests/fixtures/Ahem.ttf')

const WIDTH = 320
const HEIGHT = 100

const { served, chrome, out, console: showConsole } = checkOptions()

// ---- The card ----------------------------------------------------------------

const BOX = { left: 20, top: 10, width: 100, height: 50, padding: 5, border: 2, margin: 3 }
const BOX_COLOUR: Rgb = [32, 160, 96]
// How a computed colour is serialized: `rgb()` with comma-separated channels.
const BOX_COLOUR_CSS = `rgb(${BOX_COLOUR.join(', ')})`
const HIGHLIGHT: Rgb = [255, 0, 255]
const WHITE: Rgb = [255, 255, 255]
const LABEL = 'Bobcat devtools'

type Edges = [number, number, number, number]

const grow = ([left, top, right, bottom]: Edges, by: number): Edges => [
  left - by,
  top - by,
  right + by,
  bottom + by,
]
const MARGIN_BOX: Edges = [
  BOX.left,
  BOX.top,
  BOX.left + BOX.width + 2 * (BOX.padding + BOX.border + BOX.margin),
  BOX.top + BOX.height + 2 * (BOX.padding + BOX.border + BOX.margin),
]
const BORDER_BOX = grow(MARGIN_BOX, -BOX.margin)
const PADDING_BOX = grow(BORDER_BOX, -BOX.border)
const CONTENT_BOX = grow(PADDING_BOX, -BOX.padding)

const CENTRE: [number, number] = [
  (CONTENT_BOX[0] + CONTENT_BOX[2]) / 2,
  (CONTENT_BOX[1] + CONTENT_BOX[3]) / 2,
]
const IN_PADDING: [number, number] = [PADDING_BOX[0] + 2, CENTRE[1]]
const IN_MARGIN: [number, number] = [MARGIN_BOX[0] + 1, CENTRE[1]]
const ON_ROOT: [number, number] = [WIDTH - 60, HEIGHT - 15]

const CARD = `<!doctype lynx>
<lynx engine-version="4.2">
<style>
.page {
  width: ${WIDTH}px;
  height: ${HEIGHT}px;
  background-color: #ffffff;
}
.box {
  position: absolute;
  left: ${BOX.left}px;
  top: ${BOX.top}px;
  box-sizing: content-box;
  width: ${BOX.width}px;
  height: ${BOX.height}px;
  padding: ${BOX.padding}px;
  border: ${BOX.border}px solid #102030;
  margin: ${BOX.margin}px;
  background-color: ${BOX_COLOUR_CSS};
}
.label {
  position: absolute;
  left: 180px;
  top: 20px;
  font-family: Ahem;
  font-size: 14px;
  color: #000000;
}
</style>
<script thread="main">
const engine = lynx.getEngine();

Object.assign(globalThis, {
  processData(data) {
    return data;
  },
});

function renderPage() {
  const page = __CreatePage("0", 0);
  const pageId = __GetElementUniqueID(page);
  __SetClasses(page, "page");
  const box = __CreateView(pageId);
  __SetID(box, "box");
  __SetClasses(box, "box");
  __AppendElement(page, box);
  const label = __CreateText(pageId);
  __SetClasses(label, "label");
  __AppendElement(label, __CreateRawText("${LABEL}"));
  __AppendElement(page, label);
  globalThis.held = [page, box, label];
  __FlushElementTree();
}

engine.addEventListener("__RenderPage", renderPage);
</script>
</lynx>
`

const PAGE = `<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
html, body { margin: 0; background: #ffffff; }
canvas { display: block; width: ${WIDTH}px; height: ${HEIGHT}px; }
</style>
</head>
<body>
<canvas id="canvas" width="${WIDTH}" height="${HEIGHT}"></canvas>
<script type="module">
import { BobcatCanvas, LYNX_XML_PAGE_CONFIG } from '/bobcat-wasm/dist/facade.js'

// One entry per attachDevtools call, by index: the session, or null where
// the call was refused.
const sessions = []
const closes = []
const events = []
const stray = []
const waiting = new Map()
let nextId = 1
let current
let view
let fatal

function receive(index, text) {
  let message
  try {
    message = JSON.parse(text)
  } catch {
    stray.push({ index, text })
    return
  }
  const isObject = message !== null && typeof message === 'object'
  const waiter = isObject ? waiting.get(message.id) : undefined
  if (waiter !== undefined) {
    waiting.delete(message.id)
    waiter(Object.assign({ session: index }, message))
  } else if (isObject && typeof message.method === 'string') {
    events.push({ index, method: message.method })
  } else {
    stray.push({ index, text })
  }
}

async function attachSession() {
  const index = sessions.length
  sessions.push(null)
  closes.push(0)
  try {
    const session = await view.attachDevtools({
      onMessage: (text) => receive(index, text),
      onClose: () => {
        closes[index] += 1
      },
    })
    sessions[index] = session
    current = session
    return { index }
  } catch (error) {
    return { index, error: String((error && error.message) || error) }
  }
}

// Answers the parsed message with the request's id, or { timeout: true }
// when none arrived within timeout ms.
function request(session, method, params, timeout) {
  const id = nextId
  nextId += 1
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      waiting.delete(id)
      resolve({ id, timeout: true })
    }, timeout)
    waiting.set(id, (message) => {
      clearTimeout(timer)
      resolve(message)
    })
    try {
      session.send(JSON.stringify({ id, method, params }))
    } catch (error) {
      clearTimeout(timer)
      waiting.delete(id)
      resolve({ id, threw: String(error) })
    }
  })
}

Object.assign(window, {
  cdp: (method, params = {}) =>
    current === undefined
      ? Promise.resolve({ noSession: true })
      : request(current, method, params, 10000),
  attachSession,
  loadAgain: () =>
    view.loadLynxXml('/card.lynx.xml').then(
      () => ({}),
      (error) => ({ error: String(error) }),
    ),
  detachSession: () => {
    const session = current
    current = undefined
    session.detach()
    return { index: sessions.indexOf(session), closed: session.closed }
  },
  sendOn: (index, method, timeout) => request(sessions[index], method, {}, timeout),
  devtoolsState: () => ({
    closes: closes.slice(),
    closed: sessions.map((session) => (session === null ? null : session.closed)),
    events: events.slice(),
    stray: stray.slice(),
    fatal,
  }),
})

const check = (window.devtoolsCheck = {})
try {
  const canvas = document.getElementById('canvas')
  view = await BobcatCanvas.create(canvas, ${WIDTH}, ${HEIGHT}, 1, LYNX_XML_PAGE_CONFIG, {
    devtools: true,
  })
  view.onerror = (error) => {
    fatal = String(error)
  }
  check.hasAttach = typeof view.attachDevtools === 'function'
  await view.registerFonts(await (await fetch('/Ahem.ttf')).arrayBuffer())
  check.beforeLoad = await attachSession()
  // Not awaited first: requests are ordered, so this attaches to the view
  // the load builds.
  const loading = view.loadLynxXml('/card.lynx.xml')
  const early = attachSession()
  await loading
  check.early = await early
  if (check.early.error !== undefined) check.late = await attachSession()
  check.loaded = performance.now()
} catch (error) {
  check.error = String((error && error.stack) || error)
}
</script>
</body>
</html>
`

function file(pathname: string): Served | undefined {
  if (pathname === '/' || pathname === '/index.html') {
    return { body: Buffer.from(PAGE), type: TYPES['.html']! }
  }
  if (pathname === '/card.lynx.xml') {
    return { body: Buffer.from(CARD), type: TYPES['.xml']! }
  }
  if (pathname === '/Ahem.ttf') {
    return { body: readFileSync(ahem), type: TYPES['.ttf']! }
  }
  return packageFile(served, pathname)
}

// ---- The page's answers --------------------------------------------------------

interface CdpAnswer {
  id?: number
  session?: number
  result?: Record<string, unknown>
  error?: { code?: number; message?: string }
  timeout?: boolean
  threw?: string
  noSession?: boolean
}

interface Attached {
  index: number
  error?: string
}

interface Loaded {
  hasAttach?: boolean
  beforeLoad?: Attached
  early?: Attached
  late?: Attached
  loaded?: number
  error?: string
}

interface PageState {
  closes: number[]
  closed: (boolean | null)[]
  events: { index: number; method: string }[]
  stray: { index: number; text: string }[]
  fatal?: string
}

interface DomNode {
  nodeId: number
  backendNodeId: number
  nodeType: number
  nodeName: string
  localName: string
  nodeValue: string
  attributes?: string[]
  children?: DomNode[]
  shadowRoots?: DomNode[]
}

function cdp(
  session: ChromeSession,
  method: string,
  params: Record<string, unknown> = {},
): Promise<CdpAnswer> {
  return evaluate(
    session,
    `window.cdp(${JSON.stringify(method)}, ${JSON.stringify(params)})`,
    true,
  ) as Promise<CdpAnswer>
}

async function pageState(session: ChromeSession): Promise<PageState> {
  return (await evaluate(session, 'window.devtoolsState()')) as PageState
}

function* walk(node: DomNode): Generator<DomNode> {
  yield node
  for (const child of node.children ?? []) yield* walk(child)
  for (const root of node.shadowRoots ?? []) yield* walk(root)
}

function attribute(node: DomNode, name: string): string | undefined {
  const list = node.attributes ?? []
  for (let index = 0; index + 1 < list.length; index += 2) {
    if (list[index] === name) return list[index + 1]
  }
  return undefined
}

const quad = ([left, top, right, bottom]: Edges): number[] => [
  left,
  top,
  right,
  top,
  right,
  bottom,
  left,
  bottom,
]

function sameQuad(actual: unknown, expected: number[]): boolean {
  return (
    Array.isArray(actual) &&
    actual.length === 8 &&
    actual.every((value, index) => typeof value === 'number' && Math.abs(value - expected[index]!) <= 0.5)
  )
}

const brief = (value: unknown): string => {
  const text = JSON.stringify(value) ?? String(value)
  return text.length > 300 ? `${text.slice(0, 300)}…` : text
}

/**
 * Screenshots every 100 ms until `accept` holds or `timeout` ms passed, and
 * answers the last one: a change the backend makes reaches the canvas with a
 * later frame.
 */
async function screenshotUntil(
  session: ChromeSession,
  accept: (image: Image) => boolean,
  timeout = 5_000,
): Promise<{ png: Buffer; image: Image }> {
  const deadline = Date.now() + timeout
  for (;;) {
    const png = await screenshot(session, WIDTH, HEIGHT)
    const image = readPng(png)
    if (accept(image) || Date.now() >= deadline) return { png, image }
    await delay(100)
  }
}

// ---- The check ---------------------------------------------------------------

async function main(): Promise<boolean> {
  const page = await openPage(chrome, 'bobcat-devtools-check-', file)
  const failures: string[] = []
  const pngs: [string, Buffer][] = []
  const assert = (label: string, ok: boolean, detail?: string): void => {
    console.log(`${ok ? 'PASS' : 'FAIL'} ${label}${detail === undefined ? '' : `: ${detail}`}`)
    if (!ok) failures.push(label)
  }
  const answersEmpty = (label: string, answer: CdpAnswer): void => {
    const ok = answer.error === undefined && answer.result !== undefined && Object.keys(answer.result).length === 0
    assert(label, ok, ok ? undefined : brief(answer))
  }
  const pixel = (label: string, image: Image, point: [number, number], expected: Rgb): void => {
    const actual = at(image, point[0], point[1])
    assert(label, near(actual, expected), `${JSON.stringify(actual)} (expected ${JSON.stringify(expected)})`)
  }
  const { session, consoleLines } = page
  try {
    const state = (await poll(
      session,
      'window.devtoolsCheck !== undefined && (window.devtoolsCheck.loaded !== undefined || window.devtoolsCheck.error !== undefined) ? window.devtoolsCheck : null',
      60_000,
      'the card did not load within a minute',
    )) as Loaded
    if (state.error !== undefined) throw new Error(`the card failed: ${state.error}`)
    assert('BobcatCanvas has attachDevtools', state.hasAttach === true)
    assert(
      'attachDevtools before any load() rejects',
      state.beforeLoad?.error !== undefined,
      state.beforeLoad?.error ?? 'it attached',
    )
    assert(
      'attachDevtools called right after load(), before it resolved, attaches',
      state.early?.error === undefined,
      state.early?.error,
    )
    const attached = state.early?.error === undefined ? state.early : state.late
    if (attached === undefined || attached.error !== undefined) {
      throw new Error(`no devtools session could be attached: ${attached?.error ?? 'no answer'}`)
    }
    const first = attached.index

    const drawn = await screenshotUntil(session, (image) => near(at(image, ...CENTRE), BOX_COLOUR), 10_000)
    pngs.push(['loaded', drawn.png])
    pixel('the card is drawn: the box centre is its background colour', drawn.image, CENTRE, BOX_COLOUR)

    // 1. DOM.enable
    answersEmpty('DOM.enable answers {}', await cdp(session, 'DOM.enable'))

    // 2. DOM.getDocument
    const tree = await cdp(session, 'DOM.getDocument', { depth: -1 })
    const root = tree.result?.['root'] as DomNode | undefined
    assert(
      'DOM.getDocument answers a #document root',
      root?.nodeType === 9 && root.nodeName === '#document',
      root === undefined ? brief(tree) : `${String(root.nodeType)} ${root.nodeName}`,
    )
    const nodes = root === undefined ? [] : [...walk(root)]
    const elements = nodes.filter((node) => node.nodeType === 1)
    const views = elements.filter((node) => node.localName === 'view')
    const texts = elements.filter((node) => node.localName === 'text')
    assert(
      'the tree has view and text elements under their Lynx tags',
      views.length > 0 && texts.length > 0,
      `${String(views.length)} view, ${String(texts.length)} text`,
    )
    const box = elements.find((node) => attribute(node, 'id') === 'box')
    assert(
      'the box is a view whose attributes carry its id and class',
      box !== undefined && box.localName === 'view' && attribute(box, 'class') === 'box',
      brief(box?.attributes),
    )
    const run = texts.flatMap((text) => [...walk(text)]).find((node) => node.localName === 'raw-text')
    assert(
      "the text's string is the text attribute of its raw-text element",
      run !== undefined && attribute(run, 'text') === LABEL,
      brief(run?.attributes),
    )
    if (box === undefined) throw new Error('the box is not in the tree; the remaining steps need its nodeId')
    const boxId = box.nodeId

    // 3. DOM.getBoxModel
    const boxModel = await cdp(session, 'DOM.getBoxModel', { nodeId: boxId })
    const model = boxModel.result?.['model'] as Record<string, unknown> | undefined
    const quads: [string, Edges][] = [
      ['content', CONTENT_BOX],
      ['padding', PADDING_BOX],
      ['border', BORDER_BOX],
      ['margin', MARGIN_BOX],
    ]
    for (const [name, edges] of quads) {
      assert(
        `DOM.getBoxModel ${name} quad`,
        sameQuad(model?.[name], quad(edges)),
        `${brief(model?.[name] ?? boxModel)} (expected ${JSON.stringify(quad(edges))})`,
      )
    }
    const [borderWidth, borderHeight] = [BORDER_BOX[2] - BORDER_BOX[0], BORDER_BOX[3] - BORDER_BOX[1]]
    assert(
      "DOM.getBoxModel width and height are the border box's",
      model?.['width'] === borderWidth && model['height'] === borderHeight,
      `${String(model?.['width'])} x ${String(model?.['height'])} (expected ${String(borderWidth)} x ${String(borderHeight)})`,
    )

    // 4. DOM.getNodeForLocation
    const hit = await cdp(session, 'DOM.getNodeForLocation', { x: CENTRE[0], y: CENTRE[1] })
    const hitNode = hit.result as { backendNodeId?: number; nodeId?: number } | undefined
    assert(
      'DOM.getNodeForLocation at the box centre answers the box',
      hitNode?.backendNodeId === boxId && (hitNode.nodeId === undefined || hitNode.nodeId === boxId),
      brief(hit),
    )
    const elsewhere = await cdp(session, 'DOM.getNodeForLocation', { x: ON_ROOT[0], y: ON_ROOT[1] })
    const elsewhereId = (elsewhere.result as { backendNodeId?: number } | undefined)?.backendNodeId
    const elsewhereNode = nodes.find((node) => node.backendNodeId === elsewhereId)
    assert(
      'DOM.getNodeForLocation on the root outside the box answers another node of the tree',
      elsewhereId !== undefined && elsewhereId !== boxId && elsewhereNode !== undefined,
      elsewhereNode === undefined
        ? brief(elsewhere)
        : `${elsewhereNode.localName} class=${String(attribute(elsewhereNode, 'class'))}`,
    )

    // 5. CSS
    answersEmpty('CSS.enable answers {}', await cdp(session, 'CSS.enable'))
    const computed = await cdp(session, 'CSS.getComputedStyleForNode', { nodeId: boxId })
    const entries = (computed.result?.['computedStyle'] as { name: string; value: string }[] | undefined) ?? []
    const value = (name: string): string | undefined => entries.find((entry) => entry.name === name)?.value
    assert(
      'CSS.getComputedStyleForNode width is 100px',
      value('width') === `${String(BOX.width)}px`,
      entries.length === 0 ? brief(computed) : String(value('width')),
    )
    assert(
      `CSS.getComputedStyleForNode background-color is ${BOX_COLOUR_CSS}`,
      value('background-color') === BOX_COLOUR_CSS,
      entries.length === 0 ? brief(computed) : String(value('background-color')),
    )

    // 6. Overlay.highlightNode
    answersEmpty('Overlay.enable answers {}', await cdp(session, 'Overlay.enable'))
    const before = await screenshotUntil(session, (image) => near(at(image, ...CENTRE), BOX_COLOUR))
    pngs.push(['before-highlight', before.png])
    answersEmpty(
      'Overlay.highlightNode answers {}',
      await cdp(session, 'Overlay.highlightNode', {
        nodeId: boxId,
        highlightConfig: { contentColor: { r: HIGHLIGHT[0], g: HIGHLIGHT[1], b: HIGHLIGHT[2], a: 1 } },
      }),
    )
    const lit = await screenshotUntil(session, (image) => near(at(image, ...CENTRE), HIGHLIGHT))
    pngs.push(['highlighted', lit.png])
    pixel('the highlight fills the content box with contentColor', lit.image, CENTRE, HIGHLIGHT)
    pixel('the padding area keeps the box colour (no paddingColor)', lit.image, IN_PADDING, BOX_COLOUR)
    pixel('the margin area stays white (no marginColor)', lit.image, IN_MARGIN, WHITE)
    const rootBefore = at(before.image, ...ON_ROOT)
    const rootAfter = at(lit.image, ...ON_ROOT)
    assert(
      'a pixel on the root outside the node does not change',
      near(rootAfter, rootBefore) && near(rootAfter, WHITE),
      `${JSON.stringify(rootAfter)} (before ${JSON.stringify(rootBefore)})`,
    )

    // 7. Overlay.hideHighlight
    answersEmpty('Overlay.hideHighlight answers {}', await cdp(session, 'Overlay.hideHighlight'))
    const hidden = await screenshotUntil(session, (image) => near(at(image, ...CENTRE), BOX_COLOUR))
    pngs.push(['hidden', hidden.png])
    pixel('after hideHighlight the content box is the box colour again', hidden.image, CENTRE, BOX_COLOUR)

    // 8. Disabling the domains
    answersEmpty('Overlay.disable answers {}', await cdp(session, 'Overlay.disable'))
    answersEmpty('CSS.disable answers {}', await cdp(session, 'CSS.disable'))
    answersEmpty('DOM.disable answers {}', await cdp(session, 'DOM.disable'))

    // 9. Unknown methods
    for (const method of ['DOM.noSuchMethod', 'Bobcat.noSuchMethod']) {
      const answer = await cdp(session, method)
      assert(`${method} answers error -32601`, answer.error?.code === -32601, brief(answer))
    }

    // 10. A load replaces the view and closes the session
    const reloaded = (await evaluate(session, 'window.loadAgain()', true)) as { error?: string }
    assert('load() of the same card again resolves', reloaded.error === undefined, reloaded.error)
    const deadline = Date.now() + 5_000
    while (Date.now() < deadline && ((await pageState(session)).closes[first] ?? 0) < 1) await delay(100)
    // Long enough for a second onClose to arrive if one were sent.
    await delay(500)
    const afterLoad = await pageState(session)
    assert(
      'the load closed the open session: onClose fired exactly once',
      afterLoad.closes[first] === 1,
      `${String(afterLoad.closes[first])} calls`,
    )
    assert('the closed session reads closed === true', afterLoad.closed[first] === true, String(afterLoad.closed[first]))
    const again = (await evaluate(session, 'window.attachSession()', true)) as Attached
    assert('attachDevtools after the load attaches', again.error === undefined, again.error)
    const newTree = await cdp(session, 'DOM.getDocument', { depth: -1 })
    const newRoot = newTree.result?.['root'] as DomNode | undefined
    assert(
      'DOM.getDocument answers on the new view',
      newRoot?.nodeName === '#document' && [...walk(newRoot)].some((node) => attribute(node, 'id') === 'box'),
      newRoot === undefined ? brief(newTree) : `${String([...walk(newRoot)].length)} nodes`,
    )

    // 11. One frontend per view
    const refused = (await evaluate(session, 'window.attachSession()', true)) as Attached
    assert('a second attachDevtools while a session is open rejects', refused.error !== undefined, refused.error ?? 'it attached')
    answersEmpty('the open session still answers after the refused attach (DOM.enable)', await cdp(session, 'DOM.enable'))

    // 12. detach() ends the session without onClose
    const detached = (await evaluate(session, 'window.detachSession()')) as { index: number; closed: boolean }
    assert('detach() leaves the session closed', detached.closed, String(detached.closed))
    const unanswered = (await evaluate(
      session,
      `window.sendOn(${String(detached.index)}, 'DOM.enable', 1000)`,
      true,
    )) as CdpAnswer
    assert('send() after detach() is not answered and does not throw', unanswered.timeout === true, brief(unanswered))
    const afterDetach = await pageState(session)
    assert(
      'detach() does not call onClose',
      afterDetach.closes[detached.index] === 0,
      `${String(afterDetach.closes[detached.index])} calls`,
    )
    const reattached = (await evaluate(session, 'window.attachSession()', true)) as Attached
    assert('attachDevtools after detach() attaches', reattached.error === undefined, reattached.error)
    answersEmpty('the new session answers (DOM.enable)', await cdp(session, 'DOM.enable'))

    const final = await pageState(session)
    assert('the canvas reported no error', final.fatal === undefined, final.fatal)
    assert(
      'every message the backend wrote was JSON answering a pending request or an event',
      final.stray.length === 0,
      brief(final.stray),
    )
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error)
    console.log(`FAIL aborted: ${message}`)
    failures.push(`aborted: ${message}`)
  } finally {
    if (out !== undefined && pngs.length > 0) {
      mkdirSync(out, { recursive: true })
      for (const [name, png] of pngs) writeFileSync(path.join(out, `devtools-${name}.png`), png)
    }
    if (failures.length > 0 || showConsole) printConsole(consoleLines)
    await page.close()
  }
  if (failures.length > 0) {
    console.error(`devtools check failed: ${failures.join(', ')}`)
    return false
  }
  console.log('devtools check passed')
  return true
}

await runRepeated(main)
