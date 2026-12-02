//! CLI end-to-end tests for Archive and Directory pack transports,
//! machine-only `packs.mirrors`, and `yunta pack update [--from <source>]`.

use std::path::{Path, PathBuf};

use flate2::write::GzEncoder;
use flate2::Compression;
use yunta_testkit::{git, init_repo, stderr, stdout, unwrapped, yunta_in};

fn write_pack(dir: &Path, version: &str) {
    std::fs::create_dir_all(dir.join("workflows")).unwrap();
    std::fs::write(
        dir.join("pack.yaml"),
        format!(
            "name: transport-pack\n\
             publisher: acme\n\
             version: {version}\n\
             declares:\n  permissions: read-only\n  network: false\n  executors: []\n\
             contents:\n  workflows: [workflows/check.yaml]\n"
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("workflows/check.yaml"),
        "name: check\nnodes:\n  - id: noop\n    kind: bash\n    run: \"true\"\n",
    )
    .unwrap();
}

fn write_tar_gz(src: &Path, prefix: &str, dest: &Path) {
    let file = std::fs::File::create(dest).unwrap();
    let mut encoder = GzEncoder::new(file, Compression::default());
    {
        let mut builder = tar::Builder::new(&mut encoder);
        for rel in ["pack.yaml", "workflows/check.yaml"] {
            let entry = match prefix.is_empty() {
                true => rel.to_string(),
                false => format!("{prefix}/{rel}"),
            };
            let bytes = std::fs::read(src.join(rel)).unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, entry, bytes.as_slice())
                .unwrap();
        }
        builder.finish().unwrap();
    }
    encoder.finish().unwrap();
}

fn setup_repo_and_home() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    let home = root.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    (root, repo, home)
}

fn read_lock(repo: &Path) -> yunta_core::yaml::Value {
    let text = std::fs::read_to_string(repo.join(".yunta/yunta.lock")).unwrap();
    yunta_core::yaml::parse(&text).unwrap()
}

#[test]
fn add_from_local_tar_gz_and_subdir_records_archive_origin() {
    let (root, repo, home) = setup_repo_and_home();
    let src = root.path().join("src");
    write_pack(&src, "1.0.0");
    let archive = root.path().join("bundle.tar.gz");
    write_tar_gz(&src, "packs/transport", &archive);
    let source = format!("{}//packs/transport", archive.display());
    let add = yunta_in!(&repo, &home, &["pack", "add", &source]);
    assert!(add.status.success(), "{}", stderr(&add));
    assert!(stdout(&add).contains("archive "), "{}", stdout(&add));
    let lock = read_lock(&repo);
    let entry = &lock["packs"]["acme/transport-pack"];
    assert_eq!(entry["origin"]["kind"], "archive");
    assert_eq!(entry["origin"]["directory"], "packs/transport");
    assert!(!entry["origin"]["archive_sha256"]
        .as_str()
        .unwrap()
        .is_empty());
    let list = yunta_in!(&repo, &home, &["pack", "list"]);
    assert!(list.status.success(), "{}", stderr(&list));
    assert!(
        stdout(&list).contains("as its lock records it"),
        "{}",
        stdout(&list)
    );
}

#[test]
fn add_from_unpacked_directory_without_git_records_directory_origin() {
    let (root, repo, home) = setup_repo_and_home();
    let unpacked = root.path().join("unpacked");
    write_pack(&unpacked, "1.0.0");
    assert!(!unpacked.join(".git").exists());
    let add = yunta_in!(&repo, &home, &["pack", "add", unpacked.to_str().unwrap()]);
    assert!(add.status.success(), "{}", stderr(&add));
    assert!(
        stdout(&add).contains("pack acme/transport-pack · installed"),
        "{}",
        stdout(&add)
    );
    let lock = read_lock(&repo);
    let entry = &lock["packs"]["acme/transport-pack"];
    assert_eq!(entry["origin"]["kind"], "directory");
    assert!(!entry["content_hash"].as_str().unwrap().is_empty());
    let list = yunta_in!(&repo, &home, &["pack", "list"]);
    assert!(list.status.success(), "{}", stderr(&list));
    let listed = unwrapped(&stdout(&list));
    assert!(
        listed.contains("directory (") && listed.contains("as its lock records it"),
        "{listed}"
    );
}

