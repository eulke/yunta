use super::{is_loopback_http, split_directory, split_source_and_ref, PackSource};

/// A pin follows the source's path, after its last `@`.
#[test]
fn a_pin_after_the_path_is_the_ref() {
    assert_eq!(
        split_source_and_ref("github.com/acme/review-pack@v1.2.0"),
        ("github.com/acme/review-pack", Some("v1.2.0"))
    );
    assert_eq!(
        split_source_and_ref("git@github.com:acme/review-pack.git@v1"),
        ("git@github.com:acme/review-pack.git", Some("v1"))
    );
    assert_eq!(
        split_source_and_ref("github.com/acme/packs//review@v1.2.0"),
        ("github.com/acme/packs//review", Some("v1.2.0"))
    );
}

/// The `@` of an SSH shorthand is the user's, never a pin: before the path,
/// or, with no `/` at all, followed by the `host:` git never takes in a ref.
#[test]
fn the_at_of_an_ssh_shorthand_is_never_a_pin() {
    assert_eq!(
        split_source_and_ref("git@github.com:acme/review-pack.git"),
        ("git@github.com:acme/review-pack.git", None)
    );
    assert_eq!(
        split_source_and_ref("git@host:review-pack.git"),
        ("git@host:review-pack.git", None)
    );
}

/// The directory follows the first `//` after a scheme's own: a URL, a
/// `file://` path, an SSH shorthand and a bare path each name theirs, and the
/// `//` of a scheme alone names none.
#[test]
fn the_directory_follows_the_first_double_slash_after_the_scheme() {
    assert_eq!(
        split_directory("https://github.com/acme/mono//packs/review"),
        ("https://github.com/acme/mono", Some("packs/review"))
    );
    assert_eq!(
        split_directory("file:///srv/mono//packs/review"),
        ("file:///srv/mono", Some("packs/review"))
    );
    assert_eq!(
        split_directory("git@github.com:acme/mono.git//packs/review"),
        ("git@github.com:acme/mono.git", Some("packs/review"))
    );
    assert_eq!(
        split_directory("../mono//packs/review"),
        ("../mono", Some("packs/review"))
    );
    assert_eq!(
        split_directory("https://github.com/acme/review-pack"),
        ("https://github.com/acme/review-pack", None)
    );
    assert_eq!(
        split_directory("/srv/review-pack"),
        ("/srv/review-pack", None)
    );
}

/// The lock records the repository as git clones it, then the directory, which
/// an update reads back as the same source; a source with no directory, or a
/// `//` naming nothing, records the repository alone.
#[test]
fn a_recorded_source_reads_back_as_itself() {
    let named = |spec: &str| PackSource::read(spec).ok().map(|source| source.recorded());
    assert_eq!(
        named("github.com/acme/mono//packs/./review"),
        Some("https://github.com/acme/mono//packs/review".to_string())
    );
    assert_eq!(
        named("https://github.com/acme/mono//packs/review"),
        Some("https://github.com/acme/mono//packs/review".to_string())
    );
    assert_eq!(
        named("github.com/acme/review-pack"),
        Some("https://github.com/acme/review-pack".to_string())
    );
    assert_eq!(named("../mono//"), Some("../mono".to_string()));
}

#[test]
fn loopback_http_rejects_userinfo_bypass_and_accepts_ipv6_loopback() {
    assert!(is_loopback_http("http://127.0.0.1:8080/pack.tar.gz"));
    assert!(is_loopback_http("http://localhost/pack.tar.gz"));
    assert!(is_loopback_http("http://[::1]:8080/pack.tar.gz"));
    assert!(is_loopback_http("http://[::1]/pack.tar.gz"));

    assert!(!is_loopback_http(
        "http://localhost:pass@nonexistent.example/pack.tar.gz"
    ));
    assert!(!is_loopback_http("http://127.0.0.1:x@evil.com/pack.tar.gz"));
    assert!(!is_loopback_http("http://[::1]@evil.com/pack.tar.gz"));
    assert!(!is_loopback_http("http://example.com/pack.tar.gz"));
    assert!(!is_loopback_http("https://localhost/pack.tar.gz"));
}

#[test]
fn named_at_preserves_existing_relative_paths_without_dot_slash_and_keeps_remotes_https() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("mypack.tar.gz"), b"tgz").unwrap();
    std::fs::create_dir_all(root.path().join("vendor/pack")).unwrap();

    let (arc, arc_ref) = PackSource::named_at("mypack.tar.gz", root.path(), None).unwrap();
    assert_eq!(arc.recorded(), "mypack.tar.gz");
    assert_eq!(arc_ref, None);

    let (dir, dir_ref) = PackSource::named_at("vendor/pack", root.path(), None).unwrap();
    assert_eq!(dir.recorded(), "vendor/pack");
    assert_eq!(dir_ref, None);

    let (remote, rem_ref) =
        PackSource::named_at("github.com/org/repo@v1.0.0", root.path(), None).unwrap();
    assert_eq!(remote.recorded(), "https://github.com/org/repo");
    assert_eq!(rem_ref, Some("v1.0.0"));
}

#[test]
fn from_lock_at_preserves_existing_relative_repo_with_subdir_and_keeps_remote_https() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("local_git_pack")).unwrap();

    let local =
        PackSource::from_lock_at("local_git_pack", Some("packs/sub"), Some(root.path()), None)
            .unwrap();
    assert_eq!(local.recorded(), "local_git_pack//packs/sub");

    let remote =
        PackSource::from_lock_at("github.com/org/repo", None, Some(root.path()), None).unwrap();
    assert_eq!(remote.recorded(), "https://github.com/org/repo");
}
