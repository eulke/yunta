use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use yunta_core::port::PermissionProfile;
use yunta_core::process::SearchPath;
use yunta_core::protected::Protected;
use yunta_core::{Confinement, ConfinementInput};
use yunta_sandbox::{probe, SandboxKind, SandboxPolicy};

pub(crate) fn confinement(
    cwd: &Path,
    profile: PermissionProfile,
    network: bool,
    roots: &[PathBuf],
    git_register: Option<&Path>,
) -> Confinement {
    let protected = Protected::new(&[], &[]).expect("default protected builds");
    let mut conf = Confinement::of(ConfinementInput {
        profile,
        scoped: false,
        network,
        checkout: cwd,
        artifact_dir: roots.first().map(PathBuf::as_path),
        shared_dirs: if roots.len() > 1 { &roots[1..] } else { &[] },
        protected: Arc::new(protected),
        git_register,
    })
    .expect("confinement builds");
    if roots.len() > 1 && profile == PermissionProfile::ReadOnly {
        conf.roots = roots.to_vec();
    }
    conf
}

pub(crate) fn require_os_sandbox() -> bool {
    let avail = probe(&SearchPath::default());
    if cfg!(target_os = "macos") {
        assert_eq!(avail.kind, SandboxKind::Seatbelt);
        assert!(avail.filesystem_isolation, "{avail:?}");
        assert!(avail.network_isolation, "{avail:?}");
        return true;
    }
    if avail.filesystem_isolation {
        return true;
    }
    if option_env!("YUNTA_REQUIRE_BWRAP").is_some() {
        panic!("YUNTA_REQUIRE_BWRAP set, but OS sandbox unavailable: {avail:?}");
    }
    eprintln!("skipping Linux bwrap enforcement test: {avail:?}");
    false
}

pub(crate) fn run_confined_python(
    policy: &SandboxPolicy,
    cwd: &Path,
    script: &str,
    env: &[(&str, &str)],
) -> std::process::Output {
    let args = vec!["-c".to_string(), script.to_string()];
    let (program, wrapped_args) = policy
        .wrap_parts(Path::new("python3"), &args, &SearchPath::default())
        .expect("wrap python3");
    let mut cmd = Command::new(program);
    cmd.args(wrapped_args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn confined python3")
}

pub(crate) fn assert_python_ok(out: &std::process::Output, marker: &str) {
    assert!(
        out.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(marker),
        "missing `{marker}` in stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
}

pub(crate) fn spawn_loopback_echo_server() -> (u16, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"pong");
        }
    });
    (port, server)
}
