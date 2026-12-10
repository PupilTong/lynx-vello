//! The `DOM` domain of the page session: the JSON parameters and shapes over
//! terminus's typed `DOM` domain (`terminus::link::devtools::dom`), which
//! keeps the set of nodes the frontend was told about and finds the change
//! events. A node is written straight from terminus's borrowed description,
//! with the Lynx tag name in place of the document's. Its keys are written
//! sorted because every other reply and event of the session goes through
//! `serde_json::Value`, which writes keys sorted, so the session's JSON keeps
//! one key order.

#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::num::NonZeroU32;

use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::json;
use terminus::link::devtools::dom::{DomAgent, Event, Node, get_box_model, get_node_for_location};
use terminus::link::devtools::{self as typed};
use terminus::link::observe::NodeKind;
use terminus::link::{NodeId, ShadowRootMode};

use super::Frontend;
use super::protocol::{Error, Request};
use crate::main::tree::{LynxDocument, lynx_tag};

pub(crate) const FRAME_ID: &str = "page";

#[derive(Deserialize)]
struct TreeParams {
    depth: Option<i64>,
    #[serde(default)]
    pierce: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChildParams {
    node_id: u64,
    #[serde(flatten)]
    tree: TreeParams,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackendIds {
    backend_node_ids: Vec<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BoxParams {
    node_id: Option<u64>,
    backend_node_id: Option<u64>,
}

#[derive(Deserialize)]
struct Location {
    x: f32,
    y: f32,
}

struct Described<'a, 'd> {
    node: &'a Node<'d>,
    frame_id: Option<&'static str>,
}

struct Nodes<'a, 'd>(&'a [Node<'d>]);

struct Attributes<'a, 'd>(&'a [(&'d str, Cow<'d, str>)]);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SetChildNodes<'a, 'd> {
    nodes: Nodes<'a, 'd>,
    parent_id: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChildNodeInserted<'a, 'd> {
    node: Described<'a, 'd>,
    parent_node_id: u64,
    previous_node_id: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ShadowRootPushed<'a, 'd> {
    host_id: u64,
    root: Described<'a, 'd>,
}

#[derive(Serialize)]
struct GetDocument<'a, 'd> {
    root: Described<'a, 'd>,
}

pub(crate) fn dispatch(
    state: &mut DomAgent,
    document: &mut LynxDocument,
    frontend: &Frontend,
    request: &Request,
) {
    let id = request.id;
    let events = &mut |event: Event<'_>| write_event(frontend, event);
    match request.method.as_str() {
        "DOM.enable" => {
            state.enable();
            frontend.result(id, &json!({}));
        }
        "DOM.disable" => {
            state.disable(Some(document));
            frontend.result(id, &json!({}));
        }
        "DOM.getDocument" => match request
            .params()
            .and_then(|params: TreeParams| Ok((depth(params.depth)?, params.pierce)))
        {
            Ok((depth, pierce)) => {
                let root = state.get_document(document, depth, pierce);
                frontend.result(
                    id,
                    &GetDocument {
                        root: Described {
                            node: &root,
                            frame_id: Some(FRAME_ID),
                        },
                    },
                );
            }
            Err(error) => frontend.error(Some(id), &error),
        },
        "DOM.requestChildNodes" => frontend.reply(
            id,
            request.params().and_then(|params: ChildParams| {
                let node = node(params.node_id)?;
                let depth = depth(params.tree.depth)?;
                state
                    .request_child_nodes(document, node, depth, params.tree.pierce, events)
                    .map_err(server)?;
                Ok(json!({}))
            }),
        ),
        "DOM.pushNodesByBackendIdsToFrontend" => frontend.reply(
            id,
            request.params().and_then(|params: BackendIds| {
                let ids: Vec<Option<NodeId>> = params
                    .backend_node_ids
                    .iter()
                    .map(|&bits| NodeId::from_bits(bits))
                    .collect();
                let valid: Vec<NodeId> = ids.iter().flatten().copied().collect();
                let mut pushed = state
                    .push_nodes_by_backend_ids_to_frontend(document, &valid, events)
                    .map_err(server)?
                    .into_iter();
                let node_ids: Vec<u64> = ids
                    .iter()
                    .map(|id| {
                        id.and_then(|_| pushed.next().flatten())
                            .map_or(0, NodeId::to_bits)
                    })
                    .collect();
                Ok(json!({ "nodeIds": node_ids }))
            }),
        ),
        "DOM.getBoxModel" => frontend.reply(
            id,
            request
                .params()
                .and_then(|params: BoxParams| box_model(document, &params)),
        ),
        "DOM.getNodeForLocation" => frontend.reply(
            id,
            request.params().and_then(|params: Location| {
                let node = get_node_for_location(document, params.x, params.y).map_err(server)?;
                let mut answer = json!({ "backendNodeId": node.to_bits(), "frameId": FRAME_ID });
                if state.knows(node) {
                    answer["nodeId"] = json!(node.to_bits());
                }
                Ok(answer)
            }),
        ),
        _ => frontend.not_found(request),
    }
}

pub(crate) fn detach(state: &mut DomAgent, document: Option<&mut LynxDocument>) {
    state.disable(document);
}

pub(crate) fn document_changed(
    state: &mut DomAgent,
    document: &mut LynxDocument,
    frontend: &Frontend,
) {
    state.document_changed(document, &mut |event| write_event(frontend, event));
}

pub(super) fn server(error: typed::Error) -> Error {
    Error::server(error.to_string())
}

pub(super) fn node(bits: u64) -> Result<NodeId, Error> {
    NodeId::from_bits(bits).ok_or_else(|| server(typed::Error::NodeNotFound))
}

fn depth(depth: Option<i64>) -> Result<NonZeroU32, Error> {
    match depth.unwrap_or(1) {
        -1 => Ok(NonZeroU32::MAX),
        depth => u32::try_from(depth)
            .ok()
            .and_then(NonZeroU32::new)
            .ok_or_else(|| {
                Error::server(
                    "Please provide a positive integer as a depth or -1 for entire subtree",
                )
            }),
    }
}

fn box_model(document: &LynxDocument, params: &BoxParams) -> Result<serde_json::Value, Error> {
    let (bits, missing) = match (params.node_id, params.backend_node_id) {
        (Some(bits), _) => (bits, typed::Error::NodeNotFound),
        (None, Some(bits)) => (bits, typed::Error::BackendNodeNotFound),
        (None, None) => {
            return Err(Error::server(
                "Either nodeId or backendNodeId must be specified",
            ));
        }
    };
    let model = NodeId::from_bits(bits)
        .ok_or(typed::Error::NodeNotFound)
        .and_then(|node| get_box_model(document, node))
        .map_err(|error| match error {
            typed::Error::NodeNotFound => server(missing),
            error => server(error),
        })?;
    Ok(json!({ "model": {
        "content": model.content,
        "padding": model.padding,
        "border": model.border,
        "margin": model.margin,
        "width": model.width,
        "height": model.height,
    }}))
}

fn write_event(frontend: &Frontend, event: Event<'_>) {
    match event {
        Event::SetChildNodes { parent_id, nodes } => frontend.event(
            "DOM.setChildNodes",
            &SetChildNodes {
                nodes: Nodes(&nodes),
                parent_id: parent_id.to_bits(),
            },
        ),
        Event::AttributeModified {
            node_id,
            name,
            value,
        } => frontend.event(
            "DOM.attributeModified",
            &json!({ "nodeId": node_id.to_bits(), "name": name, "value": value }),
        ),
        Event::AttributeRemoved { node_id, name } => frontend.event(
            "DOM.attributeRemoved",
            &json!({ "nodeId": node_id.to_bits(), "name": name }),
        ),
        Event::CharacterDataModified {
            node_id,
            character_data,
        } => frontend.event(
            "DOM.characterDataModified",
            &json!({ "nodeId": node_id.to_bits(), "characterData": character_data }),
        ),
        Event::ChildNodeCountUpdated {
            node_id,
            child_node_count,
        } => frontend.event(
            "DOM.childNodeCountUpdated",
            &json!({ "nodeId": node_id.to_bits(), "childNodeCount": child_node_count }),
        ),
        Event::ChildNodeInserted {
            parent_node_id,
            previous_node_id,
            node,
        } => frontend.event(
            "DOM.childNodeInserted",
            &ChildNodeInserted {
                node: Described {
                    node: &node,
                    frame_id: None,
                },
                parent_node_id: parent_node_id.to_bits(),
                previous_node_id: previous_node_id.map_or(0, NodeId::to_bits),
            },
        ),
        Event::ChildNodeRemoved {
            parent_node_id,
            node_id,
        } => frontend.event(
            "DOM.childNodeRemoved",
            &json!({ "parentNodeId": parent_node_id.to_bits(), "nodeId": node_id.to_bits() }),
        ),
        Event::ShadowRootPushed { host_id, root } => frontend.event(
            "DOM.shadowRootPushed",
            &ShadowRootPushed {
                host_id: host_id.to_bits(),
                root: Described {
                    node: &root,
                    frame_id: None,
                },
            },
        ),
    }
}

impl Serialize for Described<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let node = self.node;
        let bits = node.node_id.to_bits();
        let (node_type, node_name, local_name): (u8, &str, &str) = match node.kind {
            NodeKind::Element => {
                let tag = lynx_tag(node.node_name);
                (1, tag, tag)
            }
            NodeKind::Text => (3, node.node_name, ""),
            NodeKind::Document => (9, node.node_name, ""),
            NodeKind::ShadowRoot => (11, node.node_name, ""),
        };
        let mut map = serializer.serialize_map(None)?;
        if let Some(attributes) = &node.attributes {
            map.serialize_entry("attributes", &Attributes(attributes))?;
        }
        map.serialize_entry("backendNodeId", &bits)?;
        if let Some(count) = node.child_node_count {
            map.serialize_entry("childNodeCount", &count)?;
        }
        if let Some(children) = &node.children {
            map.serialize_entry("children", &Nodes(children))?;
        }
        if let Some(frame_id) = self.frame_id {
            map.serialize_entry("frameId", frame_id)?;
        }
        map.serialize_entry("localName", local_name)?;
        map.serialize_entry("nodeId", &bits)?;
        map.serialize_entry("nodeName", node_name)?;
        map.serialize_entry("nodeType", &node_type)?;
        map.serialize_entry("nodeValue", node.node_value)?;
        if let Some(parent) = node.parent_id {
            map.serialize_entry("parentId", &parent.to_bits())?;
        }
        if let Some(mode) = node.shadow_root_type {
            map.serialize_entry(
                "shadowRootType",
                match mode {
                    ShadowRootMode::Open => "open",
                    ShadowRootMode::Closed => "closed",
                },
            )?;
        }
        if !node.shadow_roots.is_empty() {
            map.serialize_entry("shadowRoots", &Nodes(&node.shadow_roots))?;
        }
        map.end()
    }
}

impl Serialize for Nodes<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|node| Described {
            node,
            frame_id: None,
        }))
    }
}

impl Serialize for Attributes<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.0
                .iter()
                .flat_map(|(name, value)| [*name, value.as_ref()]),
        )
    }
}
