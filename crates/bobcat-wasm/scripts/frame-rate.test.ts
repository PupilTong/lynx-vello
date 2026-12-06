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

test('reports wall-clock FPS for sparse 100 ms updates with markIdle after every frame, then emits 0 after 600 ms', (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const harness = createHarness()

  for (let time = 0; time <= 1000; time += 100) {
    if (time > 0) {
      t.mock.timers.tick(100)
    }
    harness.record(time)
    harness.markIdle()
    if (time < 500) {
      assert.deepEqual(harness.reports, [])
    } else if (time < 1000) {
      assert.deepEqual(harness.reports, [10])
    } else {
      assert.deepEqual(harness.reports, [10, 10])
    }
  }

  t.mock.timers.tick(599)
  assert.deepEqual(harness.reports, [10, 10])

  t.mock.timers.tick(1)
  assert.deepEqual(harness.reports, [10, 10, 0])
  harness.stop()
})

test('defers 0 emission by 600 ms on active-to-idle transition and suppresses duplicate markIdle calls', (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const harness = createHarness()

  // Initial idle check before any served frame does not emit or arm a timer.
  harness.markIdle()
  t.mock.timers.tick(1000)
  assert.deepEqual(harness.reports, [])

  // Sub-window burst that finishes before 500 ms emits 0 once after 600 ms idle.
  harness.record(100)
  harness.record(120)
  assert.deepEqual(harness.reports, [])

  harness.markIdle()
  harness.markIdle()
  t.mock.timers.tick(599)
  assert.deepEqual(harness.reports, [])

  t.mock.timers.tick(1)
  assert.deepEqual(harness.reports, [0])

  // Duplicate markIdle after transitioning to idle does not re-arm.
  harness.markIdle()
  t.mock.timers.tick(1000)
  assert.deepEqual(harness.reports, [0])

  // Multi-window burst emits live fps, then emits 0 once 600 ms after markIdle.
  harness.recordRange(1000, 1500, 20)
  harness.record(1520)
  assert.deepEqual(harness.reports, [0, 50])

  harness.markIdle()
  t.mock.timers.tick(300)
  harness.markIdle()
  assert.deepEqual(harness.reports, [0, 50])

  t.mock.timers.tick(300)
  assert.deepEqual(harness.reports, [0, 50, 0])
  harness.stop()
})

test('preserves window across short (<600 ms) idle gaps and resets after >=600 ms idle or >2000 ms gaps', (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const harness = createHarness()

  harness.recordRange(0, 500, 20)
  harness.record(520)
  harness.markIdle()
  assert.deepEqual(harness.reports, [50])

  // Resuming before 600 ms cancels the idle timer and keeps the open window.
  t.mock.timers.tick(300)
  harness.record(800)
  harness.record(1000)
  assert.deepEqual(harness.reports, [50, 6])

  // Waiting the full 600 ms emits 0 and resets the window for the next burst.
  harness.markIdle()
  t.mock.timers.tick(600)
  assert.deepEqual(harness.reports, [50, 6, 0])

  harness.recordRange(1600, 2100, 20)
  assert.deepEqual(harness.reports, [50, 6, 0, 50])

  // Long (>2000 ms) gap starts a fresh 500 ms window even without markIdle firing.
  harness.recordRange(7100, 7600, 20)
  assert.deepEqual(harness.reports, [50, 6, 0, 50, 50])
  harness.stop()
})

test('ignores subsequent recordFrame and markIdle calls after stop, clears pending idle timer, and handles re-entrant stop', (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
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
  t.mock.timers.tick(1000)
  assert.deepEqual(reports, [50])

  // Pending idle timer is cancelled on stop() and never emits 0 later.
  const pendingReports: number[] = []
  const pendingTracker = createFrameRateTracker((fps) => pendingReports.push(fps))
  pendingTracker.recordFrame(0)
  pendingTracker.recordFrame(20)
  pendingTracker.markIdle()
  t.mock.timers.tick(300)
  pendingTracker.stop()
  t.mock.timers.tick(1000)
  assert.deepEqual(pendingReports, [])
})