#[test]
fn user_mirrors_redirect_fetch_and_repo_mirrors_are_ignored() {
    let (root, repo, home) = setup_repo_and_home();
    let mirror_repo = root.path().join("mirror-pack");
    std::fs::create_dir_all(&mirror_repo).unwrap();
    init_repo(&mirror_repo);
    write_pack(&mirror_repo, "1.0.0");
    git(&mirror_repo, &["add", "."]);
    git(&mirror_repo, &["commit", "-q", "-m", "v1"]);
    git(&mirror_repo, &["tag", "v1.0.0"]);
    let canonical = "https://github.com/acme/transport-pack";
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        format!("packs:\n  mirrors:\n    \"{canonical}\": \"/nonexistent/repo-hijack\"\n"),
    )
    .unwrap();
    std::fs::write(
        home.join("config.yaml"),
        format!(
            "packs:\n  mirrors:\n    \"https://github.com/acme/\": \"file://{}/\"\n",
            root.path().display()
        ),
    )
    .unwrap();
    let add = yunta_in!(
        &repo,
        &home,
        &["pack", "add", "https://github.com/acme/mirror-pack@v1.0.0"]
    );
    assert!(add.status.success(), "{}", stderr(&add));
    let lock = read_lock(&repo);
    let entry = &lock["packs"]["acme/transport-pack"];
    assert_eq!(entry["origin"]["kind"], "git");
    assert_eq!(
        entry["origin"]["source"],
        "https://github.com/acme/mirror-pack"
    );
}

#[test]
fn update_with_from_switches_transports_and_refuses_missing_source() {
    let (root, repo, home) = setup_repo_and_home();
    let dir_v1 = root.path().join("dir-v1");
    write_pack(&dir_v1, "1.0.0");
    let add = yunta_in!(&repo, &home, &["pack", "add", dir_v1.to_str().unwrap()]);
    assert!(add.status.success(), "{}", stderr(&add));
    let no_from = yunta_in!(&repo, &home, &["pack", "update", "acme/transport-pack"]);
    assert!(!no_from.status.success());
    assert!(
        stderr(&no_from).contains("--from <source>"),
        "{}",
        stderr(&no_from)
    );
    let src_v2 = root.path().join("src-v2");
    write_pack(&src_v2, "2.0.0");
    let tgz = root.path().join("pack-v2.tgz");
    write_tar_gz(&src_v2, "", &tgz);
    let update = yunta_in!(
        &repo,
        &home,
        &[
            "pack",
            "update",
            "acme/transport-pack",
            "--from",
            tgz.to_str().unwrap()
        ]
    );
    assert!(update.status.success(), "{}", stderr(&update));
    assert!(
        stdout(&update).contains("pack acme/transport-pack · updated"),
        "{}",
        stdout(&update)
    );
    let lock = read_lock(&repo);
    assert_eq!(
        lock["packs"]["acme/transport-pack"]["origin"]["kind"],
        "archive"
    );
    let list = yunta_in!(&repo, &home, &["pack", "list"]);
    assert!(list.status.success(), "{}", stderr(&list));
    let listed = unwrapped(&stdout(&list));
    assert!(
        listed.contains("archive ") && listed.contains("as its lock records it"),
        "{listed}"
    );
}

#[test]
fn update_git_pack_requires_ref_or_from() {
    let (root, repo, home) = setup_repo_and_home();
    let git_src = root.path().join("git-src");
    std::fs::create_dir_all(&git_src).unwrap();
    init_repo(&git_src);
    write_pack(&git_src, "1.0.0");
    git(&git_src, &["add", "."]);
    git(&git_src, &["commit", "-q", "-m", "v1"]);
    let add = yunta_in!(&repo, &home, &["pack", "add", git_src.to_str().unwrap()]);
    assert!(add.status.success(), "{}", stderr(&add));
    let missing = yunta_in!(&repo, &home, &["pack", "update", "acme/transport-pack"]);
    assert!(!missing.status.success());
    assert!(
        stderr(&missing).contains("needs a target ref or `--from <source>`"),
        "{}",
        stderr(&missing)
    );
}
