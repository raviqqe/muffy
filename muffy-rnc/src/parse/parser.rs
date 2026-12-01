use crate::{
    Identifier,
    ast::{
        AnnotationAttribute, AnnotationElement, Combine, DatatypeName, DatatypesDeclaration,
        Declaration, DefaultNamespaceDeclaration, Definition, Grammar, GrammarContent, Include,
        IncludeContent, Inherit, Name, NameClass, NamespaceDeclaration, Parameter, Pattern, Schema,
        SchemaBody, Start,
    },
};
use alloc::borrow::Cow;
use winnow::{
    Parser,
    ascii::{alpha1, hex_digit1, multispace1},
    combinator::{alt, delimited, empty, not, opt, preceded, repeat, separated, terminated},
    error::ContextError,
    token::{one_of, take_till, take_while},
};

type ParserError = ContextError;

type ParserResult<Output> = Result<Output, ParserError>;

const IDENTIFIER_COMPONENT_SEPARATOR: char = '.';

pub fn schema(input: &mut &str) -> ParserResult<Schema> {
    blanked((
        repeat(0.., declaration),
        alt((
            repeat(1.., grammar_content).map(|contents| SchemaBody::Grammar(Grammar { contents })),
            pattern.map(SchemaBody::Pattern),
            empty.value(SchemaBody::Grammar(Grammar { contents: vec![] })),
        )),
    ))
    .map(|(declarations, body)| Schema { declarations, body })
    .parse_next(input)
}

fn declaration(input: &mut &str) -> ParserResult<Declaration> {
    blanked(alt((
        namespace_declaration.map(Declaration::Namespace),
        default_namespace_declaration.map(Declaration::DefaultNamespace),
        datatypes_declaration.map(Declaration::Datatypes),
    )))
    .parse_next(input)
}

fn namespace_declaration(input: &mut &str) -> ParserResult<NamespaceDeclaration> {
    (keyword("namespace"), identifier, symbol("="), literal)
        .map(|(_, prefix, _, uri)| NamespaceDeclaration { prefix, uri })
        .parse_next(input)
}

fn default_namespace_declaration(input: &mut &str) -> ParserResult<DefaultNamespaceDeclaration> {
    (
        keyword("default"),
        keyword("namespace"),
        opt(identifier),
        symbol("="),
        literal,
    )
        .map(|(_, _, prefix, _, uri)| DefaultNamespaceDeclaration { prefix, uri })
        .parse_next(input)
}

fn datatypes_declaration(input: &mut &str) -> ParserResult<DatatypesDeclaration> {
    (keyword("datatypes"), opt(identifier), symbol("="), literal)
        .map(|(_, prefix, _, uri)| DatatypesDeclaration { prefix, uri })
        .parse_next(input)
}

fn grammar(input: &mut &str) -> ParserResult<Grammar> {
    repeat(0.., grammar_content)
        .map(|items| Grammar { contents: items })
        .parse_next(input)
}

fn grammar_content(input: &mut &str) -> ParserResult<GrammarContent> {
    annotated(alt((
        annotation_element.map(GrammarContent::Annotation),
        start.map(GrammarContent::Start),
        definition.map(GrammarContent::Definition),
        div(grammar).map(GrammarContent::Div),
        include,
    )))
    .parse_next(input)
}

fn include_content(input: &mut &str) -> ParserResult<IncludeContent> {
    annotated(alt((
        annotation_element.map(IncludeContent::Annotation),
        start.map(IncludeContent::Start),
        definition.map(IncludeContent::Definition),
        div(repeat(0.., include_content)).map(IncludeContent::Div),
    )))
    .parse_next(input)
}

fn start(input: &mut &str) -> ParserResult<Start> {
    (keyword("start"), assignment_operator, pattern)
        .map(|(_, combine, pattern)| Start { combine, pattern })
        .parse_next(input)
}

fn definition(input: &mut &str) -> ParserResult<Definition> {
    (identifier, assignment_operator, pattern)
        .map(|(name, combine, pattern)| Definition {
            name,
            combine,
            pattern,
        })
        .parse_next(input)
}

fn div<'a, T>(
    contents: impl Parser<&'a str, T, ParserError>,
) -> impl Parser<&'a str, T, ParserError> {
    preceded(keyword("div"), braced(contents))
}

fn include(input: &mut &str) -> ParserResult<GrammarContent> {
    (
        keyword("include"),
        literal,
        opt(inherit),
        opt(braced(repeat(0.., include_content))),
    )
        .map(|(_, uri, inherit, contents)| {
            GrammarContent::Include(Include {
                uri,
                inherit,
                contents: contents.unwrap_or_default(),
            })
        })
        .parse_next(input)
}

fn inherit(input: &mut &str) -> ParserResult<Inherit> {
    preceded((keyword("inherit"), symbol("=")), identifier)
        .map(|prefix| Inherit { prefix })
        .parse_next(input)
}

fn assignment_operator(input: &mut &str) -> ParserResult<Option<Combine>> {
    alt((
        symbol("|=").value(Some(Combine::Choice)),
        symbol("&=").value(Some(Combine::Interleave)),
        symbol("=").value(None),
    ))
    .parse_next(input)
}

fn pattern(input: &mut &str) -> ParserResult<Pattern> {
    separated(1.., interleave_pattern, symbol("|"))
        .map(|patterns| fold_patterns(patterns, Pattern::Choice))
        .parse_next(input)
}

fn interleave_pattern(input: &mut &str) -> ParserResult<Pattern> {
    separated(1.., group_pattern, symbol("&"))
        .map(|patterns| fold_patterns(patterns, Pattern::Interleave))
        .parse_next(input)
}

fn group_pattern(input: &mut &str) -> ParserResult<Pattern> {
    separated(1.., quantified_pattern, symbol(","))
        .map(|patterns| fold_patterns(patterns, Pattern::Group))
        .parse_next(input)
}

fn quantified_pattern(input: &mut &str) -> ParserResult<Pattern> {
    (
        primary_pattern,
        repeat(0.., follow_annotation),
        opt(alt((
            symbol("?").value("?"),
            symbol("*").value("*"),
            symbol("+").value("+"),
        ))),
    )
        .map(|(pattern, (), quantifier)| match quantifier {
            Some("?") => Pattern::Optional(pattern.into()),
            Some("*") => Pattern::Many0(pattern.into()),
            Some("+") => Pattern::Many1(pattern.into()),
            // TODO Prevent an invalid quantifier.
            Some(_) | None => pattern,
        })
        .parse_next(input)
}

fn primary_pattern(input: &mut &str) -> ParserResult<Pattern> {
    annotated(alt((
        alt((
            element_pattern,
            attribute_pattern,
            list_pattern,
            grammar_pattern,
            external_pattern,
            text_pattern,
            empty_pattern,
            not_allowed_pattern,
        )),
        value_pattern,
        data_pattern,
        name_pattern,
        parenthesized(pattern),
    )))
    .parse_next(input)
}

