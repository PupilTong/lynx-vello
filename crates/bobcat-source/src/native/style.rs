use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::ConvertError;
use super::decode::{LepusValue, Version, decode_value, decode_value_with_tag};
use super::reader::{PREALLOCATED_ELEMENTS, Reader};
use super::tokenize::{TokenSpan, split_important, tokenize_spans};
use crate::web::css_property::DeclarationRead;
use crate::web::style_info::{
    CssProperty, CssPropertyId, DeclarationBlock, ParsedDeclaration, Rule, RuleKind, RulePrelude,
    RuleRead, Selector, SimpleSelector, SimpleSelectorKind, StyleInfoRead, StyleSheet,
    StyleSheetRead, ValueToken,
};

const FONT_FACE_TRAILER: u8 = 1;
const PLACEHOLDER_RECURSION_LIMIT: usize = 64;
const WORK_LIMIT_BYTES: usize = 1 << 20;

#[derive(Debug, Clone, Copy)]
pub(crate) struct CssOptions {
    pub(crate) target_version: Version,
    pub(crate) enable_css_parser: bool,
    pub(crate) enable_css_variable: bool,
    pub(crate) enable_css_selector: bool,
}

#[derive(Debug, Default)]
pub(crate) struct NativeStyleInfo {
    pub(crate) sheets: BTreeMap<i32, NativeStyleSheet>,
}

#[derive(Debug, Default)]
pub(crate) struct NativeStyleSheet {
    pub(crate) imports: Vec<i32>,
    pub(crate) rules: Vec<NativeRule>,
}

#[derive(Debug)]
pub(crate) struct NativeRule {
    pub(crate) kind: RuleKind,
    pub(crate) prelude: RulePrelude,
    pub(crate) declarations: Vec<NativeDeclaration>,
    pub(crate) children: Vec<Self>,
}

#[derive(Debug)]
pub(crate) struct NativeDeclaration {
    pub(crate) property: CssProperty,
    pub(crate) value: String,
    pub(crate) is_important: bool,
}

impl StyleInfoRead for NativeStyleInfo {
    type Sheet = NativeStyleSheet;

    fn sheet(&self, css_id: i32) -> Option<&Self::Sheet> {
        self.sheets.get(&css_id)
    }

    fn sheets(&self) -> impl Iterator<Item = (i32, &Self::Sheet)> {
        self.sheets.iter().map(|(id, sheet)| (*id, sheet))
    }
}

impl StyleSheetRead for NativeStyleSheet {
    type Rule = NativeRule;

    fn imports(&self) -> &[i32] {
        &self.imports
    }

    fn rules(&self) -> &[Self::Rule] {
        &self.rules
    }
}

impl RuleRead for NativeRule {
    type Selector = Selector;
    type Declaration = NativeDeclaration;

    fn kind(&self) -> RuleKind {
        self.kind
    }

    fn selectors(&self) -> &[Self::Selector] {
        &self.prelude.selectors
    }

    fn declarations(&self) -> &[Self::Declaration] {
        &self.declarations
    }

    fn children(&self) -> &[Self] {
        &self.children
    }
}

impl DeclarationRead for NativeDeclaration {
    fn property_id(&self) -> CssPropertyId {
        self.property.id
    }

    fn unknown_name(&self) -> Option<&str> {
        self.property.unknown_name.as_deref()
    }

    fn write_value_text(&self, out: &mut String) {
        out.push_str(&self.value);
    }

    fn value_and_importance(&self) -> (String, bool) {
        (self.value.clone(), self.is_important)
    }
}

pub(crate) trait StyleRuleTarget: Sized {
    type Decl;

    fn style(selectors: Vec<Selector>, declarations: Vec<Self::Decl>) -> Self;
    fn keyframes(prelude: RulePrelude, children: Vec<Self>) -> Self;
    fn font_face(declarations: Vec<Self::Decl>) -> Self;
    fn build_declaration(
        property: CssProperty,
        value: &str,
        is_important: bool,
        tokens: &mut Vec<TokenSpan>,
    ) -> Result<Self::Decl, ConvertError>;
    fn build_font_face_declaration(
        property: CssProperty,
        value: &str,
        tokens: &mut Vec<TokenSpan>,
    ) -> Result<Self::Decl, ConvertError>;
}

impl StyleRuleTarget for Rule {
    type Decl = ParsedDeclaration;

    fn style(selectors: Vec<Selector>, declarations: Vec<Self::Decl>) -> Self {
        Self {
            kind: RuleKind::Style,
            prelude: RulePrelude { selectors },
            declaration_block: DeclarationBlock { declarations },
            children: Vec::new(),
        }
    }

