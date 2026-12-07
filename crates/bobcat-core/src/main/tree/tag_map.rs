//! The Lynx tags whose document element has another name.
//!
//! `svg` is the component `lynx-svg` in the document, because the tag `svg`
//! is left for the SVG element itself (ruled 2026-11-23). `input` and
//! `textarea` are `x-input` and `x-textarea`, web-core's element names (user
//! ruling 2026-11-26).
//!
//! As in web-core, one table serves element creation, the tag read and a
//! `StyleInfo` type selector. Nothing else is mapped, also as in web-core: a
//! selector query's selector and a stylesheet that arrives as text reach the
//! document unchanged, so the type selector `svg` finds no element and
//! `lynx-svg` does.
//!
//! The table is read both ways, so a page that creates `x-input` itself
//! reads `input` back. web-core answers `x-input-ng` there and native Lynx
//! the tag the element was created under (`docs/tracking/deviations.md`).

use super::{lynx_svg, text_field};

const TAGS: [(&str, &str); 3] = [
    ("svg", lynx_svg::SVG_TAG),
    ("input", text_field::INPUT_TAGS[0]),
    ("textarea", text_field::TEXTAREA_TAGS[0]),
];

#[must_use]
pub fn document_tag(lynx_tag: &str) -> &str {
    TAGS.iter()
        .find(|(lynx, _)| *lynx == lynx_tag)
        .map_or(lynx_tag, |&(_, document)| document)
}

pub(crate) fn lynx_tag(document_tag: &str) -> &str {
    TAGS.iter()
        .find(|(_, document)| *document == document_tag)
        .map_or(document_tag, |&(lynx, _)| lynx)
}

#[cfg(test)]
mod tests {
    use super::{TAGS, document_tag, lynx_tag};

    #[test]
    fn svg_input_and_textarea_are_the_mapped_tags() {
        assert_eq!(TAGS.len(), 3);
        assert_eq!(document_tag("svg"), "lynx-svg");
        assert_eq!(lynx_tag("lynx-svg"), "svg");
        assert_eq!(document_tag("input"), "x-input");
        assert_eq!(lynx_tag("x-input"), "input");
        assert_eq!(document_tag("textarea"), "x-textarea");
        assert_eq!(lynx_tag("x-textarea"), "textarea");
        for tag in [
            "view",
            "image",
            "x-svg",
            "SVG",
            "lynx-svg",
            "x-input",
            "x-input-ng",
            "x-textarea",
            "x-textarea-ng",
            "INPUT",
        ] {
            assert_eq!(document_tag(tag), tag);
        }
        for tag in [
            "view",
            "svg",
            "x-svg",
            "input",
            "textarea",
            "x-input-ng",
            "x-textarea-ng",
        ] {
            assert_eq!(lynx_tag(tag), tag);
        }
    }
}
