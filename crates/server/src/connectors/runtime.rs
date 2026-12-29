//! A listener only knows its own short-lived RPC address and bearer. The browser listener keeps
//! its normal cookie and origin requirements. The child receives credentials on a pipe. Closing
//! it ends the listener even if the daemon cannot run its shutdown handlers.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{header, HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use futures_util::stream::{self, StreamExt};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;
use yunta_domain::event::Surface;
use yunta_protocol::connectors::{ConnectorDiscovery, ConnectorFieldKind, ConnectorListener};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Role;
use yunta_protocol::rpc::RpcRequest;
use zeroize::Zeroizing;

use super::storage::{private_dir, Binding, Saved, Setup};
use super::Program;
use crate::auth::{AuthContext, Transport};
use crate::dispatch::Dispatcher;
use crate::requests::carry_out;

/// Listing multiple pages may need several provider requests. A hung program cannot hold a save.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(60);
/// A listener only opens local files and registers on loopback before it reports readiness.
const START_TIMEOUT: Duration = Duration::from_secs(6);
/// Limit simultaneous cold starts so a large group cannot saturate the host with TLS setup.
const START_BATCH: usize = 4;

fn unavailable() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some("connector_unavailable"),
        "The connector could not start. Check the installation on the Yunta host.",
    )
}

fn failed_check() -> ProtocolError {
    ProtocolError::invalid("connector_account",
        "Yunta could not read this account. Check the credentials, permissions and connection, then try again.")
}

struct Listener {
    child: Child,
    _rpc: AbortOnDropHandle<()>,
}

#[derive(Default)]
pub(super) struct Children(BTreeMap<String, Listener>);

impl Children {
    pub(super) async fn stop(&mut self) {
        for (_, mut listener) in std::mem::take(&mut self.0) {
            // best-effort: the listener may already have closed its pipe and exited.
            let _ = listener.child.kill().await;
        }
    }

    fn reap(&mut self) {
        self.0
            .retain(|_, listener| matches!(listener.child.try_wait(), Ok(None)));
    }

    pub(super) fn running(&mut self, source: &str) -> bool {
        self.0
            .get_mut(source)
            .is_some_and(|listener| matches!(listener.child.try_wait(), Ok(None)))
    }
}

impl Program {
    fn command(&self, mode: &str) -> Command {
        let mut cmd = Command::new(self.executable());
        cmd.env_clear()
            .current_dir(&self.root)
            .env("YUNTA_CONNECTOR_MODE", mode)
            .env("TOKIO_WORKER_THREADS", "2")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for key in ["YUNTA_CA_CERT", &self.manifest.api_env] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd
    }

    pub(super) async fn discover(
        &self,
        credentials: &BTreeMap<String, String>,
    ) -> Result<ConnectorDiscovery, ProtocolError> {
        let mut cmd = self.command("discover");
        cmd.stdout(Stdio::piped());
        let output = timeout(DISCOVERY_TIMEOUT, async {
            let child = start(cmd, credentials).await?;
            child.wait_with_output().await.map_err(|_| unavailable())
        })
        .await
        .map_err(|_| failed_check())??;
        if !output.status.success() {
            return Err(failed_check());
        }
        let found: ConnectorDiscovery =
            serde_json::from_slice(&output.stdout).map_err(|_| failed_check())?;
        let private: Vec<_> = self
            .manifest
            .description
            .fields
            .iter()
            .filter(|f| f.kind == ConnectorFieldKind::Secret)
            .filter_map(|f| credentials.get(&f.key))
            .collect();
        let echoes_secret = |text: &str| {
            private.iter().any(|secret| {
                text == secret.as_str() || (secret.len() >= 8 && text.contains(secret.as_str()))
            })
        };
        let mut ids = BTreeSet::new();
        let mut facts = BTreeSet::new();
        if found.account.trim().is_empty()
            || echoes_secret(&found.account)
            || found.account_label.as_deref().is_some_and(echoes_secret)
            || found.sources.iter().any(|source| {
                source.id.trim().is_empty()
                    || source.title.trim().is_empty()
                    || source.facts.is_empty()
                    || echoes_secret(&source.id)
                    || echoes_secret(&source.title)
                    || source
                        .facts
                        .iter()
                        .any(|(key, value)| echoes_secret(key) || echoes_secret(value))
                    || !ids.insert(&source.id)
                    || !facts.insert(&source.facts)
            })
        {
            return Err(failed_check());
        }
        Ok(found)
    }

    fn reader(&self, source: &str) -> String {
        let id = const_hex::encode(Sha256::digest(source.as_bytes()));
        format!("managed-{}-{}", self.manifest.description.name, &id[..24])
    }

    fn files(&self, source: &str) -> PathBuf {
        self.root.join("readers").join(self.reader(source))
    }

    pub(super) fn listeners(
        &self,
        saved: &Saved,
        children: &mut Children,
    ) -> Vec<ConnectorListener> {
        let Some(setup) = saved.setup() else {
            return Vec::new();
        };
        children.reap();
        setup
            .bindings
            .iter()
            .map(|(source, binding)| ConnectorListener {
                source: (!source.is_empty()).then(|| source.clone()),
                port: binding.port,
                callback: Some(format!(
                    "/hooks/{}/{}",
                    self.manifest.description.name, binding.key
                )),
                running: children.0.contains_key(source),
                received: self
                    .files(source)
                    .join(format!("signed-delivery-{}", binding.since))
                    .is_file(),
            })
            .collect()
    }

