//! `querySelector`, `querySelectorAll`, `matches`, and `closest`.
//!
//! The behavior asserted here is the DOM Standard's (§4.2.6 "interface
//! `ParentNode`", §4.9 "interface Element"), which is also what the three
//! Stylo-based engines produce: Gecko, Servo, and Blitz all answer these four
//! APIs through `style::dom_apis`, and so does this crate.

mod common;

use common::Doc;
use terminus::link::{NodeId, ShadowRootMode};

fn document(doc: &Doc) -> NodeId {
    doc.dom.root_node().id()
}

fn first(doc: &Doc, root: NodeId, selectors: &str) -> Option<NodeId> {
    doc.dom
        .query_selector(root, selectors)
        .unwrap_or_else(|error| panic!("{error}"))
}

fn all(doc: &Doc, root: NodeId, selectors: &str) -> Vec<NodeId> {
    doc.dom
        .query_selector_all(root, selectors)
        .unwrap_or_else(|error| panic!("{error}"))
}

fn closest(doc: &Doc, element: NodeId, selectors: &str) -> Option<NodeId> {
    doc.dom
        .closest(element, selectors)
        .unwrap_or_else(|error| panic!("{error}"))
}

#[test]
fn query_selector_returns_the_first_match_in_tree_order() {
    let mut doc = Doc::new();
    let branch = doc.el(doc.root, "view.branch");
    let deep = doc.el(branch, "view.target#deep");
    let later = doc.el(doc.root, "view.target#later");

    assert_eq!(first(&doc, doc.root, ".target"), Some(deep));
    assert_eq!(all(&doc, doc.root, ".target"), vec![deep, later]);
    assert_eq!(first(&doc, doc.root, "#later"), Some(later));
}

#[test]
fn query_selector_all_is_in_tree_order_not_selector_order() {
    let mut doc = Doc::new();
    let ids = doc.els(doc.root, &["view.a", "view.b", "view.a"]);

    assert_eq!(all(&doc, doc.root, ".b, .a"), ids);
    assert_eq!(all(&doc, doc.root, ".a, .b"), ids);
}

#[test]
fn the_query_root_is_never_its_own_match() {
    let mut doc = Doc::new();
    let outer = doc.el(doc.root, "view.a");
    let inner = doc.el(outer, "view.a");

    assert_eq!(all(&doc, outer, ".a"), vec![inner]);
    assert_eq!(first(&doc, outer, ":scope"), None);
}

#[test]
fn scope_is_the_query_root() {
    let mut doc = Doc::new();
    let outer = doc.el(doc.root, "view#outer");
    let middle = doc.el(outer, "view.x");
    let deep = doc.el(middle, "view.x");

    assert_eq!(all(&doc, outer, ":scope > .x"), vec![middle]);
    assert_eq!(all(&doc, outer, ":scope .x"), vec![middle, deep]);
    assert_eq!(all(&doc, document(&doc), ":scope > #outer"), vec![outer]);
}

#[test]
fn selectors_may_match_through_ancestors_outside_the_query_root() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view#a");
    let b = doc.el(a, "view#b");
    let c = doc.el(b, "view#c");

    assert_eq!(first(&doc, b, "#a view"), Some(c));
    assert_eq!(first(&doc, b, "#b > view"), Some(c));
}

#[test]
fn combinators_resolve_against_the_whole_tree() {
    let mut doc = Doc::new();
    let parent = doc.el(doc.root, "view.parent");
    let kids = doc.els(parent, &["view.a", "text", "view.b", "view.c"]);
    let grandchild = doc.el(kids[0], "view.b");

    assert_eq!(all(&doc, doc.root, ".parent > .b"), vec![kids[2]]);
    assert_eq!(all(&doc, doc.root, ".parent .b"), vec![grandchild, kids[2]]);
    assert_eq!(all(&doc, doc.root, ".a + *"), vec![kids[1]]);
    assert_eq!(all(&doc, doc.root, ".a ~ .c"), vec![kids[3]]);
    assert_eq!(all(&doc, doc.root, "text + .b"), vec![kids[2]]);
}

