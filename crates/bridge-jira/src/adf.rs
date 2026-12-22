//! Real Markdown to Atlassian Document Format (ADF) converter powered by `pulldown-cmark`.
//!
//! Translates headings, paragraphs, bullet/ordered lists, fenced code blocks,
//! blockquotes, horizontal rules, and inline emphasis/strong/code/strikethrough/links
//! into valid ADF JSON while stripping raw HTML comments so technical bridge
//! markers are never displayed to Jira users.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use serde_json::{json, Value};

#[derive(Debug, Clone)]
enum ActiveMark {
    Strong,
    Em,
    Strike,
    Link(String),
}

impl ActiveMark {
    fn to_adf(&self) -> Value {
        match self {
            Self::Strong => json!({ "type": "strong" }),
            Self::Em => json!({ "type": "em" }),
            Self::Strike => json!({ "type": "strike" }),
            Self::Link(href) => json!({
                "type": "link",
                "attrs": { "href": href }
            }),
        }
    }
}

enum Container {
    Doc(Vec<Value>),
    Paragraph(Vec<Value>),
    Heading {
        level: u8,
        inlines: Vec<Value>,
    },
    CodeBlock {
        language: Option<String>,
        text: String,
    },
    BlockQuote(Vec<Value>),
    BulletList(Vec<Value>),
    OrderedList(Vec<Value>),
    ListItem(Vec<Value>),
}

/// Converts Markdown text into a valid Atlassian Document Format (`version: 1`) `doc` object.
///
/// Raw HTML blocks and inline HTML comments (`<!-- ... -->`) are intentionally
/// dropped so internal markers are never shown to Jira readers.
#[must_use]
pub fn markdown_to_adf(markdown: &str) -> Value {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    let parser = Parser::new_ext(markdown, opts);

    let mut stack: Vec<Container> = vec![Container::Doc(Vec::new())];
    let mut marks: Vec<ActiveMark> = Vec::new();

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => stack.push(Container::Paragraph(Vec::new())),
                Tag::Heading { level, .. } => stack.push(Container::Heading {
                    level: heading_level_num(level),
                    inlines: Vec::new(),
                }),
                Tag::CodeBlock(kind) => {
                    let language = match kind {
                        CodeBlockKind::Fenced(lang) => {
                            let l = lang.split_whitespace().next().unwrap_or("").trim();
                            (!l.is_empty()).then(|| l.to_string())
                        }
                        CodeBlockKind::Indented => None,
                    };
                    stack.push(Container::CodeBlock {
                        language,
                        text: String::new(),
                    });
                }
                Tag::BlockQuote(_) => stack.push(Container::BlockQuote(Vec::new())),
                Tag::List(Some(_)) => stack.push(Container::OrderedList(Vec::new())),
                Tag::List(None) => stack.push(Container::BulletList(Vec::new())),
                Tag::Item => stack.push(Container::ListItem(Vec::new())),
                Tag::Strong => marks.push(ActiveMark::Strong),
                Tag::Emphasis => marks.push(ActiveMark::Em),
                Tag::Strikethrough => marks.push(ActiveMark::Strike),
                Tag::Link { dest_url, .. } => marks.push(ActiveMark::Link(dest_url.to_string())),
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Strong => pop_mark(&mut marks, |m| matches!(m, ActiveMark::Strong)),
                TagEnd::Emphasis => pop_mark(&mut marks, |m| matches!(m, ActiveMark::Em)),
                TagEnd::Strikethrough => pop_mark(&mut marks, |m| matches!(m, ActiveMark::Strike)),
                TagEnd::Link => pop_mark(&mut marks, |m| matches!(m, ActiveMark::Link(_))),
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::CodeBlock
                | TagEnd::BlockQuote(_)
                | TagEnd::List(_)
                | TagEnd::Item
                    if stack.len() > 1 =>
                {
                    if let Some(finished) = stack.pop() {
                        if let Some(node) = finalize_container(finished) {
                            push_block(&mut stack, node);
                        }
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                if let Some(Container::CodeBlock { text: buf, .. }) = stack.last_mut() {
                    buf.push_str(&text);
                } else if !text.is_empty() {
                    let node = build_text_node(&text, &marks, false);
                    push_inline(&mut stack, node);
                }
            }
            Event::Code(code) => {
                if !code.is_empty() {
                    let node = build_text_node(&code, &marks, true);
                    push_inline(&mut stack, node);
                }
            }
            Event::SoftBreak => {
                if let Some(Container::CodeBlock { text: buf, .. }) = stack.last_mut() {
                    buf.push('\n');
                } else {
                    push_inline(&mut stack, build_text_node(" ", &marks, false));
                }
            }
            Event::HardBreak => {
                push_inline(&mut stack, json!({ "type": "hardBreak" }));
            }
            Event::Rule => {
                push_block(&mut stack, json!({ "type": "rule" }));
            }
            // Strip HTML blocks and inline HTML comments (`<!-- yunta:... -->`) completely.
            Event::Html(_)
            | Event::InlineHtml(_)
            | Event::FootnoteReference(_)
            | Event::TaskListMarker(_)
            | Event::InlineMath(_)
            | Event::DisplayMath(_) => {}
        }
    }

    while stack.len() > 1 {
        if let Some(finished) = stack.pop() {
            if let Some(node) = finalize_container(finished) {
                push_block(&mut stack, node);
            }
        }
    }

    let mut content = match stack.pop() {
        Some(Container::Doc(blocks)) => blocks,
        _ => Vec::new(),
    };
    if content.is_empty() {
        content.push(json!({
            "type": "paragraph",
            "content": [{ "type": "text", "text": "No update details are available." }]
        }));
    }

    json!({
        "version": 1,
        "type": "doc",
        "content": content
    })
}

