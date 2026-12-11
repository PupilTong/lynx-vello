import assert from 'node:assert/strict'
import test from 'node:test'

import {
  ELEMENT_BOX,
  ELEMENT_INLINE,
  ELEMENT_TEXT,
  NativeElementTree,
  OP_CLEAR,
  OP_CREATE,
  createNativeElementSink,
  pageCss,
  type NativeElementOp,
} from '../js/native-elements.ts'
import type { NativeElementsMessage } from '../js/protocol.d.ts'

class FakeNode {
  parentNode: FakeElement | FakeShadowRoot | null = null

  get previousSibling(): FakeNode | null {
    const siblings = this.parentNode?.children ?? []
    return siblings[siblings.indexOf(this) - 1] ?? null
  }

  get nextSibling(): FakeNode | null {
    const siblings = this.parentNode?.children ?? []
    return siblings[siblings.indexOf(this) + 1] ?? null
  }

  remove(): void {
    const parent = this.parentNode
    if (parent !== null) {
      parent.children.splice(parent.children.indexOf(this), 1)
      this.parentNode = null
    }
  }
}

class FakeText extends FakeNode {
  data: string

  constructor(data: string) {
    super()
    this.data = data
  }
}

class FakeShadowRoot {
  children: FakeNode[] = []

  appendChild(node: FakeNode): FakeNode {
    node.remove()
    node.parentNode = this
    this.children.push(node)
    return node
  }
}

class FakeElement extends FakeNode {
  attributes = new Map<string, string>()
  children: FakeNode[] = []
  insertions = 0
  scrollLeft = 0
  scrollTop = 0
  shadowRoot: FakeShadowRoot | null = null
  style = { cssText: '' }

  ownerDocument: FakeDocument
  tag: string

  constructor(tag: string, ownerDocument: FakeDocument) {
    super()
    this.ownerDocument = ownerDocument
    this.tag = tag
  }

  get firstChild(): FakeNode | null {
    return this.children[0] ?? null
  }

  get textContent(): string {
    return this.children
      .map((child) => (child instanceof FakeText ? child.data : ''))
      .join('')
  }

  set textContent(text: string) {
    for (const child of [...this.children]) {
      child.remove()
    }
    if (text !== '') {
      this.insertBefore(new FakeText(text), null)
    }
  }

  attachShadow(): FakeShadowRoot {
    this.shadowRoot = new FakeShadowRoot()
    return this.shadowRoot
  }

  insertBefore(node: FakeNode, child: FakeNode | null): FakeNode {
    this.insertions += 1
    node.remove()
    resetScroll(node)
    const index = child === null ? this.children.length : this.children.indexOf(child)
    assert.notEqual(index, -1, 'the reference node is a child')
    this.children.splice(index, 0, node)
    node.parentNode = this
    return node
  }

  replaceChildren(): void {
    for (const child of [...this.children]) {
      child.remove()
    }
  }

  setAttribute(name: string, value: string): void {
    this.attributes.set(name, value)
  }
}

/** A browser resets the scroll offsets of a subtree it inserts again. */
function resetScroll(node: FakeNode): void {
  if (node instanceof FakeElement) {
    node.scrollLeft = 0
    node.scrollTop = 0
    for (const child of node.children) {
      resetScroll(child)
    }
  }
}

class FakeDocument {
  createElement(tag: string): FakeElement {
    return new FakeElement(tag, this)
  }

  createTextNode(data: string): FakeText {
    return new FakeText(data)
  }
}

function tree(): { container: FakeElement; host: FakeElement; tree: NativeElementTree } {
  const document = new FakeDocument()
  const host = document.createElement('div')
  const elements = new NativeElementTree(
    host as never,
    320,
    480,
    'https://example.com/page/main.web.bundle',
  )
  const container = host.shadowRoot!.children[0] as FakeElement
  return { container, host, tree: elements }
}

/** Runs `record` against a sink and answers the ops of each message it posted. */
function recorded(record: (sink: ReturnType<typeof createNativeElementSink>) => void): NativeElementOp[][] {
  const messages: NativeElementsMessage[] = []
  const sink = createNativeElementSink((message) => messages.push(message))
  record(sink)
  for (const message of messages) {
    assert.equal(message.type, 'bobcat-native-elements')
  }
  return messages.map((message) => message.ops)
}

