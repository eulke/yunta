//! Span-preserving YAML parser built on `saphyr-parser`.
//!
//! Every parsed node carries its exact 1-based line, 1-based column, and UTF-8
//! byte offset range so workflow, config, and document errors point straight to
//! the offending YAML location without relying on `serde_yaml`.

use indexmap::IndexMap;
use saphyr_parser::{Event as ParseEvent, Parser, ScalarStyle, Span as SaphyrSpan};
use schemars::JsonSchema;
use serde::Serialize;
use thiserror::Error;

/// Exact source span inside a YAML document (1-based lines and columns, UTF-8 byte offsets).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, serde::Deserialize, JsonSchema)]
pub struct SourceSpan {
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub start_byte: usize,
    pub end_byte: usize,
}

impl SourceSpan {
    /// Converts this span against `source` into 1-based `(line, column, length)` caret coordinates.
    #[must_use]
    pub fn to_caret(self, source: &str) -> (usize, usize, usize) {
        let line = self.start_line.max(1);
        let column = self.start_col.max(1);
        let line_text = source.lines().nth(line.saturating_sub(1)).unwrap_or("");
        let line_chars = line_text.chars().count();
        let length = if self.end_line == self.start_line && self.end_col > self.start_col {
            self.end_col.saturating_sub(self.start_col).max(1)
        } else if self.end_byte > self.start_byte {
            source
                .get(self.start_byte..self.end_byte)
                .and_then(|slice| slice.lines().next())
                .map_or(1, |first| first.chars().count().max(1))
        } else {
            line_chars
                .saturating_sub(column.saturating_sub(1))
                .clamp(1, 16)
        };
        (line, column, length)
    }

    fn from_saphyr(span: SaphyrSpan, char_offsets: &[usize], total_bytes: usize) -> Self {
        let start_byte = char_offsets
            .get(span.start.index())
            .copied()
            .unwrap_or(total_bytes);
        let end_byte = char_offsets
            .get(span.end.index())
            .copied()
            .unwrap_or(total_bytes);
        Self {
            start_line: span.start.line(),
            start_col: span.start.col() + 1,
            end_line: span.end.line(),
            end_col: span.end.col() + 1,
            start_byte,
            end_byte,
        }
    }
}

/// Error returned while parsing or converting YAML into typed domain structures.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("[{rule}] line {line}:{col}: {message}")]
pub struct YamlError {
    pub rule: &'static str,
    pub line: u32,
    pub col: u32,
    pub span: Box<SourceSpan>,
    pub message: String,
    pub fix: Option<String>,
}

impl YamlError {
    /// Builds a typed conversion error anchored at `span`.
    pub fn at(
        rule: &'static str,
        span: SourceSpan,
        message: impl Into<String>,
        fix: Option<String>,
    ) -> Self {
        Self {
            rule,
            line: u32::try_from(span.start_line.max(1)).unwrap_or(u32::MAX),
            col: u32::try_from(span.start_col.max(1)).unwrap_or(u32::MAX),
            span: Box::new(span),
            message: message.into(),
            fix,
        }
    }
}

/// A YAML value paired with its exact [`SourceSpan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YamlNode {
    pub span: SourceSpan,
    pub value: YamlValue,
}

/// Tagged YAML AST produced by [`parse_yaml`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YamlValue {
    Null,
    Bool(bool),
    Int(i64),
    String(String),
    Sequence(Vec<YamlNode>),
    Mapping(IndexMap<String, (SourceSpan, YamlNode)>),
}

impl YamlNode {
    /// Returns this node as a mapping, or a typed error at its span.
    pub fn as_mapping(
        &self,
        context: &str,
    ) -> Result<&IndexMap<String, (SourceSpan, YamlNode)>, YamlError> {
        match &self.value {
            YamlValue::Mapping(map) => Ok(map),
            _ => Err(YamlError::at(
                "yaml-type",
                self.span,
                format!("expected a mapping for {context}"),
                None,
            )),
        }
    }

    /// Returns this node as a sequence, or a typed error at its span.
    pub fn as_seq(&self, context: &str) -> Result<&[YamlNode], YamlError> {
        match &self.value {
            YamlValue::Sequence(items) => Ok(items),
            _ => Err(YamlError::at(
                "yaml-type",
                self.span,
                format!("expected a list for {context}"),
                None,
            )),
        }
    }

    /// Returns this node as a string (converting plain bool/int scalars when text is expected if unambiguous).
    pub fn as_str(&self, context: &str) -> Result<&str, YamlError> {
        match &self.value {
            YamlValue::String(s) => Ok(s.as_str()),
            _ => Err(YamlError::at(
                "yaml-type",
                self.span,
                format!("expected a string for {context}"),
                None,
            )),
        }
    }

    /// Returns this node as a scalar rendered as string (accepts string, int, bool).
    pub fn as_scalar_string(&self, context: &str) -> Result<String, YamlError> {
        match &self.value {
            YamlValue::String(s) => Ok(s.clone()),
            YamlValue::Int(i) => Ok(i.to_string()),
            YamlValue::Bool(b) => Ok(b.to_string()),
            _ => Err(YamlError::at(
                "yaml-type",
                self.span,
                format!("expected a scalar value for {context}"),
                None,
            )),
        }
    }

