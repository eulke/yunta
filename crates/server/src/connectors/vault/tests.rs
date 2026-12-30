//! A private CLI forwards requests to a per-test in-memory store. No test uses a vendor
//! account, a desktop password database or environment changes shared with other tests.

#![allow(clippy::unwrap_used)]

mod live;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt as _};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixListener;
use tokio_util::task::AbortOnDropHandle;

use super::*;

const FIRST: &str = "0123456789abcdef0123456789abcdef";
const NEXT: &str = "fedcba9876543210fedcba9876543210";
const GRANT: &[u8] = br#"{"refresh":"fixture-marker","signing":"one\ntwo"}"#;

type Items = Arc<Mutex<BTreeMap<String, Secret>>>;

struct Fixture {
    _server: AbortOnDropHandle<()>,
    root: TempDir,
    items: Items,
}

fn write(path: &Path, data: impl AsRef<[u8]>, mode: u32) {
    fs::write(path, data).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

impl Fixture {
    fn new() -> Self {
        // A system temp path can exceed the macOS Unix socket path limit.
        let root = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        write(
            &root.path().join("vendor"),
            include_str!("fixture.py"),
            0o700,
        );
        let socket = UnixListener::bind(root.path().join("vendor.sock")).unwrap();
        let items = Items::default();
        let store = Arc::clone(&items);
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = socket.accept().await.unwrap();
                let mut request = Zeroizing::new(Vec::new());
                stream.read_to_end(&mut request).await.unwrap();
                let mut lines = request.splitn(3, |byte| *byte == b'\n');
                let op = lines.next().unwrap();
                let key = std::str::from_utf8(lines.next().unwrap()).unwrap();
                let body = lines.next().unwrap();
                let reply = {
                    let mut store = store.lock().unwrap();
                    match op {
                        b"get" => store.get(key).cloned(),
                        b"put" => {
                            assert!(!body.is_empty());
                            assert!(store
                                .insert(key.into(), Zeroizing::new(body.to_vec()))
                                .is_none());
                            Some(Zeroizing::new(b"ok".to_vec()))
                        }
                        b"delete" => store.remove(key).map(|_| Zeroizing::new(b"ok".to_vec())),
                        _ => None,
                    }
                };
                if let Some(value) = reply {
                    stream.write_all(&value).await.unwrap();
                }
            }
        });
        Self {
            _server: AbortOnDropHandle::new(task),
            root,
            items,
        }
    }

    fn backend(&self, kind: &str) -> Value {
        let root = self.root.path();
        let program = root.join("vendor");
        if kind == "keychain" {
            return json!({"kind":kind});
        }
        if kind == "secret_service" {
            return json!({"kind":kind, "executable":program});
        }
        let home = root.join(kind);
        super::super::storage::private_dir(&home).unwrap();
        let mut config = json!({"kind":kind, "executable":program, "home":home});
        let key = "arn:aws:kms:us-west-2:123456789012:key/11111111-1111-1111-1111-111111111111";
        let role = "arn:aws:iam::123456789012:role/yunta";
        let fields = match kind {
            "vault" => json!({"mount":"private", "address":"https://vault.invalid"}),
            "aws_secrets_manager" => json!({"region":"us-west-2", "key_id":key,"role_arn":role}),
            "azure_key_vault" => json!({"subscription":"private", "vault":"private"}),
            "google_secret_manager" => json!({"project":"private"}),
            _ => {
                let dir = root.join("envelopes");
                super::super::storage::private_dir(&dir).unwrap();
                json!({"region":"us-west-2", "key_id":key,"role_arn":role, "directory":dir})
            }
        };
        config
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        config
    }

    fn config(&self, value: Value) -> Vault {
        let file = self.root.path().join("config");
        write(&file, serde_json::to_vec(&value).unwrap(), 0o600);
        self.reopen()
    }

    fn reopen(&self) -> Vault {
        Vault::configured(
            &self.root.path().join("data"),
            Some(&self.root.path().join("config")),
        )
    }

    fn standalone(&self, kind: &str) -> Vault {
        self.config(json!({"deployment":"fixture", "standalone": self.backend(kind)}))
    }
}

