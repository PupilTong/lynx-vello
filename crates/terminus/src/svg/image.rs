//! SVG documents used as images: parsed by the host, drawn as an isolated
//! SVG document cascaded by stylo.
//!
//! A host turns a document's bytes into a [`VectorDocument`] with
//! `ImageEvent::parse_document`, on whatever thread it decodes bitmaps on:
//! the parsed [`XmlMarkup`] and the natural size the root's attributes give,
//! nothing that needs a document or fonts, so it is `Send + Sync`. On the
//! document thread, applying it ([`vector_image`]) builds an
//! [`IsolatedSvg`]: a `Document<()>` of its own whose document element holds
//! the one `svg` element (`Document::append_svg_markup`), with the SVG
//! user-agent sheet and [`IMAGE_SHEET`](super::ua) mounted, its styles
//! flushed. Its subtree is recorded with [`RootGroup::Recorded`] (an image's
//! root has no box to carry its own `opacity`, `clip-path`, mask and
//! `transform`) and its text shaped with the host document's `TextContext`,
//! so SVG glyphs come from the page's fonts and `@font-face` registrations.
//! The recording is then drawn as an inline root's is: planned into paint
//! items and group layers (`Document::plan_svg_image`) and painted by the
//! paint walk, with nothing culled, into the image's one display list. The
//! root is not a CSS box: the document is never laid out or rendered.
//!
//! Static SVGs do not drop that warmed `Document<()>`, its UA-mounted
//! `Stylist`, or its paint [`Scratch`] / [`FrameBuffers`] after drawing:
//! [`IsolatedSvgHost`] strips the `<svg>` subtree and any author `<style>`
//! sheets, updates the viewport and clock, and reuses the host for the next
//! SVG image. Animated SVGs keep their own `IsolatedSvg` in
//! `Document::animated_images` until their animations end.
//!
//! CSS inside the document applies: its `style` elements are author sheets
//! of the isolated document and its `style` attributes are inline styles,
//! both through stylo.
//!
//! The parse reads an element in no namespace as an SVG element, so markup
//! written without `xmlns` (`<svg viewBox="…">`) draws, as it did under the
//! engine's earlier converter; a browser refuses such a document as an
//! image. This is SVG-image policy, passed to the tree's XML parser
//! ([`XmlMarkup::parse`]), which has no default of its own. The root must
//! then be the SVG `svg` element ([`SvgError::NotSvg`]).

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use rustc_hash::FxHashMap;
use seldon::text::TextContext;

use super::SVG_TAG;
use super::attributes::{absolute_length, vector_sizes, view_box};
use super::record::{RootGroup, record};
#[cfg(test)]
use super::recording::Recording;
use super::text::shape;
use crate::paint::display_list::DisplayList;
use crate::paint::walker::{Scratch, walk_uncultured};
use crate::render::image::{NoImages, VectorImage};
use crate::style::device::Device;
use crate::tree::document::{Document, NodeId};
use crate::tree::xml::{XmlError, XmlItem, XmlMarkup, XmlNamespace};
use crate::visual::FrameBuffers;

#[derive(Clone, Debug)]
pub struct VectorDocument {
    markup: XmlMarkup,
    pub(crate) natural: (u32, u32),
}

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<VectorDocument>();
};

impl VectorDocument {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, SvgError> {
        let markup =
            XmlMarkup::parse(bytes, Some(XmlNamespace::Svg)).map_err(|error| match error {
                XmlError::ForeignRoot => SvgError::NotSvg,
                error => SvgError::Xml(error),
            })?;
        let XmlItem::Element {
            namespace: XmlNamespace::Svg,
            local_name: SVG_TAG,
            attributes,
        } = markup.item(0)
        else {
            return Err(SvgError::NotSvg);
        };
        let mut width = None;
        let mut height = None;
        let mut root_view_box = None;
        for &attribute in attributes {
            match markup.attribute(attribute) {
                ("width", value) => width = absolute_length(value),
                ("height", value) => height = absolute_length(value),
                ("viewBox", value) => root_view_box = view_box(value).map(|v| (v.w, v.h)),
                _ => {}
            }
        }
        let (natural, _viewport) = vector_sizes(width, height, root_view_box);
        Ok(Self { markup, natural })
    }
}

