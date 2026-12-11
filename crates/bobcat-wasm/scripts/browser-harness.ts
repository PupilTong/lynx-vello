// The harness the package's local browser checks (`render-check.ts`,
// `devtools-check.ts`) run on, so that each check file holds only its card,
// its page and its assertions.
//
// It uses nothing but Node and Chrome: the protocol goes over Node's
// `WebSocket` and PNGs are read with `node:zlib`, so a check adds no
// browser-automation dependency to the workspace.
//
// Every response carries the cross-origin isolation headers, because the
// threaded Wasm build needs a `SharedArrayBuffer`. Chrome runs with a device
// scale factor of 1, so a screenshot pixel is a CSS pixel of the page.

import { spawn } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { createServer, type IncomingMessage, type ServerResponse } from 'node:http'
import type { AddressInfo } from 'node:net'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { inflateSync } from 'node:zlib'

const here = path.dirname(fileURLToPath(import.meta.url))
const packageDirectory = path.resolve(here, '..')

// ---- Options -----------------------------------------------------------------

export function argument(name: string): string | undefined {
  const index = process.argv.indexOf(name)
  return index === -1 ? undefined : process.argv[index + 1]
}

export interface CheckOptions {
  /** The package directory whose `pkg/` and `dist/` are served. */
  served: string
  chrome: string
  /** Where screenshots are written, when given. */
  out: string | undefined
  /** Print the console of the page and its Workers even when the check passes. */
  console: boolean
}

export function checkOptions(): CheckOptions {
  return {
    served: path.resolve(argument('--package') ?? packageDirectory),
    chrome:
      argument('--chrome') ??
      process.env['CHROME'] ??
      '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
    out: argument('--out'),
    console: process.argv.includes('--console'),
  }
}

/**
 * `--repeat N` runs the whole check N times, each in a fresh browser, and
 * fails if any run does: an intermittent failure is a failure.
 */
export async function runRepeated(run: () => Promise<boolean>): Promise<void> {
  const repeat = Math.max(1, Number(argument('--repeat') ?? '1'))
  let passed = 0
  for (let index = 1; index <= repeat; index += 1) {
    if (repeat > 1) console.log(`--- run ${String(index)} of ${String(repeat)}`)
    if (await run()) passed += 1
  }
  if (repeat > 1) console.log(`${String(passed)} of ${String(repeat)} runs passed`)
  if (passed < repeat) process.exitCode = 1
}

// ---- Static server -----------------------------------------------------------

export const TYPES: Record<string, string> = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.wasm': 'application/wasm',
  '.gif': 'image/gif',
  '.mp4': 'video/mp4',
  '.png': 'image/png',
  '.ttf': 'font/ttf',
  '.xml': 'application/xml; charset=utf-8',
}

export interface Served {
  body: Buffer
  type: string
}

