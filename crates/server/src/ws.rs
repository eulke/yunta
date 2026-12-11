//! RFC 6455 WebSocket upgrade and framing layer for live browser subscriptions
//! (`/ws`), reusing the same JSON-RPC 2.0 `initialize`/`subscribe`/`unsubscribe`
//! protocol and live push fan-out as the local Unix socket transport.

use std::collections::HashSet;
use std::sync::Arc;

use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::broadcast;
use yunta_domain::event::Surface;
use yunta_protocol::methods::{InitializeParams, Method, SubscribeParams};
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcId, RpcResponse};

use crate::auth::{AuthContext, WebSocketSessionGuard};
use crate::dispatch::{build_initial_subscription_frames, notification_matches, Dispatcher};

/// RFC 6455 WebSocket handshake GUID appended to `Sec-WebSocket-Key`.
const WS_ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Maximum accepted WebSocket payload length per message (4 MiB).
const MAX_WS_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

/// WebSocket FIN bit (`0x80`).
const WS_FIN: u8 = 0x80;

/// WebSocket payload mask bit (`0x80`).
const WS_MASK: u8 = 0x80;

/// WebSocket opcode mask (`0x0F`).
const WS_OPCODE_MASK: u8 = 0x0F;

/// WebSocket continuation frame opcode (`0x0`).
const WS_OP_CONT: u8 = 0x0;

/// WebSocket UTF-8 text frame opcode (`0x1`).
const WS_OP_TEXT: u8 = 0x1;

/// WebSocket connection close frame opcode (`0x8`).
const WS_OP_CLOSE: u8 = 0x8;

/// WebSocket ping control frame opcode (`0x9`).
const WS_OP_PING: u8 = 0x9;

/// WebSocket pong control frame opcode (`0xA`).
const WS_OP_PONG: u8 = 0xA;

/// WebSocket 16-bit extended payload length sentinel (`126`).
const WS_LEN_16: u8 = 126;

/// WebSocket 64-bit extended payload length sentinel (`127`).
const WS_LEN_64: u8 = 127;

/// Control frames must never exceed 125 bytes per RFC 6455.
const MAX_WS_CONTROL_PAYLOAD_BYTES: usize = 125;

/// Bit flag marking RFC 6455 control opcodes (`0x8`..=`0xF`).
const WS_CONTROL_OPCODE_BIT: u8 = 0x08;

