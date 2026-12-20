use comrak::{
    Arena, Options, format_html,
    nodes::{NodeHtmlBlock, NodeValue},
    parse_document,
};
use muffy_document::document::{Document, Element, Node};
use regex::Regex;
use std::{collections::HashMap, sync::LazyLock};

pub const EXTENSIONS: &[&str] = &["markdown", "md"];
pub const MEDIA_TYPE: &str = "text/markdown";
pub const README_FILES: &[&str] = &["README.md", "README.markdown"];

// GitHub escapes these tags, which would otherwise hide the rest of documents.
const ESCAPED_TAGS: &[&str] = &[
    "iframe",
    "noembed",
    "noframes",
    "plaintext",
    "script",
    "style",
    "textarea",
    "title",
    "xmp",
];
const FRONT_MATTER_DELIMITER: &str = "---";
const HEADING_ELEMENTS: &[&str] = &["h1", "h2", "h3", "h4", "h5", "h6"];
// GitHub removes these tags, which would also hide the rest of documents, but
// keeps their content. We rename them to inert ones instead so as not to break
// any markup around them.
const RENAMED_TAGS: &[&str] = &["frameset", "noscript", "template"];

static ANCHOR_IGNORED_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[^\p{L}\p{M}\p{Nd}\p{Nl}\p{Pc}\p{Alphabetic}\p{Join_Control} -]").unwrap()
});
static ESCAPED_TAG_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)<(/?({})([\t\n\x0B\x0C\r >]|/>))",
        ESCAPED_TAGS.join("|")
    ))
    .unwrap()
});
static RENAMED_TAG_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)<(/?)(?:{})([\t\n\x0B\x0C\r />]|$)",
        RENAMED_TAGS.join("|")
    ))
    .unwrap()
});

/// Renders a GitHub Flavored Markdown document into HTML.
pub fn render(source: &str) -> String {
    let mut options = Options::default();

    options.extension.autolink = true;
    options.extension.footnotes = true;
    options.extension.front_matter_delimiter = Some(FRONT_MATTER_DELIMITER.into());
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.render.r#unsafe = true;

    let arena = Arena::new();
    let root = parse_document(&arena, source, &options);

    for node in root.descendants() {
        if let NodeValue::HtmlBlock(NodeHtmlBlock { literal, .. })
        | NodeValue::HtmlInline(literal) = &mut node.data_mut().value
        {
            *literal = ESCAPED_TAG_PATTERN
                .replace_all(
                    &RENAMED_TAG_PATTERN.replace_all(literal, "<${1}span${2}"),
                    "&lt;$1",
                )
                .into();
        }
    }

    let mut html = String::new();
    format_html(root, &options, &mut html).unwrap();

    html
}

/// Returns anchors that GitHub generates for headings in a rendered document.
pub fn anchors(document: &Document) -> impl Iterator<Item = String> {
    document
        .children()
        .flat_map(collect_headings)
        .filter(|heading| heading.children().next().is_some())
        .map(|heading| {
            ANCHOR_IGNORED_PATTERN
                .replace_all(
                    &heading
                        .children()
                        .map(collect_text)
                        .collect::<String>()
                        .chars()
                        .flat_map(char::to_lowercase)
                        .collect::<String>(),
                    "",
                )
                .replace(' ', "-")
        })
        .scan(HashMap::<_, usize>::new(), |counts, anchor| {
            let mut unique = anchor.clone();

            while counts.contains_key(&unique) {
                let count = counts.entry(anchor.clone()).or_default();

                *count += 1;
                unique = format!("{anchor}-{count}");
            }

            counts.insert(unique.clone(), 0);

            Some(unique)
        })
}

fn collect_headings(node: &Node) -> Vec<&Element> {
    match node {
        Node::Element(element) if HEADING_ELEMENTS.contains(&element.name()) => vec![element],
        Node::Element(element) => element.children().flat_map(collect_headings).collect(),
        Node::Text(_) => vec![],
    }
}