    fn keyframes(prelude: RulePrelude, children: Vec<Self>) -> Self {
        Self {
            kind: RuleKind::Keyframes,
            prelude,
            declaration_block: DeclarationBlock {
                declarations: Vec::new(),
            },
            children,
        }
    }

    fn font_face(declarations: Vec<Self::Decl>) -> Self {
        Self {
            kind: RuleKind::FontFace,
            prelude: RulePrelude {
                selectors: Vec::new(),
            },
            declaration_block: DeclarationBlock { declarations },
            children: Vec::new(),
        }
    }

    fn build_declaration(
        property: CssProperty,
        value: &str,
        is_important: bool,
        tokens: &mut Vec<TokenSpan>,
    ) -> Result<Self::Decl, ConvertError> {
        tokenize_spans(value, tokens)?;
        let mut value_tokens = Vec::with_capacity(tokens.len());
        value_tokens.extend(tokens.iter().map(|span| ValueToken {
            token_type: span.token_type(),
            value: span.slice(value).to_owned(),
        }));
        Ok(ParsedDeclaration {
            property,
            value_tokens,
            is_important,
        })
    }

    fn build_font_face_declaration(
        property: CssProperty,
        value: &str,
        tokens: &mut Vec<TokenSpan>,
    ) -> Result<Self::Decl, ConvertError> {
        Self::build_declaration(property, value, false, tokens)
    }
}

impl StyleRuleTarget for NativeRule {
    type Decl = NativeDeclaration;

    fn style(selectors: Vec<Selector>, declarations: Vec<Self::Decl>) -> Self {
        Self {
            kind: RuleKind::Style,
            prelude: RulePrelude { selectors },
            declarations,
            children: Vec::new(),
        }
    }

    fn keyframes(prelude: RulePrelude, children: Vec<Self>) -> Self {
        Self {
            kind: RuleKind::Keyframes,
            prelude,
            declarations: Vec::new(),
            children,
        }
    }

    fn font_face(declarations: Vec<Self::Decl>) -> Self {
        Self {
            kind: RuleKind::FontFace,
            prelude: RulePrelude {
                selectors: Vec::new(),
            },
            declarations,
            children: Vec::new(),
        }
    }

    fn build_declaration(
        property: CssProperty,
        value: &str,
        is_important: bool,
        _tokens: &mut Vec<TokenSpan>,
    ) -> Result<Self::Decl, ConvertError> {
        let (value, important) = split_important(value)?;
        Ok(NativeDeclaration {
            property,
            value: value.to_owned(),
            is_important: is_important || important,
        })
    }

    fn build_font_face_declaration(
        property: CssProperty,
        value: &str,
        _tokens: &mut Vec<TokenSpan>,
    ) -> Result<Self::Decl, ConvertError> {
        split_important(value)?;
        Ok(NativeDeclaration {
            property,
            value: value.to_owned(),
            is_important: false,
        })
    }
}

#[derive(Debug)]
struct NativeSelector {
    relation: u8,
    match_type: u8,
    is_last_in_selector_list: bool,
    is_last_in_tag_history: bool,
    tag_is_implicit: bool,
    value: String,
    extra: Option<SelectorExtra>,
}

#[derive(Debug)]
struct SelectorExtra {
    value: String,
    match_type: u8,
    bits: Vec<LepusValue>,
    attribute: String,
    argument: String,
    selector_list: Vec<NativeSelector>,
}

pub(crate) fn decode_fragment(
    bytes: &[u8],
    options: CssOptions,
) -> Result<(i32, StyleSheet), ConvertError> {
    let (id, imports, rules) = decode_fragment_rules::<Rule>(bytes, options)?;
    Ok((id, StyleSheet { imports, rules }))
}

pub(crate) fn decode_native_fragment(
    bytes: &[u8],
    options: CssOptions,
) -> Result<(i32, NativeStyleSheet), ConvertError> {
    let (id, imports, rules) = decode_fragment_rules::<NativeRule>(bytes, options)?;
    Ok((id, NativeStyleSheet { imports, rules }))
}

