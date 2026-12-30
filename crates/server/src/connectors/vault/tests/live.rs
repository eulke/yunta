//! A disposable Vault generates its own CA and stores its dev identity in a fresh home.

use std::net::TcpListener;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, BufReader};

use super::*;

#[tokio::test]
#[ignore = "set YUNTA_TEST_VAULT to the absolute path of the Vault executable"]
async fn vault_kv_over_private_tls() {
    let executable = PathBuf::from(std::env::var_os("YUNTA_TEST_VAULT").unwrap());
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();
    let address = TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap();
    let mut server = command::program(&executable, Some(home))
        .unwrap()
        .env("TMPDIR", home)
        .args(["server", "-dev", "-dev-tls"])
        .arg(format!("-dev-tls-cert-dir={}", home.display()))
        .arg(format!("-dev-listen-address={address}"))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let ready = tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.contains("Vault server started!") {
                return true;
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(ready, "the disposable Vault exits before readiness");

    let file = home.join("stores.json");
    let open = || Vault::configured(home, Some(&file));
    let mut backend = json!({
        "kind":"vault", "executable":executable, "home":home,
        "address":format!("https://{address}"), "mount":"secret"
    });
    let configure = |backend: &Value| {
        let config = json!({"deployment":"fixture","standalone":backend});
        write(&file, serde_json::to_vec(&config).unwrap(), 0o600);
        open()
    };
    let untrusted = configure(&backend);
    let staged = untrusted.reference(None, "chat", FIRST).unwrap();
    let denied = untrusted.read(None, "chat", &staged).await.err().unwrap();
    assert_eq!(denied.rule.as_deref(), Some("connector_vault"));

    let ca = home.join("vault-ca.pem");
    backend["ca_certificate"] = json!(ca);
    let vault = configure(&backend);
    let saved = vault.put(None, "chat", FIRST, GRANT).await.unwrap();
    assert!(saved == staged);
    let conflict = vault
        .put(None, "chat", FIRST, b"different")
        .await
        .err()
        .unwrap();
    assert_eq!(conflict.code, ErrorCode::Conflict);
    let vault = open();
    assert!(vault.read(None, "chat", &saved).await.unwrap().as_slice() == GRANT);

    let renewed = home.join("renewed.pem");
    fs::rename(&ca, &renewed).unwrap();
    let blocked = vault.read(None, "chat", &saved).await.err().unwrap();
    assert_eq!(blocked.rule.as_deref(), Some("connector_vault"));
    write(&ca, "invalid PEM", 0o644);
    let invalid = vault.read(None, "chat", &saved).await.err().unwrap();
    assert_eq!(invalid.rule.as_deref(), Some("connector_vault"));
    backend["ca_certificate"] = json!(renewed);
    let vault = configure(&backend);
    vault.retire(None, "chat", &saved).await.unwrap();
    vault.retire(None, "chat", &saved).await.unwrap();
    let missing = vault.read(None, "chat", &saved).await.err().unwrap();
    assert_eq!(missing.rule.as_deref(), Some(MISSING));
    server.kill().await.unwrap();
}
