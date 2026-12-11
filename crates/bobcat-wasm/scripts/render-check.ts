// A rendering check for the browser target: a Lynx XML card with a still
// image, animated images and a video, drawn by the threaded Wasm build in a
// real Chrome with WebGPU, screenshotted, and asserted on pixel by pixel.
//
//   pnpm --filter bobcat-wasm build
//   node crates/bobcat-wasm/scripts/render-check.ts [--package <dir>]
//     [--chrome <path>] [--out <dir>] [--repeat <n>] [--console]
//
// The check is local: it needs a WebGPU adapter in headless Chrome, and CI's
// Ubuntu runner has no GPU. It uses nothing but Node and Chrome: a static
// server here, and the Chrome, DevTools protocol and PNG helpers it shares
// with `native-element-check.ts` in `browser-check.ts`.
//
// An `<image>` without `loop-count` loops forever whatever the file states
// (Lynx's rule, `docs/picture-source-design.md` "Animated images"), so the
// card sets `loop-count="1"` on the one that must come to rest. The video is
// muted, because a muted play needs no user gesture.

import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createServer, type IncomingMessage, type ServerResponse } from 'node:http'
import type { AddressInfo } from 'node:net'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { crc32, deflateSync } from 'node:zlib'

import {
  argument,
  at,
  captureConsole,
  DEFAULT_CHROME,
  delay,
  evaluate,
  type Image,
  isolate,
  launch,
  loaded,
  near,
  pageSession,
  readPng,
  screenshot,
} from './browser-check.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const packageDirectory = path.resolve(here, '..')
const animatedFixtures = path.resolve(
  here,
  '../../bobcat-resources/tests/fixtures/animated',
)
const videoFixtures = path.resolve(here, '../../bobcat-resources/tests/fixtures/video')

const WIDTH = 560
const HEIGHT = 120

const served = path.resolve(argument('--package') ?? packageDirectory)
const chrome = argument('--chrome') ?? process.env['CHROME'] ?? DEFAULT_CHROME
const out = argument('--out')

// ---- Fixtures ------------------------------------------------------------

function chunk(type: string, data: Buffer): Buffer {
  const length = Buffer.alloc(4)
  length.writeUInt32BE(data.length)
  const body = Buffer.concat([Buffer.from(type, 'latin1'), data])
  const crc = Buffer.alloc(4)
  crc.writeUInt32BE(crc32(body))
  return Buffer.concat([length, body, crc])
}

/** A 16 × 16 RGBA PNG: opaque orange on the left, half-transparent blue on the right. */
function stillPng(): Buffer {
  const size = 16
  const rows: Buffer[] = []
  for (let y = 0; y < size; y += 1) {
    const row = Buffer.alloc(1 + size * 4)
    for (let x = 0; x < size; x += 1) {
      const texel = x < size / 2 ? [255, 128, 0, 255] : [0, 0, 255, 128]
      row.set(texel, 1 + x * 4)
    }
    rows.push(row)
  }
  const header = Buffer.alloc(13)
  header.writeUInt32BE(size, 0)
  header.writeUInt32BE(size, 4)
  header.set([8, 6, 0, 0, 0], 8)
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk('IHDR', header),
    chunk('IDAT', deflateSync(Buffer.concat(rows))),
    chunk('IEND', Buffer.alloc(0)),
  ])
}

