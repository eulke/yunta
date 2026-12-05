//! The pack a setup installs, and the runner roles a setup proposes with it: the Yunta
//! repository's reference pack at the tag of the binary's version, fetched here from the
//! test kit's stand-in for that repository, the tag alone; a draft proposing with it
//! fetched proposes what `init` proposes once that pack is installed; and a setup writes
//! the default runner of the proposal it was answered from.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use yunta_api::{ProposedRunners, SetupPack, SetupPackFound, Stop, Workspace};
use yunta_core::disk::SystemDisk;
use yunta_core::process::SearchPath;
use yunta_core::{
    BinaryVersion, Env, PackRef, PackScope, ProcessSecrets, RunnerName, SystemIdSource,
};
use yunta_testkit::reference_pack::{out_of_reach, ReferencePack, YUNTA_REPOSITORY};
use yunta_testkit::{git_output, init_repo, write};
use yunta_testkit_core::{FixedClock, FIXED_VERSION};

/// The setup's pack is fragua, fetched from the Yunta repository's `packs/fragua` at the
/// tag of the version handed in, whatever version this build is at.
#[test]
fn the_setup_pack_is_fetched_at_the_tag_of_the_version_handed_in() {
    let pack = SetupPack::released_with(BinaryVersion::from_static("1.2.3"));
    let fragua: PackRef = "yunta/fragua".parse().expect("a pack");
    assert_eq!(pack.pack(), &fragua);
    let source = format!("{YUNTA_REPOSITORY}//packs/fragua@v1.2.3");
    assert_eq!(pack.source(), source);
}

/// A version whose parts run to two digits is tagged whole.
#[test]
fn a_version_of_wider_parts_is_tagged_whole() {
    let pack = SetupPack::released_with(BinaryVersion::from_static("10.20.30"));
    let source = format!("{YUNTA_REPOSITORY}//packs/fragua@v10.20.30");
    assert_eq!(pack.source(), source);
}

/// A repository with no workflow, its draft proposing with the reference pack fetched,
/// proposes fragua's five roles, in the order `init` proposes them once the pack is
/// installed.
#[tokio::test]
async fn a_repository_with_no_workflow_proposes_the_fetched_pack_s_roles() {
    let root = tempfile::tempdir().expect("a temporary root");
    let reference = ReferencePack::made(&root.path().join("upstream/yunta"), FIXED_VERSION);
    let proposing = never_set_up(root.path(), "proposing");
    let installed = never_set_up(root.path(), "installed");

    let proposed = proposed_with_the_pack_fetched(&proposing, root.path(), &reference).await;
    let after_install = proposed_after_the_install(&installed, root.path(), &reference).await;

    assert_eq!(proposed, after_install);
    let roles: Vec<&str> = proposed.roles().iter().map(RunnerName::as_str).collect();
    assert_eq!(
        roles,
        [
            "planner",
            "executor",
            "reviewer",
            "reviewer-alt",
            "mechanical"
        ]
    );
    assert!(
        !proposing.join(".yunta").exists(),
        "proposing with a fetched pack writes nothing into the repository"
    );
}

/// A repository whose own workflow names roles proposes them first, then the fetched
/// pack's it does not name, as `init` does once the pack is installed.
#[tokio::test]
async fn the_repository_s_own_roles_come_before_the_pack_s() {
    let root = tempfile::tempdir().expect("a temporary root");
    let reference = ReferencePack::made(&root.path().join("upstream/yunta"), FIXED_VERSION);
    let proposing = never_set_up(root.path(), "proposing");
    let installed = never_set_up(root.path(), "installed");
    for repo in [&proposing, &installed] {
        write(&repo.join(".yunta/workflows/docs.yaml"), DOCS);
    }

    let proposed = proposed_with_the_pack_fetched(&proposing, root.path(), &reference).await;
    let after_install = proposed_after_the_install(&installed, root.path(), &reference).await;

    assert_eq!(proposed, after_install);
    let roles: Vec<&str> = proposed.roles().iter().map(RunnerName::as_str).collect();
    assert_eq!(
        roles,
        [
            "writer",
            "reviewer",
            "planner",
            "executor",
            "reviewer-alt",
            "mechanical"
        ]
    );
}