/// Computes the RFC 6455 `Sec-WebSocket-Accept` header value for `client_key`.
#[must_use]
pub fn ws_accept_key(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + WS_ACCEPT_GUID.len());
    input.extend_from_slice(client_key.trim().as_bytes());
    input.extend_from_slice(WS_ACCEPT_GUID.as_bytes());
    let digest = sha1_digest(&input);
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// Writes the `101 Switching Protocols` WebSocket handshake response and runs the
/// bidirectional JSON-RPC 2.0 + live push session until client close or daemon shutdown.
pub async fn serve_ws_session(
    mut reader: BufReader<OwnedReadHalf>,
    mut write_half: OwnedWriteHalf,
    client_key: &str,
    disp: Arc<Dispatcher>,
    auth: AuthContext,
    _session_guard: Option<WebSocketSessionGuard>,
) {
    let accept = ws_accept_key(client_key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if write_half.write_all(handshake.as_bytes()).await.is_err()
        || write_half.flush().await.is_err()
    {
        return;
    }

    let mut conn_shutdown = disp.subscribe_shutdown();
    let mut notif_rx = disp.subscribe_notifications();
    let mut subscribed: HashSet<String> = HashSet::new();
    let mut surface = Surface::Web;
    let mut fragmented: Option<Vec<u8>> = None;

    loop {
        if disp.is_shutting_down() {
            // best-effort: notify browser cleanly on daemon shutdown.
            let _ = write_ws_frame(&mut write_half, WS_OP_CLOSE, &[]).await;
            break;
        }
        tokio::select! {
            biased;
            _ = conn_shutdown.recv() => {
                // best-effort: notify browser cleanly on daemon shutdown.
                let _ = write_ws_frame(&mut write_half, WS_OP_CLOSE, &[]).await;
                break;
            }
            frame = read_ws_frame(&mut reader) => {
                let f = match frame {
                    Ok(Some(f)) => f,
                    Ok(None) => break,
                    Err(_) => {
                        // best-effort: send close frame on RFC 6455 protocol violation.
                        let _ = write_ws_frame(&mut write_half, WS_OP_CLOSE, &[]).await;
                        break;
                    }
                };
                match f.opcode {
                    WS_OP_CLOSE => {
                        // best-effort: echo RFC 6455 close frame.
                        let _ = write_ws_frame(&mut write_half, WS_OP_CLOSE, &[]).await;
                        break;
                    }
                    WS_OP_PING => {
                        if write_ws_frame(&mut write_half, WS_OP_PONG, &f.payload).await.is_err() {
                            break;
                        }
                    }
                    WS_OP_PONG => {}
                    WS_OP_TEXT | WS_OP_CONT => {
                        let complete_payload = if f.opcode == WS_OP_TEXT {
                            if f.fin {
                                fragmented = None;
                                Some(f.payload)
                            } else {
                                fragmented = Some(f.payload);
                                None
                            }
                        } else if let Some(mut buf) = fragmented.take() {
                            if buf.len().saturating_add(f.payload.len()) > MAX_WS_PAYLOAD_BYTES {
                                // best-effort: close on oversized fragmented message.
                                let _ = write_ws_frame(&mut write_half, WS_OP_CLOSE, &[]).await;
                                break;
                            }
                            buf.extend_from_slice(&f.payload);
                            if f.fin {
                                Some(buf)
                            } else {
                                fragmented = Some(buf);
                                None
                            }
                        } else {
                            None
                        };
                        let Some(bytes) = complete_payload else { continue; };
                        let Ok(text) = std::str::from_utf8(&bytes) else { break; };
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let mut post_subscribe: Option<SubscribeParams> = None;
                        let resp = match parse_frame(trimmed.as_bytes()) {
                            Ok(RpcFrame::Request(req)) => {
                                let pending_init = (req.method == "initialize")
                                    .then(|| serde_json::from_value::<InitializeParams>(req.params.clone()).ok())
                                    .flatten();
                                let pending_sub = (req.method == "subscribe")
                                    .then(|| serde_json::from_value::<SubscribeParams>(req.params.clone()).ok())
                                    .flatten();
                                let pending_unsub = (req.method == "unsubscribe")
                                    .then(|| serde_json::from_value::<SubscribeParams>(req.params.clone()).ok())
                                    .flatten();
                                let call_surface = pending_init.as_ref().map_or(surface, |i| i.surface);

                                let resp = if let Some(m) = Method::parse(&req.method) {
                                    if let Err(err) = auth.authorize(m) {
                                        RpcResponse::err(req.id, err)
                                    } else {
                                        disp.handle_with_auth(req, call_surface, &auth).await
                                    }
                                } else {
                                    disp.handle_with_auth(req, call_surface, &auth).await
                                };
                                if resp.error.is_none() {
                                    if let Some(init) = pending_init {
                                        surface = init.surface;
                                    }
                                    if let Some(sub) = pending_sub {
                                        subscribed.insert(sub.topic.clone());
                                        post_subscribe = Some(sub);
                                    }
                                    if let Some(unsub) = pending_unsub {
                                        subscribed.remove(&unsub.topic);
                                    }
                                }
                                resp
                            }
                            Ok(_) => continue,
                            Err(err) => RpcResponse::err(RpcId::Number(0), err),
                        };
                        let encoded = serde_json::to_vec(&resp).unwrap_or_default();
                        if write_ws_frame(&mut write_half, WS_OP_TEXT, &encoded).await.is_err() {
                            break;
                        }
                        if let Some(sub) = post_subscribe {
                            let initial = build_initial_subscription_frames(&disp, &sub);
                            for notif in initial {
                                let raw = serde_json::to_vec(&notif).unwrap_or_default();
                                if write_ws_frame(&mut write_half, WS_OP_TEXT, &raw).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    _ => {
                        // best-effort: close on unsupported opcode (such as binary frames).
                        let _ = write_ws_frame(&mut write_half, WS_OP_CLOSE, &[]).await;
                        break;
                    }
                }
            }
            pushed = notif_rx.recv() => {
                match pushed {
                    Ok(notif) => {
                        if notification_matches(&subscribed, &notif) {
                            let raw = serde_json::to_vec(&notif).unwrap_or_default();
                            if write_ws_frame(&mut write_half, WS_OP_TEXT, &raw).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

struct WsFrame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

async fn read_ws_frame(reader: &mut BufReader<OwnedReadHalf>) -> std::io::Result<Option<WsFrame>> {
    let mut head = [0u8; 2];
    match reader.read_exact(&mut head).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let fin = (head[0] & WS_FIN) != 0;
    let opcode = head[0] & WS_OPCODE_MASK;
    let masked = (head[1] & WS_MASK) != 0;
    let len_code = head[1] & 0x7F;

    if !masked {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "client WebSocket frames must be masked",
        ));
    }

    let payload_len: usize = match len_code {
        WS_LEN_16 => {
            let mut ext = [0u8; 2];
            reader.read_exact(&mut ext).await?;
            usize::from(u16::from_be_bytes(ext))
        }
        WS_LEN_64 => {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext).await?;
            let raw = u64::from_be_bytes(ext);
            usize::try_from(raw).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "ws frame too large")
            })?
        }
        n => usize::from(n),
    };
    if (opcode & WS_CONTROL_OPCODE_BIT) != 0 && (!fin || payload_len > MAX_WS_CONTROL_PAYLOAD_BYTES)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "control WebSocket frames must be unfragmented and at most 125 bytes",
        ));
    }
    if payload_len > MAX_WS_PAYLOAD_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ws payload exceeds maximum size",
        ));
    }

    let mut mask_key = [0u8; 4];
    reader.read_exact(&mut mask_key).await?;

    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    for (idx, byte) in payload.iter_mut().enumerate() {
        if let Some(&k) = mask_key.get(idx % 4) {
            *byte ^= k;
        }
    }

    Ok(Some(WsFrame {
        fin,
        opcode,
        payload,
    }))
}

