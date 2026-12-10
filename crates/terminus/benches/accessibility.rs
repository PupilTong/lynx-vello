//! Accessibility tree benchmarks over one laid-out page of about 3,000
//! elements whose root scrolls. The derivation over a mirror and a committed
//! frame is measured for its first update, an unchanged update, the update
//! after one marked node whose `aria-label` changed with the same box tree, and
//! one scroll step of a row read through the offset callback; it sends only
//! the rows in the root's scroll window. The two changing cases do their
//! change inside the measured closure, so each iteration has one to derive.
//!
//! `box_tree_rebuild` measures one paint-order build of a page of 1,000 Lynx
//! texts, each carrying its text through `content: attr(text)` on a
//! `display: contents` child as `raw-text` does, with the box tree record off
//! and on. Each iteration changes a spacer's height first, so the commit lays
//! out and rebuilds the paint order rather than reusing it.

use std::cell::Cell;
use std::sync::Arc;

use divan::Bencher;
use terminus::link::accessibility::AccessibilityTree;
use terminus::link::event::{ListenerKey, ListenerKinds};
use terminus::link::observe::Mirror;
use terminus::link::{
    CommittedFrame, Device, Document, FontBlob, ScrollSlot, Size2D, StylesheetOrigin, Vector2D,
};

use super::paint::{AHEM, TextKind};

const ROWS: usize = 300;

const CSS: &str = "
page { display: flex; flex-direction: column; overflow: scroll; width: 400px; height: 800px; }
row { display: flex; flex-shrink: 0; height: 40px; }
cell { display: flex; width: 40px; height: 40px; }
label { display: block; width: 120px; height: 20px; }
";

const ACTIVATE: &str = "activate";
const ACTIVATION: &[&str] = &[ACTIVATE];

fn page() -> Document<()> {
    let mut document = Document::new(
        Device::new(400.0, 800.0, 2.0, Size2D::new(400.0, 800.0)),
        "page",
        (),
    );
    document.add_stylesheet(CSS, StylesheetOrigin::Author);
    let root = document.document_element().id();
    for index in 0..ROWS {
        let row = document.create_element("row", ());
        document.append_child(root, row);
        for tag in [
            "cell", "cell", "button", "cell", "cell", "cell", "cell", "cell",
        ] {
            let cell = document.create_element(tag, ());
            if tag == "button" {
                document.set_attribute(cell, "role", "button");
                document.add_listener(cell, ACTIVATE, ListenerKinds::PATH_BUBBLE, ListenerKey(1));
            }
            document.append_child(row, cell);
        }
        let label = document.create_element("label", ());
        document.append_child(row, label);
        let text = document.create_text_node(format!("Row {index}"), ());
        document.append_child(label, text);
    }
    document.layout();
    document
}

struct Observed {
    document: Document<()>,
    mirror: Mirror,
    frame: Arc<CommittedFrame>,
    tree: AccessibilityTree,
}

fn observed() -> Observed {
    let mut document = page();
    document.observe(AccessibilityTree::interest(ACTIVATION));
    document.set_box_tree_recorded(true);
    let frame = document.commit();
    let mut mirror = Mirror::new();
    mirror
        .apply(
            document
                .take_operations()
                .expect("an observed document owes its snapshot"),
        )
        .expect("a snapshot is always accepted");
    Observed {
        document,
        mirror,
        frame,
        tree: AccessibilityTree::new(ACTIVATION),
    }
}

fn committed(_: &ScrollSlot) -> Option<Vector2D<f32>> {
    None
}

#[divan::bench]
fn derived_first_update(bencher: Bencher) {
    let page = observed();
    bencher
        .with_inputs(|| AccessibilityTree::new(ACTIVATION))
        .bench_local_values(|mut tree| tree.update(&page.mirror, &page.frame, &committed));
}

#[divan::bench]
fn derived_unchanged_update(bencher: Bencher) {
    let mut page = observed();
    assert!(
        page.tree
            .update(&page.mirror, &page.frame, &committed)
            .is_some()
    );
    bencher.bench_local(|| page.tree.update(&page.mirror, &page.frame, &committed));
}

