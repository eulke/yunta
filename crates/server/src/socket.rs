//! Local Unix domain socket JSON-RPC 2.0 daemon (`0600` socket permissions)
//! with exclusive kernel lock ownership (`<socket>.lock`), socket-inode
//! watchdog, optional idle-exit shutdown, safe inode-checked socket cleanup,
//! and bidirectional push notifications for subscribed topics (`runs`,
//! `run:<id>`, `run:<id>/voice`, `decisions`, and platform topics).

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use yunta_domain::event::Surface;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{InitializeParams, SubscribeParams};
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcId, RpcResponse, MAX_RPC_FRAME_BYTES};

use crate::dispatch::{Dispatcher, LocalProjectContext};
use crate::maintenance::DaemonService;
#[cfg(unix)]
use crate::requests::{changes_its_connection, Requests};

/// Default interval between socket-inode liveness checks (5 seconds detects deleted temp dirs promptly without overhead).
pub const DEFAULT_WATCHDOG_INTERVAL: Duration = Duration::from_secs(5);

/// Minimum polling interval for idle-exit evaluation (25 ms prevents busy-spinning in short test windows).
const MIN_IDLE_POLL_MS: u64 = 25;

/// Maximum polling interval for idle-exit evaluation (1000 ms bounds shutdown latency within 1 second).
const MAX_IDLE_POLL_MS: u64 = 1_000;

/// Divisor deriving the idle-exit polling cadence from the configured idle window (4 checks per window).
const IDLE_POLL_WINDOW_DIVISOR: u32 = 4;

/// Maximum poll iterations waiting for in-flight RPC responses to flush on graceful stop (20 * 10ms = 200ms).
const STOP_DRAIN_ATTEMPTS: usize = 20;

/// Milliseconds between active-client drain checks during graceful daemon shutdown.
const STOP_DRAIN_POLL_MS: u64 = 10;

/// 250 ms between two looks at whether a client that says nothing more is gone: who closes their
/// terminal and starts a newer one finds the daemon free, and a look costs one system call.
#[cfg(unix)]
const LOOKS_FOR_CLIENT_EVERY: Duration = Duration::from_millis(250);

/// Maximum retry attempts when `<socket>.lock` encounters transient client shared-lock probe contention (`8 * 5 ms = 40 ms`).
#[cfg(unix)]
const LOCK_ACQUIRE_RETRY_ATTEMPTS: usize = 8;

/// Milliseconds slept between transient `<socket>.lock` acquisition retries so descheduled probers can release the shared lock.
#[cfg(unix)]
const LOCK_ACQUIRE_RETRY_MS: u64 = 5;

/// Metadata recorded inside `<socket>.lock` while a local daemon holds the exclusive kernel lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonLockMetadata {
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_fingerprint: Option<String>,
    pub started_at_ms: i64,
}

impl DaemonLockMetadata {
    /// Captures lock metadata for the current process with optional build identity, exe path, and exe fingerprint.
    #[must_use]
    pub fn current(
        build_id: Option<String>,
        exe_path: Option<String>,
        exe_fingerprint: Option<String>,
    ) -> Self {
        let started_at_ms = jiff::Timestamp::now().as_millisecond();
        Self {
            pid: std::process::id(),
            build_id,
            exe_path,
            exe_fingerprint,
            started_at_ms,
        }
    }
}

/// Typed error returned when acquiring a local daemon's exclusive kernel lock fails.
#[derive(Debug)]
pub enum DaemonBindError {
    /// Another live daemon process already owns `<socket>.lock`.
    AlreadyRunning(Option<DaemonLockMetadata>),
    /// Underlying filesystem or socket I/O error.
    Io(std::io::Error),
}

impl fmt::Display for DaemonBindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning(Some(meta)) => {
                write!(f, "daemon already running (pid {})", meta.pid)
            }
            Self::AlreadyRunning(None) => write!(f, "daemon already running"),
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for DaemonBindError {}

