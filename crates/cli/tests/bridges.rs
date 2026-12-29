//! A bridge is a program somebody installs: one of this version's release, which a small server
//! stands for here, or a program of anybody, by its path. `yunta bridge <name>` becomes it.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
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

/// A local copy of the release has the same layout and checks as a network download.
///
/// Reached by: `crates/cli/src/bridges.rs`
#[tokio::test]
async fn a_local_release_installs_offline_and_rejects_a_changed_archive() {
    let home = TempDir::new().unwrap();
    let root = home.path().join("Local releases");
    let version = env!("CARGO_PKG_VERSION");
    let folder = root.join(format!("v{version}"));
    std::fs::create_dir_all(&folder).unwrap();
    let program = format!("#!/bin/sh\necho 'managed yunta-bridge-chat {version}'\n");
    let filename = archive_of("chat");
    let bytes = archive("chat", &program);
    let sum = const_hex::encode(Sha256::digest(&bytes));
    std::fs::write(folder.join("checksums.txt"), format!("{sum}  {filename}\n")).unwrap();
    std::fs::write(folder.join(&filename), &bytes).unwrap();
    let source = url::Url::from_directory_path(&root).unwrap();
    let mirror = Release::of_this_version(Some(source.into()));
    let installed = Installed::in_data(home.path());
    let name = BridgeName::parse("chat").unwrap();
    installed.install_release(&name, &mirror).await.unwrap();
    std::fs::write(folder.join(&filename), b"truncated").unwrap();
    let error = installed.install_release(&name, &mirror).await.unwrap_err();
    assert!(error.contains("SHA-256"), "{error}");
    let original = home.path().join("bridges/yunta-bridge-chat");
    assert_eq!(std::fs::read_to_string(original).unwrap(), program);
}

/// A matching checksum alone cannot tell Settings whether the program can run under its care.
/// A failed check leaves the working program in place.
///
/// Reached by: `crates/cli/src/bridges.rs`
#[tokio::test]
async fn only_a_managed_program_of_this_name_and_release_replaces_the_installed_one() {
    let home = TempDir::new().unwrap();
    let installed = Installed::in_data(home.path());
    let name = BridgeName::parse("chat").unwrap();
    let offer = |program: &str| {
        let files = [(archive_of("chat"), archive("chat", program))];
        Release::of_this_version(Some(release(&files, &files)))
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
    installed
        .install_release(&name, &offer(&working))
        .await
        .unwrap();
    let program = home.path().join("bridges/yunta-bridge-chat");
    assert_eq!(std::fs::read_to_string(&program).unwrap(), working);
    for incompatible in [
        "exit 0".to_owned(),
        format!("echo 'managed yunta-bridge-tracker {version}'"),
        "echo 'managed yunta-bridge-chat 0.0.0'".to_owned(),
        format!("{reply}\necho extra"),
        format!("{reply}\nexit 1"),
    ] {
        let release = offer(&format!("#!/bin/sh\n{incompatible}\n"));
        assert!(
            installed.install_release(&name, &release).await.is_err(),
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
