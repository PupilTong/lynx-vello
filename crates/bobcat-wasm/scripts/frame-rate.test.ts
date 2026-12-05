import assert from 'node:assert/strict'
import test from 'node:test'

import {
  createFrameRateMonitor,
  monitorFrameRate,
  type FrameRateMonitorOptions,
} from '../js/frame-rate.ts'

function clock(options?: FrameRateMonitorOptions) {
  const callbacks = new Map<number, (timestamp: number) => void>()
  let nextId = 1
  let requests = 0
  let cancels = 0
  const reports: number[] = []
  const monitor = createFrameRateMonitor(
    (next) => {
      requests += 1
      const id = nextId
      nextId += 1
      callbacks.set(id, next)
      return id
    },
    (id) => {
      cancels += 1
      callbacks.delete(id)
    },
    (fps) => reports.push(fps),
    options,
  )
  return {
    reports,
    wake: () => monitor.wake(),
    stop: () => monitor.stop(),
    get pending() {
      return callbacks.size
    },
    get requests() {
      return requests
    },
    get cancels() {
      return cancels
    },
    tick(timestamp: number) {
      const pending = [...callbacks.entries()]
      callbacks.clear()
      for (const [, next] of pending) {
        next(timestamp)
      }
    },
    tickRange(startMs: number, endMs: number, stepMs: number) {
      for (let time = startMs; time <= endMs; time += stepMs) {
        this.tick(time)
      }
    },
  }
}

test('reports elapsed rAF cadence, including dropped frames, twice a second', () => {
  let callback: ((timestamp: number) => void) | undefined
  const reports: number[] = []
  const stop = monitorFrameRate(
    (next) => {
      callback = next
      return 1
    },
    () => {
      callback = undefined
    },
    (fps) => reports.push(fps),
  )
  const tick = (timestamp: number) => {
    const next = callback
    callback = undefined
    next?.(timestamp)
  }

  tick(0)
  for (let time = 20; time < 500; time += 20) tick(time)
  assert.deepEqual(reports, [])
  tick(500)
  assert.deepEqual(reports, [50])
  for (let time = 550; time <= 1000; time += 50) tick(time)
  assert.deepEqual(reports, [50, 20])
  stop()
})

test('starts a fresh sample after rAF resumes and cancels on disposal', () => {
  const timer = clock()
  timer.tick(0)
  timer.tick(20)
  timer.tick(5000)
  timer.tickRange(5020, 5500, 20)
  assert.deepEqual(timer.reports, [50])
  timer.stop()
  timer.tick(6000)
  assert.deepEqual(timer.reports, [50])
})

test('initial boot reports one window then suspends rAF when idle', () => {
  const timer = clock({ isActive: () => false })
  assert.equal(timer.pending, 1)
  assert.equal(timer.requests, 1)

  timer.tickRange(0, 500, 20)
  assert.deepEqual(timer.reports, [50])
  assert.equal(timer.pending, 1)

  // Grace window is 600ms by default: finishes sampling at t=600 and suspends.
  timer.tickRange(520, 600, 20)
  assert.equal(timer.pending, 0)
  const requestsAtIdle = timer.requests

  // No further rAF callbacks are scheduled while idle.
  timer.tick(620)
  timer.tick(5000)
  assert.equal(timer.requests, requestsAtIdle)
  assert.equal(timer.pending, 0)
  assert.deepEqual(timer.reports, [50])
})

test('stays active while isActive returns true and suspends once idle', () => {
  let active = true
  const timer = clock({ isActive: () => active })

  timer.tickRange(0, 2000, 20)
  assert.deepEqual(timer.reports, [50, 50, 50, 50])
  assert.equal(timer.pending, 1)

  // Once activity ends past the initial grace window, sampling stops on the next tick.
  active = false
  timer.tick(2020)
  assert.equal(timer.pending, 0)
  assert.deepEqual(timer.reports, [50, 50, 50, 50])
})