    /// Returns this node as a boolean.
    pub fn as_bool(&self, context: &str) -> Result<bool, YamlError> {
        match self.value {
            YamlValue::Bool(b) => Ok(b),
            _ => Err(YamlError::at(
                "yaml-type",
                self.span,
                format!("expected a boolean (`true` or `false`) for {context}"),
                None,
            )),
        }
    }

    /// Returns this node as an `i64`.
    pub fn as_i64(&self, context: &str) -> Result<i64, YamlError> {
        match self.value {
            YamlValue::Int(v) => Ok(v),
            _ => Err(YamlError::at(
                "yaml-type",
                self.span,
                format!("expected an integer for {context}"),
                None,
            )),
        }
    }

    /// Returns this node as a non-negative `u64`.
    pub fn as_u64(&self, context: &str) -> Result<u64, YamlError> {
        let v = self.as_i64(context)?;
        u64::try_from(v).map_err(|_| {
            YamlError::at(
                "yaml-type",
                self.span,
                format!("expected a non-negative integer for {context}"),
                None,
            )
        })
    }

    /// Converts this YAML AST into a [`serde_json::Value`] for typed document deserialization.
    pub fn to_json(&self) -> serde_json::Value {
        match &self.value {
            YamlValue::Null => serde_json::Value::Null,
            YamlValue::Bool(b) => serde_json::Value::Bool(*b),
            YamlValue::Int(i) => serde_json::Value::Number((*i).into()),
            YamlValue::String(s) => serde_json::Value::String(s.clone()),
            YamlValue::Sequence(items) => {
                serde_json::Value::Array(items.iter().map(Self::to_json).collect())
            }
            YamlValue::Mapping(map) => {
                let mut obj = serde_json::Map::new();
                for (k, (_, v)) in map {
                    obj.insert(k.clone(), v.to_json());
                }
                serde_json::Value::Object(obj)
            }
        }
    }
}

/// Rejects any key in `map` that does not appear in `allowed`.
pub fn reject_unknown_keys(
    map: &IndexMap<String, (SourceSpan, YamlNode)>,
    allowed: &[&str],
    context: &str,
) -> Result<(), YamlError> {
    for (key, (key_span, _)) in map {
        if !allowed.contains(&key.as_str()) {
            return Err(YamlError::at(
                "unknown-key",
                *key_span,
                format!("unknown key `{key}` in {context}"),
                Some(format!("allowed keys: {}", allowed.join(", "))),
            ));
        }
    }
    Ok(())
}

