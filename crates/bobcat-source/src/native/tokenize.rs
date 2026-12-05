use cssparser::{BasicParseErrorKind, ParseError, Parser, Token};

use super::ConvertError;
use crate::web::style_info::token_types;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenSpan {
    Slice {
        token_type: u8,
        start: usize,
        end: usize,
    },
    Static {
        token_type: u8,
        literal: &'static str,
    },
}

impl TokenSpan {
    pub(crate) const fn token_type(self) -> u8 {
        match self {
            Self::Slice { token_type, .. } | Self::Static { token_type, .. } => token_type,
        }
    }

    pub(crate) fn slice(self, source: &str) -> &str {
        match self {
            Self::Slice { start, end, .. } => &source[start..end],
            Self::Static { literal, .. } => literal,
        }
    }
}

#[cfg(test)]
pub(crate) fn value_tokens(
    source: &str,
) -> Result<Vec<crate::web::style_info::ValueToken>, ConvertError> {
    let mut spans = Vec::new();
    tokenize_spans(source, &mut spans)?;
    let mut tokens = Vec::with_capacity(spans.len());
    tokens.extend(
        spans
            .into_iter()
            .map(|span| crate::web::style_info::ValueToken {
                token_type: span.token_type(),
                value: span.slice(source).to_owned(),
            }),
    );
    Ok(tokens)
}

pub(crate) fn tokenize_spans(
    source: &str,
    output: &mut Vec<TokenSpan>,
) -> Result<(), ConvertError> {
    output.clear();
    let mut parser = Parser::new(source);
    visit_tokens(&mut parser, 0, &mut |span, _| {
        output.push(span);
    })
    .map_err(|error| {
        ConvertError::UnsupportedCss(format!(
            "failed to tokenize declaration value {source:?}: {error:?}"
        ))
    })
}

pub(crate) fn split_important(source: &str) -> Result<(&str, bool), ConvertError> {
    let mut parser = Parser::new(source);
    let mut prev2_end = 0_usize;
    let mut prev1: Option<(u8, usize, usize, usize)> = None;
    let mut last: Option<(u8, usize, usize, usize)> = None;
    visit_tokens(&mut parser, 0, &mut |span, end| {
        let token_type = span.token_type();
        if matches!(
            token_type,
            token_types::WHITESPACE_TOKEN | token_types::COMMENT_TOKEN
        ) {
            return;
        }
        if let Some((_, _, _, end_prev1)) = prev1 {
            prev2_end = end_prev1;
        }
        prev1 = last;
        let (s, e) = match span {
            TokenSpan::Slice { start, end, .. } => (start, end),
            TokenSpan::Static { .. } => (0, 0),
        };
        last = Some((token_type, s, e, end));
    })
    .map_err(|error| {
        ConvertError::UnsupportedCss(format!(
            "failed to tokenize declaration value {source:?}: {error:?}"
        ))
    })?;
    if let (Some((t1, s1, e1, _)), Some((t2, s2, e2, _))) = (prev1, last)
        && t2 == token_types::IDENT_TOKEN
        && source[s2..e2].eq_ignore_ascii_case("important")
        && t1 == token_types::DELIM_TOKEN
        && &source[s1..e1] == "!"
    {
        return Ok((&source[..prev2_end], true));
    }
    Ok((source, false))
}

