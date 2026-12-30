//! A bridge is a program somebody installs: one of this version's release, which a small server
//! stands for here, or a program of anybody, by its path. `yunta bridge <name>` becomes it.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use yunta::bridges::{Installed, Release};
use yunta_client::credentials::{save_credential, StoredCredential};
use yunta_domain::id::BridgeName;

/// A program that says what it was given and ends with a code of its own.
const TELLS: &str = "#!/bin/sh\n\
    printf 'option <%s>\\n' \"$@\"\n\
    echo \"server <$YUNTA_SERVER>\"\n\
    echo \"token <$YUNTA_TOKEN>\"\n\
    exit 7\n";

/// Where a command of a [`Computer`] is run without a release to ask.
const NO_RELEASES: &str = "http://127.0.0.1:1";

struct Computer {
    home: TempDir,
}

impl Computer {
    fn new() -> Self {
        Self {
            home: TempDir::new().unwrap(),
        }
    }

    /// Runs `yunta` with `args`, and gives its exit code and what it said.
    fn yunta(&self, releases: &str, args: &[&str]) -> (Option<i32>, String, String) {
        let ran = Command::new(env!("CARGO_BIN_EXE_yunta"))
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("YUNTA_RELEASES_URL", releases)
            .env(
                "YUNTA_CONNECTOR_TRUST",
                self.home.path().join("missing-pins"),
            )
            .current_dir(self.home.path())
            .args(args)
            .output()
            .unwrap();
        let [out, err] = [ran.stdout, ran.stderr].map(|said| String::from_utf8(said).unwrap());
        (ran.status.code(), out, err)
    }

    fn installed(&self) -> Vec<String> {
        let folder = self.home.path().join(".yunta/data/bridges");
        let files = std::fs::read_dir(folder).into_iter().flatten();
        let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
        names.collect()
    }

    fn words(stderr: &str) -> String {
        stderr
            .split_whitespace()
            .filter(|w| !matches!(*w, "┃" | "|" | "▲" | "!"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Writes a program in the folder where the commands run.
    fn program(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.home.path().join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }
}

/// The name of the file that the release of this version has for `bridge` on this computer.
fn archive_of(bridge: &str) -> String {
    let version = env!("CARGO_PKG_VERSION");
    let system = if cfg!(target_os = "macos") {
        "apple-darwin"
    } else {
        "unknown-linux-musl"
    };
    let arch = std::env::consts::ARCH;
    format!("yunta-bridge-{bridge}-{version}-{arch}-{system}.tar.gz")
}

/// An archive like the ones of a release, with `program` in a folder of its name beside a file of text.
fn archive(bridge: &str, program: &str) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut archive = tar::Builder::new(gz);
    let mut folder = tar::Header::new_gnu();
    folder.set_entry_type(tar::EntryType::Directory);
    folder.set_size(0);
    folder.set_mode(0o755);
    archive
        .append_data(
            &mut folder,
            format!("yunta-bridge-{bridge}/"),
            std::io::empty(),
        )
        .unwrap();
    for (name, mode, contents) in [
        ("README.md", 0o644, "Read me.\n"),
        (&format!("yunta-bridge-{bridge}"), 0o755, program),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len().try_into().unwrap());
        header.set_mode(mode);
        let path = format!("yunta-bridge-{bridge}/{name}");
        archive
            .append_data(&mut header, path, contents.as_bytes())
            .unwrap();
    }
    archive.into_inner().unwrap().finish().unwrap()
}

/// Offers `files` as the ones of this version's release, with the sums of what `sums_of` says is
/// in them, and gives the address of all the releases.
fn release(files: &[(String, Vec<u8>)], sums_of: &[(String, Vec<u8>)]) -> String {
    let sums = sums_of.iter().map(|(name, contents)| {
        let digest = const_hex::encode(Sha256::digest(contents));
        format!("{digest}  {name}\n")
    });
    let sums = ("checksums.txt".to_owned(), sums.collect::<String>().into());
    let version = env!("CARGO_PKG_VERSION");
    let files: BTreeMap<_, _> = [&[sums], files]
        .concat()
        .into_iter()
        .map(|(name, contents)| (format!("/v{version}/{name}"), contents))
        .collect();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            let mut connection = BufReader::new(connection.unwrap());
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert_ne!(connection.read_line(&mut request).unwrap(), 0);
            }
            let file = request.split(' ').nth(1).and_then(|path| files.get(path));
            let (status, body) = match file {
                Some(contents) => ("200 OK", contents.as_slice()),
                None => ("404 Not Found", b"".as_slice()),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let answer = [head.as_bytes(), body].concat();
            connection.get_mut().write_all(&answer).unwrap();
        }
    });
    address
}