fn decode_fragment_rules<R: StyleRuleTarget>(
    bytes: &[u8],
    options: CssOptions,
) -> Result<(i32, Vec<i32>, Vec<R>), ConvertError> {
    if options.enable_css_parser {
        return Err(ConvertError::UnsupportedCss(
            "pre-parsed native CSS values do not retain their source token text".to_owned(),
        ));
    }
    let mut reader = Reader::new(bytes);
    let native_id = i32::from_le_bytes(reader.u32()?.to_le_bytes());
    let import_count_raw = reader.u32()?;
    let import_count = checked_count(&reader, import_count_raw, 4, "CSS import")?;
    let mut imports = Vec::with_capacity(import_count);
    for _ in 0..import_count {
        imports.push(reader.i32()?);
    }

    if !options.enable_css_selector {
        return Err(ConvertError::UnsupportedCss(
            "CSS fragment does not contain serialized selectors".to_owned(),
        ));
    }

    let selector_count_raw = reader.u32()?;
    let selector_count = checked_count(&reader, selector_count_raw, 4, "selector")?;
    let mut rules = Vec::with_capacity(selector_count.min(PREALLOCATED_ELEMENTS));
    let mut scratch = String::new();
    let mut tokens = Vec::new();
    for _ in 0..selector_count {
        let flattened_size_raw = reader.u32()?;
        let flattened_size = checked_count(&reader, flattened_size_raw, 1, "flattened selector")?;
        if flattened_size == 0 {
            continue;
        }
        let mut native_selectors = Vec::with_capacity(flattened_size.min(PREALLOCATED_ELEMENTS));
        for _ in 0..flattened_size {
            let value = decode_value(&mut reader, 0)?;
            native_selectors.push(decode_selector(&value)?);
        }
        let declarations =
            decode_parse_token::<R>(&mut reader, options, &mut scratch, &mut tokens)?;
        rules.push(R::style(
            convert_selector_list(&native_selectors)?,
            declarations,
        ));
    }

    let combined_size = reader.u32()?;
    let style_rule_count = combined_size & 0xffff;
    let keyframes_count = combined_size >> 16;
    if style_rule_count != 0 {
        return Err(ConvertError::UnsupportedCss(format!(
            "selector-enabled fragment unexpectedly contains {style_rule_count} legacy style rules"
        )));
    }
    for _ in 0..keyframes_count {
        let name = reader.string("keyframes name")?;
        rules.push(decode_keyframes::<R>(
            &mut reader,
            options,
            name,
            &mut scratch,
            &mut tokens,
        )?);
    }

    while !reader.is_empty() {
        if reader.remaining() < 5 {
            return Err(ConvertError::invalid(
                reader.position(),
                "truncated typed CSS trailer",
            ));
        }
        let trailer_type = reader.u8()?;
        if trailer_type != FONT_FACE_TRAILER {
            return Err(ConvertError::UnsupportedCss(format!(
                "unknown typed CSS trailer {trailer_type}"
            )));
        }
        let family_count_raw = reader.u32()?;
        let family_count = checked_count(&reader, family_count_raw, 4, "font-face family")?;
        for _ in 0..family_count {
            let rule_count = if options.target_version.supports_extended_font_face() {
                let rule_count_raw = reader.u32()?;
                checked_count(&reader, rule_count_raw, 4, "font-face rule")?
            } else {
                1
            };
            for _ in 0..rule_count {
                rules.push(decode_font_face::<R>(&mut reader, &mut tokens)?);
            }
        }
    }

    Ok((native_id, imports, rules))
}

fn decode_parse_token<R: StyleRuleTarget>(
    reader: &mut Reader<'_>,
    options: CssOptions,
    scratch: &mut String,
    tokens: &mut Vec<TokenSpan>,
) -> Result<Vec<R::Decl>, ConvertError> {
    let mut declarations = decode_attributes::<R>(reader, options, false, scratch, tokens)?;
    if options.target_version.supports_important() {
        declarations.extend(decode_attributes::<R>(
            reader, options, true, scratch, tokens,
        )?);
    }
    if options.target_version.supports_css_variables() && options.enable_css_variable {
        let count_raw = reader.u32()?;
        let count = checked_count(reader, count_raw, 8, "CSS variable")?;
        for _ in 0..count {
            let name = reader.str("CSS variable name")?;
            let value = reader.str("CSS variable value")?;
            declarations.push(R::build_declaration(
                CssProperty::from_name_str(name),
                value,
                false,
                tokens,
            )?);
        }
    }
    Ok(declarations)
}

