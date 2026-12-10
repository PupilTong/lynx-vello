//! DOM observation benchmarks: each recording funnel unobserved and observed
//! in pairs, so the unobserved case shows what the branch costs a document no
//! one observes; the snapshot of a page of a few thousand nodes; and a mirror
//! applying the batch a burst of mutations recorded. Both cases of a pair
//! take the operations every iteration, as an owner does at each commit.
//!
//! A snapshot is only produced as the first batch of an observation, so each
//! iteration of `snapshot` starts an observation of the page and takes that
//! batch; the time includes allocating the observation and cloning the
//! interest.

use divan::{Bencher, black_box};
use terminus::link::observe::{Interest, Mirror, Operations};
use terminus::link::{Device, Document, NodeId, Size2D};

const ROWS: usize = 300;
const CELLS: usize = 9;

fn interest() -> Interest {
    Interest::new()
        .with_attributes(["title", "class", "style", "accessibility-label"])
        .with_listeners(["tap"])
        .with_state(terminus::link::ElementState::FOCUS)
}

fn document(observed: bool) -> Document<()> {
    let mut document = Document::new(
        Device::new(400.0, 800.0, 2.0, Size2D::new(400.0, 800.0)),
        "page",
        (),
    );
    if observed {
        document.observe(interest());
        document.take_operations();
    }
    document
}

fn page() -> Document<()> {
    let mut document = document(false);
    let root = document.document_element().id();
    for index in 0..ROWS {
        let row = document.create_element("row", ());
        document.append_child(root, row);
        document.set_attribute(row, "title", "row");
        for _ in 0..CELLS {
            let cell = document.create_element("cell", ());
            document.append_child(row, cell);
        }
        let text = document.create_text_node(format!("Row {index}"), ());
        document.append_child(row, text);
    }
    document
}

fn insert_child(bencher: Bencher, observed: bool) {
    let mut document = document(observed);
    let root = document.document_element().id();
    let child = document.create_element("cell", ());
    document.take_operations();
    bencher.bench_local(|| {
        document.append_child(root, black_box(child));
        document.remove_element(black_box(child));
        black_box(document.take_operations());
    });
}

#[divan::bench]
fn insert_child_unobserved(bencher: Bencher) {
    insert_child(bencher, false);
}

#[divan::bench]
fn insert_child_observed(bencher: Bencher) {
    insert_child(bencher, true);
}

fn attribute_write(bencher: Bencher, observed: bool) {
    let mut document = document(observed);
    let root = document.document_element().id();
    let element = document.create_element("cell", ());
    document.append_child(root, element);
    document.take_operations();
    let mut flip = false;
    bencher.bench_local(|| {
        flip = !flip;
        document.set_attribute(black_box(element), "title", if flip { "on" } else { "off" });
        black_box(document.take_operations());
    });
}

#[divan::bench]
fn attribute_write_unobserved(bencher: Bencher) {
    attribute_write(bencher, false);
}

#[divan::bench]
fn attribute_write_observed(bencher: Bencher) {
    attribute_write(bencher, true);
}

fn text_write(bencher: Bencher, observed: bool) {
    let mut document = document(observed);
    let root = document.document_element().id();
    let text = document.create_text_node("", ());
    document.append_child(root, text);
    document.take_operations();
    let mut flip = false;
    bencher.bench_local(|| {
        flip = !flip;
        document.set_text_node_data(black_box(text), if flip { "count: 1" } else { "count: 2" });
        black_box(document.take_operations());
    });
}

#[divan::bench]
fn text_write_unobserved(bencher: Bencher) {
    text_write(bencher, false);
}

#[divan::bench]
fn text_write_observed(bencher: Bencher) {
    text_write(bencher, true);
}

#[divan::bench]
fn snapshot(bencher: Bencher) {
    let mut document = page();
    let interest = interest();
    bencher.bench_local(|| {
        document.observe(interest.clone());
        black_box(document.take_operations())
    });
}

fn burst(document: &mut Document<()>) -> Operations {
    let root = document.document_element().id();
    let rows: Vec<NodeId> = document
        .get(root)
        .expect("the document element is live")
        .child_ids()
        .to_vec();
    for (index, &row) in rows.iter().enumerate().step_by(10) {
        document.set_attribute(row, "title", &format!("row {index}"));
        let cell = document.create_element("cell", ());
        document.append_child(row, cell);
    }
    document
        .take_operations()
        .expect("the burst records operations")
}

#[divan::bench]
fn mirror_apply_batch(bencher: Bencher) {
    let mut document = page();
    document.observe(interest());
    let mut mirror = Mirror::new();
    mirror
        .apply(
            document
                .take_operations()
                .expect("an observed document owes its snapshot"),
        )
        .expect("a snapshot is always accepted");
    let batch = burst(&mut document);
    let base = mirror.clone();
    bencher
        .with_inputs(|| (base.clone(), batch.clone()))
        .bench_local_values(|(mut mirror, batch)| {
            mirror
                .apply(batch)
                .expect("the burst continues the mirror's snapshot");
            black_box(mirror)
        });
}
