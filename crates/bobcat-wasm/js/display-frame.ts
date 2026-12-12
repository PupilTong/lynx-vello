// The Render Worker's wait for the display's next frame or for the engine,
// and which document visibility the painter has not been given. A browser
// gives the Workers of a hidden document no animation frames, so the
// document's visibility is recorded here as its message arrives, not through
// the request queue: a load in that queue waits for the previous page's boot,
// and a boot waiting for a frame that never comes would keep every load
// behind it waiting until the page is shown. While the document is hidden
// the loop waits for the engine alone.
//
// The page loops give the painter its occlusion from this record before each
// pump, so a visibility change reaches the painter at the loop's next turn,
// whatever the request queue holds. Hiding the document ends a wait for a
// frame; a wait for the engine needs no end, because the turn that follows it
// gives the hidden state before it pumps. Showing the document ends a wait
// for the engine begun while it was hidden, since that wait could otherwise
// last until the engine next has something to say. Each such wait has its
// own entry, removed as the wait ends, by its event or by the showing, so a
// document that stays hidden holds nothing for a wait that has ended. A state
// the painter already has is not given again, so a turn that changes nothing
// makes no renderer call for it. This module imports nothing of the Wasm
// glue, so Node runs its tests.

/** What the Render Worker's global scope offers for a display frame. */
export interface DisplayFrameScope {
  requestAnimationFrame?: (callback: (timestamp: number) => void) => number
  cancelAnimationFrame?: (handle: number) => void
}

export interface DisplayFrames {
  /**
   * Records whether the canvas's document is hidden. Hiding it ends the
   * pending wait for a frame without one; showing it ends every wait for the
   * engine begun while it was hidden.
   */
  setHidden(hidden: boolean): void
  /**
   * The hidden state the painter has not been given, recorded as given, for
   * the caller to pass to `BobcatRenderer.setOccluded`; `undefined` when the
   * painter has the current state. The first call gives the current state.
   */
  takeOcclusion(): boolean | undefined
  /**
   * Whether the loop waits for a display frame rather than for the engine:
   * only while the document is shown and `owesFrame` answers true.
   */
  waitsForFrame(owesFrame: () => boolean): boolean
  /**
   * The loop's wait for the engine: `event`, ended early by `setHidden`
   * showing a document that was hidden when the wait began.
   */
  waitForEngine(event: Promise<void>): Promise<void>
  /**
   * Resolves at the next display frame with its timestamp, or with
   * `undefined` once `release` ends the wait first.
   */
  next(): Promise<number | undefined>
  /**
   * Ends the pending wait without a frame. A browser gives the Workers of a
   * hidden document no animation frames, so a wait the document was hidden
   * during would otherwise last until it is shown again.
   */
  release(): void
}

/**
 * The Render Worker's wait for the display's next frame:
 * `requestAnimationFrame` where the scope has one, a timer of `intervalMs`
 * where it does not. One wait is pending at a time.
 */
export function createDisplayFrames(
  scope: DisplayFrameScope,
  intervalMs: number,
): DisplayFrames {
  let end: (() => void) | undefined
  let hidden = false
  let occluded: boolean | undefined
  const hiddenWaits = new Set<() => void>()

  function release(): void {
    const pending = end
    end = undefined
    pending?.()
  }

  return {
    setHidden(value: boolean): void {
      hidden = value
      if (value) {
        release()
        return
      }
      const waits = [...hiddenWaits]
      hiddenWaits.clear()
      for (const wake of waits) {
        wake()
      }
    },
    takeOcclusion(): boolean | undefined {
      if (occluded === hidden) {
        return undefined
      }
      occluded = hidden
      return hidden
    },
    waitsForFrame(owesFrame: () => boolean): boolean {
      return !hidden && owesFrame()
    },
    waitForEngine(event: Promise<void>): Promise<void> {
      if (!hidden) {
        return event
      }
      return new Promise<void>((resolve, reject) => {
        const wake = () => {
          hiddenWaits.delete(wake)
          resolve()
        }
        hiddenWaits.add(wake)
        event.then(wake, (error: unknown) => {
          hiddenWaits.delete(wake)
          reject(error)
        })
      })
    },
    next(): Promise<number | undefined> {
      return new Promise((resolve) => {
        if (typeof scope.requestAnimationFrame === 'function') {
          const handle = scope.requestAnimationFrame((timestamp) => {
            end = undefined
            resolve(timestamp)
          })
          end = () => {
            scope.cancelAnimationFrame?.(handle)
            resolve(undefined)
          }
        } else {
          const timer = setTimeout(() => {
            end = undefined
            resolve(performance.now())
          }, intervalMs)
          end = () => {
            clearTimeout(timer)
            resolve(undefined)
          }
        }
      })
    },
    release,
  }
}