/// Where the user's packs, which every project reads, hold one of their own and a copy of
/// fragua, a draft proposing with fragua fetched proposes what `init` proposes once fragua is
/// installed in the project: the user's pack's roles where the catalog lists it, and nothing
/// of the user's copy of fragua, which the project's copy shadows whole.
#[tokio::test]
async fn the_user_s_packs_propose_as_they_will_once_the_project_installs_its_pack() {
    let root = tempfile::tempdir().expect("a temporary root");
    let reference = ReferencePack::made(&root.path().join("upstream/yunta"), FIXED_VERSION);
    let users = root.path().join("home/packs");
    stored_pack(&users, ("acme", "docs-pack"), "docs", DOCS);
    stored_pack(&users, ("yunta", "fragua"), "audit", AUDIT);
    let proposing = never_set_up(root.path(), "proposing");
    let installed = never_set_up(root.path(), "installed");

    let proposed = proposed_with_the_pack_fetched(&proposing, root.path(), &reference).await;
    let after_install = proposed_after_the_install(&installed, root.path(), &reference).await;

    assert_eq!(proposed, after_install);
    let roles: Vec<&str> = proposed.roles().iter().map(RunnerName::as_str).collect();
    assert_eq!(
        roles,
        [
            "writer",
            "reviewer",
            "planner",
            "executor",
            "reviewer-alt",
            "mechanical"
        ]
    );
}

/// Where the user's packs, which every project reads, hold the setup's pack and the
/// repository does not, the setup reads the user's copy, at the version its manifest names,
/// and fetches nothing, its git pointed where no repository stands; the project proposes the
/// user's copy's roles. Where the repository vendors a copy of its own, that one is read.
#[tokio::test]
async fn the_users_copy_of_the_setups_pack_is_read_and_nothing_is_fetched() {
    let root = tempfile::tempdir().expect("a temporary root");
    stored_pack(
        &root.path().join("home/packs"),
        ("yunta", "fragua"),
        "audit",
        AUDIT,
    );
    let repo = never_set_up(root.path(), "among-the-users");
    let nowhere = out_of_reach(&root.path().join("nowhere"));
    let workspace = workspace_reaching(&repo, root.path(), nowhere);
    let stop = Stop::new();

    let found = SetupPack::released_with(FIXED_VERSION)
        .found(&workspace, &stop)
        .await;

    let Ok(SetupPackFound::AmongTheUsers { version }) = found else {
        panic!("the user's copy is read, nothing fetched");
    };
    assert_eq!(version, "0.1.0");
    let detected = workspace
        .detect_project(false, &stop)
        .await
        .expect("what setting it up finds");
    let roles: Vec<&str> = (detected.draft.proposed.roles().iter())
        .map(RunnerName::as_str)
        .collect();
    assert_eq!(roles, ["auditor"], "the user's copy's roles");
    stored_pack(
        &repo.join(".yunta/packs"),
        ("yunta", "fragua"),
        "audit",
        AUDIT,
    );
    let vendored = SetupPack::released_with(FIXED_VERSION)
        .found(&workspace, &stop)
        .await;
    assert!(
        matches!(vendored, Ok(SetupPackFound::Vendored)),
        "the repository's own copy is read first"
    );
}

/// A pack, `publisher/name`, under `packs`, a store's packs, the user's or a repository's,
/// declaring the one workflow `text` at `workflows/<workflow>.yaml`, written straight into
/// the store as an install leaves it.
fn stored_pack(packs: &Path, (publisher, name): (&str, &str), workflow: &str, text: &str) {
    let dir = packs.join(publisher).join(name);
    write(
        &dir.join("pack.yaml"),
        &format!(
            "name: {name}\npublisher: {publisher}\nversion: 0.1.0\ndescription: a pack\n\
             declares:\n  permissions: read-only\n  network: false\n  executors: []\n\
             contents:\n  workflows: [workflows/{workflow}.yaml]\n"
        ),
    );
    write(&dir.join(format!("workflows/{workflow}.yaml")), text);
}

/// A workflow whose one node names a role no other workflow names: proposed only where the
/// pack that ships it is read.
const AUDIT: &str = "\
name: audit
nodes:
  - id: audit
    kind: prompt
    runner: auditor
    prompt: audit it
";

/// The setup's pack, named by its tag, is cloned at that tag alone: of a repository whose
/// tag stands on a commit after another, the clone holds one commit.
#[tokio::test]
async fn the_setup_s_pack_is_cloned_at_its_tag_alone() {
    let root = tempfile::tempdir().expect("a temporary root");
    let upstream = root.path().join("upstream/yunta");
    let reference = ReferencePack::made_with_history(&upstream, FIXED_VERSION);
    let repo = never_set_up(root.path(), "fetching");
    let reached = reference.reached_through_its_url();
    let workspace = workspace_reaching(&repo, root.path(), reached);

    let found = SetupPack::released_with(FIXED_VERSION)
        .found(&workspace, &Stop::new())
        .await
        .expect("the setup's pack, fetched");
    let SetupPackFound::Fetched(fetched) = found else {
        panic!("a repository that vendors no pack, whose user's packs hold none, fetches it");
    };

    let commits = git_output(fetched.checkout(), &["rev-list", "--count", "HEAD"]);
    assert_eq!(commits, "1", "the tag's commit alone");
    let tagged = git_output(reference.repository(), &["rev-parse", &FIXED_VERSION.tag()]);
    let cloned = git_output(fetched.checkout(), &["rev-parse", "HEAD"]);
    assert_eq!(cloned, tagged, "the commit the tag names");
}

