//! Tests for machine-only `packs.mirrors` (`org > user`, repo-config
//! isolation, canonical lock preservation) and `Packs::fetch_update --from`.

use std::path::Path;

use flate2::write::GzEncoder;
use flate2::Compression;
use yunta_api::{Error, Remark, SetupPack, Stop};
use yunta_core::refusal::PackRefusal;
use yunta_core::{sha256_hex, Env, PackOrigin, PackScope};
use yunta_render::refusal::Refused;
use yunta_testkit::reference_pack::{out_of_reach, ReferencePack};
use yunta_testkit::{init_repo, write};
use yunta_testkit_core::FIXED_VERSION;

use super::{pack_repo, project, read_lock, workspace, write_pack};

fn build_pack_tgz(src: &Path) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = tar::Builder::new(&mut encoder);
        for rel in ["pack.yaml", "workflows/review.yaml"] {
            let body = std::fs::read(src.join(rel)).unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, rel, body.as_slice())
                .unwrap();
        }
        builder.finish().unwrap();
    }
    encoder.finish().unwrap()
}

fn pack_refusal(err: Error) -> PackRefusal {
    match err {
        Error::Refused(Refused::Pack(refusal)) => *refusal,
        other => panic!("expected pack refusal, got {other:?}"),
    }
}

fn setup_mirrored_workspace(
    root: &Path,
    mirror_git: &Path,
    mirror_tgz: &Path,
) -> yunta_api::Workspace {
    let repo = root.join("repo");
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    init_repo(&repo);
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        "packs:\n  mirrors:\n    \"https://github.com/acme/\": \"/nonexistent/repo-hijack/\"\n",
    )
    .unwrap();
    let ws = workspace(&repo, root);
    std::fs::create_dir_all(ws.env.yunta_home.as_ref().unwrap()).unwrap();
    std::fs::write(
        ws.env.org_config.as_ref().unwrap(),
        format!(
            "packs:\n  mirrors:\n    \"https://github.com/acme/review\": \"{}\"\n",
            mirror_git.display()
        ),
    )
    .unwrap();
    std::fs::write(
        ws.env.yunta_home.as_ref().unwrap().join("config.yaml"),
        format!(
            "packs:\n  mirrors:\n    \"https://github.com/acme/review\": \"/user/loses\"\n    \
             \"https://github.com/acme/archive-pack\": \"{}\"\n",
            mirror_tgz.display()
        ),
    )
    .unwrap();
    ws
}

#[tokio::test]
async fn machine_mirrors_rewrite_git_and_archive_while_repo_config_is_ignored() {
    let root = tempfile::tempdir().unwrap();
    let mirror_git = root.path().join("mirror-git");
    pack_repo(&mirror_git);
    let mirror_tgz = root.path().join("mirror.tar.gz");
    std::fs::write(&mirror_tgz, build_pack_tgz(&mirror_git)).unwrap();

    let ws = setup_mirrored_workspace(root.path(), &mirror_git, &mirror_tgz);
    let packs = ws.packs(PackScope::Project).unwrap();
    let (stop, quiet) = (Stop::new(), |_: Remark| {});

    let installed = packs
        .fetch("https://github.com/acme/review", false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    assert_eq!(
        installed.origin.source_spec(),
        "https://github.com/acme/review"
    );
    assert!(matches!(installed.origin, PackOrigin::Git { .. }));
    packs.remove(&installed.pack, &quiet, &stop).await.unwrap();

    let installed_arc = packs
        .fetch("https://github.com/acme/archive-pack@v1.0.0", false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    assert_eq!(
        installed_arc.origin,
        PackOrigin::Archive {
            source: "https://github.com/acme/archive-pack".to_string(),
            directory: None,
            archive_sha256: sha256_hex(&std::fs::read(&mirror_tgz).unwrap()),
        }
    );
}

#[tokio::test]
async fn fetch_update_refuses_missing_or_conflicting_refs() {
    let root = tempfile::tempdir().unwrap();
    let upstream = root.path().join("upstream");
    pack_repo(&upstream);
    let ws = project(&root.path().join("repo"), root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let (stop, quiet) = (Stop::new(), |_: Remark| {});

    let installed = packs
        .fetch(upstream.to_str().unwrap(), false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    let missing = packs
        .fetch_update(&installed.pack, None, None, false, &stop)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        pack_refusal(missing),
        PackRefusal::UpdateRequiresRef { .. }
    ));

    let from = format!("{}@v2", upstream.display());
    let conflict = packs
        .fetch_update(&installed.pack, Some("v1"), Some(&from), false, &stop)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        pack_refusal(conflict),
        PackRefusal::ConflictingUpdateRef { .. }
    ));
}

