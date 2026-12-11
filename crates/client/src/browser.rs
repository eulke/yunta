//! Browser transport framing and `wasm32` runtime (`fetch()` JSON-RPC 2.0 over
//! `/rpc` and live RFC 6455 `WebSocket` push over `/ws`) for
//! [`crate::core::ClientCore`].
//!
//! Uses `js_sys::Reflect` Promise handlers with a deferred closure retirement
//! queue (zero `wasm-bindgen-futures`, zero uninvoked-closure leaks) and wakes
//! `surco-web::mount` asynchronously on settled responses and WebSocket pushes
//! without ever re-entering `HostState` synchronously.

use serde::{de::DeserializeOwned, Serialize};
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

/// Computes the same-origin WebSocket URL (`/ws`) from `location.protocol` and `location.host`.
#[must_use]
pub fn build_ws_url(protocol: &str, host: &str) -> String {
    let scheme = if protocol.eq_ignore_ascii_case("https:") {
        "wss"
    } else {
        "ws"
    };
    let clean_host = host.trim().trim_end_matches('/');
    format!("{scheme}://{clean_host}/ws")
}

/// Computes bounded exponential reconnect delay in milliseconds for `attempt` (`1`-based).
#[must_use]
pub fn ws_reconnect_delay_ms(attempt: u32) -> u32 {
    let shift = attempt.saturating_sub(1).min(5);
    WS_RECONNECT_BASE_MS
        .saturating_mul(1u32.checked_shl(shift).unwrap_or(1))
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
    use std::collections::BTreeMap;
    use std::rc::{Rc, Weak};

    use serde_json::{json, Value};
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::{JsCast, JsValue};
    use web_sys::{
        CloseEvent, ErrorEvent, Event, Headers, MessageEvent, Request, RequestCredentials,
        RequestInit, Response, WebSocket,
    };
    use yunta_protocol::error::{ErrorCode, ProtocolError};
    use yunta_protocol::methods::PROTOCOL_VERSION;
    use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcNotification};

    use super::{
        build_ws_url, ws_reconnect_delay_ms, BrowserClient, BrowserFetchRequest,
        MAX_WS_RECONNECT_ATTEMPTS,
    };

    /// HTTP unauthorized status code signaling an expired or missing browser session cookie.
    const HTTP_UNAUTHORIZED: u16 = 401;

    type JsValueClosure = Closure<dyn FnMut(JsValue)>;
    type ClosurePairSlot = Rc<RefCell<Option<(JsValueClosure, JsValueClosure)>>>;

    thread_local! {
        /// Settled Promise closures queued for safe drop after their JS callback stack returns.
        static RETIRED_CLOSURES: RefCell<Vec<JsValueClosure>> = const { RefCell::new(Vec::new()) };
        /// Whether a deferred zero-delay cleanup tick is already scheduled.
        static RETIRE_TICK_SCHEDULED: RefCell<bool> = const { RefCell::new(false) };
    }

    fn unavailable(msg: &str) -> ProtocolError {
        ProtocolError::new(ErrorCode::Unavailable, Some("transport"), msg)
    }

    fn drain_retired_closures() {
        RETIRED_CLOSURES.with(|list| list.borrow_mut().clear());
    }

    fn retire_closure_pair(slot: &ClosurePairSlot) {
        if let Some((a, b)) = slot.borrow_mut().take() {
            RETIRED_CLOSURES.with(|list| {
                let mut g = list.borrow_mut();
                g.push(a);
                g.push(b);
            });
            let should_schedule = RETIRE_TICK_SCHEDULED.with(|flag| {
                let mut f = flag.borrow_mut();
                if *f {
                    false
                } else {
                    *f = true;
                    true
                }
            });
            if should_schedule {
                let scheduled = web_sys::window().is_some_and(|win| {
                    let cb = Closure::once_into_js(|| {
                        RETIRE_TICK_SCHEDULED.with(|flag| *flag.borrow_mut() = false);
                        drain_retired_closures();
                    });
                    win.set_timeout_with_callback_and_timeout_and_arguments_0(cb.unchecked_ref(), 0)
                        .is_ok()
                });
                if !scheduled {
                    RETIRE_TICK_SCHEDULED.with(|flag| *flag.borrow_mut() = false);
                }
            }
        }
    }

    /// Attaches one-shot resolve and reject callbacks to `promise` so whichever branch
    /// settles retires BOTH closures cleanly without leaking uninvoked closures in WASM memory.
    fn attach_promise_once<F, G>(promise: &js_sys::Promise, on_ok: F, on_err: G)
    where
        F: FnOnce(JsValue) + 'static,
        G: FnOnce(JsValue) + 'static,
    {
        drain_retired_closures();
        let slot: ClosurePairSlot = Rc::new(RefCell::new(None));
        let ok_fn = RefCell::new(Some(on_ok));
        let err_fn = RefCell::new(Some(on_err));

        let slot_ok = Rc::clone(&slot);
        let ok_cb = Closure::<dyn FnMut(JsValue)>::new(move |val: JsValue| {
            if let Some(f) = ok_fn.borrow_mut().take() {
                f(val);
            }
            retire_closure_pair(&slot_ok);
        });

        let slot_err = Rc::clone(&slot);
        let err_cb = Closure::<dyn FnMut(JsValue)>::new(move |err: JsValue| {
            if let Some(f) = err_fn.borrow_mut().take() {
                f(err);
            }
            retire_closure_pair(&slot_err);
        });

        if let Ok(then_val) = js_sys::Reflect::get(promise.as_ref(), &JsValue::from_str("then")) {
            if let Ok(then_fn) = then_val.dyn_into::<js_sys::Function>() {
                if then_fn
                    .call2(
                        promise.as_ref(),
                        ok_cb.as_ref().unchecked_ref(),
                        err_cb.as_ref().unchecked_ref(),
                    )
                    .is_ok()
                {
                    *slot.borrow_mut() = Some((ok_cb, err_cb));
                    return;
                }
            }
        }
        drop(ok_cb);
        drop(err_cb);
    }

    /// Signals `surco-web::mount` to drain its mailbox and patch the DOM immediately.
    ///
    /// Must ONLY be called from asynchronous Promise/WebSocket/timer callbacks after
    /// `HostState::borrow_mut()` has been released.
    pub fn wake_surco_web() {
        if let Some(win) = web_sys::window() {
            if let Ok(ev) = Event::new("resize") {
                // best-effort: wake surco-web resize listener to drain mailbox and patch DOM.
                let _ = win.dispatch_event(&ev);
            }
        }
    }

    /// Schedules [`wake_surco_web`] on the next browser event-loop turn so synchronous
    /// error paths inside `Performs::perform` never re-enter `surco-web`'s `RefCell`.
    fn schedule_wake_surco_web() {
        if let Some(win) = web_sys::window() {
            let cb = Closure::once_into_js(wake_surco_web);
            // best-effort: defer DOM wake until after current `Turns::turn` completes.
            let _ =
                win.set_timeout_with_callback_and_timeout_and_arguments_0(cb.unchecked_ref(), 0);
        }
    }

    /// Executes one prepared JSON-RPC 2.0 `POST /rpc` call via browser `fetch()`
    /// with `credentials: "same-origin"`, invoking `on_done` and waking `surco-web`.
    pub fn fetch_rpc_async<F>(req: BrowserFetchRequest, on_done: F)
    where
        F: FnOnce(Result<Value, ProtocolError>) + 'static,
    {
        let cb_slot: Rc<RefCell<Option<Box<dyn FnOnce(Result<Value, ProtocolError>)>>>> =
            Rc::new(RefCell::new(Some(Box::new(on_done))));

        // Synchronous setup failure helper: NEVER dispatches `resize` synchronously while
        // `surco-web` holds `HostState::borrow_mut()`.
        let fail_sync =
            |slot: &Rc<RefCell<Option<Box<dyn FnOnce(Result<Value, ProtocolError>)>>>>,
             err: ProtocolError| {
                if let Some(cb) = slot.borrow_mut().take() {
                    cb(Err(err));
                    schedule_wake_surco_web();
                }
            };

        let Some(win) = web_sys::window() else {
            fail_sync(&cb_slot, unavailable("browser `window` is unavailable"));
            return;
        };

        let init = RequestInit::new();
        init.set_method("POST");
        init.set_credentials(RequestCredentials::SameOrigin);
        init.set_body(&JsValue::from_str(&req.body_json));

        let headers = match Headers::new() {
            Ok(h) => h,
            Err(_) => {
                fail_sync(&cb_slot, unavailable("cannot construct fetch Headers"));
                return;
            }
        };
        // best-effort: set standard JSON-RPC request headers.
        let _ = headers.set("Content-Type", "application/json");
        // best-effort: tag caller surface for daemon actor attribution.
        let _ = headers.set("X-Yunta-Surface", req.surface_header);
        if !req.authorization.is_empty() {
            // best-effort: attach optional bearer token for remote servers.
            let _ = headers.set("Authorization", &req.authorization);
        }
        init.set_headers(&headers);

        let request = match Request::new_with_str_and_init(&req.url, &init) {
            Ok(r) => r,
            Err(_) => {
                fail_sync(&cb_slot, unavailable("cannot construct fetch Request"));
                return;
            }
        };

        let fetch_promise = win.fetch_with_request(&request);

        let slot_ok = Rc::clone(&cb_slot);
        let slot_err = Rc::clone(&cb_slot);
        attach_promise_once(
            &fetch_promise,
            move |val: JsValue| {
                let Ok(resp) = val.dyn_into::<Response>() else {
                    if let Some(cb) = slot_ok.borrow_mut().take() {
                        cb(Err(unavailable("unexpected fetch response")));
                        wake_surco_web();
                    }
                    return;
                };
                let status = resp.status();
                let text_promise = match resp.text() {
                    Ok(p) => p,
                    Err(_) => {
                        if let Some(cb) = slot_ok.borrow_mut().take() {
                            cb(Err(unavailable("cannot read fetch response body")));
                            wake_surco_web();
                        }
                        return;
                    }
                };
                let slot_text = Rc::clone(&slot_ok);
                let slot_text_err = Rc::clone(&slot_ok);
                attach_promise_once(
                    &text_promise,
                    move |text_val: JsValue| {
                        let body = text_val.as_string().unwrap_or_default();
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
                        if let Some(cb) = slot_text.borrow_mut().take() {
                            cb(res);
                            wake_surco_web();
                        }
                    },
                    move |_err: JsValue| {
                        if let Some(cb) = slot_text_err.borrow_mut().take() {
                            cb(Err(unavailable("failed reading response text from daemon")));
                            wake_surco_web();
                        }
                    },
                );
            },
            move |_err: JsValue| {
                if let Some(cb) = slot_err.borrow_mut().take() {
                    cb(Err(unavailable(
                        "daemon unreachable; ensure `yunta` is running and reload or run `yunta open`",
                    )));
                    wake_surco_web();
                }
            },
        );
    }

    struct WsInner {
        ws: Option<WebSocket>,
        topics: Vec<String>,
        watched_run: Option<String>,
        last_revisions: BTreeMap<String, u64>,
        next_id: u64,
        connected_once: bool,
        reconnect_attempts: u32,
        on_notif: Rc<dyn Fn(RpcNotification)>,
        on_reconnect: Rc<dyn Fn(Option<String>)>,
        _onopen: Option<Closure<dyn FnMut()>>,
        _onmessage: Option<Closure<dyn FnMut(MessageEvent)>>,
        _onclose: Option<Closure<dyn FnMut(CloseEvent)>>,
        _onerror: Option<Closure<dyn FnMut(ErrorEvent)>>,
    }

    /// Live same-origin WebSocket push subscription manager for the browser host.
    #[derive(Clone)]
    pub struct BrowserWsHandle {
        inner: Rc<RefCell<WsInner>>,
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
                ws: None,
                topics,
                watched_run: None,
                last_revisions: BTreeMap::new(),
                next_id: 1,
                connected_once: false,
                reconnect_attempts: 0,
                on_notif: Rc::new(on_notif),
                on_reconnect: Rc::new(on_reconnect),
                _onopen: None,
                _onmessage: None,
                _onclose: None,
                _onerror: None,
            }));
            open_socket(Rc::downgrade(&inner));
            Self { inner }
        }

        /// Records the latest observed revision for `run_id` so reconnects pass `since_revision`.
        pub fn record_run_revision(&self, run_id: &str, revision: u64) {
            self.inner
                .borrow_mut()
                .last_revisions
                .insert(run_id.to_string(), revision);
        }

        /// Dynamically subscribes the live WebSocket to `run:<run_id>` and `run:<run_id>/voice`,
        /// cleanly unsubscribing from any previously watched run first.
        pub fn watch_run(&self, run_id: &str) {
            let mut st = self.inner.borrow_mut();
            if st.watched_run.as_deref() == Some(run_id) {
                return;
            }
            let prev = st.watched_run.replace(run_id.to_string());
            let since = st.last_revisions.get(run_id).copied();
            let mut frames: Vec<(&'static str, u64, String, Option<u64>)> = Vec::new();
            if let Some(old_id) = prev {
                let id_u1 = st.next_id;
                st.next_id = st.next_id.saturating_add(1);
                frames.push(("unsubscribe", id_u1, format!("run:{old_id}"), None));
                let id_u2 = st.next_id;
                st.next_id = st.next_id.saturating_add(1);
                frames.push(("unsubscribe", id_u2, format!("run:{old_id}/voice"), None));
            }
            let id_a = st.next_id;
            st.next_id = st.next_id.saturating_add(1);
            frames.push(("subscribe", id_a, format!("run:{run_id}"), since));
            let id_b = st.next_id;
            st.next_id = st.next_id.saturating_add(1);
            frames.push(("subscribe", id_b, format!("run:{run_id}/voice"), None));

            if let Some(ws) = st.ws.as_ref() {
                if ws.ready_state() == WebSocket::OPEN {
                    for (method, id, topic, since_rev) in frames {
                        send_topic_frame(ws, method, id, &topic, since_rev);
                    }
                }
            }
        }
    }

    fn open_socket(weak: Weak<RefCell<WsInner>>) {
        let Some(inner_rc) = weak.upgrade() else {
            return;
        };
        let Some(win) = web_sys::window() else {
            return;
        };
        let loc = win.location();
        let proto = loc.protocol().unwrap_or_else(|_| "http:".to_string());
        let host = loc.host().unwrap_or_default();
        if host.is_empty() {
            return;
        }
        let ws_url = build_ws_url(&proto, &host);
        let Ok(ws) = WebSocket::new(&ws_url) else {
            return;
        };

        let weak_open = Weak::clone(&weak);
        let onopen = Closure::<dyn FnMut()>::new(move || {
            let Some(rc) = weak_open.upgrade() else {
                return;
            };
            let (is_reconnect, watched_copy, on_reconnect_cb) = {
                let mut st = rc.borrow_mut();
                let reconnected = st.connected_once;
                st.connected_once = true;
                st.reconnect_attempts = 0;
                let init_id = st.next_id;
                st.next_id = st.next_id.saturating_add(1);
                let topics = st.topics.clone();
                let watched = st.watched_run.clone();
                let watched_since = watched
                    .as_deref()
                    .and_then(|id| st.last_revisions.get(id).copied());
                let mut sub_frames: Vec<(u64, String, Option<u64>)> = Vec::new();
                for topic in topics {
                    let id = st.next_id;
                    st.next_id = st.next_id.saturating_add(1);
                    sub_frames.push((id, topic, None));
                }
                if let Some(ref rid) = watched {
                    let id_r = st.next_id;
                    st.next_id = st.next_id.saturating_add(1);
                    sub_frames.push((id_r, format!("run:{rid}"), watched_since));
                    let id_v = st.next_id;
                    st.next_id = st.next_id.saturating_add(1);
                    sub_frames.push((id_v, format!("run:{rid}/voice"), None));
                }
                if let Some(sock) = st.ws.as_ref() {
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
                    if let Ok(raw) = serde_json::to_string(&init_frame) {
                        // best-effort: transmit initialize handshake on WebSocket open.
                        let _ = sock.send_with_str(&raw);
                    }
                    for (id, topic, since_rev) in sub_frames {
                        send_topic_frame(sock, "subscribe", id, &topic, since_rev);
                    }
                }
                (reconnected, watched, Rc::clone(&st.on_reconnect))
            };
            if is_reconnect {
                on_reconnect_cb(watched_copy);
            }
        });

        let on_notif = Rc::clone(&inner_rc.borrow().on_notif);
        let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
            let Some(text) = ev.data().as_string() else {
                return;
            };
            if let Ok(RpcFrame::Notification(notif)) = parse_frame(text.as_bytes()) {
                on_notif(notif);
                wake_surco_web();
            }
        });

        let weak_close = Weak::clone(&weak);
        let onclose = Closure::<dyn FnMut(CloseEvent)>::new(move |_ev: CloseEvent| {
            let Some(rc) = weak_close.upgrade() else {
                return;
            };
            let delay = {
                let mut st = rc.borrow_mut();
                st.ws = None;
                if st.reconnect_attempts >= MAX_WS_RECONNECT_ATTEMPTS {
                    return;
                }
                st.reconnect_attempts = st.reconnect_attempts.saturating_add(1);
                ws_reconnect_delay_ms(st.reconnect_attempts)
            };
            if let Some(w) = web_sys::window() {
                let weak_retry = Weak::clone(&weak_close);
                let retry_cb = Closure::once_into_js(move || {
                    open_socket(weak_retry);
                });
                // best-effort: schedule bounded reconnect after transient socket close.
                let _ = w.set_timeout_with_callback_and_timeout_and_arguments_0(
                    retry_cb.unchecked_ref(),
                    i32::try_from(delay).unwrap_or(1_000),
                );
            }
        });

        let onerror = Closure::<dyn FnMut(ErrorEvent)>::new(move |_ev: ErrorEvent| {});

        ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
        ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
        ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));
        ws.set_onerror(Some(onerror.as_ref().unchecked_ref()));

        let mut st = inner_rc.borrow_mut();
        st.ws = Some(ws);
        st._onopen = Some(onopen);
        st._onmessage = Some(onmessage);
        st._onclose = Some(onclose);
        st._onerror = Some(onerror);
    }

    fn send_topic_frame(
        ws: &WebSocket,
        method: &str,
        id: u64,
        topic: &str,
        since_revision: Option<u64>,
    ) {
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
        if let Ok(raw) = serde_json::to_string(&frame) {
            // best-effort: send JSON-RPC subscription control frame over open WebSocket.
            let _ = ws.send_with_str(&raw);
        }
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
        assert_eq!(ws_reconnect_delay_ms(1), 500);
        assert_eq!(ws_reconnect_delay_ms(2), 1_000);
        assert_eq!(ws_reconnect_delay_ms(5), 8_000);
        assert_eq!(ws_reconnect_delay_ms(10), 10_000);
    }
}
