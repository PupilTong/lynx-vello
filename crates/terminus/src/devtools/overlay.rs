//! The `Overlay` domain: the node highlight, which the document's next commit
//! draws, and inspect mode, which takes the pointer events named in
//! `INSPECT_EVENTS` while it is on.
//!
//! Showing and hiding the highlight read no agent state, so they are free
//! functions over a document. The agent holds the inspect configuration; the
//! embedder may have no document yet while its page boots, and a mode change
//! must still take effect then, so the agent's methods take the document as
//! an `Option`. Which events reach `input_event` is the embedder's routing;
//! the agent only says whether it took one and what to tell the frontend.

use super::Error;
use crate::paint::highlight::NodeHighlight;
use crate::peniko::Color;
use crate::tree::document::{Document, NodeId};

pub const INSPECT_EVENTS: [&str; 3] = ["pointerdown", "pointermove", "pointerup"];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HighlightConfig {
    pub content_color: Color,
    pub padding_color: Color,
    pub border_color: Color,
    pub margin_color: Color,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectMode {
    SearchForNode,
    SearchForUaShadowDom,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    InspectNodeRequested { backend_node_id: NodeId },
}

#[derive(Debug, Default)]
pub struct OverlayAgent {
    inspect: Option<HighlightConfig>,
}

impl Default for HighlightConfig {
    fn default() -> Self {
        Self {
            content_color: Color::TRANSPARENT,
            padding_color: Color::TRANSPARENT,
            border_color: Color::TRANSPARENT,
            margin_color: Color::TRANSPARENT,
        }
    }
}

impl HighlightConfig {
    const fn highlight(self, node: NodeId) -> NodeHighlight {
        NodeHighlight {
            node,
            content: self.content_color,
            padding: self.padding_color,
            border: self.border_color,
            margin: self.margin_color,
        }
    }
}

impl OverlayAgent {
    pub fn disable<T>(&mut self, document: Option<&mut Document<T>>) {
        self.inspect = None;
        if let Some(document) = document {
            hide_highlight(document);
        }
    }

    pub fn set_inspect_mode<T>(
        &mut self,
        document: Option<&mut Document<T>>,
        mode: InspectMode,
        config: HighlightConfig,
    ) {
        let inspect = match mode {
            InspectMode::SearchForNode | InspectMode::SearchForUaShadowDom => Some(config),
            InspectMode::None => None,
        };
        if inspect.is_none()
            && self.inspect.is_some()
            && let Some(document) = document
        {
            hide_highlight(document);
        }
        self.inspect = inspect;
    }

    #[must_use]
    pub const fn is_inspecting(&self) -> bool {
        self.inspect.is_some()
    }

    #[must_use]
    pub fn input_event<T>(
        &self,
        document: Option<&mut Document<T>>,
        target: NodeId,
        name: &str,
    ) -> (bool, Option<Event>) {
        let Some(config) = self.inspect else {
            return (false, None);
        };
        match name {
            "pointerdown" | "pointermove" => {
                if let Some(document) = document {
                    document.set_node_highlight(Some(config.highlight(target)));
                }
                (true, None)
            }
            "pointerup" => (
                true,
                Some(Event::InspectNodeRequested {
                    backend_node_id: target,
                }),
            ),
            _ => (true, None),
        }
    }
}

pub fn hide_highlight<T>(document: &mut Document<T>) {
    document.set_node_highlight(None);
}

pub fn highlight_node<T>(
    document: &mut Document<T>,
    node: NodeId,
    config: HighlightConfig,
) -> Result<(), Error> {
    if document.get(node).is_none() {
        return Err(Error::NodeNotFound);
    }
    document.set_node_highlight(Some(config.highlight(node)));
    Ok(())
}
