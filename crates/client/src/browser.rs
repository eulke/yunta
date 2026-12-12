//! Browser transport framing and `wasm32` runtime (`gloo-net` HTTP `fetch()` JSON-RPC 2.0
//! over `/rpc` and `gloo-net` RFC 6455 `WebSocket` push over `/ws`) for
//! [`crate::core::ClientCore`].
//!
//! Uses `wasm-bindgen-futures::spawn_local`, `gloo-net`, `gloo-timers`, `url`, and
//! jittered `backon::ExponentialBuilder` backoff so Promise/WebSocket lifetimes stay
//! leak-free and `surco-web::mount` is woken asynchronously without ever re-entering
//! `HostState` synchronously.

use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBackoff, ExponentialBuilder};
use serde::{de::DeserializeOwned, Serialize};
use url::Url;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::rpc::{parse_frame, RpcFrame};
use yunta_protocol::views::RunViewSurface;

use crate::core::ClientCore;

/// Initial WebSocket reconnect backoff in milliseconds (`500` ms).
pub const WS_RECONNECT_BASE_MS: u32 = 500;

/// Maximum WebSocket reconnect backoff in milliseconds (`10_000` ms).
pub const WS_RECONNECT_MAX_MS: u32 = 10_000;

/// Maximum consecutive WebSocket reconnect attempts before stopping automatic retries.
pub const MAX_WS_RECONNECT_ATTEMPTS: u32 = 10;

/// Prepared HTTP POST payload ready for browser `fetch()` delivery to `/rpc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserFetchRequest {
    pub url: String,
    pub authorization: String,
    pub surface_header: &'static str,
    pub body_json: String,
}

/// Computes the same-origin WebSocket URL (`/ws`) from `location.protocol` and `location.host`
/// using `url::Url` validation and normalization.
#[must_use]
pub fn build_ws_url(protocol: &str, host: &str) -> String {
    let scheme = if protocol.trim().eq_ignore_ascii_case("https:")
        || protocol.trim().eq_ignore_ascii_case("https")
    {
        "wss"
    } else {
        "ws"
    };
    let clean_host = host.trim().trim_end_matches('/');
    let raw = format!("{scheme}://{clean_host}/ws");
    match Url::parse(&raw) {
        Ok(mut parsed) => {
            parsed.set_path("/ws");
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.into()
        }
        Err(_) => raw,
    }
}

/// Builds the bounded `backon` exponential reconnect schedule (optionally with jitter).
#[must_use]
pub fn ws_reconnect_backoff(with_jitter: bool) -> ExponentialBackoff {
    let mut builder = ExponentialBuilder::new()
        .with_min_delay(Duration::from_millis(u64::from(WS_RECONNECT_BASE_MS)))
        .with_max_delay(Duration::from_millis(u64::from(WS_RECONNECT_MAX_MS)))
        .with_max_times(usize::try_from(MAX_WS_RECONNECT_ATTEMPTS).unwrap_or(10));
    if with_jitter {
        builder = builder.with_jitter();
    }
    builder.build()
}

/// Computes deterministic bounded exponential reconnect delay in milliseconds for `attempt` (`1`-based)
/// using `backon::ExponentialBuilder`.
#[must_use]
pub fn ws_reconnect_delay_ms(attempt: u32) -> u32 {
    let idx = usize::try_from(attempt.saturating_sub(1)).unwrap_or(0);
    let delay = ws_reconnect_backoff(false)
        .nth(idx)
        .unwrap_or_else(|| Duration::from_millis(u64::from(WS_RECONNECT_MAX_MS)));
    u32::try_from(delay.as_millis())
        .unwrap_or(WS_RECONNECT_MAX_MS)
        .min(WS_RECONNECT_MAX_MS)
}

/// Browser-side JSON-RPC 2.0 client state pairing [`ClientCore`] with same-origin
/// cookie or optional bearer authentication.
pub struct BrowserClient {
    core: ClientCore,
    rpc_url: String,
    bearer_token: String,
}

