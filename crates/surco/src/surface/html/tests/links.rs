//! HTML link sanitization tests for span links and evidence file links.

use super::Html;
use crate::components::{Evidence, Whole};
use crate::doc::{Block, Doc};
use crate::line::{Line, Tone};

#[test]
fn unsafe_links_in_spans_emit_escaped_text_without_anchor() {
    let cases = [
        "javascript:alert(1)",
        "  JaVaScRiPt:alert(1)",
        "java\tscript:alert(1)",
        "java\u{0}script:alert(1)",
        "data:text/html,<script>alert(1)</script>",
        "vbscript:msgbox(1)",
        "//evil.example/payload",
        "https://example.com\"onclick=\"alert(1)",
        "file:///etc/passwd",
    ];
    for target in cases {
        let line = Line::new().link(Tone::Plain, target, "click <here>");
        let body = Html.body(&Doc::new().with(Block::Lines(vec![line])));
        assert!(
            !body.contains("<a ") && !body.contains("href="),
            "unsafe link leaked anchor for {target}: {body}"
        );
        assert!(
            body.contains("click &lt;here&gt;"),
            "escaped label missing for {target}: {body}"
        );
    }
}

#[test]
fn safe_links_in_spans_render_sanitized_anchors_and_file_evidence_stays_inert() {
    let safe_targets = [
        "https://example.com/a?b=1&c=2",
        "http://localhost:8080/status",
        "mailto:ops@example.com",
        "#s-1",
        "/docs/guide",
        "./local",
        "../parent",
    ];
    for target in safe_targets {
        let line = Line::new().link(Tone::Plain, target, "open");
        let body = Html.body(&Doc::new().with(Block::Lines(vec![line])));
        assert!(
            body.contains("<a href=\""),
            "safe link missing anchor for {target}: {body}"
        );
    }
    let evidence = Evidence {
        tail: vec!["line".to_string()],
        whole: Some(Whole::File {
            shown: "~/.yunta/runs/r1/objects/abc".to_string(),
            path: std::path::PathBuf::from("/tmp/r1/objects/abc"),
        }),
        kept: None,
    };
    let body = Html.body(&Doc::new().with(evidence));
    assert!(
        !body.contains("<a href=\"file://"),
        "file:// anchor should not be emitted: {body}"
    );
    assert!(
        body.contains(
            "<p class=\"above\">whole output: <code>~/.yunta/runs/r1/objects/abc</code></p>"
        ),
        "{body}"
    );
}