fn collect_text(node: &Node) -> String {
    match node {
        Node::Element(element) => element.children().map(collect_text).collect(),
        Node::Text(text) => text.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;
    use muffy_document::html;

    mod render {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn render_link() {
            assert_eq!(
                render("[foo](bar.md)"),
                "<p><a href=\"bar.md\">foo</a></p>\n"
            );
        }

        #[test]
        fn render_image() {
            assert_eq!(
                render("![foo](bar.png)"),
                "<p><img src=\"bar.png\" alt=\"foo\" /></p>\n"
            );
        }

        #[test]
        fn render_reference_link() {
            assert_eq!(
                render(indoc! {"
                    [foo][bar]

                    [bar]: baz.md
                "}),
                "<p><a href=\"baz.md\">foo</a></p>\n"
            );
        }

        #[test]
        fn render_link_in_angle_brackets() {
            assert_eq!(
                render("<https://foo.com/>"),
                "<p><a href=\"https://foo.com/\">https://foo.com/</a></p>\n"
            );
        }

        #[test]
        fn render_bare_link() {
            assert_eq!(
                render("https://foo.com/"),
                "<p><a href=\"https://foo.com/\">https://foo.com/</a></p>\n"
            );
        }

        #[test]
        fn render_link_in_table() {
            assert_eq!(
                render(indoc! {"
                    | foo |
                    | --- |
                    | [bar](baz.md) |
                "}),
                indoc! {r#"
                    <table>
                    <thead>
                    <tr>
                    <th>foo</th>
                    </tr>
                    </thead>
                    <tbody>
                    <tr>
                    <td><a href="baz.md">bar</a></td>
                    </tr>
                    </tbody>
                    </table>
                "#}
            );
        }

        #[test]
        fn render_html() {
            assert_eq!(
                render(r#"<a name="foo"></a>"#),
                "<p><a name=\"foo\"></a></p>\n"
            );
        }

        #[test]
        fn render_html_block() {
            assert_eq!(
                render(indoc! {r#"
                    <p align="center">
                      <img src="foo.png">
                    </p>
                "#}),
                indoc! {r#"
                    <p align="center">
                      <img src="foo.png">
                    </p>
                "#}
            );
        }

        #[test]
        fn escape_tags() {
            assert_eq!(
                render(
                    "foo <iframe> <noembed> <noframes> <plaintext> <script> <style> <textarea> \
                     <title> <xmp>"
                ),
                "<p>foo &lt;iframe> &lt;noembed> &lt;noframes> &lt;plaintext> &lt;script> \
                 &lt;style> &lt;textarea> &lt;title> &lt;xmp></p>\n"
            );
        }

        #[test]
        fn escape_closing_tag() {
            assert_eq!(render("foo </style>"), "<p>foo &lt;/style></p>\n");
        }

        #[test]
        fn escape_upper_case_tag() {
            assert_eq!(render("foo <STYLE>"), "<p>foo &lt;STYLE></p>\n");
        }

        #[test]
        fn escape_tag_with_attribute() {
            assert_eq!(
                render(r#"foo <iframe src="bar.html">"#),
                "<p>foo &lt;iframe src=\"bar.html\"></p>\n"
            );
        }

        #[test]
        fn escape_self_closing_tag() {
            assert_eq!(render("foo <title/>"), "<p>foo &lt;title/></p>\n");
        }

        #[test]
        fn escape_tag_in_html_block() {
            assert_eq!(
                render(indoc! {"
                    <div>
                    <style>
                    </div>
                "}),
                indoc! {"
                    <div>
                    &lt;style>
                    </div>
                "}
            );
        }

        #[test]
        fn rename_tags() {
            assert_eq!(
                render(
                    r#"foo <FrameSet> <noscript id="bar">baz</noscript> <template>qux</TEMPLATE>"#
                ),
                "<p>foo <span> <span id=\"bar\">baz</span> <span>qux</span></p>\n"
            );
        }

        #[test]
        fn rename_tags_with_slash() {
            assert_eq!(
                render(indoc! {"
                    <div>
                    <frameset/>
                    <noscript/x>
                    <template/x>
                    </div>

                    [bar](baz.md)
                "}),
                "<div>\n<span/>\n<span/x>\n<span/x>\n</div>\n<p><a href=\"baz.md\">bar</a></p>\n"
            );
        }

        #[test]
        fn rename_tag_in_html_block() {
            assert_eq!(
                render(indoc! {"
                    <frameset>

                    [foo](bar.md)
                "}),
                "<span>\n<p><a href=\"bar.md\">foo</a></p>\n"
            );
        }

        #[test]
        fn rename_unterminated_tags() {
            assert_eq!(
                render(indoc! {"
                    <div>
                    <noscript

                    [foo](bar.md)

                    <div>
                    <template"}),
                "<div>\n<span\n<p><a href=\"bar.md\">foo</a></p>\n<div>\n<span\n"
            );
        }

        #[test]
        fn rename_nested_tags() {
            assert_eq!(
                render(indoc! {"
                    <div>
                    <no<noscript>script>
                    <<noscript>noscript>
                    <frame<noscript>set>
                    <!<noscript>-- foo
                    </div>

                    [bar](baz.md)
                "}),
                "<div>\n<no<span>script>\n<<span>noscript>\n<frame<span>set>\n<!<span>-- foo\n\
                 </div>\n<p><a href=\"baz.md\">bar</a></p>\n"
            );
        }

        #[test]
        fn rename_tag_in_comment() {
            assert_eq!(
                render("foo <!-- <noscript --> [bar](baz.md)"),
                "<p>foo <!-- <span --> <a href=\"baz.md\">bar</a></p>\n"
            );
        }

        #[test]
        fn rename_tag_in_attribute() {
            assert_eq!(
                render(r#"foo <a title="<template bar">baz</a> [qux](quux.md)"#),
                "<p>foo <a title=\"<span bar\">baz</a> <a href=\"quux.md\">qux</a></p>\n"
            );
        }

        #[test]
        fn rename_tag_in_cdata_section() {
            assert_eq!(
                render("foo <svg><![CDATA[ <noscript ]]></svg> [bar](baz.md)"),
                "<p>foo <svg><![CDATA[ <span ]]></svg> <a href=\"baz.md\">bar</a></p>\n"
            );
        }

        #[test]
        fn rename_tag_in_processing_instruction() {
            assert_eq!(
                render("foo <?php <frameset ?> [bar](baz.md)"),
                "<p>foo <?php <span ?> <a href=\"baz.md\">bar</a></p>\n"
            );
        }

        #[test]
        fn keep_tag_with_longer_name() {
            assert_eq!(
                render("foo <titles> <templates>"),
                "<p>foo <titles> <templates></p>\n"
            );
        }

        #[test]
        fn skip_link_in_code() {
            assert_eq!(
                render("`[foo](bar.md)`"),
                "<p><code>[foo](bar.md)</code></p>\n"
            );
        }

        #[test]
        fn skip_link_in_code_block() {
            assert_eq!(
                render(indoc! {"
                    ```
                    [foo](bar.md)
                    ```
                "}),
                "<pre><code>[foo](bar.md)\n</code></pre>\n"
            );
        }

        #[test]
        fn skip_front_matter() {
            assert_eq!(
                render(indoc! {"
                    ---
                    foo: https://foo.com/
                    ---

                    bar
                "}),
                "<p>bar</p>\n"
            );
        }
    }

    mod anchors {
        use super::*;
        use pretty_assertions::assert_eq;

        fn collect_anchors(source: &str) -> Vec<String> {
            anchors(&html::parse(&render(source)).unwrap()).collect()
        }

        #[test]
        fn collect_no_anchor() {
            assert_eq!(collect_anchors("foo"), Vec::<String>::new());
        }

        #[test]
        fn collect_anchor() {
            assert_eq!(collect_anchors("# foo"), ["foo"]);
        }

        #[test]
        fn collect_anchors_of_all_levels() {
            assert_eq!(
                collect_anchors(indoc! {"
                    # a
                    ## b
                    ### c
                    #### d
                    ##### e
                    ###### f
                "}),
                ["a", "b", "c", "d", "e", "f"]
            );
        }

        #[test]
        fn collect_anchor_of_underlined_heading() {
            assert_eq!(
                collect_anchors(indoc! {"
                    foo
                    ===

                    bar
                    ---
                "}),
                ["foo", "bar"]
            );
        }

        #[test]
        fn convert_upper_case() {
            assert_eq!(collect_anchors("# Foo BAR"), ["foo-bar"]);
        }

        #[test]
        fn convert_upper_case_without_final_sigma() {
            assert_eq!(collect_anchors("# ΣΑΣ"), ["σασ"]);
        }

        #[test]
        fn convert_spaces() {
            assert_eq!(collect_anchors("# foo bar  baz"), ["foo-bar--baz"]);
        }

        #[test]
        fn remove_punctuation() {
            assert_eq!(
                collect_anchors("# foo/bar (baz): \"qux\"?"),
                ["foobar-baz-qux"]
            );
        }

        #[test]
        fn keep_hyphen_and_underscore() {
            assert_eq!(collect_anchors("# foo-bar_baz"), ["foo-bar_baz"]);
        }

        #[test]
        fn keep_number() {
            assert_eq!(collect_anchors("# foo 42"), ["foo-42"]);
        }

        #[test]
        fn keep_non_ascii_letter() {
            assert_eq!(collect_anchors("# Café Θ 日本語"), ["café-θ-日本語"]);
        }

        #[test]
        fn keep_join_control() {
            assert_eq!(
                collect_anchors("# foo\u{200c}bar\u{200d}baz"),
                ["foo\u{200c}bar\u{200d}baz"]
            );
        }

        #[test]
        fn remove_white_space() {
            assert_eq!(collect_anchors("# foo\tbar"), ["foobar"]);
        }

        #[test]
        fn remove_symbol_number() {
            assert_eq!(collect_anchors("# café ½ ① x² a‿b"), ["café---x-a‿b"]);
        }

        #[test]
        fn remove_emoji() {
            assert_eq!(collect_anchors("# 🚀 foo 🚀"), ["-foo-"]);
        }

        #[test]
        fn keep_emoji_name() {
            assert_eq!(collect_anchors("# :rocket: foo"), ["rocket-foo"]);
        }

        #[test]
        fn remove_markup() {
            assert_eq!(
                collect_anchors("# _foo_ **bar** `baz` [qux](qux.md)"),
                ["foo-bar-baz-qux"]
            );
        }

        #[test]
        fn remove_image() {
            assert_eq!(collect_anchors("# ![foo](foo.png) bar"), ["-bar"]);
        }

        #[test]
        fn keep_content_of_noscript_and_template_tags() {
            assert_eq!(
                collect_anchors(indoc! {"
                    # foo <noscript>bar</noscript> baz
                    # foo <template>bar</template> baz
                "}),
                ["foo-bar-baz", "foo-bar-baz-1"]
            );
        }

        #[test]
        fn number_duplicate_anchors() {
            assert_eq!(
                collect_anchors(indoc! {"
                    # foo
                    ## foo
                    # bar
                    ### foo
                "}),
                ["foo", "foo-1", "bar", "foo-2"]
            );
        }

        #[test]
        fn number_duplicate_anchor_with_number() {
            assert_eq!(
                collect_anchors(indoc! {"
                    # foo
                    # foo
                    # foo-1
                    # foo
                "}),
                ["foo", "foo-1", "foo-1-1", "foo-2"]
            );
        }

        #[test]
        fn collect_anchor_of_html_heading() {
            assert_eq!(
                collect_anchors(indoc! {r#"
                    <h1 align="center">
                      <img src="foo.png"><br>
                      Foo Bar
                    </h1>

                    ## baz
                "#}),
                ["----foo-bar", "baz"]
            );
        }

        #[test]
        fn collect_anchor_of_heading_in_multiple_lines() {
            assert_eq!(
                collect_anchors(indoc! {"
                    foo
                    bar
                    ===
                "}),
                ["foobar"]
            );
        }

        #[test]
        fn number_image_heading() {
            assert_eq!(
                collect_anchors(indoc! {"
                    # ![foo](foo.png)
                    # !!!
                "}),
                ["", "-1"]
            );
        }

        #[test]
        fn collect_anchor_in_nested_element() {
            assert_eq!(
                collect_anchors(indoc! {"
                    > - # foo
                "}),
                ["foo"]
            );
        }

        #[test]
        fn skip_empty_heading_in_numbering() {
            assert_eq!(
                collect_anchors(indoc! {"
                    #
                    # !!!
                "}),
                [""]
            );
        }

        #[test]
        fn skip_heading_in_code_block() {
            assert_eq!(
                collect_anchors(indoc! {"
                    ```
                    # foo
                    ```
                "}),
                Vec::<String>::new()
            );
        }
    }
}
