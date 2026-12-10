//! The Chrome developer tools protocol (CDP) domains `DOM`, `CSS` and `Overlay` as typed
//! Rust over a `Document`: methods named after the protocol's methods, typed
//! parameters, results and events. Their logic reads only document data, so
//! it is this crate's; the text protocol (JSON parameters, result and event
//! shapes, error codes) and any host vocabulary stay with the embedder, which
//! turns an `Error` into the protocol's error by its `Display` text.

pub(crate) mod css;
pub(crate) mod dom;
pub(crate) mod overlay;
pub(crate) mod touched;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;

use std::fmt;

use crate::tree::document::{Document, NodeId};
use crate::tree::node::Node;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    NodeNotFound,
    BackendNodeNotFound,
    DocumentNotRequested,
    NoNodeAtLocation,
    NoBoxModel,
    NotAnElement,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NodeNotFound => "Could not find node with given id",
            Self::BackendNodeNotFound => "No node found for given backend id",
            Self::DocumentNotRequested => "Document needs to be requested first",
            Self::NoNodeAtLocation => "No node found at given location",
            Self::NoBoxModel => "Could not compute box model.",
            Self::NotAnElement => "Node is not an Element",
        })
    }
}

impl std::error::Error for Error {}

fn connected<T>(document: &Document<T>, id: NodeId) -> Option<&Node<T>> {
    document.get(id).filter(|_| document.is_connected(id))
}