impl From<std::io::Error> for DaemonBindError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Exclusive kernel file lock (`<socket>.lock`, mode `0600`) held for the entire lifetime
/// of a local daemon process. The kernel releases the lock automatically on exit or `SIGKILL`.
pub struct DaemonLock {
    _file: std::fs::File,
}

impl DaemonLock {
    /// Derives `<socket>.lock` beside `socket_path`.
    #[must_use]
    pub fn lock_path_for(socket_path: &Path) -> PathBuf {
        let mut os = socket_path.as_os_str().to_os_string();
        os.push(".lock");
        PathBuf::from(os)
    }

    /// Acquires a non-blocking exclusive kernel lock on `<socket>.lock` BEFORE touching
    /// the socket file or opening SQLite, writing `meta` only after lock ownership is guaranteed.
    #[cfg(unix)]
    pub fn try_acquire(
        socket_path: &Path,
        meta: &DaemonLockMetadata,
    ) -> Result<Self, DaemonBindError> {
        use std::fs::OpenOptions;
        use std::io::{Read, Seek, SeekFrom, Write};
        use std::os::unix::fs::OpenOptionsExt;

        let lock_path = Self::lock_path_for(socket_path);
        if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }

        // Open WITHOUT truncating so a live lock holder's metadata is never wiped on contention.
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&lock_path)?;

        for attempt in 0..LOCK_ACQUIRE_RETRY_ATTEMPTS {
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    // Distinguish a live daemon holding an exclusive lock (`try_lock_shared` also
                    // blocks) from a brief client `is_local_daemon_lock_held` probe holding a
                    // shared lock (`try_lock_shared` succeeds). Fail immediately against a live
                    // daemon so a losing contender never sleeps past a quick stop/SIGTERM and
                    // resurrects a replacement daemon.
                    let only_shared_prober = match file.try_lock_shared() {
                        Ok(()) => {
                            // best-effort: release our probe lock before retrying exclusive.
                            let _ = file.unlock();
                            true
                        }
                        Err(std::fs::TryLockError::WouldBlock) => false,
                        Err(std::fs::TryLockError::Error(err)) => {
                            return Err(DaemonBindError::Io(err));
                        }
                    };
                    if only_shared_prober && attempt + 1 < LOCK_ACQUIRE_RETRY_ATTEMPTS {
                        // Sync daemon startup retry before the async accept loop starts; brief sleep
                        // prevents false `AlreadyRunning` if a client probe thread is descheduled.
                        #[allow(clippy::disallowed_methods)]
                        std::thread::sleep(Duration::from_millis(LOCK_ACQUIRE_RETRY_MS));
                        continue;
                    }
                    let mut raw = String::new();
                    // best-effort: read existing holder metadata for diagnostics.
                    let _ = file.read_to_string(&mut raw);
                    let holder = serde_json::from_str::<DaemonLockMetadata>(raw.trim()).ok();
                    return Err(DaemonBindError::AlreadyRunning(holder));
                }
                Err(std::fs::TryLockError::Error(err)) => return Err(DaemonBindError::Io(err)),
            }
        }

        // Enforce `0600` even if the lock file already existed with looser permissions.
        // best-effort: tighten existing lock file permissions.
        let _ = file.set_permissions(socket_mode_0600());
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        let payload = serde_json::to_string_pretty(meta).unwrap_or_default();
        file.write_all(payload.as_bytes())?;
        file.write_all(b"\n")?;
        // best-effort: flush lock metadata for immediate diagnostic visibility.
        let _ = file.sync_data();

        Ok(Self { _file: file })
    }

    /// Probes whether another process currently holds `<socket>.lock` without blocking.
    #[cfg(unix)]
    #[must_use]
    pub fn is_locked(socket_path: &Path) -> bool {
        use std::fs::OpenOptions;

        let lock_path = Self::lock_path_for(socket_path);
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
            return false;
        };
        matches!(
            file.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        )
    }

    /// Reads the last persisted lock metadata from `<socket>.lock`, if readable.
    #[must_use]
    pub fn read_metadata(socket_path: &Path) -> Option<DaemonLockMetadata> {
        let raw = std::fs::read_to_string(Self::lock_path_for(socket_path)).ok()?;
        serde_json::from_str(raw.trim()).ok()
    }
}

