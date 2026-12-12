import assert from 'node:assert/strict'
import test, { type TestContext } from 'node:test'

import type {
  BobcatCanvasOptions,
  BobcatDevtoolsSession,
  DevtoolsHandlers,
} from '../js/facade.ts'
import type { RenderWorkerMessage } from '../js/protocol.d.ts'

// The fields these assertions read from a message the facade posted.
interface PostedMessage {
  type: string
  devtools?: unknown
  message?: unknown
  operation?: string
  request?: number
  session?: number
}

type FakeMessageListener = (event: { data: unknown }) => void

class FakeCanvas {
  style = { touchAction: '' }

  addEventListener(): void {}
  removeEventListener(): void {}

  getBoundingClientRect(): {
    height: number
    left: number
    top: number
    width: number
  } {
    return { height: 100, left: 0, top: 0, width: 100 }
  }

  hasPointerCapture(): boolean {
    return false
  }

  releasePointerCapture(): void {}
  setPointerCapture(): void {}

  transferControlToOffscreen(): { fake: string } {
    return { fake: 'offscreen-canvas' }
  }
}

class FakeWorker {
  static instances: FakeWorker[] = []

  #listeners = new Map<string, Set<FakeMessageListener>>()
  messages: PostedMessage[] = []
  // Operations answered with this refusal instead of success.
  refusals = new Map<string, string>()
  // Operations left unanswered; the test answers them with `answer`.
  held = new Set<string>()
  terminated = false

  constructor() {
    FakeWorker.instances.push(this)
  }

  addEventListener(name: string, listener: FakeMessageListener): void {
    let listeners = this.#listeners.get(name)
    if (listeners === undefined) {
      listeners = new Set()
      this.#listeners.set(name, listeners)
    }
    listeners.add(listener)
  }

  removeEventListener(name: string, listener: FakeMessageListener): void {
    this.#listeners.get(name)?.delete(listener)
  }

  postMessage(message: PostedMessage): void {
    this.messages.push(message)
    if (message.type === 'bobcat-init') {
      queueMicrotask(() => this.emit({ type: 'bobcat-ready' }))
    } else if (message.type === 'bobcat-request') {
      if (this.held.has(message.operation ?? '')) {
        return
      }
      const refusal = this.refusals.get(message.operation ?? '')
      queueMicrotask(() => this.answer(message.request!, refusal))
    }
  }

  answer(request: number, refusal?: string): void {
    this.emit(
      refusal === undefined
        ? { ok: true, request, type: 'bobcat-response' }
        : { error: refusal, ok: false, request, type: 'bobcat-response' },
    )
  }

  terminate(): void {
    this.terminated = true
  }

  emit(data: unknown): void {
    for (const listener of this.#listeners.get('message') ?? []) {
      listener({ data })
    }
  }

  posted(type: string, operation?: string): PostedMessage[] {
    return this.messages.filter(
      (message) =>
        message.type === type &&
        (operation === undefined || message.operation === operation),
    )
  }
}

const replacedGlobals = new Map<string, PropertyDescriptor | undefined>()

function replaceGlobal(name: string, value: unknown): void {
  replacedGlobals.set(name, Object.getOwnPropertyDescriptor(globalThis, name))
  Object.defineProperty(globalThis, name, {
    configurable: true,
    value,
    writable: true,
  })
}

replaceGlobal('HTMLCanvasElement', FakeCanvas)
replaceGlobal('Worker', FakeWorker)
replaceGlobal('crossOriginIsolated', true)
replaceGlobal('document', { baseURI: 'https://example.test/app/' })

const { BobcatCanvas, LYNX_XML_PAGE_CONFIG } = await import('../js/facade.ts')

test.after(() => {
  for (const [name, descriptor] of replacedGlobals) {
    if (descriptor === undefined) {
      delete (globalThis as Record<string, unknown>)[name]
    } else {
      Object.defineProperty(globalThis, name, descriptor)
    }
  }
})

async function createCanvas(
  t: TestContext,
  options: BobcatCanvasOptions = { devtools: true },
): Promise<{
  canvas: Awaited<ReturnType<typeof BobcatCanvas.create>>
  worker: FakeWorker
}> {
  FakeWorker.instances.length = 0
  const canvas = await BobcatCanvas.create(
    new FakeCanvas() as unknown as HTMLCanvasElement,
    100,
    100,
    1,
    LYNX_XML_PAGE_CONFIG,
    options,
  )
  t.after(() => canvas.dispose())
  return { canvas, worker: FakeWorker.instances[0]! }
}

