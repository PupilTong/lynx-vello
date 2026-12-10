//! The `Overlay` domain of the page session: the JSON parameters and the
//! input-event routing over terminus's typed `Overlay` domain
//! (`terminus::link::devtools::overlay`), which owns the node highlight and
//! the inspect-mode state. The routing stays here because the painter's
//! listener-name set is the document slot's, and `Routes` lives in that slot
//! so that `routes_given` can read it while the agent is borrowed.

use serde::{Deserialize, Serialize};
use serde_json::json;
use terminus::link::devtools::overlay::{
    self, Event, HighlightConfig, INSPECT_EVENTS, InspectMode, OverlayAgent,
};
use terminus::link::peniko::Color;
use terminus::link::{NodeId, devtools as typed};

use super::Frontend;
use super::dom::{node, server};
use super::protocol::{Error, Request};
use crate::link::InputEventPayload;
use crate::main::runtime::devtools::DevtoolsDocument;

pub(crate) fn dispatch(
    state: &mut OverlayAgent,
    document: &mut DevtoolsDocument<'_>,
    frontend: &Frontend,
    request: &Request,
) {
    let reply = match request.method.as_str() {
        "Overlay.enable" => Ok(()),
        "Overlay.disable" => {
            detach(state, document);
            Ok(())
        }
        "Overlay.hideHighlight" => {
            if let Some(document) = document.document() {
                overlay::hide_highlight(document);
            }
            Ok(())
        }
        "Overlay.highlightNode" => request
            .params()
            .and_then(|params| highlight_node(document, &params)),
        "Overlay.setInspectMode" => request
            .params()
            .and_then(|params| set_inspect_mode(state, document, &params)),
        _ => return frontend.not_found(request),
    };
    frontend.reply(request.id, reply.map(|()| json!({})));
}

pub(crate) fn input_event(
    state: &mut OverlayAgent,
    document: &mut DevtoolsDocument<'_>,
    frontend: &Frontend,
    target: NodeId,
    name: &str,
    _payload: &InputEventPayload,
) -> bool {
    let (taken, event) = state.input_event(document.document(), target, name);
    if let Some(Event::InspectNodeRequested { backend_node_id }) = event {
        frontend.event(
            "Overlay.inspectNodeRequested",
            &InspectNodeRequested {
                backend_node_id: backend_node_id.to_bits(),
            },
        );
    }
    taken
}

pub(crate) fn detach(state: &mut OverlayAgent, document: &mut DevtoolsDocument<'_>) {
    state.disable(document.document());
    route(state, document);
}

#[derive(Default)]
pub(crate) struct Routes {
    inspecting: bool,
}

impl Routes {
    #[inline]
    pub(crate) fn routes(&self, name: &str) -> bool {
        self.inspecting && INSPECT_EVENTS.contains(&name)
    }
}

fn route(state: &OverlayAgent, document: &mut DevtoolsDocument<'_>) {
    let inspecting = state.is_inspecting();
    document.route_names(&INSPECT_EVENTS, |routes| {
        routes.inspecting = inspecting;
    });
}

fn highlight_node(
    document: &mut DevtoolsDocument<'_>,
    params: &HighlightNode,
) -> Result<(), Error> {
    let id = params
        .node_id
        .or(params.backend_node_id)
        .ok_or_else(|| Error::invalid_params("Either nodeId or backendNodeId must be specified"))?;
    let node = node(id)?;
    let document = document
        .document()
        .ok_or_else(|| server(typed::Error::NodeNotFound))?;
    overlay::highlight_node(document, node, params.highlight_config.typed()).map_err(server)
}

fn set_inspect_mode(
    state: &mut OverlayAgent,
    document: &mut DevtoolsDocument<'_>,
    params: &SetInspectMode,
) -> Result<(), Error> {
    let mode = match params.mode.as_str() {
        "searchForNode" => InspectMode::SearchForNode,
        "searchForUAShadowDOM" => InspectMode::SearchForUaShadowDom,
        "none" => InspectMode::None,
        mode => {
            return Err(Error::invalid_params(format!(
                "unsupported inspect mode `{mode}`"
            )));
        }
    };
    state.set_inspect_mode(document.document(), mode, params.highlight_config.typed());
    route(state, document);
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HighlightNode {
    highlight_config: HighlightParams,
    node_id: Option<u64>,
    backend_node_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetInspectMode {
    mode: String,
    #[serde(default)]
    highlight_config: HighlightParams,
}

#[derive(Clone, Copy, Default, Deserialize)]
struct HighlightParams {
    #[serde(rename = "contentColor")]
    content: Option<Rgba>,
    #[serde(rename = "paddingColor")]
    padding: Option<Rgba>,
    #[serde(rename = "borderColor")]
    border: Option<Rgba>,
    #[serde(rename = "marginColor")]
    margin: Option<Rgba>,
}

impl HighlightParams {
    fn typed(self) -> HighlightConfig {
        let color = |rgba: Option<Rgba>| rgba.map_or(Color::TRANSPARENT, Rgba::color);
        HighlightConfig {
            content_color: color(self.content),
            padding_color: color(self.padding),
            border_color: color(self.border),
            margin_color: color(self.margin),
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
struct Rgba {
    r: u8,
    g: u8,
    b: u8,
    #[serde(default = "opaque")]
    a: f32,
}

const fn opaque() -> f32 {
    1.0
}

impl Rgba {
    fn color(self) -> Color {
        Color::from_rgb8(self.r, self.g, self.b).with_alpha(self.a.clamp(0.0, 1.0))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InspectNodeRequested {
    backend_node_id: u64,
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