#[divan::bench]
fn derived_attribute_change(bencher: Bencher) {
    let mut page = observed();
    assert!(
        page.tree
            .update(&page.mirror, &page.frame, &committed)
            .is_some()
    );
    let root = page.document.document_element().id();
    let row = page.document.get(root).expect("the root").child_ids()[0];
    let button = page.document.get(row).expect("a row").child_ids()[2];
    page.document.set_attribute(button, "aria-label", "On");
    page.mirror
        .apply(
            page.document
                .take_operations()
                .expect("the attribute change is recorded"),
        )
        .expect("the change continues the mirror's snapshot");
    assert_eq!(page.mirror.touched(), [button]);
    bencher.bench_local(|| {
        page.tree.mark(&[button]);
        page.tree
            .update(&page.mirror, &page.frame, &committed)
            .expect("the marked node")
    });
}

#[divan::bench]
fn derived_scroll_step(bencher: Bencher) {
    let mut page = observed();
    assert!(
        page.tree
            .update(&page.mirror, &page.frame, &committed)
            .is_some()
    );
    let offset = Cell::new(0.0_f32);
    let offset_of = |_: &ScrollSlot| Some(Vector2D::new(0.0, offset.get()));
    bencher.bench_local(|| {
        offset.set(if offset.get() == 0.0 { 40.0 } else { 0.0 });
        page.tree
            .update(&page.mirror, &page.frame, &offset_of)
            .expect("the scroller and the rows that enter")
    });
}

const TEXTS: usize = 1_000;

const TEXT_CSS: &str = "
page { display: flex; flex-direction: column; width: 800px; height: 600px; overflow: hidden;
       font-family: Ahem; font-size: 16px; }
spacer { display: block; width: 10px; height: 10px; }
text { display: block; flex-shrink: 0; width: 760px; }
raw-text { display: contents; white-space-collapse: preserve-breaks; content: attr(text); }
";

fn text_page(recorded: bool) -> (Document<()>, terminus::link::NodeId) {
    let mut document = Document::new(
        Device::new(800.0, 600.0, 2.0, Size2D::new(800.0, 600.0)),
        "page",
        (),
    );
    document.add_stylesheet(TEXT_CSS, StylesheetOrigin::Author);
    document.define("text", Box::new(TextKind));
    assert!(document.register_fonts(FontBlob::from_static(AHEM)) >= 1);
    let root = document.document_element().id();
    let spacer = document.create_element("spacer", ());
    document.append_child(root, spacer);
    for index in 0..TEXTS {
        let text = document.create_element("text", ());
        document.append_child(root, text);
        let carrier = document.create_element("raw-text", ());
        document.set_attribute(carrier, "text", &format!("Text number {index} of the page"));
        document.append_child(text, carrier);
    }
    document.set_box_tree_recorded(recorded);
    (document, spacer)
}

fn spacer_step(document: &mut Document<()>, spacer: terminus::link::NodeId, phase: bool) {
    document.set_inline_style_property(spacer, "height", if phase { "12px" } else { "10px" });
}

#[divan::bench(args = ["record_off", "record_on"])]
fn box_tree_rebuild(bencher: Bencher, mode: &str) {
    let recorded = match mode {
        "record_off" => false,
        "record_on" => true,
        other => panic!("unexpected mode: {other}"),
    };
    let (mut document, spacer) = text_page(recorded);
    let first = document.commit();
    if recorded {
        let boxes = first.box_tree().expect("recorded").boxes().len();
        assert!(boxes > 2 * TEXTS, "every text and its carrier are recorded");
    }
    spacer_step(&mut document, spacer, true);
    let second = document.commit();
    assert!(!Arc::ptr_eq(&first, &second));
    if recorded {
        assert!(!Arc::ptr_eq(
            first.box_tree().expect("recorded"),
            second.box_tree().expect("recorded"),
        ));
    }
    drop((first, second));
    let mut phase = true;
    bencher.bench_local(|| {
        phase = !phase;
        spacer_step(&mut document, spacer, phase);
        document.commit()
    });
}