async fn write_ws_frame(
    writer: &mut OwnedWriteHalf,
    opcode: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut header = Vec::with_capacity(10);
    header.push(WS_FIN | (opcode & WS_OPCODE_MASK));
    let len = payload.len();
    if len < usize::from(WS_LEN_16) {
        header.push(u8::try_from(len).unwrap_or(0));
    } else if len <= usize::from(u16::MAX) {
        header.push(WS_LEN_16);
        header.extend_from_slice(&u16::try_from(len).unwrap_or(u16::MAX).to_be_bytes());
    } else {
        header.push(WS_LEN_64);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }
    writer.write_all(&header).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    writer.flush().await
}

/// Pure-Rust RFC 3174 SHA-1 used exclusively for the RFC 6455 WebSocket
/// `Sec-WebSocket-Accept` handshake (never for security hashing or signatures).
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    /// RFC 3174 SHA-1 initial state word 0.
    const H0_INIT: u32 = 0x6745_2301;
    /// RFC 3174 SHA-1 initial state word 1.
    const H1_INIT: u32 = 0xEFCD_AB89;
    /// RFC 3174 SHA-1 initial state word 2.
    const H2_INIT: u32 = 0x98BA_DCFE;
    /// RFC 3174 SHA-1 initial state word 3.
    const H3_INIT: u32 = 0x1032_5476;
    /// RFC 3174 SHA-1 initial state word 4.
    const H4_INIT: u32 = 0xC3D2_E1F0;
    /// RFC 3174 round constant for rounds 0..20.
    const K0: u32 = 0x5A82_7999;
    /// RFC 3174 round constant for rounds 20..40.
    const K1: u32 = 0x6ED9_EBA1;
    /// RFC 3174 round constant for rounds 40..60.
    const K2: u32 = 0x8F1B_BCDC;
    /// RFC 3174 round constant for rounds 60..80.
    const K3: u32 = 0xCA62_C1D6;

    let mut padded = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut h0 = H0_INIT;
    let mut h1 = H1_INIT;
    let mut h2 = H2_INIT;
    let mut h3 = H3_INIT;
    let mut h4 = H4_INIT;

    let (blocks, _) = padded.as_chunks::<64>();
    for chunk in blocks {
        let mut w = [0u32; 80];
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let off = i * 4;
            let b0 = chunk.get(off).copied().unwrap_or(0);
            let b1 = chunk.get(off + 1).copied().unwrap_or(0);
            let b2 = chunk.get(off + 2).copied().unwrap_or(0);
            let b3 = chunk.get(off + 3).copied().unwrap_or(0);
            *slot = u32::from_be_bytes([b0, b1, b2, b3]);
        }
        for i in 16..80 {
            let v = w.get(i - 3).copied().unwrap_or(0)
                ^ w.get(i - 8).copied().unwrap_or(0)
                ^ w.get(i - 14).copied().unwrap_or(0)
                ^ w.get(i - 16).copied().unwrap_or(0);
            if let Some(slot) = w.get_mut(i) {
                *slot = v.rotate_left(1);
            }
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), K0),
                20..=39 => (b ^ c ^ d, K1),
                40..=59 => ((b & c) | (b & d) | (c & d), K2),
                _ => (b ^ c ^ d, K3),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (idx, word) in [h0, h1, h2, h3, h4].into_iter().enumerate() {
        let bytes = word.to_be_bytes();
        if let Some(dst) = out.get_mut(idx * 4..idx * 4 + 4) {
            dst.copy_from_slice(&bytes);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_accept_key_matches_rfc_6455_vector() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }
}
