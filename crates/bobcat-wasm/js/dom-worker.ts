// The script every engine thread's Worker runs. Core writes the stack a
// thread asks for into this script's URL fragment (`#stack-size=<bytes>`);
// a thread that asks for none gets wasm-bindgen's default of 2 MiB. Both the
// stack and the thread's TLS block are allocated from the shared heap, so a
// thread whose work returned frees them before its Worker closes: a Worker
// that only closes leaves them allocated for the life of the instance.
import { initSync, wasm_thread_entry_point } from '../pkg/bobcat_wasm.js'

declare const self: DedicatedWorkerGlobalScope

// wasm-bindgen takes a stack size in whole Wasm pages.
const WASM_PAGE_BYTES = 64 * 1024
const requested = /^#stack-size=(\d+)$/.exec(self.location.hash)
const threadStackSize =
  requested === null
    ? undefined
    : Math.ceil(Number(requested[1]) / WASM_PAGE_BYTES) * WASM_PAGE_BYTES

self.addEventListener(
  'message',
  (event) => {
    const [module, memory, work] = event.data as [WebAssembly.Module, WebAssembly.Memory, number]
    try {
      const wasm = initSync(
        threadStackSize === undefined
          ? { module, memory }
          : { module, memory, thread_stack_size: threadStackSize },
      )
      wasm_thread_entry_point(work)
      wasm.__wbindgen_thread_destroy()
      self.close()
    } catch (error) {
      console.error(error)
      throw error
    }
  },
  { once: true },
)