fn heading_level_num(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn pop_mark(marks: &mut Vec<ActiveMark>, pred: impl Fn(&ActiveMark) -> bool) {
    if let Some(idx) = marks.iter().rposition(pred) {
        marks.remove(idx);
    }
}

fn build_text_node(text: &str, marks: &[ActiveMark], inline_code: bool) -> Value {
    let mut adf_marks: Vec<Value> = if inline_code {
        // ADF forbids combining `code` with `strong`, `em`, or `strike`; only `link` may coexist.
        marks
            .iter()
            .filter(|m| matches!(m, ActiveMark::Link(_)))
            .map(ActiveMark::to_adf)
            .collect()
    } else {
        marks.iter().map(ActiveMark::to_adf).collect()
    };
    if inline_code {
        adf_marks.push(json!({ "type": "code" }));
    }
    if adf_marks.is_empty() {
        json!({ "type": "text", "text": text })
    } else {
        json!({ "type": "text", "text": text, "marks": adf_marks })
    }
}

fn push_inline(stack: &mut [Container], node: Value) {
    match stack.last_mut() {
        Some(Container::Paragraph(inlines) | Container::Heading { inlines, .. }) => {
            inlines.push(node);
        }
        Some(Container::ListItem(blocks)) => {
            if let Some(last) = blocks.last_mut() {
                if last.get("type").and_then(Value::as_str) == Some("paragraph") {
                    if let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut) {
                        arr.push(node);
                        return;
                    }
                }
            }
            blocks.push(json!({ "type": "paragraph", "content": [node] }));
        }
        Some(Container::Doc(blocks) | Container::BlockQuote(blocks)) => {
            blocks.push(json!({ "type": "paragraph", "content": [node] }));
        }
        _ => {}
    }
}

fn push_block(stack: &mut [Container], node: Value) {
    if let Some(
        Container::Doc(blocks)
        | Container::BlockQuote(blocks)
        | Container::BulletList(blocks)
        | Container::OrderedList(blocks)
        | Container::ListItem(blocks),
    ) = stack.last_mut()
    {
        blocks.push(node);
    }
}