    pub(super) async fn reconcile(
        &self,
        daemon: &Arc<Dispatcher>,
        saved: &Saved,
        children: &mut Children,
    ) {
        children.reap();
        let Some(setup) = saved.active() else { return };
        if daemon.is_shutting_down() || !daemon.is_active_leader() {
            children.stop().await;
            return;
        }
        let missing: Vec<_> = setup
            .bindings
            .iter()
            .filter(|(key, _)| !children.0.contains_key(*key))
            .map(|(source, binding)| (source.clone(), binding.clone()))
            .collect();
        let mut starts = stream::iter(missing)
            .map(|(source, binding): (String, Binding)| async move {
                let result = timeout(
                    START_TIMEOUT,
                    self.listen(daemon, saved.revision, setup, &source, &binding),
                )
                .await;
                (source, result)
            })
            .buffer_unordered(START_BATCH);
        while let Some((source, result)) = starts.next().await {
            if let Ok(Ok(listener)) = result {
                children.0.insert(source, listener);
            } else {
                tracing::warn!(connector = %self.manifest.description.name, "Connector listener is unavailable");
            }
        }
    }

    async fn listen(
        &self,
        daemon: &Arc<Dispatcher>,
        revision: u64,
        setup: &Setup,
        source: &str,
        binding: &Binding,
    ) -> Result<Listener, ProtocolError> {
        let files = self.files(source);
        private_dir(&files)?;
        let mut random = [0_u8; 32];
        getrandom::fill(&mut random).map_err(|_| unavailable())?;
        let token = const_hex::encode(random);
        let mut auth = AuthContext::remote_principal(
            self.manifest.description.name.to_string(),
            Role::BridgeRelay,
            None,
        );
        auth.transport = Transport::Connector {
            revision,
            source: (!source.is_empty()).then(|| source.to_owned()),
        };
        let rpc = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| unavailable())?;
        let server = rpc.local_addr().map_err(|_| unavailable())?;
        let address = format!("127.0.0.1:{}", binding.port);
        let mut cmd = self.command("run");
        cmd.stdout(Stdio::piped());
        cmd.env("YUNTA_SERVER", format!("http://{server}"))
            .env("YUNTA_DATA_DIR", files)
            .env("YUNTA_CONNECTOR_ACCOUNT", &setup.account)
            .env("YUNTA_CONNECTOR_RECEIPT", binding.since.to_string())
            .args(["--listen", &address, "--reader", &self.reader(source)]);
        if !source.is_empty() {
            cmd.env("YUNTA_CONNECTOR_SOURCE", source);
        }
        if let Ok(url) = std::env::var("YUNTA_PUBLIC_URL") {
            cmd.env("YUNTA_PUBLIC_URL", url);
        }
        let router = relay(daemon, auth, format!("Bearer {token}"));
        let mut fields = setup.credentials.clone();
        fields.insert("YUNTA_TOKEN".into(), token);
        let _rpc = AbortOnDropHandle::new(tokio::spawn(async move {
            if axum::serve(rpc, router).await.is_err() {
                tracing::warn!("Connector RPC listener closed");
            }
        }));
        let mut child = start(cmd, &fields).await?;
        let mut line = [0; b"ready\n".len()];
        let mut output = child.stdout.take().ok_or_else(unavailable)?;
        output
            .read_exact(&mut line)
            .await
            .map_err(|_| unavailable())?;
        if &line != b"ready\n" {
            return Err(unavailable());
        }
        Ok(Listener { child, _rpc })
    }
}

async fn start(
    mut cmd: Command,
    credentials: &BTreeMap<String, String>,
) -> Result<Child, ProtocolError> {
    let mut line = Zeroizing::new(serde_json::to_vec(credentials).map_err(|_| unavailable())?);
    line.push(b'\n');
    let mut child = cmd.spawn().map_err(|_| unavailable())?;
    child
        .stdin
        .as_mut()
        .ok_or_else(unavailable)?
        .write_all(&line)
        .await
        .map_err(|_| unavailable())?;
    Ok(child)
}

fn relay(daemon: &Arc<Dispatcher>, auth: AuthContext, expected: String) -> Router {
    let weak = Arc::downgrade(daemon);
    let route = post(move |headers: HeaderMap, Json(request): Json<RpcRequest>| {
        let daemon = weak.upgrade();
        let auth = auth.clone();
        let valid = headers
            .get(header::AUTHORIZATION)
            .is_some_and(|h| bool::from(h.as_bytes().ct_eq(expected.as_bytes())));
        async move {
            if !valid {
                return Err(StatusCode::UNAUTHORIZED);
            }
            let daemon = daemon.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            let all = Arc::clone(daemon.shared_state());
            let answer = carry_out(&all.requests, request, |req| async move {
                daemon.handle_with_auth(req, Surface::Bridge, &auth).await
            })
            .await;
            Ok(Json(answer))
        }
    });
    Router::new().route("/rpc", route)
}
