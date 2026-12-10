//! `cargo xtask ci`: single job table, `.github/workflows/ci.yml` generator, and local CI runner.
//!
//! Every CI job lives in [`JOBS`]. The workflow file `.github/workflows/ci.yml` is
//! generated directly from that table, and a unit test asserts that the committed
//! workflow matches the generated text byte for byte so local CI and GitHub Actions
//! stay identical.

use std::path::Path;
use std::process::Command;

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
        comment: &'static str,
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

/// Single source of truth for all CI jobs (excluding the synthetic `ok` gate).
pub(crate) const JOBS: &[Job] = &[
    Job {
        id: "lint",
        os: Os::Linux,
        timeout_minutes: 12,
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
            Step::Action {
                uses: "EmbarkStudios/cargo-deny-action@bb119f768ea239e765aeaef5769558d4f21213aa",
                comment: "v2.1.5",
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
                run: "for crate in yunta-domain yunta-contract yunta-store yunta-sandbox yunta-providers yunta-workspace yunta-exec yunta-forge yunta-protocol yunta-engine yunta-server yunta-worker yunta-client yunta-render yunta-ui yunta-tui yunta-mcp yunta-bridge-github yunta-bridge-jira yunta-bridge-slack yunta-testkit yunta xtask; do echo \"::group::cargo check -p $crate\"; cargo check -p \"$crate\" --locked; echo \"::endgroup::\"; done",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "browser-capable crates compile for wasm32",
                run: "for crate in yunta-domain yunta-protocol yunta-client yunta-render yunta-ui yunta-web; do cargo check -p \"$crate\" --target wasm32-unknown-unknown --locked; done",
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
        timeout_minutes: 15,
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
                run: "cargo test --workspace --locked",
                env: &[],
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
            run: "docker run --rm --security-opt seccomp=unconfined --security-opt apparmor=unconfined -v \"$PWD:/repo:ro\" -e CARGO_TARGET_DIR=/tmp/yunta-target -w /repo rust:1.100 bash -euo pipefail -c 'apt-get update -qq && apt-get install -y -qq bubblewrap python3 >/dev/null && useradd -m tester && mkdir -p /tmp/yunta-target /home/tester/.cargo && chown -R tester:tester /tmp/yunta-target /home/tester && su -s /bin/bash tester -c \"export PATH=/usr/local/cargo/bin:\\$PATH CARGO_TARGET_DIR=/tmp/yunta-target; cargo build --bin yunta --locked && cargo test -p yunta-sandbox --test sandbox_contract --locked && cargo test -p yunta-testkit --test driver_contract --locked\"'",
        }],
    },
    Job {
        id: "test-macos",
        os: Os::MacOs,
        timeout_minutes: 15,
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
                run: "cargo test --workspace --locked",
                env: &[],
                portable: false,
            },
        ],
    },
    Job {
        id: "web",
        os: Os::Linux,
        timeout_minutes: 15,
        extra_targets: "wasm32-unknown-unknown",
        steps: &[
            Step::Shell {
                name: "test yunta-web static pages and fragua drawing parity",
                run: "cargo test -p yunta-web --locked",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "build release wasm32 web bundle and verify 2 MiB gzip ceiling",
                run: "cargo xtask web",
                env: &[],
                portable: true,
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
                run: "cargo test -p yunta-client --features https --locked && cargo test -p yunta-ui --locked && cargo test -p yunta --lib --locked",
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
                run: "cargo test --manifest-path crates/desktop/Cargo.toml --locked && cargo build --manifest-path crates/desktop/Cargo.toml --bin yunta-desktop --locked",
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
            Step::Shell {
                name: "install Linux desktop libraries",
                run: "sudo apt-get update && sudo apt-get install -y --no-install-recommends at-spi2-core build-essential dbus-x11 libasound2-dev libclang-dev libfontconfig-dev libwayland-dev libx11-xcb-dev libxcb-randr0-dev libxcb-xfixes0-dev libxkbcommon-dev libxkbcommon-x11-dev mesa-vulkan-drivers pkg-config xauth xvfb",
                env: &[],
                portable: false,
            },
            Step::Shell {
                name: "clippy, test, and smoke-run yunta-desktop on Linux (Xvfb)",
                run: "cargo clippy --manifest-path crates/desktop/Cargo.toml --all-targets --locked -- -D warnings && cargo test --manifest-path crates/desktop/Cargo.toml --locked && cargo build --manifest-path crates/desktop/Cargo.toml --bin yunta-desktop --locked && LIBGL_ALWAYS_SOFTWARE=1 xvfb-run -a -s '-screen 0 1280x820x24' dbus-run-session -- env SURCO_DESKTOP_QUIT_AFTER_MS=2000 timeout --kill-after=5s 30s ./crates/desktop/target/debug/yunta-desktop",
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
                run: "cargo clippy --manifest-path crates/desktop/Cargo.toml --all-targets --locked -- -D warnings && cargo test --manifest-path crates/desktop/Cargo.toml --locked && cargo build --manifest-path crates/desktop/Cargo.toml --bin yunta-desktop --locked",
                env: &[],
                portable: false,
            },
        ],
    },
    Job {
        id: "package",
        os: Os::Linux,
        timeout_minutes: 20,
        extra_targets: "",
        steps: &[
            Step::Shell {
                name: "build release yunta and yunta-worker and enforce binary size ceilings",
                run: "cargo build --release --locked --bin yunta --bin yunta-worker && yunta_bytes=$(wc -c < target/release/yunta) && worker_bytes=$(wc -c < target/release/yunta-worker) && echo \"yunta: $yunta_bytes bytes (ceiling 47185920)\" && echo \"yunta-worker: $worker_bytes bytes (ceiling 10485760)\" && test \"$yunta_bytes\" -le 47185920 && test \"$worker_bytes\" -le 10485760 && ./target/release/yunta --version && ./target/release/yunta-worker --version",
                env: &[],
                portable: true,
            },
            Step::Shell {
                name: "verify bundled packs, CLI surface, and Replay compatibility corpus",
                run: "cargo xtask packs && cargo test -p yunta-engine --test replay_corpus --locked && cargo test -p yunta --test help_contract --locked",
                env: &[],
                portable: true,
            },
        ],
    },
];

