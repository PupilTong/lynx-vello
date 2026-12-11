// A check of the `native-element-render` package in a real Chrome: a Lynx XML
// card loaded with `BobcatCanvasOptions.nativeElementRender` into a `<div>`
// must show as HTML elements in the div's shadow root, with the card's text,
// and its background colours at the pixels the card's layout puts them.
//
//   node crates/bobcat-wasm/scripts/build.ts --native-element-render
//   node crates/bobcat-wasm/scripts/native-element-check.ts [--package <dir>]
//     [--chrome <path>] [--out <file.png>] [--console]
//
// This mode draws nothing on a GPU, so Chrome runs with `--disable-gpu`: a
// pass also shows that the mode needs no WebGPU adapter. The element tree is
// read through the open shadow root, which the page reaches as
// `host.shadowRoot`, and printed so a reader sees what was rendered. The
// browser gives the engine no system fonts, so the page registers Roboto from
// `crates/seldon`'s test fixtures as the default family before the load;
// without a face the engine lays the text out with no line. A `scroll-view`
// with two coloured children is scrolled by a CDP wheel to show that the
// engine's scroll offset reaches the scroller's `<div>`. The page wraps
// `Worker` before the facade loads so it can count the Render Worker's
// messages by type, which is how an idle page is told from one that keeps
// posting frames.

import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createServer, type IncomingMessage, type ServerResponse } from 'node:http'
import type { AddressInfo } from 'node:net'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

import {
  argument,
  at,
  captureConsole,
  DEFAULT_CHROME,
  delay,
  evaluate,
  isolate,
  launch,
  loaded,
  near,
  pageSession,
  readPng,
  screenshot,
} from './browser-check.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const font = path.resolve(here, '../../seldon/tests/fixtures/Roboto-Regular.ttf')
const served = path.resolve(argument('--package') ?? path.resolve(here, '..'))
const chrome = argument('--chrome') ?? process.env['CHROME'] ?? DEFAULT_CHROME
const out = path.resolve(
  argument('--out') ?? path.join(tmpdir(), 'bobcat-native-element-check.png'),
)

const WIDTH = 320
const HEIGHT = 200
const TEXT = 'Hello native'
// The scroller: a 100x100 `scroll-view` at (200, 20) holding a 100px magenta
// child and a 100px cyan child. PROBE shows magenta before the wheel and
// cyan once the offset passes PROBE's depth below the scroller's bottom edge.
const SCROLLER = { left: 200, top: 20, size: 100 }
const PROBE: [number, number] = [250, 110]
const WHEEL_DELTA = 60

