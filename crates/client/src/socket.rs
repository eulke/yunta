//! Local Unix domain socket transport for [`crate::core::ClientCore`].

#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
use serde::{de::DeserializeOwned, Serialize};
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
use yunta_protocol::error::{ErrorCode, ProtocolError};
#[cfg(unix)]
use yunta_protocol::rpc::{parse_frame, RpcFrame};

#[cfg(unix)]
use crate::core::ClientCore;

/// Line-framed JSON-RPC 2.0 client connected to the local daemon Unix socket.
#[cfg(unix)]
pub struct UnixSocketClient {
    core: ClientCore,
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
}

#[cfg(unix)]
impl UnixSocketClient {
    /// Connects to `socket_path` and completes the `initialize` handshake.
    pub async fn connect(
        socket_path: &Path,
        client_name: &str,
        client_version: &str,
        surface: yunta_protocol::views::RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        let stream = UnixStream::connect(socket_path).await.map_err(|e| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_unreachable"),
                format!(
                    "cannot connect to daemon at `{}`: {e}",
                    socket_path.display()
                ),
            )
        })?;
        let (read_half, write_half) = stream.into_split();
        let mut client = Self {
            core: ClientCore::new(client_name, client_version, surface),
            reader: BufReader::new(read_half),
            writer: write_half,
        };
        let init_req = client.core.build_initialize()?;
        let _init_resp = client.send_raw(init_req).await?;
        Ok(client)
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

    async fn send_raw(
        &mut self,
        req: yunta_protocol::rpc::RpcRequest,
    ) -> Result<serde_json::Value, ProtocolError> {
        let mut line = serde_json::to_string(&req)
            .map_err(|e| ProtocolError::invalid("serialize_request", e.to_string()))?;
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("socket_write"), e.to_string())
        })?;
        self.writer.flush().await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("socket_flush"), e.to_string())
        })?;

        let mut resp_line = String::new();
        let n = self.reader.read_line(&mut resp_line).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("socket_read"), e.to_string())
        })?;
        if n == 0 {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_closed"),
                "daemon closed connection before replying",
            ));
        }
        match parse_frame(resp_line.trim().as_bytes())? {
            RpcFrame::Response(resp) => ClientCore::unwrap_response(resp),
            _ => Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("unexpected_frame"),
                "expected JSON-RPC response frame",
            )),
        }
    }
}
