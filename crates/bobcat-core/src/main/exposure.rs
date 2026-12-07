//! Lynx exposure (曝光): which elements a page registered for exposure are on
//! screen, told to script as `uiappear`/`uidisappear` and as the records the
//! realm's Lynx layer builds the global `exposure`/`disexposure` lists from.
//!
//! Exposure is a Lynx-only extension (standards bucket 2). It lives here
//! rather than in `terminus`: each registered element is a target of one of
//! `terminus`'s W3C intersection observers, and this module turns what they
//! deliver into exposure changes.
//!
//! Rulings (user, 2026-10-11 unless dated; the margin fold is the architect's
//! decision of 2026-10-12):
//!
//! - **Geometry is the W3C primitive's, unchanged**: root the viewport, every clipping ancestor
//!   applied, visible at an intersection ratio of at least `exposure-area` — neither web-core's
//!   nearest scroll container nor native's per-ancestor rect tests. The primitive already clips
//!   through every ancestor, so `enable-exposure-ui-clip` is ignored.
//! - **Margins have their native meaning.** A ui margin and a positive screen margin grow the
//!   element through the target margin, a negative screen margin shrinks the screen through the
//!   root margin. The target margin is what lets a positive margin reach an element a scrollport
//!   cuts off, as native's per-rect tests do; a root margin dilates only the viewport, after every
//!   clip. Native's ui-margin switch is not read; a positive screen margin grows the element in
//!   both of its states.
//! - **`stopExposure`/`resumeExposure` are native's, for the elements the caller lists**
//!   (2026-10-16, 2026-10-20). Which elements are a card's is its realm's knowledge, so a switch
//!   names its elements and nothing here names a realm, a frame or a tree; one card's stop leaves
//!   the others running. web-core's switch only gates its global records.
//! - **There is no timer.** Changes go out in the page's intersection delivery entry: element
//!   events first, then record events, so the realm sends one `exposure` list and then one
//!   `disexposure` list, web-core's order. `lynx.setObserverFrameRate` has no rate to set.
//! - **One delivery is grouped by option set** in observer creation order, rather than in global
//!   arm order (2026-10-22).
//!
//! Deviations from web-core, the default (recorded as deviations): records
//! exist only for a non-empty `exposure-id`, as native's do; two elements
//! with one id are two records; teardown and a stop send a record and no
//! element event; the primitive's edge cases stand — a touching or zero-area
//! element is intersecting, which the user confirmed for an unshown pager
//! page (2026-10-13), and `visibility`/`opacity` hide nothing from it.
//!
//! An element is registered while some realm has filed the exposure record
//! listener on it; no attribute registers an element by itself. Every
//! attribute change re-arms it; the first update after an observe always
//! reports the element, so one whose visibility did not move queues nothing.
//! The freed-target hook runs inside an element's free, so no borrow of the
//! shared state is ever held across a `Document` call.

use std::cell::RefCell;
use std::collections::hash_map;
use std::rc::Rc;

use rustc_hash::FxHashMap;
use terminus::link::{
    IntersectionEventHandler, IntersectionMargin, IntersectionObserverEntry,
    IntersectionObserverId, IntersectionObserverInit, MarginLength, NodeId,
};

use super::tree::LynxDocument;

const EXPOSURE_ID: &str = "exposure-id";
const EXPOSURE_SCENE: &str = "exposure-scene";
const EXPOSURE_AREA: &str = "exposure-area";
const SCREEN_MARGINS: [&str; 4] = [
    "exposure-screen-margin-top",
    "exposure-screen-margin-right",
    "exposure-screen-margin-bottom",
    "exposure-screen-margin-left",
];
const UI_MARGINS: [&str; 4] = [
    "exposure-ui-margin-top",
    "exposure-ui-margin-right",
    "exposure-ui-margin-bottom",
    "exposure-ui-margin-left",
];

