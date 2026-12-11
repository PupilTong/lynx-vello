//! The main-thread realms' binding of `terminus`'s W3C intersection
//! observers: a page or `frame` card realm creates observers through three
//! `bobcat-internal:host` members (`createIntersectionObserver`,
//! `observeIntersection`, `dropIntersectionObserver`) and hears what they
//! report as one `__BobcatIntersections` call per delivery.
//!
//! The binding knows nothing of Lynx. The root, the root margin and the
//! thresholds reach the primitive as the realm gave them, and every entry
//! crosses with all of its numbers. What `lynx.createIntersectionObserver`
//! adds over it — web-core's threshold normalization, `initialRatio`, its
//! notify rule and its payload — is `bobcat:intersection-observer`'s, in the
//! realm, as web-core's service sits over the browser's observer.
//!
//! The handler cannot call the realm from inside the primitive's notify
//! loop, which holds the document and has no access to the realm: it queues
//! each delivery, and the intersection delivery entry hands the queue to the
//! realms after the loop.
//!
//! An observer belongs to the realm that created it, under that realm's
//! `ListenerKey`: no other realm observes through it or drops it, and a realm
//! that goes drops all of its own. Every argument the primitive asserts on is
//! checked here first and refused with an error the realm throws, so no
//! script reaches a `terminus` panic.
//!
//! The target margin stays zero; Lynx exposure is its one user.

use std::cell::RefCell;
use std::rc::Rc;

use rustc_hash::FxHashMap;
use terminus::link::event::ListenerKey;
use terminus::link::{
    IntersectionEventHandler, IntersectionMargin, IntersectionObserverEntry,
    IntersectionObserverId, IntersectionObserverInit, MarginLength, NodeId,
};

use super::runtime::{packed_node_id, validate_live_element};
use super::tree::LynxDocument;

const ENTRY_FIELDS: usize = 16;

const MARGIN_FIELDS: usize = 8;

type Queue = Rc<RefCell<Vec<(IntersectionObserverId, Vec<IntersectionObserverEntry>)>>>;

#[derive(Debug)]
struct RealmHandler {
    queue: Queue,
}

impl IntersectionEventHandler<()> for RealmHandler {
    fn notify(
        &mut self,
        _document: &mut LynxDocument,
        observer: IntersectionObserverId,
        entries: Vec<IntersectionObserverEntry>,
    ) {
        self.queue.borrow_mut().push((observer, entries));
    }
}

#[derive(Debug, Default)]
pub(crate) struct RealmIntersections {
    observers: FxHashMap<u32, (IntersectionObserverId, ListenerKey)>,
    queue: Queue,
}

impl RealmIntersections {
    pub(crate) fn create(
        &mut self,
        function: &str,
        document: &mut LynxDocument,
        realm: ListenerKey,
        root: Option<NodeId>,
        root_margin: IntersectionMargin,
        thresholds: Vec<f64>,
    ) -> Result<u32, String> {
        if let Some(threshold) = thresholds
            .iter()
            .find(|threshold| !(0.0..=1.0).contains(*threshold))
        {
            return Err(format!(
                "{function} takes thresholds from 0 to 1, not {threshold}"
            ));
        }
        if let Some(root) = root {
            validate_live_element(document, function, root)?;
        }
        let observer = document.create_intersection_observer(
            Box::new(RealmHandler {
                queue: Rc::clone(&self.queue),
            }),
            IntersectionObserverInit {
                root,
                root_margin,
                target_margin: IntersectionMargin::ZERO,
                thresholds,
            },
        );
        self.observers.insert(observer.get(), (observer, realm));
        Ok(observer.get())
    }

    fn owned(
        &self,
        function: &str,
        realm: ListenerKey,
        observer: u32,
    ) -> Result<IntersectionObserverId, String> {
        match self.observers.get(&observer) {
            Some(&(id, owner)) if owner == realm => Ok(id),
            Some(_) => Err(format!(
                "{function}: intersection observer {observer} is another realm's"
            )),
            None => Err(format!(
                "{function}: {observer} names no intersection observer"
            )),
        }
    }