test('the sink posts one message per flush, and none for an empty turn', () => {
  const messages = recorded((sink) => {
    sink.create(1, ELEMENT_BOX)
    sink.insert(0, 1, 0)
    sink.setFrame(1, 0, 0, 320, 480, 0, 0)
    sink.flush()
    sink.flush()
    sink.setText(1, 'a')
    sink.setImage(1, undefined)
    sink.flush()
  })
  assert.equal(messages.length, 2)
  assert.deepEqual(messages[0]!.slice(0, 3), [OP_CREATE, 1, ELEMENT_BOX])
  assert.equal(messages[1]!.at(-1), null)
})

test('the sink posts clear at once and drops what waited', () => {
  const messages = recorded((sink) => {
    sink.create(1, ELEMENT_BOX)
    sink.clear()
    sink.flush()
  })
  assert.deepEqual(messages, [[OP_CLEAR]])
})

test('the tree builds boxes, inline boxes and text from one message', () => {
  const { container, tree: elements } = tree()
  assert.equal(container.style.cssText.includes('width:320px;height:480px;'), true)
  const [ops] = recorded((sink) => {
    sink.create(1, ELEMENT_BOX)
    sink.setStyle(1, 'background-color: rgb(255, 0, 0); overflow-x: hidden; overflow-y: scroll;')
    sink.setFrame(1, 0, 0, 320, 480, 0, 0)
    sink.insert(0, 1, 0)
    sink.create(2, ELEMENT_BOX)
    sink.setFrame(2, 15, 25, 100, 50, 5, 5)
    sink.insert(1, 2, 0)
    sink.create(3, ELEMENT_INLINE)
    sink.setStyle(3, 'color: rgb(0, 0, 255);')
    sink.insert(1, 3, 2)
    sink.create(4, ELEMENT_TEXT)
    sink.setText(4, 'hello')
    sink.insert(3, 4, 0)
    sink.setScrollOffset(1, 0, 40)
    sink.flush()
  })
  elements.apply(ops!)

  assert.equal(elements.size, 4)
  const root = container.children[0] as FakeElement
  assert.equal(root.tag, 'div')
  assert.equal(
    root.style.cssText,
    'background-color: rgb(255, 0, 0); overflow-x: hidden; overflow-y: hidden;' +
      'position:absolute;box-sizing:border-box;margin:0;left:0px;top:0px;width:320px;height:480px;',
  )
  assert.equal(root.scrollTop, 40)
  const [box, inline] = root.children as [FakeElement, FakeElement]
  assert.equal(box.tag, 'div')
  assert.equal(box.style.cssText.includes('left:10px;top:20px;width:100px;height:50px;'), true)
  assert.equal(inline.tag, 'span')
  assert.equal(inline.style.cssText, 'color: rgb(0, 0, 255);')
  assert.equal((inline.children[0] as FakeText).data, 'hello')
})

test('an insert at the position an element has moves nothing', () => {
  const { container, tree: elements } = tree()
  const [build] = recorded((sink) => {
    sink.create(1, ELEMENT_BOX)
    sink.insert(0, 1, 0)
    sink.create(2, ELEMENT_BOX)
    sink.insert(1, 2, 0)
    sink.create(3, ELEMENT_BOX)
    sink.insert(1, 3, 2)
    sink.flush()
  })
  elements.apply(build!)
  const root = container.children[0] as FakeElement
  const [two, three] = root.children
  const insertions = root.insertions

  const [same] = recorded((sink) => {
    sink.insert(1, 2, 0)
    sink.insert(1, 3, 2)
    sink.flush()
  })
  elements.apply(same!)
  assert.equal(root.insertions, insertions)

  const [swap] = recorded((sink) => {
    sink.insert(1, 3, 0)
    sink.insert(1, 2, 3)
    sink.flush()
  })
  elements.apply(swap!)
  assert.equal(root.insertions, insertions + 1)
  assert.deepEqual(root.children, [three, two])
})