#[test]
fn a_bridge_of_the_release_is_installed_by_its_name_and_yunta_becomes_it() {
    let computer = Computer::new();
    let files = [(archive_of("chat"), archive("chat", TELLS))];
    let releases = release(&files, &files);

    let (code, out, err) = computer.yunta(&releases, &["bridge", "chat"]);
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert!(err.contains("yunta bridge install chat"), "{err}");

    let (code, out, err) = computer.yunta(&releases, &["bridge", "install", "chat"]);
    assert_eq!((code, err.as_str()), (Some(0), ""));
    assert!(out.contains("yunta bridge chat --help"), "{out}");
    assert_eq!(computer.installed(), ["yunta-bridge-chat"]);

    let (code, out, _) = computer.yunta(
        NO_RELEASES,
        &[
            "--server",
            "https://yunta.acme.test",
            "--token",
            "of the bridge",
            "bridge",
            "chat",
            "--listen",
            "two words",
            "--help",
            "",
        ],
    );
    assert_eq!(code, Some(7), "the exit code is the one of the bridge");
    let told = "option <--listen>\noption <two words>\noption <--help>\noption <>\n\
                server <https://yunta.acme.test>\ntoken <of the bridge>\n";
    assert_eq!(out, told);
}

#[tokio::test]
#[ignore = "runs as a child of managed_install"]
async fn installer_process() {
    let root = std::env::current_dir().unwrap();
    let source = std::env::var("YUNTA_RELEASES_URL").unwrap();
    let mirror = Release::of_this_version(Some(source));
    let name = BridgeName::parse("chat").unwrap();
    let result = Installed::in_data(&root)
        .install_managed(&name, &mirror, None)
        .await;
    std::fs::write(root.join("result"), serde_json::to_vec(&result).unwrap()).unwrap();
}

fn managed_install(home: &Path, releases: &str, trust: Option<&Path>) -> Result<[u8; 32], String> {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", "installer_process", "--ignored"])
        .current_dir(home)
        .env_clear()
        .env("YUNTA_TEST_PRIVATE", "keep this inside the installer")
        .env("YUNTA_RELEASES_URL", releases)
        .env("YUNTA_CONNECTOR_GH", home.join("gh"));
    if let Some(trust) = trust {
        child.env("YUNTA_CONNECTOR_TRUST", trust);
    }
    let ran = child.output().unwrap();
    assert!(ran.status.success(), "{ran:?}");
    serde_json::from_slice(&std::fs::read(home.join("result")).unwrap()).unwrap()
}

