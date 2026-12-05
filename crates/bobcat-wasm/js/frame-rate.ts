const SAMPLE_WINDOW_MS = 500
const IDLE_GRACE_MS = 600
const HIDDEN_GAP_MS = 2000

export interface FrameRateMonitorOptions {
  /**
   * Returns `true` while the monitored target still needs frames (for example,
   * `renderer.owesFrame()`). When omitted, the monitor stays active until stopped.
   */
  isActive?: () => boolean
  /**
   * How long (in rAF timestamp milliseconds) to keep sampling after `wake()`
   * or creation before suspending when `isActive()` is `false`.
   */
  idleGraceMs?: number
}

export interface FrameRateMonitor {
  /** Ensures rAF sampling is active and refreshes the post-activity grace window. */
  wake(): void
  /** Cancels any pending rAF callback and stops sampling permanently. */
  stop(): void
}

/**
 * Creates an activity-gated rAF cadence monitor that suspends scheduling when
 * idle so static views consume zero `requestAnimationFrame` wakeups.
 */
export function createFrameRateMonitor(
  request: (callback: (timestamp: number) => void) => number,
  cancel: (id: number) => void,
  report: (fps: number) => void,
  options: FrameRateMonitorOptions = {},
): FrameRateMonitor {
  const isActive = options.isActive ?? (() => true)
  const idleGraceMs = Math.max(0, options.idleGraceMs ?? IDLE_GRACE_MS)

  let start: number | undefined
  let previous: number | undefined
  let activeUntil: number | undefined
  let frames = 0
  let stopped = false
  let armed = false
  let sampling = false
  let needGraceRefresh = false
  let reportedSinceWake = false
  let id: number | undefined

  const resetWindow = (): void => {
    start = undefined
    previous = undefined
    frames = 0
  }

  const schedule = (): void => {
    if (stopped || armed) return
    armed = true
    id = request(sample)
  }

  const sample = (timestamp: number): void => {
    armed = false
    id = undefined
    if (stopped) return

    sampling = true
    try {
      if (needGraceRefresh) {
        activeUntil = timestamp + idleGraceMs
        needGraceRefresh = false
      }

      // A hidden tab or an idle pause starts a fresh window on the first tick.
      if (
        start === undefined ||
        (previous !== undefined && timestamp - previous > HIDDEN_GAP_MS)
      ) {
        start = timestamp
        frames = 0
        if (!reportedSinceWake) {
          activeUntil = Math.max(activeUntil ?? timestamp, timestamp + idleGraceMs)
        }
      } else {
        frames += 1
        const elapsed = timestamp - start
        if (elapsed >= SAMPLE_WINDOW_MS) {
          const fps = (frames * 1000) / elapsed
          start = timestamp
          frames = 0
          reportedSinceWake = true
          report(fps)
          if (stopped) return
        }
      }

      previous = timestamp

      if (isActive()) {
        schedule()
        return
      }

      const graceElapsed =
        !needGraceRefresh &&
        reportedSinceWake &&
        activeUntil !== undefined &&
        timestamp >= activeUntil
      if (graceElapsed) {
        resetWindow()
        return
      }

      schedule()
    } finally {
      sampling = false
    }
  }

  const wake = (): void => {
    if (stopped) return
    needGraceRefresh = true
    reportedSinceWake = false
    if (!armed && !sampling) {
      resetWindow()
      schedule()
    }
  }

  const stop = (): void => {
    if (stopped) return
    stopped = true
    armed = false
    if (id !== undefined) {
      const pending = id
      id = undefined
      cancel(pending)
    }
    resetWindow()
  }

  wake()
  return { wake, stop }
}

/** Samples the owning thread's rAF without driving the renderer's pump. */
export function monitorFrameRate(
  request: (callback: (timestamp: number) => void) => number,
  cancel: (id: number) => void,
  report: (fps: number) => void,
  options?: FrameRateMonitorOptions,
): () => void {
  return createFrameRateMonitor(request, cancel, report, options).stop
}