fn decode_attributes<R: StyleRuleTarget>(
    reader: &mut Reader<'_>,
    options: CssOptions,
    important: bool,
    scratch: &mut String,
    tokens: &mut Vec<TokenSpan>,
) -> Result<Vec<R::Decl>, ConvertError> {
    let count_raw = reader.u32()?;
    let count = checked_count(reader, count_raw, 5, "CSS declaration")?;
    let mut declarations = Vec::with_capacity(count.min(PREALLOCATED_ELEMENTS));
    for _ in 0..count {
        let property_id = reader.u32()?;
        let property = CssProperty::from_u32(property_id).ok_or_else(|| {
            ConvertError::UnsupportedCss(format!(
                "native property id {property_id} has no web StyleInfo equivalent"
            ))
        })?;
        if property.name().is_empty() {
            return Err(ConvertError::UnsupportedCss(
                "native declaration uses the invalid property id 0".to_owned(),
            ));
        }
        let value = decode_css_value_into(reader, options, scratch)?;
        declarations.push(R::build_declaration(property, value, important, tokens)?);
    }
    Ok(declarations)
}

enum ScalarText<'a> {
    Input(&'a str),
    Scratch,
}

fn decode_css_value_into<'a, 's>(
    reader: &mut Reader<'a>,
    options: CssOptions,
    scratch: &'s mut String,
) -> Result<&'s str, ConvertError>
where
    'a: 's,
{
    if options.enable_css_parser {
        return Err(ConvertError::UnsupportedCss(
            "pre-parsed CSS values cannot be converted back to source tokens".to_owned(),
        ));
    }
    let source = read_scalar_text(reader, scratch)?;
    let mut defaults = BTreeMap::new();
    if options.target_version.supports_css_variables() && options.enable_css_variable {
        let _value_type = reader.u32()?;
        let _default_value = reader.str("CSS variable default")?;
        if options.target_version.supports_variable_default_map() {
            read_default_map(reader, &mut defaults)?;
        }
    }
    match source {
        ScalarText::Input(text) => {
            if !text.contains("{{--") {
                return Ok(text);
            }
            scratch.clear();
            let mut budget = WORK_LIMIT_BYTES;
            restore_placeholders_into(
                text,
                &|name| defaults.get(name).copied(),
                0,
                scratch,
                &mut budget,
            )?;
            Ok(scratch.as_str())
        }
        ScalarText::Scratch => Ok(scratch.as_str()),
    }
}

fn read_scalar_text<'a>(
    reader: &mut Reader<'a>,
    scratch: &mut String,
) -> Result<ScalarText<'a>, ConvertError> {
    let tag_offset = reader.position();
    let tag = reader.u8()?;
    match tag {
        3 => Ok(ScalarText::Input(reader.str("Lepus string")?)),
        1 | 9 | 10 | 11 | 12 => {
            let value = match tag {
                1 => reader.f64()?,
                9 => f64::from(reader.i32()?),
                10 => {
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "matches `LepusValue::Number` formatting"
                    )]
                    {
                        reader.u64()?.cast_signed() as f64
                    }
                }
                11 => f64::from(reader.u32()?),
                12 => {
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "matches `LepusValue::Number` formatting"
                    )]
                    {
                        reader.u64()? as f64
                    }
                }
                _ => unreachable!("matched numeric Lepus tags"),
            };
            if !value.is_finite() {
                return Err(ConvertError::UnsupportedCss(
                    "raw CSS declaration value is not scalar source text".to_owned(),
                ));
            }
            scratch.clear();
            write!(scratch, "{value}").expect("writing to String cannot fail");
            Ok(ScalarText::Scratch)
        }
        2 => {
            let value = reader.u8()? != 0;
            scratch.clear();
            scratch.push_str(if value { "true" } else { "false" });
            Ok(ScalarText::Scratch)
        }
        _ => {
            let _ = decode_value_with_tag(reader, tag_offset, tag, 0)?;
            Err(ConvertError::UnsupportedCss(
                "raw CSS declaration value is not scalar source text".to_owned(),
            ))
        }
    }
}

fn read_default_map<'a>(
    reader: &mut Reader<'a>,
    defaults: &mut BTreeMap<&'a str, &'a str>,
) -> Result<(), ConvertError> {
    let tag_offset = reader.position();
    let tag = reader.u8()?;
    match tag {
        0 => Ok(()),
        4 => {
            let count = usize::try_from(reader.u32()?).map_err(|_| {
                ConvertError::invalid(reader.position(), "Lepus table size overflow")
            })?;
            if count > reader.remaining() / 5 {
                return Err(ConvertError::invalid(
                    reader.position(),
                    "Lepus table size exceeds the remaining input",
                ));
            }
            for _ in 0..count {
                let key = reader.str("Lepus table key")?;
                let value_tag_offset = reader.position();
                let value_tag = reader.u8()?;
                if value_tag != 3 {
                    let _ = decode_value_with_tag(reader, value_tag_offset, value_tag, 1)?;
                    return Err(ConvertError::UnsupportedCss(format!(
                        "CSS variable fallback {key:?} is not a string"
                    )));
                }
                let value = reader.str("Lepus string")?;
                if defaults.insert(key, value).is_some() {
                    return Err(ConvertError::invalid(
                        reader.position(),
                        format!("duplicate Lepus table key {key:?}"),
                    ));
                }
            }
            Ok(())
        }
        _ => {
            let _ = decode_value_with_tag(reader, tag_offset, tag, 0)?;
            Err(ConvertError::UnsupportedCss(
                "CSS variable fallback map is not a table".to_owned(),
            ))
        }
    }
}

