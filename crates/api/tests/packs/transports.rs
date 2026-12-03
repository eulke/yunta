//! Tests for `Directory` and `Archive` transports, safety limits, and
//! offline content verification.

use std::io::Write;

use flate2::write::GzEncoder;
use flate2::Compression;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use yunta_api::{Error, Remark, Stop};
use yunta_core::refusal::{ArchiveFault, NonGitOrigin, PackRefusal, PackSizeLimit};
use yunta_core::{sha256_hex, PackOrigin, PackScope};
use yunta_render::page::pack::{Listed, VendoredTree};
use yunta_render::refusal::Refused;

use super::{project, read_lock, write_pack};

fn build_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = tar::Builder::new(&mut encoder);
        for (path, body) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, *body).unwrap();
        }
        builder.finish().unwrap();
    }
    encoder.finish().unwrap()
}

fn build_unsafe_tar_gz(kind: tar::EntryType, path: &str, target: Option<&str>) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = tar::Builder::new(&mut encoder);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(0);
        header.set_mode(0o644);
        if let Some(t) = target {
            header.set_link_name(t).unwrap();
        }
        header.set_path(path).unwrap();
        header.set_cksum();
        builder.append(&header, std::io::empty()).unwrap();
        builder.finish().unwrap();
    }
    encoder.finish().unwrap()
}

fn build_traversal_tar_gz(raw_name: &str) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = tar::Builder::new(&mut encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(2);
        header.set_mode(0o644);
        let bytes = raw_name.as_bytes();
        header.as_old_mut().name.as_mut()[..bytes.len()].copy_from_slice(bytes);
        header.set_cksum();
        builder.append(&header, &b"hi"[..]).unwrap();
        builder.finish().unwrap();
    }
    encoder.finish().unwrap()
}

fn pack_tar_bytes(src: &std::path::Path, prefix: &str) -> Vec<u8> {
    let manifest = std::fs::read(src.join("pack.yaml")).unwrap();
    let workflow = std::fs::read(src.join("workflows/review.yaml")).unwrap();
    let p1 = if prefix.is_empty() {
        "pack.yaml".to_string()
    } else {
        format!("{prefix}/pack.yaml")
    };
    let p2 = if prefix.is_empty() {
        "workflows/review.yaml".to_string()
    } else {
        format!("{prefix}/workflows/review.yaml")
    };
    build_tar_gz(&[(&p1, &manifest), (&p2, &workflow)])
}

async fn serve_bytes_once(body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(hdr.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        }
    });
    format!("http://{addr}/pack.tar.gz")
}

fn pack_refusal(err: Error) -> PackRefusal {
    match err {
        Error::Refused(Refused::Pack(refusal)) => *refusal,
        other => panic!("expected pack refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn directory_transport_installs_without_git_and_verifies_offline() {
    let root = tempfile::tempdir().unwrap();
    let dir_src = root.path().join("local-dir-pack");
    write_pack(&dir_src);
    assert!(!dir_src.join(".git").exists());
    let repo = root.path().join("repo");
    let ws = project(&repo, root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let (stop, quiet) = (Stop::new(), |_: Remark| {});

    let fetched = packs
        .fetch(dir_src.to_str().unwrap(), false, &stop)
        .await
        .unwrap();
    assert_eq!(
        fetched.origin(),
        &PackOrigin::Directory {
            path: dir_src.clone()
        }
    );
    let installed = fetched.install(&quiet, &stop).await.unwrap();
    assert_eq!(installed.origin, PackOrigin::Directory { path: dir_src });
    let Listed::Locked { packs: listed, .. } = packs.list(&stop).await.unwrap() else {
        panic!("expected locked listing");
    };
    assert_eq!(listed[0].tree, VendoredTree::AsLocked);
    let err = packs
        .fetch_update(&installed.pack, None, None, false, &stop)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        pack_refusal(err),
        PackRefusal::UpdateNeedsSource {
            origin: NonGitOrigin::Directory,
            ..
        }
    ));
}

#[tokio::test]
async fn archive_transport_local_and_subdir_installs_with_sha256() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("staging");
    write_pack(&src);
    let bytes = pack_tar_bytes(&src, "packs/demo");
    let tgz_path = root.path().join("demo.tar.gz");
    std::fs::write(&tgz_path, &bytes).unwrap();
    let repo = root.path().join("repo");
    let ws = project(&repo, root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let (stop, quiet) = (Stop::new(), |_: Remark| {});

    let spec = format!("{}//packs/demo", tgz_path.display());
    let installed = packs
        .fetch(&spec, false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    assert_eq!(
        installed.origin,
        PackOrigin::Archive {
            source: tgz_path.display().to_string(),
            directory: Some("packs/demo".to_string()),
            archive_sha256: sha256_hex(&bytes),
        }
    );
    assert_eq!(
        read_lock(&repo).packs[&installed.pack].origin,
        installed.origin
    );
    let err = packs
        .fetch_update(&installed.pack, None, None, false, &stop)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        pack_refusal(err),
        PackRefusal::UpdateNeedsSource {
            origin: NonGitOrigin::Archive,
            ..
        }
    ));
}