fn verifier(home: &Path, body: &str) {
    let gh = home.join("gh");
    std::fs::write(&gh, format!("#!/bin/sh\nset -e\n{body}\n")).unwrap();
    std::fs::set_permissions(gh, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn write_pins(path: &Path, contents: &str) {
    std::fs::write(path, contents).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// A pin set is authoritative in full. An invalid file never falls back to an online check.
///
/// Reached by: `crates/cli/src/bridges.rs`, `crates/cli/src/bridges/trust.rs`
#[test]
fn only_an_unambiguous_pin_for_the_exact_release_can_authorize_a_probe() {
    let home = TempDir::new().unwrap();
    let dir = home.path();
    let version = env!("CARGO_PKG_VERSION");
    let file = archive_of("chat");
    let program = format!("#!/bin/sh\n: > probed\necho 'managed yunta-bridge-chat {version}'\n");
    let bytes = archive("chat", &program);
    let hash = const_hex::encode(Sha256::digest(&bytes));
    let files = [(file.clone(), bytes)];
    let mirror = release(&files, &files);
    let pin = format!("{hash}  {file}\n");
    let pins = dir.join("operator-pins");
    verifier(dir, ": > \"$0.called\"");
    let install = |path: &Path| managed_install(dir, &mirror, Some(path));
    assert!(install(&pins).is_err());
    for text in [
        String::new(),
        format!("{pin}bad line\n"),
        format!("{pin}{pin}"),
        format!("{pin}{}  {file}\n", "0".repeat(64)),
        format!("{}  {file}\n", "z".repeat(64)),
        format!("{hash}  ../{file}\n"),
        pin.replace("chat", "other"),
        pin.replace(version, "0.0.0"),
        pin.replace(std::env::consts::ARCH, "other"),
    ] {
        write_pins(&pins, &text);
        assert!(install(&pins).is_err(), "{text}");
    }
    write_pins(&pins, &format!("{pin}{}", pin.replace("chat", "other")));
    assert!(install(Path::new("operator-pins")).is_err());
    std::fs::set_permissions(&pins, std::fs::Permissions::from_mode(0o666)).unwrap();
    assert!(install(&pins).is_err());
    assert!(!dir.join("bridges/probed").exists());
    std::fs::set_permissions(&pins, std::fs::Permissions::from_mode(0o600)).unwrap();
    let alias = dir.join("alias");
    std::os::unix::fs::symlink(&pins, &alias).unwrap();
    assert!(install(&alias).is_err());
    let shared = dir.join("copy");
    std::fs::hard_link(&pins, &shared).unwrap();
    assert!(install(&pins).is_err());
    std::fs::remove_file(shared).unwrap();
    assert!(!dir.join("bridges/probed").exists());
    install(&pins).unwrap();
    assert!(dir.join("bridges/probed").exists());
    assert!(!dir.join("gh.called").exists());
}

/// Only a successful signature check for the tagged commit and the same signed subject counts.
///
/// Reached by: `crates/cli/src/bridges.rs`, `crates/cli/src/bridges/trust.rs`
#[test]
fn an_attestation_binds_the_release_tag_workflow_archive_and_digest() {
    let home = TempDir::new().unwrap();
    let dir = home.path();
    let version = env!("CARGO_PKG_VERSION");
    let file = archive_of("chat");
    let program = format!("#!/bin/sh\n: > probed\necho 'managed yunta-bridge-chat {version}'\n");
    let bytes = archive("chat", &program);
    let hash = const_hex::encode(Sha256::digest(&bytes));
    std::fs::write(dir.join("gh.archive"), &bytes).unwrap();
    let files = [(file.clone(), bytes)];
    let mirror = release(&files, &files);
    let install = || managed_install(dir, &mirror, None);
    assert!(install().is_err());

    let sha = "a".repeat(40);
    let tag = format!("refs/tags/v{version}");
    let script = format!(
        r#"
test -z "$YUNTA_TEST_PRIVATE"
args=" $* "
require() {{ case "$args" in *" $1 "*) ;; *) exit 1 ;; esac; }}
require '--hostname github.com'
case "$1" in
  api)
    require 'repos/eulke/yunta/git/ref/tags/v{version}'
    /bin/cat "$0.tag" ;;
  attestation)
    test "$2" = verify
    /usr/bin/cmp "$3" "$0.archive"
    require '--repo eulke/yunta'
    require '--cert-identity https://github.com/eulke/yunta/.github/workflows/release.yml@refs/heads/main'
    require '--source-ref refs/heads/main'
    require '--source-digest {sha}'
    require '--deny-self-hosted-runners'
    require '--format json'
    /bin/cat "$0.result"
    if [ -e "$0.fail" ]; then exit 1; fi ;;
  *) exit 1 ;;
