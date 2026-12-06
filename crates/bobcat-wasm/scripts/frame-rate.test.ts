import assert from 'node:assert/strict'
import test from 'node:test'

import { createFrameRateTracker } from '../js/frame-rate.ts'

function createHarness() {
  const reports: number[] = []
  const tracker = createFrameRateTracker((fps) => reports.push(fps))
  return {
    reports,
    record(timestamp: number) {
      tracker.recordFrame(timestamp)
    },
    recordRange(startMs: number, endMs: number, stepMs: number) {
      for (let time = startMs; time <= endMs; time += stepMs) {
        tracker.recordFrame(time)
      }
    },
    markIdle() {
      tracker.markIdle()
    },
    stop() {
      tracker.stop()
    },
  }
}

test('reports served vsync frame rate over 500 ms windows, including dropped frames', () => {
  const harness = createHarness()

  harness.record(0)
  for (let time = 20; time < 500; time += 20) harness.record(time)
  assert.deepEqual(harness.reports, [])

  harness.record(500)
  assert.deepEqual(harness.reports, [50])

  for (let time = 550; time <= 1000; time += 50) harness.record(time)
  assert.deepEqual(harness.reports, [50, 20])
  harness.stop()
})

test('starts a fresh window after hidden-tab gaps while remaining active', () => {
  const harness = createHarness()

  harness.record(0)
  harness.record(20)
  harness.record(5000)
  harness.recordRange(5020, 5500, 20)
  assert.deepEqual(harness.reports, [50])
  harness.stop()
})

test('emits 0 once on active-to-idle transition and suppresses duplicate markIdle calls', () => {
  const harness = createHarness()

  // Initial idle check before any served frame does not emit.
  harness.markIdle()
  assert.deepEqual(harness.reports, [])

  // Sub-window burst that finishes before 500 ms still emits 0 once on idle.
  harness.record(100)
  harness.record(120)
  assert.deepEqual(harness.reports, [])

  harness.markIdle()
  harness.markIdle()
  assert.deepEqual(harness.reports, [0])

  // Multi-window burst emits live fps, then emits 0 once when idle.
  harness.recordRange(1000, 1500, 20)
  harness.record(1520)
  assert.deepEqual(harness.reports, [0, 50])

  harness.markIdle()
  harness.markIdle()
  assert.deepEqual(harness.reports, [0, 50, 0])
})

test('resets the measurement window across short (<2000 ms) and long (>2000 ms) idle gaps', () => {
  const harness = createHarness()

  harness.recordRange(0, 500, 20)
  harness.record(520)
  harness.markIdle()
  assert.deepEqual(harness.reports, [50, 0])

  // Short idle gap of 800 ms (< 2000 ms hidden-tab threshold) must still start fresh.
  harness.recordRange(1320, 1820, 20)
  assert.deepEqual(harness.reports, [50, 0, 50])

  harness.markIdle()
  assert.deepEqual(harness.reports, [50, 0, 50, 0])

  // Long idle gap of 5000 ms (> 2000 ms) also starts a fresh 500 ms window.
  harness.recordRange(6820, 7320, 20)
  assert.deepEqual(harness.reports, [50, 0, 50, 0, 50])
})

test('ignores subsequent recordFrame and markIdle calls after stop, including re-entrant stop', () => {
  const reports: number[] = []
  const tracker = createFrameRateTracker((fps) => {
    reports.push(fps)
    tracker.stop()
  })

  for (let time = 0; time <= 500; time += 20) {
    tracker.recordFrame(time)
  }
  assert.deepEqual(reports, [50])

  // Stopped inside report(): further frames, idle transitions, and stop() are no-ops.
  tracker.recordFrame(520)
  tracker.recordFrame(1020)
  tracker.markIdle()
  tracker.stop()
  assert.deepEqual(reports, [50])
})