/// Parses a single YAML document into a span-annotated [`YamlNode`].
pub fn parse_yaml(src: &str) -> Result<YamlNode, YamlError> {
    // Convert Unicode char indices from saphyr markers into UTF-8 byte offsets.
    let mut char_offsets: Vec<usize> = src.char_indices().map(|(b, _)| b).collect();
    char_offsets.push(src.len());
    let total_bytes = src.len();

    enum Frame {
        Seq {
            start: SourceSpan,
            items: Vec<YamlNode>,
        },
        Map {
            start: SourceSpan,
            entries: IndexMap<String, (SourceSpan, YamlNode)>,
            pending_key: Option<(String, SourceSpan)>,
        },
    }

    let mut stack: Vec<Frame> = Vec::new();
    let mut root: Option<YamlNode> = None;
    let mut doc_count = 0usize;

    let parser = Parser::new_from_str(src);
    for event_res in parser {
        let (event, raw_span) = event_res.map_err(|err| {
            let marker = err.marker();
            let byte = char_offsets
                .get(marker.index())
                .copied()
                .unwrap_or(total_bytes);
            let span = SourceSpan {
                start_line: marker.line(),
                start_col: marker.col() + 1,
                end_line: marker.line(),
                end_col: marker.col() + 1,
                start_byte: byte,
                end_byte: byte,
            };
            YamlError::at("yaml-syntax", span, err.info().to_string(), None)
        })?;
        let span = SourceSpan::from_saphyr(raw_span, &char_offsets, total_bytes);

        let completed: Option<YamlNode> = match event {
            ParseEvent::StreamStart | ParseEvent::StreamEnd | ParseEvent::Nothing => None,
            ParseEvent::DocumentStart(_) => {
                doc_count += 1;
                if doc_count > 1 {
                    return Err(YamlError::at(
                        "yaml-syntax",
                        span,
                        "expected a single YAML document",
                        None,
                    ));
                }
                None
            }
            ParseEvent::DocumentEnd => None,
            ParseEvent::Alias(_) => {
                return Err(YamlError::at(
                    "yaml-alias",
                    span,
                    "YAML anchors and aliases are not permitted",
                    Some("expand the value directly instead of using an alias".to_string()),
                ));
            }
            ParseEvent::SequenceStart(_, _) => {
                stack.push(Frame::Seq {
                    start: span,
                    items: Vec::new(),
                });
                None
            }
            ParseEvent::SequenceEnd => match stack.pop() {
                Some(Frame::Seq { start, items }) => Some(YamlNode {
                    span: SourceSpan {
                        start_line: start.start_line,
                        start_col: start.start_col,
                        end_line: span.end_line,
                        end_col: span.end_col,
                        start_byte: start.start_byte,
                        end_byte: span.end_byte,
                    },
                    value: YamlValue::Sequence(items),
                }),
                _ => {
                    return Err(YamlError::at(
                        "yaml-syntax",
                        span,
                        "unmatched sequence end",
                        None,
                    ));
                }
            },
            ParseEvent::MappingStart(_, _) => {
                stack.push(Frame::Map {
                    start: span,
                    entries: IndexMap::new(),
                    pending_key: None,
                });
                None
            }
            ParseEvent::MappingEnd => match stack.pop() {
                Some(Frame::Map {
                    start,
                    entries,
                    pending_key,
                }) => {
                    if pending_key.is_some() {
                        return Err(YamlError::at(
                            "yaml-syntax",
                            span,
                            "mapping key without a value",
                            None,
                        ));
                    }
                    Some(YamlNode {
                        span: SourceSpan {
                            start_line: start.start_line,
                            start_col: start.start_col,
                            end_line: span.end_line,
                            end_col: span.end_col,
                            start_byte: start.start_byte,
                            end_byte: span.end_byte,
                        },
                        value: YamlValue::Mapping(entries),
                    })
                }
                _ => {
                    return Err(YamlError::at(
                        "yaml-syntax",
                        span,
                        "unmatched mapping end",
                        None,
                    ));
                }
            },
            ParseEvent::Scalar(text, style, _, _) => {
                let value = parse_scalar(&text, style);
                Some(YamlNode { span, value })
            }
        };

        if let Some(node) = completed {
            match stack.last_mut() {
                None => {
                    root = Some(node);
                }
                Some(Frame::Seq { items, .. }) => {
                    items.push(node);
                }
                Some(Frame::Map {
                    entries,
                    pending_key,
                    ..
                }) => {
                    if let Some((key, key_span)) = pending_key.take() {
                        if entries.contains_key(&key) {
                            return Err(YamlError::at(
                                "duplicate-key",
                                key_span,
                                format!("duplicate mapping key `{key}`"),
                                Some("remove or merge the duplicate key".to_string()),
                            ));
                        }
                        entries.insert(key, (key_span, node));
                    } else {
                        let key_str = node.as_scalar_string("mapping key")?;
                        *pending_key = Some((key_str, node.span));
                    }
                }
            }
        }
    }

    root.ok_or_else(|| {
        YamlError::at(
            "yaml-empty",
            SourceSpan {
                start_line: 1,
                start_col: 1,
                end_line: 1,
                end_col: 1,
                start_byte: 0,
                end_byte: 0,
            },
            "empty YAML document",
            None,
        )
    })
}

fn parse_scalar(text: &str, style: ScalarStyle) -> YamlValue {
    if style != ScalarStyle::Plain {
        return YamlValue::String(text.to_string());
    }
    match text {
        "" | "~" | "null" | "Null" | "NULL" => YamlValue::Null,
        "true" | "True" | "TRUE" => YamlValue::Bool(true),
        "false" | "False" | "FALSE" => YamlValue::Bool(false),
        _ => {
            if let Ok(i) = text.parse::<i64>() {
                YamlValue::Int(i)
            } else {
                YamlValue::String(text.to_string())
            }
        }
    }
}

/// Parses a YAML string into a strongly typed document via `serde-saphyr` after enforcing
/// strict duplicate-key and alias validation.
pub fn parse_typed_document<T: serde::de::DeserializeOwned>(src: &str) -> Result<T, YamlError> {
    let node = parse_yaml(src)?;
    let span = node.span;
    serde_saphyr::from_str(src).map_err(|err| {
        YamlError::at(
            "shape",
            span,
            format!("document does not match its schema: {err}"),
            None,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_utf8_yaml_with_accurate_spans_and_rejects_duplicates() {
        let src = "# comment — with em-dash\nversion: 1\nname: fragua\n";
        let node = parse_yaml(src).unwrap();
        let map = node.as_mapping("root").unwrap();
        assert_eq!(map.get("version").unwrap().1.as_i64("version").unwrap(), 1);
        assert_eq!(map.get("name").unwrap().0.start_line, 3);

        let dup = "a: 1\na: 2\n";
        let err = parse_yaml(dup).unwrap_err();
        assert_eq!(err.rule, "duplicate-key");
        assert_eq!(err.line, 2);
    }

    #[test]
    fn rejects_unknown_keys_with_position() {
        let node = parse_yaml("version: 1\nextra: true\n").unwrap();
        let map = node.as_mapping("root").unwrap();
        let err = reject_unknown_keys(map, &["version"], "workflow").unwrap_err();
        assert_eq!(err.rule, "unknown-key");
        assert_eq!(err.line, 2);
    }
}
