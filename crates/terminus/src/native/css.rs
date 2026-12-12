//! The paint longhands a native element host receives as CSS text.
//!
//! The list holds what a platform needs to paint a box and flow inline text
//! inside the box the engine sized. It leaves out every property the engine's
//! layout already resolved (sizes, insets, margins, position, display, flex,
//! grid, alignment, order), because the host receives the used geometry as a
//! frame, and every Lynx-only longhand. The longhands are named by stylo's
//! `LonghandId`, so a renamed or removed one fails to compile, and each value
//! is stylo's own computed-value serialization, the one
//! `Document::computed_style_text` reports. The fork's `lynx` property set
//! (`vendor/stylo/style/properties/lynx_properties.txt`) has no
//! `perspective-origin`, `backface-visibility`, `outline-offset` or
//! `overflow-wrap` longhand, so none is sent; `vertical-align` is its two
//! longhands `alignment-baseline` and `baseline-shift`.

use stylo::properties::{ComputedValues, LonghandId};

use crate::style::computed::write_longhand;

const PAINT_LONGHANDS: &[LonghandId] = &[
    LonghandId::BackgroundColor,
    LonghandId::BackgroundImage,
    LonghandId::BackgroundPositionX,
    LonghandId::BackgroundPositionY,
    LonghandId::BackgroundRepeat,
    LonghandId::BackgroundAttachment,
    LonghandId::BackgroundClip,
    LonghandId::BackgroundOrigin,
    LonghandId::BackgroundSize,
    LonghandId::BorderTopWidth,
    LonghandId::BorderRightWidth,
    LonghandId::BorderBottomWidth,
    LonghandId::BorderLeftWidth,
    LonghandId::BorderTopStyle,
    LonghandId::BorderRightStyle,
    LonghandId::BorderBottomStyle,
    LonghandId::BorderLeftStyle,
    LonghandId::BorderTopColor,
    LonghandId::BorderRightColor,
    LonghandId::BorderBottomColor,
    LonghandId::BorderLeftColor,
    LonghandId::BorderTopLeftRadius,
    LonghandId::BorderTopRightRadius,
    LonghandId::BorderBottomRightRadius,
    LonghandId::BorderBottomLeftRadius,
    LonghandId::BoxShadow,
    LonghandId::Opacity,
    LonghandId::Visibility,
    LonghandId::Transform,
    LonghandId::Translate,
    LonghandId::Rotate,
    LonghandId::Scale,
    LonghandId::TransformOrigin,
    LonghandId::Perspective,
    LonghandId::Filter,
    LonghandId::MixBlendMode,
    LonghandId::ClipPath,
    LonghandId::ZIndex,
    LonghandId::OverflowX,
    LonghandId::OverflowY,
    LonghandId::OutlineWidth,
    LonghandId::OutlineStyle,
    LonghandId::OutlineColor,
    LonghandId::PaddingTop,
    LonghandId::PaddingRight,
    LonghandId::PaddingBottom,
    LonghandId::PaddingLeft,
    LonghandId::ObjectFit,
    LonghandId::ObjectPosition,
    LonghandId::ImageRendering,
    LonghandId::Color,
    LonghandId::FontFamily,
    LonghandId::FontSize,
    LonghandId::FontStyle,
    LonghandId::FontWeight,
    LonghandId::LineHeight,
    LonghandId::LetterSpacing,
    LonghandId::TextAlign,
    LonghandId::TextIndent,
    LonghandId::TextDecorationLine,
    LonghandId::TextDecorationStyle,
    LonghandId::TextDecorationColor,
    LonghandId::TextDecorationThickness,
    LonghandId::TextShadow,
    LonghandId::WhiteSpaceCollapse,
    LonghandId::TextWrapMode,
    LonghandId::WordBreak,
    LonghandId::TextOverflow,
    LonghandId::Direction,
    LonghandId::AlignmentBaseline,
    LonghandId::BaselineShift,
];

pub(super) fn write(style: &ComputedValues, css: &mut String) {
    for &longhand in PAINT_LONGHANDS {
        css.push_str(longhand.name());
        css.push_str(": ");
        write_longhand(style, longhand, css);
        css.push(';');
    }
}
