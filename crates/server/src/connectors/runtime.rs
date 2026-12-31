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
use yunta_domain::config::ForgeConfig;
use yunta_domain::event::Surface;
use yunta_protocol::connectors::manifest::ListenerPurpose;
use yunta_protocol::connectors::{ConnectorDiscovery, ConnectorFieldKind, ConnectorListener};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Role;
use yunta_protocol::rpc::RpcRequest;
use zeroize::Zeroizing;

use super::exchange::ScopedAccess;
use super::storage::{private_dir, Binding};
use super::Connection;
use super::Program;
use crate::auth::{AuthContext, Transport};
use crate::dispatch::Dispatcher;
use crate::requests::carry_out;
use yunta_protocol::connectors::exchange::{Fields, Grant};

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

/// A running listener can cache its grant for one minute between vault checks.
const CHECK_INTERVAL_MS: u64 = 60_000;

struct Listener {
    _program: Arc<tempfile::TempPath>,
    scoped: Option<ScopedAccess>,
    child: Child,
    _rpc: AbortOnDropHandle<()>,
}

#[derive(Default)]
pub(super) struct Children {
    pub revision: u64,
    checked_at: u64,
    starting: Arc<tokio::sync::Mutex<()>>,
    locked: bool,
    listeners: BTreeMap<String, Listener>,
}

impl Children {
    pub(super) async fn stop(&mut self) {
        let listeners = std::mem::take(&mut self.listeners);
        stream::iter(listeners.into_values())
            .for_each_concurrent(START_BATCH, |mut listener| async move {
                // best-effort: the listener may already have closed its pipe and exited.
                let _ = listener.child.kill().await;
                if let Some(access) = listener.scoped {
                    access.release().await;
                }
            })
            .await;
    }

    fn reap(&mut self) {
        self.listeners
            .retain(|_, listener| matches!(listener.child.try_wait(), Ok(None)));
    }

    pub(super) fn running(&mut self, source: &str) -> bool {
        self.listeners
            .get_mut(source)
            .is_some_and(|listener| matches!(listener.child.try_wait(), Ok(None)))
    }
}