#[tokio::test]
async fn archive_http_loopback_installs_while_plain_remote_http_and_ref_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("src");
    write_pack(&src);
    let bytes = pack_tar_bytes(&src, "");
    let url = serve_bytes_once(bytes.clone()).await;
    let ws = project(&root.path().join("repo"), root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let (stop, quiet) = (Stop::new(), |_: Remark| {});

    let installed = packs
        .fetch(&url, false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    assert_eq!(installed.origin.archive_sha256(), Some(&sha256_hex(&bytes)));

    let insecure = packs
        .fetch("http://example.com/pack.tar.gz", false, &stop)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        pack_refusal(insecure),
        PackRefusal::InsecureArchiveUrl { .. }
    ));

    let with_ref = packs
        .fetch("https://example.com/pack.tar.gz@v1.0.0", false, &stop)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        pack_refusal(with_ref),
        PackRefusal::RefOnNonGitSource { .. }
    ));
}

#[tokio::test]
async fn archive_rejects_traversal_symlinks_hardlinks_and_oversized_entries() {
    let root = tempfile::tempdir().unwrap();
    let ws = project(&root.path().join("repo"), root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let stop = Stop::new();

    for (name, bytes) in [
        ("esc.tgz", build_traversal_tar_gz("../evil.txt")),
        (
            "sym.tgz",
            build_unsafe_tar_gz(tar::EntryType::Symlink, "link", Some("/etc/passwd")),
        ),
        (
            "hard.tgz",
            build_unsafe_tar_gz(tar::EntryType::Link, "hard", Some("pack.yaml")),
        ),
    ] {
        let p = root.path().join(name);
        std::fs::write(&p, bytes).unwrap();
        let err = packs
            .fetch(p.to_str().unwrap(), false, &stop)
            .await
            .err()
            .unwrap();
        assert!(matches!(
            pack_refusal(err),
            PackRefusal::ArchiveUnsafe {
                why: ArchiveFault::PathEscapes { .. }
                    | ArchiveFault::Symlink { .. }
                    | ArchiveFault::Hardlink { .. },
                ..
            }
        ));
    }

    let mut hdr = tar::Header::new_gnu();
    hdr.set_size(17 * 1024 * 1024);
    hdr.set_mode(0o644);
    hdr.set_path("huge.bin").unwrap();
    hdr.set_cksum();
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(hdr.as_bytes()).unwrap();
    let huge_tgz = root.path().join("huge.tgz");
    std::fs::write(&huge_tgz, enc.finish().unwrap()).unwrap();
    let err = packs
        .fetch(huge_tgz.to_str().unwrap(), false, &stop)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        pack_refusal(err),
        PackRefusal::PackTooLarge {
            limit: PackSizeLimit::FileBytes { .. },
            ..
        }
    ));
}