// Handlers that record what reached them.
function recorder(): DevtoolsHandlers & { closes: number; messages: string[] } {
  const record = {
    closes: 0,
    messages: [] as string[],
    onClose: () => {
      record.closes += 1
    },
    onMessage: (message: string) => {
      record.messages.push(message)
    },
  }
  return record
}

// Attaches a session and answers the number its request carried.
async function attach(
  canvas: Awaited<ReturnType<typeof BobcatCanvas.create>>,
  worker: FakeWorker,
  handlers: DevtoolsHandlers,
): Promise<{ number: number; session: BobcatDevtoolsSession }> {
  const session = await canvas.attachDevtools(handlers)
  const request = worker.posted('bobcat-request', 'devtoolsAttach').at(-1)!
  return { number: request.session!, session }
}

function devtoolsMessage(session: number, message: string): RenderWorkerMessage {
  return { message, session, type: 'bobcat-devtools' }
}

function devtoolsClosed(session: number): RenderWorkerMessage {
  return { session, type: 'bobcat-devtools-closed' }
}

test('the init message carries the devtools option, false by default', async (t) => {
  const { canvas: on, worker: onWorker } = await createCanvas(t)
  assert.equal(onWorker.posted('bobcat-init')[0]!.devtools, true)
  await on.dispose()

  const { canvas: off, worker: offWorker } = await createCanvas(t, {})
  assert.equal(offWorker.posted('bobcat-init')[0]!.devtools, false)
  await off.dispose()

  await assert.rejects(
    BobcatCanvas.create(
      new FakeCanvas() as unknown as HTMLCanvasElement,
      100,
      100,
      1,
      LYNX_XML_PAGE_CONFIG,
      { devtools: 'yes' } as unknown as BobcatCanvasOptions,
    ),
    { name: 'TypeError', message: /options\.devtools must be a boolean/u },
  )
})

test('a canvas created without the option refuses to attach and posts nothing', async (t) => {
  const { canvas, worker } = await createCanvas(t, {})
  await assert.rejects(canvas.attachDevtools(recorder()), /devtools: true/u)
  assert.deepEqual(worker.posted('bobcat-request', 'devtoolsAttach'), [])
  await canvas.dispose()
})

test('attach posts its request and resolves on the response', async (t) => {
  const { canvas, worker } = await createCanvas(t)
  worker.held.add('devtoolsAttach')
  let resolved = false
  const attaching = canvas.attachDevtools(recorder()).then((session) => {
    resolved = true
    return session
  })
  const [request] = worker.posted('bobcat-request', 'devtoolsAttach')
  assert.equal(typeof request!.session, 'number')
  await Promise.resolve()
  assert.equal(resolved, false)

  worker.answer(request!.request!)
  const session = await attaching
  assert.equal(session.closed, false)
  await canvas.dispose()
})

test('a refused attach rejects with the Worker\'s reason and leaves no session', async (t) => {
  const { canvas, worker } = await createCanvas(t)
  worker.refusals.set('devtoolsAttach', 'devtools cannot attach: no page is loaded')
  await assert.rejects(canvas.attachDevtools(recorder()), /no page is loaded/u)

  worker.refusals.clear()
  const { session } = await attach(canvas, worker, recorder())
  assert.equal(session.closed, false)
  await canvas.dispose()
})

test('send posts the text unparsed under the session number', async (t) => {
  const { canvas, worker } = await createCanvas(t)
  const { number, session } = await attach(canvas, worker, recorder())
  const text = '{"id":1,"method":"DOM.getDocument","params":{"depth":-1}}'
  session.send(text)
  assert.deepEqual(worker.posted('bobcat-devtools-send'), [
    { message: text, session: number, type: 'bobcat-devtools-send' },
  ])
  await canvas.dispose()
})

test('messages reach onMessage only for the open session number', async (t) => {
  const { canvas, worker } = await createCanvas(t)
  const handlers = recorder()
  const { number } = await attach(canvas, worker, handlers)

  worker.emit(devtoolsMessage(number, '{"id":1,"result":{}}'))
  worker.emit(devtoolsMessage(number + 1, '{"id":2,"result":{}}'))
  worker.emit(devtoolsClosed(number + 1))
  worker.emit(devtoolsMessage(number, '{"method":"DOM.documentUpdated","params":{}}'))

  assert.deepEqual(handlers.messages, [
    '{"id":1,"result":{}}',
    '{"method":"DOM.documentUpdated","params":{}}',
  ])
  assert.equal(handlers.closes, 0)
  await canvas.dispose()
})