pub(crate) fn restore_placeholders(
    source: &str,
    defaults: &BTreeMap<String, String>,
    depth: usize,
) -> Result<String, ConvertError> {
    let mut output = String::with_capacity(source.len().min(WORK_LIMIT_BYTES));
    let mut budget = WORK_LIMIT_BYTES;
    restore_placeholders_into(
        source,
        &|name| defaults.get(name).map(String::as_str),
        depth,
        &mut output,
        &mut budget,
    )?;
    Ok(output)
}

fn append_expansion(
    output: &mut String,
    text: &str,
    budget: &mut usize,
) -> Result<(), ConvertError> {
    *budget = budget.checked_sub(text.len()).ok_or_else(|| {
        ConvertError::UnsupportedCss(
            "CSS variable expansion exceeds the 1 MiB work limit".to_owned(),
        )
    })?;
    output.push_str(text);
    Ok(())
}

fn restore_placeholders_into<'a>(
    source: &'a str,
    lookup: &impl Fn(&str) -> Option<&'a str>,
    depth: usize,
    output: &mut String,
    budget: &mut usize,
) -> Result<(), ConvertError> {
    if depth >= PLACEHOLDER_RECURSION_LIMIT {
        return Err(ConvertError::UnsupportedCss(
            "CSS variable fallback nesting limit exceeded".to_owned(),
        ));
    }
    let mut rest = source;
    while let Some(start) = rest.find("{{--") {
        append_expansion(output, &rest[..start], budget)?;
        let placeholder = &rest[start + 2..];
        let Some(end) = placeholder.find("}}") else {
            append_expansion(output, &rest[start..], budget)?;
            return Ok(());
        };
        let name = &placeholder[..end];
        if name.contains('}') {
            append_expansion(output, &rest[start..start + 2 + end + 2], budget)?;
        } else if let Some(fallback) = lookup(name) {
            append_expansion(output, "var(", budget)?;
            append_expansion(output, name, budget)?;
            append_expansion(output, ", ", budget)?;
            restore_placeholders_into(fallback, lookup, depth + 1, output, budget)?;
            append_expansion(output, ")", budget)?;
        } else {
            append_expansion(output, "var(", budget)?;
            append_expansion(output, name, budget)?;
            append_expansion(output, ")", budget)?;
        }
        rest = &placeholder[end + 2..];
    }
    append_expansion(output, rest, budget)
}

fn decode_keyframes<R: StyleRuleTarget>(
    reader: &mut Reader<'_>,
    options: CssOptions,
    name: String,
    scratch: &mut String,
    tokens: &mut Vec<TokenSpan>,
) -> Result<R, ConvertError> {
    let count_raw = reader.u32()?;
    let count = checked_count(reader, count_raw, 8, "keyframe")?;
    let mut children = Vec::with_capacity(count.min(PREALLOCATED_ELEMENTS));
    for _ in 0..count {
        let key_text = reader.string("keyframe selector")?;
        let declarations = decode_attributes::<R>(reader, options, false, scratch, tokens)?;
        children.push(R::style(unknown_text_selectors(key_text), declarations));
    }
    Ok(R::keyframes(unknown_text_prelude(name), children))
}

fn decode_font_face<R: StyleRuleTarget>(
    reader: &mut Reader<'_>,
    tokens: &mut Vec<TokenSpan>,
) -> Result<R, ConvertError> {
    let count_raw = reader.u32()?;
    let count = checked_count(reader, count_raw, 8, "font-face declaration")?;
    let mut declarations = Vec::with_capacity(count.min(PREALLOCATED_ELEMENTS));
    for _ in 0..count {
        let name = reader.str("font-face descriptor name")?;
        let value = reader.str("font-face descriptor value")?;
        declarations.push(R::build_font_face_declaration(
            CssProperty::from_name_str(name),
            value,
            tokens,
        )?);
    }
    Ok(R::font_face(declarations))
}

fn unknown_text_selectors(value: String) -> Vec<Selector> {
    vec![Selector {
        components: vec![SimpleSelector {
            kind: SimpleSelectorKind::UnknownText,
            value,
        }],
    }]
}