#[test]
fn structural_and_attribute_selectors_match() {
    let mut doc = Doc::new();
    let parent = doc.el(doc.root, "view");
    let kids = doc.els(
        parent,
        &["view[k=one]", "view[k=two]", "text", "view[k=three]"],
    );

    assert_eq!(all(&doc, parent, "[k]"), vec![kids[0], kids[1], kids[3]]);
    assert_eq!(all(&doc, parent, "[k=two]"), vec![kids[1]]);
    assert_eq!(all(&doc, parent, "[k^=t]"), vec![kids[1], kids[3]]);
    assert_eq!(all(&doc, parent, ":nth-child(2)"), vec![kids[1]]);
    assert_eq!(all(&doc, parent, "view:last-child"), vec![kids[3]]);
    assert_eq!(
        all(&doc, parent, "view:not([k=two])"),
        vec![kids[0], kids[3]]
    );
    assert_eq!(
        all(&doc, parent, ":is([k=one], [k=three])"),
        vec![kids[0], kids[3]]
    );
}

#[test]
fn only_elements_are_candidates() {
    let mut doc = Doc::new();
    let parent = doc.el(doc.root, "view");
    let element = doc.el(parent, "view");
    let text = doc.dom.create_text_node("hello", ());
    doc.dom.append_child(parent, text);

    assert_eq!(all(&doc, parent, "*"), vec![element]);
    assert_eq!(
        all(&doc, document(&doc), "*"),
        vec![doc.root, parent, element]
    );
}

#[test]
fn pseudo_elements_parse_but_never_match() {
    let mut doc = Doc::new();
    doc.el(doc.root, "view");

    assert_eq!(first(&doc, doc.root, "view::before"), None);
    assert_eq!(all(&doc, doc.root, "view::marker"), Vec::new());
}

#[test]
fn an_invalid_selector_is_reported_rather_than_matching_nothing() {
    let mut doc = Doc::new();
    doc.el(doc.root, "view");

    for selectors in ["view >", "!!", ":nonsense-pseudo-class", "::before *"] {
        let error = doc
            .dom
            .query_selector(doc.root, selectors)
            .expect_err("invalid selector must not parse");
        assert_eq!(
            error.to_string(),
            format!("`{selectors}` is not a valid selector")
        );
        assert!(doc.dom.query_selector_all(doc.root, selectors).is_err());
        assert!(doc.dom.matches(doc.root, selectors).is_err());
        assert!(doc.dom.closest(doc.root, selectors).is_err());
    }
}

#[test]
fn unsupported_selector_features_are_reported_as_invalid() {
    let mut doc = Doc::new();
    let parent = doc.el(doc.root, "view");
    doc.el(parent, "view.deep");

    assert!(doc.dom.query_selector(doc.root, "view:has(.deep)").is_err());
    assert!(doc.dom.matches(parent, ":has(.deep)").is_err());
    assert!(
        doc.dom
            .query_selector(doc.root, ":nth-child(1 of view)")
            .is_err()
    );
}

#[test]
fn matches_tests_the_element_itself_with_itself_as_scope() {
    let mut doc = Doc::new();
    let parent = doc.el(doc.root, "view#parent");
    let child = doc.el(parent, "view.child[k=v]");

    assert!(doc.matches(child, ".child"));
    assert!(doc.matches(child, "#parent > [k=v]"));
    assert!(doc.matches(child, ":scope"));
    assert!(!doc.matches(child, "#parent"));
    assert!(!doc.matches(child, "text .child"));
}