    pub(crate) fn observe(
        &self,
        function: &str,
        document: &mut LynxDocument,
        realm: ListenerKey,
        observer: u32,
        target: NodeId,
    ) -> Result<(), String> {
        let observer = self.owned(function, realm, observer)?;
        validate_live_element(document, function, target)?;
        document.observe_intersection(observer, target);
        Ok(())
    }

    pub(crate) fn drop_observer(
        &mut self,
        function: &str,
        document: &mut LynxDocument,
        realm: ListenerKey,
        observer: u32,
    ) -> Result<(), String> {
        let id = self.owned(function, realm, observer)?;
        self.observers.remove(&observer);
        document.drop_intersection_observer(id);
        Ok(())
    }

    pub(crate) fn forget_realm(&mut self, document: &mut LynxDocument, realm: ListenerKey) {
        self.observers.retain(|_, &mut (observer, owner)| {
            if owner != realm {
                return true;
            }
            document.drop_intersection_observer(observer);
            false
        });
    }

    pub(crate) fn owner(&self, observer: u32) -> Option<ListenerKey> {
        self.observers.get(&observer).map(|&(_, owner)| owner)
    }

    pub(crate) fn take_deliveries(&self) -> Vec<(u32, Vec<IntersectionObserverEntry>)> {
        std::mem::take(&mut *self.queue.borrow_mut())
            .into_iter()
            .map(|(observer, entries)| (observer.get(), entries))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.observers.is_empty()
    }
}

pub(crate) fn numbers(bytes: &[u8]) -> Option<Vec<f64>> {
    let (chunks, remainder) = bytes.as_chunks::<8>();
    remainder.is_empty().then(|| {
        chunks
            .iter()
            .map(|chunk| f64::from_ne_bytes(*chunk))
            .collect()
    })
}

pub(crate) fn root_margin(function: &str, bytes: &[u8]) -> Result<IntersectionMargin, String> {
    let malformed = || {
        format!(
            "{function} expects its margins as an ArrayBuffer of {MARGIN_FIELDS} numbers, a \
             length and a unit for each of top, right, bottom and left"
        )
    };
    let fields = numbers(bytes)
        .filter(|fields| fields.len() == MARGIN_FIELDS)
        .ok_or_else(malformed)?;
    let side = |index: usize| {
        let (length, unit) = (fields[index * 2], fields[index * 2 + 1]);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a margin is an f32 length, and one that is not finite as an f32 is refused"
        )]
        let length = length as f32;
        if !length.is_finite() {
            return Err(format!("{function} takes finite margins, not {length}"));
        }
        match unit {
            0.0 => Ok(MarginLength::Px(length)),
            1.0 => Ok(MarginLength::Percent(length)),
            _ => Err(format!(
                "{function} takes the margin units 0 (px) and 1 (%), not {unit}"
            )),
        }
    };
    Ok(IntersectionMargin {
        top: side(0)?,
        right: side(1)?,
        bottom: side(2)?,
        left: side(3)?,
    })
}

pub(crate) fn thresholds(function: &str, bytes: &[u8]) -> Result<Vec<f64>, String> {
    numbers(bytes).ok_or_else(|| {
        format!("{function} expects its thresholds as an ArrayBuffer of 8-byte numbers")
    })
}

pub(crate) fn encode_entries(entries: &[IntersectionObserverEntry]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(entries.len() * ENTRY_FIELDS * 8);
    for entry in entries {
        let head = [
            packed_node_id(entry.target),
            f64::from(u8::from(entry.is_intersecting)),
            entry.intersection_ratio,
            entry.time,
        ];
        let rects = [
            entry.root_bounds,
            entry.bounding_client_rect,
            entry.intersection_rect,
        ]
        .into_iter()
        .flat_map(|rect| {
            [
                rect.origin.x,
                rect.origin.y,
                rect.size.width,
                rect.size.height,
            ]
            .map(f64::from)
        });
        for field in head.into_iter().chain(rects) {
            bytes.extend_from_slice(&field.to_ne_bytes());
        }
    }
    bytes
}

#[cfg(test)]
#[path = "intersection_tests.rs"]
mod tests;
