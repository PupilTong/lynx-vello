//! DOM selector queries — `matches`, `closest`, `querySelector`, and
//! `querySelectorAll` — answered against the node tree.
//!
//! The matching is Stylo's [`dom_apis`], the same generic implementation Gecko
//! reaches through `Servo_SelectorList_QueryFirst`/`QueryAll` (see
//! `nsINode::QuerySelector`) and Servo reaches through
//! `scope_match_a_selectors_string`. It is generic over the `TElement`/
//! `Element` traits [`Node`] already implements for the cascade, so a query
//! resolves selectors exactly the way a stylesheet does — there is no second
//! matcher here to drift from the first. Blitz's `blitz-dom` delegates the same
//! way; the parse step is Servo's `SelectorParser::parse_author_origin_no_namespace`
//! in all three.
//!
//! Queries run against [`IdIndex`](crate::tree::id_index::IdIndex) for `#id`
//! and exact `[id="..."]` selectors when the query root is connected to the
//! document or a shadow root, and fall back to [`dom_apis`] with
//! [`MayUseInvalidation::No`] (pre-order walk of the light tree with the full
//! selector list matched at each element) otherwise.
//!
//! - **Tree-scoped id map.**
//!   [`TDocument::elements_with_id`](stylo::dom::TDocument::elements_with_id) and
//!   [`TShadowRoot::elements_with_id`](stylo::dom::TShadowRoot::elements_with_id) keep their
//!   default `Err(())` because their `&'a [&'a Node<T>]` signature requires storing
//!   self-referential `&Node<T>` slices inside `TreeArenas`. Instead,
//!   [`TreeArenas`](crate::tree::arena::TreeArenas) maintains a safe
//!   [`IdIndex`](crate::tree::id_index::IdIndex) keyed by `(scope_root, Atom)` with pre-order
//!   `SmallVec<[NodeId; 1]>` buckets, and `query_selector`/`query_selector_all` consult it directly
//!   before falling back to `dom_apis` for detached subtrees or non-id selectors.
//!   `benches/query_selector.rs::query_selector_id_*` exercises both the first and last rows in
//!   O(1).
//! - **No subtree bloom filter.**
//!   [`TElement::subtree_bloom_filter`](stylo::dom::TElement::subtree_bloom_filter) keeps its
//!   default all-ones, so `bloom_may_have_hash` is always true, the `RejectSkippingChildren`
//!   subtree skip never fires, and non-id queries visit every descendant.
//!   `benches/query_selector.rs::query_selector_all_class_absent` is the shape that pays for it: a
//!   class present on no element still walks the whole tree, ~63 µs per query over 4,096 rows, all
//!   of it work a populated filter would reject at the root.
//!
//! One parse-level gap is shared with the cascade rather than specific to
//! queries: the vendored Servo selector parser keeps `parse_has` and
//! `parse_nth_child_of` disabled, so `:has(...)` and `:nth-child(An+B of S)`
//! — which current browsers parse and match — are reported as
//! [`InvalidSelector`] here, exactly as a stylesheet rule using them is
//! dropped at parse time.
//!
//! Shadow trees follow the spec by construction: a shadow root is not among its
//! host's children, so a pre-order walk of the node tree never descends into
//! one, and each shadow root owns its own `IdIndex` scope. Rooting a query at
//! the shadow root itself queries that tree instead.

use std::fmt;

use selectors::attr::{AttrSelectorOperator, ParsedCaseSensitivity};
use selectors::matching::{
    self, MatchingContext, MatchingForInvalidation, MatchingMode, NeedsSelectorFlags,
    SelectorCaches,
};
use selectors::parser::Component;
use selectors::{Element, SelectorList};
use stylo::context::QuirksMode;
use stylo::dom::{TDocument, TNode, TShadowRoot};
use stylo::dom_apis::{self, MayUseInvalidation, QueryAll, QueryFirst};
use stylo::selector_parser::{SelectorImpl, SelectorParser};
use stylo_atoms::Atom;

use crate::style::invalidation::ID;
use crate::tree::arena::DOCUMENT_NODE_ID;
use crate::tree::document::{Document, NodeId};
use crate::tree::id_index::cmp_tree_order;
use crate::tree::node::Node;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidSelector {
    selectors: String,
}

impl InvalidSelector {
    #[must_use]
    pub fn selectors(&self) -> &str {
        &self.selectors
    }
}