fn element_pattern(input: &mut &str) -> ParserResult<Pattern> {
    (keyword("element"), name_class, braced(pattern))
        .map(|(_, name_class, pattern)| Pattern::Element {
            name_class,
            pattern: pattern.into(),
        })
        .parse_next(input)
}

fn attribute_pattern(input: &mut &str) -> ParserResult<Pattern> {
    (keyword("attribute"), name_class, braced(pattern))
        .map(|(_, name_class, pattern)| Pattern::Attribute {
            name_class,
            pattern: pattern.into(),
        })
        .parse_next(input)
}

fn list_pattern(input: &mut &str) -> ParserResult<Pattern> {
    preceded(keyword("list"), braced(pattern))
        .map(|pattern| Pattern::List(pattern.into()))
        .parse_next(input)
}

fn grammar_pattern(input: &mut &str) -> ParserResult<Pattern> {
    preceded(keyword("grammar"), braced(grammar))
        .map(Pattern::Grammar)
        .parse_next(input)
}

fn external_pattern(input: &mut &str) -> ParserResult<Pattern> {
    preceded(keyword("external"), literal)
        .map(Pattern::External)
        .parse_next(input)
}

fn text_pattern(input: &mut &str) -> ParserResult<Pattern> {
    keyword("text").value(Pattern::Text).parse_next(input)
}

fn empty_pattern(input: &mut &str) -> ParserResult<Pattern> {
    keyword("empty").value(Pattern::Empty).parse_next(input)
}

fn not_allowed_pattern(input: &mut &str) -> ParserResult<Pattern> {
    keyword("notAllowed")
        .value(Pattern::NotAllowed)
        .parse_next(input)
}

fn name_pattern(input: &mut &str) -> ParserResult<Pattern> {
    name.map(Pattern::Name).parse_next(input)
}

fn data_pattern(input: &mut &str) -> ParserResult<Pattern> {
    (
        datatype_name,
        opt(parameters),
        opt(preceded(symbol("-"), pattern)),
    )
        .map(|(name, parameters, except_pattern)| Pattern::Data {
            name,
            parameters: parameters.unwrap_or_default(),
            except: except_pattern.map(Box::new),
        })
        .parse_next(input)
}

fn value_pattern(input: &mut &str) -> ParserResult<Pattern> {
    (opt(datatype_name), literal)
        .map(|(name, value)| Pattern::Value { name, value })
        .parse_next(input)
}

fn datatype_name(input: &mut &str) -> ParserResult<DatatypeName> {
    alt((
        keyword("string").value(DatatypeName::String),
        keyword("token").value(DatatypeName::Token),
        name.verify(|name| name.prefix.is_some())
            .map(DatatypeName::Name),
    ))
    .parse_next(input)
}

fn name_class(input: &mut &str) -> ParserResult<NameClass> {
    separated(1.., name_class_choice, symbol("|"))
        .map(|mut classes: Vec<_>| {
            if classes.len() == 1
                && let Some(class) = classes.pop()
            {
                class
            } else {
                NameClass::Choice(classes)
            }
        })
        .parse_next(input)
}

fn name_class_choice(input: &mut &str) -> ParserResult<NameClass> {
    (
        primary_name_class,
        opt(preceded(symbol("-"), primary_name_class)),
    )
        .map(|(base, except)| match except {
            Some(except) => NameClass::Except {
                base: Box::new(base),
                except: Box::new(except),
            },
            None => base,
        })
        .parse_next(input)
}

fn primary_name_class(input: &mut &str) -> ParserResult<NameClass> {
    blanked(alt((
        "*".value(NameClass::Any),
        (raw_identifier, ':', '*').map(|(prefix, _, _)| NameClass::Namespace(Some(prefix))),
        name.map(NameClass::Name),
        parenthesized(name_class),
    )))
    .parse_next(input)
}

fn parameters(input: &mut &str) -> ParserResult<Vec<Parameter>> {
    braced(preceded(
        not(symbol(",")),
        repeat(0.., preceded(opt(symbol(",")), parameter)),
    ))
    .parse_next(input)
}

fn parameter(input: &mut &str) -> ParserResult<Parameter> {
    (name, symbol("="), literal)
        .map(|(name, _, value)| Parameter { name, value })
        .parse_next(input)
}

fn annotation_element(input: &mut &str) -> ParserResult<AnnotationElement> {
    (
        name,
        bracketed((
            repeat(0.., annotation_attribute),
            repeat(0.., alt((annotation_element.value(()), literal.value(())))),
        )),
    )
        .map(|(name, (attributes, ()))| AnnotationElement { name, attributes })
        .parse_next(input)
}

fn annotation(
    input: &mut &str,
) -> ParserResult<(Vec<AnnotationAttribute>, Vec<AnnotationElement>)> {
    bracketed((
        repeat(0.., annotation_attribute),
        repeat(0.., annotation_element),
    ))
    .parse_next(input)
}

fn annotation_attribute(input: &mut &str) -> ParserResult<AnnotationAttribute> {
    (name, symbol("="), literal)
        .map(|(name, _, value)| AnnotationAttribute { name, value })
        .parse_next(input)
}

fn annotated<'a, T>(
    parser: impl Parser<&'a str, T, ParserError>,
) -> impl Parser<&'a str, T, ParserError> {
    preceded(repeat(0.., annotation).map(|()| ()), parser)
}

fn follow_annotation(input: &mut &str) -> ParserResult<()> {
    (symbol(">>"), annotation_element)
        .value(())
        .parse_next(input)
}

fn name(input: &mut &str) -> ParserResult<Name> {
    blanked((opt(terminated(raw_identifier, ':')), raw_identifier))
        .map(|(prefix, local)| Name { prefix, local })
        .parse_next(input)
}

fn identifier(input: &mut &str) -> ParserResult<Identifier> {
    blanked(raw_identifier).parse_next(input)
}

fn raw_identifier(input: &mut &str) -> ParserResult<Identifier> {
    preceded(
        opt('\\'),
        separated(
            1..,
            (alpha1, take_while(0.., is_identifier_char)).take(),
            IDENTIFIER_COMPONENT_SEPARATOR,
        ),
    )
    .map(|mut parts: Vec<&str>| Identifier {
        component: parts.remove(0).to_owned(),
        sub_components: parts.into_iter().map(ToOwned::to_owned).collect(),
    })
    .parse_next(input)
}

fn literal(input: &mut &str) -> ParserResult<String> {
    separated(1.., literal_segment, symbol("~"))
        .map(|segments: Vec<_>| segments.join(""))
        .parse_next(input)
}

fn literal_segment(input: &mut &str) -> ParserResult<String> {
    blanked(alt((quoted('"', "\\\""), quoted('\'', "\\'")))).parse_next(input)
}

