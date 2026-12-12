//! XML content in the form the tree builds nodes from: the analogue of a
//! browser's XML parser behind `DOMParser`. Parsed once, owned, `Send +
//! Sync`, so the bytes can be parsed on any thread and the nodes built on
//! the document's ([`build`]: `Document::append_xml`).
//!
//! Element nesting is bounded after `roxmltree` parses, not before: from
//! 0.21.2 it parses nested elements in a loop, so the stack it uses does not
//! grow with the depth, and the walk keeps no element deeper than
//! [`MAX_NESTING`]. The memory the parse takes is not bounded by the size of
//! the bytes: `roxmltree` copies the namespace bindings in scope into each
//! element that declares one, and expands an internal entity at every
//! reference (`docs/svg-dom-design.md`, "Element nesting is bounded after the
//! XML parse").
//!
//! The walk keeps only what the tree can represent: elements in a namespace
//! the tree has elements for, attributes in no namespace (and `xml:` and
//! `xlink:` ones under prefixed names), because the tree's attributes have no
//! namespace, and text. Comments and processing instructions make no node:
//! the tree has no such node types.
//!
//! Everything here is crate-private and nothing is on `terminus::link`: an
//! SVG subtree built with `append_xml` alone is not a complete one, because
//! `style` and `use` elements are applied by the SVG builder
//! (`Document::append_svg_markup`), not by the elements themselves.

pub(crate) mod build;
mod markup;

pub(crate) use markup::{XmlItem, XmlMarkup, XmlNamespace};

pub(crate) const MAX_NESTING: u32 = 256;

fn with_xml<R>(
    bytes: &[u8],
    read: impl FnOnce(&roxmltree::Document<'_>) -> Result<R, XmlError>,
) -> Result<R, XmlError> {
    let text = std::str::from_utf8(bytes).map_err(|_| XmlError::NotUtf8)?;
    let xml = roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..roxmltree::ParsingOptions::default()
        },
    )
    .map_err(XmlError::Xml)?;
    read(&xml)
}

#[derive(Debug)]
pub(crate) enum XmlError {
    NotUtf8,
    Xml(roxmltree::Error),
    ForeignRoot,
}

impl std::fmt::Display for XmlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotUtf8 => formatter.write_str("the document is not UTF-8"),
            Self::Xml(error) => write!(formatter, "the document is not well-formed XML: {error}"),
            Self::ForeignRoot => formatter
                .write_str("the root element is in a namespace the tree has no elements for"),
        }
    }
}

impl std::error::Error for XmlError {}
