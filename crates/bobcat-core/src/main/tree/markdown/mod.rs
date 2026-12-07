//! The `<markdown>` / `<x-markdown>` tags, web-core's `x-markdown`: an
//! element that renders its `content` attribute as Markdown in its UA shadow
//! tree, with `link`, `imageTap` and `parseEnd` events and UI methods that
//! read the rendered text.
//!
//! A Lynx-only component, so the standards policy puts it in the second
//! bucket: this module implements what web-core does with it, and native
//! where web-core has nothing. Native registers `markdown` and web-core
//! `x-markdown`, and a compiled card writes the JSX tag verbatim, so both are
//! defined.
//!
//! The shadow tree uses the HTML names markdown-it writes, so `markdown-style`
//! selectors match them, and the `markdown-style` sheet comes after the
//! template's so an author rule wins on equal specificity, as in web-core.
//! Paragraphs are the standard CSS inline formatting context, as in a
//! browser, never a Lynx `<text>` paragraph, so they inherit the host's
//! colour. The sheet approximates what web-core gets from the browser where
//! this engine lacks it: blocks are column flex boxes, so margins do not
//! collapse; list markers are glyph elements, with no `::marker`; tables are
//! grids, with no `display: table`; an image shares its line with text
//! beside it, since block-in-inline is not built.
//!
//! Rendering is synchronous, inside the attribute callback: web-core renders
//! from a microtask only because its parser loads lazily. Each render
//! reconciles against the previous parse and keeps the elements of the
//! unchanged leading blocks, which is what web-core's incremental append buys,
//! without its cut at the last line break and its flush timer.
//!
//! All three events are dispatched at the host not bubbling and composed
//! (ruled 2026-10-14), following native's custom events. web-core's
//! `bubbles: true` is not followed: its event names are ones no `ReactLynx`
//! handler hears, so its flags are unobservable. A paragraph is one box here,
//! so a tap on link text finds its anchor through the text index at the tap
//! point. `tap` is observed per instance, so a page with no markdown and no
//! tap listener pays nothing for the component's definition. The UI methods
//! answer the typings' shapes where web-core answers the bare value, and
//! `getContent`'s `end` is web-core's inclusive one
//! (`docs/tracking/deviations.md`).
//!
//! Per-element state goes when the host is freed, not when it is
//! disconnected: a removed element can come back with its shadow tree.
//!
//! Deferred: the typewriter animation and its methods (a follow-up over the
//! document's component timers); truncation (a clamp across many paragraphs,
//! which per-paragraph `text-maxline` cannot express); `markdown-effect` (no
//! `background-clip: text`); selection attributes and methods (no selection
//! model); and native-only attributes web-core does not read.

mod build;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod card_tests;
mod methods;
pub(super) mod parse;
mod rendered;
pub(super) mod style;
#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::rc::Rc;

use rustc_hash::FxHashMap;
use terminus::link::event::{ElementEvent, EventPhase};
use terminus::link::{
    CustomElement, MethodCall, MethodError, MethodOutcome, NodeId, ShadowRootMode, ShadowSheet,
};

use self::build::{Builder, IMAGE_TAG, Newlines};
use super::{ComponentDetail, ComponentEvents, InvalidParams, LynxDocument};

pub(super) const MARKDOWN_TAG: &str = "markdown";
pub(super) const X_MARKDOWN_TAG: &str = "x-markdown";
const CONTENT_ATTRIBUTE: &str = "content";
const CONTENT_RANGE_ATTRIBUTE: &str = "content-range";
const CONTENT_ID_ATTRIBUTE: &str = "content-id";
const MARKDOWN_STYLE_ATTRIBUTE: &str = "markdown-style";

const TAP_EVENT: &str = "tap";
const ROOT_ID: &str = "markdown-root";
const ROOT_CLASS: &str = "markdown-body";
const MARKDOWN_STYLE_SHEET: usize = 1;

