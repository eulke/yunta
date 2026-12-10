//! Cross-platform HTTP/1.1 JSON-RPC 2.0 transport with bearer authentication
//! for [`crate::core::ClientCore`].
//!
//! Works identically on macOS, Linux, and Windows over TCP without platform-specific
//! socket dependencies.

use serde::{de::DeserializeOwned, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{Capability, InitializeResult};
use yunta_protocol::rpc::{parse_frame, RpcFrame};
use yunta_protocol::views::RunViewSurface;

use crate::core::ClientCore;

/// Cross-platform HTTP JSON-RPC 2.0 client talking to a remote Yunta server.
pub struct HttpClient {
    core: ClientCore,
    endpoint: String,
    bearer_token: String,
    surface_header: &'static str,
    capabilities: Vec<Capability>,
}

impl HttpClient {
    /// Connects to `endpoint` (either `host:port` or `http://host:port`),
    /// authenticates with `bearer_token`, and completes the `initialize` handshake.
    pub async fn connect(
        endpoint: &str,
        bearer_token: &str,
        client_name: &str,
        client_version: &str,
        surface: RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        let host_port = normalize_endpoint(endpoint);
        let surface_header = surface_wire_name(surface);
        let mut client = Self {
            core: ClientCore::new(client_name, client_version, surface),
            endpoint: host_port,
            bearer_token: bearer_token.to_string(),
            surface_header,
            capabilities: Vec::new(),
        };
        let init_req = client.core.build_initialize()?;
        let init_resp = client.send_raw(init_req).await?;
        let parsed: InitializeResult = serde_json::from_value(init_resp)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string()))?;
        client.capabilities = parsed.capabilities;
        Ok(client)
    }

    /// Server capabilities negotiated during `initialize`.
    pub fn capabilities(&self) -> &[Capability] {
        &self.capabilities
    }

    /// Calls `method` with typed `params` and deserializes the typed response `R`.
    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &mut self,
        method: &str,
        params: &P,
    ) -> Result<R, ProtocolError> {
        let raw_params = serde_json::to_value(params)
            .map_err(|e| ProtocolError::invalid("serialize_params", e.to_string()))?;
        let req = self.core.build_raw_request(method, raw_params);
        let val = self.send_raw(req).await?;
        serde_json::from_value(val)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string()))
    }

    /// Calls `method` with raw JSON params and returns the raw JSON result value.
    pub async fn call_raw(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, ProtocolError> {
        let req = self.core.build_raw_request(method, params);
        self.send_raw(req).await
    }

    /// Queries `GET /healthz` on the remote server and returns the parsed JSON body.
    pub async fn get_healthz(&self) -> Result<serde_json::Value, ProtocolError> {
        let (_, body) = self.raw_get("/healthz").await?;
        serde_json::from_slice(&body)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string()))
    }

    /// Queries `GET /metrics` on the remote server and returns the OpenMetrics text payload.
    pub async fn get_metrics(&self) -> Result<String, ProtocolError> {
        let (_, body) = self.raw_get("/metrics").await?;
        String::from_utf8(body)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("utf8"), e.to_string()))
    }

    async fn raw_get(&self, path: &str) -> Result<(u16, Vec<u8>), ProtocolError> {
        let mut stream = TcpStream::connect(&self.endpoint).await.map_err(|e| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("server_unreachable"),
                format!("cannot connect to server `{}`: {e}", self.endpoint),
            )
        })?;
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.endpoint
        );
        stream.write_all(req.as_bytes()).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("http_write"), e.to_string())
        })?;
        stream.flush().await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("http_flush"), e.to_string())
        })?;
        read_http_response(stream).await
    }

    async fn send_raw(
        &mut self,
        req: yunta_protocol::rpc::RpcRequest,
    ) -> Result<serde_json::Value, ProtocolError> {
        let body = serde_json::to_vec(&req)
            .map_err(|e| ProtocolError::invalid("serialize_request", e.to_string()))?;
        let mut stream = TcpStream::connect(&self.endpoint).await.map_err(|e| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("server_unreachable"),
                format!("cannot connect to server `{}`: {e}", self.endpoint),
            )
        })?;
        let head = format!(
            "POST /rpc HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAuthorization: Bearer {}\r\nX-Yunta-Surface: {}\r\nConnection: close\r\n\r\n",
            self.endpoint,
            body.len(),
            self.bearer_token,
            self.surface_header,
        );
        stream.write_all(head.as_bytes()).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("http_write"), e.to_string())
        })?;
        stream.write_all(&body).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("http_write"), e.to_string())
        })?;
        stream.flush().await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("http_flush"), e.to_string())
        })?;

        let (_status, resp_body) = read_http_response(stream).await?;
        match parse_frame(&resp_body)? {
            RpcFrame::Response(resp) => ClientCore::unwrap_response(resp),
            _ => Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("unexpected_frame"),
                "expected JSON-RPC response frame",
            )),
        }
    }
}

async fn read_http_response(stream: TcpStream) -> Result<(u16, Vec<u8>), ProtocolError> {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line).await.map_err(|e| {
        ProtocolError::new(ErrorCode::Unavailable, Some("http_read"), e.to_string())
    })?;
    if n == 0 {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("server_closed"),
            "server closed HTTP connection before replying",
        ));
    }
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);

    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("http_read"), e.to_string())
        })?;
        if bytes == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.trim().split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().ok();
            }
        }
    }

    let body = if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("http_body"), e.to_string())
        })?;
        buf
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("http_body"), e.to_string())
        })?;
        buf
    };
    Ok((status_code, body))
}

fn normalize_endpoint(raw: &str) -> String {
    let stripped = raw
        .trim()
        .strip_prefix("http://")
        .or_else(|| raw.trim().strip_prefix("https://"))
        .unwrap_or(raw.trim());
    stripped.trim_end_matches('/').to_string()
}

const fn surface_wire_name(surface: RunViewSurface) -> &'static str {
    match surface {
        RunViewSurface::Cli => "cli",
        RunViewSurface::Mcp => "mcp",
        RunViewSurface::Tui => "tui",
        RunViewSurface::Web => "web",
        RunViewSurface::Desktop => "desktop",
        RunViewSurface::Bridge => "bridge",
        RunViewSurface::Engine => "cli",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_endpoint_strips_scheme_and_trailing_slash() {
        assert_eq!(
            normalize_endpoint("http://127.0.0.1:8443/"),
            "127.0.0.1:8443"
        );
        assert_eq!(
            normalize_endpoint("https://yunta.internal:9443"),
            "yunta.internal:9443"
        );
        assert_eq!(normalize_endpoint("127.0.0.1:8080"), "127.0.0.1:8080");
    }
}