fn unknown_text_prelude(value: String) -> RulePrelude {
    RulePrelude {
        selectors: unknown_text_selectors(value),
    }
}

fn decode_selector(value: &LepusValue) -> Result<NativeSelector, ConvertError> {
    let array = value.array().ok_or_else(|| {
        ConvertError::UnsupportedCss("serialized selector is not a Lepus array".to_owned())
    })?;
    if array.len() != 3 {
        return Err(ConvertError::UnsupportedCss(format!(
            "serialized selector has {} fields instead of 3",
            array.len()
        )));
    }
    let bits = value_u32(&array[0], "selector flags")?;
    let _specificity = value_u32(&array[1], "selector specificity")?;
    let has_extra = bits & (1 << 18) != 0;
    let (value, extra) = if has_extra {
        (String::new(), Some(decode_selector_extra(&array[2])?))
    } else {
        (
            array[2]
                .string_value()
                .ok_or_else(|| {
                    ConvertError::UnsupportedCss(
                        "serialized selector value is not a string".to_owned(),
                    )
                })?
                .to_owned(),
            None,
        )
    };
    Ok(NativeSelector {
        relation: u8::try_from(bits & 0x0f).expect("four-bit relation"),
        match_type: u8::try_from((bits >> 4) & 0x0f).expect("four-bit match type"),
        is_last_in_selector_list: bits & (1 << 16) != 0,
        is_last_in_tag_history: bits & (1 << 17) != 0,
        tag_is_implicit: bits & (1 << 19) != 0,
        value,
        extra,
    })
}

fn decode_selector_extra(value: &LepusValue) -> Result<SelectorExtra, ConvertError> {
    let array = value.array().ok_or_else(|| {
        ConvertError::UnsupportedCss("selector extra data is not an array".to_owned())
    })?;
    if array.len() != 6 {
        return Err(ConvertError::UnsupportedCss(format!(
            "selector extra data has {} fields instead of 6",
            array.len()
        )));
    }
    let selector_list = match &array[5] {
        LepusValue::Array(values) => values
            .iter()
            .map(decode_selector)
            .collect::<Result<Vec<_>, _>>()?,
        LepusValue::Bool(false) | LepusValue::Nil => Vec::new(),
        _ => {
            return Err(ConvertError::UnsupportedCss(
                "nested selector list has an unexpected value type".to_owned(),
            ));
        }
    };
    Ok(SelectorExtra {
        value: required_string(&array[0], "selector extra value")?,
        match_type: u8::try_from(value_u32(&array[1], "selector extra match type")?)
            .map_err(|_| ConvertError::UnsupportedCss("selector match type overflow".to_owned()))?,
        bits: array[2]
            .array()
            .ok_or_else(|| {
                ConvertError::UnsupportedCss("selector extra bits are not an array".to_owned())
            })?
            .to_vec(),
        attribute: required_string(&array[3], "selector attribute")?,
        argument: required_string(&array[4], "selector argument")?,
        selector_list,
    })
}

fn convert_selector_list(selectors: &[NativeSelector]) -> Result<Vec<Selector>, ConvertError> {
    let mut result = Vec::new();
    let mut start = 0;
    for (index, selector) in selectors.iter().enumerate() {
        if selector.is_last_in_tag_history {
            result.push(convert_complex_selector(&selectors[start..=index])?);
            start = index + 1;
        }
    }
    if start != selectors.len() {
        return Err(ConvertError::UnsupportedCss(
            "serialized selector does not terminate its tag history".to_owned(),
        ));
    }
    if selectors
        .last()
        .is_some_and(|selector| !selector.is_last_in_selector_list)
    {
        return Err(ConvertError::UnsupportedCss(
            "serialized selector list has no final marker".to_owned(),
        ));
    }
    Ok(result)
}

fn convert_complex_selector(chain: &[NativeSelector]) -> Result<Selector, ConvertError> {
    let mut compounds: Vec<(&[NativeSelector], u8)> = Vec::new();
    let mut start = 0;
    for (index, selector) in chain.iter().enumerate() {
        if selector.relation != 0 || index + 1 == chain.len() {
            compounds.push((&chain[start..=index], selector.relation));
            start = index + 1;
        }
    }
    if start != chain.len() {
        return Err(ConvertError::UnsupportedCss(
            "selector compound boundaries are inconsistent".to_owned(),
        ));
    }

    let mut components = Vec::new();
    for index in (0..compounds.len()).rev() {
        if index + 1 != compounds.len()
            && let Some(value) = combinator(compounds[index].1)?
        {
            components.push(SimpleSelector {
                kind: SimpleSelectorKind::Combinator,
                value: value.to_owned(),
            });
        }
        for selector in compounds[index].0 {
            if let Some(simple) = convert_simple_selector(selector)? {
                components.push(simple);
            }
        }
    }
    Ok(Selector { components })
}