#[cfg(test)]
const RENDERED_TEXT_METHOD: &str = "renderedText";
#[cfg(test)]
const STATE_COUNT_METHOD: &str = "stateCount";

pub(super) const UA_RULES: &str = "\
markdown, x-markdown { display: flex; flex-direction: column; align-items: stretch; color: inherit; }
markdown::part(root), x-markdown::part(root) { width: 100%; }
";

const SHADOW_RULES: &str = r#"
/* HTML §15.3.6 (sections and headings): font sizes and weight. */
:where(h1) { font-size: 2em; }
:where(h2) { font-size: 1.5em; }
:where(h3) { font-size: 1.17em; }
:where(h5) { font-size: 0.83em; }
:where(h6) { font-size: 0.67em; }
:where(h1, h2, h3, h4, h5, h6, th) { font-weight: bold; }
/* HTML §15.3.4 (phrasing content): strong, em, s, code. */
:where(strong) { font-weight: bolder; }
:where(em) { font-style: italic; }
:where(s) { text-decoration: line-through; }
/* HTML §15.3.3 and §15.3.8: blockquote's indent, the lists' 40px
   padding the outside marker sits in, pre's monospace. */
:where(blockquote) { margin: 1em 40px; }
:where(ul, ol) { padding-left: 40px; }
:where(pre) { font-family: monospace; }
/* HTML §15.3.9 (tables): 2px border-spacing, between the cells and around
   them, here the grid's gap and padding; 1px cell padding; th centred. */
:where(th, td) { padding: 1px; }
:where(th) { text-align: center; }
/* HTML §15.3.10 (hr): a 1px inset border around nothing. `margin: 0.5em
   auto` is `0.5em 0`: auto inline margins on a stretched flex item would
   shrink it to nothing. */
:where(hr) { display: flex; height: 0; margin: 0.5em 0; border: 1px inset; color: gray; }

/* The boxes: block containers are column flex boxes; text holders are
   block containers, one inline formatting context each; phrasing elements
   are inline boxes in it (a flex parent blockifies one into a block
   container of its own), an image an atomic inline; the table a grid of
   its cells. */
:where(blockquote, ul, ol, li, pre) { display: flex; flex-direction: column; }
:where(p, h1, h2, h3, h4, h5, h6, th, td, md-line, md-marker) { display: block; }
:where(a, strong, em, s, code, span, image) { display: inline; }
:where(table) { display: grid; align-self: flex-start; gap: 2px; padding: 2px; }
:where(thead, tbody, tr, slot) { display: contents; }
/* The marker: the browser's outside ::marker, at the item's start edge. */
:where(li) { position: relative; }
:where(md-marker) { position: absolute; top: 0; right: 100%; padding-right: 0.5em; text-wrap-mode: nowrap; }
/* br: its line break, generated as raw-text generates its run. */
:where(br) { display: inline; content: "\A"; white-space-collapse: preserve-breaks; }

/* htmlTemplates.ts:284-290; display: block is a column flex box. */
.markdown-body {
  display: flex; flex-direction: column;
  line-height: 1.4; color: inherit; word-break: break-word; position: relative;
}
/* :291-293. */
.markdown-body p { margin: 0 0 0.75em 0; }
/* :294-301. */
.markdown-body h1, .markdown-body h2, .markdown-body h3,
.markdown-body h4, .markdown-body h5, .markdown-body h6 { margin: 0.8em 0 0.4em 0; }
/* :302-305. */
.markdown-body ul, .markdown-body ol { margin: 0 0 0.75em 1.5em; }
/* :306-312; overflow: auto is overflow-x: scroll, the block axis hidden. */
.markdown-body pre {
  margin: 0 0 0.75em 0; padding: 8px 12px; border-radius: 6px; background: #f6f8fa;
  overflow-x: scroll; overflow-y: hidden;
}
/* :313-316. */
.markdown-body code {
  font-family: ui-monospace, SFMono-Regular, SFMono, Menlo, Consolas, "Liberation Mono", monospace;
}
/* :317-320; display: block, under HTML's pre (white-space: pre, here its
   two longhands), which keeps the code's spaces, tabs and line breaks and
   sizes to its longest line so pre scrolls it. */