const CARD = `<!doctype lynx>
<lynx engine-version="4.2">
<style>
.page {
  width: ${String(WIDTH)}px;
  height: ${String(HEIGHT)}px;
  background-color: rgb(0, 0, 255);
}
.box {
  position: absolute;
  left: 40px;
  top: 30px;
  width: 120px;
  height: 80px;
  background-color: rgb(255, 0, 0);
  border: 4px solid rgb(0, 128, 0);
  border-radius: 12px;
}
.scroller {
  position: absolute;
  left: ${String(SCROLLER.left)}px;
  top: ${String(SCROLLER.top)}px;
  width: ${String(SCROLLER.size)}px;
  height: ${String(SCROLLER.size)}px;
}
.first {
  width: ${String(SCROLLER.size)}px;
  height: ${String(SCROLLER.size)}px;
  flex-shrink: 0;
  background-color: rgb(255, 0, 255);
}
.second {
  width: ${String(SCROLLER.size)}px;
  height: ${String(SCROLLER.size)}px;
  flex-shrink: 0;
  background-color: rgb(0, 255, 255);
}
.label {
  position: absolute;
  left: 40px;
  top: 140px;
  color: rgb(255, 255, 0);
  font-size: 20px;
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
  __SetClasses(box, "box");
  __AppendElement(page, box);
  const label = __CreateText(pageId);
  __SetClasses(label, "label");
  __AppendElement(label, __CreateRawText(${JSON.stringify(TEXT)}));
  __AppendElement(page, label);
  const scroller = __CreateScrollView(pageId);
  __SetClasses(scroller, "scroller");
  __SetAttribute(scroller, "scroll-orientation", "vertical");
  const first = __CreateView(pageId);
  __SetClasses(first, "first");
  __AppendElement(scroller, first);
  const second = __CreateView(pageId);
  __SetClasses(second, "second");
  __AppendElement(scroller, second);
  __AppendElement(page, scroller);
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
#host { display: block; width: ${String(WIDTH)}px; height: ${String(HEIGHT)}px; }
</style>
</head>
<body>
<div id="host"></div>
<script>
// Counts the messages each Worker the page creates posts back, by type.
window.workerMessages = {}
const PageWorker = window.Worker
window.Worker = class extends PageWorker {
  constructor(...args) {
    super(...args)
    this.addEventListener('message', (event) => {
      const type = String(event.data && event.data.type)
      window.workerMessages[type] = (window.workerMessages[type] || 0) + 1
    })
  }
}
</script>
<script type="module">
import { BobcatCanvas, LYNX_XML_PAGE_CONFIG } from '/bobcat-wasm/dist/facade.js'
try {
  const host = document.getElementById('host')
  const view = await BobcatCanvas.create(host, ${String(WIDTH)}, ${String(HEIGHT)}, 1, LYNX_XML_PAGE_CONFIG, { nativeElementRender: true })
  view.onerror = (error) => { window.renderCheck = { error: String(error) } }
  await view.registerFonts(await (await fetch('/Roboto-Regular.ttf')).arrayBuffer())
  await view.setDefaultFontFamily('Roboto')
  await view.loadLynxXml('/card.lynx.xml')
  window.renderCheck = { loaded: performance.now() }
} catch (error) {
  window.renderCheck = { error: String(error && error.stack || error) }
}
</script>
</body>
</html>
`

const TYPES: Record<string, string> = {
  '.js': 'text/javascript; charset=utf-8',
  '.wasm': 'application/wasm',
}

function file(pathname: string): { body: Buffer; type: string } | undefined {
  if (pathname === '/' || pathname === '/index.html') {
    return { body: Buffer.from(PAGE), type: 'text/html; charset=utf-8' }
  }
  if (pathname === '/card.lynx.xml') {
    return { body: Buffer.from(CARD), type: 'application/xml; charset=utf-8' }
  }
  if (pathname === '/Roboto-Regular.ttf') {
    return { body: readFileSync(font), type: 'font/ttf' }
  }
  const match = /^\/bobcat-wasm\/(pkg|dist)\/([\w.-]+)$/.exec(pathname)
  if (match === null) return undefined
  try {
    return {
      body: readFileSync(path.join(served, match[1]!, match[2]!)),
      type: TYPES[path.extname(match[2]!)] ?? 'application/octet-stream',
    }
  } catch {
    return undefined
  }
}

function serve(request: IncomingMessage, response: ServerResponse): void {
  const found = file(new URL(request.url ?? '/', 'http://localhost').pathname)
  isolate(response)
  if (found === undefined) {
    response.writeHead(404).end()
    return
  }
  response.writeHead(200, { 'Content-Type': found.type }).end(found.body)
}

interface Shown {
  tag: string
  style?: string
  text?: string
  rect: [number, number, number, number]
  children: Shown[]
}

