import assert from 'node:assert/strict'
import test from 'node:test'
import { setFlagsFromString } from 'node:v8'
import { runInNewContext } from 'node:vm'

import { createDisplayFrames } from '../js/display-frame.ts'

// A full collection, which `--expose-gc` names `gc` in a context created
// after the flag is set.
setFlagsFromString('--expose-gc')
const collectGarbage = runInNewContext('gc') as () => void

// A scope whose animation frames run only when the test runs them.
function createScope() {
  const callbacks = new Map<number, (timestamp: number) => void>()
  const cancelled: number[] = []
  let nextHandle = 1
  return {
    cancelled,
    callbacks,
    requestAnimationFrame(callback: (timestamp: number) => void): number {
      const handle = nextHandle
      nextHandle += 1
      callbacks.set(handle, callback)
      return handle
    },
    cancelAnimationFrame(handle: number): void {
      cancelled.push(handle)
      callbacks.delete(handle)
    },
    runFrame(timestamp: number): void {
      const pending = [...callbacks.values()]
      callbacks.clear()
      for (const callback of pending) {
        callback(timestamp)
      }
    },
  }
}

test('a wait resolves at the next animation frame with its timestamp', async () => {
  const scope = createScope()
  const frames = createDisplayFrames(scope, 16)

  const wait = frames.next()
  assert.equal(scope.callbacks.size, 1)
  scope.runFrame(32.5)
  assert.equal(await wait, 32.5)

  frames.release()
  assert.deepEqual(scope.cancelled, [], 'a release with nothing pending cancels nothing')
})

test('a release ends the pending wait without a frame and cancels its request', async () => {
  const scope = createScope()
  const frames = createDisplayFrames(scope, 16)

  const wait = frames.next()
  frames.release()
  assert.equal(await Promise.race([wait, Promise.resolve('pending')]), undefined)
  assert.deepEqual(scope.cancelled, [1])
  assert.equal(scope.callbacks.size, 0)

  frames.release()
  assert.deepEqual(scope.cancelled, [1], 'and a second release finds nothing')

  const next = frames.next()
  scope.runFrame(48)
  assert.equal(await next, 48, 'the next wait takes the next frame')
})

test('a timer stands in where the scope has no animation frames', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const frames = createDisplayFrames({}, 16)

  let settled: number | undefined | 'pending' = 'pending'
  const wait = frames.next().then((timestamp) => {
    settled = timestamp
  })
  t.mock.timers.tick(15)
  await Promise.resolve()
  assert.equal(settled, 'pending')
  t.mock.timers.tick(1)
  await wait
  assert.equal(typeof settled, 'number')

  const released = frames.next()
  frames.release()
  assert.equal(await Promise.race([released, Promise.resolve('pending')]), undefined)
  t.mock.timers.tick(16)
})

test('a hidden document ends the pending wait, and no frame is waited for until it is shown', async () => {
  const scope = createScope()
  const frames = createDisplayFrames(scope, 16)
  assert.equal(frames.waitsForFrame(() => true), true)

  const wait = frames.next()
  frames.setHidden(true)
  assert.equal(await Promise.race([wait, Promise.resolve('pending')]), undefined)
  assert.deepEqual(scope.cancelled, [1])
  assert.equal(
    frames.waitsForFrame(() => true),
    false,
    'a frame owed while the document is hidden is not waited for',
  )

  frames.setHidden(false)
  assert.equal(frames.waitsForFrame(() => true), true)
  assert.equal(frames.waitsForFrame(() => false), false)
})

test('showing the document ends no wait', async () => {
  const scope = createScope()
  const frames = createDisplayFrames(scope, 16)

  const wait = frames.next()
  frames.setHidden(false)
  assert.equal(await Promise.race([wait, Promise.resolve('pending')]), 'pending')
  scope.runFrame(16)
  assert.equal(await wait, 16)
})

test('the painter is given each visibility once, the first call giving the current one', () => {
  const frames = createDisplayFrames(createScope(), 16)
  assert.equal(frames.takeOcclusion(), false, 'the first call gives the shown state')
  assert.equal(frames.takeOcclusion(), undefined, 'a repeat gives nothing')

  frames.setHidden(true)
  assert.equal(frames.takeOcclusion(), true, 'a change gives the new state')
  assert.equal(frames.takeOcclusion(), undefined)

  frames.setHidden(false)
  assert.equal(frames.takeOcclusion(), false)
  assert.equal(frames.takeOcclusion(), undefined)
})

test('a document hidden before the first call gives the hidden state first', () => {
  const frames = createDisplayFrames(createScope(), 16)
  frames.setHidden(true)
  assert.equal(frames.takeOcclusion(), true)
  assert.equal(frames.takeOcclusion(), undefined)
})