impl BrowserClient {
    /// Creates a new browser RPC client targeting `base_url` (pass `""` for same-origin).
    #[must_use]
    pub fn new(base_url: &str, bearer_token: impl Into<String>) -> Self {
        let trimmed = base_url.trim_end_matches('/');
        let rpc_url = if trimmed.is_empty() {
            "/rpc".to_string()
        } else {
            format!("{trimmed}/rpc")
        };
        Self {
            core: ClientCore::new("yunta-web", env!("CARGO_PKG_VERSION"), RunViewSurface::Web),
            rpc_url,
            bearer_token: bearer_token.into(),
        }
    }

    /// Builds a `POST /rpc` fetch request for `method` with typed `params`.
    pub fn prepare_call<P: Serialize>(
        &mut self,
        method: &str,
        params: &P,
    ) -> Result<BrowserFetchRequest, ProtocolError> {
        let raw_params = serde_json::to_value(params)
            .map_err(|e| ProtocolError::invalid("serialize_params", e.to_string()))?;
        let req = self.core.build_raw_request(method, raw_params);
        let body_json = serde_json::to_string(&req)
            .map_err(|e| ProtocolError::invalid("serialize_request", e.to_string()))?;
        let authorization = if self.bearer_token.is_empty() {
            String::new()
        } else {
            format!("Bearer {}", self.bearer_token)
        };
        Ok(BrowserFetchRequest {
            url: self.rpc_url.clone(),
            authorization,
            surface_header: "web",
            body_json,
        })
    }

    /// Parses a JSON-RPC response body returned by `fetch()` into typed result `R`.
    pub fn decode_response<R: DeserializeOwned>(body: &[u8]) -> Result<R, ProtocolError> {
        let val = match parse_frame(body)? {
            RpcFrame::Response(resp) => ClientCore::unwrap_response(resp)?,
            _ => {
                return Err(ProtocolError::new(
                    ErrorCode::Internal,
                    Some("unexpected_frame"),
                    "expected JSON-RPC response frame",
                ));
            }
        };
        serde_json::from_value(val)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string()))
    }
}

