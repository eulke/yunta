use super::*;

#[test]
fn an_exact_glob_selects_its_path_and_nothing_its_characters_could_spell() {
    let exact = ScopeGlob::exact(Path::new("src/a[1].rs")).unwrap();
    let set = scope_globset(&[exact]).unwrap();
    assert!(set.is_match("src/a[1].rs"));
    assert!(!set.is_match("src/a1.rs"));
    let named = Path::new("docs/{draft}\\x.md");
    let exact = ScopeGlob::exact(named).unwrap();
    assert_eq!(exact.exact_path().as_deref(), Some(named));
    assert_eq!(ScopeGlob::from("src/*.rs").exact_path(), None);
    let set = scope_globset(&[exact]).unwrap();
    assert!(set.is_match("docs/{draft}\\x.md"));
    assert!(!set.is_match("docs/draftx.md"));
    assert!(!set.is_match("docs/draft\\x.md"));
}

#[test]
fn a_star_never_crosses_a_directory_and_a_double_star_does() {
    let set = scope_globset(&["src/*.rs".into()]).unwrap();
    assert!(set.is_match("src/lib.rs"));
    assert!(!set.is_match("src/deep/nested.rs"));
    let set = scope_globset(&["src/**".into()]).unwrap();
    assert!(set.is_match("src/deep/nested.rs"));
}

#[test]
fn a_class_and_a_question_mark_never_stand_for_a_separator() {
    for (pattern, across) in [
        ("src[!x]main.rs", "src/main.rs"),
        ("a[.-0]b", "a/b"),
        ("abc[/]def", "abc/def"),
        ("src?main.rs", "src/main.rs"),
    ] {
        let set = scope_globset(&[pattern.into()]).unwrap();
        assert!(!set.is_match(across), "`{pattern}` selects `{across}`");
    }
    let set = scope_globset(&["docs/[!_]*.md".into(), "a[.-0]b".into()]).unwrap();
    assert!(set.is_match("docs/a.md"));
    assert!(!set.is_match("docs/_a.md"));
    assert!(set.is_match("a.b"));
    assert!(set.is_match("a0b"));
}

#[test]
fn a_pattern_that_does_not_compile_has_no_scope_glob() {
    let error = "src/[unclosed".parse::<ScopeGlob>().unwrap_err();
    assert_eq!(error.pattern, "src/[unclosed");
}

#[test]
fn a_wildcard_deny_reaches_only_the_paths_it_can_select() {
    let lock = [ScopeGlob::from("**/*.lock")];
    assert!(!reaches_any(&ScopeGlob::from("src/a.rs"), &lock));
    assert!(reaches_any(&ScopeGlob::from("vendor/x.lock"), &lock));
    assert!(!reaches_any(&ScopeGlob::from("**/*_test.rs"), &lock));
}

#[test]
fn two_wildcards_relate_only_when_their_prefixes_and_suffixes_agree() {
    assert!(might_overlap(
        &ScopeGlob::from("src/**"),
        &ScopeGlob::from("src/*.rs")
    ));
    assert!(!might_overlap(
        &ScopeGlob::from("src/*.rs"),
        &ScopeGlob::from("docs/*.md")
    ));
    assert!(!might_overlap(
        &ScopeGlob::from("*.rs"),
        &ScopeGlob::from("*.md")
    ));
}

#[test]
fn a_literal_is_tested_with_the_other_glob_as_a_matcher() {
    assert!(might_overlap(
        &ScopeGlob::from("src/lib.rs"),
        &ScopeGlob::from("src/**")
    ));
    assert!(!might_overlap(
        &ScopeGlob::from("src/lib.rs"),
        &ScopeGlob::from("docs/**")
    ));
}

#[test]
fn an_escape_is_read_as_the_character_it_spells() {
    // On unix `\b` is `b`, so `a\b*` selects `ab` followed by anything.
    assert!(might_overlap(
        &ScopeGlob::from("a\\b*"),
        &ScopeGlob::from("ab*")
    ));
}

#[test]
fn a_star_inside_an_alternation_promises_no_suffix() {
    // `a{*,b}` selects `axz`, which `*z` selects too.
    assert!(might_overlap(
        &ScopeGlob::from("a{*,b}"),
        &ScopeGlob::from("*z")
    ));
}

#[test]
fn an_escape_promises_no_prefix_so_its_pattern_may_overlap() {
    // `\*` is a literal star, which the text before the wildcard does not
    // promise: the pattern is not taken for a literal, so it may overlap.
    assert!(might_overlap(
        &ScopeGlob::from("x\\*"),
        &ScopeGlob::from("y/*")
    ));
}

#[test]
fn a_glob_names_the_directory_before_its_first_wildcard() {
    let tree = |glob: &str| ScopeGlob::from(glob).tree().map(str::to_string);
    assert_eq!(tree(".codex/**").as_deref(), Some(".codex"));
    assert_eq!(tree("src/a*.rs").as_deref(), Some("src"));
    assert_eq!(tree("config/secrets.yaml").as_deref(), Some("config"));
    assert_eq!(tree("**/AGENTS.md"), None);
    assert_eq!(tree(".mcp.json"), None);
    assert_eq!(tree("*.lock"), None);
}

#[test]
fn only_a_directory_then_a_double_star_selects_a_whole_tree() {
    let whole = |glob: &str| ScopeGlob::from(glob).whole_tree().map(str::to_string);
    assert_eq!(whole(".codex/**").as_deref(), Some(".codex"));
    assert_eq!(whole(".git/**").as_deref(), Some(".git"));
    assert_eq!(
        whole("src/generated/**/*").as_deref(),
        Some("src/generated")
    );
    assert_eq!(whole("src/a*.rs"), None);
    assert_eq!(whole("config/secrets.yaml"), None);
    assert_eq!(whole(".mcp.json"), None);
    assert_eq!(whole("**/AGENTS.md"), None);
    assert_eq!(whole("*.lock"), None);
    assert_eq!(whole("src/*/gen/**"), None);
    assert_eq!(whole("**"), None);
}