impl fmt::Display for InvalidSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` is not a valid selector", self.selectors)
    }
}

impl std::error::Error for InvalidSelector {}

impl<T: Sync> Document<T> {
    pub fn query_selector(
        &self,
        root: NodeId,
        selectors: &str,
    ) -> Result<Option<NodeId>, InvalidSelector> {
        let list = self.parse_selectors(selectors)?;
        let root_node = self.query_root(root);
        if let SimpleIdLookup::Resolved(found) = self.query_first_simple_id(root_node, &list) {
            return Ok(found);
        }
        if let Some(matches) = self.query_selector_with_id_index(root_node, &list, true) {
            return Ok(matches.into_iter().next());
        }
        let mut first = None;
        dom_apis::query_selector::<&Node<T>, QueryFirst>(
            root_node,
            &list,
            &mut first,
            MayUseInvalidation::No,
        );
        Ok(first.map(Node::id))
    }

    pub fn query_selector_all(
        &self,
        root: NodeId,
        selectors: &str,
    ) -> Result<Vec<NodeId>, InvalidSelector> {
        let list = self.parse_selectors(selectors)?;
        let root_node = self.query_root(root);
        if let Some(matches) = self.query_selector_with_id_index(root_node, &list, false) {
            return Ok(matches);
        }
        let mut all = dom_apis::QuerySelectorAllResult::new();
        dom_apis::query_selector::<&Node<T>, QueryAll>(
            root_node,
            &list,
            &mut all,
            MayUseInvalidation::No,
        );
        Ok(all.into_iter().map(Node::id).collect())
    }

    pub fn matches(&self, element: NodeId, selectors: &str) -> Result<bool, InvalidSelector> {
        let list = self.parse_selectors(selectors)?;
        Ok(dom_apis::element_matches(
            &self.live_element(element),
            &list,
            self.quirks_mode(),
        ))
    }

    pub fn closest(
        &self,
        element: NodeId,
        selectors: &str,
    ) -> Result<Option<NodeId>, InvalidSelector> {
        let list = self.parse_selectors(selectors)?;
        Ok(
            dom_apis::element_closest(self.live_element(element), &list, self.quirks_mode())
                .map(Node::id),
        )
    }

    fn parse_selectors(
        &self,
        selectors: &str,
    ) -> Result<SelectorList<SelectorImpl>, InvalidSelector> {
        SelectorParser::parse_author_origin_no_namespace(
            selectors,
            self.root_node().document_url_data(),
        )
        .map_err(|_| InvalidSelector {
            selectors: selectors.to_owned(),
        })
    }

    pub(crate) fn quirks_mode(&self) -> QuirksMode {
        TDocument::quirks_mode(&self.root_node())
    }

    fn query_root(&self, root: NodeId) -> &Node<T> {
        let node = self.live(root);
        assert!(
            node.is_document() || node.is_element() || node.is_shadow_root(),
            "Document selector queries are rooted at a document, element, or shadow root"
        );
        node
    }

    fn query_scope_root(&self, root_node: &Node<T>) -> Option<NodeId> {
        if root_node.is_document() {
            return Some(DOCUMENT_NODE_ID);
        }
        if root_node.is_shadow_root() {
            return Some(root_node.id());
        }
        self.arenas().tree_scope_root(root_node.id())
    }

    fn matching_context<'a>(
        &self,
        root_node: &Node<T>,
        caches: &'a mut SelectorCaches,
    ) -> MatchingContext<'a, SelectorImpl> {
        let mut context = MatchingContext::new(
            MatchingMode::Normal,
            None,
            caches,
            self.quirks_mode(),
            NeedsSelectorFlags::No,
            MatchingForInvalidation::No,
        );
        let root_element = (&root_node).as_element();
        context.scope_element = root_element.map(|element| Element::opaque(&element));
        context.current_host = match root_element {
            Some(element) => element
                .containing_shadow_host()
                .map(|host| Element::opaque(&host)),
            None => (&root_node)
                .as_shadow_root()
                .map(|shadow| Element::opaque(&shadow.host())),
        };
        context
    }

    fn query_first_simple_id(
        &self,
        root_node: &Node<T>,
        list: &SelectorList<SelectorImpl>,
    ) -> SimpleIdLookup {
        let slices = list.slice();
        if slices.len() != 1 || slices[0].len() != 1 {
            return SimpleIdLookup::NotSimpleId;
        }
        let Some(component) = slices[0].iter().next() else {
            return SimpleIdLookup::NotSimpleId;
        };
        let Some(id_atom) = exact_id_component(component) else {
            return SimpleIdLookup::NotSimpleId;
        };
        let Some(scope) = self.query_scope_root(root_node) else {
            return SimpleIdLookup::NotSimpleId;
        };
        let candidates = self.arenas().id_candidates(scope, id_atom);
        let root_id = root_node.id();
        if root_id == scope {
            return SimpleIdLookup::Resolved(candidates.first().copied());
        }
        SimpleIdLookup::Resolved(
            candidates
                .iter()
                .copied()
                .find(|&candidate| self.is_ancestor(root_id, candidate)),
        )
    }

    fn query_selector_with_id_index(
        &self,
        root_node: &Node<T>,
        list: &SelectorList<SelectorImpl>,
        first_only: bool,
    ) -> Option<Vec<NodeId>> {
        let scope = self.query_scope_root(root_node)?;
        let slices = list.slice();
        if slices.len() > 1 {
            return self.query_selector_list_with_id_index(root_node, scope, list, first_only);
        }
        let selector = &slices[0];
        if selector.len() == 1 {
            let component = selector.iter().next()?;
            let id_atom = exact_id_component(component)?;
            let candidates = self.arenas().id_candidates(scope, id_atom);
            return Some(self.filter_id_candidates(root_node.id(), scope, candidates, first_only));
        }

        let mut iter = selector.iter();
        let mut combinator = None;
        'selector_loop: loop {
            for component in &mut iter {
                let Some(id_atom) = exact_id_component(component) else {
                    continue;
                };
                let candidates = self.arenas().id_candidates(scope, id_atom);
                if candidates.is_empty() {
                    return Some(Vec::new());
                }
                if combinator.is_none() {
                    return Some(
                        self.match_id_candidates(root_node, scope, candidates, list, first_only),
                    );
                }
                if !first_only && candidates.len() > 1 {
                    return None;
                }
                let root_id = root_node.id();
                if root_id != scope
                    && candidates.iter().any(|&candidate| {
                        candidate != root_id && !self.is_ancestor(root_id, candidate)
                    })
                {
                    return None;
                }
                return Some(
                    self.match_ancestor_id_subtrees(root_node, candidates, list, first_only),
                );
            }
            loop {
                let Some(next_combinator) = iter.next_sequence() else {
                    break 'selector_loop;
                };
                if next_combinator.is_sibling() {
                    for _ in &mut iter {}
                    continue;
                }
                combinator = Some(next_combinator);
                break;
            }
        }
        None
    }

    fn query_selector_list_with_id_index(
        &self,
        root_node: &Node<T>,
        scope: NodeId,
        list: &SelectorList<SelectorImpl>,
        first_only: bool,
    ) -> Option<Vec<NodeId>> {
        let root_id = root_node.id();
        let mut collected = Vec::new();
        for selector in list.slice() {
            let id_atom = selector.iter().find_map(exact_id_component)?;
            for &candidate in self.arenas().id_candidates(scope, id_atom) {
                if root_id == scope || self.is_ancestor(root_id, candidate) {
                    collected.push(candidate);
                }
            }
        }
        if collected.is_empty() {
            return Some(collected);
        }
        let nodes = self.arenas().nodes();
        collected.sort_unstable_by(|&a, &b| cmp_tree_order(nodes, scope, a, b));
        collected.dedup();
        Some(self.match_id_candidates(root_node, scope, &collected, list, first_only))
    }

    fn filter_id_candidates(
        &self,
        root_id: NodeId,
        scope: NodeId,
        candidates: &[NodeId],
        first_only: bool,
    ) -> Vec<NodeId> {
        if root_id == scope {
            return if first_only {
                candidates.first().copied().into_iter().collect()
            } else {
                candidates.to_vec()
            };
        }
        if first_only {
            return candidates
                .iter()
                .copied()
                .find(|&candidate| self.is_ancestor(root_id, candidate))
                .into_iter()
                .collect();
        }
        candidates
            .iter()
            .copied()
            .filter(|&candidate| self.is_ancestor(root_id, candidate))
            .collect()
    }

    fn match_id_candidates(
        &self,
        root_node: &Node<T>,
        scope: NodeId,
        candidates: &[NodeId],
        list: &SelectorList<SelectorImpl>,
        first_only: bool,
    ) -> Vec<NodeId> {
        let root_id = root_node.id();
        let mut caches = SelectorCaches::default();
        let mut context = self.matching_context(root_node, &mut caches);
        let mut out = Vec::new();
        for &candidate in candidates {
            if root_id != scope && !self.is_ancestor(root_id, candidate) {
                continue;
            }
            let element = self.arenas().at(candidate);
            if matching::matches_selector_list(list, element, &mut context) {
                out.push(candidate);
                if first_only {
                    break;
                }
            }
        }
        out
    }

    fn match_ancestor_id_subtrees(
        &self,
        root_node: &Node<T>,
        candidates: &[NodeId],
        list: &SelectorList<SelectorImpl>,
        first_only: bool,
    ) -> Vec<NodeId> {
        let mut caches = SelectorCaches::default();
        let mut context = self.matching_context(root_node, &mut caches);
        let mut out = Vec::new();
        let mut stack = Vec::new();
        for &subtree_root in candidates {
            let root_children = self.arenas().at(subtree_root).child_ids();
            stack.extend(root_children.iter().rev().copied());
            while let Some(current) = stack.pop() {
                let node = self.arenas().at(current);
                if node.is_element() && matching::matches_selector_list(list, node, &mut context) {
                    out.push(current);
                    if first_only {
                        return out;
                    }
                }
                let children = node.child_ids();
                if !children.is_empty() {
                    stack.extend(children.iter().rev().copied());
                }
            }
        }
        out
    }
}

enum SimpleIdLookup {
    NotSimpleId,
    Resolved(Option<NodeId>),
}

fn exact_id_component(component: &Component<SelectorImpl>) -> Option<&Atom> {
    match component {
        Component::ID(id) => Some(&id.0),
        Component::AttributeInNoNamespace {
            operator: AttrSelectorOperator::Equal,
            local_name,
            value,
            case_sensitivity,
        } if *local_name == *ID
            && matches!(
                case_sensitivity,
                ParsedCaseSensitivity::ExplicitCaseSensitive | ParsedCaseSensitivity::CaseSensitive
            ) =>
        {
            Some(&value.0)
        }
        _ => None,
    }
}