async fn lifecycle(kind: &str, label: &str) {
    let fixture = Fixture::new();
    let vault = fixture.standalone(kind);
    assert_eq!(vault.label(None), label);
    assert_eq!(vault.label(Some("other")), "Unavailable");
    let staged = vault.reference(None, "yc-example", FIRST).unwrap();
    let saved = vault.put(None, "yc-example", FIRST, GRANT).await.unwrap();
    assert!(saved == staged);
    let encoded = serde_json::to_string(&saved).unwrap();
    assert!(!encoded.contains("fixture-marker"));
    let restored: Reference = serde_json::from_str(&encoded).unwrap();
    let vault = fixture.reopen();
    assert_eq!(
        &*vault.read(None, "yc-example", &restored).await.unwrap(),
        GRANT
    );
    assert!(vault.put(None, "yc-example", FIRST, GRANT).await.unwrap() == restored);
    let conflict = vault
        .put(None, "yc-example", FIRST, b"different")
        .await
        .err()
        .unwrap();
    assert_eq!(conflict.code, ErrorCode::Conflict);
    vault.retire(None, "yc-example", &saved).await.unwrap();
    vault.retire(None, "yc-example", &saved).await.unwrap();
    let missing = vault.read(None, "yc-example", &saved).await.unwrap_err();
    assert_eq!(missing.rule.as_deref(), Some(MISSING));
    assert!(fixture.items.lock().unwrap().is_empty());
}

#[tokio::test]
async fn every_workload_store_round_trips_and_retires_a_generation_after_restart() {
    for (kind, label) in [
        ("vault", "HashiCorp Vault"),
        ("aws_secrets_manager", "AWS Secrets Manager"),
        ("azure_key_vault", "Azure Key Vault"),
        ("google_secret_manager", "Google Secret Manager"),
        ("aws_kms", "AWS KMS"),
    ] {
        lifecycle(kind, label).await;
    }
}

#[tokio::test]
async fn desktop_stores_support_large_private_keys_without_cleartext_files() {
    for (kind, label) in [
        ("secret_service", "Linux Secret Service"),
        #[cfg(target_os = "macos")]
        ("keychain", "macOS Keychain"),
    ] {
        lifecycle(kind, label).await;
        let fixture = Fixture::new();
        let vault = fixture.standalone(kind);
        let value = GRANT.repeat(1024);
        let saved = vault.put(None, "github", FIRST, &value).await.unwrap();
        let file = fixture
            .root
            .path()
            .join("data/connector-secrets")
            .join(&saved.binding);
        let data = fs::read_to_string(&file).unwrap();
        assert!(!data.contains("fixture-marker"));
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o077, 0);
        assert_eq!(
            *fixture.reopen().read(None, "github", &saved).await.unwrap(),
            value
        );
        fs::remove_file(&file).unwrap();
        assert!(vault.put(None, "github", FIRST, &value).await.unwrap() == saved);
        vault.retire(None, "github", &saved).await.unwrap();
        assert!(!file.exists());
        write(&file, data, 0o600);
        let unavailable = fixture
            .reopen()
            .read(None, "github", &saved)
            .await
            .unwrap_err();
        assert_eq!(unavailable.rule.as_deref(), Some("connector_vault"));
        vault.retire(None, "github", &saved).await.unwrap();
        assert!(!file.exists());
    }
}