#[derive(Debug)]
pub(crate) enum SvgError {
    Xml(XmlError),
    NotSvg,
}

impl std::fmt::Display for SvgError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Xml(error) => error.fmt(formatter),
            Self::NotSvg => formatter.write_str("the root element is not <svg>"),
        }
    }
}

impl std::error::Error for SvgError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Xml(error) => Some(error),
            Self::NotSvg => None,
        }
    }
}

const MAX_POOLED_SVG_SLOTS: usize = 4096;

pub(crate) struct IsolatedSvg {
    document: Document<()>,
    root: NodeId,
}

impl IsolatedSvg {
    pub(crate) fn build(parsed: &VectorDocument, now: f64) -> Self {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a whole-px natural size, far below f32's integer range"
        )]
        let (width, height) = (parsed.natural.0 as f32, parsed.natural.1 as f32);
        let mut document = Document::new(
            Device::new(
                width,
                height,
                1.0,
                euclid::default::Size2D::new(width, height),
            ),
            "svg-image",
            (),
        );
        document.animations_mut().reset(now);
        document.add_svg_image_stylesheets();
        let parent = document.document_element().id();
        let root = document.append_svg_markup(parent, &parsed.markup, || ());
        document.flush_styles_with_damage_sink(&mut |_, _| {});
        Self { document, root }
    }

    #[cfg(test)]
    pub(crate) fn record(&self) -> Recording {
        record(&self.document, self.root, RootGroup::Recorded)
    }

    #[cfg(test)]
    pub(crate) fn image(&mut self, context: &mut Option<Box<TextContext>>) -> VectorImage {
        self.image_with(
            context,
            &mut Scratch::default(),
            &mut FrameBuffers::default(),
        )
    }

    pub(crate) fn image_with(
        &mut self,
        context: &mut Option<Box<TextContext>>,
        scratch: &mut Scratch,
        buffers: &mut FrameBuffers,
    ) -> VectorImage {
        let document = &mut self.document;
        let mut recording = record(document, self.root, RootGroup::Recorded);
        shape(&mut recording, context);
        let (viewport, aspect) = (recording.viewport, recording.aspect);
        document.keep_svg_recording(self.root, recording);
        let plan = document.plan_svg_image(self.root, std::mem::take(buffers));
        let mut scene = DisplayList::new();
        walk_uncultured(
            &mut scene,
            scratch,
            document,
            &plan,
            &document.images,
            &NoImages,
        );
        scratch.trim();
        *buffers = plan.into_buffers();
        buffers.trim();
        VectorImage::new(scene, viewport, aspect)
    }

    pub(crate) fn runs(&self) -> bool {
        self.document.has_active_animations()
    }
}

#[derive(Default)]
pub(crate) struct IsolatedSvgHost {
    document: Option<Document<()>>,
    scratch: Scratch,
    buffers: FrameBuffers,
}