#[test]
fn closest_walks_inclusive_ancestors_and_stops_at_the_tree_root() {
    let mut doc = Doc::new();
    let outer = doc.el(doc.root, "view.match#outer");
    let middle = doc.el(outer, "view#middle");
    let inner = doc.el(middle, "view.match#inner");

    assert_eq!(closest(&doc, inner, ".match"), Some(inner));
    assert_eq!(closest(&doc, middle, ".match"), Some(outer));
    assert_eq!(closest(&doc, inner, "page"), Some(doc.root));
    assert_eq!(closest(&doc, inner, ".absent"), None);
}

#[test]
fn a_detached_subtree_is_queryable() {
    let mut doc = Doc::new();
    let detached = doc.dom.create_element("view", ());
    let child = doc.dom.create_element("view", ());
    doc.dom.add_class(child, "target");
    doc.dom.append_child(detached, child);

    assert!(!doc.dom.is_connected(detached));
    assert_eq!(first(&doc, detached, ".target"), Some(child));
    assert_eq!(first(&doc, doc.root, ".target"), None);
}

#[test]
fn a_light_tree_query_never_descends_into_a_shadow_tree() {
    let mut doc = Doc::new();
    let host = doc.el(doc.root, "host");
    let light = doc.el(host, "view.target");
    let shadow = doc.dom.attach_shadow(host, ShadowRootMode::Open);
    let shadowed = doc.el(shadow, "view.target");

    assert_eq!(all(&doc, document(&doc), ".target"), vec![light]);
    assert_eq!(all(&doc, host, ".target"), vec![light]);
    assert_eq!(all(&doc, shadow, ".target"), vec![shadowed]);
}

#[test]
fn a_slotted_light_child_stays_in_the_light_tree_for_queries() {
    let mut doc = Doc::new();
    let host = doc.el(doc.root, "host");
    let slotted = doc.el(host, "view.slotted");
    let shadow = doc.dom.attach_shadow(host, ShadowRootMode::Open);
    let slot = doc.el(shadow, "slot");
    doc.flush();

    assert_eq!(doc.dom.assigned_nodes(slot), [slotted]);
    assert_eq!(all(&doc, host, ".slotted"), vec![slotted]);
    assert_eq!(all(&doc, shadow, ".slotted"), Vec::new());
    assert!(doc.matches(slotted, "host > .slotted"));
    assert!(!doc.matches(slotted, "slot > .slotted"));
}

#[test]
fn closest_does_not_escape_a_shadow_tree() {
    let mut doc = Doc::new();
    let host = doc.el(doc.root, "host.match");
    let shadow = doc.dom.attach_shadow(host, ShadowRootMode::Open);
    let outer = doc.el(shadow, "view.match");
    let inner = doc.el(outer, "view");

    assert_eq!(closest(&doc, inner, ".match"), Some(outer));
    assert_eq!(closest(&doc, outer, "host"), None);
    assert_eq!(closest(&doc, host, "host"), Some(host));
}

#[test]
fn host_selectors_resolve_against_the_shadow_host() {
    let mut doc = Doc::new();
    let host = doc.el(doc.root, "host.outer");
    let shadow = doc.dom.attach_shadow(host, ShadowRootMode::Open);
    let top = doc.el(shadow, "view.top");
    let deep = doc.el(top, "view.deep");

    assert_eq!(all(&doc, shadow, ":host > .top"), vec![top]);
    assert_eq!(all(&doc, shadow, ":host(.outer) .deep"), vec![deep]);
    assert!(doc.matches(deep, ":host .deep"));
    assert!(!doc.matches(deep, ":host(.absent) .deep"));
}

