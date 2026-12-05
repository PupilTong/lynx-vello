//! The document's **top layer** (css-position-4 §3) and the `::backdrop`
//! box each of its elements generates (§3.2).
//!
//! The layer is generic rather than dialog-specific: the embedder decides
//! what enters it and when, and marks each entry with whether it blocks the
//! document, as HTML's modal dialog does. This crate owns what membership
//! does to rendering: the containing block, paint order, inertness to hit
//! testing, and relevance to the user.
//!
//! Each entry's `::backdrop` is a real element node in the arenas that is
//! never linked under a parent, so no style traversal, selector query, child
//! list or flat-tree walk reaches it and no script handle names it; the
//! layout and paint tails name it from this table. Hit testing reports it as
//! the originating element, so a pointer on the backdrop targets the dialog,
//! as in a browser. Its style is Stylo's lazy pseudo-element cascade, stored
//! only when Stylo's own damage computation finds it differs, so a flush that
//! changed nothing the backdrop reads costs one cascade per entry and no
//! layout. Animations and transitions on `::backdrop` do not run: the lazy
//! cascade has no animation declarations.
//!
//! Stylo applies §3.1's computed-value fixups to a style whose
//! `-servo-top-layer` is `auto`, a longhand the fork admits in a UA-origin
//! sheet only, so the fixups run exactly when an embedder UA rule declares
//! it. Membership is not derived from that declaration: the embedder decides
//! what enters the layer, and an element can be in it with no such rule. So
//! membership stays this crate's truth where it reads it, and for an element
//! the UA rule reaches that only agrees with the computed value. Without the
//! rule, a top-layer element whose `display` computes to `contents` does not
//! render; with it, `contents` blockifies to `flex`, the `lynx` grammar's
//! initial display, where a browser computes `block`.
//!
//! On removal from the document, entries are dropped by a walk over the
//! entries, which are few, never over the removed subtree. Removal is
//! immediate: there is no `overlay` property and so no pending removal.
//!
//! A document with an empty top layer pays one `is_empty` test where
//! membership is read; no per-node field exists for any of it.

use stylo::selector_parser::PseudoElement;
use stylo::servo::restyle_damage::ServoRestyleDamage;
use stylo::stylist::RuleInclusion;
use stylo::values::computed::Content;

use crate::layout::{DisplayMode, display_mode};
use crate::style::damage::StyleDamage;
use crate::tree::document::{Document, DocumentLayoutState, NodeId, TreeArenas};
use crate::tree::node::{Node, NodeFlags};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopLayerEntry {
    element: NodeId,
    pub(crate) backdrop: NodeId,
    blocks_document: bool,
}

impl TopLayerEntry {
    #[must_use]
    pub const fn element(&self) -> NodeId {
        self.element
    }

    #[must_use]
    pub const fn blocks_document(&self) -> bool {
        self.blocks_document
    }
}

#[derive(Debug, Default)]
pub(crate) struct TopLayer {
    entries: Vec<TopLayerEntry>,
    restyle_pending: bool,
}

impl TopLayer {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn entries(&self) -> &[TopLayerEntry] {
        &self.entries
    }

    pub(crate) fn contains(&self, element: NodeId) -> bool {
        self.entries.iter().any(|entry| entry.element == element)
    }

    pub(crate) fn origin_of(&self, backdrop: NodeId) -> Option<NodeId> {
        self.entries
            .iter()
            .find(|entry| entry.backdrop == backdrop)
            .map(|entry| entry.element)
    }

    #[inline]
    pub(crate) fn places_against_viewport(&self, node: NodeId) -> bool {
        !self.is_empty()
            && self
                .entries
                .iter()
                .any(|entry| entry.element == node || entry.backdrop == node)
    }
}

pub(crate) fn is_rendered<T>(
    tree: &TreeArenas<T>,
    state: &DocumentLayoutState,
    element: NodeId,
) -> bool {
    let Some(node) = tree.get(element) else {
        return false;
    };
    let Some(style) = node.layout_computed_style() else {
        return false;
    };
    if matches!(
        display_mode(node, *style.get_display()),
        DisplayMode::None | DisplayMode::Contents
    ) {
        return false;
    }
    state
        .get(element)
        .is_some_and(|slot| !slot.slot.is_hidden())
}