#[tokio::test]
async fn directory_rejects_hardlinks_special_files_and_ref() {
    let root = tempfile::tempdir().unwrap();
    let ws = project(&root.path().join("repo"), root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let stop = Stop::new();
    let dir = root.path().join("unsafe-dir");
    write_pack(&dir);

    let outside = root.path().join("outside.txt");
    std::fs::write(&outside, "secret").unwrap();
    std::fs::hard_link(&outside, dir.join("hard.txt")).unwrap();
    let err = packs
        .fetch(dir.to_str().unwrap(), false, &stop)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        pack_refusal(err),
        PackRefusal::HardlinkInPack { .. }
    ));
    std::fs::remove_file(dir.join("hard.txt")).unwrap();

    assert!(std::process::Command::new("mkfifo")
        .arg(dir.join("pipe"))
        .status()
        .unwrap()
        .success());
    let err = packs
        .fetch(dir.to_str().unwrap(), false, &stop)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        pack_refusal(err),
        PackRefusal::SpecialFileInPack { .. }
    ));
    std::fs::remove_file(dir.join("pipe")).unwrap();

    let with_ref = format!("{}@main", dir.display());
    let err = packs.fetch(&with_ref, false, &stop).await.err().unwrap();
    assert!(matches!(
        pack_refusal(err),
        PackRefusal::RefOnNonGitSource { .. }
    ));
}

async fn serve_redirect_to(location: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        }
    });
    format!("http://{addr}/redirect.tar.gz")
}

#[tokio::test]
async fn archive_http_refuses_userinfo_loopback_bypass() {
    let root = tempfile::tempdir().unwrap();
    let ws = project(&root.path().join("repo"), root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let stop = Stop::new();

    for bypass in [
        "http://localhost:pass@nonexistent.example/pack.tar.gz",
        "http://127.0.0.1:x@evil.com/pack.tar.gz",
        "http://[::1]@evil.com/pack.tar.gz",
    ] {
        let err = packs.fetch(bypass, false, &stop).await.err().unwrap();
        assert!(
            matches!(pack_refusal(err), PackRefusal::InsecureArchiveUrl { .. }),
            "expected InsecureArchiveUrl for {bypass}"
        );
    }
}

#[tokio::test]
async fn archive_http_refuses_insecure_redirect_and_allows_loopback_redirect() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("src");
    write_pack(&src);
    let bytes = pack_tar_bytes(&src, "");
    let ws = project(&root.path().join("repo"), root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let (stop, quiet) = (Stop::new(), |_: Remark| {});

    let insecure_redirect_url =
        serve_redirect_to("http://nonexistent.example/pack.tar.gz".to_string()).await;
    let err = packs
        .fetch(&insecure_redirect_url, false, &stop)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        pack_refusal(err),
        PackRefusal::InsecureArchiveUrl { .. }
    ));

    let loopback_target = serve_bytes_once(bytes.clone()).await;
    let loopback_redirect = serve_redirect_to(loopback_target).await;
    let installed = packs
        .fetch(&loopback_redirect, false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    assert_eq!(installed.origin.archive_sha256(), Some(&sha256_hex(&bytes)));
}

#[tokio::test]
async fn direct_tilde_local_git_and_at_archive_paths_install_cleanly() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let git_pack = home.join("my-git-pack");
    super::pack_repo(&git_pack);

    let ws = project(&root.path().join("repo"), root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let (stop, quiet) = (Stop::new(), |_: Remark| {});

    let installed = packs
        .fetch("~/my-git-pack", false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    assert!(matches!(
        installed.origin,
        PackOrigin::Git { ref source, .. } if source == "~/my-git-pack"
    ));

    packs.remove(&installed.pack, &quiet, &stop).await.unwrap();

    let tgz_bytes = pack_tar_bytes(&git_pack, "");
    let at_archive = home.join("my@pack.tar.gz");
    std::fs::write(&at_archive, &tgz_bytes).unwrap();
    let installed_arc = packs
        .fetch("~/my@pack.tar.gz", false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    assert_eq!(
        installed_arc.origin.archive_sha256(),
        Some(&sha256_hex(&tgz_bytes))
    );
}
