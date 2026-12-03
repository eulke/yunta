//! Claude `stream-json` bidirectional control protocol framing and outbound builders.

use serde_json::{json, Map, Value};
use yunta_core::SessionId;

/// Error returned inside a `control_response` (`subtype: "error"`).
#[derive(Debug, Clone)]
pub(super) struct ControlError {
    pub code: Option<String>,
    pub message: String,
}

/// One decoded stdout frame from `claude --output-format stream-json`.
#[derive(Debug)]
pub(super) enum Incoming {
    ControlRequest {
        request_id: String,
        subtype: String,
        request: Value,
    },
    ControlResponse {
        request_id: String,
        outcome: std::result::Result<Value, ControlError>,
    },
    ControlCancelRequest {
        request_id: String,
    },
    KeepAlive,
    StreamLine(Value),
}

/// Decodes one stdout JSON line; returns `None` for non-JSON lines or non-object noise.
pub(super) fn parse_incoming(line: &str) -> Option<Incoming> {
    let value: Value = serde_json::from_str(line).ok()?;
    let obj = value.as_object()?;
    match obj.get("type").and_then(Value::as_str) {
        Some("control_request") => {
            let request_id = obj.get("request_id").and_then(Value::as_str)?.to_string();
            let request = obj.get("request").cloned().unwrap_or(Value::Null);
            let subtype = request
                .get("subtype")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(Incoming::ControlRequest {
                request_id,
                subtype,
                request,
            })
        }
        Some("control_response") => parse_control_response(obj),
        Some("control_cancel_request") => {
            let request_id = obj.get("request_id").and_then(Value::as_str)?.to_string();
            Some(Incoming::ControlCancelRequest { request_id })
        }
        Some("keep_alive") => Some(Incoming::KeepAlive),
        _ => Some(Incoming::StreamLine(value)),
    }
}

fn parse_control_response(obj: &Map<String, Value>) -> Option<Incoming> {
    let resp = obj.get("response").and_then(Value::as_object)?;
    let request_id = resp
        .get("request_id")
        .and_then(Value::as_str)
        .or_else(|| obj.get("request_id").and_then(Value::as_str))?
        .to_string();
    let subtype = resp.get("subtype").and_then(Value::as_str);
    let outcome = if subtype == Some("error") {
        let message = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("control request failed")
            .to_string();
        let code = resp
            .get("error_code")
            .and_then(Value::as_str)
            .map(str::to_string);
        Err(ControlError { code, message })
    } else {
        let body = resp.get("response").cloned().unwrap_or_else(|| json!({}));
        Ok(body)
    };
    Some(Incoming::ControlResponse {
        request_id,
        outcome,
    })
}

/// Builds an outbound `control_request` NDJSON line.
pub(super) fn control_request_line(request_id: &str, subtype: &str, body: Option<Value>) -> String {
    let mut req = match body {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    req.insert("subtype".into(), Value::String(subtype.to_string()));
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": Value::Object(req),
    })
    .to_string()
}

/// Builds a `control_request` line for `"initialize"`.
pub(super) fn initialize_line(request_id: &str) -> String {
    control_request_line(request_id, "initialize", None)
}

/// Builds a `control_request` line for `"interrupt"`.
pub(super) fn interrupt_line(request_id: &str) -> String {
    control_request_line(
        request_id,
        "interrupt",
        Some(json!({ "cancel_queued": true })),
    )
}

/// Builds a `control_response` (`subtype: "success"`) line with `request_id` nested in `response`.
pub(super) fn control_response_ok_line(request_id: &str, response: Value) -> String {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": response,
        }
    })
    .to_string()
}

/// Builds a `control_response` (`subtype: "error"`) line with `request_id` nested in `response`.
pub(super) fn control_response_err_line(
    request_id: &str,
    error: &str,
    error_code: Option<&str>,
) -> String {
    let mut resp = Map::new();
    resp.insert("subtype".into(), json!("error"));
    resp.insert("request_id".into(), json!(request_id));
    resp.insert("error".into(), json!(error));
    if let Some(code) = error_code {
        resp.insert("error_code".into(), json!(code));
    }
    json!({
        "type": "control_response",
        "response": Value::Object(resp),
    })
    .to_string()
}

/// Builds an outbound `user` turn NDJSON line.
pub(super) fn user_turn_line(session_id: Option<&SessionId>, prompt: &str) -> String {
    json!({
        "type": "user",
        "session_id": session_id.map(SessionId::as_str).unwrap_or(""),
        "parent_tool_use_id": Value::Null,
        "message": {
            "role": "user",
            "content": prompt,
        },
    })
    .to_string()
}