pub(crate) fn backdrop_generates_box<T>(tree: &TreeArenas<T>, backdrop: NodeId) -> bool {
    tree.get(backdrop).is_some_and(|node| {
        node.layout_computed_style().is_some_and(|style| {
            display_mode(node, *style.get_display()) != DisplayMode::None
                && !matches!(style.get_counters().content, Content::None)
        })
    })
}

impl<T> Document<T> {
    pub fn add_to_top_layer(&mut self, element: NodeId, blocks_document: bool) {
        assert!(
            self.get(element).is_some_and(Node::is_element),
            "Document::add_to_top_layer: not a live element"
        );
        debug_assert!(
            self.is_connected(element),
            "Document::add_to_top_layer: the element must be connected"
        );
        if self.arenas().top_layer().contains(element) {
            self.remove_from_top_layer(element);
        }
        let backdrop = self.allocate_node(|owner, id| {
            Node::new_generated_element(
                owner,
                id,
                stylo::LocalName::from("::backdrop"),
                NodeFlags::BACKDROP,
            )
        });
        let layer = self.arenas_mut().top_layer_mut();
        layer.entries.push(TopLayerEntry {
            element,
            backdrop,
            blocks_document,
        });
        layer.restyle_pending = true;
        self.note_top_layer_change(element);
    }

    pub fn remove_from_top_layer(&mut self, element: NodeId) {
        let layer = self.arenas_mut().top_layer_mut();
        let Some(index) = layer
            .entries
            .iter()
            .position(|entry| entry.element == element)
        else {
            return;
        };
        let entry = layer.entries.remove(index);
        self.free_node(entry.backdrop);
        self.note_top_layer_change(element);
    }

    #[must_use]
    pub fn in_top_layer(&self, node: NodeId) -> bool {
        self.arenas().top_layer().contains(node)
    }

    #[must_use]
    pub fn blocks_document(&self, node: NodeId) -> bool {
        self.arenas()
            .top_layer()
            .entries
            .iter()
            .any(|entry| entry.element == node && entry.blocks_document)
    }

    pub fn top_layer(&self) -> impl Iterator<Item = &TopLayerEntry> {
        self.arenas().top_layer().entries.iter()
    }

    #[must_use]
    pub fn backdrop_origin(&self, node: NodeId) -> Option<NodeId> {
        self.arenas().top_layer().origin_of(node)
    }

    pub(crate) fn drop_disconnected_top_layer_entries(&mut self) {
        if self.arenas().top_layer().is_empty() {
            return;
        }
        let disconnected: smallvec::SmallVec<[NodeId; 2]> = self
            .arenas()
            .top_layer()
            .entries
            .iter()
            .map(|entry| entry.element)
            .filter(|&element| !self.is_connected(element))
            .collect();
        for element in disconnected {
            self.remove_from_top_layer(element);
            self.note_popover_disconnected(element);
        }
    }