impl Drop for DaemonLock {
    fn drop(&mut self) {
        // Explicitly unlock the open file description before closing the descriptor so a
        // concurrently forked child awaiting `exec` cannot keep the lock held.
        // best-effort: release kernel advisory lock immediately on drop.
        let _ = self._file.unlock();
    }
}

/// Runtime lifecycle options for [`LocalDaemon`].
#[derive(Debug, Clone, Copy)]
pub struct LocalDaemonOptions {
    /// Cadence for checking that the bound socket path still points to this daemon's `(dev, ino)`.
    pub watchdog_interval: Duration,
    /// Optional continuous idle window after which an auto-started daemon exits cleanly.
    pub idle_exit: Option<Duration>,
}

impl Default for LocalDaemonOptions {
    fn default() -> Self {
        Self {
            watchdog_interval: DEFAULT_WATCHDOG_INTERVAL,
            idle_exit: None,
        }
    }
}

/// Running local Unix-socket daemon handle.
pub struct LocalDaemon {
    socket_path: PathBuf,
    #[cfg(unix)]
    bound_inode: (u64, u64),
    service: Arc<DaemonService>,
    task: Option<tokio::task::JoinHandle<()>>,
    /// Database exclusive lock released strictly BEFORE `_lock` (`<socket>.lock`) on shutdown.
    #[cfg(unix)]
    _db_lock: Option<yunta_store::lock::DatabaseFileLock>,
    _lock: Option<DaemonLock>,
    stopped: bool,
}

impl LocalDaemon {
    /// Acquires `<socket>.lock` exclusively, binds `socket_path` with mode `0600`, and starts serving.
    #[cfg(unix)]
    pub async fn bind(
        socket_path: PathBuf,
        dispatcher: Arc<Dispatcher>,
    ) -> Result<Self, std::io::Error> {
        Self::bind_with_options(socket_path, dispatcher, LocalDaemonOptions::default()).await
    }

    /// Acquires `<socket>.lock` exclusively and binds `socket_path` with custom lifecycle [`LocalDaemonOptions`].
    #[cfg(unix)]
    pub async fn bind_with_options(
        socket_path: PathBuf,
        dispatcher: Arc<Dispatcher>,
        options: LocalDaemonOptions,
    ) -> Result<Self, std::io::Error> {
        let service = DaemonService::ready(dispatcher);
        Self::bind_with_service(socket_path, service, options).await
    }

    /// Acquires `<socket>.lock` exclusively and binds `socket_path` around an outer [`DaemonService`].
    #[cfg(unix)]
    pub async fn bind_with_service(
        socket_path: PathBuf,
        service: Arc<DaemonService>,
        options: LocalDaemonOptions,
    ) -> Result<Self, std::io::Error> {
        let meta = DaemonLockMetadata::current(
            service.build_id(),
            service.exe_path(),
            service.exe_fingerprint(),
        );
        let lock = DaemonLock::try_acquire(&socket_path, &meta).map_err(|err| match err {
            DaemonBindError::AlreadyRunning(holder) => {
                let detail = holder.map_or_else(
                    || "daemon already running".to_string(),
                    |m| format!("daemon already running (pid {})", m.pid),
                );
                std::io::Error::new(std::io::ErrorKind::AddrInUse, detail)
            }
            DaemonBindError::Io(io_err) => io_err,
        })?;
        Self::bind_with_service_and_locks(socket_path, lock, None, service, options).await
    }