fn visit_tokens(
    parser: &mut Parser<'_>,
    depth: usize,
    sink: &mut impl FnMut(TokenSpan, usize),
) -> Result<(), ParseError<()>> {
    if depth >= 64 {
        return Err(ParseError::custom(()));
    }
    loop {
        let start = parser.position();
        let token = match parser.next_including_whitespace_and_comments() {
            Ok(token) => token.clone(),
            Err(error) if matches!(error.kind, BasicParseErrorKind::EndOfInput) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let end = parser.position();
        let start_index = start.byte_index();
        let end_index = end.byte_index();
        let raw = parser.slice(start..end);

        match token {
            Token::IncludeMatch
            | Token::DashMatch
            | Token::PrefixMatch
            | Token::SuffixMatch
            | Token::SubstringMatch => {
                for (offset, character) in raw.char_indices() {
                    let char_end = offset + character.len_utf8();
                    sink(
                        TokenSpan::Slice {
                            token_type: token_types::DELIM_TOKEN,
                            start: start_index + offset,
                            end: start_index + char_end,
                        },
                        start_index + char_end,
                    );
                }
            }
            Token::Function(_) => visit_nested(
                parser,
                depth,
                sink,
                token_types::FUNCTION_TOKEN,
                token_types::RIGHT_PARENTHESES_TOKEN,
                ")",
                start_index,
                end_index,
            )?,
            Token::ParenthesisBlock => visit_nested(
                parser,
                depth,
                sink,
                token_types::LEFT_PARENTHESES_TOKEN,
                token_types::RIGHT_PARENTHESES_TOKEN,
                ")",
                start_index,
                end_index,
            )?,
            Token::SquareBracketBlock => visit_nested(
                parser,
                depth,
                sink,
                token_types::LEFT_SQUARE_BRACKET_TOKEN,
                token_types::RIGHT_SQUARE_BRACKET_TOKEN,
                "]",
                start_index,
                end_index,
            )?,
            Token::CurlyBracketBlock => visit_nested(
                parser,
                depth,
                sink,
                token_types::LEFT_CURLY_BRACKET_TOKEN,
                token_types::RIGHT_CURLY_BRACKET_TOKEN,
                "}",
                start_index,
                end_index,
            )?,
            other => sink(
                TokenSpan::Slice {
                    token_type: token_type(&other),
                    start: start_index,
                    end: end_index,
                },
                end_index,
            ),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "open/close token metadata and span bounds for nested CSS blocks"
)]
fn visit_nested(
    parser: &mut Parser<'_>,
    depth: usize,
    sink: &mut impl FnMut(TokenSpan, usize),
    open_type: u8,
    close_type: u8,
    close_literal: &'static str,
    start: usize,
    end: usize,
) -> Result<(), ParseError<()>> {
    sink(
        TokenSpan::Slice {
            token_type: open_type,
            start,
            end,
        },
        end,
    );
    parser.parse_nested_block(|nested| visit_tokens(nested, depth + 1, sink))?;
    sink(
        TokenSpan::Static {
            token_type: close_type,
            literal: close_literal,
        },
        parser.position().byte_index(),
    );
    Ok(())
}

fn token_type(token: &Token<'_>) -> u8 {
    match token {
        Token::Ident(_) => token_types::IDENT_TOKEN,
        Token::AtKeyword(_) => token_types::AT_KEYWORD_TOKEN,
        Token::Hash(_) | Token::IDHash(_) => token_types::HASH_TOKEN,
        Token::QuotedString(_) => token_types::STRING_TOKEN,
        Token::UnquotedUrl(_) => token_types::URL_TOKEN,
        Token::Delim(_)
        | Token::IncludeMatch
        | Token::DashMatch
        | Token::PrefixMatch
        | Token::SuffixMatch
        | Token::SubstringMatch => token_types::DELIM_TOKEN,
        Token::Number { .. } => token_types::NUMBER_TOKEN,
        Token::Percentage { .. } => token_types::PERCENTAGE_TOKEN,
        Token::Dimension { .. } => token_types::DIMENSION_TOKEN,
        Token::WhiteSpace(_) => token_types::WHITESPACE_TOKEN,
        Token::Comment(_) => token_types::COMMENT_TOKEN,
        Token::Colon => token_types::COLON_TOKEN,
        Token::Semicolon => token_types::SEMICOLON_TOKEN,
        Token::Comma => token_types::COMMA_TOKEN,
        Token::CDO => token_types::CDO_TOKEN,
        Token::CDC => token_types::CDC_TOKEN,
        Token::Function(_) => token_types::FUNCTION_TOKEN,
        Token::ParenthesisBlock => token_types::LEFT_PARENTHESES_TOKEN,
        Token::SquareBracketBlock => token_types::LEFT_SQUARE_BRACKET_TOKEN,
        Token::CurlyBracketBlock => token_types::LEFT_CURLY_BRACKET_TOKEN,
        Token::BadUrl(_) => token_types::BAD_URL_TOKEN,
        Token::BadString(_) => token_types::BAD_STRING_TOKEN,
        Token::CloseParenthesis => token_types::RIGHT_PARENTHESES_TOKEN,
        Token::CloseSquareBracket => token_types::RIGHT_SQUARE_BRACKET_TOKEN,
        Token::CloseCurlyBracket => token_types::RIGHT_CURLY_BRACKET_TOKEN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_text_and_marks_dimensions() {
        let tokens = value_tokens("calc(100rpx - 2px) var(--x, red)").unwrap();
        assert_eq!(
            tokens
                .iter()
                .map(|token| token.value.as_str())
                .collect::<String>(),
            "calc(100rpx - 2px) var(--x, red)"
        );
        assert!(tokens.iter().any(|token| {
            token.token_type == token_types::DIMENSION_TOKEN && token.value == "100rpx"
        }));
    }

    #[test]
    fn split_important_matches_value_and_importance_across_edge_cases() {
        use crate::web::css_property::{CssProperty, CssPropertyId, ParsedDeclaration};

        for source in [
            "red !important",
            "red!important",
            "!important",
            "red /* c */ ! /* c */ IMPORTANT /* c */",
            "calc(100rpx - 2px) !important",
            "calc(10px !important)",
            "\"x !important\"",
            "important",
            "attr(data-x~=foo) !important",
        ] {
            let decl = ParsedDeclaration {
                property: CssProperty {
                    id: CssPropertyId::Color,
                    unknown_name: None,
                },
                value_tokens: value_tokens(source).unwrap(),
                is_important: false,
            };
            let (expected_val, expected_imp) = decl.value_and_importance();
            let (actual_val, actual_imp) = split_important(source).unwrap();
            assert_eq!(actual_val, expected_val, "{source:?}");
            assert_eq!(actual_imp, expected_imp, "{source:?}");
        }
    }
}

#[cfg(test)]
mod robustness {
    #[test]
    fn rejects_deeply_nested_values() {
        let source = format!("{}0{}", "calc(".repeat(10_000), ")".repeat(10_000));
        assert!(super::value_tokens(&source).is_err());
    }
}