.markdown-body pre code {
  display: block; padding: 0;
  white-space-collapse: preserve; text-wrap-mode: nowrap; align-self: flex-start;
}
/* :321-325, for the engine's image: height: auto is the default, and
   web-core's display: block is not taken (block-in-inline is not built, so
   an image stays an atomic box in its line). */
.markdown-body image { max-width: 100%; }
/* :326-329; web-core's inline-block is an inline box here, whose slotted
   view, a block-level box among inline content, is the atomic inline. */
.markdown-body .md-inline-view { display: inline; vertical-align: baseline; }
/* :358-361. */
.markdown-body a { color: #0366d6; text-decoration: underline; }
"#;

pub(super) fn define(document: &mut LynxDocument, events: ComponentEvents) {
    let markdown: Rc<dyn CustomElement<()>> = Rc::new(Markdown::new(events));
    document.define_shared(MARKDOWN_TAG, Rc::clone(&markdown));
    document.define_shared(X_MARKDOWN_TAG, markdown);
}

struct Markdown {
    events: ComponentEvents,
    states: RefCell<FxHashMap<NodeId, State>>,
    shadow_sheets: OnceCell<[ShadowSheet; 2]>,
}

#[derive(Default)]
struct State {
    root: Option<NodeId>,
    tree: parse::MarkdownTree,
    elements: Vec<NodeId>,
    range: Option<(usize, usize)>,
    css: String,
    newlines: FxHashMap<NodeId, Newlines>,
}

impl Markdown {
    fn new(events: ComponentEvents) -> Self {
        Self {
            events,
            states: RefCell::new(FxHashMap::default()),
            shadow_sheets: OnceCell::new(),
        }
    }

    fn take_state(&self, element: NodeId) -> State {
        self.states
            .borrow_mut()
            .remove(&element)
            .unwrap_or_default()
    }

    fn put_state(&self, element: NodeId, state: State) {
        self.states.borrow_mut().insert(element, state);
    }

    fn render(&self, document: &mut LynxDocument, element: NodeId, state: &mut State) {
        let Some(root) = state.root.or_else(|| markdown_root(document, element)) else {
            return;
        };
        state.root = Some(root);
        let content = attribute(document, element, CONTENT_ATTRIBUTE)
            .map(Cow::into_owned)
            .unwrap_or_default();
        let parsed = if content.is_empty() {
            parse::MarkdownTree::default()
        } else {
            parse::parse(&content, state.range)
        };
        let kept = state
            .tree
            .blocks
            .iter()
            .zip(&parsed.blocks)
            .take_while(|(old, new)| old == new)
            .count()
            .min(state.elements.len());
        for stale in state.elements.drain(kept..) {
            build::forget(document, &mut state.newlines, stale);
            if document.get(stale).is_some() {
                document.drop_subtree(stale);
            }
        }
        let mut builder = Builder {
            document,
            newlines: &mut state.newlines,
        };
        for block in &parsed.blocks[kept..] {
            let built = builder.block(root, block, 0, false);
            state.elements.push(built);
        }
        state.tree = parsed;
        if !content.is_empty() {
            self.events.queue_detailed(
                element,
                "parseEnd",
                ComponentDetail::Id {
                    id: content_id(document, element),
                },
            );
        }
    }

    fn tap(&self, document: &LynxDocument, element: NodeId, target: NodeId, x: f32, y: f32) {
        let Some(root) = markdown_root(document, element) else {
            return;
        };
        if let Some(anchor) = closest(document, target, root, "a") {
            self.queue_link(document, element, anchor);
            return;
        }
        if let Some(image) = closest(document, target, root, IMAGE_TAG) {
            let url = attribute(document, image, "src")
                .map(Cow::into_owned)
                .unwrap_or_default();
            self.events.queue_detailed(
                element,
                "imageTap",
                ComponentDetail::Url {
                    url,
                    content_id: content_id(document, element),
                },
            );
            return;
        }
        if let Some(anchor) = anchor_at(document, target, terminus::link::Point2D::new(x, y)) {
            self.queue_link(document, element, anchor);
        }
    }

    fn queue_link(&self, document: &LynxDocument, element: NodeId, anchor: NodeId) {
        let url = attribute(document, anchor, "href")
            .map(Cow::into_owned)
            .unwrap_or_default();
        self.events.queue_detailed(
            element,
            "link",
            ComponentDetail::UrlContent {
                url,
                content: text_content(document, anchor),
                content_id: content_id(document, element),
            },
        );
    }
}

impl CustomElement<()> for Markdown {
    fn observed_attributes(&self) -> Vec<String> {
        [
            CONTENT_ATTRIBUTE,
            MARKDOWN_STYLE_ATTRIBUTE,
            CONTENT_ID_ATTRIBUTE,
            CONTENT_RANGE_ATTRIBUTE,
        ]
        .map(str::to_owned)
        .to_vec()
    }

    fn observed_events(&self) -> &'static [&'static str] {
        &[TAP_EVENT]
    }

    fn freed(&self, element: NodeId) {
        self.states.borrow_mut().remove(&element);
    }

    fn constructed(&self, document: &mut LynxDocument, element: NodeId) {
        let shadow = document.attach_shadow(element, ShadowRootMode::Open);
        let [rules, markdown_style] = self.shadow_sheets.get_or_init(|| {
            [
                document.parse_engine_shadow_stylesheet(SHADOW_RULES),
                document.parse_shadow_stylesheet(""),
            ]
        });
        document.add_shadow_sheet(shadow, rules);
        document.add_shadow_sheet(shadow, markdown_style);
        let root = document.create_element("div", ());
        document.set_id_attribute(root, Some(ROOT_ID));
        document.set_attribute(root, "part", "root");
        document.set_classes(root, ROOT_CLASS);
        document.append_child(shadow, root);
        self.put_state(
            element,
            State {
                root: Some(root),
                ..State::default()
            },
        );
    }

    fn attribute_changed_callback(
        &self,
        document: &mut LynxDocument,
        element: NodeId,
        name: &str,
        _old: Option<&str>,
        new: Option<&str>,
    ) {
        let mut state = self.take_state(element);
        match name {
            CONTENT_ATTRIBUTE => self.render(document, element, &mut state),
            CONTENT_RANGE_ATTRIBUTE => {
                match parse::parse_content_range(new) {
                    parse::ContentRangeUpdate::Clear => state.range = None,
                    parse::ContentRangeUpdate::Set(start, end) => state.range = Some((start, end)),
                    parse::ContentRangeUpdate::Keep => {}
                }
                self.render(document, element, &mut state);
            }
            MARKDOWN_STYLE_ATTRIBUTE => {
                let css = style::parse_markdown_style(new.unwrap_or_default()).css;
                if css != state.css
                    && let Some(shadow) = document.shadow_root(element)
                {
                    document.replace_shadow_stylesheet(shadow, MARKDOWN_STYLE_SHEET, &css);
                    state.css = css;
                }
            }
            _ => {}
        }
        self.put_state(element, state);
    }

    fn handle_event(
        &self,
        document: &mut LynxDocument,
        element: NodeId,
        event: &mut ElementEvent<'_>,
    ) {
        if event.type_name() != TAP_EVENT {
            return;
        }
        let Some(terminus::link::Point2D { x, y, .. }) = event.detail().position() else {
            return;
        };
        let target = event.target();
        if event.phase() == EventPhase::Bubbling
            && document.shadow_root(element).is_some()
            && document.shadow_root_of(target) == document.shadow_root(element)
        {
            self.tap(document, element, target, x, y);
        }
    }

    fn invoke(
        &self,
        document: &mut LynxDocument,
        element: NodeId,
        call: MethodCall<'_>,
    ) -> MethodOutcome {
        let states = self.states.borrow();
        let empty = FxHashMap::default();
        let newlines = states.get(&element).map_or(&empty, |state| &state.newlines);
        let root = markdown_root(document, element);
        let answer = match (call.name, root) {
            ("getContent", _) => methods::get_content(document, element, call.params).map(Some),
            ("getImages", Some(root)) => Ok(Some(methods::get_images(document, root))),
            ("getParseResult", Some(root)) => {
                methods::get_parse_result(document, element, root, newlines, call.params).map(Some)
            }
            ("getTextBoundingRect", Some(root)) => {
                methods::get_text_bounding_rect(document, element, root, newlines, call.params)
            }
            ("getCharIndexByPoint", Some(root)) => {
                methods::get_char_index_by_point(document, element, root, newlines, call.params)
            }
            #[cfg(test)]
            (STATE_COUNT_METHOD, _) => {
                let mut record = String::new();
                crate::main::record::write_record_field(&mut record, &states.len().to_string());
                Ok(Some(record))
            }
            #[cfg(test)]
            (RENDERED_TEXT_METHOD, Some(root)) => {
                let text = rendered::text_units(document, root, newlines);
                let mut record = String::new();
                crate::main::record::write_record_field(
                    &mut record,
                    &String::from_utf16_lossy(&text),
                );
                Ok(Some(record))
            }
            _ => return MethodOutcome::NotFound,
        };
        match answer {
            Ok(Some(fields)) => MethodOutcome::Data(fields),
            Ok(None) => MethodOutcome::Failed(MethodError::Operation),
            Err(InvalidParams) => MethodOutcome::Failed(MethodError::InvalidParams),
        }
    }
}