test('completes the initial sample window even if activity ends early', () => {
  let active = true
  const timer = clock({ isActive: () => active })

  timer.tickRange(0, 200, 20)
  active = false
  timer.tickRange(220, 500, 20)
  assert.deepEqual(timer.reports, [50])
  assert.equal(timer.pending, 1)

  timer.tickRange(520, 600, 20)
  assert.equal(timer.pending, 0)
})

test('resumes with a fresh window after short (<2000ms) and long (>2000ms) idle gaps', () => {
  const timer = clock({ isActive: () => false })

  // Initial window -> suspend at t=600.
  timer.tickRange(0, 600, 20)
  assert.deepEqual(timer.reports, [50])
  assert.equal(timer.pending, 0)

  // Short idle gap of 800ms (< 2000ms hidden-tab threshold): must still reset `start`.
  timer.wake()
  assert.equal(timer.pending, 1)
  timer.tickRange(1400, 1900, 20)
  assert.deepEqual(timer.reports, [50, 50])
  timer.tickRange(1920, 2000, 20)
  assert.equal(timer.pending, 0)

  // Long idle gap of 5000ms (> 2000ms): also resumes with a fresh 50 fps window.
  timer.wake()
  assert.equal(timer.pending, 1)
  timer.tickRange(7000, 7500, 20)
  assert.deepEqual(timer.reports, [50, 50, 50])
  timer.tickRange(7520, 7600, 20)
  assert.equal(timer.pending, 0)
})

test('coalesces duplicate wake calls while armed and extends grace window', () => {
  const timer = clock({ isActive: () => false })

  timer.tickRange(0, 480, 20)
  assert.equal(timer.pending, 1)

  // Multiple wakes while armed must not schedule duplicate rAF callbacks.
  timer.wake()
  timer.wake()
  assert.equal(timer.pending, 1)

  // Grace refreshes from the next tick (500 + 600 = 1100), so a second window reports at 1000.
  timer.tickRange(500, 1000, 20)
  assert.deepEqual(timer.reports, [50, 50])
  assert.equal(timer.pending, 1)

  timer.tickRange(1020, 1100, 20)
  assert.equal(timer.pending, 0)
})

test('supports wake inside report callback and stop while idle or armed', () => {
  let wakeInsideReport = true
  const reports: number[] = []
  let callback: ((timestamp: number) => void) | undefined
  let cancels = 0
  const monitor = createFrameRateMonitor(
    (next) => {
      callback = next
      return 1
    },
    () => {
      cancels += 1
      callback = undefined
    },
    (fps) => {
      reports.push(fps)
      if (wakeInsideReport) {
        wakeInsideReport = false
        monitor.wake()
      }
    },
    { isActive: () => false },
  )
  const tickRange = (startMs: number, endMs: number, stepMs: number) => {
    for (let time = startMs; time <= endMs; time += stepMs) {
      const next = callback
      callback = undefined
      next?.(time)
    }
  }

  tickRange(0, 500, 20)
  assert.deepEqual(reports, [50])
  assert.ok(callback !== undefined)

  // Keep running through the extended grace window (520 + 600 = 1120) and report again at 1000.
  tickRange(520, 1100, 20)
  assert.deepEqual(reports, [50, 50])
  assert.ok(callback !== undefined)
  tickRange(1120, 1120, 20)
  assert.equal(callback, undefined)

  // Stopping while already idle does not call cancel unnecessarily and ignores future wakes.
  monitor.stop()
  assert.equal(cancels, 0)
  monitor.wake()
  assert.equal(callback, undefined)

  // Stopping while armed cancels the pending rAF callback once.
  const armed = clock({ isActive: () => false })
  assert.equal(armed.pending, 1)
  armed.stop()
  assert.equal(armed.pending, 0)
  assert.equal(armed.cancels, 1)
  armed.wake()
  assert.equal(armed.pending, 0)
})