/// A setup writes the default runner of the proposal it was answered from: a workflow
/// added to the repository after the answer, whose node names a role of its own and
/// another names none, which a proposal worked out again would make the default, changes
/// nothing of it.
#[tokio::test]
async fn a_workflow_added_after_the_answer_leaves_the_default_written() {
    let root = tempfile::tempdir().expect("a temporary root");
    let reference = ReferencePack::made(&root.path().join("upstream/yunta"), FIXED_VERSION);
    let repo = never_set_up(root.path(), "answered");
    let workspace = workspace(&repo, root.path(), &reference);
    let stop = Stop::new();
    let mut detected = workspace
        .detect_project(false, &stop)
        .await
        .expect("what setting it up finds");
    let fetched = workspace
        .packs(PackScope::Project)
        .expect("this project's packs")
        .fetch(
            SetupPack::released_with(FIXED_VERSION).source(),
            false,
            &stop,
        )
        .await
        .expect("the setup's pack, fetched");
    detected.proposing(&fetched);
    let answered_from = detected.draft.proposed.default_runner().cloned();
    let setup = detected.draft.answered("", "", Vec::new());

    write(&repo.join(".yunta/workflows/late.yaml"), LATE);
    detected.proposing(&fetched);
    assert_eq!(
        detected
            .draft
            .proposed
            .default_runner()
            .map(RunnerName::as_str),
        Some("late"),
        "worked out again, the proposal names the late workflow's role"
    );
    detected.write(setup).await.expect("the setup, written");

    let config = std::fs::read_to_string(repo.join(".yunta/config.yaml")).expect("the config");
    let written = default_written(&config);
    assert_eq!(
        written.as_deref(),
        answered_from.as_ref().map(RunnerName::as_str),
        "the default of the proposal answered:\n{config}"
    );
}

#[tokio::test]
async fn setup_pack_promotes_from_user_store_locally_without_network() {
    let root = tempfile::tempdir().expect("a temporary root");
    let reference = ReferencePack::made(&root.path().join("upstream/yunta"), FIXED_VERSION);
    let seed_repo = never_set_up(root.path(), "seed");
    let seed_ws = workspace(&seed_repo, root.path(), &reference);
    let stop = Stop::new();
    let quiet = |_: yunta_api::Remark| {};
    let user_installed = seed_ws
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

    // New repo with unreachable git remote: must promote from user store with zero network.
    let repo = never_set_up(root.path(), "promoted");
    let nowhere = out_of_reach(&root.path().join("nowhere"));
    let ws = workspace_reaching(&repo, root.path(), nowhere);

    let fetched = SetupPack::released_with(FIXED_VERSION)
        .fetched_for_the_project(&ws, &stop)
        .await
        .expect("local user promotion succeeds without network");
    assert_eq!(fetched.origin(), &user_installed.origin);
    let project_installed = fetched.confirmed().install(&quiet, &stop).await.unwrap();
    assert_eq!(project_installed.origin, user_installed.origin);
    assert!(repo.join(".yunta/packs/yunta/fragua/pack.yaml").exists());
}

#[tokio::test]
async fn setup_pack_promotes_unlocked_user_dir_as_directory_origin_without_network() {
    let root = tempfile::tempdir().expect("a temporary root");
    let user_pack_dir = root.path().join("home/packs/yunta/fragua");
    stored_pack(
        &root.path().join("home/packs"),
        ("yunta", "fragua"),
        "audit",
        AUDIT,
    );
    let repo = never_set_up(root.path(), "promoted-dir");
    let nowhere = out_of_reach(&root.path().join("nowhere"));
    let ws = workspace_reaching(&repo, root.path(), nowhere);
    let stop = Stop::new();
    let quiet = |_: yunta_api::Remark| {};

    let fetched = SetupPack::released_with(FIXED_VERSION)
        .fetched_for_the_project(&ws, &stop)
        .await
        .expect("unlocked user pack promotes as Directory origin");
    assert_eq!(
        fetched.origin(),
        &yunta_core::PackOrigin::Directory {
            path: user_pack_dir
        }
    );
    let installed = fetched.install(&quiet, &stop).await.unwrap();
    assert_eq!(installed.pack.to_string(), "yunta/fragua");
}