esac
"#
    );
    verifier(dir, &script);
    let reference = |name: &str, kind: &str, commit: &str| {
        let value = serde_json::json!({ "ref": name, "object": { "type": kind, "sha": commit } });
        std::fs::write(dir.join("gh.tag"), value.to_string()).unwrap();
    };
    let attest = |subjects: serde_json::Value| {
        let value =
            serde_json::json!([{"verificationResult": {"statement": {"subject": subjects}}}]);
        std::fs::write(dir.join("gh.result"), value.to_string()).unwrap();
    };
    let valid = serde_json::json!([{"name": file, "digest": {"sha256": hash}}]);
    attest(valid.clone());
    reference("refs/tags/v0.0.0", "commit", &sha);
    assert!(install().is_err());
    reference(&tag, "tag", &sha);
    assert!(install().is_err());
    reference(&tag, "commit", "");
    assert!(install().is_err());
    reference(&tag, "commit", &sha);
    std::fs::write(dir.join("gh.fail"), "").unwrap();
    assert!(install().is_err());
    std::fs::remove_file(dir.join("gh.fail")).unwrap();
    attest(serde_json::json!([
        {"name": file, "digest": {"sha256": "0".repeat(64)}},
        {"name": archive_of("tracker"), "digest": {"sha256": hash}},
    ]));
    assert!(install().is_err());
    assert!(!dir.join("bridges/probed").exists());
    attest(valid);
    let gh = dir.join("gh");
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(install().is_err());
    assert!(!dir.join("bridges/probed").exists());
    std::fs::set_permissions(gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let executable: [u8; 32] = Sha256::digest(&program).into();
    assert_eq!(install().unwrap(), executable);
    assert!(dir.join("bridges/probed").exists());
}

/// A mirror cannot authorize a replacement by changing its own list of sums.
///
/// Reached by: `crates/cli/src/bridges.rs`, `crates/cli/src/bridges/trust.rs`
#[test]
fn a_local_release_installs_offline_and_rejects_a_changed_archive() {
    let home = TempDir::new().unwrap();
    let root = home.path().join("Local releases");
    let version = env!("CARGO_PKG_VERSION");
    let folder = root.join(format!("v{version}"));
    std::fs::create_dir_all(&folder).unwrap();
    let program = format!("#!/bin/sh\necho 'managed yunta-bridge-chat {version}'\n");
    let filename = archive_of("chat");
    let bytes = archive("chat", &program);
    let sum = const_hex::encode(Sha256::digest(&bytes));
    let pins = home.path().join("operator-pins");
    write_pins(&pins, &format!("{sum}  {filename}\n"));
    std::fs::write(folder.join("checksums.txt"), format!("{sum}  {filename}\n")).unwrap();
    std::fs::write(folder.join(&filename), &bytes).unwrap();
    let source = url::Url::from_directory_path(&root).unwrap();
    let supplied = folder.join("checksums.txt");
    assert!(managed_install(home.path(), source.as_str(), Some(&supplied)).is_err());
    let install = || managed_install(home.path(), source.as_str(), Some(&pins));
    let digest: [u8; 32] = Sha256::digest(&program).into();
    assert_eq!(install().unwrap(), digest);
    let changed = archive("chat", &program.replace("echo", ": > probed\necho"));
    let sum = const_hex::encode(Sha256::digest(&changed));
    std::fs::write(folder.join("checksums.txt"), format!("{sum}  {filename}\n")).unwrap();
    std::fs::write(folder.join(&filename), changed).unwrap();
    let error = install().unwrap_err();
    assert!(error.contains("SHA-256"), "{error}");
    assert!(!home.path().join("bridges/probed").exists());
    let original = home.path().join("bridges/yunta-bridge-chat");
    assert_eq!(std::fs::read_to_string(original).unwrap(), program);
}