#[tokio::test]
async fn fetch_update_relocates_across_transports_with_from() {
    let root = tempfile::tempdir().unwrap();
    let upstream = root.path().join("upstream");
    pack_repo(&upstream);
    let repo = root.path().join("repo");
    let ws = project(&repo, root.path());
    let packs = ws.packs(PackScope::Project).unwrap();
    let (stop, quiet) = (Stop::new(), |_: Remark| {});

    let installed = packs
        .fetch(upstream.to_str().unwrap(), false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    let new_dir = root.path().join("relocated-dir");
    write_pack(&new_dir);
    std::fs::write(
        new_dir.join("pack.yaml"),
        std::fs::read_to_string(new_dir.join("pack.yaml"))
            .unwrap()
            .replace("1.0.0", "2.0.0"),
    )
    .unwrap();
    let updated = packs
        .fetch_update(
            &installed.pack,
            None,
            Some(new_dir.to_str().unwrap()),
            false,
            &stop,
        )
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    assert_eq!(updated.manifest.version, "2.0.0");
    assert_eq!(
        read_lock(&repo).packs[&installed.pack].origin,
        PackOrigin::Directory { path: new_dir }
    );
}

fn versioned_pack_repo(dir: &Path, version: &str) {
    pack_repo(dir);
    std::fs::write(
        dir.join("pack.yaml"),
        std::fs::read_to_string(dir.join("pack.yaml"))
            .unwrap()
            .replace("1.0.0", version),
    )
    .unwrap();
    yunta_testkit::git(dir, &["add", "."]);
    yunta_testkit::git(dir, &["commit", "-q", "-m", version]);
}

#[tokio::test]
async fn org_mirror_with_trailing_slash_beats_user_mirror_without_trailing_slash() {
    let root = tempfile::tempdir().unwrap();
    let (org_git, user_git) = (root.path().join("org-git"), root.path().join("user-git"));
    versioned_pack_repo(&org_git, "9.9.9");
    versioned_pack_repo(&user_git, "0.0.1");

    let ws = project(&root.path().join("repo"), root.path());
    std::fs::create_dir_all(ws.env.yunta_home.as_ref().unwrap()).unwrap();
    std::fs::write(
        ws.env.org_config.as_ref().unwrap(),
        format!(
            "packs:\n  mirrors:\n    \"https://github.com/acme/review/\": \"{}\"\n",
            org_git.display()
        ),
    )
    .unwrap();
    std::fs::write(
        ws.env.yunta_home.as_ref().unwrap().join("config.yaml"),
        format!(
            "packs:\n  mirrors:\n    \"https://github.com/acme/review\": \"{}\"\n",
            user_git.display()
        ),
    )
    .unwrap();

    let (packs, stop, quiet) = (
        ws.packs(PackScope::Project).unwrap(),
        Stop::new(),
        |_: Remark| {},
    );
    let installed = packs
        .fetch("https://github.com/acme/review", false, &stop)
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    assert_eq!(installed.manifest.version, "9.9.9");
}

async fn seed_user_fragua(root: &Path) -> (yunta_core::Env, std::path::PathBuf) {
    let reference = ReferencePack::made(&root.join("upstream/yunta"), FIXED_VERSION);
    let seed_ws = project(&root.join("seed"), root);
    let stop = Stop::new();
    let quiet = |_: Remark| {};
    seed_ws
        .packs(PackScope::User)
        .unwrap()
        .fetch(
            SetupPack::released_with(FIXED_VERSION).source(),
            true,
            &stop,
        )
        .await
        .unwrap()
        .install(&quiet, &stop)
        .await
        .unwrap();
    let _ = reference;
    let nowhere = out_of_reach(&root.join("nowhere"));
    let mut env = seed_ws.env;
    env.subprocess_vars = nowhere;
    (env, root.join("home/packs/yunta/fragua"))
}

fn ws_with_env(repo: &Path, root: &Path, env: &Env) -> yunta_api::Workspace {
    let mut ws = project(repo, root);
    ws.env = env.clone();
    ws
}

#[tokio::test]
async fn setup_pack_promotion_falls_back_to_directory_when_user_lock_corrupt() {
    let root = tempfile::tempdir().unwrap();
    let (env, user_pack_dir) = seed_user_fragua(root.path()).await;
    std::fs::write(root.path().join("home/yunta.lock"), "not: [valid").unwrap();
    let ws = ws_with_env(&root.path().join("r1"), root.path(), &env);
    let fetched = SetupPack::released_with(FIXED_VERSION)
        .fetched_for_the_project(&ws, &Stop::new())
        .await
        .unwrap();
    assert_eq!(
        fetched.origin(),
        &PackOrigin::Directory {
            path: user_pack_dir
        }
    );
}

#[tokio::test]
async fn setup_pack_promotion_falls_back_to_directory_when_user_lock_hash_mismatches() {
    let root = tempfile::tempdir().unwrap();
    let (env, user_pack_dir) = seed_user_fragua(root.path()).await;
    let mut lock = yunta_core::PackLock::default();
    lock.packs.insert(
        "yunta/fragua".parse().unwrap(),
        yunta_core::PackLockEntry {
            publisher: "yunta".parse().unwrap(),
            name: "fragua".parse().unwrap(),
            origin: PackOrigin::Git {
                source: "https://example.com/yunta/yunta".to_string(),
                directory: Some("packs/fragua".to_string()),
                r#ref: "v1".to_string(),
                commit: "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
            },
            content_hash: sha256_hex(b"stale"),
        },
    );
    let bytes = yunta_core::persisted::PersistedDoc::of(lock)
        .write()
        .unwrap();
    std::fs::write(root.path().join("home/yunta.lock"), bytes).unwrap();
    let ws = ws_with_env(&root.path().join("r2"), root.path(), &env);
    let fetched = SetupPack::released_with(FIXED_VERSION)
        .fetched_for_the_project(&ws, &Stop::new())
        .await
        .unwrap();
    assert_eq!(
        fetched.origin(),
        &PackOrigin::Directory {
            path: user_pack_dir
        }
    );
}

#[tokio::test]
async fn setup_pack_promotion_refuses_tampered_user_manifest_as_another_pack() {
    let root = tempfile::tempdir().unwrap();
    let (env, user_pack_dir) = seed_user_fragua(root.path()).await;
    write(
        &user_pack_dir.join("pack.yaml"),
        &std::fs::read_to_string(user_pack_dir.join("pack.yaml"))
            .unwrap()
            .replace("name: fragua", "name: impostor"),
    );
    let ws = ws_with_env(&root.path().join("r3"), root.path(), &env);
    let err = SetupPack::released_with(FIXED_VERSION)
        .fetched_for_the_project(&ws, &Stop::new())
        .await
        .err()
        .unwrap();
    assert!(matches!(pack_refusal(err), PackRefusal::AnotherPack { .. }));
}
