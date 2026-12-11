// The browser host of the `native-element-render` cargo feature: the engine
// keeps style, layout, hit testing, gestures and scrolling, and the page
// shows one HTML element per rendered box instead of a canvas.
//
// This file is the one owner of the `bobcat-native-elements` message. Its two
// halves run in different programs:
//
// - `createNativeElementSink`, on the Render Worker: the object
//   `BobcatRenderer.create` is handed. The engine's `BrowserElements`
//   (`src/native_elements.rs`) calls one method per host operation with
//   primitive arguments; the sink appends each to one flat array and posts
//   that array as one message at `flush`, so one painter turn is one message.
// - `NativeElementTree`, on the page's main thread: the facade hands it each
//   message and it applies the operations to real elements inside a shadow
//   root of the host element.
//
// An element is named by its `NodeId` bits, a JavaScript number: the id has
// at most 53 bits, so the number is exact. `0` names no element (no parent,
// no previous sibling); a `NodeId` is never 0.
//
// The engine moves elements and scrolls; the page's elements only show what
// the engine decided. A box is a `<div>` positioned absolutely in its parent's
// padding box at the border-box rectangle the engine laid out, an inline box
// a `<span>`, a text box a Text node. The engine's CSS text carries no layout
// property, so the browser lays out only the text inside a box the engine
// sized, and its line breaks can differ from the engine's. A computed
// `overflow` of `scroll` or `auto` is shown as `hidden`, and the engine's
// scroll offset is written to `scrollLeft`/`scrollTop`: the page never
// scrolls an element itself.
//
// Both programs compile this file, one with the DOM library and one with the
// WebWorker library, so the tree names the DOM through the structural
// interfaces below instead of the library's types. A real `HTMLElement` and
// `Document` satisfy them, and the tests hand it a small fake.

import type { NativeElementsMessage } from './protocol.d.ts'

/** `ElementKind` as the engine passes it. */
export const ELEMENT_BOX = 0
export const ELEMENT_INLINE = 1
export const ELEMENT_TEXT = 2

/** The first entry of each operation in a message's flat array. */
export const OP_CREATE = 0
export const OP_INSERT = 1
export const OP_REMOVE = 2
export const OP_FRAME = 3
export const OP_STYLE = 4
export const OP_TEXT = 5
export const OP_IMAGE = 6
export const OP_SCROLL = 7
export const OP_CLEAR = 8

/** One operation entry: an opcode, an id, a number, a string, or no image. */
export type NativeElementOp = NativeElementsMessage['ops'][number]

/**
 * The host operations, as `BrowserElements` calls them: one method per
 * `NativeElementHost` method, primitive arguments only.
 */
export interface NativeElementSink {
  create(element: number, kind: number): void
  insert(parent: number, element: number, after: number): void
  remove(element: number): void
  setFrame(
    element: number,
    x: number,
    y: number,
    width: number,
    height: number,
    parentBorderLeft: number,
    parentBorderTop: number,
  ): void
  setStyle(element: number, css: string): void
  setText(element: number, text: string): void
  setImage(element: number, source: string | null | undefined): void
  setScrollOffset(element: number, x: number, y: number): void
  clear(): void
  flush(): void
}

/**
 * The Render Worker's sink. Operations wait in one array until `flush`
 * posts them. `clear` posts at once, dropping what waits: every element the
 * waiting operations name is about to be dropped, and the painter that left
 * its view may not flush again.
 */
export function createNativeElementSink(
  post: (message: NativeElementsMessage) => void,
): NativeElementSink {
  let ops: NativeElementOp[] = []
  const send = (): void => {
    if (ops.length === 0) {
      return
    }
    const message: NativeElementsMessage = { type: 'bobcat-native-elements', ops }
    ops = []
    post(message)
  }
  return {
    create(element, kind) {
      ops.push(OP_CREATE, element, kind)
    },
    insert(parent, element, after) {
      ops.push(OP_INSERT, parent, element, after)
    },
    remove(element) {
      ops.push(OP_REMOVE, element)
    },
    setFrame(element, x, y, width, height, parentBorderLeft, parentBorderTop) {
      ops.push(OP_FRAME, element, x, y, width, height, parentBorderLeft, parentBorderTop)
    },
    setStyle(element, css) {
      ops.push(OP_STYLE, element, css)
    },
    setText(element, text) {
      ops.push(OP_TEXT, element, text)
    },
    setImage(element, source) {
      ops.push(OP_IMAGE, element, source ?? null)
    },
    setScrollOffset(element, x, y) {
      ops.push(OP_SCROLL, element, x, y)
    },
    clear() {
      ops = [OP_CLEAR]
      send()
    },
    flush() {
      send()
    },
  }
}

// Each member's type is the widest the tree's own use allows, so that the
// library's `Node`, `Element`, `Text` and `ShadowRoot` satisfy these.

/** What the tree compares of a DOM node. */
export interface TreeNode {
  readonly parentNode: unknown
  readonly previousSibling: unknown
  readonly nextSibling: unknown
}

