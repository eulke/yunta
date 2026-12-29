//! Local practice previews exactly the files it commits. Bind the daemon to
//! the fresh Git root only after consent, without changing the process cwd.

use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde_json::json;
use yunta_protocol::error::ProtocolError;
use yunta_workspace::git::HermeticGit;

use super::{render_error_output, tsv_line, CliOutput, GlobalFlags, StreamContext};
use crate::cli::{PracticeArgs, RunArgs};

const INTRO: &str = r#"version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  check:
    kind: command
    script: test -s README.md
  review:
    kind: gate
    after: [check]
    ask: always
    message: README.md has content. Accept the project introduction?
    options:
      - { id: accept, label: Accept }
      - { id: repeat, label: Check again, to: check, max: 2 }
"#;

const CHECK_RECEIPT: &str = r#"version: 1
defaults:
  on_failure: { command: { retry: 1 }, "*": ask }
nodes:
  check:
    kind: command
    script: |
      test -s receipt.txt || { echo 'Missing receipt.txt' >&2; exit 7; }
"#;

pub(crate) fn practice_root() -> PathBuf {
    std::env::temp_dir().join(format!(
        "yunta-practice-{}-{}",
        std::process::id(),
        jiff::Timestamp::now().as_millisecond()
    ))
}

pub(crate) fn create_intro(root: &Path) -> io::Result<()> {
    create_repository(
        root,
        "intro",
        INTRO,
        &yunta_sandbox::host_paths::HostPaths::from_process().path_var,
    )
}

/// Prepares a local practice project, or returns the preview or refusal to print.
pub fn prepare_practice(
    args: PracticeArgs,
    flags: &GlobalFlags,
    stream: StreamContext,
    path_var: &str,
) -> Result<(PathBuf, RunArgs), CliOutput> {
    let directory = args.directory.unwrap_or_else(practice_root);
    let fail = |e: io::Error| {
        tracing::warn!(directory = %directory.display(), error = %e, "cannot prepare practice directory");
        render_error_output(
            &ProtocolError::internal(format!(
                "Cannot prepare practice in {}.",
                directory.display()
            ))
            .with_fix("Check directory permissions and try again."),
            flags,
            stream,
        )
    };
    let root = std::path::absolute(&directory).map_err(fail)?;
    let (workflow, source, description) = if args.failure {
        ("check-receipt", CHECK_RECEIPT, "Check for receipt.txt. The file is absent. After one automatic retry, you choose how to proceed.")
    } else {
        ("intro", INTRO, "Check README.md. You can repeat the check or accept the introduction, then verify the run receipt.")
    };
    let preview = format!(
        "Local practice in {}\nCreate a Git repository and commit README.md, .yunta/config.yaml and .yunta/workflows/{workflow}.yaml.\n{description}\nNo provider or remote repository is required. The local daemon keeps the run history.\n",
        root.display()
    );
    let interactive = stream.stdout_tty && io::stdin().is_terminal() && !flags.json && !flags.tsv;
    if args.dry_run || (!args.yes && !interactive) {
        let out = if flags.json {
            format!(
                "{}\n",
                json!({"dry_run":true,"project_root":root,"workflow":workflow,"source":source})
            )
        } else if flags.tsv {
            tsv_line(&[
                "preview".into(),
                root.display().to_string(),
                workflow.into(),
            ])
        } else {
            let mode = if args.failure { " --failure" } else { "" };
            let directory = root.to_string_lossy().replace('\'', "'\\''");
            format!("{preview}Create and start with yunta practice{mode} --directory '{directory}' --yes\n")
        };
        return Err(CliOutput::ok(out));
    }
    if !args.yes {
        let mut stdout = io::stdout().lock();
        write!(stdout, "{preview}Create and start? [y/N] ")
            .and_then(|()| stdout.flush())
            .map_err(fail)?;
        let mut reply = String::new();
        io::stdin().read_line(&mut reply).map_err(fail)?;
        if !matches!(reply.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Err(CliOutput::ok("Cancelled. No files created.\n".into()));
        }
    }
    create_repository(&root, workflow, source, path_var).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            render_error_output(
                &ProtocolError::invalid(
                    "practice_directory_exists",
                    format!("`{}` already exists.", root.display()),
                )
                .with_fix("Choose a new path with `--directory`."),
                flags,
                stream,
            )
        } else {
            fail(e)
        }
    })?;
    Ok((
        root,
        RunArgs {
            workflow: workflow.into(),
            ..RunArgs::default()
        },
    ))
}

fn create_repository(root: &Path, workflow: &str, source: &str, path_var: &str) -> io::Result<()> {
    std::fs::DirBuilder::new().mode(0o700).create(root)?;
    std::fs::create_dir_all(root.join(".yunta/workflows"))?;
    std::fs::write(root.join("README.md"), "# My shop\n")?;
    std::fs::write(
        root.join(".yunta/config.yaml"),
        "version: 1\nproject:\n  base: main\n",
    )?;
    std::fs::write(
        root.join(format!(".yunta/workflows/{workflow}.yaml")),
        source,
    )?;
    let scratch = tempfile::tempdir_in(root)?;
    let git = HermeticGit::new(scratch.path().to_path_buf(), path_var).map_err(io::Error::other)?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "README.md", ".yunta"][..],
        &["commit", "-qm", "Introduce the shop"][..],
    ] {
        git.run(root, args).map_err(io::Error::other)?;
    }
    Ok(())
}