/// A matching checksum alone cannot tell Settings whether the program can run under its care.
/// A failed check leaves the working program in place.
///
/// Reached by: `crates/cli/src/bridges.rs`, `crates/cli/src/bridges/trust.rs`
#[test]
fn only_a_managed_program_of_this_name_and_release_replaces_the_installed_one() {
    let home = TempDir::new().unwrap();
    let pins = home.path().join("pins");
    let install = |program: &str| {
        let file = archive_of("chat");
        let bytes = archive("chat", program);
        let sum = const_hex::encode(Sha256::digest(&bytes));
        write_pins(&pins, &format!("{sum}  {file}\n"));
        let files = [(file, bytes)];
        managed_install(home.path(), &release(&files, &files), Some(&pins))
    };
    let version = env!("CARGO_PKG_VERSION");
    let reply = format!("echo 'managed yunta-bridge-chat {version}'");
    let working = format!(
        r#"#!/bin/sh
[ "$YUNTA_CONNECTOR_MODE" = support ] && [ "$#" = 0 ] && [ -z "$HOME" ] || exit 1
if read -r input; then exit 1; fi
{reply}
"#
    );
    install(&working).unwrap();
    let program = home.path().join("bridges/yunta-bridge-chat");
    assert_eq!(std::fs::read_to_string(&program).unwrap(), working);
    for incompatible in [
        "exit 0".to_owned(),
        format!("echo 'managed yunta-bridge-tracker {version}'"),
        "echo 'managed yunta-bridge-chat 0.0.0'".to_owned(),
        format!("{reply}\necho extra"),
        format!("{reply}\nexit 1"),
    ] {
        assert!(
            install(&format!("#!/bin/sh\n{incompatible}\n")).is_err(),
            "{incompatible}"
        );
        assert_eq!(std::fs::read_to_string(&program).unwrap(), working);
    }
}

/// The program can be of anybody, so what a person stored to act as themselves is not among what
/// it gets.
#[test]
fn a_bridge_gets_no_credential_of_the_person_who_runs_it() {
    let computer = Computer::new();
    let program = computer.program("yunta-bridge-chat", TELLS);
    let stored = StoredCredential {
        token: "of the person".into(),
        issuer: "https://login.acme.test".into(),
        client_id: "yunta".into(),
        expires_at_ms: None,
        updated_at_ms: 0,
    };
    let server = "https://yunta.acme.test";
    let credentials = computer.home.path().join(".yunta/credentials.json");
    save_credential(&credentials, server, stored).unwrap();

    let install = ["bridge", "install", program.to_str().unwrap()];
    assert_eq!(computer.yunta(NO_RELEASES, &install).0, Some(0));
    let run = ["--server", server, "bridge", "chat"];
    let (code, out, _) = computer.yunta(NO_RELEASES, &run);
    assert_eq!(code, Some(7));
    assert!(out.contains("token <>"), "{out}");
}

#[test]
fn what_is_not_the_file_of_the_release_is_not_installed() {
    let computer = Computer::new();
    let name = archive_of("chat");
    let changed = [(name.clone(), archive("chat", "#!/bin/sh\necho changed\n"))];
    let releases = release(&changed, &[(name, archive("chat", TELLS))]);
    let (code, out, err) = computer.yunta(&releases, &["bridge", "install", "chat"]);
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert!(
        Computer::words(&err).contains("is not the one of the release"),
        "{err}"
    );
    assert!(computer.installed().is_empty());
}

/// The sums come from the place of the files, so whoever could change one could change both.
#[test]
fn nothing_is_installed_from_another_computer_without_https() {
    let computer = Computer::new();
    let releases = "http://releases.acme.test/yunta";
    let (code, out, err) = computer.yunta(releases, &["bridge", "install", "chat"]);
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert!(err.contains("does not use HTTPS"), "{err}");
    assert!(computer.installed().is_empty());
}

/// A bridge can run in several places, so what one computer has says nothing of the others, and no
/// server is asked.
#[test]
fn a_bridge_is_removed_from_one_computer() {
    let computer = Computer::new();
    computer.program("yunta-bridge-chat", TELLS);
    let install = ["bridge", "install", "./yunta-bridge-chat"];
    assert_eq!(computer.yunta(NO_RELEASES, &install).0, Some(0));

    let remove = ["bridge", "remove", "chat"];
    let (code, out, err) = computer.yunta(NO_RELEASES, &remove);
    assert_eq!((code, err.as_str()), (Some(0), ""));
    assert!(out.contains("yunta bridge forget chat"), "{out}");
    assert!(computer.installed().is_empty());

    let (code, out, err) = computer.yunta(NO_RELEASES, &remove);
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert!(err.contains("`chat` is not installed here"), "{err}");
}