test('a change and back before a call gives the painter nothing', () => {
  const frames = createDisplayFrames(createScope(), 16)
  assert.equal(frames.takeOcclusion(), false)

  frames.setHidden(true)
  frames.setHidden(false)
  assert.equal(frames.takeOcclusion(), undefined, 'the painter already has the shown state')

  frames.setHidden(true)
  assert.equal(frames.takeOcclusion(), true)
  frames.setHidden(false)
  frames.setHidden(true)
  assert.equal(frames.takeOcclusion(), undefined, 'the painter already has the hidden state')
})

// Whether `promise` has settled once the microtasks queued before the next
// macrotask have run: a wait that a race ends settles a microtask after the
// race's input does.
async function hasSettled(promise: Promise<unknown>): Promise<boolean> {
  let settled = false
  void promise.then(
    () => {
      settled = true
    },
    () => {
      settled = true
    },
  )
  await new Promise((resolve) => setImmediate(resolve))
  return settled
}

// An engine event that comes only when the test ends it.
function createEngineEvent() {
  let end: () => void = () => undefined
  const event = new Promise<void>((resolve) => {
    end = resolve
  })
  return { event, end }
}

test('showing the document ends every engine wait begun while it was hidden', async () => {
  const frames = createDisplayFrames(createScope(), 16)
  frames.setHidden(true)
  const engine = createEngineEvent()
  const first = frames.waitForEngine(engine.event)
  const second = frames.waitForEngine(engine.event)

  frames.setHidden(true)
  assert.equal(await hasSettled(first), false, 'hiding the document again ends no wait')

  frames.setHidden(false)
  assert.equal(await first, undefined)
  assert.equal(await second, undefined)
})

test('an engine event ends a wait begun while the document is hidden', async () => {
  const frames = createDisplayFrames(createScope(), 16)
  frames.setHidden(true)
  const engine = createEngineEvent()
  const wait = frames.waitForEngine(engine.event)
  engine.end()
  assert.equal(await wait, undefined)
})

test('an engine wait begun while the document is shown waits for the engine alone', async () => {
  const frames = createDisplayFrames(createScope(), 16)
  const engine = createEngineEvent()
  const wait = frames.waitForEngine(engine.event)

  frames.setHidden(true)
  frames.setHidden(false)
  assert.equal(
    await hasSettled(wait),
    false,
    'showing the document ends no wait begun while it was shown',
  )

  engine.end()
  assert.equal(await wait, undefined)
})

test('each hidden period ends its own engine waits', async () => {
  const frames = createDisplayFrames(createScope(), 16)
  const engine = createEngineEvent()
  frames.setHidden(true)
  const earlier = frames.waitForEngine(engine.event)
  frames.setHidden(false)
  assert.equal(await earlier, undefined)

  frames.setHidden(true)
  const wait = frames.waitForEngine(engine.event)
  assert.equal(
    await hasSettled(wait),
    false,
    'an earlier showing does not end a wait of a later hidden period',
  )
  frames.setHidden(false)
  assert.equal(await wait, undefined)
})

// Whether the promise `begin` answers is collected once nothing but this
// function's weak reference names it: each round lets the jobs queued so far
// run, so that the reference holds it no longer, then collects.
async function isCollected(begin: () => Promise<unknown>): Promise<boolean> {
  const wait = new WeakRef(begin())
  for (let round = 0; round < 8; round += 1) {
    await new Promise((resolve) => setImmediate(resolve))
    collectGarbage()
    if (wait.deref() === undefined) {
      return true
    }
  }
  return false
}

test('an engine wait that has ended leaves nothing held while the document stays hidden', async () => {
  const frames = createDisplayFrames(createScope(), 16)
  frames.setHidden(true)
  const engine = createEngineEvent()
  engine.end()

  for (let wait = 0; wait < 3; wait += 1) {
    assert.equal(
      await isCollected(() => frames.waitForEngine(engine.event)),
      true,
      `wait ${wait} is held after its event ended it`,
    )
  }
  assert.equal(
    await isCollected(() => frames.waitForEngine(new Promise<void>(() => undefined))),
    false,
    'a wait whose event has not come is held until the document is shown',
  )
})

test('a rejected engine event rejects a wait begun while the document is hidden', async () => {
  const frames = createDisplayFrames(createScope(), 16)
  frames.setHidden(true)
  const failure = new Error('the engine stopped')
  await assert.rejects(frames.waitForEngine(Promise.reject(failure)), failure)

  const collected = await isCollected(() => {
    const wait = frames.waitForEngine(Promise.reject(failure))
    wait.catch(() => undefined)
    return wait
  })
  assert.equal(collected, true, 'a rejected wait is held no more than a resolved one')
})
