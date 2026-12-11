//! The browser's `NativeElementHost`: the Render Worker side of a view shown
//! as HTML elements (cargo feature `native-element-render`).
//!
//! Each host call becomes one call of the JavaScript sink `BobcatRenderer`
//! was created with (`js/native-elements.ts`), with primitive arguments only:
//! JavaScript builds the message and the elements, Rust builds no object.
//! An element is its `NodeId`'s bits as an `f64`; the bits have at most 53
//! significant bits, so the number is exact, and `0`, which no `NodeId` is,
//! stands for no parent or no previous sibling. A style is the CSS text
//! `Style::write_css` writes, into one `String` the host keeps and reuses.

use bobcat_core::native::{ElementKind, Frame, NativeElementHost, NodeId, Style, Vector2D};
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[derive(Debug, Clone)]
    pub(crate) type NativeElementSink;

    #[wasm_bindgen(method, structural)]
    fn create(this: &NativeElementSink, element: f64, kind: u8);
    #[wasm_bindgen(method, structural)]
    fn insert(this: &NativeElementSink, parent: f64, element: f64, after: f64);
    #[wasm_bindgen(method, structural)]
    fn remove(this: &NativeElementSink, element: f64);
    #[wasm_bindgen(method, structural, js_name = setFrame)]
    fn set_frame(
        this: &NativeElementSink,
        element: f64,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        parent_border_left: f32,
        parent_border_top: f32,
    );
    #[wasm_bindgen(method, structural, js_name = setStyle)]
    fn set_style(this: &NativeElementSink, element: f64, css: &str);
    #[wasm_bindgen(method, structural, js_name = setText)]
    fn set_text(this: &NativeElementSink, element: f64, text: &str);
    #[wasm_bindgen(method, structural, js_name = setImage)]
    fn set_image(this: &NativeElementSink, element: f64, source: Option<&str>);
    #[wasm_bindgen(method, structural, js_name = setScrollOffset)]
    fn set_scroll_offset(this: &NativeElementSink, element: f64, x: f32, y: f32);
    #[wasm_bindgen(method, structural)]
    fn clear(this: &NativeElementSink);
    #[wasm_bindgen(method, structural)]
    fn flush(this: &NativeElementSink);
}

const KIND_BOX: u8 = 0;
const KIND_INLINE: u8 = 1;
const KIND_TEXT: u8 = 2;

pub(crate) struct BrowserElements {
    sink: NativeElementSink,
    css: String,
}

impl BrowserElements {
    pub(crate) const fn new(sink: NativeElementSink) -> Self {
        Self {
            sink,
            css: String::new(),
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "a NodeId has at most 53 significant bits, which an f64 holds exactly"
)]
const fn id(element: NodeId) -> f64 {
    element.to_bits() as f64
}

fn optional_id(element: Option<NodeId>) -> f64 {
    element.map_or(0.0, id)
}

impl NativeElementHost for BrowserElements {
    fn create(&mut self, element: NodeId, kind: ElementKind) {
        let kind = match kind {
            ElementKind::Box => KIND_BOX,
            ElementKind::Inline => KIND_INLINE,
            ElementKind::Text => KIND_TEXT,
        };
        self.sink.create(id(element), kind);
    }

    fn insert(&mut self, parent: Option<NodeId>, element: NodeId, after: Option<NodeId>) {
        self.sink
            .insert(optional_id(parent), id(element), optional_id(after));
    }

    fn remove(&mut self, element: NodeId) {
        self.sink.remove(id(element));
    }

    fn set_frame(&mut self, element: NodeId, frame: Frame) {
        self.sink.set_frame(
            id(element),
            frame.rect.origin.x,
            frame.rect.origin.y,
            frame.rect.size.width,
            frame.rect.size.height,
            frame.parent_border.x,
            frame.parent_border.y,
        );
    }

    fn set_style(&mut self, element: NodeId, style: Style<'_>) {
        self.css.clear();
        style.write_css(&mut self.css);
        self.sink.set_style(id(element), &self.css);
    }

    fn set_text(&mut self, element: NodeId, text: &str) {
        self.sink.set_text(id(element), text);
    }

    fn set_image(&mut self, element: NodeId, source: Option<&str>) {
        self.sink.set_image(id(element), source);
    }

    fn set_scroll_offset(&mut self, element: NodeId, offset: Vector2D<f32>) {
        self.sink.set_scroll_offset(id(element), offset.x, offset.y);
    }

    fn clear(&mut self) {
        self.sink.clear();
    }

    fn flush(&mut self) {
        self.sink.flush();
    }
}
