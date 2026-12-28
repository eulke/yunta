//! Control requests to Claude Code, on the line a session starts with and with no turn after them.

use std::path::Path;

use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{NoAnswer, Question, Silence};
use crate::claude::pin_claude_tmpdir;
use crate::transport::bounded_line_reader;

/// What Claude Code answered to one request, or why it refused it.
pub(crate) type Reply = Result<Value, String>;

/// Sends `requests`, and has `read` read the replies, in the same order. `None` is one that it
/// ended without answering.
pub(crate) async fn ask<T, const N: usize>(
    question: &Question<'_>,
    requests: [Value; N],
    read: impl FnOnce([Option<Reply>; N]) -> Result<T, Silence>,
) -> Result<T, NoAnswer> {
    // No question needs a server, so none of the person's own MCP servers start.
    let flags = [
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--strict-mcp-config",
    ];
    let args = question.launch.args(flags.map(str::to_owned));
    let mut confinement = question.launch.confinement.clone();
    if let Some(scratch) = confinement.env.get("TMPDIR").cloned() {
        pin_claude_tmpdir(Path::new(&scratch), &mut confinement.env)
            .await
            .map_err(|err| question.failure(&format!("its scratch directory: {err}")))?;
    }
    let answer = question.converse(&confinement, &args, |stdin, stdout| async move {
        for (id, request) in requests.iter().enumerate() {
            let request = json!({
                "type": "control_request",
                "request_id": id.to_string(),
                "request": request,
            });
            // A CLI that ended first is read to the end of its output below.
            if stdin.write_json(&request).await.is_err() {
                break;
            }
        }
        stdin.close().await;
        let mut replies = [const { None }; N];
        let mut lines = bounded_line_reader(stdout);
        while replies.iter().any(Option::is_none) {
            let Some(Ok(line)) = lines.next().await else {
                break;
            };
            take(&mut replies, &line);
        }
        read(replies)
    });
    answer.await
}

#[derive(Deserialize)]
struct Frame {
    #[serde(rename = "type")]
    kind: String,
    response: Option<Response>,
}

#[derive(Deserialize)]
struct Response {
    request_id: Option<String>,
    error: Option<String>,
    response: Option<Value>,
}

/// Takes one line of the CLI's output. One that answers no request changes nothing.
fn take(replies: &mut [Option<Reply>], line: &str) {
    let Ok(frame) = serde_json::from_str::<Frame>(line) else {
        return;
    };
    let Some(response) = frame.response.filter(|_| frame.kind == "control_response") else {
        return;
    };
    let id = response.request_id.and_then(|id| id.parse::<usize>().ok());
    if let Some(reply) = id.and_then(|id| replies.get_mut(id)) {
        *reply = Some(match response.error {
            Some(why) => Err(why),
            None => Ok(response.response.unwrap_or_default()),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session says other things around its replies, and answers in any order.
    #[test]
    fn a_reply_goes_with_the_request_it_answers() {
        let mut replies = [const { None }; 3];
        for line in [
            json!({"type": "system", "subtype": "init", "model": "claude-opus-9-6"}),
            json!({"type": "control_response", "response":
                {"subtype": "success", "request_id": "1", "response": {"b": 2}}}),
            json!({"type": "control_response", "response":
                {"subtype": "error", "request_id": "0", "error": "Not logged in"}}),
            json!({"type": "control_response", "response":
                {"subtype": "success", "request_id": "9", "response": {}}}),
        ] {
            take(&mut replies, &line.to_string());
        }
        let expected = [
            Some(Err("Not logged in".to_owned())),
            Some(Ok(json!({"b": 2}))),
            None,
        ];
        assert_eq!(replies, expected);
    }
}
