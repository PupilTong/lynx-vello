//! Main-thread Lynx page policy: the `page` root tag, the UA cascade
//! defaults, the components the engine defines, and view metrics. Everything
//! else the runtime does goes straight to [`terminus::link::Document`].
//!
//! Element identity is the DOM [`NodeId`], which is also the element's Lynx
//! `unique_id`: one number, issued by the DOM, never reissued after the
//! element is freed. Script therefore cannot name a stranger by holding an id
//! too long, only something that no longer exists.
//!
//! Each tag owns its UA rules and tests. Numeric text and list attributes
//! flow through `attr()` and boolean flags use attribute selectors, so only a
//! tag that needs resources, a shadow tree, events or UI methods gets a
//! component.
//!
//! HTML's `<dialog>` and the `popover` attribute are `terminus`'s: they are
//! W3C features, and web-core runs in a browser, where a card that writes
//! them gets the browser's elements (web-elements' overlay carries a
//! `<dialog>` in its shadow tree, and so does this engine's). Native Lynx has
//! neither, and no top layer. A dialog method's `InvalidStateError` is
//! answered as native's status 7, `INVALID_STATE_ERROR`, where web-core
//! reports every throwing method as 4; native's code is a ruled deviation
//! (`docs/tracking/deviations.md`). `close(returnValue)` drops its value,
//! since `returnValue` has no reader in Lynx JS.
//!
//! [`NodeId`]: terminus::link::NodeId

pub(crate) mod accessibility;
mod base_methods;
mod blur_view;
#[cfg(test)]
#[path = "dialog_tests.rs"]
mod dialog_tests;
mod frame;
mod image;
mod image_sources;
mod list;
mod lynx_svg;
mod markdown;
mod overlay;
#[cfg(test)]
#[path = "popover_tests.rs"]
mod popover_tests;
pub(crate) mod raw_text;
pub(crate) mod refresh_view;
mod scroll_container;
mod scroll_coordinator;
pub(crate) mod swiper;
mod tag_map;
#[cfg(test)]
pub(super) mod test_support;
mod text;
pub(crate) mod text_field;
mod touch_count;
mod ua_sheet;
mod video;
mod viewpager;
#[cfg(test)]
mod web_text_replication;

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Mutex;

use smallvec::SmallVec;
use terminus::link::event::QueuedEventSink;
use terminus::link::{Document, NodeId, UserAgentStylesheet};

pub(crate) use self::base_methods::invoke_ui_method;
pub(crate) use self::frame::{MAX_FRAME_DEPTH, frame_depth, nested_page, reset_frame};
pub(crate) use self::image_sources::{
    ImageOutcome, ImageSources, START_PLAY_EVENT, apply_image_events,
};
pub(crate) use self::list::{insert_placeholders, is_empty_placeholder};
pub(crate) use self::lynx_svg::is_svg;
pub(crate) use self::scroll_container::relevance_span;
pub(crate) use self::swiper::Autoplays;
pub use self::tag_map::document_tag;
pub(crate) use self::tag_map::lynx_tag;
pub(crate) use self::text::{SelectionReports, is_text, report_selection_changes};
pub(crate) use self::text_field::focus_delegate;
pub use self::ua_sheet::PageConfig;
pub(crate) use self::video::{Videos, apply_reports as apply_video_reports};
pub(crate) use crate::view::{DeviceSize, Viewport};

pub(crate) fn layout_change_target(document: &LynxDocument, element: NodeId) -> NodeId {
    overlay::dialog_of(document, element).unwrap_or(element)
}

pub(crate) type LynxDocument = Document<()>;

pub(crate) const PAGE_TAG: &str = "page";

pub(super) const SLOT_CHANGE: &str = "slotchange";

pub(crate) const SELECTION_CHANGE: &str = "selectionchange";

#[must_use]
pub(crate) fn new_document(
    viewport: Viewport,
    device: DeviceSize,
    config: PageConfig,
    events: ComponentEvents,
    autoplays: Autoplays,
    images: ImageSources,
    videos: Videos,
) -> LynxDocument {
    let device = terminus::link::Size2D::new(device.width, device.height);
    let mut document = Document::new(viewport.device(device), PAGE_TAG, ());
    document.set_queued_event_sink(Rc::new(events.clone()));
    blur_view::define(&mut document);
    image::define(&mut document, events.clone(), images.clone());
    lynx_svg::define(&mut document, events.clone(), images);
    video::define(&mut document, events.clone(), videos);
    swiper::define(&mut document, autoplays, events.clone());
    refresh_view::define(&mut document, events.clone());
    viewpager::define(&mut document, events.clone());
    scroll_container::define(&mut document, events.clone());
    list::define(&mut document, events.clone());
    scroll_coordinator::define(&mut document);
    text::define(&mut document);
    markdown::define(&mut document, events.clone());
    document.define_html_elements();
    text_field::define(&mut document, events.clone());
    overlay::define(&mut document, events.clone());
    frame::define(&mut document, events);
    document.add_user_agent_stylesheet(&ua_stylesheet(config));
    document
}

fn ua_stylesheet(config: PageConfig) -> UserAgentStylesheet {
    static PARSED: Mutex<Vec<(PageConfig, UserAgentStylesheet)>> = Mutex::new(Vec::new());
    let mut parsed = PARSED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, sheet)) = parsed.iter().find(|(known, _)| *known == config) {
        return sheet.clone();
    }
    let sheet = UserAgentStylesheet::parse(&ua_sheet::ua_stylesheet(config));
    parsed.push((config, sheet.clone()));
    sheet
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct InvalidParams;

