//! `cargo xtask ci`: single job table, `.github/workflows/ci.yml` generator, and local CI runner.
//!
//! Every CI job lives in [`JOBS`]. The workflow file `.github/workflows/ci.yml` is
//! generated directly from that table, and a unit test asserts that the committed
//! workflow matches the generated text byte for byte so local CI and GitHub Actions
//! stay identical.
//!
//! A step that runs tests names `cargo nextest run --profile ci`, and a job with such a step
//! installs nextest before its own steps. Doctests, which nextest does not run, stay on
//! `cargo test --doc --no-fail-fast`. A unit test holds this for every workflow file and gives
//! the reason.

use std::path::Path;
use std::process::Command;

use clap::Args;
use indexmap::IndexMap;
use serde::Serialize;

use crate::workspace_root;

/// Target operating system for a CI job.
#[derive(Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub(crate) enum Os {
    Linux,
    LinuxDesktop,
    MacOs,
    Windows,
}

impl Os {
    fn runner(self) -> &'static str {
        match self {
            Self::Linux => "ubuntu-26.04",
            Self::LinuxDesktop => "ubuntu-24.04",
            Self::MacOs => "macos-latest",
            Self::Windows => "windows-latest",
        }
    }

    fn matches_host(self) -> bool {
        match self {
            Self::Linux | Self::LinuxDesktop => cfg!(target_os = "linux"),
            Self::MacOs => cfg!(target_os = "macos"),
            Self::Windows => cfg!(target_os = "windows"),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Linux | Self::LinuxDesktop => "linux",
            Self::MacOs => "macos",
            Self::Windows => "windows",
        }
    }
}

/// One step inside a CI job.
pub(crate) enum Step {
    /// A shell command run both locally and in GitHub Actions.
    Shell {
        name: &'static str,
        run: &'static str,
        env: &'static [(&'static str, &'static str)],
        /// Whether local runs execute this step even on a different OS than the job's CI runner.
        portable: bool,
    },
    /// A GitHub Actions `uses:` step with an optional local equivalent.
    Action {
        uses: &'static str,
        with: &'static [(&'static str, &'static str)],
        local_cmd: Option<&'static str>,
    },
    /// A CI-only containerized tool step (for example `actionlint` or `zizmor`).
    CiContainer {
        name: &'static str,
        run: &'static str,
    },
}

/// One job in the CI table.
pub(crate) struct Job {
    pub(crate) id: &'static str,
    pub(crate) os: Os,
    pub(crate) timeout_minutes: u16,
    pub(crate) extra_targets: &'static str,
    pub(crate) steps: &'static [Step],
}

/// The action that installs a tool's own prebuilt binary and checks it against the digest the
/// action records for that release.
const INSTALL_ACTION: &str = "taiki-e/install-action@073e1fd0bc889c9aee68dbaaa927cde1b5653a83";

/// The nextest release a job installs when one of its steps runs `cargo nextest`.
const NEXTEST: &str = "nextest@0.9.152";