fn quoted<'a>(delimiter: char, not: &'static str) -> impl Parser<&'a str, String, ParserError> {
    delimited(
        delimiter,
        repeat(
            0..,
            alt((
                escape_sequence.map(|character| Cow::Owned(character.into())),
                // TODO Reject malformed escape sequences instead of keeping
                // them as literal text.
                "\\".map(Cow::Borrowed),
                take_till(1.., |character| not.contains(character)).map(Cow::Borrowed),
            )),
        )
        .fold(String::new, |mut string, piece| {
            string.push_str(&piece);
            string
        }),
        delimiter,
    )
}

fn keyword<'a>(keyword: &'static str) -> impl Parser<&'a str, &'a str, ParserError> {
    blanked(terminated(
        keyword,
        not(one_of(|character| {
            is_identifier_char(character) || character == IDENTIFIER_COMPONENT_SEPARATOR
        })),
    ))
}

fn symbol<'a>(symbol: &'static str) -> impl Parser<&'a str, &'a str, ParserError> {
    blanked(symbol)
}

fn parenthesized<'a, T>(
    parser: impl Parser<&'a str, T, ParserError>,
) -> impl Parser<&'a str, T, ParserError> {
    delimited(symbol("("), parser, symbol(")"))
}

fn braced<'a, T>(
    parser: impl Parser<&'a str, T, ParserError>,
) -> impl Parser<&'a str, T, ParserError> {
    delimited(symbol("{"), parser, symbol("}"))
}

fn bracketed<'a, T>(
    parser: impl Parser<&'a str, T, ParserError>,
) -> impl Parser<&'a str, T, ParserError> {
    delimited(symbol("["), parser, symbol("]"))
}

fn blanked<'a, T>(
    parser: impl Parser<&'a str, T, ParserError>,
) -> impl Parser<&'a str, T, ParserError> {
    delimited(blank, parser, blank)
}

fn blank(input: &mut &str) -> ParserResult<()> {
    repeat(0.., alt((multispace1.value(()), comment))).parse_next(input)
}

fn comment(input: &mut &str) -> ParserResult<()> {
    (preceded("#", take_till(0.., '\n')), opt('\n'))
        .value(())
        .parse_next(input)
}

// TODO Parse escape sequences with multiple `x` characters.
// TODO Reject code points invalid in XML.
fn escape_sequence(input: &mut &str) -> ParserResult<char> {
    delimited("\\x{", hex_digit1, '}')
        .verify_map(|digits| char::from_u32(u32::from_str_radix(digits, 16).ok()?))
        .parse_next(input)
}

const fn is_identifier_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_' || character == '-'
}