pub(super) fn is_truthy(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

pub(super) fn element_child(document: &LynxDocument, parent: NodeId, index: f64) -> Option<NodeId> {
    if index < 0.0 {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a non-negative integer; one past any child count saturates and names none"
    )]
    let index = index as usize;
    element_children(document, parent).nth(index)
}

pub(super) fn element_children(
    document: &LynxDocument,
    parent: NodeId,
) -> impl DoubleEndedIterator<Item = NodeId> + '_ {
    document
        .get(parent)
        .into_iter()
        .flat_map(|node| node.child_ids().iter().copied())
        .filter(|child| {
            document
                .get(*child)
                .is_some_and(terminus::link::Node::is_element)
        })
}

pub(super) fn element_child_index(
    document: &LynxDocument,
    parent: NodeId,
    node: NodeId,
) -> Option<usize> {
    let mut child = node;
    loop {
        let up = document.get(child)?.parent_id()?;
        if up == parent {
            break;
        }
        child = up;
    }
    element_children(document, parent).position(|element| element == child)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ComponentEvent {
    Image(ImageOutcome),
    Plain {
        node: NodeId,
        name: &'static str,
    },
    Scroll {
        node: NodeId,
        name: &'static str,
        delta: terminus::link::Vector2D<f32>,
    },
    Detailed {
        node: NodeId,
        name: &'static str,
        detail: ComponentDetail,
    },
    Frame {
        node: NodeId,
        connected: bool,
    },
    TextLayout {
        node: NodeId,
        lines: Vec<terminus::link::TextLineReport>,
        width: f32,
        height: f32,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ComponentDetail {
    Id {
        id: Option<String>,
    },
    UrlContent {
        url: String,
        content: String,
        content_id: Option<String>,
    },
    Url {
        url: String,
        content_id: Option<String>,
    },
    Value {
        value: String,
    },
    Input {
        value: String,
        selection: Range<u32>,
        is_composing: bool,
    },
    Selection {
        selection: Range<u32>,
    },
    Error {
        code: i32,
        message: String,
    },
    TextSelection {
        range: Option<Range<u32>>,
        forward: bool,
    },
    Fields(SmallVec<[(&'static str, Field); 4]>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Field {
    Number(f64),
    Bool(bool),
}

#[derive(Clone, Default)]
pub(crate) struct ComponentEvents(Rc<RefCell<Vec<ComponentEvent>>>);

impl ComponentEvents {
    pub(crate) fn queue_image(&self, outcomes: impl IntoIterator<Item = ImageOutcome>) {
        self.0
            .borrow_mut()
            .extend(outcomes.into_iter().map(ComponentEvent::Image));
    }

    pub(crate) fn extend(&self, events: impl IntoIterator<Item = ComponentEvent>) {
        self.0.borrow_mut().extend(events);
    }

    pub(crate) fn extend_images(&self, outcomes: Vec<ImageOutcome>) {
        self.0
            .borrow_mut()
            .extend(outcomes.into_iter().map(ComponentEvent::Image));
    }

    pub(crate) fn queue(&self, node: NodeId, name: &'static str) {
        self.0
            .borrow_mut()
            .push(ComponentEvent::Plain { node, name });
    }

    pub(crate) fn queue_scroll(
        &self,
        node: NodeId,
        name: &'static str,
        delta: terminus::link::Vector2D<f32>,
    ) {
        self.0
            .borrow_mut()
            .push(ComponentEvent::Scroll { node, name, delta });
    }

    pub(crate) fn queue_detailed(&self, node: NodeId, name: &'static str, detail: ComponentDetail) {
        self.0
            .borrow_mut()
            .push(ComponentEvent::Detailed { node, name, detail });
    }

    pub(crate) fn queue_text_layout(
        &self,
        node: NodeId,
        lines: Vec<terminus::link::TextLineReport>,
        width: f32,
        height: f32,
    ) {
        self.0.borrow_mut().push(ComponentEvent::TextLayout {
            node,
            lines,
            width,
            height,
        });
    }

    pub(crate) fn queue_frame(&self, node: NodeId, connected: bool) {
        self.0
            .borrow_mut()
            .push(ComponentEvent::Frame { node, connected });
    }

    pub(crate) fn take(&self) -> Vec<ComponentEvent> {
        std::mem::take(&mut *self.0.borrow_mut())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }
}

impl QueuedEventSink for ComponentEvents {
    fn queue(&self, target: NodeId, name: &'static str) {
        ComponentEvents::queue(self, target, name);
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::document;

    #[test]
    fn a_layout_pass_sizes_the_page_to_the_viewport() {
        let mut document = document();
        let page = document.document_element().id();
        document.layout();
        let layout = document
            .rounded_layout(page)
            .expect("the page is laid out after the pass");
        assert!((layout.size.width - 393.0).abs() < f32::EPSILON);
        assert!((layout.size.height - 727.0).abs() < f32::EPSILON);
    }

    #[test]
    fn the_media_device_is_the_device_size_the_embedder_passes() {
        let mut document = super::new_document(
            super::Viewport::new(393.0, 727.0).with_device_pixel_ratio(3.0),
            super::DeviceSize::new(430.0, 932.0),
            super::PageConfig::default(),
            super::ComponentEvents::default(),
            super::Autoplays::default(),
            super::ImageSources::default(),
            super::Videos::default(),
        );
        document.add_stylesheet(
            "@media (device-width: 430px) and (device-height: 932px) { .probe { width: 42px } }",
            terminus::link::StylesheetOrigin::Author,
        );
        let page = document.document_element().id();
        let probe = document.create_element("view", ());
        document.set_classes(probe, "probe");
        document.append_child(page, probe);
        document.layout();
        let layout = document
            .rounded_layout(probe)
            .expect("the probe is laid out");
        assert!((layout.size.width - 42.0).abs() < f32::EPSILON);
    }
}