/** The built package's own files, at `/bobcat-wasm/pkg/<name>` and `/bobcat-wasm/dist/<name>`. */
export function packageFile(served: string, pathname: string): Served | undefined {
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

function serve(
  file: (pathname: string) => Served | undefined,
  request: IncomingMessage,
  response: ServerResponse,
): void {
  const pathname = new URL(request.url ?? '/', 'http://localhost').pathname
  const found = file(pathname)
  // A threaded build needs a cross-origin-isolated page.
  response.setHeader('Cross-Origin-Opener-Policy', 'same-origin')
  response.setHeader('Cross-Origin-Embedder-Policy', 'require-corp')
  response.setHeader('Cross-Origin-Resource-Policy', 'same-origin')
  response.setHeader('Cache-Control', 'no-store')
  if (found === undefined) {
    response.writeHead(404).end()
    return
  }
  response.writeHead(200, { 'Content-Type': found.type }).end(found.body)
}

// ---- PNG -----------------------------------------------------------------------

export interface Image {
  width: number
  height: number
  rgba: Uint8Array
}

export type Rgb = [number, number, number]

/** Reads an 8-bit RGB or RGBA, non-interlaced PNG: what Chrome captures. */
export function readPng(png: Buffer): Image {
  let offset = 8
  let width = 0
  let height = 0
  let channels = 4
  const data: Buffer[] = []
  while (offset < png.length) {
    const length = png.readUInt32BE(offset)
    const type = png.toString('latin1', offset + 4, offset + 8)
    const body = png.subarray(offset + 8, offset + 8 + length)
    if (type === 'IHDR') {
      width = body.readUInt32BE(0)
      height = body.readUInt32BE(4)
      if (body[8] !== 8 || (body[9] !== 2 && body[9] !== 6) || body[12] !== 0) {
        throw new Error('only 8-bit RGB or RGBA, non-interlaced PNGs are read')
      }
      channels = body[9] === 6 ? 4 : 3
    } else if (type === 'IDAT') {
      data.push(body)
    }
    offset += 12 + length
  }
  const raw = inflateSync(Buffer.concat(data))
  const stride = width * channels
  const pixels = new Uint8Array(stride * height)
  for (let y = 0; y < height; y += 1) {
    const filter = raw[y * (stride + 1)]!
    const row = raw.subarray(y * (stride + 1) + 1, (y + 1) * (stride + 1))
    for (let x = 0; x < stride; x += 1) {
      const left = x >= channels ? pixels[y * stride + x - channels]! : 0
      const up = y > 0 ? pixels[(y - 1) * stride + x]! : 0
      const corner = x >= channels && y > 0 ? pixels[(y - 1) * stride + x - channels]! : 0
      let predicted = 0
      if (filter === 1) predicted = left
      else if (filter === 2) predicted = up
      else if (filter === 3) predicted = (left + up) >> 1
      else if (filter === 4) {
        const estimate = left + up - corner
        const [a, b, c] = [estimate - left, estimate - up, estimate - corner].map(Math.abs) as [
          number,
          number,
          number,
        ]
        predicted = a <= b && a <= c ? left : b <= c ? up : corner
      }
      pixels[y * stride + x] = (row[x]! + predicted) & 0xff
    }
  }
  const rgba = new Uint8Array(width * height * 4)
  for (let index = 0; index < width * height; index += 1) {
    rgba[index * 4] = pixels[index * channels]!
    rgba[index * 4 + 1] = pixels[index * channels + 1]!
    rgba[index * 4 + 2] = pixels[index * channels + 2]!
    rgba[index * 4 + 3] = channels === 4 ? pixels[index * channels + 3]! : 255
  }
  return { width, height, rgba }
}

export function at(image: Image, x: number, y: number): Rgb {
  const index = (y * image.width + x) * 4
  return [image.rgba[index]!, image.rgba[index + 1]!, image.rgba[index + 2]!]
}

export function near(actual: Rgb, expected: Rgb, tolerance = 4): boolean {
  return actual.every((channel, index) => Math.abs(channel - expected[index]!) <= tolerance)
}

// ---- Chrome ------------------------------------------------------------------

export interface ChromeEvent {
  method: string
  params: Record<string, unknown>
  sessionId?: string
}

export interface ChromeSession {
  send(
    method: string,
    params?: Record<string, unknown>,
    sessionId?: string,
  ): Promise<Record<string, unknown>>
  /** Calls `listener` with every event of the page and its attached Workers. */
  listen(listener: (event: ChromeEvent) => void): void
  close(): void
}

function connect(url: string): Promise<ChromeSession> {
  return new Promise((resolve, reject) => {
    const socket = new WebSocket(url)
    let next = 1
    const pending = new Map<number, { resolve: (value: Record<string, unknown>) => void; reject: (error: Error) => void }>()
    const listeners: ((event: ChromeEvent) => void)[] = []
    socket.addEventListener('message', (event) => {
      const message = JSON.parse(String(event.data)) as {
        id?: number
        result?: Record<string, unknown>
        error?: { message: string }
        method?: string
        params?: Record<string, unknown>
        sessionId?: string
      }
      if (message.id === undefined) {
        if (message.method !== undefined) {
          const delivered: ChromeEvent = { method: message.method, params: message.params ?? {} }
          if (message.sessionId !== undefined) delivered.sessionId = message.sessionId
          for (const listener of listeners) listener(delivered)
        }
        return
      }
      const waiter = pending.get(message.id)
      pending.delete(message.id)
      if (message.error !== undefined) waiter?.reject(new Error(message.error.message))
      else waiter?.resolve(message.result ?? {})
    })
    socket.addEventListener('error', () => reject(new Error(`cannot connect to ${url}`)))
    socket.addEventListener('open', () => {
      resolve({
        send(method, params = {}, sessionId) {
          const id = next
          next += 1
          socket.send(JSON.stringify({ id, method, params, sessionId }))
          return new Promise((done, fail) => pending.set(id, { resolve: done, reject: fail }))
        },
        listen(listener) {
          listeners.push(listener)
        },
        close() {
          socket.close()
        },
      })
    })
  })
}

function launch(chrome: string, profile: string): Promise<{ port: number; stop: () => Promise<void> }> {
  let stopped: () => Promise<void> = () => Promise.resolve()
  return new Promise((resolve, reject) => {
    const browser = spawn(
      chrome,
      [
        '--headless=new',
        '--remote-debugging-port=0',
        `--user-data-dir=${profile}`,
        '--no-first-run',
        '--no-default-browser-check',
        '--enable-unsafe-webgpu',
        '--force-device-scale-factor=1',
        // Large enough that the canvas lies inside the viewport whatever
        // the headless window keeps for itself.
        '--window-size=800,600',
        'about:blank',
      ],
      { stdio: ['ignore', 'ignore', 'pipe'] },
    )
    let errors = ''
    browser.stderr.setEncoding('utf8')
    browser.stderr.on('data', (text: string) => {
      errors += text
      const match = /DevTools listening on ws:\/\/[^:]+:(\d+)\//.exec(errors)
      if (match !== null) {
        resolve({ port: Number(match[1]), stop: () => stopped() })
      }
    })
    browser.on('error', reject)
    const exited = new Promise<void>((done) => browser.on('exit', () => done()))
    browser.on('exit', (code) => reject(new Error(`Chrome exited (${String(code)}): ${errors}`)))
    stopped = async () => {
      browser.kill()
      await exited
    }
  })
}

/**
 * Evaluates `expression` in the page and answers its value as JSON. With
 * `awaitPromise` a Promise is awaited first; an expression that throws or a
 * Promise that rejects is thrown here.
 */
export async function evaluate(
  session: ChromeSession,
  expression: string,
  awaitPromise = false,
): Promise<unknown> {
  const answer = await session.send('Runtime.evaluate', {
    expression,
    returnByValue: true,
    ...(awaitPromise ? { awaitPromise: true } : {}),
  })
  const thrown = answer['exceptionDetails'] as
    | { text?: string; exception?: { description?: string } }
    | undefined
  if (thrown !== undefined) {
    throw new Error(`the page threw: ${thrown.exception?.description ?? thrown.text ?? ''}`)
  }
  return (answer['result'] as { value?: unknown } | undefined)?.value
}

/** A PNG of the page's top-left `width` × `height` CSS px. */
export async function screenshot(session: ChromeSession, width: number, height: number): Promise<Buffer> {
  const answer = await session.send('Page.captureScreenshot', {
    format: 'png',
    clip: { x: 0, y: 0, width, height, scale: 1 },
  })
  return Buffer.from(String(answer['data']), 'base64')
}

export const delay = (ms: number): Promise<void> => new Promise((done) => setTimeout(done, ms))

/**
 * The value of `expression` once it is not `null` or `undefined`, read every
 * 100 ms; past `timeout` ms the check fails with `message`.
 */
export async function poll(
  session: ChromeSession,
  expression: string,
  timeout: number,
  message: string,
): Promise<unknown> {
  const deadline = Date.now() + timeout
  while (Date.now() < deadline) {
    const value = await evaluate(session, expression)
    if (value !== null && value !== undefined) return value
    await delay(100)
  }
  throw new Error(message)
}

/**
 * Collects the console output and uncaught exceptions of the page and of
 * every Worker it starts, the Render Worker and its own Workers included:
 * where the resource system's notes (`console.warn`) go.
 */
async function captureConsole(session: ChromeSession, lines: string[]): Promise<void> {
  const attach = (sessionId?: string): Promise<unknown> =>
    Promise.all([
      session.send('Runtime.enable', {}, sessionId),
      session.send(
        'Target.setAutoAttach',
        { autoAttach: true, waitForDebuggerOnStart: true, flatten: true },
        sessionId,
      ),
    ]).then(() =>
      sessionId === undefined
        ? undefined
        : session.send('Runtime.runIfWaitingForDebugger', {}, sessionId),
    )
  session.listen((event) => {
    if (event.method === 'Target.attachedToTarget') {
      const attached = event.params['sessionId'] as string
      void attach(attached).catch(() => undefined)
    } else if (event.method === 'Runtime.consoleAPICalled') {
      const args = (event.params['args'] as { value?: unknown; description?: string }[]) ?? []
      lines.push(
        `[${String(event.params['type'])}] ${args.map((arg) => String(arg.value ?? arg.description)).join(' ')}`,
      )
    } else if (event.method === 'Runtime.exceptionThrown') {
      const details = event.params['exceptionDetails'] as { text?: string; exception?: { description?: string } }
      lines.push(`[exception] ${details.exception?.description ?? details.text ?? ''}`)
    }
  })
  await attach()
}

export function printConsole(lines: readonly string[]): void {
  console.log(`console of the page and its Workers (${String(lines.length)} lines):`)
  for (const line of lines) console.log(`  ${line}`)
}

export interface BrowserPage {
  /** The protocol connection to the page, which has navigated to the server's `/`. */
  session: ChromeSession
  /** The console of the page and its Workers, as it arrives. */
  consoleLines: string[]
  /** Closes the connection, stops Chrome and the server and removes the profile. */
  close(): Promise<void>
}

/**
 * Serves `file` from `127.0.0.1`, starts headless Chrome with a fresh
 * profile and navigates its page to the server's `/`, capturing the console
 * from before the navigation on.
 */
export async function openPage(
  chrome: string,
  profilePrefix: string,
  file: (pathname: string) => Served | undefined,
): Promise<BrowserPage> {
  const server = createServer((request, response) => serve(file, request, response))
  await new Promise<void>((done) => server.listen(0, '127.0.0.1', done))
  const origin = `http://127.0.0.1:${String((server.address() as AddressInfo).port)}`
  const profile = mkdtempSync(path.join(tmpdir(), profilePrefix))
  let browser: { port: number; stop: () => Promise<void> } | undefined
  let session: ChromeSession | undefined
  const close = async (): Promise<void> => {
    session?.close()
    try {
      await browser?.stop()
    } finally {
      server.close()
      rmSync(profile, { recursive: true, force: true })
    }
  }
  try {
    browser = await launch(chrome, profile)
    const targets = (await (await fetch(`http://127.0.0.1:${String(browser.port)}/json/list`)).json()) as {
      type: string
      webSocketDebuggerUrl: string
    }[]
    const target = targets.find((candidate) => candidate.type === 'page')
    if (target === undefined) throw new Error('Chrome opened no page')
    session = await connect(target.webSocketDebuggerUrl)
    const consoleLines: string[] = []
    await captureConsole(session, consoleLines)
    await session.send('Page.enable')
    await session.send('Page.navigate', { url: `${origin}/` })
    return { session, consoleLines, close }
  } catch (error) {
    await close()
    throw error
  }
}