test('a close message calls onClose once, closes the session and frees the canvas', async (t) => {
  const { canvas, worker } = await createCanvas(t)
  const handlers = recorder()
  const { number, session } = await attach(canvas, worker, handlers)

  worker.emit(devtoolsClosed(number))
  worker.emit(devtoolsClosed(number))
  worker.emit(devtoolsMessage(number, '{"id":3,"result":{}}'))
  assert.equal(handlers.closes, 1)
  assert.equal(session.closed, true)
  assert.deepEqual(handlers.messages, [])

  session.send('{"id":4,"method":"DOM.enable"}')
  session.detach()
  assert.deepEqual(worker.posted('bobcat-devtools-send'), [])
  assert.deepEqual(worker.posted('bobcat-request', 'devtoolsDetach'), [])

  const next = await attach(canvas, worker, recorder())
  assert.notEqual(next.number, number)
  await canvas.dispose()
  assert.equal(handlers.closes, 1)
})

test('detach posts devtoolsDetach and never calls onClose', async (t) => {
  const { canvas, worker } = await createCanvas(t)
  const handlers = recorder()
  const { number, session } = await attach(canvas, worker, handlers)

  session.detach()
  assert.equal(session.closed, true)
  const detaches = worker.posted('bobcat-request', 'devtoolsDetach')
  assert.equal(detaches.length, 1)
  assert.equal(detaches[0]!.session, number)

  session.detach()
  session.send('{"id":5,"method":"CSS.enable"}')
  worker.emit(devtoolsMessage(number, '{"id":6,"result":{}}'))
  worker.emit(devtoolsClosed(number))
  assert.equal(worker.posted('bobcat-request', 'devtoolsDetach').length, 1)
  assert.deepEqual(worker.posted('bobcat-devtools-send'), [])
  assert.deepEqual(handlers.messages, [])

  await canvas.dispose()
  assert.equal(handlers.closes, 0)
})

test('dispose calls onClose for the open session', async (t) => {
  const { canvas, worker } = await createCanvas(t)
  const handlers = recorder()
  const { session } = await attach(canvas, worker, handlers)

  await canvas.dispose()
  assert.equal(handlers.closes, 1)
  assert.equal(session.closed, true)
  session.send('{"id":7,"method":"DOM.enable"}')
  assert.deepEqual(worker.posted('bobcat-devtools-send'), [])
})

test('a fatal Worker error calls onClose once', async (t) => {
  const { canvas, worker } = await createCanvas(t)
  const handlers = recorder()
  const { session } = await attach(canvas, worker, handlers)

  worker.emit({ message: 'the Render Worker failed', type: 'bobcat-error' })
  assert.equal(handlers.closes, 1)
  assert.equal(session.closed, true)
  await canvas.dispose()
  assert.equal(handlers.closes, 1)
})

test('a second attach while one is attaching or open rejects', async (t) => {
  const { canvas, worker } = await createCanvas(t)
  worker.held.add('devtoolsAttach')
  const first = canvas.attachDevtools(recorder())
  await assert.rejects(canvas.attachDevtools(recorder()), /is open/u)

  const [request] = worker.posted('bobcat-request', 'devtoolsAttach')
  worker.answer(request!.request!)
  const session = await first
  await assert.rejects(canvas.attachDevtools(recorder()), /is open/u)
  assert.equal(worker.posted('bobcat-request', 'devtoolsAttach').length, 1)

  session.detach()
  worker.held.clear()
  await attach(canvas, worker, recorder())
  await canvas.dispose()
})

test('a session that ends while attaching rejects the attach and calls no handler', async (t) => {
  const { canvas, worker } = await createCanvas(t)
  worker.held.add('devtoolsAttach')
  const handlers = recorder()
  const attaching = canvas.attachDevtools(handlers)

  worker.emit({ message: 'the Render Worker failed', type: 'bobcat-error' })
  await assert.rejects(attaching, /the Render Worker failed/u)
  assert.equal(handlers.closes, 0)
  await canvas.dispose()
})