#[cfg(target_arch = "wasm32")]
mod runtime {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, VecDeque};
    use std::future::poll_fn;
    use std::pin::Pin;
    use std::rc::Rc;
    use std::task::{Poll, Waker};

    use futures_util::future::{select, Either};
    use futures_util::{pin_mut, Sink, SinkExt, Stream, StreamExt};
    use gloo_net::http::Request;
    use gloo_net::websocket::futures::WebSocket;
    use gloo_net::websocket::{Message, State};
    use gloo_timers::future::sleep;
    use serde_json::{json, Value};
    use wasm_bindgen_futures::spawn_local;
    use web_sys::{Event, RequestCredentials};
    use yunta_protocol::error::{ErrorCode, ProtocolError};
    use yunta_protocol::methods::PROTOCOL_VERSION;
    use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcNotification};

    use super::{build_ws_url, ws_reconnect_backoff, BrowserClient, BrowserFetchRequest};

    /// HTTP unauthorized status code signaling an expired or missing browser session cookie.
    const HTTP_UNAUTHORIZED: u16 = 401;

    fn unavailable(msg: &str) -> ProtocolError {
        ProtocolError::new(ErrorCode::Unavailable, Some("transport"), msg)
    }

    /// Signals `surco-web::mount` to drain its mailbox and patch the DOM immediately.
    ///
    /// Must ONLY be called from asynchronous tasks after `HostState::borrow_mut()` has been released.
    pub fn wake_surco_web() {
        if let Some(win) = web_sys::window() {
            if let Ok(ev) = Event::new("resize") {
                // best-effort: wake surco-web resize listener to drain mailbox and patch DOM.
                let _ = win.dispatch_event(&ev);
            }
        }
    }

    /// Executes one prepared JSON-RPC 2.0 `POST /rpc` call via `gloo-net` (`fetch()`)
    /// with `credentials: "same-origin"`, invoking `on_done` and waking `surco-web`.
    pub fn fetch_rpc_async<F>(req: BrowserFetchRequest, on_done: F)
    where
        F: FnOnce(Result<Value, ProtocolError>) + 'static,
    {
        spawn_local(async move {
            let mut builder = Request::post(&req.url)
                .credentials(RequestCredentials::SameOrigin)
                .header("Content-Type", "application/json")
                .header("X-Yunta-Surface", req.surface_header);
            if !req.authorization.is_empty() {
                builder = builder.header("Authorization", &req.authorization);
            }
            let built = match builder.body(req.body_json) {
                Ok(r) => r,
                Err(_) => {
                    on_done(Err(unavailable("cannot construct fetch Request")));
                    wake_surco_web();
                    return;
                }
            };
            let resp = match built.send().await {
                Ok(r) => r,
                Err(_) => {
                    on_done(Err(unavailable(
                        "daemon unreachable; ensure `yunta` is running and reload or run `yunta open`",
                    )));
                    wake_surco_web();
                    return;
                }
            };
            let status = resp.status();
            let body = match resp.text().await {
                Ok(text) => text,
                Err(_) => {
                    on_done(Err(unavailable("failed reading response text from daemon")));
                    wake_surco_web();
                    return;
                }
            };
            let res = if status == HTTP_UNAUTHORIZED {
                match BrowserClient::decode_response::<Value>(body.as_bytes()) {
                    Ok(v) => Ok(v),
                    Err(err) if err.code == ErrorCode::Unauthenticated => Err(err),
                    Err(_) => Err(ProtocolError::new(
                        ErrorCode::Unauthenticated,
                        Some("session_expired"),
                        "Web session expired. Run `yunta open` to start a new session.",
                    )),
                }
            } else {
                BrowserClient::decode_response::<Value>(body.as_bytes())
            };
            on_done(res);
            wake_surco_web();
        });
    }

    struct WsInner {
        topics: Vec<String>,
        watched_run: Option<String>,
        last_revisions: BTreeMap<String, u64>,
        next_id: u64,
        connected_once: bool,
        closed: bool,
        outbound: VecDeque<String>,
        outbound_waker: Option<Waker>,
        on_notif: Rc<dyn Fn(RpcNotification)>,
        on_reconnect: Rc<dyn Fn(Option<String>)>,
    }

    impl WsInner {
        fn enqueue_frame(&mut self, raw: String) {
            if self.closed {
                return;
            }
            self.outbound.push_back(raw);
            if let Some(waker) = self.outbound_waker.take() {
                waker.wake();
            }
        }

        fn signal_closed(&mut self) {
            self.closed = true;
            self.outbound.clear();
            if let Some(waker) = self.outbound_waker.take() {
                waker.wake();
            }
        }
    }

    /// Drop guard owned solely by external [`BrowserWsHandle`] clones; dropping the last
    /// external handle signals the background WebSocket loop to close immediately.
    struct WsDropGuard {
        inner: Rc<RefCell<WsInner>>,
    }

    impl Drop for WsDropGuard {
        fn drop(&mut self) {
            self.inner.borrow_mut().signal_closed();
        }
    }

    /// Live same-origin WebSocket push subscription manager for the browser host.
    #[derive(Clone)]
    pub struct BrowserWsHandle {
        guard: Rc<WsDropGuard>,
    }

    impl BrowserWsHandle {
        /// Connects to same-origin `/ws`, runs `initialize`, subscribes to `topics`,
        /// forwards incoming notifications into `on_notif`, and invokes `on_reconnect`
        /// after a dropped socket reconnects so the caller can re-sync missed snapshots.
        pub fn connect<F, R>(topics: Vec<String>, on_notif: F, on_reconnect: R) -> Self
        where
            F: Fn(RpcNotification) + 'static,
            R: Fn(Option<String>) + 'static,
        {
            let inner = Rc::new(RefCell::new(WsInner {
                topics,
                watched_run: None,
                last_revisions: BTreeMap::new(),
                next_id: 1,
                connected_once: false,
                closed: false,
                outbound: VecDeque::new(),
                outbound_waker: None,
                on_notif: Rc::new(on_notif),
                on_reconnect: Rc::new(on_reconnect),
            }));
            let bg_inner = Rc::clone(&inner);
            spawn_local(async move {
                ws_connection_loop(bg_inner).await;
            });
            Self {
                guard: Rc::new(WsDropGuard { inner }),
            }
        }

        /// Records the latest observed revision for `run_id` so reconnects pass `since_revision`.
        pub fn record_run_revision(&self, run_id: &str, revision: u64) {
            self.guard
                .inner
                .borrow_mut()
                .last_revisions
                .insert(run_id.to_string(), revision);
        }

        /// Dynamically subscribes the live WebSocket to `run:<run_id>` and `run:<run_id>/voice`,
        /// cleanly unsubscribing from any previously watched run first.
        pub fn watch_run(&self, run_id: &str) {
            let mut st = self.guard.inner.borrow_mut();
            if st.closed || st.watched_run.as_deref() == Some(run_id) {
                return;
            }
            let prev = st.watched_run.replace(run_id.to_string());
            let since = st.last_revisions.get(run_id).copied();
            if let Some(old_id) = prev {
                let id_u1 = next_rpc_id(&mut st.next_id);
                if let Some(raw) =
                    encode_topic_frame("unsubscribe", id_u1, &format!("run:{old_id}"), None)
                {
                    st.enqueue_frame(raw);
                }
                let id_u2 = next_rpc_id(&mut st.next_id);
                if let Some(raw) =
                    encode_topic_frame("unsubscribe", id_u2, &format!("run:{old_id}/voice"), None)
                {
                    st.enqueue_frame(raw);
                }
            }
            let id_a = next_rpc_id(&mut st.next_id);
            if let Some(raw) =
                encode_topic_frame("subscribe", id_a, &format!("run:{run_id}"), since)
            {
                st.enqueue_frame(raw);
            }
            let id_b = next_rpc_id(&mut st.next_id);
            if let Some(raw) =
                encode_topic_frame("subscribe", id_b, &format!("run:{run_id}/voice"), None)
            {
                st.enqueue_frame(raw);
            }
        }
    }

    async fn ws_connection_loop(rc: Rc<RefCell<WsInner>>) {
        let mut backoff = ws_reconnect_backoff(true);
        loop {
            if rc.borrow().closed {
                return;
            }
            let Some(ws_url) = current_window_ws_url() else {
                return;
            };
            let opened = if let Ok(ws) = WebSocket::open(&ws_url) {
                run_ws_session(&rc, ws).await
            } else {
                false
            };
            if rc.borrow().closed {
                return;
            }
            if opened {
                backoff = ws_reconnect_backoff(true);
            }
            let Some(delay) = backoff.next() else {
                return;
            };
            let wait_delay = sleep(delay);
            let wait_drop = wait_until_closed(&rc);
            pin_mut!(wait_delay, wait_drop);
            if matches!(select(wait_delay, wait_drop).await, Either::Right(_)) {
                return;
            }
        }
    }

    /// Waits for `ws` to actually transition from [`State::Connecting`] to [`State::Open`],
    /// returning `false` on handshake error, close, or handle drop so failed handshakes never
    /// reset `backon` backoff or fire spurious `on_reconnect` storms.
    async fn await_ws_open(ws: &mut WebSocket, rc: &Rc<RefCell<WsInner>>) -> bool {
        let mut ws_pin = Pin::new(ws);
        poll_fn(|cx| {
            if rc.borrow().closed {
                return Poll::Ready(false);
            }
            match ws_pin.as_ref().state() {
                State::Open => Poll::Ready(true),
                State::Closing | State::Closed => Poll::Ready(false),
                State::Connecting => {
                    rc.borrow_mut().outbound_waker = Some(cx.waker().clone());
                    // Poll Stream first to register close/error receiver waker and catch immediate failure.
                    match ws_pin.as_mut().poll_next(cx) {
                        Poll::Ready(Some(Err(_)) | None) => return Poll::Ready(false),
                        Poll::Ready(Some(Ok(_))) => {
                            return Poll::Ready(matches!(ws_pin.as_ref().state(), State::Open));
                        }
                        Poll::Pending => {}
                    }
                    // Poll Sink to register `open_callback` waker on gloo-net WebSocket.
                    if let Poll::Ready(Err(_)) = ws_pin.as_mut().poll_ready(cx) {
                        return Poll::Ready(false);
                    }
                    match ws_pin.as_ref().state() {
                        State::Open => Poll::Ready(true),
                        State::Connecting => Poll::Pending,
                        State::Closing | State::Closed => Poll::Ready(false),
                    }
                }
            }
        })
        .await
    }

    async fn run_ws_session(rc: &Rc<RefCell<WsInner>>, mut ws: WebSocket) -> bool {
        if !await_ws_open(&mut ws, rc).await {
            return false;
        }
        let (mut tx, mut rx) = ws.split();

        let (init_raw, sub_frames, is_reconnect, watched_copy, on_notif, on_reconnect) = {
            let mut st = rc.borrow_mut();
            if st.closed {
                return false;
            }
            st.outbound.clear();
            let init_id = next_rpc_id(&mut st.next_id);
            let init_frame = json!({
                "jsonrpc": "2.0",
                "id": init_id,
                "method": "initialize",
                "params": {
                    "protocol_version": PROTOCOL_VERSION,
                    "client_name": "yunta-web",
                    "client_version": env!("CARGO_PKG_VERSION"),
                    "surface": "web"
                }
            });
            let init_raw = serde_json::to_string(&init_frame).unwrap_or_default();
            let topics = st.topics.clone();
            let watched = st.watched_run.clone();
            let watched_since = watched
                .as_deref()
                .and_then(|id| st.last_revisions.get(id).copied());
            let mut sub_frames = Vec::new();
            for topic in topics {
                let id = next_rpc_id(&mut st.next_id);
                if let Some(raw) = encode_topic_frame("subscribe", id, &topic, None) {
                    sub_frames.push(raw);
                }
            }
            if let Some(ref rid) = watched {
                let id_r = next_rpc_id(&mut st.next_id);
                if let Some(raw) =
                    encode_topic_frame("subscribe", id_r, &format!("run:{rid}"), watched_since)
                {
                    sub_frames.push(raw);
                }
                let id_v = next_rpc_id(&mut st.next_id);
                if let Some(raw) =
                    encode_topic_frame("subscribe", id_v, &format!("run:{rid}/voice"), None)
                {
                    sub_frames.push(raw);
                }
            }
            let reconnected = st.connected_once;
            (
                init_raw,
                sub_frames,
                reconnected,
                watched,
                Rc::clone(&st.on_notif),
                Rc::clone(&st.on_reconnect),
            )
        };

        if tx.send(Message::Text(init_raw)).await.is_err() {
            return false;
        }
        for frame in sub_frames {
            if tx.send(Message::Text(frame)).await.is_err() {
                return false;
            }
        }
        rc.borrow_mut().connected_once = true;
        if is_reconnect {
            on_reconnect(watched_copy);
        }

        loop {
            let next_in = rx.next();
            let next_out = next_outbound_frame(rc);
            pin_mut!(next_in, next_out);
            match select(next_in, next_out).await {
                Either::Left((Some(Ok(Message::Text(text))), _)) => {
                    if let Ok(RpcFrame::Notification(notif)) = parse_frame(text.as_bytes()) {
                        on_notif(notif);
                        wake_surco_web();
                    }
                }
                Either::Left((Some(Ok(Message::Bytes(_))), _)) => {}
                Either::Left((Some(Err(_)) | None, _)) => break,
                Either::Right((Some(frame), _)) => {
                    if tx.send(Message::Text(frame)).await.is_err() {
                        break;
                    }
                }
                Either::Right((None, _)) => {
                    // best-effort: close socket cleanly before exiting loop on handle drop.
                    let _ = tx.close().await;
                    break;
                }
            }
        }
        true
    }

    async fn next_outbound_frame(rc: &Rc<RefCell<WsInner>>) -> Option<String> {
        poll_fn(|cx| {
            let mut st = rc.borrow_mut();
            if st.closed {
                return Poll::Ready(None);
            }
            if let Some(frame) = st.outbound.pop_front() {
                Poll::Ready(Some(frame))
            } else {
                st.outbound_waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }

    async fn wait_until_closed(rc: &Rc<RefCell<WsInner>>) {
        poll_fn(|cx| {
            let mut st = rc.borrow_mut();
            if st.closed {
                Poll::Ready(())
            } else {
                st.outbound_waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }

    fn current_window_ws_url() -> Option<String> {
        let win = web_sys::window()?;
        let loc = win.location();
        let proto = loc.protocol().unwrap_or_else(|_| "http:".to_string());
        let host = loc.host().unwrap_or_default();
        if host.is_empty() {
            return None;
        }
        Some(build_ws_url(&proto, &host))
    }

    fn next_rpc_id(counter: &mut u64) -> u64 {
        let id = *counter;
        *counter = counter.saturating_add(1);
        id
    }

    fn encode_topic_frame(
        method: &str,
        id: u64,
        topic: &str,
        since_revision: Option<u64>,
    ) -> Option<String> {
        let mut params = json!({ "topic": topic });
        if let (Some(rev), Some(map)) = (since_revision, params.as_object_mut()) {
            map.insert("since_revision".to_string(), json!(rev));
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        serde_json::to_string(&frame).ok()
    }
}

#[cfg(target_arch = "wasm32")]
pub use runtime::{fetch_rpc_async, wake_surco_web, BrowserWsHandle};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn browser_client_frames_same_origin_rpc_and_decodes_result() {
        let mut client = BrowserClient::new("", "ytk_web_session");
        let req = client
            .prepare_call("workflow.list", &json!({}))
            .expect("prepare");
        assert_eq!(req.url, "/rpc");
        assert_eq!(req.authorization, "Bearer ytk_web_session");
        assert_eq!(req.surface_header, "web");
        assert!(req.body_json.contains("\"method\":\"workflow.list\""));

        let mut cookie_client = BrowserClient::new("", "");
        let cookie_req = cookie_client
            .prepare_call("daemon.status", &json!({}))
            .expect("prepare cookie");
        assert!(cookie_req.authorization.is_empty());

        let decoded: serde_json::Value =
            BrowserClient::decode_response(br#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#)
                .expect("decode");
        assert_eq!(decoded, json!({"ok": true}));
    }

    #[test]
    fn ws_url_and_reconnect_backoff_are_bounded_and_scheme_aware() {
        assert_eq!(
            build_ws_url("http:", "127.0.0.1:54321"),
            "ws://127.0.0.1:54321/ws"
        );
        assert_eq!(
            build_ws_url("https:", "yunta.example"),
            "wss://yunta.example/ws"
        );
        assert_eq!(build_ws_url("https:", "[::1]:8443/"), "wss://[::1]:8443/ws");
        assert_eq!(ws_reconnect_delay_ms(1), 500);
        assert_eq!(ws_reconnect_delay_ms(2), 1_000);
        assert_eq!(ws_reconnect_delay_ms(5), 8_000);
        assert_eq!(ws_reconnect_delay_ms(10), 10_000);

        let jittered: Vec<Duration> = ws_reconnect_backoff(true).collect();
        assert_eq!(
            jittered.len(),
            usize::try_from(MAX_WS_RECONNECT_ATTEMPTS).unwrap_or(10)
        );
        for d in jittered {
            assert!(
                d >= Duration::from_millis(u64::from(WS_RECONNECT_BASE_MS)),
                "jittered delay below min: {d:?}"
            );
            // backon adds jitter in (0, current_delay) up to max_delay * 2 ceiling.
            assert!(
                d <= Duration::from_millis(u64::from(WS_RECONNECT_MAX_MS) * 2),
                "jittered delay exceeded upper bound: {d:?}"
            );
        }
    }
}