// Runs in the page: the host's shadow root as a tree of tags, inline styles,
// text and viewport rectangles.
const READ_TREE = `(() => {
  const host = document.getElementById('host')
  const read = (node) => {
    if (node.nodeType === Node.TEXT_NODE) {
      const range = document.createRange()
      range.selectNodeContents(node)
      const r = range.getBoundingClientRect()
      return { tag: '#text', text: node.data, rect: [r.x, r.y, r.width, r.height], children: [] }
    }
    const r = node.getBoundingClientRect ? node.getBoundingClientRect() : { x: 0, y: 0, width: 0, height: 0 }
    const shown = { tag: node.nodeName.toLowerCase(), rect: [r.x, r.y, r.width, r.height], children: [] }
    if (node.getAttribute && node.getAttribute('style') !== null) shown.style = node.getAttribute('style')
    for (const child of node.childNodes) shown.children.push(read(child))
    return shown
  }
  return host.shadowRoot === null ? null : read(host.shadowRoot)
})()`

function print(node: Shown, depth: number): void {
  const indent = '  '.repeat(depth)
  const rect = node.rect.map((value) => Math.round(value * 10) / 10).join(', ')
  const text = node.text === undefined ? '' : ` ${JSON.stringify(node.text)}`
  console.log(`${indent}<${node.tag}> [${rect}]${text}`)
  if (node.style !== undefined) console.log(`${indent}  style="${node.style}"`)
  for (const child of node.children) print(child, depth + 1)
}

function flatten(node: Shown): Shown[] {
  return [node, ...node.children.flatMap(flatten)]
}