impl Program {
    pub(super) fn command(&self, executable: &std::path::Path, mode: &str) -> Command {
        let mut cmd = Command::new(executable);
        cmd.env_clear()
            .current_dir(&self.root)
            .env("YUNTA_CONNECTOR_MODE", mode)
            .env("TOKIO_WORKER_THREADS", "2")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for key in std::iter::once("YUNTA_CA_CERT").chain(self.manifest.api_env.as_deref()) {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd
    }

    pub(super) async fn discover(
        &self,
        grant: &Grant,
    ) -> Result<ConnectorDiscovery, ProtocolError> {
        let credentials = &grant.runtime;
        let program = self.verified().await?;
        let cmd = self.command(&program, "discover");
        let output = capture(cmd, credentials, MAX_DISCOVERY)
            .await
            .map_err(|_| failed_check())?;
        let found: ConnectorDiscovery =
            serde_json::from_slice(&output).map_err(|_| failed_check())?;
        let private: Vec<_> = grant
            .fields
            .iter()
            .chain(credentials)
            .filter(|(key, _)| {
                key.as_str() == self.manifest.access_key
                    || key.ends_with("_TOKEN")
                    || key.ends_with("_SECRET")
                    || self.manifest.description.fields.iter().any(|field| {
                        field.key == **key
                            && matches!(
                                field.kind,
                                ConnectorFieldKind::Secret | ConnectorFieldKind::PrivateKey
                            )
                    })
            })
            .map(|(_, value)| value)
            .chain(grant.refresh_token.iter())
            .collect();
        let echoes_secret = |text: &str| {
            private.iter().any(|secret| {
                text == secret.as_str() || (secret.len() >= 8 && text.contains(secret.as_str()))
            })
        };
        let mut ids = BTreeSet::new();
        let mut facts = BTreeSet::new();
        if found.account.trim().is_empty()
            || echoes_secret(&grant.identity)
            || grant.application.as_deref().is_some_and(echoes_secret)
            || echoes_secret(&found.account)
            || found.account_label.as_deref().is_some_and(echoes_secret)
            || found.sources.iter().any(|source| {
                source.id.trim().is_empty()
                    || source.title.trim().is_empty()
                    || source.facts.is_empty()
                    || echoes_secret(&source.id)
                    || echoes_secret(&source.title)
                    || source.repository_host.as_deref().is_some_and(|host| {
                        echoes_secret(host)
                            || self
                                .manifest
                                .binding
                                .as_ref()
                                .and_then(|binding| source.facts.get(&binding.fact))
                                .and_then(|repo| ForgeConfig::repository_id(host, repo))
                                .is_none()
                    })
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

    fn reader(entry: &Connection, source: &str) -> String {
        let id = const_hex::encode(Sha256::digest(source.as_bytes()));
        format!("managed-{}-{}", entry.id, &id[..24])
    }

    pub(super) fn files(&self, entry: &Connection, source: &str) -> PathBuf {
        self.root.join("readers").join(Self::reader(entry, source))
    }

    pub(super) async fn stop_all(&self) {
        let live = std::mem::take(&mut *self.children.lock().await);
        for (_, mut children) in live {
            children.stop().await;
        }
    }

    /// An older supervisor pass cannot retire a listener started by a newer edit.
    pub(super) async fn stop(&self, entry: &Connection) {
        let children = {
            let mut live = self.children.lock().await;
            if live
                .get(&entry.id)
                .is_some_and(|c| c.revision > entry.revision)
            {
                return;
            }
            live.remove(&entry.id)
        };
        if let Some(mut children) = children {
            children.stop().await;
        }
    }

    pub(super) async fn listeners(&self, entry: &Connection) -> (Vec<ConnectorListener>, bool) {
        let mut live = self.children.lock().await;
        let mut running = live
            .get_mut(&entry.id)
            .filter(|c| c.revision == entry.revision);
        if let Some(children) = running.as_mut() {
            children.reap();
        }
        let locked = running.as_ref().is_some_and(|c| c.locked);
        let listeners = entry
            .bindings
            .iter()
            .map(|(source, binding)| ConnectorListener {
                source: (!source.is_empty()).then(|| source.clone()),
                port: binding.port,
                callback: Some(format!("/hooks/{}/{}", self.name(), entry.hook)),
                running: running
                    .as_ref()
                    .is_some_and(|c| c.listeners.contains_key(source)),
                received: self
                    .files(entry, source)
                    .join(format!("signed-delivery-{}", binding.since))
                    .is_file(),
            })
            .collect();
        (listeners, locked)
    }

    pub(super) async fn reconcile(&self, daemon: &Arc<Dispatcher>, entry: &Connection) {
        let service = &daemon.connectors;
        let now = super::now_ms();
        let current = || {
            !daemon.is_shutting_down()
                && daemon.is_active_leader()
                && service.permits(entry)
                && service
                    .registry()
                    .is_ok_and(|r| r.get(&entry.id).is_ok_and(|c| c.revision == entry.revision))
        };
        if !service.permits(entry) || daemon.is_shutting_down() || !daemon.is_active_leader() {
            self.stop(entry).await;
            return;
        }
        let (starting, retired) = {
            let mut live = self.children.lock().await;
            let children = live.entry(entry.id.clone()).or_default();
            children.reap();
            if children.revision == entry.revision
                && entry.bindings.len() == children.listeners.len()
                && now.saturating_sub(children.checked_at) < CHECK_INTERVAL_MS
            {
                return;
            }
            if children.revision > entry.revision {
                return;
            }
            let retired = if children.revision != entry.revision {
                Some(std::mem::replace(
                    children,
                    Children {
                        revision: entry.revision,
                        ..Default::default()
                    },
                ))
            } else {
                None
            };
            (Arc::clone(&children.starting), retired)
        };
        let Ok(_starting) = starting.try_lock() else {
            return;
        };
        if let Some(mut previous) = retired {
            previous.stop().await;
        }
        if !current() {
            return;
        }
        let granted = service.read_grant(&entry.secret()).await;
        let owns =
            |c: &Children| c.revision == entry.revision && Arc::ptr_eq(&starting, &c.starting);
        let missing = {
            let mut live = self.children.lock().await;
            let Some(children) = live.get_mut(&entry.id).filter(|c| owns(c)) else {
                return;
            };
            children.locked = granted.is_err();
            children.checked_at = now;
            if children.locked {
                let mut stopped = Children {
                    listeners: std::mem::take(&mut children.listeners),
                    ..Default::default()
                };
                drop(live);
                stopped.stop().await;
                return;
            }
            entry
                .bindings
                .iter()
                .filter(|(key, _)| !children.listeners.contains_key(*key))
                .map(|(source, binding)| (source.clone(), binding.clone()))
                .collect::<Vec<_>>()
        };
        let Ok(grant) = granted else { return };
        if missing.is_empty() || !current() {
            return;
        }
        let Ok(executable) = self.verified().await else {
            self.stop(entry).await;
            tracing::warn!(connector = %self.name(), "Connector verification failed");
            return;
        };
        let mut starts = stream::iter(missing)
            .map(|(source, binding): (String, Binding)| {
                let grant = &grant;
                let file = Arc::clone(&executable);
                async move {
                    let start = async {
                        if !current() {
                            return Err(unavailable());
                        }
                        let purpose = self
                            .listener_purpose(entry, &source)
                            .ok_or_else(unavailable)?;
                        let scoped = if purpose.accepts_work() {
                            self.scoped_access(&file, grant, &source, None).await?
                        } else {
                            None
                        };
                        if !current() {
                            return Err(unavailable());
                        }
                        let launch = self.listen(
                            daemon,
                            entry,
                            &source,
                            &binding,
                            file,
                            (&grant.runtime, scoped, purpose),
                        );
                        timeout(START_TIMEOUT, launch)
                            .await
                            .map_err(|_| unavailable())?
                    };
                    let result = start.await;
                    (source, result)
                }
            })
            .buffer_unordered(START_BATCH);
        while let Some((source, result)) = starts.next().await {
            if !current() {
                return;
            }
            if let Ok(listener) = result {
                let mut live = self.children.lock().await;
                let Some(children) = live.get_mut(&entry.id).filter(|c| owns(c)) else {
                    return;
                };
                children.listeners.insert(source, listener);
            } else {
                tracing::warn!(connector = %self.name(), "Connector listener is unavailable");
            }
        }
    }

    async fn listen(
        &self,
        daemon: &Arc<Dispatcher>,
        entry: &Connection,
        source: &str,
        binding: &Binding,
        program: Arc<tempfile::TempPath>,
        (credentials, scoped, purpose): (&Fields, Option<ScopedAccess>, ListenerPurpose),
    ) -> Result<Listener, ProtocolError> {
        let files = self.files(entry, source);
        private_dir(&files)?;
        let mut random = [0_u8; 32];
        getrandom::fill(&mut random).map_err(|_| unavailable())?;
        let token = const_hex::encode(random);
        let mut auth = AuthContext::remote_principal(entry.id.to_string(), Role::BridgeRelay, None);
        auth.transport = Transport::Connector {
            revision: entry.revision,
            source: (!source.is_empty()).then(|| source.to_owned()),
        };
        let rpc = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| unavailable())?;
        let server = rpc.local_addr().map_err(|_| unavailable())?;
        let address = format!("127.0.0.1:{}", binding.port);
        let mut cmd = self.command(&program, "run");
        cmd.stdout(Stdio::piped());
        cmd.env("YUNTA_SERVER", format!("http://{server}"))
            .env(ListenerPurpose::VARIABLE, purpose.name())
            .env("YUNTA_DATA_DIR", files)
            .env("YUNTA_CONNECTOR_ACCOUNT", &entry.account)
            .env("YUNTA_CONNECTOR_RECEIPT", binding.since.to_string())
            .args([
                "--listen",
                &address,
                "--reader",
                &Self::reader(entry, source),
            ]);
        if !entry.options.is_empty() {
            cmd.env(
                "YUNTA_CONNECTOR_SETTINGS",
                serde_json::to_string(&entry.options).map_err(|_| unavailable())?,
            );
        }
        if !source.is_empty() {
            cmd.env("YUNTA_CONNECTOR_SOURCE", source);
        }
        if let Some(selector) = &self.manifest.binding {
            let value = if self.manifest.per_source {
                entry
                    .policy
                    .sources
                    .iter()
                    .find(|s| s.id == source)
                    .and_then(|s| s.facts.get(&selector.fact))
                    .cloned()
                    .ok_or_else(unavailable)?
            } else {
                let keys = entry
                    .policy
                    .sources
                    .iter()
                    .filter(|s| entry.policy.routes.contains_key(&s.id))
                    .map(|s| s.facts.get(&selector.fact).ok_or_else(unavailable))
                    .collect::<Result<Vec<_>, _>>()?;
                serde_json::to_string(&keys).map_err(|_| unavailable())?
            };
            cmd.env(&selector.variable, value);
        }
        if let Ok(url) = std::env::var("YUNTA_PUBLIC_URL") {
            cmd.env("YUNTA_PUBLIC_URL", url);
        }
        let router = relay(daemon, auth, format!("Bearer {token}"));
        let mut fields = credentials.clone();
        if !purpose.accepts_work() {
            fields.remove(&self.manifest.access_key);
        } else if let Some(access) = &scoped {
            fields.insert(self.manifest.access_key.clone(), access.token.to_string());
        }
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
        Ok(Listener {
            child,
            _rpc,
            _program: program,
            scoped,
        })
    }
}

/// Allow large installations to return a full list without trusting unlimited output.
const MAX_DISCOVERY: u64 = 32 * 1024 * 1024;

pub(super) async fn capture(
    mut command: Command,
    input: &impl serde::Serialize,
    limit: u64,
) -> Result<Zeroizing<Vec<u8>>, ProtocolError> {
    command.stdout(Stdio::piped());
    timeout(DISCOVERY_TIMEOUT, async {
        let mut child = start(command, input).await?;
        drop(child.stdin.take());
        let mut bytes = Zeroizing::new(Vec::new());
        child
            .stdout
            .take()
            .ok_or_else(unavailable)?
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| unavailable())?;
        if bytes.len() as u64 > limit || !child.wait().await.map_err(|_| unavailable())?.success() {
            return Err(unavailable());
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| unavailable())?
}

async fn start(
    mut cmd: Command,
    credentials: &impl serde::Serialize,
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