#[tokio::test]
async fn a_foreign_or_modified_reference_cannot_read_or_retire_another_grant() {
    let fixture = Fixture::new();
    let backend = fixture.backend("secret_service");
    let config = |deployment: &str| {
        fixture.config(json!({
            "deployment": deployment, "standalone": backend,
            "organizations": {"a":backend, "b":backend}
        }))
    };
    let vault = config("one");
    let other = config("two");
    let saved = vault.put(Some("a"), "chat", FIRST, GRANT).await.unwrap();
    let mut changed = saved.clone();
    changed.generation = NEXT.to_owned();
    for (host, owner, connection, record) in [
        (&vault, Some("b"), "chat", &saved),
        (&vault, None, "chat", &saved),
        (&vault, Some("a"), "github", &saved),
        (&other, Some("a"), "chat", &saved),
        (&vault, Some("a"), "chat", &changed),
    ] {
        assert_eq!(
            host.read(owner, connection, record).await.unwrap_err().code,
            ErrorCode::Forbidden
        );
        assert_eq!(
            host.retire(owner, connection, record)
                .await
                .unwrap_err()
                .code,
            ErrorCode::Forbidden
        );
    }
    assert_eq!(vault.label(Some("a")), "Linux Secret Service");
    assert!(vault.reference(Some("a"), "chat", "../../outside").is_err());
    assert_eq!(
        &*vault.read(Some("a"), "chat", &saved).await.unwrap(),
        GRANT
    );
    vault.retire(Some("a"), "chat", &saved).await.unwrap();
}