impl IsolatedSvgHost {
    fn mount(&mut self, parsed: &VectorDocument, now: f64) -> IsolatedSvg {
        let Some(mut document) = self.document.take() else {
            return IsolatedSvg::build(parsed, now);
        };
        #[expect(
            clippy::cast_precision_loss,
            reason = "a whole-px natural size, far below f32's integer range"
        )]
        let (width, height) = (parsed.natural.0 as f32, parsed.natural.1 as f32);
        let current = document.viewport_size();
        #[expect(
            clippy::float_cmp,
            reason = "exact integer-derived viewport dimensions"
        )]
        if current.width != width || current.height != height {
            document.set_viewport_and_device_size(width, height);
        }
        document.animations_mut().reset(now);
        let parent = document.document_element().id();
        let root = document.append_svg_markup(parent, &parsed.markup, || ());
        document.flush_styles_with_damage_sink(&mut |_, _| {});
        IsolatedSvg { document, root }
    }

    fn recycle(&mut self, isolated: IsolatedSvg) {
        let IsolatedSvg { mut document, root } = isolated;
        document.drop_subtree(root);
        if document.arenas().slot_bound() > MAX_POOLED_SVG_SLOTS {
            return;
        }
        let had_author = document.style_engine_mut().clear_author_stylesheets();
        document.animations_mut().reset(0.0);
        document
            .arenas()
            .container_units_flag()
            .store(false, Ordering::Relaxed);
        let doc_element = document.document_element().id();
        if let Some(node) = document.get(doc_element) {
            node.clear_reset_styling_flags();
        }
        if had_author {
            document.mark_subtree_dirty(doc_element);
            document.style_engine().stylist().rule_tree().maybe_gc();
        }
        self.document = Some(document);
    }

    pub(crate) fn build_image(
        &mut self,
        parsed: &VectorDocument,
        now: f64,
        context: &mut Option<Box<TextContext>>,
    ) -> (VectorImage, Option<IsolatedSvg>) {
        let mut isolated = self.mount(parsed, now);
        let image = isolated.image_with(context, &mut self.scratch, &mut self.buffers);
        if isolated.runs() {
            (image, Some(isolated))
        } else {
            self.recycle(isolated);
            (image, None)
        }
    }
}

#[derive(Default)]
pub(crate) struct AnimatedImages {
    entries: FxHashMap<Arc<str>, AnimatedImage>,
}

struct AnimatedImage {
    isolated: IsolatedSvg,
    drawn: Cell<bool>,
}

impl AnimatedImages {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn remove(&mut self, source: &str) {
        if self.entries.remove(source).is_some() && self.entries.is_empty() {
            *self = Self::default();
        }
    }
}

impl<T> Document<T> {
    fn image_in_use(&self, source: &str, animated: &AnimatedImage) -> bool {
        animated.drawn.get() || self.images.presenters(source) > 0
    }

    pub(crate) fn animated_images_run(&self) -> bool {
        !self.animated_images.is_empty()
            && self
                .animated_images
                .entries
                .iter()
                .any(|(source, animated)| self.image_in_use(source, animated))
    }

    pub(crate) fn note_drawn_images(&self, draws: &[crate::paint::compose::VectorDraw]) -> bool {
        if self.animated_images.is_empty() {
            return false;
        }
        for (source, animated) in &self.animated_images.entries {
            let key = self.images.vector_key(source);
            animated
                .drawn
                .set(key.is_some_and(|key| draws.iter().any(|draw| draw.key == key)));
        }
        self.animated_images_run()
    }

    pub(crate) fn apply_image_event(
        &mut self,
        event: &crate::render::image::ImageEvent,
    ) -> Option<crate::render::image::ImageStatus> {
        let now = self.animations().now();
        let mut running = None;
        let applied = {
            let (images, context, host_slot) = self.image_apply_parts();
            images.apply(event, |parsed| {
                let host = host_slot.get_or_insert_with(|| Box::new(IsolatedSvgHost::default()));
                let (image, isolated) = host.build_image(parsed, now, context);
                running = isolated;
                image
            })
        };
        if let (Some(isolated), Some(_), Some(source)) = (running, applied, event.source()) {
            self.animated_images.entries.insert(
                Arc::clone(source),
                AnimatedImage {
                    isolated,
                    drawn: Cell::new(false),
                },
            );
        }
        applied
    }

    pub(crate) fn forget_animated_image(&mut self, source: &str) {
        if !self.animated_images.is_empty() && !self.images.knows(source) {
            self.animated_images.remove(source);
        }
    }
}

impl<T: Sync> Document<T> {
    pub(crate) fn advance_animated_images(
        &mut self,
        now: f64,
        tick: &mut crate::style::animation::AnimationTick,
    ) {
        let mut table = std::mem::take(&mut self.animated_images);
        let mut host = self.svg_image_host.take();
        table.entries.retain(|source, animated| {
            if !self.image_in_use(source, animated) {
                return true;
            }
            let moved = animated.isolated.document.advance_animations(now);
            if moved.restyled > 0 {
                let host = host.get_or_insert_with(|| Box::new(IsolatedSvgHost::default()));
                let image = animated.isolated.image_with(
                    &mut self.layout_state_mut().text_context,
                    &mut host.scratch,
                    &mut host.buffers,
                );
                self.images.replace_vector(source, image);
                self.note_visual_mutation();
                tick.restyled += moved.restyled;
            }
            let runs = animated.isolated.runs();
            tick.needs_next_frame |= runs;
            runs
        });
        self.svg_image_host = host;
        if table.entries.is_empty() {
            table = AnimatedImages::default();
        }
        self.animated_images = table;
    }
}

