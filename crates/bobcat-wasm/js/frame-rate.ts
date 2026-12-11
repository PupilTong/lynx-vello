const SAMPLE_WINDOW_MS = 500
const HIDDEN_GAP_MS = 2000
const IDLE_REPORT_DELAY_MS = 600

export interface FrameRateTracker {
  /** Records one served `vsync` frame at the `displayFrames.next()` timestamp. */
  recordFrame(timestamp: number): void
  /**
   * Marks the renderer idle (`!renderer.owesFrame()`), arming a single 600 ms
   * timer that resets the window and emits `0` once if no frames render before
   * it fires.
   */
  markIdle(): void
  /** Stops reporting permanently and clears any pending idle timer. */
  stop(): void
}

/**
 * Computes frame rate directly from served `displayFrames.next()` timestamps over
 * 500 ms windows, preserving the active window across short idle gaps for
 * sparse updates and emitting `0` once after 600 ms with no rendered frames.
 */
export function createFrameRateTracker(
  report: (fps: number) => void,
): FrameRateTracker {
  let start: number | undefined
  let previous: number | undefined
  let frames = 0
  let active = false
  let stopped = false
  let idleTimer: ReturnType<typeof setTimeout> | undefined

  const clearIdleTimer = (): void => {
    if (idleTimer !== undefined) {
      clearTimeout(idleTimer)
      idleTimer = undefined
    }
  }

  const resetWindow = (): void => {
    start = undefined
    previous = undefined
    frames = 0
  }

  return {
    recordFrame(timestamp: number): void {
      if (stopped) return
      clearIdleTimer()
      active = true
      // rAF can stop while owesFrame() is true (a tab hidden before its
      // visibility reaches the Worker); start fresh.
      if (
        start === undefined ||
        (previous !== undefined && timestamp - previous > HIDDEN_GAP_MS)
      ) {
        start = timestamp
        frames = 0
        previous = timestamp
        return
      }
      previous = timestamp
      frames += 1
      const elapsed = timestamp - start
      if (elapsed >= SAMPLE_WINDOW_MS) {
        const fps = (frames * 1000) / elapsed
        start = timestamp
        frames = 0
        report(fps)
      }
    },
    markIdle(): void {
      if (stopped || !active || idleTimer !== undefined) return
      idleTimer = setTimeout(() => {
        idleTimer = undefined
        if (stopped || !active) return
        active = false
        resetWindow()
        report(0)
      }, IDLE_REPORT_DELAY_MS)
    },
    stop(): void {
      if (stopped) return
      stopped = true
      clearIdleTimer()
      active = false
      resetWindow()
    },
  }
}