fn combinator(relation: u8) -> Result<Option<&'static str>, ConvertError> {
    match relation {
        0 | 5 => Ok(None),
        1 | 6 => Ok(Some(" ")),
        2 | 7 => Ok(Some(">")),
        3 | 8 => Ok(Some("+")),
        4 | 9 => Ok(Some("~")),
        other => Err(ConvertError::UnsupportedCss(format!(
            "unknown selector relation {other}"
        ))),
    }
}

fn convert_simple_selector(
    selector: &NativeSelector,
) -> Result<Option<SimpleSelector>, ConvertError> {
    let value = selector
        .extra
        .as_ref()
        .map_or_else(|| selector.value.clone(), |extra| extra.value.clone());
    let simple = match selector.match_type {
        0 | 1 if selector.tag_is_implicit => return Ok(None),
        0 => {
            return Err(ConvertError::UnsupportedCss(
                "selector has an unknown match type".to_owned(),
            ));
        }
        1 if value == "*" => SimpleSelector {
            kind: SimpleSelectorKind::Universal,
            value: String::new(),
        },
        1 => SimpleSelector {
            kind: SimpleSelectorKind::Type,
            value: escape_identifier(&value),
        },
        2 => SimpleSelector {
            kind: SimpleSelectorKind::Id,
            value: escape_identifier(&value),
        },
        3 => SimpleSelector {
            kind: SimpleSelectorKind::Class,
            value: escape_identifier(&value),
        },
        4 | 5 => {
            let value = format_pseudo(selector, value)?;
            SimpleSelector {
                kind: if selector.match_type == 4 {
                    SimpleSelectorKind::PseudoClass
                } else {
                    SimpleSelectorKind::PseudoElement
                },
                value,
            }
        }
        6..=12 => SimpleSelector {
            kind: SimpleSelectorKind::Attribute,
            value: format!("[{}]", format_attribute(selector)?),
        },
        other => {
            return Err(ConvertError::UnsupportedCss(format!(
                "unknown selector match type {other}"
            )));
        }
    };
    Ok(Some(simple))
}

