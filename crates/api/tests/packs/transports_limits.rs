//! Adversarial tests for relative local pack paths without `./`,
//! chunked HTTP archive size caps, redirect hop caps, gzip stream bombs, and
//! duplicate tar entries.

use std::path::Path;

use flate2::write::GzEncoder;
use flate2::Compression;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use yunta_api::{Error, Remark, Stop};
use yunta_core::refusal::{ArchiveFault, PackRefusal, PackSizeLimit};
use yunta_core::{sha256_hex, PackOrigin, PackScope};
use yunta_render::refusal::Refused;
use yunta_testkit::{git, init_repo};

use super::{project, write_pack};

/// One-megabyte chunk payload used to stream past the 64 MiB HTTP archive cap.
const ONE_MIB: usize = 1024 * 1024;
/// Number of 1 MiB chunks streamed so total exceeds the 64 MiB archive cap.
const CHUNK_COUNT_OVER_CAP: usize = 65;
/// Number of 512-byte directory headers so uncompressed stream exceeds 72 MiB.
const BOMB_DIR_COUNT: usize = 150_000;
/// Maximum HTTP redirect hops before client aborts.
const REDIRECT_LOOP_HOPS: usize = 12;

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

fn pack_tar_bytes(src: &Path, version: &str) -> Vec<u8> {
    let manifest = std::fs::read_to_string(src.join("pack.yaml"))
        .unwrap()
        .replace("1.0.0", version);
    let workflow = std::fs::read(src.join("workflows/review.yaml")).unwrap();
    build_tar_gz(&[
        ("pack.yaml", manifest.as_bytes()),
        ("workflows/review.yaml", &workflow),
    ])
}

fn pack_refusal(err: Error) -> PackRefusal {
    match err {
        Error::Refused(Refused::Pack(refusal)) => *refusal,
        other => panic!("expected pack refusal, got {other:?}"),
    }
}

async fn install_source(packs: &yunta_api::Packs<'_>, src: &str) -> yunta_api::InstalledPack {
    let (stop, quiet) = (Stop::new(), |_: Remark| {});
    packs
        .fetch(src, false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap()
}

#[tokio::test]
async fn relative_local_archive_and_dir_without_dot_slash_resolve_locally_in_add_and_update() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let ws = project(&repo, root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let (stop, quiet) = (Stop::new(), |_: Remark| {});

    write_pack(&repo.join("relpack"));
    let v1_bytes = pack_tar_bytes(&repo.join("relpack"), "1.0.0");
    let v2_bytes = pack_tar_bytes(&repo.join("relpack"), "2.0.0");
    std::fs::write(repo.join("relpack.tar.gz"), &v1_bytes).unwrap();
    std::fs::create_dir_all(repo.join("vendor")).unwrap();
    std::fs::write(repo.join("vendor/pack.tgz"), &v1_bytes).unwrap();
    std::fs::write(repo.join("rel_update.tar.gz"), &v2_bytes).unwrap();

    let added = install_source(&packs, "relpack.tar.gz").await;
    assert_eq!(added.origin.archive_sha256(), Some(&sha256_hex(&v1_bytes)));

    let updated = packs
        .fetch_update(&added.pack, None, Some("rel_update.tar.gz"), false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    assert_eq!(updated.manifest.version, "2.0.0");
    assert_eq!(
        updated.origin.archive_sha256(),
        Some(&sha256_hex(&v2_bytes))
    );
    packs.remove(&added.pack, &quiet, &stop).await.unwrap();

    let nested = install_source(&packs, "vendor/pack.tgz").await;
    assert!(matches!(nested.origin, PackOrigin::Archive { .. }));
    packs.remove(&nested.pack, &quiet, &stop).await.unwrap();

    let dir_installed = install_source(&packs, "relpack").await;
    assert!(matches!(dir_installed.origin, PackOrigin::Directory { .. }));
}

fn commit_pack_tag(dir: &Path, pack_dir: &Path, version: &str, tag: &str) {
    write_pack(pack_dir);
    let manifest = std::fs::read_to_string(pack_dir.join("pack.yaml"))
        .unwrap()
        .replace("1.0.0", version);
    std::fs::write(pack_dir.join("pack.yaml"), manifest).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", tag]);
    git(dir, &["tag", tag]);
}

fn assert_git_origin(origin: &PackOrigin, exp_source: &str, exp_dir: Option<&str>, exp_ref: &str) {
    assert!(
        matches!(
            origin,
            PackOrigin::Git {
                source,
                directory,
                r#ref,
                ..
            } if source == exp_source && directory.as_deref() == exp_dir && r#ref == exp_ref
        ),
        "unexpected origin {origin:?}"
    );
}

#[tokio::test]
async fn relative_local_git_without_dot_slash_resolves_in_add_and_update() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let ws = project(&repo, root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let (stop, quiet) = (Stop::new(), |_: Remark| {});

    let local_git = repo.join("local_git_pack");
    std::fs::create_dir_all(&local_git).unwrap();
    init_repo(&local_git);
    commit_pack_tag(&local_git, &local_git, "1.0.0", "v1.0.0");
    commit_pack_tag(&local_git, &local_git, "2.0.0", "v2.0.0");

    let added = install_source(&packs, "local_git_pack@v1.0.0").await;
    assert_eq!(added.manifest.version, "1.0.0");
    assert_git_origin(&added.origin, "local_git_pack", None, "v1.0.0");

    let updated = packs
        .fetch_update(&added.pack, Some("v2.0.0"), None, false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    assert_eq!(updated.manifest.version, "2.0.0");
    assert_git_origin(&updated.origin, "local_git_pack", None, "v2.0.0");
}

#[tokio::test]
async fn relative_local_monorepo_git_without_dot_slash_resolves_in_add_and_update() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let ws = project(&repo, root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let (stop, quiet) = (Stop::new(), |_: Remark| {});

    let mono_git = repo.join("mono_git");
    std::fs::create_dir_all(&mono_git).unwrap();
    init_repo(&mono_git);
    commit_pack_tag(&mono_git, &mono_git.join("packs/sub"), "1.0.0", "v1.0.0");
    commit_pack_tag(&mono_git, &mono_git.join("packs/sub"), "2.0.0", "v2.0.0");

    let added = install_source(&packs, "mono_git//packs/sub@v1.0.0").await;
    assert_eq!(added.manifest.version, "1.0.0");
    assert_git_origin(&added.origin, "mono_git", Some("packs/sub"), "v1.0.0");

    let updated = packs
        .fetch_update(&added.pack, Some("v2.0.0"), None, false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    assert_eq!(updated.manifest.version, "2.0.0");
    assert_git_origin(&updated.origin, "mono_git", Some("packs/sub"), "v2.0.0");
}

#[tokio::test]
async fn archive_http_rejects_chunked_stream_over_64mib() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let hdr = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(hdr.as_bytes()).await;
            let chunk = vec![b'A'; ONE_MIB];
            let chunk_hdr = format!("{ONE_MIB:x}\r\n");
            for _ in 0..CHUNK_COUNT_OVER_CAP {
                if socket.write_all(chunk_hdr.as_bytes()).await.is_err()
                    || socket.write_all(&chunk).await.is_err()
                    || socket.write_all(b"\r\n").await.is_err()
                {
                    break;
                }
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
        }
    });

    let root = tempfile::tempdir().unwrap();
    let ws = project(&root.path().join("repo"), root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let url = format!("http://{addr}/chunked.tar.gz");
    let err = packs.fetch(&url, false, &Stop::new()).await.err().unwrap();
    assert!(matches!(
        pack_refusal(err),
        PackRefusal::PackTooLarge {
            limit: PackSizeLimit::ArchiveBytes { .. },
            ..
        }
    ));
}

#[tokio::test]
async fn archive_http_rejects_redirect_loop_past_10_hops() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for hop in 1..=REDIRECT_LOOP_HOPS {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{addr}/hop/{}.tar.gz\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                hop + 1
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        }
    });

    let root = tempfile::tempdir().unwrap();
    let ws = project(&root.path().join("repo"), root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let url = format!("http://{addr}/hop/0.tar.gz");
    let err = packs.fetch(&url, false, &Stop::new()).await.err().unwrap();
    assert!(matches!(err, Error::Failed(_)), "{err:?}");
}