    /// Binds `socket_path` using a pre-acquired exclusive [`DaemonLock`], starts the accept loop,
    /// socket-inode watchdog, and optional idle-exit monitor.
    #[cfg(unix)]
    pub async fn bind_with_lock(
        socket_path: PathBuf,
        lock: DaemonLock,
        dispatcher: Arc<Dispatcher>,
        options: LocalDaemonOptions,
    ) -> Result<Self, std::io::Error> {
        Self::bind_with_service_and_locks(
            socket_path,
            lock,
            None,
            DaemonService::ready(dispatcher),
            options,
        )
        .await
    }

    /// Binds `socket_path` using pre-acquired [`DaemonLock`] and optional [`yunta_store::lock::DatabaseFileLock`]
    /// around an outer [`DaemonService`] (Ready or Maintenance Mode).
    #[cfg(unix)]
    pub async fn bind_with_service_and_locks(
        socket_path: PathBuf,
        lock: DaemonLock,
        db_lock: Option<yunta_store::lock::DatabaseFileLock>,
        service: Arc<DaemonService>,
        options: LocalDaemonOptions,
    ) -> Result<Self, std::io::Error> {
        use futures_util::StreamExt;
        use std::os::unix::fs::MetadataExt;
        use tokio::sync::broadcast;
        use tokio_util::codec::{FramedRead, LinesCodec, LinesCodecError};

        if let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await?;
        }
        // Safe to remove a stale socket because we exclusively hold `<socket>.lock`.
        if tokio::fs::symlink_metadata(&socket_path).await.is_ok() {
            tokio::fs::remove_file(&socket_path).await?;
        }
        let listener = bind_unix_listener_atomic_0600(&socket_path).await?;
        let bound_meta = tokio::fs::symlink_metadata(&socket_path).await?;
        let bound_inode = (bound_meta.dev(), bound_meta.ino());

        let svc = Arc::clone(&service);
        let mut shutdown_rx = svc.subscribe_shutdown();
        let sock_clone = socket_path.clone();
        let watchdog_period = if options.watchdog_interval.is_zero() {
            DEFAULT_WATCHDOG_INTERVAL
        } else {
            options.watchdog_interval
        };
        let idle_window = options.idle_exit.filter(|d| !d.is_zero());

