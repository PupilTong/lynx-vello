//! [`BrowserSockets`]: the WebSocket client of the Render Worker, the
//! browser's own `WebSocket`.
//!
//! [`Sockets::open`] constructs `new WebSocket(url, protocols)` with
//! `binaryType = "arraybuffer"` and handlers for `open`, `message` and
//! `close`; `error` needs none, since a `close` event always follows it. The
//! handlers hold the sink, and the answered [`BrowserSocket`] holds the
//! handlers. `opened` reports the socket's `protocol` and `extensions`, each
//! message its text or its `ArrayBuffer`'s bytes, and `closed` the
//! `CloseEvent`'s `code`, `reason` and `wasClean`; the `close` handler
//! detaches every handler and releases them once it has returned. A
//! constructor that throws reports an abnormal close at once. The request's
//! `user_agent()` and `timeout()` are ignored: the browser sets its own.
//!
//! `sent(len)` is an approximation: the browser does not say when bytes of a
//! message reached the network, so it is reported right after `send` accepted
//! the message, and a card's `bufferedAmount` drops then. `close(code,
//! reason)` is the browser's `close`, `close()` with neither when no code
//! was given, as the native client sends an empty Close frame. Dropping the [`BrowserSocket`]
//! detaches the handlers and calls `close()`.

use std::cell::RefCell;
use std::rc::Rc;

use bytes::Bytes;
use js_sys::{Array, ArrayBuffer, Uint8Array};
use vant::socket::{Socket, SocketClose, SocketMessage, SocketRequest, SocketSink, Sockets};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{BinaryType, CloseEvent, MessageEvent, WebSocket};

#[derive(Clone, Copy, Debug, Default)]
pub struct BrowserSockets;

trait Sink {
    fn opened(&self, protocol: &str, extensions: &str);
    fn message(&self, message: SocketMessage);
    fn sent(&self, bytes: usize);
    fn closed(self: Box<Self>, close: SocketClose);
}

impl<S: SocketSink> Sink for S {
    fn opened(&self, protocol: &str, extensions: &str) {
        SocketSink::opened(self, protocol, extensions);
    }

    fn message(&self, message: SocketMessage) {
        SocketSink::message(self, message);
    }

    fn sent(&self, bytes: usize) {
        SocketSink::sent(self, bytes);
    }

    fn closed(self: Box<Self>, close: SocketClose) {
        SocketSink::closed(*self, close);
    }
}

struct Handlers {
    _open: Closure<dyn FnMut()>,
    _message: Closure<dyn FnMut(MessageEvent)>,
    _close: Closure<dyn FnMut(CloseEvent)>,
}

#[derive(Default)]
struct Shared {
    sink: RefCell<Option<Box<dyn Sink>>>,
    handlers: RefCell<Option<Handlers>>,
}

impl Shared {
    fn detach(&self, socket: &WebSocket) -> Option<Handlers> {
        socket.set_onopen(None);
        socket.set_onmessage(None);
        socket.set_onclose(None);
        self.handlers.borrow_mut().take()
    }
}

pub struct BrowserSocket {
    socket: Option<WebSocket>,
    shared: Rc<Shared>,
}

impl std::fmt::Debug for BrowserSocket {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BrowserSocket")
            .field("open", &self.socket.is_some())
            .finish_non_exhaustive()
    }
}

impl Socket for BrowserSocket {
    fn send(&self, message: SocketMessage) {
        let Some(socket) = &self.socket else {
            return;
        };
        let length = message.len();
        let sent = match &message {
            SocketMessage::Text(text) => socket.send_with_str(text),
            SocketMessage::Binary(bytes) => socket.send_with_u8_array(bytes),
        };
        if sent.is_ok()
            && let Some(sink) = self.shared.sink.borrow().as_ref()
        {
            sink.sent(length);
        }
    }

    fn close(&self, code: Option<u16>, reason: &str) {
        let Some(socket) = &self.socket else {
            return;
        };
        let _ = match code {
            Some(code) => socket.close_with_code_and_reason(code, reason),
            None => socket.close(),
        };
    }
}

impl Drop for BrowserSocket {
    fn drop(&mut self) {
        if let Some(socket) = self.socket.take() {
            drop(self.shared.detach(&socket));
            let _ = socket.close();
        }
        self.shared.sink.borrow_mut().take();
    }
}

impl Sockets for BrowserSockets {
    type Socket = BrowserSocket;

    fn open<S: SocketSink>(&self, request: SocketRequest, sink: S) -> BrowserSocket {
        let shared = Rc::new(Shared::default());
        let protocols: Array = request
            .protocols()
            .iter()
            .map(|protocol| JsValue::from_str(protocol))
            .collect();
        let Ok(socket) = WebSocket::new_with_str_sequence(request.url().as_str(), &protocols)
        else {
            sink.closed(SocketClose::abnormal());
            return BrowserSocket {
                socket: None,
                shared,
            };
        };
        socket.set_binary_type(BinaryType::Arraybuffer);
        *shared.sink.borrow_mut() = Some(Box::new(sink));
        let open = Closure::<dyn FnMut()>::new({
            let shared = Rc::clone(&shared);
            let socket = socket.clone();
            move || {
                if let Some(sink) = shared.sink.borrow().as_ref() {
                    sink.opened(&socket.protocol(), &socket.extensions());
                }
            }
        });
        let message = Closure::<dyn FnMut(MessageEvent)>::new({
            let shared = Rc::clone(&shared);
            move |event: MessageEvent| {
                let data = event.data();
                let message = if let Some(text) = data.as_string() {
                    SocketMessage::Text(text)
                } else if let Ok(buffer) = data.dyn_into::<ArrayBuffer>() {
                    SocketMessage::Binary(Bytes::from(Uint8Array::new(&buffer).to_vec()))
                } else {
                    return;
                };
                if let Some(sink) = shared.sink.borrow().as_ref() {
                    sink.message(message);
                }
            }
        });
        let close = Closure::<dyn FnMut(CloseEvent)>::new({
            let shared = Rc::clone(&shared);
            let socket = socket.clone();
            move |event: CloseEvent| {
                let handlers = shared.detach(&socket);
                let sink = shared.sink.borrow_mut().take();
                if let Some(sink) = sink {
                    sink.closed(SocketClose {
                        code: event.code(),
                        reason: event.reason(),
                        was_clean: event.was_clean(),
                    });
                }
                wasm_bindgen_futures::spawn_local(async move { drop(handlers) });
            }
        });
        socket.set_onopen(Some(open.as_ref().unchecked_ref()));
        socket.set_onmessage(Some(message.as_ref().unchecked_ref()));
        socket.set_onclose(Some(close.as_ref().unchecked_ref()));
        *shared.handlers.borrow_mut() = Some(Handlers {
            _open: open,
            _message: message,
            _close: close,
        });
        BrowserSocket {
            socket: Some(socket),
            shared,
        }
    }
}