/// Entry point for `cargo xtask ci [--job <name>] [--write-workflow] [--clean]`.
pub fn run(args: &[&str]) -> Result<(), String> {
    let root = workspace_root()?;
    let mut job_filter: Option<&str> = None;
    let mut write_workflow = false;
    let mut clean = false;

    let mut idx = 0;
    while idx < args.len() {
        match args.get(idx).copied() {
            Some("--write-workflow") => {
                write_workflow = true;
                idx += 1;
            }
            Some("--clean") => {
                clean = true;
                idx += 1;
            }
            Some("--job") => {
                let name = args
                    .get(idx + 1)
                    .copied()
                    .ok_or_else(|| "missing value for `--job`".to_string())?;
                job_filter = Some(name);
                idx += 2;
            }
            Some(other) => {
                return Err(format!(
                    "unknown `ci` flag `{other}`; expected `--job <name>`, `--write-workflow`, or `--clean`"
                ));
            }
            None => break,
        }
    }

    if write_workflow {
        let wf_path = root.join(".github/workflows/ci.yml");
        if let Some(parent) = wf_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        std::fs::write(&wf_path, render_workflow())
            .map_err(|error| format!("cannot write {}: {error}", wf_path.display()))?;
        println!("wrote {}", wf_path.display());
        return Ok(());
    }

    let mut ran_any = false;
    for job in JOBS {
        if let Some(wanted) = job_filter {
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

    if let Some(wanted) = job_filter {
        if !ran_any {
            return Err(format!(
                "unknown or non-host CI job `{wanted}`; available: {}",
                JOBS.iter().map(|j| j.id).collect::<Vec<_>>().join(", ")
            ));
        }
    }

    if clean {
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

/// Renders `.github/workflows/ci.yml` deterministically from [`JOBS`].
pub(crate) fn render_workflow() -> String {
    let mut out = String::new();
    out.push_str("# Generated by `cargo xtask ci --write-workflow`. Do not edit by hand.\n");
    out.push_str("name: CI\n\n");
    out.push_str("on:\n");
    out.push_str("  pull_request:\n");
    out.push_str("  push:\n");
    out.push_str("    branches:\n");
    out.push_str("      - main\n\n");
    out.push_str("permissions:\n");
    out.push_str("  contents: read\n\n");
    out.push_str("concurrency:\n");
    out.push_str("  group: ci-${{ github.event.pull_request.number || github.ref }}\n");
    out.push_str("  cancel-in-progress: ${{ github.event_name == 'pull_request' }}\n\n");
    out.push_str("env:\n");
    out.push_str("  CARGO_TERM_COLOR: always\n\n");
    out.push_str("defaults:\n");
    out.push_str("  run:\n");
    out.push_str("    shell: bash\n\n");
    out.push_str("jobs:\n");

    for job in JOBS {
        out.push_str(&format!("  {}:\n", job.id));
        out.push_str(&format!("    runs-on: {}\n", job.os.runner()));
        out.push_str(&format!("    timeout-minutes: {}\n", job.timeout_minutes));
        out.push_str("    steps:\n");
        out.push_str(
            "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1\n",
        );
        out.push_str("        with:\n");
        out.push_str("          persist-credentials: false\n");
        out.push_str("          fetch-depth: 0\n");
        out.push_str(
            "      - uses: actions-rust-lang/setup-rust-toolchain@a188e68d0fd2bd36ad51dccb2b07ba6e75105f30 # v2.0.1\n",
        );
        out.push_str("        with:\n");
        if !job.extra_targets.is_empty() {
            out.push_str(&format!("          target: {}\n", job.extra_targets));
        }
        out.push_str("          build-warnings: \"\"\n");
        out.push_str("          rustflags: \"\"\n");
        out.push_str("          cache-save-if: ${{ github.ref == 'refs/heads/main' }}\n");

        for step in job.steps {
            out.push('\n');
            match step {
                Step::Shell { name, run, env, .. } => {
                    out.push_str(&format!("      - name: {name}\n"));
                    if !env.is_empty() {
                        out.push_str("        env:\n");
                        for (k, v) in *env {
                            out.push_str(&format!("          {k}: \"{v}\"\n"));
                        }
                    }
                    out.push_str(&format!("        run: {run}\n"));
                }
                Step::Action {
                    uses,
                    comment,
                    with,
                    ..
                } => {
                    out.push_str(&format!("      - uses: {uses} # {comment}\n"));
                    if !with.is_empty() {
                        out.push_str("        with:\n");
                        for (k, v) in *with {
                            out.push_str(&format!("          {k}: {v}\n"));
                        }
                    }
                }
                Step::CiContainer { name, run } => {
                    out.push_str(&format!("      - name: {name}\n"));
                    out.push_str(&format!("        run: {run}\n"));
                }
            }
        }
        out.push('\n');
    }

    let needed: Vec<&str> = JOBS.iter().map(|j| j.id).collect();
    out.push_str("  ok:\n");
    out.push_str("    if: always()\n");
    out.push_str(&format!("    needs: [{}]\n", needed.join(", ")));
    out.push_str("    runs-on: ubuntu-26.04\n");
    out.push_str("    timeout-minutes: 5\n");
    out.push_str("    steps:\n");
    out.push_str("      - name: every job passed\n");
    out.push_str("        env:\n");
    out.push_str("          NEEDS: ${{ toJSON(needs) }}\n");
    out.push_str("        run: |\n");
    out.push_str(
        "          jq -r 'to_entries[] | \"\\(.key): \\(.value.result)\"' <<< \"$NEEDS\"\n",
    );
    out.push_str(
        "          jq -e 'all(to_entries[]; .value.result == \"success\")' <<< \"$NEEDS\" > /dev/null\n",
    );
    out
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
}
