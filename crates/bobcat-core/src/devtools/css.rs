//! The `CSS` domain of the page session: the JSON parameters and shapes over
//! terminus's typed `CSS` domain (`terminus::link::devtools::css`), which
//! reads computed styles and matched rules from the document on request.
//! Rules are reported without a style sheet id or a source range, so none of
//! them is editable.

#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use serde_json::json;
use terminus::link::devtools::css;
use terminus::link::{MatchedDeclaration, MatchedRule, MatchedStyles, StylesheetOrigin};

use super::Frontend;
use super::dom::{node, server};
use super::protocol::Request;
use crate::main::tree::LynxDocument;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NodeParams {
    node_id: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Style<'a> {
    css_properties: Vec<Property<'a>>,
    shorthand_entries: [(); 0],
}

#[derive(Serialize)]
struct Property<'a> {
    name: &'a str,
    value: &'a str,
    important: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RuleMatch<'a> {
    rule: Rule<'a>,
    matching_selectors: Vec<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Rule<'a> {
    selector_list: SelectorList<'a>,
    origin: &'static str,
    style: Style<'a>,
}

#[derive(Serialize)]
struct SelectorList<'a> {
    selectors: Vec<Selector<'a>>,
    text: String,
}

#[derive(Serialize)]
struct Selector<'a> {
    text: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Inline<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    inline_style: Option<Style<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attributes_style: Option<Style<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Matched<'a> {
    #[serde(flatten)]
    inline: Inline<'a>,
    #[serde(rename = "matchedCSSRules")]
    rules: Vec<RuleMatch<'a>>,
    pseudo_elements: [(); 0],
    inherited: Vec<Inherited<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Inherited<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    inline_style: Option<Style<'a>>,
    #[serde(rename = "matchedCSSRules")]
    rules: Vec<RuleMatch<'a>>,
}

pub(crate) fn dispatch(document: &mut LynxDocument, frontend: &Frontend, request: &Request) {
    let document: &LynxDocument = document;
    let id = request.id;
    let node = || {
        let params: NodeParams = request.params()?;
        node(params.node_id)
    };
    match request.method.as_str() {
        "CSS.enable" | "CSS.disable" => frontend.result(id, &json!({})),
        "CSS.getComputedStyleForNode" => frontend.reply(
            id,
            node().and_then(|node| {
                let computed: Vec<_> = css::get_computed_style_for_node(document, node)
                    .map_err(server)?
                    .into_iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect();
                Ok(json!({ "computedStyle": computed }))
            }),
        ),
        "CSS.getInlineStylesForNode" => frontend.reply(
            id,
            node().and_then(|node| {
                let matched = css::get_inline_styles_for_node(document, node).map_err(server)?;
                Ok(json!(inline(matched.as_ref())))
            }),
        ),
        "CSS.getMatchedStylesForNode" => frontend.reply(
            id,
            node().and_then(|node| {
                let matched = css::get_matched_styles_for_node(document, node).map_err(server)?;
                Ok(json!(Matched {
                    inline: inline(matched.element.as_ref()),
                    rules: rule_matches(matched.element.as_ref()),
                    pseudo_elements: [],
                    inherited: matched
                        .inherited
                        .iter()
                        .map(|matched| Inherited {
                            inline_style: matched
                                .as_ref()
                                .and_then(|matched| matched.inline.as_deref())
                                .map(style),
                            rules: rule_matches(matched.as_ref()),
                        })
                        .collect(),
                }))
            }),
        ),
        _ => frontend.not_found(request),
    }
}

fn inline(matched: Option<&MatchedStyles>) -> Inline<'_> {
    Inline {
        inline_style: matched
            .and_then(|matched| matched.inline.as_deref())
            .map(style),
        attributes_style: matched
            .and_then(|matched| matched.presentational.as_deref())
            .map(style),
    }
}

fn style(declarations: &[MatchedDeclaration]) -> Style<'_> {
    Style {
        css_properties: declarations
            .iter()
            .map(|declaration| Property {
                name: &declaration.name,
                value: &declaration.value,
                important: declaration.important,
            })
            .collect(),
        shorthand_entries: [],
    }
}

fn rule_matches(matched: Option<&MatchedStyles>) -> Vec<RuleMatch<'_>> {
    matched.map_or_else(Vec::new, |matched| {
        matched.rules.iter().map(rule_match).collect()
    })
}

fn rule_match(rule: &MatchedRule) -> RuleMatch<'_> {
    let texts: Vec<&str> = rule
        .selectors
        .iter()
        .map(|selector| selector.text.as_str())
        .collect();
    RuleMatch {
        rule: Rule {
            selector_list: SelectorList {
                text: texts.join(", "),
                selectors: texts.into_iter().map(|text| Selector { text }).collect(),
            },
            origin: match rule.origin {
                StylesheetOrigin::UserAgent => "user-agent",
                StylesheetOrigin::User => "injected",
                StylesheetOrigin::Author => "regular",
            },
            style: style(&rule.declarations),
        },
        matching_selectors: rule
            .selectors
            .iter()
            .enumerate()
            .filter_map(|(index, selector)| selector.matches.then_some(index))
            .collect(),
    }
}
