// What the package's browser checks (`render-check.ts`,
// `native-element-check.ts`) share: a headless Chrome driven over the
// DevTools protocol through Node's `WebSocket`, the console of a page and its
// Workers, the cross-origin isolation headers a threaded build needs, and a
// reader for the PNG screenshots Chrome captures. Node and Chrome are all it
// uses, so a check runs with nothing installed beyond the workspace.

import { spawn } from 'node:child_process'
import type { ServerResponse } from 'node:http'
import { inflateSync } from 'node:zlib'

/** The Chrome the checks launch unless `--chrome` or `CHROME` names one. */
export const DEFAULT_CHROME = '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'

export function argument(name: string): string | undefined {
  const index = process.argv.indexOf(name)
  return index === -1 ? undefined : process.argv[index + 1]
}

/** A threaded build needs a cross-origin-isolated page. */
export function isolate(response: ServerResponse): void {
  response.setHeader('Cross-Origin-Opener-Policy', 'same-origin')
  response.setHeader('Cross-Origin-Embedder-Policy', 'require-corp')
  response.setHeader('Cross-Origin-Resource-Policy', 'same-origin')
  response.setHeader('Cache-Control', 'no-store')
}

// ---- PNG -------------------------------------------------------------------

export interface Image {
  width: number
  height: number
  rgba: Uint8Array
}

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

export function at(image: Image, x: number, y: number): [number, number, number] {
  const index = (y * image.width + x) * 4
  return [image.rgba[index]!, image.rgba[index + 1]!, image.rgba[index + 2]!]
}

export function near(
  actual: [number, number, number],
  expected: [number, number, number],
  tolerance = 4,
): boolean {
  return actual.every((channel, index) => Math.abs(channel - expected[index]!) <= tolerance)
}

// ---- Chrome ----------------------------------------------------------------

export interface Event {
  method: string
  params: Record<string, unknown>
  sessionId?: string
}

export interface Session {
  send(
    method: string,
    params?: Record<string, unknown>,
    sessionId?: string,
  ): Promise<Record<string, unknown>>
  /** Calls `listener` with every event of the page and its attached Workers. */
  listen(listener: (event: Event) => void): void
  close(): void
}

export function connect(url: string): Promise<Session> {
  return new Promise((resolve, reject) => {
    const socket = new WebSocket(url)
    let next = 1
    const pending = new Map<
      number,
      { resolve: (value: Record<string, unknown>) => void; reject: (error: Error) => void }
    >()
    const listeners: ((event: Event) => void)[] = []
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
          const delivered: Event = { method: message.method, params: message.params ?? {} }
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

/**
 * Starts a headless Chrome on `profile` with `flags` added to the common
 * ones, and resolves with its DevTools port once it listens.
 */
export function launch(
  chrome: string,
  profile: string,
  flags: readonly string[],
): Promise<{ port: number; stop: () => Promise<void> }> {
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
        '--force-device-scale-factor=1',
        // Large enough that the checked area lies inside the viewport
        // whatever the headless window keeps for itself.
        '--window-size=800,600',
        ...flags,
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

/** The DevTools session of the one page a fresh Chrome opened. */
export async function pageSession(port: number): Promise<Session> {
  const targets = (await (await fetch(`http://127.0.0.1:${String(port)}/json/list`)).json()) as {
    type: string
    webSocketDebuggerUrl: string
  }[]
  const target = targets.find((candidate) => candidate.type === 'page')
  if (target === undefined) throw new Error('Chrome opened no page')
  return connect(target.webSocketDebuggerUrl)
}

export async function evaluate(session: Session, expression: string): Promise<unknown> {
  const answer = await session.send('Runtime.evaluate', {
    expression,
    returnByValue: true,
    awaitPromise: true,
  })
  return (answer['result'] as { value?: unknown } | undefined)?.value
}

export async function screenshot(
  session: Session,
  width: number,
  height: number,
): Promise<Buffer> {
  const answer = await session.send('Page.captureScreenshot', {
    format: 'png',
    clip: { x: 0, y: 0, width, height, scale: 1 },
  })
  return Buffer.from(String(answer['data']), 'base64')
}

export const delay = (ms: number): Promise<void> => new Promise((done) => setTimeout(done, ms))

/**
 * What the page stores in `window.renderCheck` once the card has loaded or
 * failed, within a minute.
 */
export async function loaded(session: Session): Promise<{ loaded?: number; error?: string }> {
  const deadline = Date.now() + 60_000
  while (Date.now() < deadline) {
    const state = (await evaluate(session, 'window.renderCheck ?? null')) as {
      loaded?: number
      error?: string
    } | null
    if (state !== null) return state
    await delay(100)
  }
  throw new Error('the card did not load within a minute')
}

/**
 * Collects the console output and uncaught exceptions of the page and of
 * every Worker it starts, the Render Worker and its own Workers included:
 * where the resource system's notes (`console.warn`) go.
 */
export async function captureConsole(session: Session, lines: string[]): Promise<void> {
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
      const details = event.params['exceptionDetails'] as {
        text?: string
        exception?: { description?: string }
      }
      lines.push(`[exception] ${details.exception?.description ?? details.text ?? ''}`)
    }
  })
  await attach()
}