        let task = tokio::spawn(async move {
            let mut watchdog = tokio::time::interval(watchdog_period);
            watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip the immediate zero-delay first tick.
            watchdog.tick().await;

            let idle_poll_period = idle_window.map_or(Duration::from_secs(3600), |win| {
                let quarter_ms = u64::try_from(
                    win.checked_div(IDLE_POLL_WINDOW_DIVISOR)
                        .unwrap_or(Duration::from_millis(MIN_IDLE_POLL_MS))
                        .as_millis(),
                )
                .unwrap_or(MAX_IDLE_POLL_MS);
                Duration::from_millis(quarter_ms.clamp(MIN_IDLE_POLL_MS, MAX_IDLE_POLL_MS))
            });
            let mut idle_tick = tokio::time::interval(idle_poll_period);
            idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            idle_tick.tick().await;
            let mut idle_since: Option<Instant> = idle_window.map(|_| Instant::now());
            let mut last_requests_total = svc.requests_total();

            loop {
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    _ = watchdog.tick() => {
                        let still_owned = tokio::fs::symlink_metadata(&sock_clone)
                            .await
                            .is_ok_and(|m| (m.dev(), m.ino()) == bound_inode);
                        if !still_owned {
                            svc.append_log("socket path missing or replaced; initiating graceful shutdown");
                            svc.request_shutdown();
                            break;
                        }
                    }
                    _ = idle_tick.tick(), if idle_window.is_some() => {
                        let reqs_now = svc.requests_total();
                        let saw_rpc = reqs_now != last_requests_total;
                        last_requests_total = reqs_now;

                        let is_idle = !saw_rpc
                            && svc.active_clients() == 0
                            && svc.requests().is_empty()
                            && svc.live_running_count() == 0
                            && !svc.has_active_schedules()
                            && !svc.has_active_web_sessions();
                        if is_idle {
                            let since = *idle_since.get_or_insert_with(Instant::now);
                            if let Some(window) = idle_window {
                                if since.elapsed() >= window {
                                    svc.append_log("idle-exit window elapsed with zero active runs, clients, or schedules; shutting down");
                                    svc.request_shutdown();
                                    break;
                                }
                            }
                        } else {
                            idle_since = None;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break; };
                        let svc_conn = Arc::clone(&svc);
                        let client_guard = svc_conn.track_client();
                        idle_since = None;
                        tokio::spawn(async move {
                            let _client_guard = client_guard;
                            let mut conn_shutdown = svc_conn.subscribe_shutdown();
                            let (read_half, mut write_half) = stream.into_split();
                            let mut lines = FramedRead::new(
                                read_half,
                                LinesCodec::new_with_max_length(MAX_RPC_FRAME_BYTES),
                            );
                            let mut notif_rx = svc_conn.subscribe_notifications();
                            let mut voice_rx = svc_conn.subscribe_voice();
                            let mut subscribed: HashSet<String> = HashSet::new();
                            let mut surface = Surface::Cli;
                            let mut local_project_ctx: Option<LocalProjectContext> = None;
                            let mut requests = Requests::among(svc_conn.requests());

                            loop {
                                if svc_conn.is_shutting_down() {
                                    break;
                                }
                                tokio::select! {
                                    biased;
                                    _ = conn_shutdown.recv() => break,
                                    Some(answer) = requests.next_answer() => {
                                        if write_json_line(&mut write_half, &answer).await.is_err() {
                                            return;
                                        }
                                    }
                                    maybe_line = lines.next(), if requests.has_room() => {
                                        let line = match maybe_line {
                                            Some(Ok(line)) => line,
                                            Some(Err(LinesCodecError::MaxLineLengthExceeded)) => {
                                                let err_resp = RpcResponse::err(
                                                    RpcId::Null,
                                                    ProtocolError::invalid(
                                                        "frame_too_large",
                                                        "reduce JSON-RPC payload below 16 MiB",
                                                    ),
                                                );
                                                // best-effort: report oversized frame error before closing.
                                                let _ = write_json_line(&mut write_half, &err_resp).await;
                                                break;
                                            }
                                            Some(Err(_)) | None => break,
                                        };
                                        let trimmed = line.trim();
                                        if trimmed.is_empty() {
                                            continue;
                                        }
                                        let mut post_subscribe: Option<SubscribeParams> = None;
                                        let resp = match parse_frame(trimmed.as_bytes()) {
                                            Ok(RpcFrame::Request(req))
                                                if !changes_its_connection(&req.method) =>
                                            {
                                                let service = Arc::clone(&svc_conn);
                                                let project = local_project_ctx.clone();
                                                requests.start(req, move |req| async move {
                                                    service
                                                        .handle_local_with_project_root(
                                                            req,
                                                            surface,
                                                            project.as_ref(),
                                                        )
                                                        .await
                                                });
                                                continue;
                                            }
                                            Ok(RpcFrame::Request(req)) => {
                                                let pending_init = (req.method == "initialize")
                                                    .then(|| {
                                                        serde_json::from_value::<InitializeParams>(
                                                            req.params.clone(),
                                                        )
                                                        .ok()
                                                    })
                                                    .flatten();
                                                let pending_sub = (req.method == "subscribe")
                                                    .then(|| {
                                                        serde_json::from_value::<SubscribeParams>(
                                                            req.params.clone(),
                                                        )
                                                        .ok()
                                                    })
                                                    .flatten();
                                                let pending_unsub = (req.method == "unsubscribe")
                                                    .then(|| {
                                                        serde_json::from_value::<SubscribeParams>(
                                                            req.params.clone(),
                                                        )
                                                        .ok()
                                                    })
                                                    .flatten();
                                                let call_surface = pending_init
                                                    .as_ref()
                                                    .map_or(surface, |init| init.surface);
                                                let mut resp = svc_conn
                                                    .handle_local_with_project_root(
                                                        req,
                                                        call_surface,
                                                        local_project_ctx.as_ref(),
                                                    )
                                                    .await;
                                                if resp.error.is_none() {
                                                    if let Some(init) = pending_init {
                                                        match init.project_root.as_deref() {
                                                            Some(raw) => {
                                                                match svc_conn
                                                                    .validate_local_project_root(
                                                                        raw,
                                                                    ) {
                                                                    Ok(ctx) => {
                                                                        surface = init.surface;
                                                                        local_project_ctx =
                                                                            Some(ctx);
                                                                    }
                                                                    Err(err) => {
                                                                        resp = RpcResponse::err(
                                                                            resp.id, err,
                                                                        );
                                                                    }
                                                                }
                                                            }
                                                            None => {
                                                                surface = init.surface;
                                                                local_project_ctx = None;
                                                            }
                                                        }
                                                    }
                                                    if resp.error.is_none() {
                                                        if let Some(sub) = pending_sub {
                                                            subscribed.insert(sub.topic.clone());
                                                            post_subscribe = Some(sub);
                                                        }
                                                        if let Some(unsub) = pending_unsub {
                                                            subscribed.remove(&unsub.topic);
                                                        }
                                                    }
                                                }
                                                resp
                                            }
                                            Ok(_) => continue,
                                            Err(err) => RpcResponse::err(RpcId::Null, err),
                                        };
                                        if write_json_line(&mut write_half, &resp).await.is_err() {
                                            return;
                                        }
                                        if let Some(sub) = post_subscribe {
                                            let local_auth = crate::auth::AuthContext::local_admin(
                                                "local".to_string(),
                                            );
                                            let initial_frames = svc_conn
                                                .build_initial_subscription_frames(&local_auth, &sub);
                                            for notif in initial_frames {
                                                if write_json_line(&mut write_half, &notif).await.is_err() {
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                    pushed = notif_rx.recv() => {
                                        match pushed {
                                            Ok(notif) => {
                                                let local_auth = crate::auth::AuthContext::local_admin(
                                                    "local".to_string(),
                                                );
                                                if let Some(filtered) = svc_conn
                                                    .filter_notification_for_auth(
                                                        &local_auth,
                                                        &subscribed,
                                                        notif,
                                                    )
                                                {
                                                    if write_json_line(&mut write_half, &filtered).await.is_err() {
                                                        return;
                                                    }
                                                }
                                            }
                                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                                if !subscribed.is_empty() {
                                                    let resync = yunta_protocol::views::SubscriptionEvent::ResyncRequired {
                                                        topic: "*".to_string(),
                                                        reason: "broadcast_lagged".to_string(),
                                                    }
                                                    .into_notification();
                                                    if write_json_line(&mut write_half, &resync).await.is_err() {
                                                        return;
                                                    }
                                                }
                                            }
                                            Err(broadcast::error::RecvError::Closed) => break,
                                        }
                                    }
                                    voice_pushed = voice_rx.recv() => {
                                        match voice_pushed {
                                            Ok(notif) => {
                                                let local_auth = crate::auth::AuthContext::local_admin(
                                                    "local".to_string(),
                                                );
                                                if let Some(filtered) = svc_conn
                                                    .filter_notification_for_auth(
                                                        &local_auth,
                                                        &subscribed,
                                                        notif,
                                                    )
                                                {
                                                    if write_json_line(&mut write_half, &filtered).await.is_err() {
                                                        return;
                                                    }
                                                }
                                            }
                                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                                if subscribed.iter().any(|topic| topic.ends_with("/voice")) {
                                                    let resync = crate::dispatch::voice_resync();
                                                    if write_json_line(&mut write_half, &resync).await.is_err() {
                                                        return;
                                                    }
                                                }
                                            }
                                            Err(broadcast::error::RecvError::Closed) => break,
                                        }
                                    }
                                }
                            }
                            // Nothing more is read or told. What was asked is still answered, to a
                            // client that stopped writing or before a daemon that stops is gone,
                            // and until then this client counts as connected.
                            let mut looks = tokio::time::interval(LOOKS_FOR_CLIENT_EVERY);
                            loop {
                                tokio::select! {
                                    biased;
                                    answer = requests.next_answer() => {
                                        let Some(answer) = answer else {
                                            return;
                                        };
                                        if write_json_line(&mut write_half, &answer).await.is_err() {
                                            return;
                                        }
                                    }
                                    _ = looks.tick() => {
                                        if hung_up(&write_half) {
                                            return;
                                        }
                                    }
                                }
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            socket_path,
            bound_inode,
            service,
            task: Some(task),
            _db_lock: db_lock,
            _lock: Some(lock),
            stopped: false,
        })
    }

    /// Returns the bound Unix socket path.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Returns the outer [`DaemonService`] router.
    pub fn service(&self) -> &Arc<DaemonService> {
        &self.service
    }

    /// Returns the active Ready [`Dispatcher`], or `None` while in Maintenance Mode.
    pub fn ready_dispatcher(&self) -> Option<Arc<Dispatcher>> {
        self.service.ready_dispatcher()
    }

    /// Stops the daemon accept loop, safely removes its Unix socket if still owned, lets go of
    /// the runs, answers what it was asked, flushes SQLite WAL, releases `yunta.db.lock`, and
    /// releases `<socket>.lock` strictly last.
    ///
    /// Cancellation-safe: `self.stopped` flips to `true` only after socket unlink and storage
    /// flush complete, so dropping a cancelled `stop()` task still cleans up via `Drop`.
    pub async fn stop(mut self) {
        if self.stopped {
            return;
        }
        self.service.request_shutdown();
        if let Some(h) = self.task.take() {
            h.abort();
            // best-effort: wait for accept loop task cancellation before cleaning up.
            let _ = h.await;
        }
        // Whoever asked for this hears that it is done.
        self.clients_leave().await;
        #[cfg(unix)]
        remove_socket_if_owned(&self.socket_path, self.bound_inode);
        self.service.shutdown_and_flush_async().await;
        // And whoever asked for something that ended only now hears how.
        self.clients_leave().await;
        self.stopped = true;
        // Release database exclusive lock strictly BEFORE `<socket>.lock` so any
        // immediate handoff respawn waiting on `<socket>.lock` sees `yunta.db.lock` free.
        #[cfg(unix)]
        drop(self._db_lock.take());
        drop(self._lock.take());
    }

    /// Waits a moment for the clients of a daemon that stops to read their last answers and go.
    async fn clients_leave(&self) {
        for _ in 0..STOP_DRAIN_ATTEMPTS {
            if self.service.active_clients() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(STOP_DRAIN_POLL_MS)).await;
        }
    }
}

impl Drop for LocalDaemon {
    fn drop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.service.request_shutdown();
        if let Some(h) = self.task.take() {
            h.abort();
        }
        #[cfg(unix)]
        remove_socket_if_owned(&self.socket_path, self.bound_inode);
        self.service.flush_sync();
        // Release database lock strictly BEFORE `<socket>.lock`.
        #[cfg(unix)]
        drop(self._db_lock.take());
        drop(self._lock.take());
    }
}

/// Unlinks `socket_path` ONLY when its filesystem `(dev, ino)` still matches this daemon's
/// bound socket inode, preventing a dying daemon from unlinking a newer daemon's socket.
#[cfg(unix)]
fn remove_socket_if_owned(socket_path: &Path, bound_inode: (u64, u64)) {
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = std::fs::symlink_metadata(socket_path) {
        if (meta.dev(), meta.ino()) == bound_inode {
            // best-effort: remove owned Unix socket file on shutdown.
            let _ = std::fs::remove_file(socket_path);
        }
    }
}

/// Whether nobody is left at the other end of a connection. A client that only stopped writing is
/// still there and waits for its answers.
#[cfg(unix)]
fn hung_up(client: &tokio::net::unix::OwnedWriteHalf) -> bool {
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    use std::os::fd::AsFd;

    let stream: &tokio::net::UnixStream = client.as_ref();
    let mut end = PollFd::new(stream.as_fd(), PollFlags::POLLOUT);
    poll(std::slice::from_mut(&mut end), PollTimeout::ZERO).is_ok()
        && end
            .revents()
            .is_some_and(|said| said.contains(PollFlags::POLLHUP))
}

#[cfg(unix)]
async fn write_json_line<W, T>(writer: &mut W, value: &T) -> Result<(), std::io::Error>
where
    W: tokio::io::AsyncWrite + Unpin,
    T: serde::Serialize,
{
    use tokio::io::AsyncWriteExt;
    let mut out = serde_json::to_string(value).unwrap_or_default();
    out.push('\n');
    writer.write_all(out.as_bytes()).await?;
    writer.flush().await
}

#[cfg(unix)]
fn socket_mode_0600() -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt;
    std::fs::Permissions::from_mode(0o600)
}

/// Binds a Unix domain socket at `socket_path` without exposing a pre-`chmod` permission
/// window by binding inside a private `0700` staging directory, setting `0600`, and
/// atomically renaming the bound socket inode into `socket_path`.
#[cfg(unix)]
async fn bind_unix_listener_atomic_0600(
    socket_path: &Path,
) -> Result<tokio::net::UnixListener, std::io::Error> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::net::UnixListener;

    /// Conservative Unix domain socket path byte cap below macOS `sun_path` limit (104 bytes).
    const MAX_STAGED_SUN_PATH_BYTES: usize = 96;
    static STAGE_NONCE: AtomicU64 = AtomicU64::new(1);

    let parent = socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let nonce = STAGE_NONCE.fetch_add(1, Ordering::Relaxed);
    let stage_dir = parent.join(format!(".ys-{}-{nonce:x}", std::process::id()));
    let stage_sock = stage_dir.join("s");

    if stage_sock.as_os_str().len() <= MAX_STAGED_SUN_PATH_BYTES {
        let mut dir_builder = tokio::fs::DirBuilder::new();
        dir_builder.mode(0o700);
        dir_builder.create(&stage_dir).await?;
        match UnixListener::bind(&stage_sock) {
            Ok(listener) => {
                if let Err(err) = tokio::fs::set_permissions(&stage_sock, socket_mode_0600()).await
                {
                    // best-effort: clean up private staging socket on chmod error.
                    let _ = tokio::fs::remove_file(&stage_sock).await;
                    // best-effort: clean up private staging directory on chmod error.
                    let _ = tokio::fs::remove_dir(&stage_dir).await;
                    return Err(err);
                }
                let rename_res = tokio::fs::rename(&stage_sock, socket_path).await;
                if rename_res.is_err() {
                    // best-effort: unlink staged socket before removing staging directory.
                    let _ = tokio::fs::remove_file(&stage_sock).await;
                }
                // best-effort: remove private staging directory after atomic rename or error.
                let _ = tokio::fs::remove_dir(&stage_dir).await;
                rename_res?;
                return Ok(listener);
            }
            Err(err) => {
                // best-effort: remove unused staging directory after bind error.
                let _ = tokio::fs::remove_dir(&stage_dir).await;
                return Err(err);
            }
        }
    }

    let listener = UnixListener::bind(socket_path)?;
    tokio::fs::set_permissions(socket_path, socket_mode_0600()).await?;
    Ok(listener)
}