/** What the tree reads and writes of an element. */
export interface TreeElement extends TreeNode {
  readonly firstChild: unknown
  readonly style: { cssText: string }
  textContent: string | null
  scrollLeft: number
  scrollTop: number
  insertBefore(node: TreeNode, child: unknown): unknown
  remove(): void
  replaceChildren(): void
  setAttribute(name: string, value: string): void
}

/** What the tree reads and writes of a Text node. */
export interface TreeText extends TreeNode {
  data: string
  remove(): void
}

/** What the tree creates nodes with. */
export interface TreeDocument {
  createElement(name: 'div' | 'span' | 'img'): TreeElement
  createTextNode(data: string): TreeText
}

/** What the tree reads of the host element. */
export interface TreeHost {
  readonly ownerDocument: TreeDocument
  readonly shadowRoot: TreeShadowRoot | null
  attachShadow(init: { mode: 'open' }): TreeShadowRoot
}

/** What the tree reads of the host's shadow root. */
export interface TreeShadowRoot {
  appendChild(node: TreeNode): unknown
}

interface ShownElement {
  kind: number
  node: TreeElement | TreeText
  /** The position declarations of the frame the engine sent. */
  frameCss: string
  /** The engine's CSS text, with `overflow` rewritten. */
  engineCss: string
  /** The one `<img>` child of a replaced image element. */
  image: TreeElement | undefined
  /** The last non-zero scroll offset the engine sent. */
  scroll: [number, number] | undefined
}

const CONTAINER_CSS =
  'position:relative;overflow:hidden;contain:strict;user-select:none;-webkit-user-select:none;pointer-events:none;'
const IMAGE_CSS =
  'position:absolute;left:0;top:0;width:100%;height:100%;margin:0;border:0;padding:0;object-fit:inherit;object-position:inherit;'
const SCROLLING_OVERFLOW = /(overflow-[xy])\s*:\s*(?:scroll|auto)\s*;/g

/** The engine's CSS text as the page shows it: the engine scrolls. */
export function pageCss(engineCss: string): string {
  return engineCss.replace(SCROLLING_OVERFLOW, '$1: hidden;')
}

/**
 * The elements one view shows, inside a container in the host element's
 * shadow root. The container has the viewport's size and takes no pointer
 * events, so every event targets the host element, where the facade's input
 * listeners are.
 */
export class NativeElementTree {
  #container: TreeElement
  #document: TreeDocument
  #elements = new Map<number, ShownElement>()
  /** The elements whose last scroll offset is not zero. */
  #scrolled = new Set<ShownElement>()
  #height: number
  #width: number
  /** What an image source resolves against: the page's URL. */
  baseUrl: string

  constructor(host: TreeHost, width: number, height: number, baseUrl: string) {
    this.#document = host.ownerDocument
    this.#width = width
    this.#height = height
    this.baseUrl = baseUrl
    this.#container = this.#document.createElement('div')
    this.#containerStyle()
    const root = host.shadowRoot ?? host.attachShadow({ mode: 'open' })
    root.appendChild(this.#container)
  }

  get size(): number {
    return this.#elements.size
  }

  resize(width: number, height: number): void {
    this.#width = width
    this.#height = height
    this.#containerStyle()
  }

  /** Applies one `bobcat-native-elements` message's operations in order. */
  apply(ops: readonly NativeElementOp[]): void {
    let at = 0
    const number = (): number => ops[at++] as number
    const text = (): string => ops[at++] as string
    while (at < ops.length) {
      const op = number()
      switch (op) {
        case OP_CREATE: {
          const element = number()
          this.#create(element, number())
          break
        }
        case OP_INSERT: {
          const parent = number()
          const element = number()
          this.#insert(parent, element, number())
          break
        }
        case OP_REMOVE:
          this.#remove(number())
          break
        case OP_FRAME: {
          const element = number()
          const x = number()
          const y = number()
          const width = number()
          const height = number()
          const borderLeft = number()
          const borderTop = number()
          this.#frame(element, x - borderLeft, y - borderTop, width, height)
          break
        }
        case OP_STYLE: {
          const element = number()
          this.#style(element, text())
          break
        }
        case OP_TEXT: {
          const element = number()
          this.#text(element, text())
          break
        }
        case OP_IMAGE: {
          const element = number()
          this.#image(element, ops[at++] as string | null)
          break
        }
        case OP_SCROLL: {
          const element = number()
          const x = number()
          this.#scroll(element, x, number())
          break
        }
        case OP_CLEAR:
          this.clear()
          break
        default:
          throw new Error(`Unknown native element operation ${String(op)}`)
      }
    }
  }

  /** Drops every element the view showed. */
  clear(): void {
    this.#container.replaceChildren()
    this.#elements.clear()
    this.#scrolled.clear()
  }

  /** Drops every element and the container itself. */
  dispose(): void {
    this.clear()
    this.#container.remove()
  }

  #containerStyle(): void {
    this.#container.style.cssText = `${CONTAINER_CSS}width:${String(this.#width)}px;height:${String(this.#height)}px;`
  }