/// A workflow added late, whose first node names a role no other workflow names and whose
/// second names none.
const LATE: &str = "\
name: late
nodes:
  - id: first
    kind: prompt
    runner: late
    prompt: do the first thing
  - id: second
    kind: prompt
    depends_on: [first]
    prompt: do the second thing
";

/// The default runner `config` writes, commented or not: the role on the line after its
/// `defaults:`.
fn default_written(config: &str) -> Option<String> {
    let mut lines = config
        .lines()
        .map(|line| line.trim_start_matches('#').trim());
    lines.find(|line| *line == "defaults:")?;
    let runner = lines.next()?.strip_prefix("runner:")?;
    Some(runner.trim().to_string())
}

/// A workflow of the repository's own whose nodes name a writer, then a reviewer, a
/// role fragua names too.
const DOCS: &str = "\
name: docs
nodes:
  - id: draft
    kind: prompt
    runner: writer
    prompt: write the docs
  - id: review
    kind: prompt
    depends_on: [draft]
    runner: reviewer
    prompt: review the docs
";

/// The roles `repo`'s draft proposes once the setup's pack, fetched through git
/// pointed at `reference`, is proposed with.
async fn proposed_with_the_pack_fetched(
    repo: &Path,
    root: &Path,
    reference: &ReferencePack,
) -> ProposedRunners {
    let workspace = workspace(repo, root, reference);
    let stop = Stop::new();
    let mut detected = workspace
        .detect_project(false, &stop)
        .await
        .expect("what setting it up finds");
    let fetched = workspace
        .packs(PackScope::Project)
        .expect("this project's packs")
        .fetch(
            SetupPack::released_with(FIXED_VERSION).source(),
            false,
            &stop,
        )
        .await
        .expect("the setup's pack, fetched");
    detected.proposing(&fetched);
    detected.draft.proposed
}

/// The roles `init` proposes in `repo` once the setup's pack, fetched through git
/// pointed at `reference`, is installed there, as `yunta pack add` installs it.
async fn proposed_after_the_install(
    repo: &Path,
    root: &Path,
    reference: &ReferencePack,
) -> ProposedRunners {
    let workspace = workspace(repo, root, reference);
    let stop = Stop::new();
    let quiet = |_: yunta_api::Remark| {};
    workspace
        .packs(PackScope::Project)
        .expect("this project's packs")
        .fetch(
            SetupPack::released_with(FIXED_VERSION).source(),
            true,
            &stop,
        )
        .await
        .expect("the setup's pack, fetched")
        .install(&quiet, &stop)
        .await
        .expect("the setup's pack, installed");
    let detected = workspace
        .detect_project(false, &stop)
        .await
        .expect("what setting it up finds");
    detected.draft.proposed
}

/// A git repository named `name` under `root`, never set up.
fn never_set_up(root: &Path, name: &str) -> PathBuf {
    let repo = root.join(name);
    std::fs::create_dir_all(&repo).expect("a repository's directory");
    init_repo(&repo);
    repo
}

/// A workspace working in `repo`, its state under `root`, whose git reads the Yunta
/// repository's URL as `reference` and finds no agent CLI on its `PATH`.
fn workspace(repo: &Path, root: &Path, reference: &ReferencePack) -> Workspace {
    workspace_reaching(repo, root, reference.reached())
}

/// A workspace working in `repo`, its state under `root`, whose git takes `reached`, the
/// variables that point it at the Yunta repository, and finds no agent CLI on its `PATH`.
fn workspace_reaching(repo: &Path, root: &Path, reached: Vec<(String, String)>) -> Workspace {
    let env = Env {
        yunta_home: Some(root.join("home")),
        org_config: Some(root.join("org.yaml")),
        path: SearchPath::new(vec![PathBuf::from("/usr/bin"), PathBuf::from("/bin")]),
        subprocess_vars: reached,
        ..Env::default()
    };
    Workspace {
        dir: repo.to_path_buf(),
        env,
        clock: Arc::new(FixedClock),
        ids: Arc::new(SystemIdSource),
        secrets: Arc::new(ProcessSecrets),
        forges: Arc::new(yunta_api::DeclaredForge),
        binary: "yunta".into(),
        binary_version: FIXED_VERSION,
        disk: Arc::new(SystemDisk),
    }
}
