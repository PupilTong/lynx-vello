//! SVG-namespace elements in the document tree.
//!
//! The namespace is one node bit set at creation. Creating an `svg` element
//! makes the SVG `svg` element, as HTML's tree construction does for an
//! `svg` start tag in HTML content. An SVG element keeps its local name's
//! case and matches type and attribute selectors case-sensitively, because
//! it is not an HTML element in an HTML document.
//!
//! Presentation attributes are reflected into presentational hints so that
//! stylo cascades them at that origin, below author rules and the `style`
//! attribute, and a recording reads every value from computed style.
//! Drawing a recording is `paint::svg`'s.

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod animation_tests;
mod attributes;
pub(crate) mod build;
pub(crate) mod gradient;
pub(crate) mod image;
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod inline_tests;
mod layers;
pub(crate) mod paint_server;
pub(crate) mod present;
pub(crate) mod presentation;
pub(crate) mod record;
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod record_tests;
pub(crate) mod recording;
pub(crate) mod root;
pub(crate) mod shapes;
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
pub(crate) mod text;
pub(crate) mod ua;
pub(crate) mod use_element;

pub(crate) use layers::ink_extent;
pub(crate) use record::context_matrix;

pub(crate) const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";

pub(crate) const SVG_TAG: &str = "svg";

pub(crate) const USE_TAG: &str = "use";

pub(crate) fn is_use<T>(node: &crate::tree::node::Node<T>) -> bool {
    node.in_svg_namespace() && node.tag_name() == Some(USE_TAG)
}