async function main(): Promise<boolean> {
  const server = createServer(serve)
  await new Promise<void>((done) => server.listen(0, '127.0.0.1', done))
  const origin = `http://127.0.0.1:${String((server.address() as AddressInfo).port)}`
  const profile = mkdtempSync(path.join(tmpdir(), 'bobcat-native-element-check-'))
  const browser = await launch(chrome, profile, ['--disable-gpu'])
  const failures: string[] = []
  const consoleLines: string[] = []
  const check = (label: string, ok: boolean, detail: string): void => {
    console.log(`${ok ? 'ok  ' : 'FAIL'} ${label}: ${detail}`)
    if (!ok) failures.push(label)
  }
  try {
    const session = await pageSession(browser.port)
    await captureConsole(session, consoleLines)
    await session.send('Page.enable')
    await session.send('Page.navigate', { url: `${origin}/` })
    const state = await loaded(session)
    if (state.error !== undefined) throw new Error(`the card failed: ${state.error}`)
    const webgpu = await evaluate(session, "typeof navigator.gpu === 'object'")
    const adapter = await evaluate(
      session,
      "navigator.gpu ? navigator.gpu.requestAdapter().then((a) => a !== null) : false",
    )
    console.log(`Chrome flags: --disable-gpu; navigator.gpu: ${String(webgpu)}; WebGPU adapter: ${String(adapter)}`)
    // The engine posts its elements after the load resolves; wait for them.
    let tree: Shown | null = null
    const deadline = Date.now() + 10_000
    while (Date.now() < deadline) {
      tree = (await evaluate(session, READ_TREE)) as Shown | null
      if (tree !== null && flatten(tree).some((node) => node.text?.includes(TEXT) === true)) break
      await delay(100)
    }
    await delay(300)
    tree = (await evaluate(session, READ_TREE)) as Shown | null
    const canvases = await evaluate(session, "document.querySelectorAll('canvas').length")
    if (tree === null) throw new Error('the host element has no shadow root')
    console.log('element tree of the host shadow root:')
    print(tree, 1)

    const nodes = flatten(tree)
    const elements = nodes.filter((node) => node.tag === 'div' || node.tag === 'span')
    check('no canvas in the page', canvases === 0, `${String(canvases)} canvas elements`)
    check('the shadow root holds HTML elements', elements.length >= 3, `${String(elements.length)} div/span elements`)
    const texts = nodes.filter((node) => node.tag === '#text' && node.text?.includes(TEXT) === true)
    check(`a Text node holds ${JSON.stringify(TEXT)}`, texts.length === 1, `${String(texts.length)} found`)
    const box = elements.find(
      (node) => Math.round(node.rect[0]) === 40 && Math.round(node.rect[1]) === 30,
    )
    // Lynx's UA sheet makes `box-sizing: border-box` the default.
    check(
      'an element has the box border-box rectangle (40, 30, 120, 80)',
      box !== undefined && Math.round(box.rect[2]) === 120 && Math.round(box.rect[3]) === 80,
      box === undefined ? 'none at (40, 30)' : JSON.stringify(box.rect),
    )
    const styled = (pattern: RegExp): boolean => elements.some((node) => pattern.test(node.style ?? ''))
    check('an inline style has the red background', styled(/background(-color)?:[^;]*rgb\(255, 0, 0\)/), '')
    check('an inline style has the blue background', styled(/background(-color)?:[^;]*rgb\(0, 0, 255\)/), '')
    check('an inline style has a border radius of 12px', styled(/border-.*radius:\s*12px/), '')
    check('an inline style has the yellow text colour', styled(/(^|;)\s*color:\s*rgb\(255, 255, 0\)/), '')

    const png = await screenshot(session, WIDTH, HEIGHT)
    mkdirSync(path.dirname(out), { recursive: true })
    writeFileSync(out, png)
    console.log(`screenshot: ${out}`)
    const image = readPng(png)
    const pixel = (label: string, x: number, y: number, expected: [number, number, number]): void => {
      const actual = at(image, x, y)
      check(label, near(actual, expected), `(${String(x)}, ${String(y)}) ${JSON.stringify(actual)}, expected ${JSON.stringify(expected)}`)
    }
    pixel('page background', 10, 10, [0, 0, 255])
    pixel('page background, bottom right', WIDTH - 5, HEIGHT - 5, [0, 0, 255])
    pixel('scroller before the wheel shows its first child', PROBE[0], PROBE[1], [255, 0, 255])
    pixel('nested view background', 100, 70, [255, 0, 0])
    pixel('nested view border, left edge', 41, 70, [0, 128, 0])
    pixel('nested view border, top edge', 100, 31, [0, 128, 0])
    pixel('outside the rounded corner', 41, 31, [0, 0, 255])
    const yellow = [...Array(60).keys()].some((dy) =>
      [...Array(140).keys()].some((dx) => near(at(image, 40 + dx, 135 + dy), [255, 255, 0], 24)),
    )
    check('yellow text pixels below the box', yellow, '')

    // Idle: nothing changes, so the Render Worker should post nothing.
    const messages = async (): Promise<Record<string, number>> =>
      (await evaluate(session, 'JSON.parse(JSON.stringify(window.workerMessages))')) as Record<string, number>
    const idleStart = await messages()
    await delay(1000)
    const idleEnd = await messages()
    const idleDiff = Object.fromEntries(
      Object.entries(idleEnd)
        .map(([type, count]) => [type, count - (idleStart[type] ?? 0)] as const)
        .filter(([, count]) => count !== 0),
    )
    console.log(`Worker messages so far: ${JSON.stringify(idleEnd)}`)
    check(
      'an idle page receives no native element messages for 1 s',
      (idleDiff['bobcat-native-elements'] ?? 0) === 0,
      `messages in 1 s by type: ${JSON.stringify(idleDiff)}`,
    )

    // Scroll: a wheel over the scroller, through the browser's input path.
    const SCROLL_TOP = `(() => {
      const root = document.getElementById('host').shadowRoot
      const found = [...root.querySelectorAll('div')].find((node) => {
        const r = node.getBoundingClientRect()
        return Math.round(r.x) === ${String(SCROLLER.left)} && Math.round(r.y) === ${String(SCROLLER.top)}
          && Math.round(r.width) === ${String(SCROLLER.size)} && Math.round(r.height) === ${String(SCROLLER.size)}
      })
      return found === undefined ? null : found.scrollTop
    })()`
    const before = (await evaluate(session, SCROLL_TOP)) as number | null
    check('a div has the scroller rectangle, at scrollTop 0', before === 0, `scrollTop ${String(before)}`)
    const consoleBefore = consoleLines.length
    const wheelStart = await messages()
    await session.send('Input.dispatchMouseEvent', {
      type: 'mouseMoved', x: SCROLLER.left + 50, y: SCROLLER.top + 50,
    })
    await session.send('Input.dispatchMouseEvent', {
      type: 'mouseWheel', x: SCROLLER.left + 50, y: SCROLLER.top + 50, deltaX: 0, deltaY: WHEEL_DELTA,
    })
    // Sample the offset for 1.5 s to see whether it settles.
    const samples: (number | null)[] = []
    for (let i = 0; i < 15; i += 1) {
      await delay(100)
      samples.push((await evaluate(session, SCROLL_TOP)) as number | null)
    }
    console.log(`scrollTop every 100 ms after the wheel: ${JSON.stringify(samples)}`)
    const after = samples[samples.length - 1] ?? null
    check('the scroller div has scrollTop > 0 after the wheel', after !== null && after > 0, `scrollTop ${String(after)}`)
    check(
      'the scroll offset stops moving',
      samples.slice(-5).every((value) => value === after),
      `last five samples ${JSON.stringify(samples.slice(-5))}`,
    )
    const wheelEnd = await messages()
    console.log(
      `Worker messages in the 1.5 s after the wheel: ${JSON.stringify(Object.fromEntries(
        Object.entries(wheelEnd).map(([type, count]) => [type, count - (wheelStart[type] ?? 0)]),
      ))}`,
    )
    const scrolledTree = (await evaluate(session, READ_TREE)) as Shown | null
    if (scrolledTree !== null) {
      console.log('element tree after the wheel:')
      print(scrolledTree, 1)
    }
    const scrolledPng = await screenshot(session, WIDTH, HEIGHT)
    const scrolledOut = out.replace(/(\.png)?$/, '-scrolled.png')
    writeFileSync(scrolledOut, scrolledPng)
    console.log(`screenshot after the wheel: ${scrolledOut}`)
    const scrolled = readPng(scrolledPng)
    const probe = at(scrolled, PROBE[0], PROBE[1])
    check(
      'scroller after the wheel shows its second child',
      near(probe, [0, 255, 255]),
      `(${String(PROBE[0])}, ${String(PROBE[1])}) ${JSON.stringify(probe)}, expected [0,255,255]`,
    )

    // Still responsive: the page answers, the Worker idles again, no errors.
    const answer = await evaluate(session, '1 + 1')
    check('the page still answers Runtime.evaluate', answer === 2, `1 + 1 = ${String(answer)}`)
    const settledStart = await messages()
    await delay(1000)
    const settledEnd = await messages()
    const settled = (settledEnd['bobcat-native-elements'] ?? 0) - (settledStart['bobcat-native-elements'] ?? 0)
    check('after the scroll the page is idle again for 1 s', settled === 0, `${String(settled)} native element messages`)
    const state2 = (await evaluate(session, 'window.renderCheck')) as { error?: string } | null
    const errors = consoleLines
      .slice(consoleBefore)
      .filter((line) => /^\[(error|exception)\]/.test(line))
    check(
      'no error after the wheel',
      errors.length === 0 && state2?.error === undefined,
      errors.length === 0 ? (state2?.error ?? '') : errors.join(' | '),
    )
    session.close()
  } finally {
    if (failures.length > 0 || process.argv.includes('--console')) {
      console.log(`console of the page and its Workers (${String(consoleLines.length)} lines):`)
      for (const line of consoleLines) console.log(`  ${line}`)
    }
    await browser.stop()
    server.close()
    rmSync(profile, { recursive: true, force: true })
  }
  if (failures.length > 0) {
    console.error(`native element check failed: ${failures.join(', ')}`)
    return false
  }
  console.log('native element check passed')
  return true
}

if (!(await main())) process.exitCode = 1