fn markdown_root(document: &LynxDocument, element: NodeId) -> Option<NodeId> {
    let shadow = document.shadow_root(element)?;
    document
        .get(shadow)?
        .children()
        .find(|child| child.is_element())
        .map(terminus::link::Node::id)
}

fn attribute<'a>(document: &'a LynxDocument, element: NodeId, name: &str) -> Option<Cow<'a, str>> {
    document.get(element).and_then(|node| node.attribute(name))
}

fn content_id(document: &LynxDocument, element: NodeId) -> Option<String> {
    attribute(document, element, CONTENT_ID_ATTRIBUTE).map(Cow::into_owned)
}

fn closest(document: &LynxDocument, node: NodeId, root: NodeId, tag: &str) -> Option<NodeId> {
    let mut current = Some(node);
    while let Some(id) = current {
        if id == root {
            return None;
        }
        let node = document.get(id)?;
        if node.tag_name() == Some(tag) {
            return Some(id);
        }
        current = node.parent_id();
    }
    None
}

fn anchor_at(
    document: &LynxDocument,
    target: NodeId,
    point: terminus::link::Point2D<f32>,
) -> Option<NodeId> {
    let paragraph = document.paragraph_of(target)?;
    let origin = methods::content_origin(document, paragraph)?;
    let unit = document.text_index_at_point(paragraph, point - origin)?;
    let mut best: Option<(NodeId, usize)> = None;
    let mut stack = vec![paragraph];
    while let Some(id) = stack.pop() {
        let Some(node) = document.get(id) else {
            continue;
        };
        if node.tag_name() == Some("a")
            && let Some(range) = document.inline_source_range(id)
            && range.contains(&unit)
            && best.is_none_or(|(_, len)| range.len() < len)
        {
            best = Some((id, range.len()));
        }
        stack.extend(node.child_ids().iter().copied());
    }
    best.map(|(anchor, _)| anchor)
}

fn text_content(document: &LynxDocument, element: NodeId) -> String {
    let mut text = String::new();
    let mut stack = vec![element];
    while let Some(id) = stack.pop() {
        let Some(node) = document.get(id) else {
            continue;
        };
        if node.is_text_node() {
            text.push_str(node.text().unwrap_or_default());
        }
        stack.extend(node.child_ids().iter().rev().copied());
    }
    text
}
