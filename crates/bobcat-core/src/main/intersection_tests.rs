//! The realm binding over a real document: what it refuses rather than let a
//! script reach a `terminus` assertion, which realm each observer answers
//! to, and the numbers a delivery hands the realm.
//!
//! Each delivery here plays the page's part by hand: one render, update and
//! notify loop followed by the drain stands for an entry's epilogue and the
//! delivery entry it posts.

#![allow(
    clippy::float_cmp,
    reason = "authored pixel sizes and ratios are exact"
)]

use terminus::link::event::ListenerKey;
use terminus::link::{IntersectionMargin, IntersectionObserverEntry, MarginLength, NodeId};

use super::{ENTRY_FIELDS, RealmIntersections, encode_entries, root_margin, thresholds};
use crate::main::runtime::packed_node_id;
use crate::main::tree::LynxDocument;
use crate::main::tree::test_support::{child, document as fresh_document};

const PAGE: ListenerKey = ListenerKey(0);
const CARD: ListenerKey = ListenerKey(1);
const NAME: &str = "intersection";

fn create(
    intersections: &mut RealmIntersections,
    document: &mut LynxDocument,
    realm: ListenerKey,
) -> u32 {
    intersections
        .create(
            NAME,
            document,
            realm,
            None,
            IntersectionMargin::ZERO,
            vec![0.0],
        )
        .expect("a valid observer")
}

fn target(document: &mut LynxDocument) -> NodeId {
    child(
        document,
        "view",
        "position:absolute;left:10px;top:20px;width:100px;height:80px",
    )
}

fn freed(document: &mut LynxDocument) -> NodeId {
    let element = document.create_element("view", ());
    document.drop_element(element);
    element
}

fn deliver(
    intersections: &RealmIntersections,
    document: &mut LynxDocument,
) -> Vec<(u32, Vec<IntersectionObserverEntry>)> {
    document.render();
    document.update_intersection_observations(0.0);
    document.notify_intersection_observers();
    intersections.take_deliveries()
}

fn bytes(numbers: &[f64]) -> Vec<u8> {
    numbers
        .iter()
        .flat_map(|number| number.to_ne_bytes())
        .collect()
}

fn numbers(bytes: &[u8]) -> Vec<f64> {
    let (chunks, rest) = bytes.as_chunks::<8>();
    assert_eq!(rest, &[] as &[u8]);
    chunks
        .iter()
        .map(|chunk| f64::from_ne_bytes(*chunk))
        .collect()
}

#[test]
fn thresholds_outside_zero_to_one_are_refused() {
    let mut document = fresh_document();
    let mut intersections = RealmIntersections::default();
    for threshold in [-0.1, 1.5, f64::NAN, f64::INFINITY] {
        let error = intersections
            .create(
                NAME,
                &mut document,
                PAGE,
                None,
                IntersectionMargin::ZERO,
                vec![0.5, threshold],
            )
            .unwrap_err();
        assert!(error.contains("thresholds from 0 to 1"), "{error}");
    }
    assert!(intersections.is_empty());
}

