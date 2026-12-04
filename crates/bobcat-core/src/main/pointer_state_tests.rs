//! `:active`, `:hover` and the pointer boundary events end to end through a
//! real view: the painter's router decides each change from routed input, the
//! main thread applies it to the document and dispatches its events, and a
//! probe reads the computed style or the listeners' log on the view's thread.
//!
//! Every page here is a `page` holding `a` (node 3, 200 by 100 at the origin)
//! with `inner` (node 4, 100 by 50 at `a`'s origin) inside it, and `b` (node 5,
//! 200 by 100 at 120 down).

use std::time::{Duration, Instant};

use terminus::link::Point2D;
use terminus::link::input::{InputEvent, PointerKind, PointerPhase};

use crate::test_support::{TestEngine, TestViewSpec};

const A: u64 = 3;
const INNER: u64 = 4;

fn node_id(bits: u64) -> terminus::link::NodeId {
    terminus::link::NodeId::from_bits(bits).expect("a well-formed packed handle")
}

fn page(names: &[&str]) -> String {
    let names = names
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        r"
        globalThis.renderPage = function () {{
          const page = __CreatePage('card', 0);
          const a = __CreateView(0);
          const inner = __CreateView(0);
          const b = __CreateView(0);
          __AppendElement(page, a);
          __AppendElement(a, inner);
          __AppendElement(page, b);
          globalThis.held = [page, a, inner, b];
          globalThis.entries = [];
          __SetClasses(a, 'a');
          __SetInlineStyles(a, 'position:absolute;left:0px;top:0px;width:200px;height:100px');
          __SetInlineStyles(inner,
            'position:absolute;left:0px;top:0px;width:100px;height:50px');
          __SetInlineStyles(b, 'position:absolute;left:0px;top:120px;width:200px;height:100px');
          for (const [element, label] of [[inner, 'inner'], [b, 'b']]) {{
            for (const name of [{names}]) {{
              __AddEventListener(element, name, (event) => {{
                entries.push(event.type + '@' + label);
                __SetAttribute(a, 'log', entries.join('|'));
              }}, {{}});
            }}
          }}
          __FlushElementTree();
        }};
        "
    )
}

fn booted(names: &[&str], css: &str) -> TestEngine {
    TestViewSpec::new(&page(names)).with_style_sheet(css).boot()
}

fn wait_for(
    engine: &mut TestEngine,
    what: &str,
    read: impl Fn(&mut TestEngine) -> Option<String>,
    expected: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        engine.pump();
        let seen = read(engine);
        if seen.as_deref() == Some(expected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected {what} {expected:?}, last saw {seen:?}"
        );
        std::thread::yield_now();
    }
}

fn opacity(node: u64) -> impl Fn(&mut TestEngine) -> Option<String> {
    move |engine| {
        engine
            .probe_document(move |tree| tree.computed_style_text(node_id(node), "opacity", false))
            .flatten()
    }
}

fn log(engine: &mut TestEngine) -> Option<String> {
    engine
        .probe_document(|tree| {
            tree.get(node_id(A))
                .and_then(|a| a.attribute("log").map(std::borrow::Cow::into_owned))
        })
        .flatten()
}

fn pointer(device: PointerKind, phase: PointerPhase, x: f32, y: f32) -> InputEvent {
    InputEvent::pointer(Point2D::new(x, y), 1, device, phase)
}

#[test]
fn a_press_makes_the_pressed_node_and_its_ancestors_active_until_its_release() {
    let mut engine = booted(&[], ".a:active { opacity: 0.5; }");
    wait_for(&mut engine, "a's opacity", opacity(A), "1");

    engine.dispatch_input(pointer(PointerKind::Touch, PointerPhase::Down, 20.0, 20.0));
    wait_for(&mut engine, "a's opacity", opacity(A), "0.5");
    engine.dispatch_input(pointer(
        PointerKind::Touch,
        PointerPhase::Move,
        150.0,
        300.0,
    ));
    engine.probe_document(|_| ());
    wait_for(&mut engine, "a's opacity", opacity(A), "0.5");

    engine.dispatch_input(pointer(PointerKind::Touch, PointerPhase::Up, 150.0, 300.0));
    wait_for(&mut engine, "a's opacity", opacity(A), "1");
}

#[test]
fn a_hovering_mouse_makes_the_node_under_it_and_its_ancestors_hovered() {
    let mut engine = booted(&[], ".a:hover { opacity: 0.5; }");
    wait_for(&mut engine, "a's opacity", opacity(A), "1");

    engine.dispatch_input(pointer(PointerKind::Mouse, PointerPhase::Move, 20.0, 20.0));
    wait_for(&mut engine, "a's opacity", opacity(A), "0.5");
    wait_for(&mut engine, "inner's opacity", opacity(INNER), "1");

    engine.dispatch_input(pointer(PointerKind::Mouse, PointerPhase::Move, 20.0, 150.0));
    wait_for(&mut engine, "a's opacity", opacity(A), "1");

    engine.dispatch_input(pointer(PointerKind::Mouse, PointerPhase::Move, 150.0, 80.0));
    wait_for(&mut engine, "a's opacity", opacity(A), "0.5");
    engine.dispatch_input(pointer(
        PointerKind::Mouse,
        PointerPhase::Cancel,
        150.0,
        80.0,
    ));
    wait_for(&mut engine, "a's opacity", opacity(A), "1");
}

const BOUNDARY_NAMES: [&str; 8] = [
    "pointerover",
    "pointerout",
    "pointerenter",
    "pointerleave",
    "mouseover",
    "mouseout",
    "mouseenter",
    "mouseleave",
];

#[test]
fn a_mouse_crossing_the_page_is_heard_entering_and_leaving_in_order() {
    let mut engine = booted(&BOUNDARY_NAMES, "");
    engine.dispatch_input(pointer(PointerKind::Mouse, PointerPhase::Move, 20.0, 20.0));
    engine.dispatch_input(pointer(PointerKind::Mouse, PointerPhase::Move, 22.0, 20.0));
    engine.dispatch_input(pointer(PointerKind::Mouse, PointerPhase::Move, 20.0, 150.0));
    engine.dispatch_input(pointer(
        PointerKind::Mouse,
        PointerPhase::Cancel,
        20.0,
        150.0,
    ));
    wait_for(
        &mut engine,
        "the log",
        log,
        "pointerover@inner|pointerenter@inner|mouseover@inner|mouseenter@inner\
         |pointerout@inner|pointerleave@inner|pointerover@b|pointerenter@b\
         |mouseout@inner|mouseleave@inner|mouseover@b|mouseenter@b\
         |pointerout@b|pointerleave@b|mouseout@b|mouseleave@b",
    );
}

#[test]
fn a_finger_enters_before_its_press_and_leaves_after_its_release() {
    let mut names = BOUNDARY_NAMES.to_vec();
    names.extend(["pointerdown", "pointerup"]);
    let mut engine = booted(&names, "");
    engine.dispatch_input(pointer(PointerKind::Touch, PointerPhase::Down, 20.0, 20.0));
    engine.dispatch_input(pointer(PointerKind::Touch, PointerPhase::Move, 22.0, 20.0));
    engine.dispatch_input(pointer(PointerKind::Touch, PointerPhase::Up, 22.0, 20.0));
    wait_for(
        &mut engine,
        "the log",
        log,
        "pointerover@inner|pointerenter@inner|pointerdown@inner|pointerup@inner\
         |pointerout@inner|pointerleave@inner",
    );
}