  #create(element: number, kind: number): void {
    this.#remove(element)
    let node: TreeElement | TreeText
    if (kind === ELEMENT_TEXT) {
      node = this.#document.createTextNode('')
    } else {
      node = this.#document.createElement(kind === ELEMENT_INLINE ? 'span' : 'div')
    }
    this.#elements.set(element, {
      engineCss: '',
      frameCss: '',
      image: undefined,
      kind,
      node,
      scroll: undefined,
    })
  }

  #insert(parent: number, element: number, after: number): void {
    const shown = this.#elements.get(element)
    if (shown === undefined) {
      return
    }
    let parentNode: TreeElement
    let first: unknown
    if (parent === 0) {
      parentNode = this.#container
      first = null
    } else {
      const parentShown = this.#elements.get(parent)
      if (parentShown === undefined || parentShown.kind === ELEMENT_TEXT) {
        return
      }
      parentNode = parentShown.node as TreeElement
      first = parentShown.image ?? null
    }
    let previous: unknown = first
    if (after !== 0) {
      const afterShown = this.#elements.get(after)
      if (afterShown === undefined || afterShown.node.parentNode !== parentNode) {
        return
      }
      previous = afterShown.node
    }
    const node = shown.node
    if (node.parentNode === parentNode && node.previousSibling === previous) {
      return
    }
    const reference =
      previous === null ? parentNode.firstChild : (previous as TreeNode).nextSibling
    if (reference === node) {
      return
    }
    const moved = node.parentNode !== null
    parentNode.insertBefore(node, reference)
    if (moved) {
      this.#restoreScroll(node)
    }
  }

  /**
   * A browser resets the scroll offsets of an element and of the elements
   * inside it when it is removed and inserted again, and the engine sends an
   * offset only when it changes, so the stored offsets are written again.
   */
  #restoreScroll(moved: TreeNode): void {
    for (const shown of this.#scrolled) {
      let node: unknown = shown.node
      while (node !== null && node !== undefined && node !== moved) {
        node = (node as TreeNode).parentNode
      }
      if (node === moved && shown.scroll !== undefined) {
        const element = shown.node as TreeElement
        element.scrollLeft = shown.scroll[0]
        element.scrollTop = shown.scroll[1]
      }
    }
  }

  #remove(element: number): void {
    const shown = this.#elements.get(element)
    if (shown === undefined) {
      return
    }
    this.#elements.delete(element)
    this.#scrolled.delete(shown)
    shown.node.remove()
  }

  #frame(element: number, left: number, top: number, width: number, height: number): void {
    const shown = this.#elements.get(element)
    if (shown === undefined || shown.kind !== ELEMENT_BOX) {
      return
    }
    shown.frameCss = `position:absolute;box-sizing:border-box;margin:0;left:${String(left)}px;top:${String(top)}px;width:${String(width)}px;height:${String(height)}px;`
    this.#applyStyle(shown)
  }

  #style(element: number, css: string): void {
    const shown = this.#elements.get(element)
    if (shown === undefined || shown.kind === ELEMENT_TEXT) {
      return
    }
    shown.engineCss = pageCss(css)
    this.#applyStyle(shown)
  }

  #applyStyle(shown: ShownElement): void {
    const node = shown.node as TreeElement
    node.style.cssText = shown.engineCss + shown.frameCss
  }

  #text(element: number, text: string): void {
    const shown = this.#elements.get(element)
    if (shown === undefined) {
      return
    }
    if (shown.kind === ELEMENT_TEXT) {
      const node = shown.node as TreeText
      node.data = text
      return
    }
    const node = shown.node as TreeElement
    node.textContent = text
    if (shown.image !== undefined) {
      node.insertBefore(shown.image, node.firstChild)
    }
  }

  #image(element: number, source: string | null): void {
    const shown = this.#elements.get(element)
    if (shown === undefined || shown.kind === ELEMENT_TEXT) {
      return
    }
    const url = source === null ? undefined : this.#resolve(source)
    if (url === undefined) {
      shown.image?.remove()
      shown.image = undefined
      return
    }
    let image = shown.image
    if (image === undefined) {
      image = this.#document.createElement('img')
      image.style.cssText = IMAGE_CSS
      image.setAttribute('draggable', 'false')
      image.setAttribute('alt', '')
      const node = shown.node as TreeElement
      node.insertBefore(image, node.firstChild)
      shown.image = image
    }
    image.setAttribute('src', url)
  }

  #resolve(source: string): string | undefined {
    try {
      return new URL(source, this.baseUrl).href
    } catch {
      return undefined
    }
  }

  #scroll(element: number, x: number, y: number): void {
    const shown = this.#elements.get(element)
    if (shown === undefined || shown.kind !== ELEMENT_BOX) {
      return
    }
    const node = shown.node as TreeElement
    node.scrollLeft = x
    node.scrollTop = y
    if (x === 0 && y === 0) {
      shown.scroll = undefined
      this.#scrolled.delete(shown)
    } else {
      shown.scroll = [x, y]
      this.#scrolled.add(shown)
    }
  }
}
