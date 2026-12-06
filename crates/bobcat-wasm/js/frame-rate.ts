const SAMPLE_WINDOW_MS = 500
const HIDDEN_GAP_MS = 2000

export interface FrameRateTracker {
  /** Records one served `vsync` frame at the `nextDisplayFrame()` timestamp. */
  recordFrame(timestamp: number): void
  /**
   * Marks the renderer idle (`!renderer.owesFrame()`), resetting the active
   * measurement window and emitting `0` once on the active-to-idle transition.
   */
  markIdle(): void
  /** Stops reporting permanently. */
  stop(): void
}

/**
 * Computes frame rate directly from served `nextDisplayFrame()` timestamps over
 * 500 ms windows, resetting on idle or hidden-tab gaps and emitting `0` once
 * when transitioning to idle.
 */
export function createFrameRateTracker(
  report: (fps: number) => void,
): FrameRateTracker {
  let start: number | undefined
  let previous: number | undefined
  let frames = 0
  let active = false
  let stopped = false

  const resetWindow = (): void => {
    start = undefined
    previous = undefined
    frames = 0
  }

  return {
    recordFrame(timestamp: number): void {
      if (stopped) return
      active = true
      // A hidden tab can suspend rAF while owesFrame() stays true; start fresh.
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
      if (stopped || !active) return
      active = false
      resetWindow()
      report(0)
    },
    stop(): void {
      if (stopped) return
      stopped = true
      active = false
      resetWindow()
    },
  }
}