fn fold_patterns(mut patterns: Vec<Pattern>, constructor: fn(Vec<Pattern>) -> Pattern) -> Pattern {
    if patterns.len() == 1
        && let Some(pattern) = patterns.pop()
    {
        pattern
    } else {
        constructor(patterns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;

    mod identifier {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_html() {
            assert_eq!(
                identifier.parse_peek("html"),
                Ok((
                    "",
                    Identifier {
                        component: "html".into(),
                        sub_components: vec![],
                    }
                ))
            );
        }

        #[test]
        fn parse_svg() {
            assert_eq!(
                identifier.parse_peek("svg"),
                Ok((
                    "",
                    Identifier {
                        component: "svg".into(),
                        sub_components: vec![],
                    }
                ))
            );
        }

        #[test]
        fn parse_common_attributes() {
            assert_eq!(
                identifier.parse_peek("common.attributes"),
                Ok((
                    "",
                    Identifier {
                        component: "common".into(),
                        sub_components: vec!["attributes".into()],
                    }
                ))
            );
        }

        #[test]
        fn parse_escaped_keyword() {
            assert_eq!(
                identifier.parse_peek("\\element"),
                Ok((
                    "",
                    Identifier {
                        component: "element".into(),
                        sub_components: vec![],
                    }
                ))
            );
        }

        #[test]
        fn fail_on_invalid_character() {
            assert!(identifier.parse_peek("!invalid").is_err());
        }
    }

    mod literal {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_double_quoted_string() {
            assert_eq!(
                literal.parse_peek("\"http://www.w3.org/1999/xhtml\""),
                Ok(("", "http://www.w3.org/1999/xhtml".into()))
            );
        }

        #[test]
        fn parse_single_quoted_string() {
            assert_eq!(
                literal.parse_peek("'http://www.w3.org/2000/svg'"),
                Ok(("", "http://www.w3.org/2000/svg".into()))
            );
        }

        #[test]
        fn parse_concatenated_literals() {
            assert_eq!(
                literal.parse_peek("\"foo\" ~ \"bar\""),
                Ok(("", "foobar".into()))
            );
        }

        #[test]
        fn parse_escape_sequence() {
            assert_eq!(literal.parse_peek("\"\\x{A}\""), Ok(("", "\n".into())));
        }

        #[test]
        fn keep_backslash() {
            assert_eq!(
                literal.parse_peek(r#""\s*\S\s*""#),
                Ok(("", r"\s*\S\s*".into()))
            );
        }

        #[test]
        fn parse_quote_in_other_quotes() {
            assert_eq!(literal.parse_peek("'\"'"), Ok(("", "\"".into())));
            assert_eq!(literal.parse_peek("\"'\""), Ok(("", "'".into())));
        }
    }

    mod name {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_unprefixed_name() {
            assert_eq!(
                name.parse_peek("div"),
                Ok((
                    "",
                    Name {
                        prefix: None,
                        local: Identifier {
                            component: "div".into(),
                            sub_components: vec![],
                        },
                    }
                ))
            );
        }

        #[test]
        fn parse_prefixed_name() {
            assert_eq!(
                name.parse_peek("html:div"),
                Ok((
                    "",
                    Name {
                        prefix: Some(Identifier {
                            component: "html".into(),
                            sub_components: vec![],
                        }),
                        local: Identifier {
                            component: "div".into(),
                            sub_components: vec![],
                        },
                    }
                ))
            );
        }

        #[test]
        fn parse_prefixed_name_with_dots() {
            assert_eq!(
                name.parse_peek("xsd:integer"),
                Ok((
                    "",
                    Name {
                        prefix: Some(Identifier {
                            component: "xsd".into(),
                            sub_components: vec![],
                        }),
                        local: Identifier {
                            component: "integer".into(),
                            sub_components: vec![],
                        },
                    }
                ))
            );
        }
    }

    mod blank {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_whitespace() {
            assert_eq!(blank.parse_peek("  \n\t  "), Ok(("", ())));
        }

        #[test]
        fn parse_comments() {
            assert_eq!(blank.parse_peek("# comment\n# another"), Ok(("", ())));
        }

        #[test]
        fn parse_mixed_whitespace_and_comments() {
            assert_eq!(blank.parse_peek("  # comment\n  "), Ok(("", ())));
        }
    }

    mod name_class {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_any_name() {
            assert_eq!(name_class.parse_peek("*"), Ok(("", NameClass::Any)));
        }

        #[test]
        fn parse_ns_name() {
            assert_eq!(
                name_class.parse_peek("html:*"),
                Ok((
                    "",
                    NameClass::Namespace(Some(Identifier {
                        component: "html".into(),
                        sub_components: vec![],
                    }))
                ))
            );
        }

        #[test]
        fn parse_name() {
            assert_eq!(
                name_class.parse_peek("svg:rect"),
                Ok((
                    "",
                    NameClass::Name(Name {
                        prefix: Some(Identifier {
                            component: "svg".into(),
                            sub_components: vec![],
                        }),
                        local: Identifier {
                            component: "rect".into(),
                            sub_components: vec![],
                        },
                    })
                ))
            );
        }

        #[test]
        fn parse_choice() {
            assert_eq!(
                name_class.parse_peek("html:div | html:span"),
                Ok((
                    "",
                    NameClass::Choice(vec![
                        NameClass::Name(Name {
                            prefix: Some(Identifier {
                                component: "html".into(),
                                sub_components: vec![],
                            }),
                            local: Identifier {
                                component: "div".into(),
                                sub_components: vec![],
                            },
                        }),
                        NameClass::Name(Name {
                            prefix: Some(Identifier {
                                component: "html".into(),
                                sub_components: vec![],
                            }),
                            local: Identifier {
                                component: "span".into(),
                                sub_components: vec![],
                            },
                        }),
                    ])
                ))
            );
        }

        #[test]
        fn parse_except() {
            assert_eq!(
                name_class.parse_peek("html:* - html:script"),
                Ok((
                    "",
                    NameClass::Except {
                        base: Box::new(NameClass::Namespace(Some(Identifier {
                            component: "html".into(),
                            sub_components: vec![],
                        }))),
                        except: Box::new(NameClass::Name(Name {
                            prefix: Some(Identifier {
                                component: "html".into(),
                                sub_components: vec![],
                            }),
                            local: Identifier {
                                component: "script".into(),
                                sub_components: vec![],
                            },
                        })),
                    }
                ))
            );
        }
    }

    mod pattern {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_element() {
            assert_eq!(
                pattern.parse_peek("element html { empty }"),
                Ok((
                    "",
                    Pattern::Element {
                        name_class: NameClass::Name(Name {
                            prefix: None,
                            local: Identifier {
                                component: "html".into(),
                                sub_components: vec![],
                            },
                        }),
                        pattern: Box::new(Pattern::Empty),
                    }
                ))
            );
        }

        #[test]
        fn parse_attribute() {
            assert_eq!(
                pattern.parse_peek("attribute id { text }"),
                Ok((
                    "",
                    Pattern::Attribute {
                        name_class: NameClass::Name(Name {
                            prefix: None,
                            local: Identifier {
                                component: "id".into(),
                                sub_components: vec![],
                            },
                        }),
                        pattern: Box::new(Pattern::Text),
                    }
                ))
            );
        }

        #[test]
        fn parse_choice() {
            assert_eq!(
                pattern.parse_peek("text | empty"),
                Ok(("", Pattern::Choice(vec![Pattern::Text, Pattern::Empty])))
            );
        }

        #[test]
        fn parse_interleave() {
            assert_eq!(
                pattern.parse_peek("text & empty"),
                Ok(("", Pattern::Interleave(vec![Pattern::Text, Pattern::Empty])))
            );
        }

        #[test]
        fn parse_group() {
            assert_eq!(
                pattern.parse_peek("text , empty"),
                Ok(("", Pattern::Group(vec![Pattern::Text, Pattern::Empty])))
            );
        }

        #[test]
        fn parse_quantifiers() {
            assert_eq!(
                pattern.parse_peek("text?"),
                Ok(("", Pattern::Optional(Box::new(Pattern::Text))))
            );
            assert_eq!(
                pattern.parse_peek("text*"),
                Ok(("", Pattern::Many0(Box::new(Pattern::Text))))
            );
            assert_eq!(
                pattern.parse_peek("text+"),
                Ok(("", Pattern::Many1(Box::new(Pattern::Text))))
            );
        }

        #[test]
        fn parse_data() {
            assert_eq!(
                pattern.parse_peek("xsd:integer { minInclusive = \"1\" }"),
                Ok((
                    "",
                    Pattern::Data {
                        name: DatatypeName::Name(Name {
                            prefix: Some(Identifier {
                                component: "xsd".into(),
                                sub_components: vec![],
                            }),
                            local: Identifier {
                                component: "integer".into(),
                                sub_components: vec![],
                            },
                        }),
                        parameters: vec![Parameter {
                            name: Name {
                                prefix: None,
                                local: Identifier {
                                    component: "minInclusive".into(),
                                    sub_components: vec![],
                                },
                            },
                            value: "1".into(),
                        }],
                        except: None,
                    }
                ))
            );
        }

        #[test]
        fn parse_data_with_prefixed_name() {
            assert_eq!(
                pattern.parse_peek("xsd:integer"),
                Ok((
                    "",
                    Pattern::Data {
                        name: DatatypeName::Name(Name {
                            prefix: Some(Identifier {
                                component: "xsd".into(),
                                sub_components: vec![],
                            }),
                            local: Identifier {
                                component: "integer".into(),
                                sub_components: vec![],
                            },
                        }),
                        parameters: vec![],
                        except: None,
                    }
                ))
            );
        }

        #[test]
        fn parse_data_with_primitive_type() {
            assert_eq!(
                pattern.parse_peek("string"),
                Ok((
                    "",
                    Pattern::Data {
                        name: DatatypeName::String,
                        parameters: vec![],
                        except: None,
                    }
                ))
            );
        }

        #[test]
        fn parse_name_pattern() {
            assert_eq!(
                pattern.parse_peek("foo"),
                Ok((
                    "",
                    Pattern::Name(Name {
                        prefix: None,
                        local: Identifier {
                            component: "foo".into(),
                            sub_components: vec![],
                        },
                    })
                ))
            );
        }

        #[test]
        fn parse_value() {
            assert_eq!(
                pattern.parse_peek("string \"auto\""),
                Ok((
                    "",
                    Pattern::Value {
                        name: Some(DatatypeName::String),
                        value: "auto".into(),
                    }
                ))
            );
        }

        #[test]
        fn respect_precedence() {
            // , > & > |
            assert_eq!(
                pattern.parse_peek("a , b & c | d"),
                Ok((
                    "",
                    Pattern::Choice(vec![
                        Pattern::Interleave(vec![
                            Pattern::Group(vec![
                                Pattern::Name(Name {
                                    prefix: None,
                                    local: Identifier {
                                        component: "a".into(),
                                        sub_components: vec![]
                                    }
                                }),
                                Pattern::Name(Name {
                                    prefix: None,
                                    local: Identifier {
                                        component: "b".into(),
                                        sub_components: vec![]
                                    }
                                }),
                            ]),
                            Pattern::Name(Name {
                                prefix: None,
                                local: Identifier {
                                    component: "c".into(),
                                    sub_components: vec![]
                                }
                            }),
                        ]),
                        Pattern::Name(Name {
                            prefix: None,
                            local: Identifier {
                                component: "d".into(),
                                sub_components: vec![]
                            }
                        }),
                    ])
                ))
            );
        }
    }

    mod declaration {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_namespace_declaration() {
            assert_eq!(
                declaration.parse_peek("namespace html = \"http://www.w3.org/1999/xhtml\""),
                Ok((
                    "",
                    Declaration::Namespace(NamespaceDeclaration {
                        prefix: Identifier {
                            component: "html".into(),
                            sub_components: vec![],
                        },
                        uri: "http://www.w3.org/1999/xhtml".into(),
                    })
                ))
            );
        }

        #[test]
        fn parse_default_namespace_declaration() {
            assert_eq!(
                declaration.parse_peek("default namespace = \"http://www.w3.org/1999/xhtml\""),
                Ok((
                    "",
                    Declaration::DefaultNamespace(DefaultNamespaceDeclaration {
                        prefix: None,
                        uri: "http://www.w3.org/1999/xhtml".into(),
                    })
                ))
            );
        }

        #[test]
        fn parse_default_namespace_declaration_with_prefix() {
            assert_eq!(
                declaration.parse_peek("default namespace svg = \"http://www.w3.org/2000/svg\""),
                Ok((
                    "",
                    Declaration::DefaultNamespace(DefaultNamespaceDeclaration {
                        prefix: Some(Identifier {
                            component: "svg".into(),
                            sub_components: vec![],
                        }),
                        uri: "http://www.w3.org/2000/svg".into(),
                    })
                ))
            );
        }

        #[test]
        fn parse_datatypes_declaration() {
            assert_eq!(
                declaration
                    .parse_peek("datatypes xsd = \"http://www.w3.org/2001/XMLSchema-datatypes\""),
                Ok((
                    "",
                    Declaration::Datatypes(DatatypesDeclaration {
                        prefix: Some(Identifier {
                            component: "xsd".into(),
                            sub_components: vec![],
                        }),
                        uri: "http://www.w3.org/2001/XMLSchema-datatypes".into(),
                    })
                ))
            );
        }
    }

    mod grammar {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_start() {
            assert_eq!(
                grammar.parse_peek("start = element html { empty }"),
                Ok((
                    "",
                    Grammar {
                        contents: vec![GrammarContent::Start(Start {
                            combine: None,
                            pattern: Pattern::Element {
                                name_class: NameClass::Name(Name {
                                    prefix: None,
                                    local: Identifier {
                                        component: "html".into(),
                                        sub_components: vec![],
                                    },
                                }),
                                pattern: Box::new(Pattern::Empty),
                            }
                        })]
                    }
                ))
            );
        }

        #[test]
        fn parse_definition() {
            assert_eq!(
                grammar.parse_peek("common.attrib = attribute class { text }"),
                Ok((
                    "",
                    Grammar {
                        contents: vec![GrammarContent::Definition(Definition {
                            name: Identifier {
                                component: "common".into(),
                                sub_components: vec!["attrib".into()],
                            },
                            combine: None,
                            pattern: Pattern::Attribute {
                                name_class: NameClass::Name(Name {
                                    prefix: None,
                                    local: Identifier {
                                        component: "class".into(),
                                        sub_components: vec![],
                                    },
                                }),
                                pattern: Box::new(Pattern::Text),
                            }
                        })]
                    }
                ))
            );
        }

        #[test]
        fn parse_include() {
            assert_eq!(
                grammar.parse_peek("include \"common.rnc\""),
                Ok((
                    "",
                    Grammar {
                        contents: vec![GrammarContent::Include(Include {
                            uri: "common.rnc".into(),
                            inherit: None,
                            contents: vec![],
                        })]
                    }
                ))
            );
        }

        #[test]
        fn parse_div() {
            assert_eq!(
                grammar.parse_peek("div { start = empty }"),
                Ok((
                    "",
                    Grammar {
                        contents: vec![GrammarContent::Div(Grammar {
                            contents: vec![GrammarContent::Start(Start {
                                combine: None,
                                pattern: Pattern::Empty,
                            })]
                        })]
                    }
                ))
            );
        }
    }

    mod schema {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_pattern_schema() {
            assert_eq!(
                schema.parse_peek("element html { empty }"),
                Ok((
                    "",
                    Schema {
                        declarations: vec![],
                        body: SchemaBody::Pattern(Pattern::Element {
                            name_class: NameClass::Name(Name {
                                prefix: None,
                                local: Identifier {
                                    component: "html".into(),
                                    sub_components: vec![],
                                },
                            }),
                            pattern: Box::new(Pattern::Empty),
                        })
                    }
                ))
            );
        }

        #[test]
        fn parse_grammar_schema() {
            assert_eq!(
                schema.parse_peek("start = empty"),
                Ok((
                    "",
                    Schema {
                        declarations: vec![],
                        body: SchemaBody::Grammar(Grammar {
                            contents: vec![GrammarContent::Start(Start {
                                combine: None,
                                pattern: Pattern::Empty,
                            })]
                        })
                    }
                ))
            );
        }

        #[test]
        fn parse_grammar_schema_with_trailing_whitespace() {
            assert_eq!(
                schema.parse_peek("start = empty  "),
                Ok((
                    "",
                    Schema {
                        declarations: vec![],
                        body: SchemaBody::Grammar(Grammar {
                            contents: vec![GrammarContent::Start(Start {
                                combine: None,
                                pattern: Pattern::Empty,
                            })]
                        })
                    }
                ))
            );
        }

        #[test]
        fn parse_schema_with_declarations() {
            assert_eq!(
                schema.parse_peek(indoc! {r#"
                    namespace html = "http://www.w3.org/1999/xhtml"
                    start = element html:html { empty }
                "#}),
                Ok((
                    "",
                    Schema {
                        declarations: vec![Declaration::Namespace(NamespaceDeclaration {
                            prefix: Identifier {
                                component: "html".into(),
                                sub_components: vec![],
                            },
                            uri: "http://www.w3.org/1999/xhtml".into(),
                        })],
                        body: SchemaBody::Grammar(Grammar {
                            contents: vec![GrammarContent::Start(Start {
                                combine: None,
                                pattern: Pattern::Element {
                                    name_class: NameClass::Name(Name {
                                        prefix: Some(Identifier {
                                            component: "html".into(),
                                            sub_components: vec![],
                                        }),
                                        local: Identifier {
                                            component: "html".into(),
                                            sub_components: vec![],
                                        },
                                    }),
                                    pattern: Box::new(Pattern::Empty),
                                }
                            })]
                        })
                    }
                ))
            );
        }
    }

    mod annotation {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_annotation_attribute() {
            assert_eq!(
                annotation_attribute.parse_peek("a:b = \"c\""),
                Ok((
                    "",
                    AnnotationAttribute {
                        name: Name {
                            prefix: Some(Identifier {
                                component: "a".into(),
                                sub_components: vec![],
                            }),
                            local: Identifier {
                                component: "b".into(),
                                sub_components: vec![],
                            },
                        },
                        value: "c".into(),
                    }
                ))
            );
        }

        #[test]
        fn parse_annotation_element() {
            assert_eq!(
                annotation_element.parse_peek("a:b [ c:d = \"e\" ]"),
                Ok((
                    "",
                    AnnotationElement {
                        name: Name {
                            prefix: Some(Identifier {
                                component: "a".into(),
                                sub_components: vec![],
                            }),
                            local: Identifier {
                                component: "b".into(),
                                sub_components: vec![],
                            },
                        },
                        attributes: vec![AnnotationAttribute {
                            name: Name {
                                prefix: Some(Identifier {
                                    component: "c".into(),
                                    sub_components: vec![],
                                }),
                                local: Identifier {
                                    component: "d".into(),
                                    sub_components: vec![],
                                },
                            },
                            value: "e".into(),
                        }],
                    }
                ))
            );
        }
    }

    mod assignment_operator {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_assignment() {
            assert_eq!(assignment_operator.parse_peek("="), Ok(("", None)));
        }

        #[test]
        fn parse_choice_assignment() {
            assert_eq!(
                assignment_operator.parse_peek("|="),
                Ok(("", Some(Combine::Choice)))
            );
        }

        #[test]
        fn parse_interleave_assignment() {
            assert_eq!(
                assignment_operator.parse_peek("&="),
                Ok(("", Some(Combine::Interleave)))
            );
        }
    }

    mod data_pattern {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_data_with_parameters() {
            assert_eq!(
                data_pattern.parse_peek("xsd:string { minLength = \"1\" }"),
                Ok((
                    "",
                    Pattern::Data {
                        name: DatatypeName::Name(Name {
                            prefix: Some(Identifier {
                                component: "xsd".into(),
                                sub_components: vec![],
                            }),
                            local: Identifier {
                                component: "string".into(),
                                sub_components: vec![],
                            },
                        }),
                        parameters: vec![Parameter {
                            name: Name {
                                prefix: None,
                                local: Identifier {
                                    component: "minLength".into(),
                                    sub_components: vec![],
                                },
                            },
                            value: "1".into(),
                        }],
                        except: None,
                    }
                ))
            );
        }

        #[test]
        fn parse_data_with_except() {
            assert_eq!(
                data_pattern.parse_peek("xsd:string - \"foo\""),
                Ok((
                    "",
                    Pattern::Data {
                        name: DatatypeName::Name(Name {
                            prefix: Some(Identifier {
                                component: "xsd".into(),
                                sub_components: vec![],
                            }),
                            local: Identifier {
                                component: "string".into(),
                                sub_components: vec![],
                            },
                        }),
                        parameters: vec![],
                        except: Some(Box::new(Pattern::Value {
                            name: None,
                            value: "foo".into(),
                        })),
                    }
                ))
            );
        }

        #[test]
        fn parse_plain_prefixed_name() {
            assert_eq!(
                data_pattern.parse_peek("xsd:string"),
                Ok((
                    "",
                    Pattern::Data {
                        name: DatatypeName::Name(Name {
                            prefix: Some(Identifier {
                                component: "xsd".into(),
                                sub_components: vec![],
                            }),
                            local: Identifier {
                                component: "string".into(),
                                sub_components: vec![],
                            },
                        }),
                        parameters: vec![],
                        except: None,
                    }
                ))
            );
        }

        #[test]
        fn parse_primitive_type() {
            assert_eq!(
                data_pattern.parse_peek("token"),
                Ok((
                    "",
                    Pattern::Data {
                        name: DatatypeName::Token,
                        parameters: vec![],
                        except: None,
                    }
                ))
            );
        }

        #[test]
        fn fail_on_plain_unprefixed_name() {
            assert!(data_pattern.parse_peek("foo").is_err());
        }
    }

    mod inherit {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_inherit() {
            assert_eq!(
                inherit.parse_peek("inherit = xhtml"),
                Ok((
                    "",
                    Inherit {
                        prefix: Identifier {
                            component: "xhtml".into(),
                            sub_components: vec![],
                        }
                    }
                ))
            );
        }
    }

    mod parameter {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_parameter() {
            assert_eq!(
                parameter.parse_peek("minLength = \"1\""),
                Ok((
                    "",
                    Parameter {
                        name: Name {
                            prefix: None,
                            local: Identifier {
                                component: "minLength".into(),
                                sub_components: vec![],
                            },
                        },
                        value: "1".into(),
                    }
                ))
            );
        }
    }

    mod element_pattern {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_element() {
            assert_eq!(
                element_pattern.parse_peek("element html { empty }"),
                Ok((
                    "",
                    Pattern::Element {
                        name_class: NameClass::Name(Name {
                            prefix: None,
                            local: Identifier {
                                component: "html".into(),
                                sub_components: vec![],
                            },
                        }),
                        pattern: Box::new(Pattern::Empty),
                    }
                ))
            );
        }
    }

    mod attribute_pattern {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_attribute() {
            assert_eq!(
                attribute_pattern.parse_peek("attribute id { text }"),
                Ok((
                    "",
                    Pattern::Attribute {
                        name_class: NameClass::Name(Name {
                            prefix: None,
                            local: Identifier {
                                component: "id".into(),
                                sub_components: vec![],
                            },
                        }),
                        pattern: Box::new(Pattern::Text),
                    }
                ))
            );
        }
    }

    mod list_pattern {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_list() {
            assert_eq!(
                list_pattern.parse_peek("list { text }"),
                Ok(("", Pattern::List(Box::new(Pattern::Text))))
            );
        }
    }

    mod text_pattern {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_text() {
            assert_eq!(text_pattern.parse_peek("text"), Ok(("", Pattern::Text)));
        }
    }

    mod empty_pattern {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_empty() {
            assert_eq!(empty_pattern.parse_peek("empty"), Ok(("", Pattern::Empty)));
        }
    }

    mod not_allowed_pattern {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_not_allowed() {
            assert_eq!(
                not_allowed_pattern.parse_peek("notAllowed"),
                Ok(("", Pattern::NotAllowed))
            );
        }
    }

    mod external_pattern {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_external() {
            assert_eq!(
                external_pattern.parse_peek("external \"common.rnc\""),
                Ok(("", Pattern::External("common.rnc".into())))
            );
        }
    }

    mod grammar_pattern {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_grammar() {
            assert_eq!(
                grammar_pattern.parse_peek("grammar { start = empty }"),
                Ok((
                    "",
                    Pattern::Grammar(Grammar {
                        contents: vec![GrammarContent::Start(Start {
                            combine: None,
                            pattern: Pattern::Empty,
                        })]
                    })
                ))
            );
        }
    }

    mod primary_name_class {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_any_name() {
            assert_eq!(primary_name_class.parse_peek("*"), Ok(("", NameClass::Any)));
        }

        #[test]
        fn parse_ns_name() {
            assert_eq!(
                primary_name_class.parse_peek("html:*"),
                Ok((
                    "",
                    NameClass::Namespace(Some(Identifier {
                        component: "html".into(),
                        sub_components: vec![],
                    }))
                ))
            );
        }

        #[test]
        fn parse_parenthesized() {
            assert_eq!(
                primary_name_class.parse_peek("(html:div)"),
                Ok((
                    "",
                    NameClass::Name(Name {
                        prefix: Some(Identifier {
                            component: "html".into(),
                            sub_components: vec![],
                        }),
                        local: Identifier {
                            component: "div".into(),
                            sub_components: vec![],
                        },
                    })
                ))
            );
        }
    }

    mod start {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_start() {
            assert_eq!(
                start.parse_peek("start = empty"),
                Ok((
                    "",
                    Start {
                        combine: None,
                        pattern: Pattern::Empty,
                    }
                ))
            );
        }

        #[test]
        fn parse_start_with_choice_assignment() {
            assert_eq!(
                start.parse_peek("start |= empty"),
                Ok((
                    "",
                    Start {
                        combine: Some(Combine::Choice),
                        pattern: Pattern::Empty,
                    }
                ))
            );
        }
    }

    mod definition {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_definition() {
            assert_eq!(
                definition.parse_peek("foo = text"),
                Ok((
                    "",
                    Definition {
                        name: Identifier {
                            component: "foo".into(),
                            sub_components: vec![],
                        },
                        combine: None,
                        pattern: Pattern::Text,
                    }
                ))
            );
        }
    }

    mod div {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_div() {
            assert_eq!(
                div(grammar).parse_peek("div { start = empty }"),
                Ok((
                    "",
                    Grammar {
                        contents: vec![GrammarContent::Start(Start {
                            combine: None,
                            pattern: Pattern::Empty,
                        })]
                    }
                ))
            );
        }

        #[test]
        fn parse_choice_definition() {
            assert_eq!(
                grammar.parse_peek("MathExpression |= PresentationExpression"),
                Ok((
                    "",
                    Grammar {
                        contents: vec![GrammarContent::Definition(Definition {
                            name: Identifier {
                                component: "MathExpression".into(),
                                sub_components: vec![],
                            },
                            combine: Some(Combine::Choice),
                            pattern: Pattern::Name(Name {
                                prefix: None,
                                local: Identifier {
                                    component: "PresentationExpression".into(),
                                    sub_components: vec![],
                                },
                            }),
                        })]
                    }
                ))
            );
        }

        #[test]
        fn parse_multiple_definitions() {
            assert_eq!(
                grammar.parse_peek(indoc! {r#"
                    foo = text
                    bar |= empty
                "#}),
                Ok((
                    "",
                    Grammar {
                        contents: vec![
                            GrammarContent::Definition(Definition {
                                name: Identifier {
                                    component: "foo".into(),
                                    sub_components: vec![]
                                },
                                combine: None,
                                pattern: Pattern::Text,
                            }),
                            GrammarContent::Definition(Definition {
                                name: Identifier {
                                    component: "bar".into(),
                                    sub_components: vec![]
                                },
                                combine: Some(Combine::Choice),
                                pattern: Pattern::Empty,
                            }),
                        ]
                    }
                ))
            );
        }
    }

    mod include {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_include() {
            assert_eq!(
                include.parse_peek("include \"foo.rnc\""),
                Ok((
                    "",
                    GrammarContent::Include(Include {
                        uri: "foo.rnc".into(),
                        inherit: None,
                        contents: vec![],
                    })
                ))
            );
        }

        #[test]
        fn parse_include_with_inherit() {
            assert_eq!(
                include.parse_peek("include \"foo.rnc\" inherit = bar"),
                Ok((
                    "",
                    GrammarContent::Include(Include {
                        uri: "foo.rnc".into(),
                        inherit: Some(Inherit {
                            prefix: Identifier {
                                component: "bar".into(),
                                sub_components: vec![],
                            }
                        }),
                        contents: vec![],
                    })
                ))
            );
        }

        #[test]
        fn parse_include_with_definition() {
            assert_eq!(
                include.parse_peek("include \"foo.rnc\" { bar = empty }"),
                Ok((
                    "",
                    GrammarContent::Include(Include {
                        uri: "foo.rnc".into(),
                        inherit: None,
                        contents: vec![IncludeContent::Definition(Definition {
                            name: Identifier {
                                component: "bar".into(),
                                sub_components: vec![],
                            },
                            combine: None,
                            pattern: Pattern::Empty,
                        })],
                    })
                ))
            );
        }

        #[test]
        fn parse_include_with_start() {
            assert_eq!(
                include.parse_peek("include \"foo.rnc\" { start = empty }"),
                Ok((
                    "",
                    GrammarContent::Include(Include {
                        uri: "foo.rnc".into(),
                        inherit: None,
                        contents: vec![IncludeContent::Start(Start {
                            combine: None,
                            pattern: Pattern::Empty,
                        })],
                    })
                ))
            );
        }

        #[test]
        fn parse_include_with_div() {
            assert_eq!(
                include.parse_peek("include \"foo.rnc\" { div { start = empty } }"),
                Ok((
                    "",
                    GrammarContent::Include(Include {
                        uri: "foo.rnc".into(),
                        inherit: None,
                        contents: vec![IncludeContent::Div(vec![IncludeContent::Start(Start {
                            combine: None,
                            pattern: Pattern::Empty,
                        })])],
                    })
                ))
            );
        }
    }

    mod include_content {
        use super::*;

        #[test]
        fn fail_on_include() {
            assert!(include_content.parse_peek("include \"foo.rnc\"").is_err());
        }
    }

    mod annotated {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_annotated_pattern() {
            assert_eq!(
                annotated(text_pattern).parse_peek("[ a:b = \"c\" ] text"),
                Ok(("", Pattern::Text))
            );
        }
    }

    mod follow_annotation {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_follow_annotation() {
            assert_eq!(follow_annotation.parse_peek(">> a:b [ ]"), Ok(("", ())));
        }
    }

    mod symbol {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_symbol() {
            assert_eq!(symbol("|").parse_peek(" | "), Ok(("", "|")));
        }
    }

    mod parenthesized {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_parenthesized() {
            assert_eq!(
                parenthesized(text_pattern).parse_peek("( text )"),
                Ok(("", Pattern::Text))
            );
        }
    }

    mod braced {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_braced() {
            assert_eq!(
                braced(text_pattern).parse_peek("{ text }"),
                Ok(("", Pattern::Text))
            );
        }
    }

    mod bracketed {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_bracketed() {
            assert_eq!(
                bracketed(text_pattern).parse_peek("[ text ]"),
                Ok(("", Pattern::Text))
            );
        }
    }

    mod blanked {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_blanked() {
            assert_eq!(
                blanked(text_pattern).parse_peek("  text  "),
                Ok(("", Pattern::Text))
            );
        }
    }

    mod comment {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_comment() {
            assert_eq!(comment.parse_peek("# foo\n"), Ok(("", ())));
        }

        #[test]
        fn parse_comment_without_newline() {
            assert_eq!(comment.parse_peek("# foo"), Ok(("", ())));
        }
    }

    mod raw_identifier {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_raw_identifier() {
            assert_eq!(
                raw_identifier.parse_peek("foo.bar"),
                Ok((
                    "",
                    Identifier {
                        component: "foo".into(),
                        sub_components: vec!["bar".into()],
                    }
                ))
            );
        }

        #[test]
        fn parse_escaped_raw_identifier() {
            assert_eq!(
                raw_identifier.parse_peek("\\element"),
                Ok((
                    "",
                    Identifier {
                        component: "element".into(),
                        sub_components: vec![],
                    }
                ))
            );
        }
    }

    mod literal_segment {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_quoted_segment() {
            assert_eq!(
                literal_segment.parse_peek("\"foo\""),
                Ok(("", "foo".into()))
            );
        }
    }

    mod quoted {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_quoted_string() {
            assert_eq!(
                quoted('"', "\\\"").parse_peek("\"foo\""),
                Ok(("", "foo".into()))
            );
        }

        #[test]
        fn parse_empty_quoted_string() {
            assert_eq!(quoted('"', "\\\"").parse_peek("\"\""), Ok(("", "".into())));
        }

        #[test]
        fn keep_trailing_backslash() {
            assert_eq!(
                quoted('"', "\\\"").parse_peek("\"foo\\\""),
                Ok(("", "foo\\".into()))
            );
        }
    }

    mod escape_sequence {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_short_escape() {
            assert_eq!(escape_sequence.parse_peek("\\x{A}"), Ok(("", '\n')));
        }

        #[test]
        fn parse_long_escape() {
            assert_eq!(
                escape_sequence.parse_peek("\\x{1F600}"),
                Ok(("", '\u{1F600}'))
            );
        }

        #[test]
        fn fail_on_empty_escape() {
            assert!(escape_sequence.parse_peek("\\x{}").is_err());
        }

        #[test]
        fn fail_on_invalid_code_point() {
            assert!(escape_sequence.parse_peek("\\x{110000}").is_err());
        }

        #[test]
        fn fail_on_code_point_overflow() {
            assert!(escape_sequence.parse_peek("\\x{FFFFFFFFF}").is_err());
        }
    }

    mod name_class_choice {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_choice() {
            assert_eq!(
                name_class_choice.parse_peek("html:div - html:span"),
                Ok((
                    "",
                    NameClass::Except {
                        base: Box::new(NameClass::Name(Name {
                            prefix: Some(Identifier {
                                component: "html".into(),
                                sub_components: vec![],
                            }),
                            local: Identifier {
                                component: "div".into(),
                                sub_components: vec![],
                            },
                        })),
                        except: Box::new(NameClass::Name(Name {
                            prefix: Some(Identifier {
                                component: "html".into(),
                                sub_components: vec![],
                            }),
                            local: Identifier {
                                component: "span".into(),
                                sub_components: vec![],
                            },
                        })),
                    }
                ))
            );
        }
    }

    mod parameters {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_parameters() {
            assert_eq!(
                parameters.parse_peek("{ minLength = \"1\" }"),
                Ok((
                    "",
                    vec![Parameter {
                        name: Name {
                            prefix: None,
                            local: Identifier {
                                component: "minLength".into(),
                                sub_components: vec![],
                            },
                        },
                        value: "1".into(),
                    }]
                ))
            );
        }

        #[test]
        fn parse_no_parameters() {
            assert_eq!(parameters.parse_peek("{ }"), Ok(("", vec![])));
        }

        #[test]
        fn parse_parameters_separated_by_blanks() {
            assert_eq!(
                parameters.parse_peek("{ minLength = \"1\" maxLength = \"2\" }"),
                Ok((
                    "",
                    vec![
                        Parameter {
                            name: Name {
                                prefix: None,
                                local: Identifier {
                                    component: "minLength".into(),
                                    sub_components: vec![],
                                },
                            },
                            value: "1".into(),
                        },
                        Parameter {
                            name: Name {
                                prefix: None,
                                local: Identifier {
                                    component: "maxLength".into(),
                                    sub_components: vec![],
                                },
                            },
                            value: "2".into(),
                        },
                    ]
                ))
            );
        }

        #[test]
        fn parse_parameters_separated_by_commas() {
            assert_eq!(
                parameters.parse_peek("{ minLength = \"1\", maxLength = \"2\" }"),
                Ok((
                    "",
                    vec![
                        Parameter {
                            name: Name {
                                prefix: None,
                                local: Identifier {
                                    component: "minLength".into(),
                                    sub_components: vec![],
                                },
                            },
                            value: "1".into(),
                        },
                        Parameter {
                            name: Name {
                                prefix: None,
                                local: Identifier {
                                    component: "maxLength".into(),
                                    sub_components: vec![],
                                },
                            },
                            value: "2".into(),
                        },
                    ]
                ))
            );
        }

        #[test]
        fn fail_on_leading_comma() {
            assert!(parameters.parse_peek("{ , minLength = \"1\" }").is_err());
        }

        #[test]
        fn fail_on_trailing_comma() {
            assert!(parameters.parse_peek("{ minLength = \"1\", }").is_err());
        }

        #[test]
        fn fail_on_consecutive_commas() {
            assert!(
                parameters
                    .parse_peek("{ minLength = \"1\",, maxLength = \"2\" }")
                    .is_err()
            );
        }
    }

    mod datatype_name {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_string() {
            assert_eq!(
                datatype_name.parse_peek("string"),
                Ok(("", DatatypeName::String))
            );
        }

        #[test]
        fn parse_token() {
            assert_eq!(
                datatype_name.parse_peek("token"),
                Ok(("", DatatypeName::Token))
            );
        }

        #[test]
        fn parse_colon_name() {
            assert_eq!(
                datatype_name.parse_peek("xsd:integer"),
                Ok((
                    "",
                    DatatypeName::Name(Name {
                        prefix: Some(Identifier {
                            component: "xsd".into(),
                            sub_components: vec![],
                        }),
                        local: Identifier {
                            component: "integer".into(),
                            sub_components: vec![],
                        },
                    })
                ))
            );
        }

        #[test]
        fn fail_on_unprefixed_name() {
            assert!(datatype_name.parse_peek("foo").is_err());
        }
    }

    mod keyword {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_keyword() {
            assert_eq!(
                keyword("element").parse_peek("element "),
                Ok(("", "element"))
            );
        }

        #[test]
        fn fail_if_followed_by_identifier_char() {
            assert!(keyword("element").parse_peek("elemental").is_err());
        }
    }
}