#[cfg(test)]
pub(crate) fn vector_image(
    parsed: &VectorDocument,
    context: &mut Option<Box<TextContext>>,
) -> VectorImage {
    IsolatedSvg::build(parsed, 0.0).image(context)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::sync::Arc;

    use crate::render::image::{DocumentKind, ImageEvent};
    use crate::render::picture::PictureKey;
    use crate::test_common::Doc;
    use crate::tree::document::NodeId;

    const SVG_OPEN: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20">"#;

    fn presented(source: &str, svg: &str) -> (Doc, NodeId) {
        let mut doc = Doc::with_css("image { display: flex; width: 40px; height: 40px; }");
        let node = doc.el(doc.root, "image");
        let event =
            ImageEvent::parse_document(Arc::from(source), svg.as_bytes(), DocumentKind::Svg);
        doc.dom.apply_image_events(&[event]);
        let natural = doc.dom.request_image(source).natural_size();
        doc.dom
            .set_picture(node, Some((PictureKey::Url(Arc::from(source)), natural)));
        doc.dom.render();
        (doc, node)
    }

    fn key(doc: &Doc, source: &str) -> u64 {
        doc.dom
            .images
            .vector_key(source)
            .expect("a settled vector image")
    }

    const FADING: &str = r#"<style>
          @keyframes paint { from { fill: #ff0000; } to { fill: #0000ff; } }
          rect { animation: paint 1s linear; }
        </style><rect width="20" height="20"/></svg>"#;

    #[test]
    fn an_image_that_cannot_change_keeps_no_document() {
        for body in [
            r#"<rect width="20" height="20" fill="red"/></svg>"#,
            r#"<style>@keyframes unused { to { fill: blue; } }</style>
               <rect width="20" height="20" fill="red"/></svg>"#,
            r#"<rect width="20" height="20" fill="red">
                 <animate attributeName="fill" to="blue" dur="1s"/></rect></svg>"#,
        ] {
            let (doc, _) = presented("app:///still.svg", &format!("{SVG_OPEN}{body}"));
            assert!(doc.dom.animated_images.is_empty(), "{body}");
            assert!(!doc.dom.has_active_animations(), "{body}");
        }
    }

    #[test]
    fn an_animated_image_ticks_with_the_host_and_ends() {
        let source = "app:///fading.svg";
        let (mut doc, _) = presented(source, &format!("{SVG_OPEN}{FADING}"));
        assert!(!doc.dom.animated_images.is_empty(), "kept while it runs");
        assert!(doc.dom.has_active_animations());
        assert!(doc.dom.commit().needs_main_ticks());
        doc.dom.advance_animations(0.0);
        let mut previous = key(&doc, source);
        for now in [0.25, 0.5] {
            let tick = doc.dom.advance_animations(now);
            assert!(
                tick.needs_next_frame && tick.restyled > 0,
                "{now}: {tick:?}"
            );
            assert!(doc.dom.needs_render(), "{now}: the host owes a repaint");
            let next = key(&doc, source);
            assert_ne!(next, previous, "{now}");
            previous = next;
            assert!(doc.dom.commit().needs_main_ticks());
        }
        let tick = doc.dom.advance_animations(2.0);
        assert!(!tick.needs_next_frame, "{tick:?}");
        assert!(doc.dom.animated_images.is_empty(), "dropped at its end");
        let ended = key(&doc, source);
        assert!(!doc.dom.commit().needs_main_ticks());
        doc.dom.advance_animations(3.0);
        assert_eq!(key(&doc, source), ended, "the last image stays");
    }

    #[test]
    fn an_animated_image_nothing_uses_is_not_ticked() {
        let source = "app:///fading.svg";
        let (mut doc, node) = presented(source, &format!("{SVG_OPEN}{FADING}"));
        doc.dom.advance_animations(0.0);
        doc.dom.set_picture(node, None);
        assert!(!doc.dom.commit().needs_main_ticks(), "nothing uses it");
        assert!(!doc.dom.has_active_animations());
        let unused = key(&doc, source);
        let tick = doc.dom.advance_animations(0.5);
        assert!(!tick.needs_next_frame);
        assert_eq!(key(&doc, source), unused, "not ticked");
        let natural = doc.dom.request_image(source).natural_size();
        doc.dom
            .set_picture(node, Some((PictureKey::Url(Arc::from(source)), natural)));
        doc.dom.commit();
        assert!(doc.dom.has_active_animations());
        doc.dom.advance_animations(0.6);
        assert_ne!(key(&doc, source), unused, "ticked again once used");
    }

    #[test]
    fn a_synthetic_source_takes_its_document_with_it() {
        let mut doc = Doc::with_css("image { display: flex; width: 40px; height: 40px; }");
        let node = doc.el(doc.root, "image");
        let markup = format!("{SVG_OPEN}{FADING}");
        let source = doc
            .dom
            .insert_image_document(markup.as_bytes(), DocumentKind::Svg);
        doc.dom
            .set_picture(node, Some((PictureKey::Url(Arc::clone(&source)), None)));
        let events: Vec<_> = doc
            .dom
            .take_document_requests()
            .into_iter()
            .map(|(source, bytes, kind)| ImageEvent::parse_document(source, &bytes, kind))
            .collect();
        doc.dom.apply_image_events(&events);
        assert!(!doc.dom.animated_images.is_empty());
        doc.dom.set_picture(node, None);
        assert!(!doc.dom.images.knows(&source));
        assert!(doc.dom.animated_images.is_empty());
    }

    const AHEM: &[u8] = include_bytes!("../../../seldon/tests/fixtures/Ahem.ttf");

    fn assert_matches_fresh(doc: &mut Doc, source: &str, svg: &str) {
        let parsed = super::VectorDocument::parse(svg.as_bytes()).expect("valid svg");
        let fresh = super::IsolatedSvg::build(&parsed, doc.dom.animations().now())
            .image(&mut doc.dom.layout_state_mut().text_context);
        let (_, _, resolved) = doc
            .dom
            .images
            .resolve(source)
            .expect("image should be ready");
        let pooled = resolved.expect("vector image");
        assert_eq!(pooled.viewport(), fresh.viewport(), "{source}: viewport");
        assert_eq!(pooled.aspect(), fresh.aspect(), "{source}: aspect");
        pooled.scene().assert_bit_identical(fresh.scene(), source);
    }

    fn assert_pooled_host_clean(doc: &Doc) {
        let host = doc
            .dom
            .svg_image_host
            .as_deref()
            .expect("pooled host present");
        let pooled_doc = host.document.as_ref().expect("warmed document present");
        assert_eq!(
            pooled_doc.arenas().live_elements(),
            1,
            "only document_element remains live"
        );
        assert_eq!(pooled_doc.document_element().child_ids(), []);
        assert!(pooled_doc.svg_roots.is_empty());
        assert_eq!(
            pooled_doc
                .style_engine()
                .stylist()
                .sheet_count(stylo::stylesheets::Origin::Author),
            0,
            "no author stylesheets leak across SVGs"
        );
        assert_eq!(
            pooled_doc
                .style_engine()
                .stylist()
                .sheet_count(stylo::stylesheets::Origin::UserAgent),
            2,
            "both SVG UA sheets stay mounted"
        );
        assert!(pooled_doc.animations().is_empty());
    }

    #[test]
    fn non_svg_events_allocate_no_isolated_svg_host() {
        let mut doc = Doc::new();
        doc.dom.apply_image_events(&[
            ImageEvent::Loaded {
                source: Arc::from("app:///a.png"),
                width: 10,
                height: 10,
                animated: false,
            },
            ImageEvent::Failed {
                source: Arc::from("app:///missing.svg"),
            },
        ]);
        assert!(
            doc.dom.svg_image_host.is_none(),
            "raster and failed events do not allocate IsolatedSvgHost"
        );
    }

    #[test]
    fn pooled_isolated_svg_matches_fresh_build_bit_for_bit_with_zero_bleed() {
        let mut doc = Doc::new();
        assert_eq!(
            doc.dom
                .register_fonts(seldon::text::FontBlob::from_static(AHEM)),
            1
        );

        let cases: &[(&str, &str)] = &[
            (
                "app:///1-styled-root-100.svg",
                r#"<svg viewBox="0 0 100 100">
                    <style>
                        :root { color: rgb(255, 0, 0); --brand: rgb(0, 255, 0); font-size: 36px; }
                        :root:empty { fill: yellow; }
                        rect { fill: rgb(255, 0, 0) !important; }
                        @keyframes unused { to { fill: purple; } }
                    </style>
                    <rect id="r" width="100" height="100"/>
                </svg>"#,
            ),
            (
                "app:///2-plain-24.svg",
                r#"<svg viewBox="0 0 24 24"><rect width="24" height="24"/></svg>"#,
            ),
            (
                "app:///3-var-current-color-24.svg",
                r#"<svg width="24" height="24" viewBox="0 0 24 24">
                    <rect width="24" height="24" fill="var(--brand, rgb(0, 0, 0))"/>
                    <circle cx="12" cy="12" r="4" fill="currentColor"/>
                    <text x="2" y="16">ab</text>
                </svg>"#,
            ),
            (
                "app:///4-use-inline-style-48x32.svg",
                r##"<svg width="48" height="32" viewBox="0 0 48 32">
                    <defs>
                        <rect id="r" width="10" height="10" style="fill: rgb(10, 20, 30); opacity: 0.5"/>
                    </defs>
                    <use href="#r" x="5" y="5"/>
                    <text x="0" y="20">hi</text>
                </svg>"##,
            ),
            (
                "app:///5-stale-id-check-48x32.svg",
                r##"<svg width="48" height="32" viewBox="0 0 48 32">
                    <use href="#r" x="0" y="0"/>
                    <text x="0" y="20">hi</text>
                </svg>"##,
            ),
            (
                "app:///6-styled-16.svg",
                r#"<svg width="16" height="16">
                    <style>circle { fill: rgb(12, 34, 56); }</style>
                    <circle cx="8" cy="8" r="6"/>
                </svg>"#,
            ),
            (
                "app:///7-unstyled-same-size-16.svg",
                r#"<svg width="16" height="16"><circle cx="8" cy="8" r="6"/></svg>"#,
            ),
            (
                "app:///8-custom-font-size-and-transform.svg",
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 32 32">
                    <g transform="translate(4 6)"><path d="M0 0 L10 10 Z" fill="rgb(7, 8, 9)"/></g>
                </svg>"#,
            ),
        ];

        for &(source, svg) in cases {
            let event =
                ImageEvent::parse_document(Arc::from(source), svg.as_bytes(), DocumentKind::Svg);
            doc.dom.apply_image_events(&[event]);
            assert_matches_fresh(&mut doc, source, svg);
            assert_pooled_host_clean(&doc);
        }
    }

    #[test]
    fn pooled_host_resets_clock_without_clamping_and_interleaves_with_animated_svgs() {
        let mut doc = Doc::with_css("image { display: flex; width: 40px; height: 40px; }");
        let anim_node = doc.el(doc.root, "image");
        let anim_src = "app:///anim.svg";
        let anim_svg = format!("{SVG_OPEN}{FADING}");
        let anim_event =
            ImageEvent::parse_document(Arc::from(anim_src), anim_svg.as_bytes(), DocumentKind::Svg);
        doc.dom.advance_animations(5.0);
        doc.dom.apply_image_events(&[anim_event]);
        let natural = doc.dom.request_image(anim_src).natural_size();
        doc.dom.set_picture(
            anim_node,
            Some((PictureKey::Url(Arc::from(anim_src)), natural)),
        );
        doc.dom.render();
        assert!(!doc.dom.animated_images.is_empty());
        doc.dom.advance_animations(5.0);

        let still_src = "app:///still.svg";
        let still_svg = r#"<svg width="30" height="30"><rect width="30" height="30" fill="rgb(1, 2, 3)"/></svg>"#;
        let still_event = ImageEvent::parse_document(
            Arc::from(still_src),
            still_svg.as_bytes(),
            DocumentKind::Svg,
        );
        doc.dom.apply_image_events(&[still_event]);
        assert_matches_fresh(&mut doc, still_src, still_svg);
        assert_pooled_host_clean(&doc);

        let tick = doc.dom.advance_animations(5.5);
        assert!(tick.needs_next_frame && tick.restyled > 0);
        assert_pooled_host_clean(&doc);

        let mut host = super::IsolatedSvgHost::default();
        let parsed_anim = super::VectorDocument::parse(anim_svg.as_bytes()).expect("parses");
        let (at_ten, running_at_ten) = host.build_image(&parsed_anim, 10.0, &mut None);
        assert!(running_at_ten.is_some());
        drop(running_at_ten);
        let parsed_still = super::VectorDocument::parse(still_svg.as_bytes()).expect("parses");
        let (_, still_running) = host.build_image(&parsed_still, 10.0, &mut None);
        assert!(still_running.is_none());
        let (at_zero, running_at_zero) = host.build_image(&parsed_anim, 0.0, &mut None);
        assert!(running_at_zero.is_some());
        let fresh_t0 = super::IsolatedSvg::build(&parsed_anim, 0.0).image(&mut None);
        at_zero
            .scene()
            .assert_bit_identical(fresh_t0.scene(), "clock reset back to 0.0");
        at_ten
            .scene()
            .assert_bit_identical(fresh_t0.scene(), "initial frame at 10.0");
    }

    #[test]
    fn oversized_svg_drops_bloated_arena_and_trims_scratch_capacities() {
        let mut doc = Doc::new();
        let mut big = String::from(r#"<svg width="200" height="200" viewBox="0 0 200 200">"#);
        for i in 0..4500 {
            use std::fmt::Write;
            let _ = write!(
                big,
                r#"<rect x="{}" y="0" width="1" height="1" fill="rgb(1,2,3)"/>"#,
                i % 200
            );
        }
        big.push_str("</svg>");

        let big_src = "app:///huge.svg";
        let big_event =
            ImageEvent::parse_document(Arc::from(big_src), big.as_bytes(), DocumentKind::Svg);
        doc.dom.apply_image_events(&[big_event]);
        assert_matches_fresh(&mut doc, big_src, &big);

        let host = doc
            .dom
            .svg_image_host
            .as_deref()
            .expect("host exists after SVG");
        assert!(
            host.document.is_none(),
            "oversized SVG document (> MAX_POOLED_SVG_SLOTS) is dropped rather than pinned"
        );
        let (item_plan_cap, layer_bounds_cap) = host.scratch.capacities();
        assert!(
            item_plan_cap * std::mem::size_of::<Option<crate::kurbo::Affine>>() <= 64 * 1024 + 64,
            "Scratch::item_plan capacity was trimmed after oversized SVG: {item_plan_cap}"
        );
        assert!(
            layer_bounds_cap * std::mem::size_of::<crate::kurbo::Rect>() <= 64 * 1024 + 64,
            "Scratch::layer_bounds capacity was trimmed: {layer_bounds_cap}"
        );

        let small_src = "app:///small-after-huge.svg";
        let small_svg = r#"<svg width="12" height="12"><rect width="12" height="12"/></svg>"#;
        let small_event = ImageEvent::parse_document(
            Arc::from(small_src),
            small_svg.as_bytes(),
            DocumentKind::Svg,
        );
        doc.dom.apply_image_events(&[small_event]);
        assert_matches_fresh(&mut doc, small_src, small_svg);
        assert_pooled_host_clean(&doc);
    }
}
