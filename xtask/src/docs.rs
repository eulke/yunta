//! `cargo xtask docs --check | --about [<paths>]`: agent docs verification and
//! per-path digests.

mod about;
mod agents;
mod checks;
mod repo;

use repo::Repo;

/// `cargo xtask docs --check`: verifies `.agents/` docs, crate table, module
/// maps, `Reached by:` notes, user docs separation, and living manual skeletons.
pub fn check() -> Result<(), String> {
    let repo = Repo::open()?;
    let docs = agents::Docs::read(&repo)?;
    let problems = checks::all(&repo, &docs)?;
    if !problems.is_empty() {
        return Err(format!(
            "the agent docs do not hold; fix each, rewriting in place:\n{}",
            problems
                .iter()
                .map(|problem| format!("  {problem}"))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    emit("docs: the agent docs and manual structure hold\n")
}

/// `cargo xtask docs --about [<paths>]`: prints the module chain and recorded
/// rules, traps, open work, and `Reached by:` tests for `paths` or the diff.
pub fn about(paths: &[String]) -> Result<(), String> {
    let repo = Repo::open()?;
    let docs = agents::Docs::read(&repo)?;
    let named = match paths.is_empty() {
        true => repo.changed()?,
        false => paths
            .iter()
            .map(|path| repo.relative(path))
            .collect::<Result<Vec<_>, _>>()?,
    };
    if named.is_empty() {
        return Err(
            "nothing changed yet: name the files you will edit, `cargo xtask docs --about <files>`"
                .to_string(),
        );
    }
    emit(&about::digest(&repo, &docs, &named)?)
}

fn emit(text: &str) -> Result<(), String> {
    use std::io::Write;
    match std::io::stdout().lock().write_all(text.as_bytes()) {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        written => written.map_err(|error| format!("cannot write to stdout: {error}")),
    }
}