pub(crate) fn is_exposure_attribute(name: &str) -> bool {
    name.starts_with("exposure-")
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ExposureChange {
    pub(crate) node: NodeId,
    pub(crate) appeared: bool,
    pub(crate) exposure_id: Option<Rc<str>>,
    pub(crate) scene: Option<Rc<str>>,
    pub(crate) element_event: bool,
}

#[derive(Debug)]
struct Entry {
    options: Options,
    element_event: bool,
    exposure_id: Option<Rc<str>>,
    scene: Option<Rc<str>>,
    area: f64,
    exposed: bool,
    stopped: bool,
}

#[derive(Debug, Default)]
struct Shared {
    entries: FxHashMap<NodeId, Entry>,
    changes: Vec<ExposureChange>,
}

fn queue(changes: &mut Vec<ExposureChange>, change: ExposureChange) {
    if change.exposure_id.is_some() || change.element_event {
        changes.push(change);
    }
}

fn expose(changes: &mut Vec<ExposureChange>, node: NodeId, entry: &mut Entry, element_event: bool) {
    if entry.exposed {
        return;
    }
    entry.exposed = true;
    queue(changes, change(node, entry, true, element_event));
}

fn disexpose(
    changes: &mut Vec<ExposureChange>,
    node: NodeId,
    entry: &mut Entry,
    element_event: bool,
) -> bool {
    if !std::mem::take(&mut entry.exposed) {
        return false;
    }
    let before = changes.len();
    queue(changes, change(node, entry, false, element_event));
    changes.len() > before
}

fn change(node: NodeId, entry: &Entry, appeared: bool, element_event: bool) -> ExposureChange {
    ExposureChange {
        node,
        appeared,
        exposure_id: entry.exposure_id.clone(),
        scene: entry.scene.clone(),
        element_event,
    }
}

#[derive(Debug)]
struct ExposureHandler {
    shared: Rc<RefCell<Shared>>,
}

impl IntersectionEventHandler<()> for ExposureHandler {
    fn notify(
        &mut self,
        _document: &mut LynxDocument,
        _observer: IntersectionObserverId,
        entries: Vec<IntersectionObserverEntry>,
    ) {
        let mut shared = self.shared.borrow_mut();
        let Shared {
            entries: registered,
            changes,
        } = &mut *shared;
        for observed in entries {
            let node = observed.target;
            let Some(entry) = registered.get_mut(&node) else {
                continue;
            };
            if entry.stopped {
                continue;
            }
            let visible = observed.is_intersecting && observed.intersection_ratio >= entry.area;
            let element_event = entry.element_event;
            if visible {
                expose(changes, node, entry, element_event);
            } else {
                disexpose(changes, node, entry, element_event);
            }
        }
    }

    fn target_freed(&mut self, node: NodeId) {
        self.shared.borrow_mut().entries.remove(&node);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Length {
    Px(f32),
    Percent(f32),
}

fn parse_length(value: Option<&str>, viewport_width: f32) -> Length {
    let Some(value) = value.map(str::trim) else {
        return Length::Px(0.0);
    };
    let number = |text: &str| {
        text.trim()
            .parse::<f32>()
            .ok()
            .filter(|number| number.is_finite())
    };
    let length = if let Some(rpx) = value.strip_suffix("rpx") {
        number(rpx).map(|rpx| Length::Px(rpx * viewport_width / 750.0))
    } else if let Some(px) = value.strip_suffix("px") {
        number(px).map(Length::Px)
    } else if let Some(percent) = value.strip_suffix('%') {
        number(percent).map(Length::Percent)
    } else {
        number(value).map(Length::Px)
    };
    length.unwrap_or(Length::Px(0.0))
}

impl Length {
    fn is_zero(self) -> bool {
        match self {
            Self::Px(number) | Self::Percent(number) => number == 0.0,
        }
    }

    fn is_positive(self) -> bool {
        match self {
            Self::Px(number) | Self::Percent(number) => number > 0.0,
        }
    }

    fn plus(self, other: Self) -> Self {
        if self.is_zero() {
            return other;
        }
        if other.is_zero() {
            return self;
        }
        match (self, other) {
            (Self::Px(a), Self::Px(b)) => Self::Px(a + b),
            (Self::Percent(a), Self::Percent(b)) => Self::Percent(a + b),
            (Self::Px(px), Self::Percent(_)) | (Self::Percent(_), Self::Px(px)) => Self::Px(px),
        }
    }

    const fn margin(self) -> MarginLength {
        match self {
            Self::Px(px) => MarginLength::Px(px),
            Self::Percent(percent) => MarginLength::Percent(percent),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Margins {
    root: IntersectionMargin,
    target: IntersectionMargin,
}

fn fold_margins(screen: [Length; 4], ui: [Length; 4]) -> Margins {
    let mut root = [Length::Px(0.0); 4];
    let mut target = ui;
    for (side, length) in screen.into_iter().enumerate() {
        if length.is_positive() {
            let opposite = (side + 2) % 4;
            target[opposite] = target[opposite].plus(length);
        } else if !length.is_zero() {
            root[side] = length;
        }
    }
    let margin = |[top, right, bottom, left]: [Length; 4]| IntersectionMargin {
        top: top.margin(),
        right: right.margin(),
        bottom: bottom.margin(),
        left: left.margin(),
    };
    Margins {
        root: margin(root),
        target: margin(target),
    }
}

fn parse_area(value: Option<&str>) -> f64 {
    let ratio = parse_float(value.unwrap_or("0")) / 100.0;
    if ratio.is_nan() {
        0.0
    } else {
        ratio.clamp(0.0, 1.0)
    }
}

fn parse_float(text: &str) -> f64 {
    let text = text.trim_start();
    let bytes = text.as_bytes();
    let signed = matches!(bytes.first(), Some(b'+' | b'-'));
    let unsigned = &text[usize::from(signed)..];
    if unsigned.starts_with("Infinity") {
        return if bytes.first() == Some(&b'-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    let digits = |from: usize| {
        bytes[from..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count()
    };
    let mut end = usize::from(signed);
    let integer = digits(end);
    end += integer;
    let mut fraction = 0;
    if bytes.get(end) == Some(&b'.') {
        fraction = digits(end + 1);
        if integer + fraction > 0 {
            end += 1 + fraction;
        }
    }
    if integer + fraction == 0 {
        return f64::NAN;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let mut exponent = end + 1;
        if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
            exponent += 1;
        }
        let exponent_digits = digits(exponent);
        if exponent_digits > 0 {
            end = exponent + exponent_digits;
        }
    }
    text[..end].parse().unwrap_or(f64::NAN)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Options {
    margins: [(bool, u32); 8],
    area: u64,
}

impl Options {
    fn new(margins: &Margins, area: f64) -> Self {
        let side = |length: MarginLength| match length {
            MarginLength::Px(px) => (false, (px + 0.0).to_bits()),
            MarginLength::Percent(percent) => (true, (percent + 0.0).to_bits()),
        };
        let sides = |margin: &IntersectionMargin| {
            [margin.top, margin.right, margin.bottom, margin.left].map(side)
        };
        let [root, target] = [sides(&margins.root), sides(&margins.target)];
        let mut all = [(false, 0); 8];
        all[..4].copy_from_slice(&root);
        all[4..].copy_from_slice(&target);
        Self {
            margins: all,
            area: (area + 0.0).to_bits(),
        }
    }
}

struct Attributes {
    exposure_id: Option<Rc<str>>,
    scene: Option<Rc<str>>,
    area: f64,
    margins: Margins,
}

impl Attributes {
    fn read(document: &LynxDocument, node: NodeId) -> Self {
        let element = document
            .get(node)
            .expect("an element is registered for exposure only while it is live");
        let width = document.viewport_size().width;
        let length = |name: &str| parse_length(element.attribute(name).as_deref(), width);
        Self {
            exposure_id: element
                .attribute(EXPOSURE_ID)
                .filter(|id| !id.is_empty())
                .map(|id| Rc::from(&*id)),
            scene: element
                .attribute(EXPOSURE_SCENE)
                .filter(|scene| !scene.is_empty())
                .map(|scene| Rc::from(&*scene)),
            area: parse_area(element.attribute(EXPOSURE_AREA).as_deref()),
            margins: fold_margins(SCREEN_MARGINS.map(length), UI_MARGINS.map(length)),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Exposure {
    shared: Rc<RefCell<Shared>>,
    observers: FxHashMap<Options, IntersectionObserverId>,
}

impl Exposure {
    pub(crate) fn new() -> Self {
        Self {
            shared: Rc::default(),
            observers: FxHashMap::default(),
        }
    }

    pub(crate) fn attribute_changed(&mut self, document: &mut LynxDocument, node: NodeId) {
        let element_event = self
            .shared
            .borrow()
            .entries
            .get(&node)
            .map(|entry| entry.element_event);
        if let Some(element_event) = element_event {
            let attributes = Attributes::read(document, node);
            self.arm(document, node, attributes, element_event);
        }
    }

    pub(crate) fn set_registered(
        &mut self,
        document: &mut LynxDocument,
        node: NodeId,
        registered: bool,
        element_event: bool,
    ) {
        if !registered {
            self.teardown(document, node);
            return;
        }
        if let Some(entry) = self.shared.borrow_mut().entries.get_mut(&node) {
            entry.element_event = element_event;
            return;
        }
        let attributes = Attributes::read(document, node);
        self.arm(document, node, attributes, element_event);
    }

    fn arm(
        &mut self,
        document: &mut LynxDocument,
        node: NodeId,
        attributes: Attributes,
        element_event: bool,
    ) {
        let Attributes {
            exposure_id,
            scene,
            area,
            margins,
        } = attributes;
        let options = Options::new(&margins, area);
        let previous = {
            let mut shared = self.shared.borrow_mut();
            let Shared { entries, changes } = &mut *shared;
            let (entry, previous) = match entries.entry(node) {
                hash_map::Entry::Occupied(registered) => {
                    let entry = registered.into_mut();
                    let previous = entry.options;
                    (entry, Some(previous))
                }
                hash_map::Entry::Vacant(vacant) => (
                    vacant.insert(Entry {
                        options,
                        element_event,
                        exposure_id: None,
                        scene: None,
                        area: 0.0,
                        exposed: false,
                        stopped: false,
                    }),
                    None,
                ),
            };
            if entry.exposure_id != exposure_id {
                disexpose(changes, node, entry, false);
            }
            entry.options = options;
            entry.element_event = element_event;
            entry.exposure_id = exposure_id;
            entry.scene = scene;
            entry.area = area;
            previous
        };
        if let Some(previous) = previous {
            document.forget_intersection_target(self.observers[&previous], node);
        }
        let shared = &self.shared;
        let observer = *self.observers.entry(options).or_insert_with(|| {
            document.create_intersection_observer(
                Box::new(ExposureHandler {
                    shared: Rc::clone(shared),
                }),
                IntersectionObserverInit {
                    root: None,
                    root_margin: margins.root,
                    target_margin: margins.target,
                    thresholds: vec![area],
                },
            )
        });
        document.observe_intersection(observer, node);
    }

    fn teardown(&mut self, document: &mut LynxDocument, node: NodeId) {
        let options = {
            let mut shared = self.shared.borrow_mut();
            let Shared { entries, changes } = &mut *shared;
            let Some(mut entry) = entries.remove(&node) else {
                return;
            };
            disexpose(changes, node, &mut entry, false);
            entry.options
        };
        document.forget_intersection_target(self.observers[&options], node);
    }

    pub(crate) fn switch(
        &mut self,
        document: &mut LynxDocument,
        on: bool,
        send_event: bool,
        nodes: &[NodeId],
    ) -> usize {
        if !on {
            let mut shared = self.shared.borrow_mut();
            let Shared { entries, changes } = &mut *shared;
            let mut queued = 0;
            for &node in nodes {
                let Some(entry) = entries.get_mut(&node) else {
                    continue;
                };
                entry.stopped = true;
                if send_event && disexpose(changes, node, entry, false) {
                    queued += 1;
                }
            }
            return queued;
        }
        for &node in nodes {
            let element_event = match self.shared.borrow_mut().entries.get_mut(&node) {
                Some(entry) if entry.stopped => {
                    entry.stopped = false;
                    entry.element_event
                }
                _ => continue,
            };
            let attributes = Attributes::read(document, node);
            self.arm(document, node, attributes, element_event);
        }
        0
    }

    pub(crate) fn take_changes(&self) -> Vec<ExposureChange> {
        std::mem::take(&mut self.shared.borrow_mut().changes)
    }

    pub(crate) fn has_changes(&self) -> bool {
        !self.shared.borrow().changes.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn observer_of(&self, node: NodeId) -> Option<IntersectionObserverId> {
        let options = self.shared.borrow().entries.get(&node)?.options;
        self.observers.get(&options).copied()
    }

    #[cfg(test)]
    fn is_registered(&self, node: NodeId) -> bool {
        self.shared.borrow().entries.contains_key(&node)
    }

    #[cfg(test)]
    fn is_exposed(&self, node: NodeId) -> bool {
        self.shared
            .borrow()
            .entries
            .get(&node)
            .is_some_and(|entry| entry.exposed)
    }

    #[cfg(test)]
    fn is_stopped(&self, node: NodeId) -> bool {
        self.shared
            .borrow()
            .entries
            .get(&node)
            .is_some_and(|entry| entry.stopped)
    }
}

#[cfg(test)]
#[path = "exposure_tests.rs"]
mod tests;