test('a style and a frame change one without the other', () => {
  const { container, tree: elements } = tree()
  const apply = (record: Parameters<typeof recorded>[0]) => {
    for (const ops of recorded(record)) {
      elements.apply(ops)
    }
  }
  apply((sink) => {
    sink.create(1, ELEMENT_BOX)
    sink.setStyle(1, 'opacity: 0.5;')
    sink.setFrame(1, 0, 0, 10, 10, 0, 0)
    sink.insert(0, 1, 0)
    sink.flush()
  })
  const root = container.children[0] as FakeElement
  apply((sink) => {
    sink.setFrame(1, 5, 5, 10, 10, 0, 0)
    sink.flush()
  })
  assert.equal(root.style.cssText.startsWith('opacity: 0.5;'), true)
  assert.equal(root.style.cssText.includes('left:5px;top:5px;'), true)
  apply((sink) => {
    sink.setStyle(1, 'opacity: 1;')
    sink.flush()
  })
  assert.equal(root.style.cssText.startsWith('opacity: 1;'), true)
  assert.equal(root.style.cssText.includes('left:5px;top:5px;'), true)
})

test('an image is one child resolved against the page, kept under replaced text', () => {
  const { container, tree: elements } = tree()
  const apply = (record: Parameters<typeof recorded>[0]) => {
    for (const ops of recorded(record)) {
      elements.apply(ops)
    }
  }
  apply((sink) => {
    sink.create(1, ELEMENT_BOX)
    sink.setImage(1, 'images/a.png')
    sink.insert(0, 1, 0)
    sink.create(2, ELEMENT_BOX)
    sink.insert(1, 2, 0)
    sink.flush()
  })
  const root = container.children[0] as FakeElement
  const image = root.children[0] as FakeElement
  assert.equal(image.tag, 'img')
  assert.equal(image.attributes.get('src'), 'https://example.com/page/images/a.png')
  assert.equal(root.children.length, 2)

  apply((sink) => {
    sink.setImage(1, 'b.png')
    sink.flush()
  })
  assert.equal(root.children[0], image)
  assert.equal(image.attributes.get('src'), 'https://example.com/page/b.png')

  apply((sink) => {
    sink.remove(2)
    sink.setText(1, 'caption')
    sink.flush()
  })
  assert.equal(root.children[0], image)
  assert.equal((root.children[1] as FakeText).data, 'caption')

  apply((sink) => {
    sink.setImage(1, undefined)
    sink.flush()
  })
  assert.equal(root.children.includes(image), false)
})

test('remove and clear drop elements', () => {
  const { container, tree: elements } = tree()
  const apply = (record: Parameters<typeof recorded>[0]) => {
    for (const ops of recorded(record)) {
      elements.apply(ops)
    }
  }
  apply((sink) => {
    sink.create(1, ELEMENT_BOX)
    sink.insert(0, 1, 0)
    sink.create(2, ELEMENT_TEXT)
    sink.setText(2, 'x')
    sink.insert(1, 2, 0)
    sink.flush()
  })
  const root = container.children[0] as FakeElement
  apply((sink) => {
    sink.remove(2)
    sink.flush()
  })
  assert.equal(root.children.length, 0)
  assert.equal(elements.size, 1)
  apply((sink) => {
    sink.clear()
  })
  assert.equal(container.children.length, 0)
  assert.equal(elements.size, 0)
})

test('only scrolling overflow is rewritten', () => {
  assert.equal(
    pageCss('overflow-x: auto; overflow-y: visible; opacity: 1;'),
    'overflow-x: hidden; overflow-y: visible; opacity: 1;',
  )
})

test('a moved element gets back its own and its descendants\' scroll offsets', () => {
  const { container, tree: elements } = tree()
  const [build] = recorded((sink) => {
    sink.create(1, ELEMENT_BOX)
    sink.insert(0, 1, 0)
    sink.create(2, ELEMENT_BOX)
    sink.insert(1, 2, 0)
    sink.create(3, ELEMENT_BOX)
    sink.insert(2, 3, 0)
    sink.create(4, ELEMENT_BOX)
    sink.insert(1, 4, 2)
    sink.setScrollOffset(2, 5, 10)
    sink.setScrollOffset(3, 0, 30)
    sink.flush()
  })
  elements.apply(build!)
  const root = container.children[0] as FakeElement
  const [two, four] = root.children as [FakeElement, FakeElement]
  const three = two.children[0] as FakeElement

  const [move] = recorded((sink) => {
    sink.insert(4, 2, 0)
    sink.flush()
  })
  elements.apply(move!)
  assert.equal(two.parentNode, four)
  assert.equal(two.scrollLeft, 5)
  assert.equal(two.scrollTop, 10)
  assert.equal(three.scrollTop, 30)
})