#[test]
fn a_bridge_that_the_release_does_not_have_is_answered_with_the_ones_it_has() {
    let computer = Computer::new();
    let files = ["chat", "tracker"].map(|bridge| (archive_of(bridge), archive(bridge, TELLS)));
    let releases = release(&files, &files);
    let (code, _, err) = computer.yunta(&releases, &["bridge", "install", "pager"]);
    assert_eq!(code, Some(1));
    let words = Computer::words(&err);
    assert!(words.contains("It has chat, tracker."), "{err}");
    assert!(words.contains("./yunta-bridge-pager"), "{err}");
}

/// The name of the file is the name of the bridge, so it has to be one that nothing else has.
#[test]
fn a_program_of_anybody_is_installed_by_its_path() {
    let computer = Computer::new();
    let program = computer.program("yunta-bridge-on-call", TELLS);
    let install = ["bridge", "install", "./yunta-bridge-on-call", "--json"];
    let (code, out, _) = computer.yunta(NO_RELEASES, &install);
    assert_eq!(code, Some(0));
    let told: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(told.get("name").unwrap(), "on-call");

    std::fs::remove_file(program).unwrap();
    let (code, ..) = computer.yunta(NO_RELEASES, &["bridge", "on-call"]);
    assert_eq!(code, Some(7), "what is installed is a copy");

    for (file, why) in [
        ("on-call", "called `yunta-bridge-<name>`"),
        ("yunta-bridge-On Call", "called `yunta-bridge-<name>`"),
        ("yunta-bridge-list", "is a command of Yunta"),
    ] {
        computer.program(file, TELLS);
        let install = ["bridge", "install", &format!("./{file}")];
        let (code, _, err) = computer.yunta(NO_RELEASES, &install);
        assert_eq!(code, Some(1), "{file}");
        assert!(Computer::words(&err).contains(why), "{err}");
    }
    assert_eq!(computer.installed(), ["yunta-bridge-on-call"]);
}

#[test]
fn bridge_errors_share_exit_code_and_render_json_and_verbose_consistently() {
    let computer = Computer::new();

    for args in [
        &["bridge", "remove", "missing-bridge"][..],
        &["bridge", "missing-bridge"][..],
        &["bridge", "install", "http://releases.acme.test/yunta"][..],
    ] {
        let (text_code, text_out, text_err) = computer.yunta(NO_RELEASES, args);
        assert_eq!(
            text_code,
            Some(1),
            "text exit code for {args:?}: {text_err}"
        );
        assert!(text_out.is_empty());
        assert!(
            !text_err.contains("code:"),
            "default text hides technical metadata: {text_err}"
        );

        let json_args: Vec<&str> = std::iter::once("--json")
            .chain(args.iter().copied())
            .collect();
        let (json_code, json_out, json_err) = computer.yunta(NO_RELEASES, &json_args);
        assert_eq!(
            json_code, text_code,
            "--json exit code must match text exit code for {args:?}: {json_err}"
        );
        assert!(json_out.is_empty());
        let parsed: serde_json::Value = serde_json::from_str(&json_err).unwrap_or_else(|e| {
            panic!("expected ProtocolError JSON on stderr for {args:?}: {e}\n{json_err}")
        });
        assert_eq!(parsed["code"], "refused");
        assert_eq!(parsed["rule"], "bridge");

        let verbose_args: Vec<&str> = std::iter::once("--verbose")
            .chain(args.iter().copied())
            .collect();
        let (verbose_code, verbose_out, verbose_err) = computer.yunta(NO_RELEASES, &verbose_args);
        assert_eq!(verbose_code, text_code);
        assert!(verbose_out.is_empty());
        assert!(verbose_err.contains("code: refused"), "{verbose_err}");
        assert!(verbose_err.contains("rule: bridge"), "{verbose_err}");
    }
}