    fn note_top_layer_change(&mut self, element: NodeId) {
        self.invalidate_layout(element);
        self.invalidate_containing_block(element);
        self.note_visual_mutation();
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct BackdropRestyle {
    pub(crate) restyled: usize,
    pub(crate) relayout: bool,
}

impl<T: Sync> Document<T> {
    pub(crate) fn backdrops_need_restyle(&self) -> bool {
        self.arenas().top_layer().restyle_pending
    }

    pub(crate) fn restyle_backdrops(&mut self) -> BackdropRestyle {
        let mut outcome = BackdropRestyle::default();
        if self.arenas().top_layer().is_empty() {
            return outcome;
        }
        self.arenas_mut().top_layer_mut().restyle_pending = false;
        for index in 0..self.arenas().top_layer().entries.len() {
            let entry = self.arenas().top_layer().entries[index];
            let Some(style) = self.cascade_backdrop(entry) else {
                continue;
            };
            let (relayout, paint_only) = {
                let backdrop = self.arenas().live(entry.backdrop);
                match backdrop.layout_computed_style() {
                    None => (true, false),
                    Some(old) => {
                        let difference =
                            ServoRestyleDamage::compute_style_difference::<&Node<T>>(old, &style);
                        let paint_only =
                            crate::style::damage::is_paint_only_change(old, &style, false, false);
                        let Some(damage) =
                            StyleDamage::from_style_change(difference.damage, false, paint_only)
                        else {
                            continue;
                        };
                        (damage.needs_relayout(), paint_only)
                    }
                }
            };
            outcome.restyled += 1;
            outcome.relayout |= relayout;
            self.arenas_mut()
                .get_mut(entry.backdrop)
                .expect("an entry's backdrop lives as long as the entry")
                .replace_pseudo_style(style);
            if relayout {
                self.layout_state_mut().clear_box_cache(entry.backdrop);
                self.mark_layout_dirty(false);
            }
            if !relayout && paint_only {
                self.note_paint_mutation();
            } else {
                self.note_visual_mutation();
            }
        }
        outcome
    }

    fn cascade_backdrop(
        &self,
        entry: TopLayerEntry,
    ) -> Option<stylo::servo_arc::Arc<stylo::properties::ComputedValues>> {
        let element = self.arenas().get(entry.element)?;
        let primary = element.layout_computed_style()?;
        let engine = self.style_engine();
        let guards = engine.rule_guards();
        engine.stylist().lazily_compute_pseudo_element_style(
            &guards.guards(),
            element,
            &PseudoElement::Backdrop,
            RuleInclusion::All,
            primary,
            false,
            None,
        )
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    #![allow(clippy::float_cmp)]

    use crate::test_common::Doc;
    use crate::tree::document::NodeId;

    const UA: &str = "
        dialog { display: flex; position: absolute; }
        dialog.modal { position: fixed; }
        ::backdrop { display: flex; position: fixed; inset: 0; }
        dialog::backdrop { background-color: rgba(0, 0, 0, 0.1); }";

    fn page(css: &str) -> (Doc, NodeId) {
        let mut doc = Doc::with_css(&format!(
            "page {{ display: flex; width: 800px; height: 600px; }} {css}"
        ));
        doc.add_ua_css(UA);
        let dialog = doc.el(doc.root, "dialog.modal");
        (doc, dialog)
    }

    fn backdrop_of(doc: &Doc, element: NodeId) -> NodeId {
        doc.dom
            .arenas()
            .top_layer()
            .entries()
            .iter()
            .find(|entry| entry.element() == element)
            .expect("in the top layer")
            .backdrop
    }

    fn rect(doc: &Doc, id: NodeId) -> (f32, f32, f32, f32) {
        let layout = doc.dom.rounded_layout(id).expect("laid out");
        (
            layout.location.x,
            layout.location.y,
            layout.size.width,
            layout.size.height,
        )
    }

    #[test]
    fn the_ua_default_and_an_author_rule_both_reach_the_backdrop() {
        let (mut doc, dialog) =
            page("dialog::backdrop { border-top-width: 7px; border-top-style: solid; }");
        doc.dom.add_to_top_layer(dialog, true);
        doc.flush();
        let backdrop = backdrop_of(&doc, dialog);
        assert_eq!(doc.value(backdrop, "position"), "fixed", "UA origin");
        assert_eq!(doc.value(backdrop, "top"), "0px", "UA origin");
        assert_eq!(
            doc.value(backdrop, "background-color"),
            "rgba(0, 0, 0, 0.1)"
        );
        assert_eq!(
            doc.value(backdrop, "border-top-width"),
            "7px",
            "author origin"
        );

        doc.add_css("dialog::backdrop { background-color: rgb(1, 2, 3); top: 10px; }");
        doc.flush();
        assert_eq!(doc.value(backdrop, "background-color"), "rgb(1, 2, 3)");
        assert_eq!(doc.value(backdrop, "top"), "10px", "author over UA");
    }

    #[test]
    fn the_backdrop_inherits_from_its_element_and_follows_its_restyle() {
        let (mut doc, dialog) = page(
            "dialog { color: rgb(10, 20, 30); font-size: 21px; }
             dialog.warm { color: rgb(200, 0, 0); }",
        );
        doc.dom.add_to_top_layer(dialog, true);
        doc.flush();
        let backdrop = backdrop_of(&doc, dialog);
        assert_eq!(doc.value(backdrop, "color"), "rgb(10, 20, 30)");
        assert_eq!(doc.value(backdrop, "font-size"), "21px");
        doc.add_class(dialog, "warm");
        doc.flush();
        assert_eq!(doc.value(backdrop, "color"), "rgb(200, 0, 0)");
    }

    #[test]
    fn a_modal_state_rule_on_the_backdrop_restyles_with_the_state() {
        let (mut doc, dialog) =
            page("dialog:modal::backdrop { background-color: rgb(0, 0, 255); }");
        doc.dom.add_to_top_layer(dialog, true);
        doc.flush();
        let backdrop = backdrop_of(&doc, dialog);
        assert_eq!(
            doc.value(backdrop, "background-color"),
            "rgba(0, 0, 0, 0.1)"
        );
        doc.dom
            .add_element_state(dialog, stylo_dom::ElementState::MODAL);
        doc.flush();
        assert_eq!(doc.value(backdrop, "background-color"), "rgb(0, 0, 255)");
    }

    #[test]
    fn the_backdrop_covers_the_viewport_and_follows_insets_and_resizes() {
        let (mut doc, dialog) = page(".modal { width: 100px; height: 50px; }");
        doc.dom.add_to_top_layer(dialog, true);
        doc.flush();
        let backdrop = backdrop_of(&doc, dialog);
        assert_eq!(rect(&doc, backdrop), (0.0, 0.0, 800.0, 600.0));

        doc.add_css("dialog::backdrop { inset: 10px; }");
        doc.flush();
        assert_eq!(rect(&doc, backdrop), (10.0, 10.0, 780.0, 580.0));

        doc.dom.set_viewport(400.0, 300.0);
        doc.flush();
        assert_eq!(rect(&doc, backdrop), (10.0, 10.0, 380.0, 280.0));
    }

    #[test]
    fn an_element_that_does_not_render_paints_no_backdrop() {
        let (mut doc, dialog) = page(".gone { display: none; }");
        doc.dom.add_to_top_layer(dialog, true);
        let paint = doc.dom.build_paint_order();
        assert!(
            paint
                .items()
                .iter()
                .any(|item| matches!(item.kind, crate::visual::PaintItemKind::Backdrop { .. }))
        );
        let wrapper = doc.el(doc.root, "view.gone");
        doc.dom.append_child(wrapper, dialog);
        assert!(!doc.dom.in_top_layer(dialog));
        doc.dom.add_to_top_layer(dialog, true);
        let paint = doc.dom.build_paint_order();
        assert!(
            paint
                .items()
                .iter()
                .all(|item| item.node != dialog && item.node != backdrop_of(&doc, dialog)),
            "nothing under a `display: none` ancestor paints"
        );
        assert_eq!(
            paint.inert_floor(),
            Some(paint.items().len()),
            "still blocks"
        );
    }

    #[test]
    fn content_none_suppresses_the_backdrop_box() {
        let (mut doc, dialog) = page("dialog::backdrop { content: none; }");
        doc.dom.add_to_top_layer(dialog, true);
        let paint = doc.dom.build_paint_order();
        assert!(
            paint
                .items()
                .iter()
                .all(|item| !matches!(item.kind, crate::visual::PaintItemKind::Backdrop { .. }))
        );
    }

    #[test]
    fn an_empty_top_layer_cascades_no_backdrop() {
        let (mut doc, _) = page("");
        doc.flush();
        assert!(!doc.dom.backdrops_need_restyle());
        assert_eq!(doc.dom.restyle_backdrops().restyled, 0);
    }
}