#[tokio::test]
async fn archive_rejects_gzip_stream_bomb() {
    let root = tempfile::tempdir().unwrap();
    let ws = project(&root.path().join("repo"), root.path());
    let packs = ws.packs(PackScope::Project).unwrap();

    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    {
        let mut builder = tar::Builder::new(&mut enc);
        for i in 0..BOMB_DIR_COUNT {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(0o755);
            header.set_size(0);
            header.set_path(format!("d/{i}")).unwrap();
            header.set_cksum();
            builder.append(&header, std::io::empty()).unwrap();
        }
        builder.finish().unwrap();
    }
    let bomb = root.path().join("bomb.tar.gz");
    std::fs::write(&bomb, enc.finish().unwrap()).unwrap();
    let err = packs
        .fetch(bomb.to_str().unwrap(), false, &Stop::new())
        .await
        .err()
        .unwrap();
    assert!(matches!(
        pack_refusal(err),
        PackRefusal::PackTooLarge { .. }
            | PackRefusal::ArchiveUnsafe {
                why: ArchiveFault::Corrupt { .. },
                ..
            }
    ));
}

#[tokio::test]
async fn archive_rejects_duplicate_tar_entries() {
    let root = tempfile::tempdir().unwrap();
    let ws = project(&root.path().join("repo"), root.path());
    let packs = ws.packs(PackScope::Project).unwrap();

    let src = root.path().join("src");
    write_pack(&src);
    let manifest = std::fs::read(src.join("pack.yaml")).unwrap();
    let workflow = std::fs::read(src.join("workflows/review.yaml")).unwrap();
    let dup = root.path().join("dup.tar.gz");
    std::fs::write(
        &dup,
        build_tar_gz(&[
            ("pack.yaml", &manifest),
            ("workflows/review.yaml", &workflow),
            ("workflows/review.yaml", &workflow),
        ]),
    )
    .unwrap();
    let err = packs
        .fetch(dup.to_str().unwrap(), false, &Stop::new())
        .await
        .err()
        .unwrap();
    assert!(matches!(
        pack_refusal(err),
        PackRefusal::ArchiveUnsafe {
            why: ArchiveFault::Corrupt { .. },
            ..
        }
    ));
}
