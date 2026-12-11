//! Test-only HTML fragment → `terminus` adapter.
//!
//! Element names carry no meaning here, because the fragments carry no
//! stylesheet and `crates/terminus` reads no tag name but `slot`'s. The
//! exception is the Lynx text tags, which [`parse`] defines as Lynx text
//! elements ([`terminus::link::CustomElement::is_lynx_text`]), as
//! `crates/bobcat-core` does, so a fixture's `<inline-truncation>` is the
//! element it is in a Lynx page.
//!
//! The class `text-block` also carries meaning: the importer creates such an
//! element as a [`TEXT_TAG`], because in this engine a Lynx text element is
//! what lays text out as a Lynx paragraph and these fixtures have no Lynx
//! page around them. The class is deliberately inert in a browser, so a
//! fixture stays a valid Chromium fragment and its golden keeps meaning what
//! it meant; writing `<text>` would not, since Chromium gives an unknown
//! element an inline box wherever the inline style names no `display`.

use html5ever::tendril::TendrilSink;
use html5ever::{ParseOpts, QualName, local_name, ns, parse_fragment};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use terminus::link::{Document, NodeId};

use crate::paint_common::{Doc, define_lynx_text, device};

const TEXT_BLOCK_CLASS: &str = "text-block";

const TEXT_TAG: &str = "text";

const LYNX_TEXT_TAGS: [&str; 3] = [TEXT_TAG, "inline-text", "inline-truncation"];

#[must_use]
pub(super) fn parse(fragment: &str, width: f32, height: f32) -> Doc {
    let context = QualName::new(None, ns!(html), local_name!("div"));
    let parsed = parse_fragment(
        RcDom::default(),
        ParseOpts::default(),
        context,
        Vec::new(),
        false,
    )
    .one(fragment);
    assert!(
        parsed.errors.borrow().is_empty(),
        "screenshot fragment must be valid HTML: {:?}",
        parsed.errors.borrow()
    );

    let parser_root = parsed
        .document
        .children
        .borrow()
        .first()
        .cloned()
        .expect("fragment parser must create its synthetic root");
    let roots: Vec<_> = parser_root
        .children
        .borrow()
        .iter()
        .filter(|node| matches!(&node.data, NodeData::Element { .. }))
        .cloned()
        .collect();
    assert_eq!(roots.len(), 1, "fragment must contain one root element");

    let mut dom = Document::new(device(width, height), tag_of(&roots[0]), ());
    for tag in LYNX_TEXT_TAGS {
        define_lynx_text(&mut dom, tag);
    }
    let root = dom.document_element().id();
    import_onto(&mut dom, root, &roots[0]);
    Doc { dom, root }
}

fn tag_of(source: &Handle) -> &str {
    let NodeData::Element { name, attrs, .. } = &source.data else {
        panic!("fragment importer expected an element");
    };
    let text_block = attrs.borrow().iter().any(|attr| {
        attr.name.local == local_name!("class")
            && attr
                .value
                .split_whitespace()
                .any(|class| class == TEXT_BLOCK_CLASS)
    });
    if text_block {
        TEXT_TAG
    } else {
        name.local.as_ref()
    }
}

fn import_element(dom: &mut Document<()>, source: &Handle) -> NodeId {
    let id = dom.create_element(tag_of(source), ());
    import_onto(dom, id, source);
    id
}

fn import_onto(dom: &mut Document<()>, id: NodeId, source: &Handle) {
    let NodeData::Element { attrs, .. } = &source.data else {
        panic!("fragment importer expected an element");
    };
    if let Some(attr) = attrs
        .borrow()
        .iter()
        .find(|attr| attr.name.local == local_name!("style"))
    {
        dom.set_inline_style(id, attr.value.as_ref());
    }
    if let Some(attr) = attrs
        .borrow()
        .iter()
        .find(|attr| attr.name.local == local_name!("class"))
    {
        dom.set_classes(id, attr.value.as_ref());
    }
    for child in source.children.borrow().iter() {
        match &child.data {
            NodeData::Element { .. } => {
                let child_id = import_element(dom, child);
                dom.append_child(id, child_id);
            }
            NodeData::Text { contents } => {
                let text = contents.borrow();
                if text.trim().is_empty() {
                    continue;
                }
                let child_id = dom.create_text_node(text.as_ref(), ());
                dom.append_child(id, child_id);
            }
            _ => {}
        }
    }
}