const CARD = `<!doctype lynx>
<lynx engine-version="4.2">
<style>
.page {
  width: ${WIDTH}px;
  height: ${HEIGHT}px;
  background-color: #ffffff;
}
.cell {
  position: absolute;
  top: 10px;
  width: 100px;
  height: 100px;
}
.at-0 { left: 10px; }
.at-1 { left: 120px; }
.at-2 { left: 230px; }
.at-3 { left: 340px; }
.at-4 { left: 450px; }
.css-twice {
  background-image: url(rgb-twice.gif);
  background-size: 100% 100%;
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
  ["still.png", "fast-forever.gif"].forEach((src, index) => {
    const image = __CreateImage(pageId);
    __SetClasses(image, "cell at-" + index);
    __SetAttribute(image, "src", src);
    __AppendElement(page, image);
  });
  const css = __CreateView(pageId);
  __SetClasses(css, "cell at-2 css-twice");
  __AppendElement(page, css);
  const once = __CreateImage(pageId);
  __SetClasses(once, "cell at-3");
  __SetAttribute(once, "loop-count", "1");
  __SetAttribute(once, "src", "rgb-twice.gif");
  __AppendElement(page, once);
  const video = __CreateElement("video", pageId);
  __SetClasses(video, "cell at-4");
  __SetAttribute(video, "muted", "true");
  __SetAttribute(video, "loop", "true");
  __SetAttribute(video, "src", "rgb.mp4");
  __AppendElement(page, video);
  __InvokeUIMethod(video, "play", {}, () => {});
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
try {
  const canvas = document.getElementById('canvas')
  const view = await BobcatCanvas.create(canvas, ${WIDTH}, ${HEIGHT}, 1, LYNX_XML_PAGE_CONFIG)
  view.onerror = (error) => { window.renderCheck = { error: String(error) } }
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
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.wasm': 'application/wasm',
  '.gif': 'image/gif',
  '.mp4': 'video/mp4',
  '.png': 'image/png',
  '.xml': 'application/xml; charset=utf-8',
}

function file(pathname: string): { body: Buffer; type: string } | undefined {
  const type = (name: string): string => TYPES[path.extname(name)] ?? 'application/octet-stream'
  if (pathname === '/' || pathname === '/index.html') {
    return { body: Buffer.from(PAGE), type: TYPES['.html']! }
  }
  if (pathname === '/card.lynx.xml') {
    return { body: Buffer.from(CARD), type: TYPES['.xml']! }
  }
  if (pathname === '/still.png') {
    return { body: stillPng(), type: TYPES['.png']! }
  }
  if (pathname === '/fast-forever.gif' || pathname === '/rgb-twice.gif') {
    return {
      body: readFileSync(path.join(animatedFixtures, pathname.slice(1))),
      type: TYPES['.gif']!,
    }
  }
  if (pathname === '/rgb.mp4') {
    return { body: readFileSync(path.join(videoFixtures, 'rgb.mp4')), type: TYPES['.mp4']! }
  }
  const match = /^\/bobcat-wasm\/(pkg|dist)\/([\w.-]+)$/.exec(pathname)
  if (match !== null) {
    try {
      return {
        body: readFileSync(path.join(served, match[1]!, match[2]!)),
        type: type(match[2]!),
      }
    } catch {
      return undefined
    }
  }
  return undefined
}

function serve(request: IncomingMessage, response: ServerResponse): void {
  const pathname = new URL(request.url ?? '/', 'http://localhost').pathname
  const found = file(pathname)
  isolate(response)
  if (found === undefined) {
    response.writeHead(404).end()
    return
  }
  response.writeHead(200, { 'Content-Type': found.type }).end(found.body)
}

// ---- The check ---------------------------------------------------------------

async function main(): Promise<boolean> {
  const server = createServer(serve)
  await new Promise<void>((done) => server.listen(0, '127.0.0.1', done))
  const origin = `http://127.0.0.1:${String((server.address() as AddressInfo).port)}`
  const profile = mkdtempSync(path.join(tmpdir(), 'bobcat-render-check-'))
  const browser = await launch(chrome, profile, ['--enable-unsafe-webgpu'])
  const failures: string[] = []
  try {
    const session = await pageSession(browser.port)
    const consoleLines: string[] = []
    await captureConsole(session, consoleLines)
    await session.send('Page.enable')
    await session.send('Page.navigate', { url: `${origin}/` })
    const state = await loaded(session)
    if (state.error !== undefined) throw new Error(`the card failed: ${state.error}`)
    const webgpu = await evaluate(session, "typeof navigator.gpu === 'object'")
    const decoder = await evaluate(session, "typeof ImageDecoder === 'function'")
    console.log(`WebGPU: ${String(webgpu)}; WebCodecs ImageDecoder: ${String(decoder)}`)

    // Forty screenshots about 50 ms apart: the forever-looping GIF shows
    // each of its frames in some of them.
    const shots: Image[] = []
    const pngs: Buffer[] = []
    for (let index = 0; index < 40; index += 1) {
      const png = await screenshot(session, WIDTH, HEIGHT)
      pngs.push(png)
      shots.push(readPng(png))
      await delay(45)
    }
    // `rgb-twice.gif` plays for 1.2 s from its first draw, the `<image>`'s
    // one play for 0.6 s; wait both out.
    await delay(2_000)
    // Four screenshots across 750 ms, longer than the 300 ms the last frame
    // is shown in a loop: a picture that rests on its last frame shows it in
    // all four, and one that still loops cannot.
    const finals: Image[] = []
    for (let index = 0; index < 4; index += 1) {
      if (index > 0) await delay(250)
      const png = await screenshot(session, WIDTH, HEIGHT)
      pngs.push(png)
      finals.push(readPng(png))
    }
    const final = finals[0]!
    if (out !== undefined) {
      mkdirSync(out, { recursive: true })
      pngs.forEach((png, index) => writeFileSync(path.join(out, `shot-${String(index).padStart(2, '0')}.png`), png))
    }

    const check = (label: string, actual: [number, number, number], expected: [number, number, number]): void => {
      const ok = near(actual, expected)
      console.log(`${ok ? 'ok  ' : 'FAIL'} ${label}: ${JSON.stringify(actual)} (expected ${JSON.stringify(expected)})`)
      if (!ok) failures.push(label)
    }
    check('still.png, opaque half', at(final, 35, 60), [255, 128, 0])
    check('still.png, half-transparent half over white', at(final, 85, 60), [127, 127, 255])
    finals.forEach((shot, index) => {
      const when = `screenshot ${String(index + 1)} of 4`
      check(`rgb-twice.gif as a CSS image rests on its last frame, left (${when})`, at(shot, 255, 60), [0, 0, 255])
      check(`rgb-twice.gif as a CSS image rests on its last frame, right (${when})`, at(shot, 305, 60), [0, 255, 0])
      check(`<image loop-count="1"> rests on its last frame, left (${when})`, at(shot, 365, 60), [0, 0, 255])
      check(`<image loop-count="1"> rests on its last frame, right (${when})`, at(shot, 415, 60), [0, 255, 0])
    })
    const forever = shots.map((shot) => at(shot, 170, 60))
    const white = forever.some((colour) => near(colour, [255, 255, 255]))
    const red = forever.some((colour) => near(colour, [255, 0, 0]))
    console.log(`${white && red ? 'ok  ' : 'FAIL'} fast-forever.gif shows white and red: white ${String(white)}, red ${String(red)}`)
    if (!(white && red)) failures.push('fast-forever.gif animates')
    // The video cell's centre: white until the first frame is drawn (the
    // page), then the clip's colours only, all three of them as it loops.
    const clip: Record<string, [number, number, number]> = {
      red: [255, 0, 0],
      green: [0, 255, 0],
      blue: [0, 0, 255],
    }
    const video = [...shots, ...finals].map((shot) => at(shot, 500, 60))
    const drawn = video.slice(video.findIndex((colour) => !near(colour, [255, 255, 255])))
    const named = drawn.map(
      (colour) => Object.keys(clip).find((name) => near(colour, clip[name]!, 24)) ?? JSON.stringify(colour),
    )
    const seen = new Set(named)
    const onlyClip = named.every((name) => name in clip)
    const allThree = Object.keys(clip).every((name) => seen.has(name))
    const videoOk = drawn.length > 0 && onlyClip && allThree
    console.log(
      `${videoOk ? 'ok  ' : 'FAIL'} rgb.mp4 in a muted, looping <video> plays the clip's colours: ${named.join(' ')}`,
    )
    if (!videoOk) failures.push('rgb.mp4 plays')
    if (failures.length > 0 || process.argv.includes('--console')) {
      console.log(`console of the page and its Workers (${String(consoleLines.length)} lines):`)
      for (const line of consoleLines) console.log(`  ${line}`)
    }
    session.close()
  } finally {
    await browser.stop()
    server.close()
    rmSync(profile, { recursive: true, force: true })
  }
  if (failures.length > 0) {
    console.error(`render check failed: ${failures.join(', ')}`)
    return false
  }
  console.log('render check passed')
  return true
}

// `--repeat N` runs the whole check N times, each in a fresh browser, and
// fails if any run does: an intermittent failure is a failure.
const repeat = Math.max(1, Number(argument('--repeat') ?? '1'))
let passed = 0
for (let run = 1; run <= repeat; run += 1) {
  if (repeat > 1) console.log(`--- run ${String(run)} of ${String(repeat)}`)
  if (await main()) passed += 1
}
if (repeat > 1) console.log(`${String(passed)} of ${String(repeat)} runs passed`)
if (passed < repeat) process.exitCode = 1