#[test]
fn a_root_that_is_no_live_element_is_refused() {
    let mut document = fresh_document();
    let mut intersections = RealmIntersections::default();
    let gone = freed(&mut document);
    let document_node = document.root_node().id();
    for (root, reason) in [
        (gone, "stale element id"),
        (document_node, "requires a live element id"),
    ] {
        let error = intersections
            .create(
                NAME,
                &mut document,
                PAGE,
                Some(root),
                IntersectionMargin::ZERO,
                Vec::new(),
            )
            .unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
    assert!(intersections.is_empty());
}

#[test]
fn a_target_that_is_no_live_element_is_refused() {
    let mut document = fresh_document();
    let mut intersections = RealmIntersections::default();
    let observer = create(&mut intersections, &mut document, PAGE);
    let gone = freed(&mut document);
    let document_node = document.root_node().id();
    for (node, reason) in [
        (gone, "stale element id"),
        (document_node, "requires a live element id"),
    ] {
        let error = intersections
            .observe(NAME, &mut document, PAGE, observer, node)
            .unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
}

#[test]
fn an_observer_never_created_or_already_dropped_is_refused() {
    let mut document = fresh_document();
    let mut intersections = RealmIntersections::default();
    let node = target(&mut document);
    let observer = create(&mut intersections, &mut document, PAGE);
    intersections
        .drop_observer(NAME, &mut document, PAGE, observer)
        .unwrap();
    for unknown in [observer, observer + 100] {
        let error = intersections
            .observe(NAME, &mut document, PAGE, unknown, node)
            .unwrap_err();
        assert!(error.contains("names no intersection observer"), "{error}");
        let error = intersections
            .drop_observer(NAME, &mut document, PAGE, unknown)
            .unwrap_err();
        assert!(error.contains("names no intersection observer"), "{error}");
    }
}

#[test]
fn another_realms_observer_is_refused() {
    let mut document = fresh_document();
    let mut intersections = RealmIntersections::default();
    let node = target(&mut document);
    let observer = create(&mut intersections, &mut document, PAGE);
    let error = intersections
        .observe(NAME, &mut document, CARD, observer, node)
        .unwrap_err();
    assert!(error.contains("another realm's"), "{error}");
    let error = intersections
        .drop_observer(NAME, &mut document, CARD, observer)
        .unwrap_err();
    assert!(error.contains("another realm's"), "{error}");
    intersections
        .observe(NAME, &mut document, PAGE, observer, node)
        .expect("still the page's");
    assert_eq!(intersections.owner(observer), Some(PAGE));
}

#[test]
fn forgetting_a_realm_drops_its_observers_and_what_they_would_report() {
    let mut document = fresh_document();
    let mut intersections = RealmIntersections::default();
    let node = target(&mut document);
    let page = create(&mut intersections, &mut document, PAGE);
    let card = create(&mut intersections, &mut document, CARD);
    let other = create(&mut intersections, &mut document, CARD);
    for (realm, observer) in [(PAGE, page), (CARD, card), (CARD, other)] {
        intersections
            .observe(NAME, &mut document, realm, observer, node)
            .unwrap();
    }
    intersections.forget_realm(&mut document, CARD);
    assert_eq!(intersections.owner(card), None);
    assert_eq!(intersections.owner(other), None);
    assert_eq!(intersections.owner(page), Some(PAGE));
    let error = intersections
        .observe(NAME, &mut document, CARD, card, node)
        .unwrap_err();
    assert!(error.contains("names no intersection observer"), "{error}");
    let delivered: Vec<u32> = deliver(&intersections, &mut document)
        .into_iter()
        .map(|(observer, _)| observer)
        .collect();
    assert_eq!(delivered, [page]);
    intersections.forget_realm(&mut document, PAGE);
    assert!(intersections.is_empty());
}

#[test]
fn a_delivery_carries_sixteen_numbers_per_entry() {
    let mut document = fresh_document();
    let mut intersections = RealmIntersections::default();
    let node = target(&mut document);
    let observer = create(&mut intersections, &mut document, PAGE);
    intersections
        .observe(NAME, &mut document, PAGE, observer, node)
        .unwrap();
    let deliveries = deliver(&intersections, &mut document);
    let [(delivered, entries)] = deliveries.as_slice() else {
        panic!("one delivery: {deliveries:?}");
    };
    assert_eq!(*delivered, observer);
    let fields = numbers(&encode_entries(entries));
    assert_eq!(fields.len(), ENTRY_FIELDS);
    assert_eq!(fields[0], packed_node_id(node));
    assert_eq!(fields[1..4], [1.0, 1.0, 0.0]);
    assert_eq!(fields[4..8], [0.0, 0.0, 393.0, 727.0]);
    assert_eq!(fields[8..12], [10.0, 20.0, 100.0, 80.0]);
    assert_eq!(fields[12..16], [10.0, 20.0, 100.0, 80.0]);
    assert!(
        deliver(&intersections, &mut document).is_empty(),
        "nothing moved"
    );
}

#[test]
fn margins_are_a_length_and_a_unit_per_side() {
    let margin = root_margin(NAME, &bytes(&[10.0, 0.0, 50.0, 1.0, -5.0, 0.0, 0.0, 1.0])).unwrap();
    assert_eq!(
        margin,
        IntersectionMargin {
            top: MarginLength::Px(10.0),
            right: MarginLength::Percent(50.0),
            bottom: MarginLength::Px(-5.0),
            left: MarginLength::Percent(0.0),
        }
    );
    for malformed in [
        bytes(&[0.0; 6]),
        [bytes(&[0.0; 8]), vec![0]].concat(),
        bytes(&[0.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
        bytes(&[f64::NAN, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
        bytes(&[1e300, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ] {
        assert!(root_margin(NAME, &malformed).is_err());
    }
}

#[test]
fn thresholds_are_eight_byte_numbers() {
    assert_eq!(thresholds(NAME, &bytes(&[0.5, 0.0])).unwrap(), [0.5, 0.0]);
    assert_eq!(thresholds(NAME, &[]).unwrap(), Vec::<f64>::new());
    assert!(thresholds(NAME, &[0; 12]).is_err());
}