/// Single source of truth for all CI jobs (excluding the synthetic `ok` gate).
pub(crate) const JOBS: &[Job] = &[
    Job {
        id: "lint",
        os: Os::Linux,
        // The steps take 13 to 17 minutes on a hosted runner, where only third-party crates
        // come from the cache. The limit stops a hung job, not a healthy one on a slow runner.
        timeout_minutes: 30,
        extra_targets: "wasm32-unknown-unknown",
        steps: &[
            Step::Shell {
                name: "fmt",
                run: "cargo fmt --all -- --check",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "clippy",
                run: "cargo clippy --workspace --all-targets --locked -- -D warnings",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "opt-in k8s feature clippy and cluster tests",
                run: "cargo clippy -p yunta-engine --features k8s --all-targets --locked -- -D warnings && cargo nextest run --profile ci -p yunta-engine --features k8s --lib cluster --locked",
                env: &[],
                portable: true,
            },
            Step::Action {
                uses: "EmbarkStudios/cargo-deny-action@bb119f768ea239e765aeaef5769558d4f21213aa",
                with: &[("command", "check bans licenses sources")],
                local_cmd: Some("cargo deny check bans licenses sources"),
            },
            Step::Shell {
                name: "dependency boundaries hold",
                run: "cargo xtask deps --check",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "committed schemas match public types",
                run: "cargo xtask schema --check",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "committed TypeScript SDK matches methods.json",
                run: "cargo xtask sdk --check",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "committed Surco web tokens match surco-tokens",
                run: "cargo xtask tokens --check",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "smell counts have not risen",
                run: "cargo xtask smells --check",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "agent and living docs hold",
                run: "cargo xtask docs --check",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "bundled packs validate cleanly",
                run: "cargo xtask packs",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "rustdoc has no warnings",
                run: "cargo doc --workspace --no-deps --document-private-items --locked",
                env: &[("RUSTDOCFLAGS", "-D warnings")],
                portable: true,
            },
            Step::Shell {
                name: "check each crate in isolation",
                run: "for crate in yunta-provider-catalog yunta-domain yunta-domain-wasm yunta-contract yunta-store yunta-sandbox yunta-providers yunta-workspace yunta-exec yunta-forge yunta-protocol yunta-engine yunta-server yunta-worker yunta-client yunta-render yunta-tui yunta-mcp yunta-bridge-github yunta-bridge-jira yunta-bridge-slack yunta-testkit yunta xtask; do echo \"::group::cargo check -p $crate\"; cargo check -p \"$crate\" --locked; echo \"::endgroup::\"; done",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "browser-capable crates compile for wasm32",
                run: "for crate in yunta-provider-catalog yunta-domain yunta-domain-wasm yunta-protocol yunta-client yunta-render; do cargo check -p \"$crate\" --target wasm32-unknown-unknown --locked; done",
                env: &[],
                portable: true,
            },
            Step::CiContainer {
                name: "workflows pass actionlint",
                run: "docker run --rm -v \"$PWD:/repo:ro\" -w /repo rhysd/actionlint:1.7.12@sha256:b1934ee5f1c509618f2508e6eb47ee0d3520686341fec936f3b79331f9315667 -color",
            },
            Step::CiContainer {
                name: "workflows pass zizmor audits",
                run: "docker run --rm -v \"$PWD:/repo:ro\" -w /repo ghcr.io/zizmorcore/zizmor:1.33.1@sha256:ecd3ffe6158de1322e05a044ed43749bee12b1dccb7e1a7859bc6ac4b2a1c516 --offline .github",
            },
        ],
    },
    Job {
        id: "test-linux",
        os: Os::Linux,
        // The steps take 9 to 21 minutes on a hosted runner, up to 10 of them in the release
        // build of the last step. The limit stops a hung job, not a healthy one on a slow runner.
        timeout_minutes: 35,
        extra_targets: "",
        steps: &[
            Step::Shell {
                name: "install bubblewrap for Linux confinement tests",
                run: "sudo apt-get update && sudo apt-get install -y bubblewrap && (sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0 || true)",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "build yunta helper binary",
                run: "cargo build --bin yunta --locked",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "workspace unit, integration, and property tests",
                run: "cargo nextest run --profile ci --workspace --locked",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "workspace doctests",
                run: "cargo test --workspace --doc --locked --no-fail-fast",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "TUI 200-row frame render latency budget",
                run: "cargo bench -p yunta-tui --bench render_frame --locked",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "Live POSIX PTY TUI verification gate (release)",
                run: "cargo nextest run --profile ci --release --locked -p yunta --test tui_pty_gate",
                // Keep release optimization and panic=abort while skipping duplicate fat-LTO
                // links across the CLI binary and test harness inside the CI test job.
                env: &[
                    ("CARGO_PROFILE_RELEASE_LTO", "off"),
                    ("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "16"),
                ],
                portable: false,
            },
        ],
    },
    Job {
        id: "test-linux-container",
        os: Os::Linux,
        timeout_minutes: 15,
        extra_targets: "",
        steps: &[Step::CiContainer {
            name: "run SandboxContract and DriverContract inside unprivileged Linux container with bubblewrap",
            run: "docker run --rm --security-opt seccomp=unconfined --security-opt apparmor=unconfined -v \"$PWD:/repo:ro\" -v \"$(command -v cargo-nextest):/usr/local/cargo/bin/cargo-nextest:ro\" -e CARGO_TARGET_DIR=/tmp/yunta-target -w /repo rust:1.100 bash -euo pipefail -c 'apt-get update -qq && apt-get install -y -qq bubblewrap python3 >/dev/null && useradd -m tester && mkdir -p /tmp/yunta-target /home/tester/.cargo && chown -R tester:tester /tmp/yunta-target /home/tester && su -s /bin/bash tester -c \"export PATH=/usr/local/cargo/bin:\\$PATH CARGO_TARGET_DIR=/tmp/yunta-target; cargo build --bin yunta --locked && cargo nextest run --profile ci -p yunta-sandbox --test sandbox_contract --locked && cargo nextest run --profile ci -p yunta-testkit --test driver_contract --locked\"'",
        }],
    },
    Job {
        id: "test-factory-services",
        os: Os::Linux,
        timeout_minutes: 20,
        extra_targets: "",
        steps: &[
            Step::Shell {
                name: "install PostgreSQL client tools for pg_dump verification",
                run: "sudo apt-get update && sudo apt-get install -y --no-install-recommends postgresql-client",
                env: &[],
                portable: false,
            },
            Step::CiContainer {
                name: "run real PostgreSQL 16 and S3 multi-pod failover, LISTEN/NOTIFY, pg_dump, and worker contract tests",
                run: "bash -euo pipefail -c '\ncleanup() {\n  docker rm -f yunta-ci-pg yunta-ci-s3 >/dev/null 2>&1 || true\n}\ntrap cleanup EXIT\ncleanup\ndocker run -d --name yunta-ci-pg --tmpfs /var/lib/postgresql/data:rw,size=256m -e POSTGRES_USER=yunta -e POSTGRES_PASSWORD=yuntapass -e POSTGRES_DB=yunta -p 127.0.0.1:15432:5432 postgres:16-alpine >/dev/null\ndocker run -d --name yunta-ci-s3 -e RUSTFS_ACCESS_KEY=minioadmin -e RUSTFS_SECRET_KEY=minioadmin -e RUSTFS_ADDRESS=:9000 -p 127.0.0.1:19000:9000 rustfs/rustfs:latest /data >/dev/null\nfor i in $(seq 1 60); do\n  if docker exec yunta-ci-pg pg_isready -U yunta -d yunta >/dev/null 2>&1; then break; fi\n  sleep 0.5\ndone\nfor i in $(seq 1 60); do\n  if curl -s -o /dev/null -w \"%{http_code}\" http://127.0.0.1:19000/ | grep -qE \"^[2345]\"; then break; fi\n  sleep 0.5\ndone\nexport YUNTA_REQUIRE_FACTORY_SERVICES=1\nexport YUNTA_TEST_POSTGRES_URL=\"postgres://yunta:yuntapass@127.0.0.1:15432/yunta\"\nexport YUNTA_TEST_S3_ENDPOINT=\"http://127.0.0.1:19000\"\nexport YUNTA_TEST_S3_BUCKET=\"yunta-test-blobs\"\nexport YUNTA_TEST_S3_ACCESS_KEY=\"minioadmin\"\nexport YUNTA_TEST_S3_SECRET_KEY=\"minioadmin\"\ncargo nextest run --profile ci -p yunta-store --test postgres_s3_contract --locked\ncargo nextest run --profile ci -p yunta-server --test factory_services_contract --locked\ncargo nextest run --profile ci -p yunta-server --test factory_platform_contract postgres_event_append_p95_under_15ms --locked\n'",
            },
        ],
    },
    Job {
        id: "test-macos",
        os: Os::MacOs,
        // The steps take 13 to 23 minutes on a hosted runner and 35 on a day of slow runners, 16
        // of them in the release build of the last step. A test that hangs ends by itself after
        // five minutes, so the limit stops a hung build or runner, not a healthy job on a slow
        // runner.
        timeout_minutes: 60,
        extra_targets: "",
        steps: &[
            Step::Shell {
                name: "build yunta helper binary",
                run: "cargo build --bin yunta --locked",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "workspace unit, integration, and property tests",
                run: "cargo nextest run --profile ci --workspace --locked",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "workspace doctests",
                run: "cargo test --workspace --doc --locked --no-fail-fast",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "TUI 200-row frame render latency budget",
                run: "cargo bench -p yunta-tui --bench render_frame --locked",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "Live POSIX PTY TUI verification gate (release)",
                run: "cargo nextest run --profile ci --release --locked -p yunta --test tui_pty_gate",
                // Keep release optimization and panic=abort while skipping duplicate fat-LTO
                // links across the CLI binary and test harness inside the CI test job.
                env: &[
                    ("CARGO_PROFILE_RELEASE_LTO", "off"),
                    ("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "16"),
                ],
                portable: false,
            },
        ],
    },
    Job {
        id: "web",
        os: Os::Linux,
        timeout_minutes: 20,
        extra_targets: "wasm32-unknown-unknown",
        steps: &[
            Step::Action {
                uses: "actions/setup-node@249970729cb0ef3589644e2896645e5dc5ba9c38",
                with: &[("node-version", "24")],
                local_cmd: None,
            },
            Step::Shell {
                name: "test yunta-domain-wasm bindings",
                run: "cargo nextest run --profile ci -p yunta-domain-wasm --locked",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "build domain-wasm and web SPA enforcing gzip budgets",
                run: "cargo xtask web",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "install Chromium and run live Playwright E2E against yunta daemon",
                run: "cargo build --bin yunta --locked && (cd web && npx playwright install --with-deps chromium) && ./scripts/run-web-e2e.sh",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "verify manual examples with the CLI and workflow simulator",
                run: "./scripts/check-manual.sh",
                env: &[],
                portable: false,
            },
            Step::Action {
                uses: "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9",
                with: &[
                    ("name", "yunta-manual"),
                    ("path", "target/manual/"),
                    ("if-no-files-found", "error"),
                ],
                local_cmd: None,
            },
        ],
    },
    Job {
        id: "windows-client",
        os: Os::Windows,
        timeout_minutes: 15,
        extra_targets: "",
        steps: &[
            Step::Shell {
                name: "build Windows yunta client binary (CLI, MCP, TUI)",
                run: "cargo build --bin yunta --locked",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "test Windows client crates and HTTP transport",
                run: "cargo nextest run --profile ci -p yunta-client --features https --locked && cargo nextest run --profile ci -p yunta-tui --locked && cargo nextest run --profile ci -p yunta --lib --locked && cargo test --doc -p yunta-client --features https --locked --no-fail-fast && cargo test --doc -p yunta-tui --locked --no-fail-fast",
                env: &[],
                portable: false,
            },
        ],
    },
    Job {
        id: "desktop-macos",
        os: Os::MacOs,
        timeout_minutes: 30,
        extra_targets: "",
        steps: &[
            Step::Shell {
                name: "clippy yunta-desktop on macOS",
                run: "cargo clippy --manifest-path crates/desktop/Cargo.toml --all-targets --locked -- -D warnings",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "test and build yunta-desktop on macOS",
                run: "cargo nextest run --manifest-path crates/desktop/Cargo.toml --config-file .config/nextest.toml --profile ci --locked && cargo test --manifest-path crates/desktop/Cargo.toml --doc --locked --no-fail-fast && cargo build --manifest-path crates/desktop/Cargo.toml --bin yunta-desktop --locked",
                env: &[],
                portable: false,
            },
        ],
    },
    Job {
        id: "desktop-linux",
        os: Os::LinuxDesktop,
        timeout_minutes: 30,
        extra_targets: "",
        steps: &[
            Step::Action {
                uses: "EmbarkStudios/cargo-deny-action@bb119f768ea239e765aeaef5769558d4f21213aa",
                with: &[
                    ("manifest-path", "crates/desktop/Cargo.toml"),
                    ("command", "check bans licenses sources"),
                ],
                local_cmd: Some(
                    "cargo deny --manifest-path crates/desktop/Cargo.toml check bans licenses sources",
                ),
            },
            Step::Shell {
                name: "install Linux desktop libraries",
                run: "sudo apt-get update && sudo apt-get install -y --no-install-recommends at-spi2-core build-essential dbus-x11 libasound2-dev libclang-dev libfontconfig-dev libwayland-dev libx11-xcb-dev libxcb-randr0-dev libxcb-xfixes0-dev libxkbcommon-dev libxkbcommon-x11-dev mesa-vulkan-drivers pkg-config xauth xvfb",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "clippy, test, and smoke-run yunta-desktop on Linux (Xvfb)",
                run: "cargo clippy --manifest-path crates/desktop/Cargo.toml --all-targets --locked -- -D warnings && cargo nextest run --manifest-path crates/desktop/Cargo.toml --config-file .config/nextest.toml --profile ci --locked && cargo test --manifest-path crates/desktop/Cargo.toml --doc --locked --no-fail-fast && cargo build --manifest-path crates/desktop/Cargo.toml --bin yunta-desktop --locked && LIBGL_ALWAYS_SOFTWARE=1 xvfb-run -a -s '-screen 0 1280x820x24' dbus-run-session -- env YUNTA_DESKTOP_QUIT_AFTER_MS=2000 timeout --kill-after=5s 30s ./crates/desktop/target/debug/yunta-desktop",
                env: &[],
                portable: false,
            },
        ],
    },
    Job {
        id: "desktop-windows",
        os: Os::Windows,
        timeout_minutes: 30,
        extra_targets: "",
        steps: &[
            Step::Shell {
                name: "clippy, test, and build yunta-desktop on Windows",
                run: "cargo clippy --manifest-path crates/desktop/Cargo.toml --all-targets --locked -- -D warnings && cargo nextest run --manifest-path crates/desktop/Cargo.toml --config-file .config/nextest.toml --profile ci --locked && cargo test --manifest-path crates/desktop/Cargo.toml --doc --locked --no-fail-fast && cargo build --manifest-path crates/desktop/Cargo.toml --bin yunta-desktop --locked",
                env: &[],
                portable: false,
            },
        ],
    },
    Job {
        id: "package",
        os: Os::Linux,
        timeout_minutes: 25,
        extra_targets: "wasm32-unknown-unknown",
        steps: &[
            Step::Action {
                uses: "actions/setup-node@249970729cb0ef3589644e2896645e5dc5ba9c38",
                with: &[("node-version", "24")],
                local_cmd: None,
            },
            Step::Shell {
                name: "build embedded browser workspace bundle into target/web-dist",
                run: "cargo xtask web",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "build release yunta and yunta-worker and enforce binary size ceilings",
                run: "cargo build --release --locked --bin yunta --bin yunta-worker && yunta_bytes=$(wc -c < target/release/yunta) && worker_bytes=$(wc -c < target/release/yunta-worker) && echo \"yunta=$yunta_bytes bytes (ceiling 47185920)\" && echo \"yunta-worker=$worker_bytes bytes (ceiling 10485760)\" && test \"$yunta_bytes\" -le 47185920 && test \"$worker_bytes\" -le 10485760 && ./target/release/yunta --version && ./target/release/yunta-worker --version",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "verify bundled packs, CLI surface, and Replay compatibility corpus",
                run: "cargo xtask packs && cargo nextest run --profile ci -p yunta-engine --test replay_corpus --locked && cargo nextest run --profile ci -p yunta --test help_contract --locked",
                env: &[],
                portable: true,
            },
        ],
    },
];

/// Arguments for `cargo xtask ci`.
#[derive(Debug, Args)]
pub(crate) struct CiArgs {
    /// Run only the named CI job locally.
    #[arg(long, value_name = "NAME", conflicts_with_all = ["write_workflow", "check"])]
    pub(crate) job: Option<String>,
    /// Regenerate `.github/workflows/ci.yml` from the single job table.
    #[arg(long, conflicts_with = "check")]
    pub(crate) write_workflow: bool,
    /// Verify `.github/workflows/ci.yml` matches the generated workflow table.
    #[arg(long, conflicts_with = "write_workflow")]
    pub(crate) check: bool,
    /// Run `cargo clean` after local jobs pass.
    #[arg(long)]
    pub(crate) clean: bool,
}

/// Entry point for `cargo xtask ci [--job <name>] [--write-workflow|--check] [--clean]`.
pub(crate) fn run(args: &CiArgs) -> Result<(), String> {
    let root = workspace_root()?;
    let wf_path = root.join(".github/workflows/ci.yml");

    if args.write_workflow {
        if let Some(parent) = wf_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        std::fs::write(&wf_path, render_workflow())
            .map_err(|error| format!("cannot write {}: {error}", wf_path.display()))?;
        println!("wrote {}", wf_path.display());
        return Ok(());
    }

    if args.check {
        let committed = std::fs::read_to_string(&wf_path)
            .map_err(|error| format!("cannot read {}: {error}", wf_path.display()))?;
        if committed != render_workflow() {
            return Err(
                "`.github/workflows/ci.yml` drifted from `xtask/src/ci.rs`; run `cargo xtask ci --write-workflow`"
                    .to_string(),
            );
        }
        println!("ci: `.github/workflows/ci.yml` matches generated job table");
        return Ok(());
    }

    let mut ran_any = false;
    for job in JOBS {
        if let Some(wanted) = args.job.as_deref() {
            if job.id != wanted {
                continue;
            }
        }
        let all_portable = job.steps.iter().all(|step| match step {
            Step::Shell { portable, .. } => *portable,
            Step::Action { .. } | Step::CiContainer { .. } => true,
        });
        if !job.os.matches_host() && !all_portable {
            println!(
                "ci: skipping job `{}` (requires {}, host differs)",
                job.id,
                job.os.label()
            );
            continue;
        }
        ran_any = true;
        run_job_locally(&root, job)?;
    }

    if let Some(wanted) = args.job.as_deref() {
        if !ran_any {
            return Err(format!(
                "unknown or non-host CI job `{wanted}`; available: {}",
                JOBS.iter().map(|j| j.id).collect::<Vec<_>>().join(", ")
            ));
        }
    }

    if args.clean {
        let status = Command::new("cargo")
            .current_dir(&root)
            .arg("clean")
            .status()
            .map_err(|error| format!("cannot run `cargo clean`: {error}"))?;
        if !status.success() {
            return Err(format!("`cargo clean` failed with status {status}"));
        }
    }

    println!("ci: all matching local jobs passed");
    Ok(())
}

fn run_job_locally(root: &Path, job: &Job) -> Result<(), String> {
    println!("ci: running job `{}`", job.id);
    for step in job.steps {
        match step {
            Step::Shell { name, run, env, .. } => {
                println!("  -> {name}");
                let mut cmd = Command::new("bash");
                cmd.current_dir(root).args(["-euo", "pipefail", "-c", run]);
                for (k, v) in *env {
                    cmd.env(k, v);
                }
                let status = cmd
                    .status()
                    .map_err(|error| format!("cannot run step `{name}`: {error}"))?;
                if !status.success() {
                    return Err(format!("CI step `{name}` failed with status {status}"));
                }
            }
            Step::Action {
                local_cmd: Some(cmd_str),
                uses,
                ..
            } => {
                if !tool_available_for(cmd_str) {
                    println!("  -> skipping local equivalent of `{uses}` (tool not installed)");
                    continue;
                }
                println!("  -> {cmd_str}");
                let status = Command::new("bash")
                    .current_dir(root)
                    .args(["-euo", "pipefail", "-c", cmd_str])
                    .status()
                    .map_err(|error| format!("cannot run `{cmd_str}`: {error}"))?;
                if !status.success() {
                    return Err(format!("CI step `{cmd_str}` failed with status {status}"));
                }
            }
            Step::Action {
                local_cmd: None, ..
            } => {}
            Step::CiContainer { name, .. } => {
                println!("  -> skipping CI container step `{name}` locally");
            }
        }
    }
    Ok(())
}

fn tool_available_for(cmd_str: &str) -> bool {
    if cmd_str.starts_with("cargo deny ") {
        return Command::new("cargo")
            .args(["deny", "--version"])
            .output()
            .is_ok_and(|out| out.status.success());
    }
    true
}

#[derive(Serialize)]
struct WorkflowDoc {
    name: &'static str,
    on: WorkflowTriggers,
    permissions: IndexMap<&'static str, &'static str>,
    concurrency: WorkflowConcurrency,
    env: IndexMap<&'static str, &'static str>,
    defaults: WorkflowDefaults,
    jobs: IndexMap<&'static str, WorkflowJob>,
}

#[derive(Serialize)]
struct WorkflowTriggers {
    pull_request: IndexMap<&'static str, &'static str>,
    push: PushTrigger,
}

#[derive(Serialize)]
struct PushTrigger {
    branches: Vec<&'static str>,
}

#[derive(Serialize)]
struct WorkflowConcurrency {
    group: &'static str,
    #[serde(rename = "cancel-in-progress")]
    cancel_in_progress: &'static str,
}

#[derive(Serialize)]
struct WorkflowDefaults {
    run: RunDefaults,
}

#[derive(Serialize)]
struct RunDefaults {
    shell: &'static str,
}

#[derive(Serialize)]
struct WorkflowJob {
    #[serde(rename = "if", skip_serializing_if = "Option::is_none")]
    if_expr: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    needs: Vec<&'static str>,
    #[serde(rename = "runs-on")]
    runs_on: &'static str,
    #[serde(rename = "timeout-minutes")]
    timeout_minutes: u16,
    steps: Vec<WorkflowStep>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum WithVal {
    Bool(bool),
    Int(i64),
    Str(&'static str),
}

#[derive(Serialize)]
struct WorkflowStep {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uses: Option<&'static str>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    with: IndexMap<&'static str, WithVal>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    env: IndexMap<&'static str, &'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run: Option<&'static str>,
}

/// Renders `.github/workflows/ci.yml` deterministically from [`JOBS`] via `serde-saphyr`.
pub(crate) fn render_workflow() -> String {
    let mut jobs = IndexMap::new();
    for job in JOBS {
        let mut steps = Vec::new();

        let mut checkout_with = IndexMap::new();
        checkout_with.insert("persist-credentials", WithVal::Bool(false));
        checkout_with.insert("fetch-depth", WithVal::Int(0));
        steps.push(WorkflowStep {
            name: None,
            uses: Some("actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"),
            with: checkout_with,
            env: IndexMap::new(),
            run: None,
        });

        let mut rust_with = IndexMap::new();
        if !job.extra_targets.is_empty() {
            rust_with.insert("target", WithVal::Str(job.extra_targets));
        }
        rust_with.insert("build-warnings", WithVal::Str(""));
        rust_with.insert("rustflags", WithVal::Str(""));
        rust_with.insert(
            "cache-save-if",
            WithVal::Str("${{ github.ref == 'refs/heads/main' }}"),
        );
        steps.push(WorkflowStep {
            name: None,
            uses: Some(
                "actions-rust-lang/setup-rust-toolchain@a188e68d0fd2bd36ad51dccb2b07ba6e75105f30",
            ),
            with: rust_with,
            env: IndexMap::new(),
            run: None,
        });

        let runs_nextest = job.steps.iter().any(|step| match step {
            Step::Shell { run, .. } | Step::CiContainer { run, .. } => {
                run.contains("cargo nextest")
            }
            Step::Action { .. } => false,
        });
        if runs_nextest {
            let mut install_with = IndexMap::new();
            install_with.insert("tool", WithVal::Str(NEXTEST));
            steps.push(WorkflowStep {
                name: None,
                uses: Some(INSTALL_ACTION),
                with: install_with,
                env: IndexMap::new(),
                run: None,
            });
        }

        for step in job.steps {
            match step {
                Step::Shell { name, run, env, .. } => {
                    let mut env_map = IndexMap::new();
                    for (k, v) in *env {
                        env_map.insert(*k, *v);
                    }
                    steps.push(WorkflowStep {
                        name: Some(name),
                        uses: None,
                        with: IndexMap::new(),
                        env: env_map,
                        run: Some(run),
                    });
                }
                Step::Action { uses, with, .. } => {
                    let mut with_map = IndexMap::new();
                    for (k, v) in *with {
                        with_map.insert(*k, WithVal::Str(v));
                    }
                    steps.push(WorkflowStep {
                        name: None,
                        uses: Some(uses),
                        with: with_map,
                        env: IndexMap::new(),
                        run: None,
                    });
                }
                Step::CiContainer { name, run } => {
                    steps.push(WorkflowStep {
                        name: Some(name),
                        uses: None,
                        with: IndexMap::new(),
                        env: IndexMap::new(),
                        run: Some(run),
                    });
                }
            }
        }

        jobs.insert(
            job.id,
            WorkflowJob {
                if_expr: None,
                needs: Vec::new(),
                runs_on: job.os.runner(),
                timeout_minutes: job.timeout_minutes,
                steps,
            },
        );
    }

    let mut ok_env = IndexMap::new();
    ok_env.insert("NEEDS", "${{ toJSON(needs) }}");
    jobs.insert(
        "ok",
        WorkflowJob {
            if_expr: Some("always()"),
            needs: JOBS.iter().map(|j| j.id).collect(),
            runs_on: "ubuntu-26.04",
            timeout_minutes: 5,
            steps: vec![WorkflowStep {
                name: Some("every job passed"),
                uses: None,
                with: IndexMap::new(),
                env: ok_env,
                run: Some(
                    "jq -r 'to_entries[] | \"\\(.key): \\(.value.result)\"' <<< \"$NEEDS\"\njq -e 'all(to_entries[]; .value.result == \"success\")' <<< \"$NEEDS\" > /dev/null\n",
                ),
            }],
        },
    );

    let mut permissions = IndexMap::new();
    permissions.insert("contents", "read");
    let mut env = IndexMap::new();
    env.insert("CARGO_TERM_COLOR", "always");

    let doc = WorkflowDoc {
        name: "CI",
        on: WorkflowTriggers {
            pull_request: IndexMap::new(),
            push: PushTrigger {
                branches: vec!["main"],
            },
        },
        permissions,
        concurrency: WorkflowConcurrency {
            group: "ci-${{ github.event.pull_request.number || github.ref }}",
            cancel_in_progress: "${{ github.event_name == 'pull_request' }}",
        },
        env,
        defaults: WorkflowDefaults {
            run: RunDefaults { shell: "bash" },
        },
        jobs,
    };

    let body = serde_saphyr::to_string(&doc).unwrap_or_default();
    format!("# Generated by `cargo xtask ci --write-workflow`. Do not edit by hand.\n{body}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_ci_workflow_matches_generated_table() {
        let root = workspace_root().unwrap();
        let path = root.join(".github/workflows/ci.yml");
        let committed = std::fs::read_to_string(&path).unwrap_or_else(|err| {
            panic!(
                "missing {}: {err}; run `cargo xtask ci --write-workflow`",
                path.display()
            )
        });
        assert_eq!(
            committed,
            render_workflow(),
            "`.github/workflows/ci.yml` drifted from `xtask/src/ci.rs`; run `cargo xtask ci --write-workflow`"
        );
    }

    /// `cargo test` sets no limit on a test, so a test that hangs holds its job to the job's own
    /// limit and hides every test binary behind it. nextest's `ci` profile ends a hung test and
    /// runs every other test to its end, so each test run of each workflow goes through that
    /// profile, on the nextest release the job table names, which the job installs first.
    /// nextest does not run doctests: they stay on `cargo test --doc`, with `--no-fail-fast` so
    /// the failing doctests of one crate hide no other crate's.
    ///
    /// Reached by: `.github/workflows/**`, `.config/nextest.toml`
    #[test]
    fn every_workflow_runs_its_tests_under_the_profile_that_ends_a_hung_test() {
        let root = workspace_root().unwrap();

        let profiles: toml::Value =
            toml::from_str(&std::fs::read_to_string(root.join(".config/nextest.toml")).unwrap())
                .unwrap();
        let ci = &profiles["profile"]["ci"];
        assert!(
            ci["slow-timeout"]
                .get("terminate-after")
                .and_then(toml::Value::as_integer)
                .is_some_and(|periods| periods > 0),
            "`[profile.ci]` of `.config/nextest.toml` ends no test: give `slow-timeout` a `terminate-after`"
        );
        assert_eq!(
            ci.get("fail-fast").and_then(toml::Value::as_bool),
            Some(false),
            "`[profile.ci]` of `.config/nextest.toml` stops at the first failing test: set `fail-fast = false` so one run reports every failure"
        );

        let mut workflows: Vec<_> = std::fs::read_dir(root.join(".github/workflows"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "yml"))
            .collect();
        workflows.sort();
        for path in workflows {
            let file = path.file_name().unwrap().to_string_lossy().into_owned();
            let workflow: serde_json::Value =
                serde_saphyr::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            for (job, body) in workflow["jobs"].as_object().unwrap() {
                let mut installs_nextest = false;
                for step in body["steps"].as_array().into_iter().flatten() {
                    installs_nextest |= step["uses"].as_str() == Some(INSTALL_ACTION)
                        && step["with"]["tool"].as_str() == Some(NEXTEST);
                    let run = step["run"].as_str().unwrap_or_default();
                    for command in run.split("&&").flat_map(|part| part.split('\n')) {
                        if let Some((_, rest)) = command.split_once("cargo test") {
                            let args: Vec<&str> = rest.split_whitespace().collect();
                            assert!(
                                args.contains(&"--doc") && args.contains(&"--no-fail-fast"),
                                "`{file}` job `{job}` runs `cargo test{rest}`: run tests with `cargo nextest run --profile ci`, which ends a test that hangs, and doctests with `cargo test --doc --no-fail-fast`"
                            );
                        }
                        if let Some((_, rest)) = command.split_once("cargo nextest run") {
                            let args: Vec<&str> = rest.split_whitespace().collect();
                            assert!(
                                args.windows(2).any(|pair| pair == ["--profile", "ci"]),
                                "`{file}` job `{job}` runs `cargo nextest run{rest}` outside the profile that ends a test that hangs: add `--profile ci`"
                            );
                            assert!(
                                installs_nextest,
                                "`{file}` job `{job}` runs `cargo nextest` and no earlier step installs it: add `uses: {INSTALL_ACTION}` with `tool: {NEXTEST}`"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn generated_ci_workflow_roundtrips_cleanly_as_yaml() {
        let rendered = render_workflow();
        let parsed: serde_json::Value =
            serde_saphyr::from_str(&rendered).expect("generated ci.yml must be valid YAML");
        assert_eq!(parsed["name"], "CI");
        assert_eq!(parsed["on"]["push"]["branches"][0], "main");
        assert!(parsed["on"]["pull_request"].is_object());

        let jobs = parsed["jobs"].as_object().expect("jobs mapping");
        for job in JOBS {
            let emitted = jobs
                .get(job.id)
                .unwrap_or_else(|| panic!("missing job `{}`", job.id));
            assert_eq!(emitted["runs-on"], job.os.runner());
            let steps = emitted["steps"].as_array().expect("steps array");
            for step in steps {
                if let Some(uses) = step.get("uses").and_then(serde_json::Value::as_str) {
                    assert!(
                        !uses.contains('#'),
                        "uses ref must not embed YAML comment text: {uses}"
                    );
                }
            }
            // Every defined shell/container command must survive YAML folding byte-for-byte.
            let step_runs: Vec<&str> = steps
                .iter()
                .filter_map(|s| s.get("run").and_then(serde_json::Value::as_str))
                .collect();
            for def_step in job.steps {
                if let Step::Shell { run, .. } | Step::CiContainer { run, .. } = def_step {
                    assert!(
                        step_runs.contains(run),
                        "job `{}` command did not roundtrip byte-for-byte: {run}",
                        job.id
                    );
                }
            }
        }
        assert!(jobs.contains_key("ok"));
    }
}