fn format_pseudo(selector: &NativeSelector, name: String) -> Result<String, ConvertError> {
    let Some(extra) = selector.extra.as_ref() else {
        return Ok(name);
    };
    if !extra.selector_list.is_empty() {
        let nested = convert_selector_list(&extra.selector_list)?;
        let text = nested
            .iter()
            .map(Selector::to_css_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(format!("{name}({text})"));
    }
    if extra.match_type == 1 {
        if extra.bits.len() != 2 {
            return Err(ConvertError::UnsupportedCss(
                "nth pseudo-class does not have two coefficients".to_owned(),
            ));
        }
        let a = value_i32(&extra.bits[0], "nth coefficient")?;
        let b = value_i32(&extra.bits[1], "nth offset")?;
        return Ok(format!("{name}({})", format_an_plus_b(a, b)));
    }
    if !extra.argument.is_empty() {
        return Ok(format!("{name}({})", extra.argument));
    }
    Ok(name)
}

fn format_an_plus_b(a: i32, b: i32) -> String {
    if a == 0 {
        return b.to_string();
    }
    let mut result = match a {
        1 => "n".to_owned(),
        -1 => "-n".to_owned(),
        _ => format!("{a}n"),
    };
    if b > 0 {
        result.push('+');
        result.push_str(&b.to_string());
    } else if b < 0 {
        result.push_str(&b.to_string());
    }
    result
}

fn format_attribute(selector: &NativeSelector) -> Result<String, ConvertError> {
    let extra = selector.extra.as_ref().ok_or_else(|| {
        ConvertError::UnsupportedCss("attribute selector has no extra data".to_owned())
    })?;
    let operator = match selector.match_type {
        6 => "=",
        7 => "",
        8 => "|=",
        9 => "~=",
        10 => "*=",
        11 => "^=",
        12 => "$=",
        _ => unreachable!("caller limits attribute match types"),
    };
    if operator.is_empty() {
        return Ok(escape_identifier(&extra.attribute));
    }
    let mut result = format!("{}{}", escape_identifier(&extra.attribute), operator);
    cssparser::serialize_string(&extra.value, &mut result).expect("writing to String cannot fail");
    if extra.match_type != 2 || extra.bits.len() != 2 {
        return Err(ConvertError::UnsupportedCss(
            "attribute selector has malformed extra data".to_owned(),
        ));
    }
    match value_u32(&extra.bits[0], "attribute case flag")? {
        0 => {}
        1 => result.push_str(" i"),
        2 => result.push_str(" s"),
        other => {
            return Err(ConvertError::UnsupportedCss(format!(
                "unknown attribute case flag {other}"
            )));
        }
    }
    Ok(result)
}

fn escape_identifier(value: &str) -> String {
    let mut result = String::new();
    cssparser::serialize_identifier(value, &mut result).expect("writing to String cannot fail");
    result
}

fn value_u32(value: &LepusValue, context: &str) -> Result<u32, ConvertError> {
    let value = value.number_i32().ok_or_else(|| {
        ConvertError::UnsupportedCss(format!("{context} is not a 32-bit integer"))
    })?;
    u32::try_from(value).map_err(|_| ConvertError::UnsupportedCss(format!("{context} is negative")))
}

fn value_i32(value: &LepusValue, context: &str) -> Result<i32, ConvertError> {
    value
        .number_i32()
        .ok_or_else(|| ConvertError::UnsupportedCss(format!("{context} is not an integer")))
}

fn required_string(value: &LepusValue, context: &str) -> Result<String, ConvertError> {
    value
        .string_value()
        .map(str::to_owned)
        .ok_or_else(|| ConvertError::UnsupportedCss(format!("{context} is not a string")))
}

fn checked_count(
    reader: &Reader<'_>,
    raw: u32,
    minimum_bytes: usize,
    context: &str,
) -> Result<usize, ConvertError> {
    let count = usize::try_from(raw).map_err(|_| {
        ConvertError::invalid(reader.position(), format!("{context} count overflow"))
    })?;
    if count > reader.remaining() / minimum_bytes {
        return Err(ConvertError::invalid(
            reader.position(),
            format!("{context} count exceeds the remaining fragment"),
        ));
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_nested_variable_placeholders() {
        let defaults = BTreeMap::from([
            ("--a".to_owned(), "{{--b}}".to_owned()),
            ("--b".to_owned(), "10rpx".to_owned()),
        ]);
        assert_eq!(
            restore_placeholders("calc({{--a}} * 2)", &defaults, 0).unwrap(),
            "calc(var(--a, var(--b, 10rpx)) * 2)"
        );
    }

    #[test]
    fn formats_nth_coefficients() {
        assert_eq!(format_an_plus_b(2, 1), "2n+1");
        assert_eq!(format_an_plus_b(1, 0), "n");
        assert_eq!(format_an_plus_b(-1, 3), "-n+3");
        assert_eq!(format_an_plus_b(0, 4), "4");
    }
}

#[cfg(test)]
mod selector_regressions {
    use super::*;

    fn selector(match_type: u8, value: &str, extra: Option<SelectorExtra>) -> NativeSelector {
        NativeSelector {
            relation: 0,
            match_type,
            is_last_in_selector_list: true,
            is_last_in_tag_history: true,
            tag_is_implicit: false,
            value: value.to_owned(),
            extra,
        }
    }

    #[test]
    fn attribute_selectors_keep_brackets_and_escape_strings() {
        for (kind, expected) in [(7, "[data-kind]"), (6, "[data-kind=\"a\\a b\" i]")] {
            let extra = SelectorExtra {
                value: "a\nb".to_owned(),
                match_type: 2,
                bits: vec![LepusValue::Number(1.0), LepusValue::Number(0.0)],
                attribute: "data-kind".to_owned(),
                argument: String::new(),
                selector_list: Vec::new(),
            };
            let converted = convert_selector_list(&[selector(kind, "", Some(extra))]).unwrap();
            assert_eq!(converted[0].to_css_string(), expected);
        }
    }

    #[test]
    fn escaped_class_name_stays_one_class() {
        let converted = convert_selector_list(&[selector(3, "a:b", None)]).unwrap();
        assert_eq!(converted[0].to_css_string(), ".a\\:b");
    }
}

#[cfg(test)]
mod expansion_regressions {
    #[test]
    fn rejects_exponential_fallback_expansion() {
        let mut defaults = std::collections::BTreeMap::new();
        for i in 0..30 {
            defaults.insert(
                format!("--v{i}"),
                format!("{{{{--v{}}}}}{{{{--v{}}}}}", i + 1, i + 1),
            );
        }
        defaults.insert("--v30".to_owned(), "red".to_owned());
        assert!(super::restore_placeholders("{{--v0}}", &defaults, 0).is_err());
    }
}
