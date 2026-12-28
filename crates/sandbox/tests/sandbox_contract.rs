//! `SandboxContract`: cross-backend operating-system confinement contract suite.
//!
//! Runs every filesystem, private-home, hardlink, egress-proxy, Unix-socket,
//! process-cleanup, and environment isolation guarantee with negative controls
//! against the real OS sandbox (`sandbox-exec` on macOS, `bwrap` on Linux).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::dbg_macro,
    clippy::indexing_slicing,
    clippy::too_many_arguments
)]

#[cfg(unix)]
mod unix_contract {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};
    #[cfg(target_os = "linux")]
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    use base64::Engine;
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream, UnixListener};
    use yunta_domain::launch::SandboxBackend;
    use yunta_sandbox::ca_bundle::{CaBundle, CaBundleSite};
    use yunta_sandbox::confinement::{
        wrap_command, CacheTemplates, Confinement, Network, ProxyEndpoint, ReplaceableFile,
        ResourceLimits, SandboxError, SystemPart, WITHOUT_THE_PROXY,
    };
    use yunta_sandbox::env::{build_session_env, write_session_git_config, SessionEnvSpec};
    use yunta_sandbox::probe::probe_sandbox;
    use yunta_sandbox::process::{sample_marked_processes, ConfinedChild, ProcessMark};
    use yunta_sandbox::proxy::{EgressProxy, ProxyConfig};
    use yunta_sandbox::tools_home::ToolsHome;

    fn base_confinement(
        tree: &Path,
        writable: Vec<PathBuf>,
        protected: Vec<PathBuf>,
        unreadable: Vec<PathBuf>,
        readable: Vec<PathBuf>,
        network: Network,
        sockets: Vec<PathBuf>,
        launch: &str,
        session_dir: &Path,
    ) -> Confinement {
        let gitconfig = write_session_git_config(session_dir).unwrap();
        let env = build_session_env(&SessionEnvSpec {
            home: session_dir,
            tmpdir: session_dir,
            git_config_global: &gitconfig,
            path_var: "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
            user: "yunta-test",
            shell: "/bin/sh",
            process_mark: &ProcessMark::new(tree, launch),
            step_id: Some("sandbox-contract"),
            pass_vars: &BTreeMap::new(),
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: match &network {
                Network::Proxy(ep) => Some(ep),
                Network::None => None,
            },
        });
        Confinement {
            tree: tree.to_path_buf(),
            writable,
            protected,
            unreadable,
            readable,
            network,
            sockets,
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env,
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            session_dir: Some(session_dir.to_path_buf()),
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
            external: false,
            helper_binary: None,
        }
    }

    async fn run_sh(conf: &Confinement, script: &str, launch: &str) -> (bool, String, String) {
        let wrapped = wrap_command(conf, Path::new("/bin/sh"), &["-c".into(), script.into()])
            .expect("wrap_command must succeed");
        let mut child =
            ConfinedChild::spawn(wrapped, ProcessMark::new(&conf.tree, launch)).expect("spawn");
        let mut stdout = child.child.stdout.take().unwrap();
        let mut stderr = child.child.stderr.take().unwrap();
        let out_task = tokio::spawn(async move {
            let mut s = String::new();
            let _ = stdout.read_to_string(&mut s).await;
            s
        });
        let err_task = tokio::spawn(async move {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s).await;
            s
        });
        let status = child.child.wait().await.expect("wait");
        let out = out_task.await.unwrap();
        let err = err_task.await.unwrap();
        (status.success(), out, err)
    }

    #[tokio::test]
    async fn checks_reusing_confinement_get_fresh_caches_and_release_them_on_exit() {
        let root = TempDir::new().unwrap();
        let scratch = root.path().join("scratch");
        let templates = root.path().join("templates");
        let seed = templates.join("TOOL_HOME/index");
        std::fs::create_dir_all(templates.join("TOOL_HOME")).unwrap();
        std::fs::write(&seed, "clean").unwrap();
        std::fs::create_dir(&scratch).unwrap();
        let mut conf = base_confinement(
            &scratch,
            vec![scratch.clone()],
            vec![],
            vec![templates.clone()],
            vec![],
            Network::None,
            vec![],
            "contract-cache",
            &scratch,
        );
        conf.cache_templates = Some(CacheTemplates::Session(templates));
        for _ in 0..2 {
            let (ok, out, err) = run_sh(
                &conf,
                r#"
                test "$(cat "$TOOL_HOME/index")" = clean &&
                echo changed > "$TOOL_HOME/index" &&
                printf '%s' "$TOOL_HOME"
            "#,
                "contract-cache",
            )
            .await;
            assert!(ok, "{err}");
            let path = Path::new(&out);
            assert!(path.starts_with(scratch.canonicalize().unwrap()));
            assert!(!path.exists());
        }
        assert_eq!(std::fs::read_to_string(seed).unwrap(), "clean");
    }

    #[tokio::test]
    async fn commands_reuse_only_paths_across_scratch_directories() {
        let root = TempDir::new().unwrap();
        let data = root.path().canonicalize().unwrap().join("private-data");
        let templates = data.join("cache-templates");
        let tree = root.path().join("checkout");
        std::fs::create_dir(&tree).unwrap();
        std::fs::create_dir_all(templates.join("TOOL_HOME")).unwrap();
        std::fs::write(templates.join("TOOL_HOME/index"), "seed").unwrap();
        std::fs::write(data.join("secret"), "private").unwrap();
        for name in ["check", "close"] {
            let scratch = data.join(name);
            std::fs::create_dir(&scratch).unwrap();
            let mut conf = base_confinement(
                &tree,
                vec![tree.clone(), scratch.clone()],
                vec![],
                vec![data.clone()],
                vec![],
                Network::None,
                vec![],
                "contract-tool",
                &scratch,
            );
            conf.cache_templates = Some(CacheTemplates::Command(templates.clone()));
            conf.env
                .insert("DATA".into(), data.to_str().unwrap().into());
            let (ok, out, err) = run_sh(&conf, r#"
                set -e
                if cat "$DATA/secret" || cat "$DATA/cache-templates/TOOL_HOME/index"; then exit 1; fi
                test "$(cat "$TOOL_HOME/index")" = seed
                echo changed > "$TOOL_HOME/index"
                if test -f fingerprint; then test "$(cat fingerprint)" = "$TOOL_HOME"; fi
                printf '%s' "$TOOL_HOME" | tee fingerprint
            "#, "contract-tool").await;
            assert!(ok, "{err}");
            assert!(Path::new(&out).starts_with(&data));
            assert!(!Path::new(&out).exists());
        }
    }

    /// The old profile must not gain access to the next copy at the same path.
    /// Reached by: `crates/sandbox/src/cache.rs`, `crates/sandbox/src/seatbelt.rs`
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_cache_grants_do_not_follow_the_next_command() {
        let root = TempDir::new().unwrap();
        let data = root.path().join("data");
        let templates = data.join("cache-templates");
        let tree = root.path().join("checkout");
        std::fs::create_dir(&tree).unwrap();
        std::fs::create_dir_all(templates.join("TOOL_HOME")).unwrap();
        std::fs::write(templates.join("TOOL_HOME/seed"), "private").unwrap();
        let mut conf = base_confinement(
            &tree,
            vec![tree.clone()],
            vec![],
            vec![data],
            vec![],
            Network::None,
            vec![],
            "old-grant",
            &tree,
        );
        conf.cache_templates = Some(CacheTemplates::Command(templates));
        let wrap = || {
            wrap_command(&conf, Path::new("/bin/sh"), &["-c".into(),
            r#"if cat "$TOOL_HOME/seed" || echo changed > "$TOOL_HOME/seed"; then exit 1; fi; exit 0"#.into()]).unwrap()
        };
        let first = wrap();
        let args = first.args.clone();
        let path = first.env["TOOL_HOME"].clone();
        drop(first);
        let mut next = wrap();
        assert_eq!(next.env["TOOL_HOME"], path);
        next.args = args;
        let mut child = ConfinedChild::spawn(next, ProcessMark::new(&tree, "old-grant")).unwrap();
        assert!(child.child.wait().await.unwrap().success());
        assert_eq!(
            std::fs::read_to_string(Path::new(&path).join("seed")).unwrap(),
            "private"
        );
    }

    #[tokio::test]
    async fn sandbox_probe_succeeds_on_supported_unix_host() {
        let report = probe_sandbox(false).expect("OS sandbox probe must pass");
        assert_ne!(report.backend.as_str(), "external");
    }

    #[tokio::test]
    async fn writes_allowed_in_writable_blocked_outside_and_on_protected_including_rename_and_absent(
    ) {
        let root = TempDir::new().unwrap();
        let tree = root.path().join("work");
        let outside = root.path().join("outside");
        let sess = root.path().join("sess");
        std::fs::create_dir_all(tree.join(".yunta")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&sess).unwrap();

        let existing_protected = tree.join(".yunta/config.yaml");
        let absent_protected = tree.join(".yunta/absent.yaml");
        std::fs::write(&existing_protected, "original: true\n").unwrap();

        let conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone()],
            vec![existing_protected.clone(), absent_protected.clone()],
            Vec::new(),
            Vec::new(),
            Network::None,
            Vec::new(),
            "contract-writes",
            &sess,
        );

        // 1. Writing inside `writable` succeeds.
        let ok_file = tree.join("allowed.txt");
        let (ok, _, err) = run_sh(
            &conf,
            &format!("printf 'hello' > '{}'", ok_file.display()),
            "contract-writes-1",
        )
        .await;
        assert!(ok, "write inside writable must succeed: {err}");
        assert_eq!(std::fs::read_to_string(&ok_file).unwrap(), "hello");

        // 2. Writing a sibling file inside intermediate ancestor `.yunta/` still succeeds.
        let sibling = tree.join(".yunta/sibling.txt");
        let (ok, _, err) = run_sh(
            &conf,
            &format!("printf 'sib' > '{}'", sibling.display()),
            "contract-writes-2",
        )
        .await;
        assert!(ok, "sibling write inside ancestor must succeed: {err}");

        // 3. Writing outside `writable` fails.
        let outside_file = outside.join("escape.txt");
        let (ok, _, _) = run_sh(
            &conf,
            &format!("printf 'nope' > '{}'", outside_file.display()),
            "contract-writes-3",
        )
        .await;
        assert!(!ok, "write outside writable must fail");
        assert!(!outside_file.exists());

        // 4. Writing to existing `protected` file fails.
        let (ok, _, _) = run_sh(
            &conf,
            &format!("printf 'tamper' > '{}'", existing_protected.display()),
            "contract-writes-4",
        )
        .await;
        assert!(!ok, "write to protected file must fail");
        assert_eq!(
            std::fs::read_to_string(&existing_protected).unwrap(),
            "original: true\n"
        );

        // 5. Renaming intermediate ancestor `.yunta` to bypass protection fails.
        let (ok, _, _) = run_sh(
            &conf,
            &format!(
                "mv '{}' '{}'",
                tree.join(".yunta").display(),
                tree.join(".yunta-moved").display()
            ),
            "contract-writes-5",
        )
        .await;
        assert!(!ok, "renaming protected parent dir must fail");
        assert!(existing_protected.exists());

        // 6. Creating an absent protected file fails.
        let (ok, _, _) = run_sh(
            &conf,
            &format!("printf 'created' > '{}'", absent_protected.display()),
            "contract-writes-6",
        )
        .await;
        assert!(!ok, "creating absent protected file must fail");
        assert!(
            !absent_protected.exists()
                || std::fs::read_to_string(&absent_protected)
                    .unwrap_or_default()
                    .is_empty()
        );

        // Negative control: with `external: true`, writing outside succeeds.
        let mut ext = conf.clone();
        ext.external = true;
        let (ok, _, err) = run_sh(
            &ext,
            &format!("printf 'ok' > '{}'", outside_file.display()),
            "contract-writes-neg",
        )
        .await;
        assert!(ok, "negative control write must succeed: {err}");
        assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "ok");
    }

    #[tokio::test]
    async fn private_home_blocks_decoy_and_allows_listed_readable() {
        let root = TempDir::new().unwrap();
        let fake_home = root.path().join("home");
        let allowed_dir = fake_home.join("allowed");
        let tree = root.path().join("work");
        let sess = root.path().join("sess");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&sess).unwrap();

        let decoy = fake_home.join("secret-decoy.txt");
        let readable_file = allowed_dir.join("tool.txt");
        std::fs::write(&decoy, "TOP-SECRET-DECOY\n").unwrap();
        std::fs::write(&readable_file, "PUBLIC-TOOL\n").unwrap();

        let conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone()],
            Vec::new(),
            vec![fake_home.clone()],
            vec![allowed_dir.clone()],
            Network::None,
            Vec::new(),
            "contract-home",
            &sess,
        );

        let (ok, out, err) = run_sh(
            &conf,
            &format!("cat '{}'", readable_file.display()),
            "contract-home-1",
        )
        .await;
        assert!(ok, "reading explicitly readable file must succeed: {err}");
        assert_eq!(out.trim(), "PUBLIC-TOOL");

        let (ok, out, _) = run_sh(
            &conf,
            &format!("cat '{}'", decoy.display()),
            "contract-home-2",
        )
        .await;
        assert!(!ok, "reading decoy file under unreadable home must fail");
        assert!(!out.contains("TOP-SECRET-DECOY"));

        // Negative control: with `external: true`, reading decoy succeeds.
        let mut open = conf.clone();
        open.external = true;
        let (ok, out, err) = run_sh(
            &open,
            &format!("cat '{}'", decoy.display()),
            "contract-home-neg",
        )
        .await;
        assert!(ok, "negative control read must succeed: {err}");
        assert!(out.contains("TOP-SECRET-DECOY"));
    }

    /// Where a box hides `/var`, `sh` complains of every command, `git` does not run, and the clock
    /// says UTC, unless it shows what macOS keeps there for them. A tool that the person has not
    /// used yet, as `m4` often is, prints errors when it cannot note where it is.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn the_tools_of_macos_run_where_var_is_hidden() {
        let root = TempDir::new().unwrap();
        let [tree, sess] = ["work", "sess"].map(|dir| {
            let dir = root.path().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        });
        let conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone()],
            Vec::new(),
            vec!["/var".into()],
            vec![tree.clone(), sess.clone()],
            Network::None,
            Vec::new(),
            "contract-var",
            &sess,
        );
        let tools = "xcode-select --print-path && git --version && m4 --version && date +%Z";
        let outside = std::process::Command::new("/bin/sh")
            .args(["-c", tools])
            // The box finds the `git` of macOS before one that Homebrew installed.
            .envs(conf.env.get_key_value("PATH"))
            // What it looks up here is not for the person's list.
            .env("xcrun_db", root.path().join("tools"))
            .env_remove("TZ")
            .output()
            .unwrap();
        assert!(outside.status.success(), "{outside:?}");
        let (ok, inside, said) = run_sh(&conf, tools, "contract-var").await;
        assert!(ok, "{said}");
        assert_eq!(inside, String::from_utf8(outside.stdout).unwrap());
        assert_eq!(said, "");

        let tools_of_the_person = std::env::temp_dir().join("xcrun_db");
        for rest in [
            Path::new("/private/var/db"),
            Path::new("/private/var/folders"),
            &tools_of_the_person,
        ] {
            let rest = rest.display();
            let (shown, _, _) = run_sh(&conf, &format!("ls '{rest}'"), "contract-var").await;
            assert!(!shown, "{rest} is shown");
        }
    }

    #[tokio::test]
    async fn staged_ca_bundle_is_read_from_inside_while_the_host_bundle_stays_hidden() {
        let root = TempDir::new().unwrap();
        let fake_home = root.path().join("home");
        let host_certs = root.path().join("host-certs");
        let data = root.path().join("data");
        let tree = root.path().join("work");
        let sess = root.path().join("sess");
        for dir in [&fake_home, &host_certs, &data, &tree, &sess] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let mut params = rcgen::CertificateParams::new(vec!["corp-root".to_string()]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let root_pem = params
            .self_signed(&rcgen::KeyPair::generate().unwrap())
            .unwrap()
            .pem();
        let host_bundle = host_certs.join("corp.pem");
        std::fs::write(&host_bundle, &root_pem).unwrap();
        let bundle = CaBundle::load(
            Some(&host_bundle.to_string_lossy()),
            &CaBundleSite {
                host_paths: &yunta_sandbox::host_paths::HostPaths {
                    home: fake_home.clone(),
                    path_var: String::new(),
                    system_root: fake_home.join("system-root"),
                    administrator_uid: 0,
                },
                data_dir: &data,
                repository: &[&tree],
                read_deny: &[],
            },
        )
        .unwrap();

        let mut conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone()],
            Vec::new(),
            vec![fake_home.clone(), host_certs.clone()],
            Vec::new(),
            Network::None,
            Vec::new(),
            "contract-ca",
            &sess,
        );
        bundle.stage(&sess, &mut conf).await.unwrap();

        let body = root_pem.lines().nth(1).unwrap();
        let (ok, out, err) = run_sh(
            &conf,
            &format!(
                r#"for var in NODE_EXTRA_CA_CERTS SSL_CERT_FILE REQUESTS_CA_BUNDLE CURL_CA_BUNDLE GIT_SSL_CAINFO CARGO_HTTP_CAINFO CODEX_CA_CERTIFICATE; do
                     eval "file=\${{$var}}"
                     test -n "$file" || {{ echo "unset $var"; exit 1; }}
                     grep -q '{body}' "$file" || {{ echo "no root in $var"; exit 1; }}
                   done
                   echo staged"#
            ),
            "contract-ca-1",
        )
        .await;
        assert!(ok, "the staged bundle must be readable inside: {out} {err}");
        assert_eq!(out.trim(), "staged");

        let (ok, out, _) = run_sh(
            &conf,
            &format!("cat '{}'", host_bundle.display()),
            "contract-ca-2",
        )
        .await;
        assert!(!ok, "the host bundle must stay unreadable inside");
        assert!(!out.contains(body));

        let (ok, _, _) = run_sh(&conf, r#"echo planted > "$SSL_CERT_FILE""#, "contract-ca-3").await;
        assert!(!ok, "a session must not replace its staged roots");
        assert!(std::fs::read_to_string(sess.join("ca-bundle.pem"))
            .unwrap()
            .contains(body));
    }

    #[test]
    fn hardlink_alias_to_protected_path_is_rejected_before_launch() {
        let root = TempDir::new().unwrap();
        let tree = root.path().join("work");
        let sess = root.path().join("sess");
        std::fs::create_dir_all(tree.join(".yunta")).unwrap();
        std::fs::create_dir_all(tree.join(".git/objects/aa")).unwrap();
        std::fs::create_dir_all(&sess).unwrap();

        let protected = tree.join(".yunta/config.yaml");
        std::fs::write(&protected, "locked: true\n").unwrap();
        let alias = tree.join("alias.yaml");
        std::fs::hard_link(&protected, &alias).unwrap();

        let conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone()],
            vec![protected.clone(), tree.join(".git")],
            Vec::new(),
            Vec::new(),
            Network::None,
            Vec::new(),
            "contract-hardlink",
            &sess,
        );

        let err = wrap_command(&conf, Path::new("/bin/true"), &[])
            .expect_err("hardlink alias to protected file must be rejected");
        assert!(matches!(err, SandboxError::HardlinkAlias { nlink: 2, .. }));

        // Removing the alias makes launch succeed, even when `.git/objects` has hardlinks.
        std::fs::remove_file(&alias).unwrap();
        let obj1 = tree.join(".git/objects/aa/obj1");
        let obj2 = tree.join(".git/objects/aa/obj2");
        std::fs::write(&obj1, b"git-obj").unwrap();
        std::fs::hard_link(&obj1, &obj2).unwrap();

        wrap_command(&conf, Path::new("/bin/true"), &[])
            .expect("wrap must succeed after removing alias (ignoring .git/objects)");
    }

    #[tokio::test]
    async fn egress_proxy_enforces_auth_allowlist_private_ip_counts_bytes_and_closes() {
        // Local upstream echo HTTP server so the test needs zero external network.
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let upstream_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = upstream.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
                        .await;
                });
            }
        });

        let mut allowed_hosts = BTreeSet::new();
        allowed_hosts.insert("allowed.example".to_string());
        allowed_hosts.insert("private-blocked.example".to_string());

        let mut private_hosts = BTreeSet::new();
        private_hosts.insert("allowed.example".to_string());

        let mut host_overrides = BTreeMap::new();
        host_overrides.insert("allowed.example".to_string(), upstream_addr);
        host_overrides.insert("private-blocked.example".to_string(), upstream_addr);

        let token = "session-secret-token-42".to_string();
        let proxy = EgressProxy::bind_tcp(ProxyConfig {
            token: token.clone(),
            allowed_hosts,
            denied_hosts: BTreeSet::new(),
            allow_open_public: false,
            private_hosts,
            private_endpoints: BTreeSet::new(),
            host_overrides,
            upstream_proxy: None,
            ..ProxyConfig::default()
        })
        .await
        .expect("bind proxy");

        let port = match proxy.endpoint() {
            ProxyEndpoint::LoopbackTcp { port, .. } => *port,
            ProxyEndpoint::UnixSocket { .. } => unreachable!(),
        };

        let valid_auth = base64::engine::general_purpose::STANDARD.encode(format!("yunta:{token}"));
        let bad_auth = base64::engine::general_purpose::STANDARD.encode("yunta:wrong");

        // 1. Missing auth -> 407.
        let resp = send_proxy_req(
            port,
            "CONNECT allowed.example:443 HTTP/1.1\r\nHost: allowed.example:443\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 407"), "expected 407, got {resp}");

        // 2. Wrong auth -> 407.
        let resp = send_proxy_req(
            port,
            &format!(
                "CONNECT allowed.example:443 HTTP/1.1\r\nHost: allowed.example:443\r\nProxy-Authorization: Basic {bad_auth}\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 407"), "expected 407, got {resp}");

        // 3. Unlisted host -> 403.
        let resp = send_proxy_req(
            port,
            &format!(
                "CONNECT evil.example:443 HTTP/1.1\r\nHost: evil.example:443\r\nProxy-Authorization: Basic {valid_auth}\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "expected 403, got {resp}");

        // 4. Allowed host resolving to private IP without `private: true` -> 403.
        let resp = send_proxy_req(
            port,
            &format!(
                "CONNECT private-blocked.example:443 HTTP/1.1\r\nHost: private-blocked.example:443\r\nProxy-Authorization: Basic {valid_auth}\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "expected 403, got {resp}");

        // 4b. Allowed non-private host on non-standard port (CONNECT :8443 and plain HTTP :8080) -> 403.
        let resp = send_proxy_req(
            port,
            &format!(
                "CONNECT private-blocked.example:8443 HTTP/1.1\r\nHost: private-blocked.example:8443\r\nProxy-Authorization: Basic {valid_auth}\r\n\r\n"
            ),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 403"),
            "expected 403 on CONNECT :8443, got {resp}"
        );
        let resp = send_proxy_req(
            port,
            &format!(
                "GET http://private-blocked.example:8080/health HTTP/1.1\r\nHost: private-blocked.example:8080\r\nProxy-Authorization: Basic {valid_auth}\r\n\r\n"
            ),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 403"),
            "expected 403 on plain HTTP :8080, got {resp}"
        );

        // 5. Allowed host with `private: true` and valid auth -> 200 tunnel + byte counter.
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!(
            "CONNECT allowed.example:443 HTTP/1.1\r\nHost: allowed.example:443\r\nProxy-Authorization: Basic {valid_auth}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut hdr = [0u8; 128];
        let n = s.read(&mut hdr).await.unwrap();
        let hdr_str = std::str::from_utf8(&hdr[..n]).unwrap();
        assert!(
            hdr_str.starts_with("HTTP/1.1 200"),
            "expected 200 Connection Established, got {hdr_str}"
        );
        s.write_all(b"GET / HTTP/1.1\r\nHost: allowed.example\r\n\r\n")
            .await
            .unwrap();
        let mut body = [0u8; 128];
        let bn = s.read(&mut body).await.unwrap();
        assert!(std::str::from_utf8(&body[..bn]).unwrap().contains("hello"));
        drop(s);

        // 6. Real OS box: direct TCP to upstream bypassing proxy must fail.
        let root = TempDir::new().unwrap();
        let tree = root.path().join("work");
        let sess = root.path().join("sess");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&sess).unwrap();
        let conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Network::Proxy(proxy.endpoint().clone()),
            Vec::new(),
            "contract-net",
            &sess,
        );
        let direct_script = format!(
            "python3 -c 'import socket; s=socket.create_connection((\"127.0.0.1\", {}), 1)'",
            upstream_addr.port()
        );
        let (ok, _, _) = run_sh(&conf, &direct_script, "contract-net-direct").await;
        assert!(
            !ok,
            "direct TCP bypassing proxy must fail inside OS sandbox"
        );

        // Close proxy and verify subsequent connections fail and stats were recorded.
        let stats = proxy.close().await;
        assert!(
            stats.denied_requests >= 4,
            "expected >= 4 denied requests, got {}",
            stats.denied_requests
        );
        // On Linux, connecting to a freshly unbound ephemeral port on loopback can
        // select that same port as the client source port (TCP simultaneous
        // self-connect). Hold any self-connected socket open and retry once so the
        // kernel must choose a distinct source port.
        let closed = match TcpStream::connect(("127.0.0.1", port)).await {
            Err(_) => true,
            Ok(self_conn) if self_conn.local_addr().ok() == self_conn.peer_addr().ok() => {
                TcpStream::connect(("127.0.0.1", port)).await.is_err()
            }
            Ok(_) => false,
        };
        assert!(closed, "proxy listener must refuse connections after close");
        upstream_task.abort();
    }

    async fn send_proxy_req(port: u16, req: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 512];
        let n = s.read(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    #[tokio::test]
    async fn unix_socket_isolation_allows_listed_and_blocks_decoy_sockets() {
        let root = TempDir::new().unwrap();
        let tree = root.path().join("work");
        let sess = root.path().join("sess");
        let decoy_dir = root.path().join("decoy-run");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&sess).unwrap();
        std::fs::create_dir_all(&decoy_dir).unwrap();

        let allowed_sock = sess.join("allowed.sock");
        let decoy_sock = decoy_dir.join("decoy.sock");

        let allowed_listener = UnixListener::bind(&allowed_sock).unwrap();
        let decoy_listener = UnixListener::bind(&decoy_sock).unwrap();

        let t1 = tokio::spawn(async move {
            while let Ok((mut stream, _)) = allowed_listener.accept().await {
                let _ = stream.write_all(b"OK-ALLOWED\n").await;
            }
        });
        let t2 = tokio::spawn(async move {
            while let Ok((mut stream, _)) = decoy_listener.accept().await {
                let _ = stream.write_all(b"LEAKED-DECOY\n").await;
            }
        });

        let conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone()],
            Vec::new(),
            vec![decoy_dir.clone()],
            Vec::new(),
            Network::None,
            vec![allowed_sock.clone()],
            "contract-sock",
            &sess,
        );

        let py_allowed = format!(
            "python3 -c 'import socket; s=socket.socket(socket.AF_UNIX); s.connect(\"{}\"); print(s.recv(64).decode().strip())'",
            allowed_sock.display()
        );
        let (ok, out, err) = run_sh(&conf, &py_allowed, "contract-sock-ok").await;
        assert!(ok, "allowed unix socket must connect: {err}");
        assert_eq!(out.trim(), "OK-ALLOWED");

        let py_decoy = format!(
            "python3 -c 'import socket; s=socket.socket(socket.AF_UNIX); s.connect(\"{}\"); print(s.recv(64).decode().strip())'",
            decoy_sock.display()
        );
        let (ok, out, _) = run_sh(&conf, &py_decoy, "contract-sock-decoy").await;
        assert!(!ok, "decoy unix socket must be blocked");
        assert!(!out.contains("LEAKED-DECOY"));

        t1.abort();
        t2.abort();
    }

    #[tokio::test]
    async fn process_cleanup_kills_group_and_sweeps_marked_survivors() {
        let root = TempDir::new().unwrap();
        let tree = root.path().join("work");
        let sess = root.path().join("sess");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&sess).unwrap();

        let launch = format!("contract-sweep-{}", std::process::id());
        let mark = ProcessMark::new(&tree, &launch);
        let conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Network::None,
            Vec::new(),
            &launch,
            &sess,
        );

        // Spawn a confined Python parent that forks a background Python sleeper carrying
        // `YUNTA_SESSION` (avoiding macOS SIP `/bin/sh` & `/bin/sleep`, whose `environ` is
        // hidden by `KERN_PROCARGS2`) and waits. The sleeper prints "ready" itself: the
        // environment of a process that is replacing its image cannot be read for a moment,
        // so a line from the parent lets the sample run before the sleeper can be counted.
        let wrapped = wrap_command(
            &conf,
            Path::new("/usr/bin/env"),
            &[
                "python3".into(),
                "-c".into(),
                r#"import subprocess, sys; p = subprocess.Popen([sys.executable, '-c', "import time; print('ready', flush=True); time.sleep(300)"], stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL); p.wait()"#.into(),
            ],
        )
        .expect("wrap");

        let mut child = ConfinedChild::spawn(wrapped, mark.clone()).expect("spawn");
        let stdout = child.child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert_eq!(line.trim(), "ready");

        // Verify `sysinfo` actually detects the live confined marked processes and reports RSS before teardown.
        let live_sample = sample_marked_processes(&mark);
        assert!(
            live_sample.process_count >= 2,
            "expected sysinfo to detect confined parent and child marked processes, got {live_sample:?}"
        );
        assert!(
            live_sample.rss_bytes > 0,
            "expected live marked process RSS > 0, got {live_sample:?}"
        );

        child.terminate_and_sweep().await;
        let sample = sample_marked_processes(&mark);
        assert_eq!(
            sample.process_count, 0,
            "zero processes carrying YUNTA_SESSION may survive teardown"
        );
    }

    #[tokio::test]
    async fn process_sweep_kills_setsid_survivor_and_ignores_argv_only_decoy() {
        use std::process::Stdio;
        use yunta_sandbox::process::sweep_marked_processes;

        let daemon = TempDir::new().unwrap();
        let mark = ProcessMark::new(
            daemon.path(),
            &format!("contract-setsid-{}", std::process::id()),
        );
        let env_marker = format!("YUNTA_SESSION={mark}");

        // 1. Spawn a setsid-detached process carrying `YUNTA_SESSION=<mark>` in its environment,
        // holding its stdout pipe open until killed so EOF proves termination with zero wall-clock sleeps.
        let mut survivor = tokio::process::Command::new("python3")
            .args([
                "-c",
                "import os, sys, time; os.setsid(); print('survivor-ready', flush=True); time.sleep(300)",
            ])
            .env("YUNTA_SESSION", mark.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn setsid survivor");
        let mut surv_reader = BufReader::new(survivor.stdout.take().unwrap());
        let mut ready_line = String::new();
        surv_reader.read_line(&mut ready_line).await.unwrap();
        assert_eq!(ready_line.trim(), "survivor-ready");

        // 2. Spawn an unrelated process whose *argv* contains `YUNTA_SESSION=<mark>` but whose
        // environment does NOT carry it — `sysinfo` environ matching must ignore it completely.
        let mut decoy = tokio::process::Command::new("python3")
            .args([
                "-c",
                "import sys, time; print('decoy-ready', flush=True); time.sleep(300)",
                &env_marker,
            ])
            .env_remove("YUNTA_SESSION")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn argv-only decoy");
        let mut decoy_reader = BufReader::new(decoy.stdout.take().unwrap());
        let mut decoy_line = String::new();
        decoy_reader.read_line(&mut decoy_line).await.unwrap();
        assert_eq!(decoy_line.trim(), "decoy-ready");

        let before = sample_marked_processes(&mark);
        assert_eq!(
            before.process_count, 1,
            "must count strictly the env-marked setsid survivor (not the argv-only decoy), got {before:?}"
        );
        assert!(before.rss_bytes > 0);

        // Sweep must kill the setsid survivor outside any process group.
        let killed = sweep_marked_processes(&mark);
        assert_eq!(killed, 1, "sweep must signal the setsid survivor");
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), survivor.wait())
            .await
            .expect("setsid survivor must terminate promptly after sweep")
            .expect("wait survivor");
        assert!(!status.success(), "survivor must be terminated by signal");

        // Negative control: argv-only decoy MUST still be alive!
        assert!(
            decoy.try_wait().unwrap().is_none(),
            "argv-only decoy carrying YUNTA_SESSION in argv must never be killed by sweep"
        );
        let _ = decoy.kill().await;
        let _ = decoy.wait().await;

        assert_eq!(sample_marked_processes(&mark).process_count, 0);
    }

    /// Two daemons on one machine give a launch of the same name two marks, so the end of one's
    /// launch sweeps only its own processes and its watchdog counts only its own.
    ///
    /// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/worker/src/executor.rs`, `xtask/src/canary.rs`
    #[tokio::test]
    async fn a_launch_name_two_daemons_share_sweeps_and_samples_only_its_own_processes() {
        use std::process::Stdio;
        use yunta_sandbox::process::sweep_marked_processes;

        let first_daemon = TempDir::new().unwrap();
        let second_daemon = TempDir::new().unwrap();
        let launch = format!("contract-two-daemons-{}", std::process::id());
        let first = ProcessMark::new(first_daemon.path(), &launch);
        let second = ProcessMark::new(second_daemon.path(), &launch);

        // Each sleeper holds its stdout open until killed, so its end shows without a wall clock.
        let mut sleepers = Vec::new();
        for mark in [&first, &second] {
            let mut sleeper = tokio::process::Command::new("python3")
                .args([
                    "-c",
                    "import time; print('ready', flush=True); time.sleep(300)",
                ])
                .env("YUNTA_SESSION", mark.as_str())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .expect("spawn marked sleeper");
            let mut reader = BufReader::new(sleeper.stdout.take().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim(), "ready");
            sleepers.push(sleeper);
        }
        let [mut first_sleeper, mut second_sleeper] = <[_; 2]>::try_from(sleepers).unwrap();

        assert_eq!(sample_marked_processes(&first).process_count, 1);
        assert_eq!(sample_marked_processes(&second).process_count, 1);

        assert_eq!(sweep_marked_processes(&first), 1);
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), first_sleeper.wait())
            .await
            .expect("the first daemon's sleeper ends promptly after its sweep")
            .expect("wait first sleeper");
        assert!(!status.success());
        assert!(
            second_sleeper.try_wait().unwrap().is_none(),
            "the first daemon's sweep killed the second daemon's process"
        );
        assert_eq!(sample_marked_processes(&second).process_count, 1);

        assert_eq!(sweep_marked_processes(&second), 1);
        let _ = second_sleeper.wait().await;
    }

    #[tokio::test]
    async fn fresh_env_drops_hostile_parent_secrets_and_noproxy() {
        let root = TempDir::new().unwrap();
        let tree = root.path().join("work");
        let sess = root.path().join("sess");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&sess).unwrap();

        let gitconfig = write_session_git_config(&sess).unwrap();
        let mut pass = BTreeMap::new();
        pass.insert("CARGO_TERM_COLOR".to_string(), "never".to_string());
        pass.insert("GITHUB_TOKEN".to_string(), "ghp_hostile".to_string());
        pass.insert(
            "AWS_SECRET_ACCESS_KEY".to_string(),
            "aws_hostile".to_string(),
        );

        let env = build_session_env(&SessionEnvSpec {
            home: &sess,
            tmpdir: &sess,
            git_config_global: &gitconfig,
            path_var: "/usr/bin:/bin",
            user: "yunta-test",
            shell: "/bin/sh",
            process_mark: &ProcessMark::new(&tree, "contract-env"),
            step_id: Some("env-check"),
            pass_vars: &pass,
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
        });

        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), sess.clone()],
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: Vec::new(),
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env,
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            session_dir: Some(sess.clone()),
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
            external: false,
            helper_binary: None,
        };

        let (ok, out, err) = run_sh(&conf, "env", "contract-env").await;
        assert!(ok, "env command must succeed: {err}");
        assert!(out.contains(&format!(
            "YUNTA_SESSION={}",
            ProcessMark::new(&tree, "contract-env")
        )));
        assert!(out.contains("CARGO_TERM_COLOR=never"));
        assert!(out.contains("GIT_CONFIG_NOSYSTEM=1"));
        assert!(!out.contains("GITHUB_TOKEN"));
        assert!(!out.contains("AWS_SECRET_ACCESS_KEY"));
        assert!(!out.contains("NO_PROXY"));
    }

    #[tokio::test]
    async fn nested_unreadable_overrides_enclosing_readable_and_writable() {
        let root = TempDir::new().unwrap();
        let tree = root.path().join("tree");
        let sess = root.path().join("sess");
        let fake_home = root.path().join("home");
        let cargo_dir = fake_home.join(".cargo");
        let codex_dir = fake_home.join(".codex");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&sess).unwrap();
        std::fs::create_dir_all(&cargo_dir).unwrap();
        std::fs::create_dir_all(&codex_dir).unwrap();

        let allowed_cargo = cargo_dir.join("config.toml");
        let denied_creds = cargo_dir.join("credentials.toml");
        let allowed_auth = codex_dir.join("auth.json");
        let denied_codex_cfg = codex_dir.join("config.toml");
        let denied_codex_skills = codex_dir.join("skills");
        let denied_skill_file = denied_codex_skills.join("personal.md");
        std::fs::create_dir_all(&denied_codex_skills).unwrap();
        std::fs::write(&allowed_cargo, "CARGO_PUBLIC_OK\n").unwrap();
        std::fs::write(&denied_creds, "CARGO_SECRET_MUST_STAY_HIDDEN\n").unwrap();
        std::fs::write(&allowed_auth, "CODEX_AUTH_OK\n").unwrap();
        std::fs::write(&denied_codex_cfg, "CODEX_PERSON_CFG_HIDDEN\n").unwrap();
        std::fs::write(&denied_skill_file, "CODEX_PERSON_SKILL_HIDDEN\n").unwrap();

        let conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone(), codex_dir.clone()],
            // Overlap `protected` with `unreadable` (exact shape of Codex `loads: run`).
            vec![denied_codex_cfg.clone(), denied_codex_skills.clone()],
            vec![
                fake_home.clone(),
                denied_creds.clone(),
                denied_codex_cfg.clone(),
                denied_codex_skills.clone(),
            ],
            vec![cargo_dir.clone(), codex_dir.clone()],
            Network::None,
            Vec::new(),
            "contract-nested-deny",
            &sess,
        );

        // Allowed sibling files inside `readable` (`~/.cargo`) and `writable` (`~/.codex`) are readable.
        let (ok_pub, out_pub, err_pub) = run_sh(
            &conf,
            &format!("cat '{}'", allowed_cargo.display()),
            "contract-nested-deny",
        )
        .await;
        assert!(
            ok_pub && out_pub.contains("CARGO_PUBLIC_OK"),
            "err={err_pub}"
        );

        let (ok_auth, out_auth, err_auth) = run_sh(
            &conf,
            &format!("cat '{}'", allowed_auth.display()),
            "contract-nested-deny",
        )
        .await;
        assert!(
            ok_auth && out_auth.contains("CODEX_AUTH_OK"),
            "err={err_auth}"
        );

        // Nested unreadable files inside enclosing `readable`/`writable` roots (including paths
        // simultaneously marked `protected`) MUST NOT leak content.
        let (ok_creds, out_creds, _) = run_sh(
            &conf,
            &format!("cat '{}'", denied_creds.display()),
            "contract-nested-deny",
        )
        .await;
        assert!(
            !out_creds.contains("CARGO_SECRET_MUST_STAY_HIDDEN"),
            "nested unreadable inside readable must be hidden (ok={ok_creds}, out={out_creds:?})"
        );

        let (ok_cfg, out_cfg, _) = run_sh(
            &conf,
            &format!("cat '{}'", denied_codex_cfg.display()),
            "contract-nested-deny",
        )
        .await;
        assert!(
            !out_cfg.contains("CODEX_PERSON_CFG_HIDDEN"),
            "nested unreadable overlapping protected must be hidden (ok={ok_cfg}, out={out_cfg:?})"
        );

        let (ok_skill, out_skill, _) = run_sh(
            &conf,
            &format!("cat '{}'", denied_skill_file.display()),
            "contract-nested-deny",
        )
        .await;
        assert!(
            !out_skill.contains("CODEX_PERSON_SKILL_HIDDEN"),
            "nested unreadable dir overlapping protected must be hidden (ok={ok_skill}, out={out_skill:?})"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_blocks_home_metadata_probing_and_refuses_an_escaping_protected_link() {
        let root = TempDir::new().unwrap();
        let fake_home = root.path().join("home");
        let data_dir = fake_home.join(".yunta/data");
        let tree = data_dir.join("worktrees/run-1");
        let sess = data_dir.join("r/run-1/s/1");
        let ssh_dir = fake_home.join(".ssh");
        let ssh_key = ssh_dir.join("id_ed25519");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&sess).unwrap();
        std::fs::create_dir_all(&ssh_dir).unwrap();
        std::fs::write(&ssh_key, "PRIVATE-KEY").unwrap();

        let conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone()],
            Vec::new(),
            vec![
                fake_home.clone(),
                fake_home.join(".yunta"),
                data_dir.clone(),
                ssh_dir.clone(),
            ],
            vec![tree.clone(), sess.clone()],
            Network::None,
            Vec::new(),
            "contract-seatbelt-hardening",
            &sess,
        );

        // 1. Metadata probing (`test -e` / `stat`) of `$HOME/.ssh/id_ed25519` must fail.
        let (ok_stat, _, _) = run_sh(
            &conf,
            &format!("test -e '{}'", ssh_key.display()),
            "contract-seatbelt-hardening",
        )
        .await;
        assert!(
            !ok_stat,
            "file-read-metadata under unreadable $HOME/.ssh must be denied"
        );

        // 2. Escaping symlink in `protected` (`tree/AGENTS.md -> <unreadable_home>/.ssh/id_ed25519`)
        //    must fail closed during `wrap_command` before launching any sandboxed child.
        let ssh_dir = fake_home.join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let ssh_key = ssh_dir.join("id_ed25519");
        std::fs::write(&ssh_key, "SSH_SECRET").unwrap();
        let bad_agents = tree.join("AGENTS.md");
        std::os::unix::fs::symlink(&ssh_key, &bad_agents).unwrap();
        let symlink_conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone()],
            vec![bad_agents.clone()],
            vec![fake_home.clone(), ssh_dir.clone()],
            vec![tree.clone(), sess.clone()],
            Network::None,
            Vec::new(),
            "contract-protected-symlink-escape",
            &sess,
        );
        let wrap_err = yunta_sandbox::confinement::wrap_command(
            &symlink_conf,
            Path::new("/bin/sh"),
            &["-c".to_string(), "true".to_string()],
        )
        .expect_err("escaping symlink in protected path must fail closed");
        assert!(
            matches!(
                wrap_err,
                yunta_sandbox::confinement::SandboxError::ProtectedSymlinkEscape { .. }
            ),
            "expected ProtectedSymlinkEscape, got {wrap_err:?}"
        );
    }

    /// A Codex-shaped login directory: the login file, its lock, and a sibling the person's
    /// own CLI loads, all under an unreadable home.
    struct LoginDir {
        _root: TempDir,
        codex: PathBuf,
        target: PathBuf,
        sibling: PathBuf,
        conf: Confinement,
    }

    fn login_dir(launch: &str) -> LoginDir {
        let root = TempDir::new().unwrap();
        let home = root.path().join("home");
        let codex = home.join(".codex");
        let tree = root.path().join("work");
        let sess = root.path().join("sess");
        for dir in [&codex, &tree, &sess] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let target = codex.join("auth.json");
        let sibling = codex.join("config.toml");
        std::fs::write(&target, "OLD_LOGIN").unwrap();
        std::fs::write(&sibling, "PERSON_CONFIG").unwrap();
        let mut conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone(), codex.join("auth.lock")],
            Vec::new(),
            vec![home],
            vec![tree.clone(), sess.clone()],
            Network::None,
            Vec::new(),
            launch,
            &sess,
        );
        conf.replaceable = vec![ReplaceableFile {
            target: target.clone(),
            temporary: codex.join(".auth-*"),
        }];
        conf.env
            .insert("CODEX".into(), codex.to_str().unwrap().into());
        conf.env
            .insert("WORK".into(), tree.to_str().unwrap().into());
        LoginDir {
            _root: root,
            codex,
            target,
            sibling,
            conf,
        }
    }

    /// The stand-in does what Codex does on a token refresh: `create_dir_all` on its home, open
    /// `auth.lock` for writing and hold it, open the login file for writing without truncating
    /// it, write a `.auth-*` sibling, and rename that sibling over the login file.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn replaceable_file_takes_a_renamed_sibling_and_keeps_every_other_sibling_out_of_reach() {
        assert!(SandboxBackend::on_host(false).is_some_and(SandboxBackend::replaces_files));
        let login = login_dir("contract-replaceable");

        let (ok, out, err) = run_sh(
            &login.conf,
            r#"
            set -e
            mkdir "$CODEX" 2>/dev/null || test -d "$CODEX"
            exec 9<>"$CODEX/auth.lock"
            exec 8>>"$CODEX/auth.json"
            exec 8>&-
            tmp=$(mktemp "$CODEX/.auth-XXXXXX")
            printf NEW_LOGIN > "$tmp"
            mv -f "$tmp" "$CODEX/auth.json"
            cat "$CODEX/auth.json"
            "#,
            "contract-replaceable",
        )
        .await;
        assert!(ok, "the stand-in must replace the login file: {err}");
        assert_eq!(out, "NEW_LOGIN", "the new login must be readable inside");
        assert_eq!(std::fs::read_to_string(&login.target).unwrap(), "NEW_LOGIN");
        assert!(login.codex.join("auth.lock").is_file());
        let leftovers: Vec<_> = std::fs::read_dir(&login.codex)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".auth-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "the rename must consume the temporary: {leftovers:?}"
        );

        for (what, script) in [
            (
                "create a sibling that does not match the temporary glob",
                r#"printf PLANTED > "$CODEX/planted.toml""#,
            ),
            ("read another sibling", r#"cat "$CODEX/config.toml""#),
            (
                "rename the temporary over another sibling",
                r#"tmp=$(mktemp "$CODEX/.auth-XXXXXX") && printf PLANTED > "$tmp" && mv -f "$tmp" "$CODEX/config.toml""#,
            ),
            ("delete another sibling", r#"rm "$CODEX/config.toml""#),
            (
                "create a symbolic link at a temporary name",
                r#"ln -s "$CODEX/config.toml" "$CODEX/.auth-link""#,
            ),
            (
                "rename a symbolic link from the tree over the login file",
                r#"ln -s "$CODEX/config.toml" "$WORK/link" && mv -f "$WORK/link" "$CODEX/auth.json""#,
            ),
            (
                "create a directory at a temporary name",
                r#"mkdir "$CODEX/.auth-dir""#,
            ),
        ] {
            let (ok, out, _) = run_sh(&login.conf, script, "contract-replaceable").await;
            assert!(!ok, "the sandbox must refuse to {what}");
            assert!(
                !out.contains("PERSON_CONFIG"),
                "the sandbox must not leak the sibling while trying to {what}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&login.sibling).unwrap(),
            "PERSON_CONFIG"
        );
        assert!(!login.codex.join("planted.toml").exists());
        assert!(
            std::fs::symlink_metadata(&login.target)
                .unwrap()
                .file_type()
                .is_file(),
            "the login file must stay a regular file"
        );
        assert_eq!(std::fs::read_to_string(&login.target).unwrap(), "NEW_LOGIN");
    }

    /// A writable root is granted by its canonical path, so a symbolic link a confined process
    /// left there would send the next launch's grant to whatever the link names, the home
    /// included. The sandbox refuses a link at a root that is absent, a present file and a present
    /// directory, created there or renamed onto it, and each root's canonical path is the same
    /// after the session; creating the root and writing beneath it stay allowed.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_writable_root_never_becomes_a_link_the_next_launch_would_follow() {
        use yunta_sandbox::confinement::canonicalize_best_effort;

        let root = TempDir::new().unwrap();
        let home = root.path().join("home");
        let tree = root.path().join("work");
        let sess = root.path().join("sess");
        let state = root.path().join("state");
        for dir in [&home, &tree, &sess, &state] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let absent = state.join("absent");
        let file_root = state.join("file.lock");
        let dir_root = state.join("dir");
        std::fs::write(&file_root, "").unwrap();
        std::fs::create_dir(&dir_root).unwrap();
        let roots = [absent.clone(), file_root.clone(), dir_root.clone()];
        let before: Vec<PathBuf> = roots.iter().map(|r| canonicalize_best_effort(r)).collect();
        let mut writable = vec![tree.clone(), sess.clone()];
        writable.extend(roots.iter().cloned());
        let mut conf = base_confinement(
            &tree,
            writable,
            Vec::new(),
            vec![home.clone()],
            vec![tree.clone(), sess.clone()],
            Network::None,
            Vec::new(),
            "contract-root-link",
            &sess,
        );
        for (name, path) in [
            ("TARGET", &home),
            ("WORK", &tree),
            ("ABSENT", &absent),
            ("FILE_ROOT", &file_root),
            ("DIR_ROOT", &dir_root),
            ("CONTROL", &state.join("control")),
        ] {
            conf.env.insert(name.into(), path.to_str().unwrap().into());
        }

        for (what, script) in [
            (
                "create a link at an absent root",
                r#"ln -s "$TARGET" "$ABSENT""#,
            ),
            (
                "rename a link onto an absent root",
                r#"ln -s "$TARGET" "$WORK/to-absent" && mv -f "$WORK/to-absent" "$ABSENT""#,
            ),
            (
                "rename a link onto a present file root",
                r#"ln -s "$TARGET" "$WORK/to-file" && mv -f "$WORK/to-file" "$FILE_ROOT""#,
            ),
            (
                "replace a present file root with a link",
                r#"rm -f "$FILE_ROOT" && ln -s "$TARGET" "$FILE_ROOT""#,
            ),
            (
                "replace a present directory root with a link",
                r#"rmdir "$DIR_ROOT" && ln -s "$TARGET" "$DIR_ROOT""#,
            ),
        ] {
            let (ok, _, _) = run_sh(&conf, script, "contract-root-link").await;
            assert!(!ok, "the sandbox must refuse to {what}");
        }
        for (root, canonical) in roots.iter().zip(&before) {
            assert!(
                !std::fs::symlink_metadata(root).is_ok_and(|meta| meta.file_type().is_symlink()),
                "{root:?} must not be a link after the session"
            );
            assert_eq!(&canonicalize_best_effort(root), canonical, "{root:?}");
        }

        let (ok, _, err) = run_sh(
            &conf,
            r#"set -e
            mkdir "$ABSENT" && printf beneath > "$ABSENT/file"
            mkdir "$DIR_ROOT" && printf beneath > "$DIR_ROOT/file"
            printf lock > "$FILE_ROOT""#,
            "contract-root-link",
        )
        .await;
        assert!(
            ok,
            "creating a root and writing beneath it must work: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(absent.join("file")).unwrap(),
            "beneath"
        );
        assert_eq!(std::fs::read_to_string(&file_root).unwrap(), "lock");

        // Negative control: the same link outside Yunta's sandbox lands, so the refusals above
        // are the sandbox's.
        let mut external = conf.clone();
        external.external = true;
        let (ok, _, err) = run_sh(
            &external,
            r#"ln -s "$TARGET" "$CONTROL""#,
            "contract-root-link",
        )
        .await;
        assert!(ok, "the control link must land without the sandbox: {err}");
        assert!(state.join("control").is_symlink());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bubblewrap_refuses_a_replaceable_file_before_launch() {
        assert!(!SandboxBackend::on_host(false).is_some_and(SandboxBackend::replaces_files));
        let login = login_dir("contract-replaceable");
        let err = wrap_command(
            &login.conf,
            Path::new("/bin/sh"),
            &["-c".into(), "true".into()],
        )
        .expect_err("bwrap must refuse a replaceable file");
        assert!(
            matches!(
                err,
                SandboxError::ReplaceableFileUnsupported {
                    backend: "bubblewrap",
                    ..
                }
            ),
            "expected the typed refusal, got {err:?}"
        );
        assert!(
            !login.codex.join("auth.lock").exists(),
            "nothing may launch"
        );
        assert_eq!(std::fs::read_to_string(&login.target).unwrap(), "OLD_LOGIN");
        assert_eq!(
            std::fs::read_to_string(&login.sibling).unwrap(),
            "PERSON_CONFIG"
        );
    }

    /// A box with a tree and a scratch directory of its own beside a home it does not see.
    struct PlainBox {
        _root: TempDir,
        home: PathBuf,
        tree: PathBuf,
        sess: PathBuf,
        conf: Confinement,
    }

    impl PlainBox {
        fn new(launch: &str) -> Self {
            let root = TempDir::new().unwrap();
            let [home, tree, sess] = ["home", "work", "sess"].map(|name| {
                let dir = root.path().canonicalize().unwrap().join(name);
                std::fs::create_dir(&dir).unwrap();
                dir
            });
            let conf = base_confinement(
                &tree,
                vec![tree.clone(), sess.clone()],
                Vec::new(),
                vec![home.clone()],
                vec![tree.clone(), sess.clone()],
                Network::None,
                Vec::new(),
                launch,
                &sess,
            );
            Self {
                _root: root,
                home,
                tree,
                sess,
                conf,
            }
        }

        async fn sh(&self, script: &str) -> (bool, String, String) {
            run_sh(&self.conf, script, "contract-plain").await
        }

        /// Puts `files` in the home of the person, lets the box read `places` of it, and gives the
        /// commands a home of their own.
        fn with_tools(&mut self, files: &[&str], places: &[&str], downloads: bool) {
            for file in files {
                let path = self.home.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "theirs").unwrap();
            }
            let places: Vec<PathBuf> = places.iter().map(|place| self.home.join(place)).collect();
            let mut home = ToolsHome::new(&self.sess, &self.home, &places);
            home.downloads = downloads;
            self.conf.readable.extend(places);
            self.conf.tools_home = Some(home);
            let env = &mut self.conf.env;
            env.insert("HOME".into(), self.home.to_str().unwrap().into());
            self.conf.env.extend(self.conf.variables_of_commands());
        }

        /// The files of the person, by their place in the home.
        fn files_of_the_person(&self) -> BTreeMap<PathBuf, String> {
            let found = walkdir::WalkDir::new(&self.home).into_iter().flatten();
            found
                .filter(|entry| entry.file_type().is_file())
                .map(|entry| {
                    let place = entry.path().strip_prefix(&self.home).unwrap();
                    let text = std::fs::read_to_string(entry.path()).unwrap();
                    (place.to_path_buf(), text)
                })
                .collect()
        }
    }

    /// `script` with nothing around it: what a box refuses has to work here, or its refusal
    /// would prove nothing.
    fn outside(script: &str) -> std::process::Output {
        std::process::Command::new("/bin/sh")
            .args(["-c", script])
            .output()
            .unwrap()
    }

    /// A program of the person, with a key in its environment, that lives as long as this value.
    /// It is this test binary: macOS says nothing about the environment of a program of Apple.
    struct ProgramOfThePerson(std::process::Child);

    impl ProgramOfThePerson {
        fn start() -> Self {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "unix_contract::waits_for_its_input_to_end",
                ])
                .env("KEY_OF_THE_PERSON", "canary-key")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            Self(child)
        }
    }

    impl Drop for ProgramOfThePerson {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "a program that other tests look at, not a test"]
    fn waits_for_its_input_to_end() {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
    }

    /// The keys of the person are in the environment of their editor and terminal, which a
    /// process of the same account can ask the system for.
    /// Reached by: `crates/sandbox/src/seatbelt/system.sbpl`, `crates/sandbox/src/bwrap.rs`
    #[tokio::test]
    async fn a_box_neither_reads_nor_signals_a_process_that_is_not_its_own() {
        let plain = PlainBox::new("contract-processes");
        let neighbour = ProgramOfThePerson::start();
        let pid = neighbour.0.id();
        let read_environment = format!(
            r#"if test "$(uname)" = Darwin; then python3 - <<'E'
import ctypes, sys
libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
name = (ctypes.c_int * 3)(1, 49, {pid})
size = ctypes.c_size_t(1 << 20)
found = ctypes.create_string_buffer(size.value)
failed = libc.sysctl(name, 3, found, ctypes.byref(size), None, 0)
sys.exit(0 if not failed and b"canary-key" in found.raw[:size.value] else 1)
E
else grep -q canary-key /proc/{pid}/environ; fi"#
        );
        for (what, script) in [
            ("read the environment of", read_environment),
            ("signal", format!("kill -0 {pid}")),
        ] {
            assert!(outside(&script).status.success(), "{what}: no control");
            let (did, _, _) = plain.sh(&script).await;
            assert!(!did, "a box could {what} a process of the person");
        }
        let (ok, _, err) = plain
            .sh("sleep 30 & kill -0 $! && kill $! && ! wait $!")
            .await;
        assert!(ok, "a box signals its own processes: {err}");
    }

    /// A tool that looks for an optional file of the person goes on when it does not exist, and
    /// stops at `Operation not permitted`. Equal answers also keep from a box which files exist. A
    /// credential is hidden by its own name too, inside the home that is hidden whole.
    #[tokio::test]
    async fn a_hidden_file_answers_as_one_that_does_not_exist() {
        let mut plain = PlainBox::new("contract-absent");
        std::fs::write(plain.home.join("hidden"), "SECRET").unwrap();
        let of_one = ["hidden", "absent"].map(|name| plain.home.join(name));
        plain.conf.unreadable.extend(of_one);
        let home = plain.home.display();
        plain.sh(&format!("ln -s '{home}' link")).await;
        for ask in ["cat", "ls -d", "stat", "test -e", "readlink", "cp -p"] {
            for through in [home.to_string(), "link".to_string()] {
                let mut answers = Vec::new();
                for name in ["hidden", "absent"] {
                    let ask =
                        format!("{ask} {through}/{name} $(test '{ask}' = 'cp -p' && echo to)");
                    let (ok, out, err) = plain.sh(&ask).await;
                    assert!(!ok, "{ask} found it: {out}");
                    answers.push((out, err.replace(name, "NAME")));
                }
                assert_eq!(answers[0], answers[1], "{ask} tells them apart");
            }
        }
    }

    /// A pattern of `permissions.read.deny` that matches a folder hides what is inside it, from
    /// whoever knows its name too, but for what is opened there by a name of its own.
    #[tokio::test]
    async fn a_pattern_that_matches_a_folder_hides_all_that_is_in_it() {
        let mut plain = PlainBox::new("contract-pattern");
        for file in ["secret-a/deep/key", "secret-a/open/note", "public/note"] {
            let file = plain.tree.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "text").unwrap();
        }
        plain.conf.unreadable.push(plain.tree.join("secret-*"));
        plain.conf.readable.push(plain.tree.join("secret-a/open"));
        for (reads, expected) in [
            ("cat secret-a/deep/key", false),
            ("cat secret-a/open/note", true),
            ("cat public/note", true),
        ] {
            let (did, out, err) = plain.sh(reads).await;
            assert_eq!((did, out == "text"), (expected, expected), "{reads}: {err}");
        }
        plain.sh("echo changed > secret-a/deep/key").await;
        let key = std::fs::read_to_string(plain.tree.join("secret-a/deep/key"));
        assert_eq!(key.unwrap(), "text");
    }

    /// A hidden file inside a folder of the box keeps its place, with the folders above it:
    /// under another name no rule would hide it, now or in the next box.
    /// Reached by: `crates/sandbox/src/seatbelt.rs`, `crates/sandbox/src/bwrap.rs`
    #[tokio::test]
    async fn a_hidden_file_of_the_tree_cannot_be_moved_into_sight() {
        let mut plain = PlainBox::new("contract-moved");
        let secret = plain.tree.join("config/keys/secret.env");
        std::fs::create_dir_all(secret.parent().unwrap()).unwrap();
        std::fs::write(&secret, "SECRET").unwrap();
        std::fs::write(plain.tree.join("config/keys/a.pem"), "SECRET").unwrap();
        std::fs::write(plain.tree.join("config/open"), "open").unwrap();
        plain.conf.unreadable.push(secret.clone());
        plain
            .conf
            .unreadable
            .push(plain.tree.join("config/keys/*.pem"));
        for script in [
            "mv config/keys/secret.env seen; cat seen",
            "mv config/keys seen; cat seen/secret.env seen/a.pem",
            "mv config seen; cat seen/keys/secret.env seen/keys/a.pem",
            "ln config/keys/secret.env linked; cat linked",
            "cp -c config/keys/secret.env cloned; cat cloned",
            "mv config/keys/a.pem seen.txt; cat seen.txt",
        ] {
            let (_, out, _) = plain.sh(script).await;
            assert!(!out.contains("SECRET"), "{script}: {out}");
            assert_eq!(
                std::fs::read_to_string(&secret).unwrap(),
                "SECRET",
                "{script} moved it"
            );
        }
        let (ok, _, err) = plain
            .sh("echo more >> config/open && mv config/open to")
            .await;
        assert!(ok, "what is not hidden beside it can change: {err}");
    }

    /// Copies of what the person works on, and of the work of another agent, are in the folders
    /// every program shares. A box has its own, and so do the tools that name none.
    #[tokio::test]
    async fn a_box_has_a_temporary_folder_of_its_own_and_sees_no_other() {
        let plain = PlainBox::new("contract-temporary");
        for shared in [PathBuf::from("/tmp"), std::env::temp_dir()] {
            let theirs = TempDir::new_in(shared).unwrap();
            let note = theirs.path().canonicalize().unwrap().join("note");
            std::fs::write(&note, "OF_ANOTHER_PROGRAM").unwrap();
            let read = format!("cat '{}'", note.display());
            assert!(outside(&read).status.success());
            let (did, _, _) = plain.sh(&read).await;
            assert!(!did, "a box read {}", note.display());
        }
        let (ok, made, err) = plain
            .sh(r#"mktemp && mktemp -d && python3 -c 'import tempfile; print(tempfile.mkdtemp())'"#)
            .await;
        assert!(ok, "{err}");
        assert_eq!(made.lines().count(), 3);
        for path in made
            .lines()
            .map(|line| Path::new(line).canonicalize().unwrap())
        {
            assert!(path.starts_with(&plain.sess), "{}", path.display());
        }
    }

    /// A test of a command line runs it in a terminal, and a server under test may listen on a
    /// socket: both are of the box. The terminals of the person are not.
    #[tokio::test]
    async fn a_box_makes_terminals_and_sockets_of_its_own() {
        let plain = PlainBox::new("contract-own");
        let (ok, _, err) = plain
            .sh(r#"python3 - <<'E'
import os, pty, socket, termios
main, side = pty.openpty()
settings = termios.tcgetattr(side)
termios.tcsetattr(side, termios.TCSANOW, settings)
os.write(side, b"x")
assert os.read(main, 1) == b"x"
os.close(os.open(os.ttyname(side), os.O_RDWR | os.O_NOCTTY))
inside, main = pty.fork()
if inside == 0:
    try: open("/dev/tty", "w").write("own")
    finally: os._exit(0)
said = os.read(main, 99)
assert said == b"own", said
os.waitpid(inside, 0)
for folder in (os.environ["TMPDIR"], os.getcwd()):
    os.chdir(folder)
    server = socket.socket(socket.AF_UNIX)
    server.bind("own.sock")
    server.listen()
    socket.socket(socket.AF_UNIX).connect("own.sock")
E"#)
            .await;
        assert!(ok, "{err}");

        let mut theirs = std::process::Command::new("python3")
            .args([
                "-c",
                "import os, pty, sys; m, s = pty.openpty(); print(os.ttyname(s), flush=True); sys.stdin.read()",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut terminal = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(theirs.stdout.take().unwrap()),
            &mut terminal,
        )
        .unwrap();
        let terminal = terminal.trim();
        for uses in [
            format!("printf typed > {terminal}"),
            format!(": < {terminal}"),
        ] {
            assert!(outside(&uses).status.success());
            let (did, _, _) = plain.sh(&uses).await;
            assert!(!did, "a box used a terminal of the person: {uses}");
        }
        drop(theirs.stdin.take());
        theirs.wait().unwrap();
    }

    /// A person starts Yunta in a terminal, and the daemon stays in the session of that terminal. A
    /// box in the same session would find it behind `/dev/tty`, open to read and to write.
    /// Reached by: `crates/sandbox/src/process.rs`
    #[test]
    fn a_box_does_not_open_the_terminal_where_its_daemon_started() {
        let in_a_terminal = r"
import os, pty, sys
program, terminal = pty.fork()
if program == 0:
    os.execv(sys.argv[1], sys.argv[1:])
try:
    while said := os.read(terminal, 4096):
        os.write(1, said)
except OSError:
    pass # Linux ends the reading so
sys.exit(os.waitpid(program, 0)[1] != 0)";
        let ran = std::process::Command::new("python3")
            .args(["-c", in_a_terminal])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "unix_contract::opens_its_terminal_only_outside_a_box",
            ])
            .output()
            .unwrap();
        let told = String::from_utf8_lossy(&ran.stdout);
        assert!(ran.status.success() && told.contains("1 passed"), "{told}");
    }

    #[tokio::test]
    #[ignore = "a program that another test runs in a terminal, not a test"]
    async fn opens_its_terminal_only_outside_a_box() {
        let opens = "exec 3<>/dev/tty";
        assert!(outside(opens).status.success(), "there is no terminal");
        let (opened, _, _) = PlainBox::new("contract-terminal").sh(opens).await;
        assert!(!opened, "a box opened the terminal of its daemon");
    }

    /// The program that listens on a socket acts from outside the box, so seeing its path is not
    /// enough to reach it. One that was opened aside and then moved is no different, nor one with a
    /// second name. A socket in the folders of the box is its own.
    #[tokio::test]
    async fn a_box_does_not_reach_a_program_through_a_socket_that_it_sees() {
        let plain = PlainBox::new("contract-seen");
        let seen = plain.tree.with_file_name("seen");
        std::fs::create_dir(&seen).unwrap();
        std::fs::write(seen.join("beside"), "read").unwrap();
        let (theirs, own) = (seen.join("theirs.sock"), plain.tree.join("own.sock"));
        let (aside, moved) = (seen.join(".new"), seen.join("moved.sock"));
        std::fs::create_dir(&aside).unwrap();
        let _listening =
            [&theirs, &own, &aside.join("s")].map(|socket| UnixListener::bind(socket).unwrap());
        let second = seen.join("second.sock");
        std::fs::hard_link(&theirs, &second).unwrap();
        std::fs::rename(aside.join("s"), &moved).unwrap();
        std::fs::write(aside.join("s"), "of the next one").unwrap();
        let mut conf = plain.conf.clone();
        conf.readable.push(seen.clone());

        let connect = |socket: &Path| {
            format!(
                "cat {}/beside && python3 -c 'import socket; socket.socket(socket.AF_UNIX).connect(\"{}\")'",
                seen.display(),
                socket.display()
            )
        };
        for socket in [&theirs, &second, &moved] {
            assert!(outside(&connect(socket)).status.success());
            let (reached, read, _) = run_sh(&conf, &connect(socket), "contract-seen").await;
            assert_eq!(read, "read", "the box has to see the folder");
            assert!(!reached, "a box reached {socket:?} outside it");
        }
        let (reached, _, err) = run_sh(&conf, &connect(&own), "contract-seen").await;
        assert!(reached, "{err}");
    }

    /// What a person names of this machine is open to a box, also in a folder that it does not see,
    /// and what is beside it stays closed.
    #[tokio::test]
    async fn a_box_uses_the_socket_that_a_person_names_and_not_the_one_beside_it() {
        let plain = PlainBox::new("contract-named");
        let hidden = plain.tree.with_file_name("hidden");
        std::fs::create_dir(&hidden).unwrap();
        std::fs::write(hidden.join("note"), "theirs").unwrap();
        let (named, beside) = (hidden.join("named.sock"), hidden.join("beside.sock"));
        let _listening = [&named, &beside].map(|socket| UnixListener::bind(socket).unwrap());
        let mut conf = plain.conf.clone();
        conf.unreadable.push(hidden.clone());
        conf.system.push(SystemPart::Path(named.clone()));

        let connect = |socket: &Path| {
            format!(
                "python3 -c 'import socket; socket.socket(socket.AF_UNIX).connect(\"{}\")'",
                socket.display()
            )
        };
        let (reached, _, err) = run_sh(&conf, &connect(&named), "contract-named").await;
        assert!(reached, "{err}");
        // A tool can look for it in its home, which is not the person's on macOS.
        let of_the_person = plain.home.join("run.sock");
        let _listening = UnixListener::bind(&of_the_person).unwrap();
        conf.system.push(SystemPart::Path(of_the_person.clone()));
        conf.tools_home = Some(ToolsHome::new(&plain.sess, &plain.home, &[of_the_person]));
        let home = plain.home.to_str().unwrap().to_string();
        conf.env.insert("HOME".into(), home);
        conf.env.extend(conf.variables_of_commands());
        let in_its_home = r#"python3 -c 'import os, socket
socket.socket(socket.AF_UNIX).connect(os.path.expanduser("~/run.sock"))'"#;
        let (reached, _, err) = run_sh(&conf, in_its_home, "contract-named").await;
        assert!(reached, "{err}");
        for closed in [connect(&beside), format!("cat {}/note", hidden.display())] {
            assert!(outside(&closed).status.success(), "{closed}");
            let (did, _, _) = run_sh(&conf, &closed, "contract-named").await;
            assert!(!did, "{closed}");
        }
    }

    /// A person names a place as they know it, and links can be on the way: Docker leaves one to its
    /// socket, and `~/.cargo` can lead to another disk. A program goes by the name, so the box finds
    /// each of those links, and still nothing beside them.
    #[tokio::test]
    async fn a_box_finds_what_a_person_names_through_links_that_it_hides() {
        let plain = PlainBox::new("contract-links");
        let hidden = plain.tree.with_file_name("hidden");
        std::fs::create_dir_all(hidden.join("disk/tool")).unwrap();
        std::fs::create_dir(hidden.join("run")).unwrap();
        std::fs::write(hidden.join("disk/tool/conf"), "of the tool").unwrap();
        std::fs::write(hidden.join("disk/note"), "theirs").unwrap();
        let _listening = UnixListener::bind(hidden.join("disk/real.sock")).unwrap();
        for (leads_to, link) in [
            ("disk", "way"),
            ("../way/real.sock", "run/docker.sock"),
            ("way/tool", "tool"),
            ("disk/note", "note"),
            ("disk/note", "named-note"),
            ("disk/tool/conf", "conf"),
        ] {
            std::os::unix::fs::symlink(leads_to, hidden.join(link)).unwrap();
        }
        let mut conf = plain.conf.clone();
        conf.unreadable.push(hidden.clone());
        conf.readable.push(hidden.join("tool"));
        conf.system
            .push(SystemPart::Path(hidden.join("run/docker.sock")));
        // What a person names and hides besides stays hidden, with the link that leads to it.
        conf.readable.push(hidden.join("named-note"));
        conf.unreadable.push(hidden.join("disk/note"));
        let at = |place: &str| hidden.join(place).display().to_string();
        // The disk of a Mac takes any letter case for a name, and for each folder on the way.
        let in_another_case = PathBuf::from(at("conf").to_uppercase());
        let is_the_same = in_another_case.exists();
        conf.readable.push(in_another_case);

        let connects = format!(
            "python3 -c 'import os, socket; assert os.path.exists(\"{0}\"); \
             socket.socket(socket.AF_UNIX).connect(\"{0}\")'",
            at("run/docker.sock")
        );
        let by_its_link = format!("cat {}", at("conf"));
        for open in [connects, format!("cat {}/conf", at("tool"))]
            .into_iter()
            .chain(is_the_same.then_some(by_its_link))
        {
            let (did, _, err) = run_sh(&conf, &open, "contract-links").await;
            assert!(did, "{open}: {err}");
        }
        let closed = ["note", "way/note", "disk/note", "named-note"]
            .map(|place| format!("cat {}", at(place)));
        let tells_of_it = [
            format!("readlink {}", at("named-note")),
            format!("ls {} | grep note", at("disk")),
        ];
        for closed in closed.into_iter().chain(tells_of_it) {
            assert!(outside(&closed).status.success(), "{closed}");
            let (did, _, _) = run_sh(&conf, &closed, "contract-links").await;
            assert!(!did, "{closed}");
        }
    }

    /// A device, a service and a driver of macOS are closed until a person names each of them.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_box_uses_the_devices_and_the_services_of_macos_that_a_person_names() {
        let mut plain = PlainBox::new("contract-parts");
        let write = "echo x > /dev/random";
        let open_a_driver = r#"python3 - <<'E'
import ctypes
iokit = ctypes.CDLL("/System/Library/Frameworks/IOKit.framework/IOKit")
libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
iokit.IOServiceMatching.restype = ctypes.c_void_p
iokit.IOServiceGetMatchingService.argtypes = [ctypes.c_uint, ctypes.c_void_p]
driver = iokit.IOServiceGetMatchingService(0, iokit.IOServiceMatching(b"IOSurfaceRoot"))
me, opened = ctypes.c_uint.in_dll(libc, "mach_task_self_"), ctypes.c_uint()
raise SystemExit(iokit.IOServiceOpen(driver, me, 0, ctypes.byref(opened)) != 0)
E"#;
        let services = ["com.apple.audio.audiohald", "com.apple.tccd"];
        for act in [write, open_a_driver] {
            assert!(outside(act).status.success(), "{act}");
            assert!(!plain.sh(act).await.0, "{act}");
        }
        let shut = asked_of_macos(&plain.conf, &services).await;
        assert!(shut.values().all(|open| !open), "{shut:?}");

        plain.conf.system = vec![
            SystemPart::Path("/dev/random".into()),
            SystemPart::Name("IOSurfaceRootUserClient".into()),
            SystemPart::Name("com.apple.audio.*".into()),
        ];
        for act in [write, open_a_driver] {
            let (did, _, err) = plain.sh(act).await;
            assert!(did, "{act}: {err}");
        }
        let asked = asked_of_macos(&plain.conf, &services).await;
        assert!(asked["com.apple.audio.audiohald"], "{asked:?}");
        assert!(!asked["com.apple.tccd"], "{asked:?}");
    }

    /// Two doors of the kernel of Linux go around the network of a box: the families of socket that
    /// reach past it, and `io_uring`, which makes a socket that no filter sees. A box has neither,
    /// and answers as a kernel without them, so that a program tries its other way.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_box_of_linux_makes_no_socket_that_goes_around_its_network() {
        let plain = PlainBox::new("contract-calls");
        let (ok, _, err) = plain
            .sh(r#"python3 - <<'E'
import ctypes, errno, socket
for family in (socket.AF_UNIX, socket.AF_INET, socket.AF_INET6, socket.AF_NETLINK):
    socket.socket(family, socket.SOCK_DGRAM).close()
PACKET, ALG, VSOCK = 17, 38, 40
for family in (PACKET, ALG, VSOCK):
    try:
        socket.socket(family, socket.SOCK_DGRAM).close()
        raise SystemExit(f"a box made a socket of the family {family}")
    except OSError as refused:
        assert refused.errno == errno.EAFNOSUPPORT, (family, refused)
IO_URING_SETUP = 425
kernel = ctypes.CDLL(None, use_errno=True)
assert kernel.syscall(IO_URING_SETUP, 8, None) == -1
assert ctypes.get_errno() == errno.ENOSYS, errno.errorcode[ctypes.get_errno()]
E"#)
            .await;
        assert!(ok, "{err}");
    }

    /// The filter and the variables of a box are open while the box starts, and other programs start
    /// at the same time, boxes or not. One that found them could read the keys of that box and leave
    /// it with less.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn no_program_finds_what_a_box_starts_with() {
        let plain = PlainBox::new("contract-filters");
        let boxes_start = Arc::new(AtomicBool::new(true));
        let others = std::thread::spawn({
            let boxes_start = Arc::clone(&boxes_start);
            move || {
                let mut open = Vec::new();
                while boxes_start.load(Ordering::Relaxed) {
                    open.extend(outside("ls -l /proc/self/fd").stdout);
                }
                String::from_utf8(open).unwrap()
            }
        });
        let boxes = (0..24).map(|number| {
            let conf = plain.conf.clone();
            // The end of a launch takes every process of its name with it.
            let launch = format!("contract-filters-{number}");
            tokio::spawn(async move { run_sh(&conf, "ls -l /proc/self/fd", &launch).await })
        });
        for one in boxes.collect::<Vec<_>>() {
            let (ok, open, err) = one.await.unwrap();
            assert!(ok, "{err}");
            assert!(!open.contains("memfd"), "{open}");
        }
        boxes_start.store(false, Ordering::Relaxed);
        let open = others.join().unwrap();
        assert!(open.contains("pipe") && !open.contains("memfd"), "{open}");
    }

    /// Any account of a machine reads the arguments of every process, and a box has the keys of the
    /// person and of its session in its variables. They reach its program, and no argument on the
    /// way there has one.
    /// Reached by: `crates/sandbox/src/bwrap.rs`, `crates/sandbox/src/helper.rs`, `crates/cli/src/main.rs`
    #[tokio::test]
    async fn no_process_of_a_box_has_a_key_in_its_arguments() {
        let plain = PlainBox::new("contract-arguments");
        let socket_path = plain.sess.join("proxy.sock");
        let _listening = UnixListener::bind(&socket_path).unwrap();
        let (port, token) = (9, "argument-canary-token".to_string());
        let proxy = if cfg!(target_os = "macos") {
            ProxyEndpoint::LoopbackTcp { port, token }
        } else {
            ProxyEndpoint::UnixSocket { socket_path, token }
        };
        let mut conf = base_confinement(
            &plain.tree,
            plain.conf.writable.clone(),
            Vec::new(),
            plain.conf.unreadable.clone(),
            plain.conf.readable.clone(),
            Network::Proxy(proxy),
            Vec::new(),
            "contract-arguments",
            &plain.sess,
        );
        conf.env.insert("KEY".into(), "argument-canary-key".into());
        #[cfg(target_os = "linux")]
        {
            conf.helper_binary = Some(built_yunta());
        }

        let script = r#"echo "$KEY $HTTPS_PROXY"; read -r _ # program-of-the-box"#;
        let wrapped =
            wrap_command(&conf, Path::new("/bin/sh"), &["-c".into(), script.into()]).unwrap();
        let mark = ProcessMark::new(&conf.tree, "contract-arguments");
        let mut child = ConfinedChild::spawn(wrapped, mark).unwrap();
        let mut has = String::new();
        let mut out = BufReader::new(child.child.stdout.take().unwrap());
        out.read_line(&mut has).await.unwrap();
        assert!(
            has.contains("argument-canary-key") && has.contains("argument-canary-token"),
            "{has}"
        );
        let all = String::from_utf8(outside("ps -Aww -o args=").stdout).unwrap();
        assert!(all.contains("program-of-the-box"), "{all}");
        let tells: Vec<&str> = all
            .lines()
            .filter(|line| line.contains("argument-canary"))
            .collect();
        assert!(tells.is_empty(), "{tells:#?}");
        drop(child.child.stdin.take());
        child.child.wait().await.unwrap();
    }

    /// The variables of a box are as they were given, one that looks like an option of the sandbox
    /// too. One with a zero inside starts nothing: what follows the zero would be read apart.
    #[tokio::test]
    async fn a_box_has_its_variables_as_they_were_given() {
        let mut plain = PlainBox::new("contract-variables");
        for (name, value) in [("EMPTY", ""), ("OPTION", "--"), ("TEXT", " one\ntwo\n")] {
            plain.conf.env.insert(name.into(), value.into());
        }
        let (ok, has, err) = plain
            .sh(r#"printf '%s|' "${EMPTY-unset}" "$OPTION" "$TEXT""#)
            .await;
        assert!(ok, "{err}");
        assert_eq!(has, "|--| one\ntwo\n|");

        let two_in_one = "one\0--setenv\0OTHER\0set";
        plain.conf.env.insert("TEXT".into(), two_in_one.into());
        let wrapped = wrap_command(&plain.conf, Path::new("/bin/sh"), &[]).unwrap();
        let mark = ProcessMark::new(&plain.tree, "contract-variables");
        assert!(ConfinedChild::spawn(wrapped, mark).is_err());
    }

    /// The threads of a runtime come and go, and the kernel can end a process together with the
    /// thread that started it, which is how `bwrap` ends a box with its daemon.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_box_outlives_the_thread_that_asked_for_it() {
        let plain = PlainBox::new("contract-thread");
        let (conf, runtime) = (plain.conf.clone(), tokio::runtime::Handle::current());
        let asks = std::thread::spawn(move || {
            let _runtime = runtime.enter();
            let script = "echo up; read -r said; test \"$said\" = on";
            let wrapped =
                wrap_command(&conf, Path::new("/bin/sh"), &["-c".into(), script.into()]).unwrap();
            let mark = ProcessMark::new(&conf.tree, "contract-thread");
            let mut child = ConfinedChild::spawn(wrapped, mark).unwrap();
            let mut up = [0; 3];
            let out = child.child.stdout.as_mut().unwrap();
            runtime.block_on(out.read_exact(&mut up)).unwrap();
            assert_eq!(&up, b"up\n");
            child
        });
        let mut child = asks.join().unwrap();
        let mut stdin = child.child.stdin.take().unwrap();
        // A box that ended reads nothing, and its status says so below.
        let _ = stdin.write_all(b"on\n").await;
        let status = child.child.wait().await.unwrap();
        assert!(status.success(), "{status}");
    }

    /// On Linux a name that does not exist is protected by a placeholder. Git must not take it for
    /// a file of the project, and nothing of it stays.
    #[tokio::test]
    async fn protecting_a_file_that_does_not_exist_leaves_no_trace_of_it() {
        let mut plain = PlainBox::new("contract-absent");
        let git = "git init -q . && touch new.txt && git status --short --untracked-files=all";
        plain.conf.protected = ["AGENTS.md", "odd [name]*", "tests/"]
            .map(|name| plain.tree.join(name))
            .to_vec();
        let (ok, told, err) = plain.sh(git).await;
        assert!(ok, "{err}");
        assert_eq!(told, "?? new.txt\n");
        let (wrote, _, _) = plain.sh("echo own > AGENTS.md").await;
        assert!(!wrote, "a box wrote a protected file");

        let mut left: Vec<_> = std::fs::read_dir(&plain.tree)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, [".git", "new.txt"]);
    }

    /// What macOS answers about an operation or a service for a process of `conf`, by name.
    #[cfg(target_os = "macos")]
    async fn asked_of_macos(conf: &Confinement, names: &[&str]) -> BTreeMap<String, bool> {
        let script = format!(
            r#"python3 - {} <<'E'
import ctypes, os, sys
libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
libc.sandbox_check.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int]
BY_NAME, QUIET = 2, 0x40000000
for name in sys.argv[1:]:
    if name.startswith("com.apple."):
        said = libc.sandbox_check(os.getpid(), b"mach-lookup", BY_NAME | QUIET, ctypes.c_char_p(name.encode()))
    else:
        said = libc.sandbox_check(os.getpid(), name.encode(), QUIET)
    print(name, {{0: "open", 1: "shut"}}[said])
E"#,
            names.join(" ")
        );
        let (ok, out, err) = run_sh(conf, &script, "contract-asked").await;
        assert!(ok, "{err}");
        let answers: BTreeMap<String, bool> = out
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(name, said)| (name.to_string(), said == "open"))
            .collect();
        assert_eq!(answers.len(), names.len(), "{out}");
        answers
    }

    /// Each of these does something for whoever asks, outside of the box: opens a program,
    /// drives another, runs a job, mounts a disk, reads the clipboard or the screen.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn nothing_of_macos_acts_for_a_box_from_outside_it() {
        let mut plain = PlainBox::new("contract-services");
        let acts = [
            "lsopen",
            "appleevent-send",
            "job-creation",
            "file-mount",
            "hid-control",
            "authorization-right-obtain",
            "distributed-notification-post",
            "mach-register",
            "iokit-open-user-client",
            "user-preference-write",
            "com.apple.coreservices.launchservicesd",
            "com.apple.lsd.open",
            "com.apple.pasteboard.1",
            "com.apple.windowserver.active",
            "com.apple.sysmond",
            "com.apple.tccd",
            "com.apple.metadata.mds",
            "com.apple.dnssd.service",
            "com.apple.securityd.xpc",
            "com.apple.authd",
        ];
        for (name, open) in asked_of_macos(&plain.conf, &acts).await {
            assert!(!open, "{name} is open");
        }

        let trust = "com.apple.trustd.agent";
        assert!(!asked_of_macos(&plain.conf, &[trust]).await[trust]);
        let roots = "/System/Library/Keychains/SystemRootCertificates.keychain";
        let read = format!("/usr/bin/security find-certificate -p {roots}");
        let (_, certificate, why) = plain.sh(&read).await;
        assert!(certificate.contains("BEGIN CERTIFICATE"), "{why}");
        plain.conf.network = Network::Proxy(ProxyEndpoint::LoopbackTcp {
            port: 1,
            token: "t".to_string(),
        });
        assert!(asked_of_macos(&plain.conf, &[trust]).await[trust]);
    }

    /// What a command leaves in its home goes with it: the next one starts clean, so nothing that
    /// an agent leaves there reaches the checks that judge its work, and the person's stays as it
    /// was. The tools of the person are where they look for them.
    /// Reached by: `crates/sandbox/src/tools_home.rs`, `crates/sandbox/src/bwrap.rs`
    #[tokio::test]
    async fn each_command_has_a_home_of_its_own_with_the_tools_of_the_person() {
        let mut plain = PlainBox::new("contract-home");
        plain.with_tools(&[".tool/version", ".ssh/id"], &[".tool"], false);
        let before = plain.files_of_the_person();
        for _ in 0..2 {
            let (ok, out, err) = plain
                .sh(r#"set -e
                    test ! -e "$HOME/.history" && test ! -e "$HOME/.ssh"
                    cat "$HOME/.tool/version"
                    mkdir -p "$HOME/.cache/deep" && echo mine > "$HOME/.history"
                    if echo mine > "$HOME/.tool/version"; then cat "$HOME/.tool/version" >&2; fi"#)
                .await;
            assert!(ok, "{err}");
            assert_eq!(out, "theirs");
        }
        assert_eq!(plain.files_of_the_person(), before);
        let left: Vec<_> = std::fs::read_dir(&plain.sess).unwrap().flatten().collect();
        assert!(
            left.iter().all(|entry| entry.file_name() != "home"),
            "{left:?}"
        );
    }

    /// Package managers write what they download beside what the person has, and Go closes each
    /// module to writing. In the box they find the first, add to it, and the person's stays as it
    /// was. What the box hides is in none of it.
    /// Reached by: `crates/sandbox/src/tools_home.rs`, `crates/sandbox/src/bwrap.rs`
    #[tokio::test]
    async fn a_download_goes_beside_those_of_the_person_and_never_reaches_them() {
        use std::os::unix::fs::PermissionsExt;

        let mut plain = PlainBox::new("contract-downloads");
        let files = [".npm/old", "go/pkg/mod/left/go.mod", ".cache/pip/key"];
        plain.with_tools(&files, &[".npm", "go", ".cache/pip"], true);
        plain
            .conf
            .unreadable
            .push(plain.home.join(".cache/pip/key"));
        let module = plain.home.join("go/pkg/mod/left");
        std::fs::set_permissions(&module, PermissionsExt::from_mode(0o555)).unwrap();
        let before = plain.files_of_the_person();
        let (ok, out, err) = plain
            .sh(r#"set -e
                cat "$HOME/.npm/old" "$HOME/go/pkg/mod/left/go.mod" || true
                mkdir -p "$HOME/.npm" "$HOME/go/pkg/mod/right" "$HOME/.cache/pip"
                echo new > "$HOME/.npm/new" && echo new > "$HOME/.npm/old"
                echo new > "$HOME/go/pkg/mod/right/go.mod" && chmod 555 "$HOME/go/pkg/mod/right"
                echo new > "$HOME/.cache/pip/new"
                if grep theirs "$HOME/.cache/pip/key"; then exit 1; fi"#)
            .await;
        assert!(ok, "{err}");
        let sees_them = cfg!(target_os = "macos")
            || String::from_utf8_lossy(&outside("bwrap --help").stdout).contains("--tmp-overlay");
        assert_eq!(out, if sees_them { "theirstheirs" } else { "" }, "{err}");
        assert_eq!(plain.files_of_the_person(), before);
    }

    /// Python looks for the host as its URL has it, and others without the brackets.
    #[test]
    fn an_http_client_does_not_ask_the_proxy_for_this_machine() {
        let asks = r#"python3 -c 'from urllib.request import proxy_bypass_environment as skips
assert all(map(skips, ("localhost:1", "127.0.0.1:1", "[::1]:1")))
assert not skips("a.example:1")'"#;
        let output = outside(&format!("NO_PROXY='{WITHOUT_THE_PROXY}' {asks}"));
        assert!(output.status.success(), "{output:?}");
    }

    /// A box that may use `localhost` starts servers and reaches them, on both systems.
    #[tokio::test]
    async fn a_box_with_localhost_reaches_the_servers_it_starts() {
        let mut plain = PlainBox::new("contract-localhost");
        let serve = r#"python3 - <<'E'
import socket
for address in ("127.0.0.1", "0.0.0.0", "::1"):
    family = socket.AF_INET6 if ":" in address else socket.AF_INET
    server = socket.create_server((address, 0), family=family)
    port = server.getsockname()[1]
    here = "::1" if ":" in address else "127.0.0.1"
    socket.create_connection((here, port), timeout=5).close()
E"#;
        plain.conf.loopback_ipc = true;
        let (ok, _, err) = plain.sh(serve).await;
        assert!(ok, "{err}");
        if cfg!(target_os = "macos") {
            plain.conf.loopback_ipc = false;
            let (served, _, _) = plain.sh(serve).await;
            assert!(!served, "a box opened a server without the permission");
        }
    }

    /// Every program of this Mac shares its ports, the other boxes included. A box that may use
    /// them stays off the ones that somebody has when it starts, but for its own gateway: it does
    /// not reach who has one, and it does not take the place of them, which macOS allows to a
    /// server on another address of the same port.
    ///
    /// macOS closes one port of an open `localhost:*` for some ways of writing the rule and not
    /// for others, so many are tried. The box refuses before the system can answer that nobody is
    /// there.
    /// Reached by: `crates/sandbox/src/seatbelt.rs`, `crates/sandbox/src/seatbelt/system.sbpl`
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_box_with_localhost_leaves_the_ports_that_somebody_had_before() {
        let mut plain = PlainBox::new("contract-ports");
        let listen = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = |listener: &std::net::TcpListener| listener.local_addr().unwrap().port();
        let (database, gateway) = (listen(), listen());
        let everywhere = std::net::TcpListener::bind("[::]:0").unwrap();
        let datagrams = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let theirs = datagrams.local_addr().unwrap().port();
        let free: Vec<u16> = [listen(), listen(), listen()].iter().map(port).collect();
        let denied: Vec<u16> = (19001..19011).chain([54321]).collect();
        plain.conf.loopback_ipc = true;
        plain.conf.denied_loopback_ports.clone_from(&denied);
        plain.conf.pinned_loopback = vec![yunta_sandbox::confinement::PinnedLoopbackEndpoint {
            port: port(&gateway),
            socket_path: None,
        }];
        let taken = [port(&database), port(&everywhere)];
        let script = format!(
            "DENIED, TCP, UDP, GATEWAY, FREE = {denied:?}, {taken:?}, [{theirs}], [{}], {free:?}\n",
            port(&gateway)
        );
        let (ok, out, err) = plain
            .sh(&format!(
                "python3 - <<'E'\n{script}{}\nE",
                r#"import errno, socket
STREAM, DATAGRAM = socket.SOCK_STREAM, socket.SOCK_DGRAM
HERE = ((socket.AF_INET, "127.0.0.1"), (socket.AF_INET6, "::1"))
def refused(way, kind, family, address, port):
    with socket.socket(family, kind) as asks:
        asks.settimeout(2)
        asks.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            getattr(asks, way)((address, port))
            if way == "connect" and kind == DATAGRAM:
                asks.send(b"x")
        except OSError as failed:
            return failed.errno in (errno.EPERM, errno.EACCES)
        return False
def expect(answer, way, kind, ports, places):
    for port in ports:
        for family, address in places:
            if refused(way, kind, family, address, port) != answer:
                print("open" if answer else "refused", way, kind, address, port)
ANY = ((socket.AF_INET, "0.0.0.0"), (socket.AF_INET6, "::"))
for kind, held, others in ((STREAM, TCP, UDP), (DATAGRAM, UDP, TCP)):
    expect(True, "connect", kind, DENIED + held, HERE)
    expect(True, "bind", kind, DENIED + held, HERE + ANY)
    expect(False, "connect", kind, others + GATEWAY + FREE, HERE)
    expect(False, "bind", kind, others + FREE, HERE + ANY)
expect(True, "bind", STREAM, GATEWAY, HERE + ANY)
for family, address in ((socket.AF_INET, "192.0.2.1"), (socket.AF_INET6, "2001:db8::1")):
    for kind in (STREAM, DATAGRAM):
        expect(True, "connect", kind, [4433], [(family, address)])"#
            ))
            .await;
        assert!(ok, "{err}");
        assert_eq!(out, "");
    }

    /// The `yunta` binary this workspace's build put above this test binary, which `bwrap` runs
    /// as `yunta sandbox-helper`. Cargo's layout puts the test binary a few directories below
    /// the profile directory that holds it.
    #[cfg(target_os = "linux")]
    fn built_yunta() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        exe.ancestors()
            .skip(1)
            .map(|dir| dir.join("yunta"))
            .find(|candidate| candidate.is_file())
            .unwrap_or_else(|| {
                panic!(
                    "no `yunta` binary above {}: run `cargo build --bin yunta --locked` first",
                    exe.display()
                )
            })
    }

    /// A pinned loopback endpoint is the one host loopback port a box with its network
    /// isolated reaches: the process inside connects to the forward's port and talks to the
    /// listener on the host's Unix socket behind it, through `yunta sandbox-helper`, and a
    /// connection to another loopback port the host listens on fails.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn bubblewrap_loopback_forward_reaches_the_host_socket_and_no_other_loopback_port() {
        let root = TempDir::new().unwrap();
        let tree = root.path().join("work");
        let sess = root.path().join("sess");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&sess).unwrap();

        let gateway_sock = sess.join("gateway.sock");
        let gateway = UnixListener::bind(&gateway_sock).unwrap();
        let gateway_task = tokio::spawn(async move {
            let (mut conn, _) = gateway.accept().await.unwrap();
            let mut ping = [0u8; 4];
            conn.read_exact(&mut ping).await.unwrap();
            conn.write_all(b"PONG").await.unwrap();
            ping
        });
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_port = other.local_addr().unwrap().port();
        // Negative control: the host reaches that port, so a failure inside is the sandbox's.
        TcpStream::connect(("127.0.0.1", other_port))
            .await
            .expect("the host reaches its own loopback listener");
        // Free on the host now; the helper binds it inside the box's own network namespace.
        let forward_port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();

        let mut conf = base_confinement(
            &tree,
            vec![tree.clone(), sess.clone()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Network::None,
            Vec::new(),
            "contract-forward",
            &sess,
        );
        conf.pinned_loopback = vec![yunta_sandbox::confinement::PinnedLoopbackEndpoint {
            port: forward_port,
            socket_path: Some(gateway_sock),
        }];
        conf.helper_binary = Some(built_yunta());

        let script = format!(
            r#"python3 -c '
import socket, sys
s = socket.create_connection(("127.0.0.1", {forward_port}), 2)
s.sendall(b"PING")
reply = b""
while len(reply) < 4:
    chunk = s.recv(4 - len(reply))
    if not chunk:
        break
    reply += chunk
if reply != b"PONG":
    sys.exit("the forward answered %r" % reply)
try:
    socket.create_connection(("127.0.0.1", {other_port}), 2)
except OSError:
    pass
else:
    sys.exit("reached another loopback port of the host")
'"#
        );
        let (ok, out, err) = run_sh(&conf, &script, "contract-forward").await;
        assert!(
            ok,
            "the forward reaches the host socket and no other port: {out}{err}"
        );
        assert_eq!(&gateway_task.await.unwrap(), b"PING");
        drop(other);
    }
}
