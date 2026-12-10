//! The `CSS` domain: an element's computed style and the rules, inline block
//! and presentational hints that matched it and its ancestor elements, read
//! from the document on request. The domain keeps no state, and its results
//! are the style engine's own `MatchedStyles`; the protocol's rule shape is
//! the embedder's to write.

use super::{Error, connected};
use crate::style::matched::MatchedStyles;
use crate::tree::document::{Document, NodeId};
use crate::tree::node::Node;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedStylesForNode {
    pub element: Option<MatchedStyles>,
    pub inherited: Vec<Option<MatchedStyles>>,
}

pub fn get_computed_style_for_node<T>(
    document: &Document<T>,
    node: NodeId,
) -> Result<Vec<(String, String)>, Error> {
    element(document, node)?;
    Ok(document.computed_style_entries(node, &[], true))
}

pub fn get_inline_styles_for_node<T: Sync>(
    document: &Document<T>,
    node: NodeId,
) -> Result<Option<MatchedStyles>, Error> {
    element(document, node)?;
    Ok(document.matched_styles(node))
}

pub fn get_matched_styles_for_node<T: Sync>(
    document: &Document<T>,
    node: NodeId,
) -> Result<MatchedStylesForNode, Error> {
    let element = element(document, node)?;
    let inherited = std::iter::successors(Some(element), |node| {
        node.parent_id().and_then(|id| document.get(id))
    })
    .skip(1)
    .filter(|node| node.is_element())
    .map(|ancestor| document.matched_styles(ancestor.id()))
    .collect();
    Ok(MatchedStylesForNode {
        element: document.matched_styles(node),
        inherited,
    })
}

fn element<T>(document: &Document<T>, node: NodeId) -> Result<&Node<T>, Error> {
    let node = connected(document, node).ok_or(Error::NodeNotFound)?;
    if node.is_element() {
        Ok(node)
    } else {
        Err(Error::NotAnElement)
    }
}