#[test]
fn duplicate_ids_return_first_in_tree_order_across_mutations() {
    let mut doc = Doc::new();
    let branch_a = doc.el(doc.root, "view");
    let first_dup = doc.el(branch_a, "view#dup.first");
    let branch_b = doc.el(doc.root, "view");
    let second = doc.el(branch_b, "view#dup.second");
    let third = doc.el(doc.root, "view#dup.third");

    assert_eq!(doc.dom.get_element_by_id("dup"), Some(first_dup));
    assert_eq!(first(&doc, doc.root, "#dup"), Some(first_dup));
    assert_eq!(all(&doc, doc.root, "#dup"), vec![first_dup, second, third]);
    assert_eq!(
        all(&doc, doc.root, "[id='dup']"),
        vec![first_dup, second, third]
    );

    // Insert a new `#dup` before `branch_a`: becomes the new first match.
    let zero = doc.dom.create_element("view", ());
    doc.dom.set_id_attribute(zero, Some("dup"));
    doc.dom.insert_before(doc.root, zero, Some(branch_a));
    assert_eq!(doc.dom.get_element_by_id("dup"), Some(zero));
    assert_eq!(first(&doc, doc.root, "#dup"), Some(zero));
    assert_eq!(
        all(&doc, doc.root, "#dup"),
        vec![zero, first_dup, second, third]
    );

    // Remove the first duplicate: `first_dup` wins again.
    doc.dom.drop_element(zero);
    assert_eq!(doc.dom.get_element_by_id("dup"), Some(first_dup));
    assert_eq!(first(&doc, doc.root, "#dup"), Some(first_dup));

    // Mutate middle and first IDs dynamically.
    doc.dom.set_id_attribute(first_dup, Some("moved"));
    assert_eq!(doc.dom.get_element_by_id("dup"), Some(second));
    assert_eq!(doc.dom.get_element_by_id("moved"), Some(first_dup));

    doc.dom.remove_attribute(second, "id");
    assert_eq!(doc.dom.get_element_by_id("dup"), Some(third));
    assert_eq!(all(&doc, doc.root, "#dup"), vec![third]);

    doc.dom.drop_subtree(third);
    assert_eq!(doc.dom.get_element_by_id("dup"), None);
    assert_eq!(first(&doc, doc.root, "#dup"), None);
}

#[test]
fn shadow_dom_isolates_id_index() {
    let mut doc = Doc::new();
    let host = doc.el(doc.root, "host");
    let light = doc.el(host, "view#shared.light");
    let shadow1 = doc.dom.attach_shadow(host, ShadowRootMode::Open);
    let s1_el = doc.el(shadow1, "view#shared.s1");
    let inner_host = doc.el(shadow1, "host");
    let shadow2 = doc.dom.attach_shadow(inner_host, ShadowRootMode::Open);
    let s2_el = doc.el(shadow2, "view#shared.s2");

    assert_eq!(doc.dom.get_element_by_id("shared"), Some(light));
    assert_eq!(all(&doc, document(&doc), "#shared"), vec![light]);
    assert_eq!(all(&doc, host, "#shared"), vec![light]);
    assert_eq!(all(&doc, shadow1, "#shared"), vec![s1_el]);
    assert_eq!(all(&doc, shadow2, "#shared"), vec![s2_el]);

    // Shadow-only ID is invisible to the light document.
    let shadow_only = doc.el(shadow1, "view#shadow-only");
    assert_eq!(doc.dom.get_element_by_id("shadow-only"), None);
    assert_eq!(first(&doc, doc.root, "#shadow-only"), None);
    assert_eq!(first(&doc, shadow1, "#shadow-only"), Some(shadow_only));

    // Dropping the host purges its shadow tree IDs cleanly.
    doc.dom.drop_subtree(host);
    assert_eq!(doc.dom.get_element_by_id("shared"), None);
    assert_eq!(first(&doc, doc.root, "#shared"), None);
}