fn finalize_container(container: Container) -> Option<Value> {
    match container {
        Container::Doc(_) => None,
        Container::Paragraph(inlines) => {
            if inlines.is_empty() {
                None
            } else {
                Some(json!({ "type": "paragraph", "content": inlines }))
            }
        }
        Container::Heading { level, inlines } => {
            if inlines.is_empty() {
                None
            } else {
                Some(json!({
                    "type": "heading",
                    "attrs": { "level": level },
                    "content": inlines
                }))
            }
        }
        Container::CodeBlock { language, text } => {
            let trimmed = text.strip_suffix('\n').unwrap_or(&text);
            let content = if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![json!({ "type": "text", "text": trimmed })]
            };
            let mut node = json!({
                "type": "codeBlock",
                "content": content
            });
            if let Some(lang) = language {
                if let Some(obj) = node.as_object_mut() {
                    obj.insert("attrs".to_string(), json!({ "language": lang }));
                }
            }
            Some(node)
        }
        Container::BlockQuote(blocks) => {
            if blocks.is_empty() {
                None
            } else {
                Some(json!({ "type": "blockquote", "content": blocks }))
            }
        }
        Container::BulletList(items) => {
            if items.is_empty() {
                None
            } else {
                Some(json!({ "type": "bulletList", "content": items }))
            }
        }
        Container::OrderedList(items) => {
            if items.is_empty() {
                None
            } else {
                Some(json!({ "type": "orderedList", "content": items }))
            }
        }
        Container::ListItem(blocks) => {
            if blocks.is_empty() {
                None
            } else {
                Some(json!({ "type": "listItem", "content": blocks }))
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn empty_updates_have_visible_text_without_private_markers() {
        for body in ["", " \n\n ", "<!-- yunta:bridge-jira -->"] {
            let doc = markdown_to_adf(body);
            let text = doc["content"][0]["content"][0]["text"].as_str().unwrap();
            assert!(!text.trim().is_empty() && !text.contains("bridge-jira"));
        }
    }

    #[test]
    fn converts_rich_markdown_to_adf_and_strips_html_comments() {
        let md = "## Plan Review\n\nCheck **auth** in `verify.rs` and [open gate](https://yunta.example/runs/1).\n\n- item one\n- item two\n\n```rust\nfn main() {}\n```\n\n<!-- yunta:bridge-jira -->\n";
        let adf = markdown_to_adf(md);
        assert_eq!(adf["version"], json!(1));
        assert_eq!(adf["type"], json!("doc"));
        let serialized = serde_json::to_string(&adf).unwrap();
        assert!(
            !serialized.contains("<!--") && !serialized.contains("yunta:bridge-jira"),
            "ADF must never leak raw HTML comments to Jira users: {serialized}"
        );
        let blocks = adf["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], json!("heading"));
        assert_eq!(blocks[0]["attrs"]["level"], json!(2));
        assert_eq!(blocks[1]["type"], json!("paragraph"));
        assert_eq!(blocks[2]["type"], json!("bulletList"));
        assert_eq!(blocks[3]["type"], json!("codeBlock"));
        assert_eq!(blocks[3]["attrs"]["language"], json!("rust"));
    }

    #[test]
    fn empty_code_block_and_inline_code_marks_conform_to_jira_adf_rules() {
        let md = "```rust\n```\n\nCheck **`bold_code`** and [`linked_code`](https://yunta.example/doc).\n";
        let adf = markdown_to_adf(md);
        let content = adf["content"].as_array().unwrap();
        let code_block = content
            .iter()
            .find(|n| n["type"] == "codeBlock")
            .expect("codeBlock node");
        assert_eq!(
            code_block["content"],
            json!([]),
            "empty codeBlock must not emit empty text node: {code_block}"
        );
        let para = content
            .iter()
            .find(|n| n["type"] == "paragraph")
            .expect("paragraph node");
        let inlines = para["content"].as_array().unwrap();
        let bold_code = inlines
            .iter()
            .find(|n| n["text"] == "bold_code")
            .expect("bold_code node");
        let bold_marks = bold_code["marks"].as_array().unwrap();
        assert_eq!(bold_marks, &vec![json!({ "type": "code" })]);
        let linked_code = inlines
            .iter()
            .find(|n| n["text"] == "linked_code")
            .expect("linked_code node");
        let linked_marks = linked_code["marks"].as_array().unwrap();
        assert_eq!(linked_marks.len(), 2);
        assert!(linked_marks.iter().any(|m| m["type"] == "link"));
        assert!(linked_marks.iter().any(|m| m["type"] == "code"));
    }
}
