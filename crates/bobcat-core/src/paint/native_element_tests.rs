//! A painter over a native element host, attached to a booted view: the
//! attachment turns the document's record on, and pumping the painter hands
//! the host the page's boxes.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use terminus::link::native::{ElementKind, Frame, NativeElementHost, Style};
use terminus::link::{NodeId, Vector2D};

use super::Painter;
use crate::test_support::{TestViewSpec, block_on};
use crate::view::{DrawTarget, EngineEvent, NoWakeup};

#[derive(Default)]
struct Log {
    created: Vec<(NodeId, ElementKind)>,
    roots: Vec<NodeId>,
    children: usize,
    frames: Vec<(NodeId, Frame)>,
    styles: Vec<String>,
    texts: Vec<String>,
    flushes: usize,
    clears: usize,
}

#[derive(Clone, Default)]
struct Recording(Arc<Mutex<Log>>);

impl Recording {
    fn log(&self) -> std::sync::MutexGuard<'_, Log> {
        self.0.lock().expect("the host log is never poisoned")
    }
}

impl NativeElementHost for Recording {
    fn create(&mut self, element: NodeId, kind: ElementKind) {
        self.log().created.push((element, kind));
    }

    fn insert(&mut self, parent: Option<NodeId>, element: NodeId, _after: Option<NodeId>) {
        let mut log = self.log();
        match parent {
            None => log.roots.push(element),
            Some(_) => log.children += 1,
        }
    }

    fn remove(&mut self, _element: NodeId) {}

    fn set_frame(&mut self, element: NodeId, frame: Frame) {
        self.log().frames.push((element, frame));
    }

    fn set_style(&mut self, _element: NodeId, style: Style<'_>) {
        let mut css = String::new();
        style.write_css(&mut css);
        self.log().styles.push(css);
    }

    fn set_text(&mut self, _element: NodeId, text: &str) {
        self.log().texts.push(text.to_owned());
    }

    fn set_image(&mut self, _element: NodeId, _source: Option<&str>) {}

    fn set_scroll_offset(&mut self, _element: NodeId, _offset: Vector2D<f32>) {}

    fn clear(&mut self) {
        self.log().clears += 1;
    }

    fn flush(&mut self) {
        self.log().flushes += 1;
    }
}

#[test]
fn native_element_host_receives_the_booted_page() {
    let host = Recording::default();
    let mut view = TestViewSpec::new(
        r"
            globalThis.renderPage = function () {
              const page = __CreatePage('card', 0);
              const box = __CreateView(0);
              __SetInlineStyles(box, 'width:40px;height:30px;background-color:#ff0000');
              __AppendElement(page, box);
              const text = __CreateText(0);
              __AppendElement(text, __CreateRawText('hello'));
              __AppendElement(page, text);
            };
            ",
    )
    .create_view(Arc::new(NoWakeup));
    let mut painter: Painter = block_on(Painter::new(
        DrawTarget::native_elements(host.clone()),
        393.0,
        727.0,
        1.0,
    ))
    .expect("a native element painter needs no device");
    painter.attach(&view).expect("a fresh view takes a painter");
    assert_eq!(host.log().clears, 1, "attaching clears what the host shows");

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        painter
            .pump()
            .expect("a native element painter does not fail");
        for event in view.pump() {
            match event {
                EngineEvent::StartupFailed(error) => panic!("the view did not boot: {error}"),
                EngineEvent::ScriptRunError(error) => panic!("the entry module failed: {error}"),
                EngineEvent::Panicked(error) => panic!("the engine panicked: {error}"),
                _ => {}
            }
        }
        {
            let log = host.log();
            if log.flushes > 0 && log.texts.iter().any(|text| text == "hello") {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "the host never received the page"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let log = host.log();
    assert!(
        !log.roots.is_empty(),
        "the document element's box is a root"
    );
    let root = log.roots[0];
    assert!(
        log.created
            .iter()
            .any(|&(element, kind)| element == root && kind == ElementKind::Box),
        "the root was created as a box before it was inserted"
    );
    assert!(
        log.children > 0,
        "the page's boxes are inserted under the root"
    );
    assert!(
        log.created
            .iter()
            .any(|&(_, kind)| kind == ElementKind::Text),
        "the raw text is a text element"
    );
    assert!(
        log.frames
            .iter()
            .any(|(_, frame)| frame.rect.size.to_i32() == terminus::link::Size2D::new(40, 30)),
        "the sized view reaches the host with its border box"
    );
    assert!(
        log.styles
            .iter()
            .any(|css| css.contains("background-color")),
        "styles are written as CSS text"
    );
}