#[tokio::test]
async fn invalid_configuration_never_falls_back_to_a_desktop_store() {
    let fixture = Fixture::new();
    let backend = fixture.backend("vault");
    for config in [
        json!({"deployment":"one","standalone":{"kind":"secret_service","executable":"vendor"}}),
        json!({"deployment":"one","standalone":backend,"organizations":{"a":backend}}),
        json!({"deployment":"one","standalone":backend,"token":"bad"}),
        json!({"deployment":"one","standalone":{"kind":"unknown"}}),
    ] {
        assert_eq!(fixture.config(config).label(None), "Unavailable");
    }
    for address in [
        "http://vault.invalid",
        "https://user:password@host",
        "https://host?x=bad",
    ] {
        let mut bad = backend.clone();
        bad["address"] = json!(address);
        assert_eq!(
            fixture
                .config(json!({"deployment":"one","standalone":bad}))
                .label(None),
            "Unavailable"
        );
    }
    let vault = fixture.standalone("vault");
    let config = fixture.root.path().join("config");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(fixture.reopen().label(None), "Unavailable");
    assert_eq!(vault.label(None), "HashiCorp Vault");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let link = fixture.root.path().join("link");
    symlink(config, &link).unwrap();
    assert_eq!(
        Vault::configured(fixture.root.path(), Some(&link)).label(None),
        "Unavailable"
    );
    fs::set_permissions(
        fixture.root.path().join("vendor"),
        fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    assert_eq!(fixture.reopen().label(None), "Unavailable");
    assert!(vault.put(None, "tracker", FIRST, GRANT).await.is_err());
    assert!(fixture.items.lock().unwrap().is_empty());
}

#[tokio::test]
async fn vault_rechecks_the_ca_file_without_changing_the_secret_reference() {
    let fixture = Fixture::new();
    let saved = fixture
        .standalone("vault")
        .put(None, "chat", FIRST, GRANT)
        .await
        .unwrap();
    let mut backend = fixture.backend("vault");
    let home = fixture.root.path().join("vault");
    let ca = home.join("ca.pem");
    let mut configure = |file: &Path| {
        backend["ca_certificate"] = json!(file);
        fixture.config(json!({"deployment":"fixture", "standalone":backend}))
    };
    for invalid in [Path::new("ca.pem"), &home, &ca] {
        assert_eq!(configure(invalid).label(None), "Unavailable");
    }
    write(&ca, "fixture", 0o644);
    let linked = home.join("alias.pem");
    symlink(&ca, &linked).unwrap();
    assert_eq!(configure(&linked).label(None), "Unavailable");
    let vault = configure(&ca);
    assert_eq!(&*vault.read(None, "chat", &saved).await.unwrap(), GRANT);
    fs::set_permissions(&ca, fs::Permissions::from_mode(0o664)).unwrap();
    assert_eq!(fixture.reopen().label(None), "Unavailable");
    assert_eq!(
        vault
            .retire(None, "chat", &saved)
            .await
            .unwrap_err()
            .rule
            .as_deref(),
        Some("connector_vault")
    );
    assert_eq!(fixture.items.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn the_same_key_cannot_open_ciphertext_from_another_connection() {
    let fixture = Fixture::new();
    let vault = fixture.standalone("aws_kms");
    let a = vault.put(None, "github", FIRST, GRANT).await.unwrap();
    let b = vault
        .put(None, "chat", FIRST, b"another grant")
        .await
        .unwrap();
    let directory = fixture.root.path().join("envelopes");
    let source = fs::read(directory.join(&a.binding)).unwrap();
    let target = directory.join(&b.binding);
    let mut swapped: Value = serde_json::from_slice(&source).unwrap();
    let envelope: Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
    // The fake KMS returns the same key for both. Keep the correct wrapping context.
    swapped["wrapped"] = envelope["wrapped"].clone();
    write(&target, serde_json::to_vec(&swapped).unwrap(), 0o600);
    assert!(vault.read(None, "chat", &b).await.is_err());
    assert_eq!(
        vault
            .put(None, "chat", FIRST, GRANT)
            .await
            .err()
            .unwrap()
            .code,
        ErrorCode::Unavailable
    );
    assert!(!String::from_utf8(source)
        .unwrap()
        .contains("fixture-marker"));
}

#[tokio::test]
async fn copied_managed_secrets_are_rejected_even_if_both_names_belong_to_the_owner() {
    let fixture = Fixture::new();
    let vault = fixture.standalone("vault");
    let a = vault.put(None, "github", FIRST, GRANT).await.unwrap();
    let b = vault.put(None, "github", NEXT, b"rotated").await.unwrap();
    {
        let mut values = fixture.items.lock().unwrap();
        let original = values.get(&a.binding).unwrap().clone();
        values.insert(b.binding.clone(), original);
    }
    assert!(vault.read(None, "github", &b).await.is_err());
    assert_eq!(&*vault.read(None, "github", &a).await.unwrap(), GRANT);
}

#[tokio::test]
async fn tool_failure_never_exposes_its_diagnostics_or_accepts_an_unbounded_reply() {
    let fixture = Fixture::new();
    let vault = fixture.standalone("secret_service");
    let program = fixture.root.path().join("vendor");
    for failure in [
        "echo fixture-marker >&2; exit 1",
        "head -c 300000 /dev/zero",
        "head -c 300000 /dev/zero >&2; exit 1",
    ] {
        write(&program, format!("#!/bin/sh\n{failure}\n"), 0o700);
        let err = vault.put(None, "github", FIRST, GRANT).await.err().unwrap();
        assert_eq!(err.code, ErrorCode::Unavailable);
        assert_eq!(err.rule.as_deref(), Some("connector_vault"));
        assert!(!serde_json::to_string(&err)
            .unwrap()
            .contains("fixture-marker"));
    }
    assert!(!fixture
        .root
        .path()
        .join("data/connector-secrets")
        .read_dir()
        .unwrap()
        .any(|item| item.is_ok()));
}

#[tokio::test]
async fn an_omitted_standalone_store_and_duplicate_owners_fail_closed() {
    let fixture = Fixture::new();
    let backend = fixture.backend("secret_service");
    let only_org = fixture.config(json!({"deployment":"one", "organizations":{"a":backend}}));
    assert_eq!(only_org.label(None), "Unavailable");
    assert_eq!(only_org.label(Some("a")), "Linux Secret Service");
    assert_eq!(only_org.label(Some("b")), "Unavailable");
    let error = only_org
        .reference(Some("b"), "github", FIRST)
        .err()
        .unwrap();
    assert_eq!(error.rule.as_deref(), Some("connector_vault_config"));
    let duplicate =
        format!(r#"{{"deployment":"one","organizations":{{"a":{backend},"a":{backend}}}}}"#);
    write(&fixture.root.path().join("config"), duplicate, 0o600);
    assert_eq!(fixture.reopen().label(Some("a")), "Unavailable");
}

#[tokio::test]
async fn an_interrupted_google_create_resumes_only_if_the_secret_has_no_versions() {
    let fixture = Fixture::new();
    let kind = "google_secret_manager";
    let vault = fixture.standalone(kind);
    let home = fixture.root.path().join(kind);
    write(&home.join("interrupted"), [], 0o600);
    let staged = vault.reference(None, "tracker", FIRST).unwrap();
    assert!(
        fixture
            .reopen()
            .put(None, "tracker", FIRST, GRANT)
            .await
            .unwrap()
            == staged
    );
    write(&home.join("occupied"), [], 0o600);
    assert!(vault.put(None, "tracker", NEXT, GRANT).await.is_err());
    assert_eq!(fixture.items.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_hung_store_releases_the_writer_after_the_command_deadline() {
    use nix::sys::stat::Mode;
    use nix::unistd::mkfifo;

    let fixture = Fixture::new();
    let vault = fixture.standalone("secret_service");
    let vendor = fixture.root.path().join("vendor");
    mkfifo(
        &fixture.root.path().join("blocked"),
        Mode::S_IRUSR | Mode::S_IWUSR,
    )
    .unwrap();
    write(
        &vendor,
        "#!/bin/sh\nexec /bin/cat \"${0%/*}/blocked\"\n",
        0o700,
    );
    let start = tokio::time::Instant::now();
    let error = vault.put(None, "github", FIRST, GRANT).await.err().unwrap();
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(start.elapsed() >= std::time::Duration::from_secs(30));
    tokio::time::resume();
    write(&vendor, include_str!("fixture.py"), 0o700);
    assert!(vault.put(None, "github", FIRST, GRANT).await.is_ok());
}

#[tokio::test]
async fn a_lost_key_write_does_not_leave_unrecoverable_ciphertext() {
    let fixture = Fixture::new();
    let vault = fixture.standalone("secret_service");
    let vendor = fixture.root.path().join("vendor");
    write(
        &vendor,
        "#!/bin/sh\nif [ \"$1\" = store ]; then cat >/dev/null; else exit 1; fi\n",
        0o700,
    );
    assert!(vault.put(None, "github", FIRST, GRANT).await.is_err());
    write(&vendor, include_str!("fixture.py"), 0o700);
    assert!(fixture
        .reopen()
        .put(None, "github", FIRST, GRANT)
        .await
        .is_ok());
}

#[tokio::test]
async fn competing_writes_for_a_generation_cannot_both_succeed() {
    let fixture = Fixture::new();
    let vault = fixture.standalone("azure_key_vault");
    let (left, right) = tokio::join!(
        vault.put(None, "chat", FIRST, b"left"),
        vault.put(None, "chat", FIRST, b"right"),
    );
    let (winner, loser, value) = if left.is_ok() {
        (left, right, b"left".as_slice())
    } else {
        (right, left, b"right".as_slice())
    };
    assert_eq!(loser.err().unwrap().code, ErrorCode::Conflict);
    assert_eq!(
        vault
            .read(None, "chat", &winner.unwrap())
            .await
            .unwrap()
            .as_slice(),
        value
    );
}

#[tokio::test]
async fn a_kms_response_that_repeats_the_plaintext_key_never_reaches_disk() {
    let fixture = Fixture::new();
    let vault = fixture.standalone("aws_kms");
    write(
        &fixture.root.path().join("vendor"),
        r#"#!/usr/bin/python3
import base64
key = base64.b64encode(bytes(range(32))).decode()
print(key + "\t" + key)
"#,
        0o700,
    );
    assert!(vault.put(None, "github", FIRST, GRANT).await.is_err());
    assert_eq!(
        fs::read_dir(fixture.root.path().join("envelopes"))
            .unwrap()
            .count(),
        0
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn keychain_configuration_rejects_unknown_fields() {
    let fixture = Fixture::new();
    let invalid = fixture.config(
        json!({"deployment":"one","standalone":{"kind":"keychain", "password":"unexpected"}}),
    );
    assert_eq!(invalid.label(None), "Unavailable");
}

#[tokio::test]
async fn a_managed_store_size_limit_never_falls_back_to_local_storage() {
    let fixture = Fixture::new();
    let vault = fixture.standalone("azure_key_vault");
    let bundle = GRANT.repeat(1024);
    let error = vault
        .put(None, "github", FIRST, &bundle)
        .await
        .err()
        .unwrap();
    assert_eq!(error.rule.as_deref(), Some("connector_grant_size"));
    assert!(fixture.items.lock().unwrap().is_empty());
    assert!(!fixture.root.path().join("data").exists());
}