#[test]
fn element_subtree_and_compound_and_ancestor_id_queries() {
    let mut doc = Doc::new();
    let panel_a = doc.el(doc.root, "view.panel");
    let dup_a = doc.el(panel_a, "view#dup.cold");
    let panel_b = doc.el(doc.root, "view.panel#dup");
    let dup_b = doc.el(panel_b, "view#dup.hot");
    let card = doc.el(panel_b, "view#card");
    let title = doc.el(card, "text.title");
    let extra = doc.el(doc.root, "view#extra");

    // `panel_b.querySelector("#dup")` never matches `panel_b` itself or `dup_a` in `panel_a`.
    assert_eq!(first(&doc, panel_b, "#dup"), Some(dup_b));
    assert_eq!(all(&doc, panel_b, "#dup"), vec![dup_b]);
    assert_eq!(first(&doc, doc.root, ".panel #dup.hot"), Some(dup_b));
    assert_eq!(first(&doc, doc.root, ":scope > .panel#dup"), Some(panel_b));
    assert_eq!(first(&doc, panel_b, ":scope > #dup.hot"), Some(dup_b));

    // Ancestor compound ID fast path.
    assert_eq!(first(&doc, doc.root, "#card .title"), Some(title));
    assert_eq!(all(&doc, panel_b, "#card > .title"), vec![title]);
    assert_eq!(first(&doc, panel_a, "#card .title"), None);
    assert_eq!(first(&doc, doc.root, "#missing .title"), None);

    // Selector list with multiple `#id`s preserves tree order.
    assert_eq!(all(&doc, doc.root, "#extra, #dup.hot"), vec![dup_b, extra]);
    assert_eq!(first(&doc, doc.root, "#extra, #dup.cold"), Some(dup_a));

    // Case-insensitive attribute selector `[id=... i]` still works via fallback.
    assert_eq!(
        all(&doc, doc.root, "[id='DUP' i]"),
        vec![dup_a, panel_b, dup_b]
    );
}

#[test]
fn detached_subtree_id_query_falls_back_and_attaching_populates_index() {
    let mut doc = Doc::new();
    let detached = doc.dom.create_element("view", ());
    let first_d = doc.dom.create_element("view", ());
    let second_d = doc.dom.create_element("view", ());
    doc.dom.set_id_attribute(first_d, Some("d"));
    doc.dom.set_id_attribute(second_d, Some("d"));
    doc.dom.append_child(detached, first_d);
    doc.dom.append_child(detached, second_d);

    assert_eq!(doc.dom.get_element_by_id("d"), None);
    assert_eq!(first(&doc, doc.root, "#d"), None);
    assert_eq!(first(&doc, detached, "#d"), Some(first_d));
    assert_eq!(all(&doc, detached, "#d"), vec![first_d, second_d]);

    doc.dom.append_child(doc.root, detached);
    assert_eq!(doc.dom.get_element_by_id("d"), Some(first_d));
    assert_eq!(all(&doc, doc.root, "#d"), vec![first_d, second_d]);
}

#[test]
fn dynamic_id_attribute_mutation_triggers_style_invalidation() {
    let mut doc = Doc::with_css(
        "view { color: rgb(0, 0, 255); }
         #hot { color: rgb(255, 0, 0); }",
    );
    let el = doc.el(doc.root, "view#cold");
    doc.flush();
    assert_eq!(
        doc.dom
            .get(el)
            .unwrap()
            .computed_style()
            .unwrap()
            .get_color()
            .solid_color(),
        common::rgb(0, 0, 255)
    );

    doc.dom.set_id_attribute(el, Some("hot"));
    assert_eq!(doc.dom.get_element_by_id("hot"), Some(el));
    assert_eq!(doc.dom.get_element_by_id("cold"), None);
    doc.flush();
    assert_eq!(
        doc.dom
            .get(el)
            .unwrap()
            .computed_style()
            .unwrap()
            .get_color()
            .solid_color(),
        common::rgb(255, 0, 0)
    );

    doc.dom.remove_attribute(el, "id");
    assert_eq!(doc.dom.get_element_by_id("hot"), None);
    doc.flush();
    assert_eq!(
        doc.dom
            .get(el)
            .unwrap()
            .computed_style()
            .unwrap()
            .get_color()
            .solid_color(),
        common::rgb(0, 0, 255)
    );
}
