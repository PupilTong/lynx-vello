//! Accessibility tree benchmarks over a synthetic page of 300 list rows,
//! 3,001 elements in all, laid out once.
//!
//! - **`first_update`** is the update right after activation: every node is built, compared against
//!   an empty map and returned.
//! - **`unchanged_update`** is an update with nothing changed since the last one: every node is
//!   built and compared, and nothing is returned.

use std::cell::RefCell;

use divan::Bencher;
use terminus::link::accessibility::{AccessibilityHost, ElementSemantics};
use terminus::link::accesskit::Role;
use terminus::link::{Device, Document, NodeId, Size2D, StylesheetOrigin};

const ROWS: usize = 300;

const CSS: &str = "
page { display: flex; flex-direction: column; overflow: scroll; width: 400px; height: 800px; }
row { display: flex; flex-shrink: 0; height: 40px; }
cell { display: flex; width: 40px; height: 40px; }
label { display: block; width: 120px; height: 20px; }
";

struct Host;

impl AccessibilityHost<()> for Host {
    fn semantics(&self, document: &Document<()>, element: NodeId) -> ElementSemantics {
        let mut semantics = ElementSemantics::default();
        if document.get(element).and_then(|node| node.tag_name()) == Some("button") {
            semantics.role = Some(Role::Button);
            semantics.activatable = true;
        }
        semantics
    }
}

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

fn main() {
    divan::main();
}

#[divan::bench]
fn first_update(bencher: Bencher) {
    let document = RefCell::new(page());
    bencher
        .with_inputs(|| {
            let mut document = document.borrow_mut();
            document.set_accessibility_active(false);
            document.set_accessibility_active(true);
        })
        .bench_local_values(|()| document.borrow_mut().accessibility_update(&Host));
}

#[divan::bench]
fn unchanged_update(bencher: Bencher) {
    let mut document = page();
    document.set_accessibility_active(true);
    assert!(document.accessibility_update(&Host).is_some());
    bencher.bench_local(|| document.accessibility_update(&Host));
}
