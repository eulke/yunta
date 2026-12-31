//! `cargo xtask prices [--check]`: the copy of the public price list Yunta is built with.
//!
//! Writes what [`yunta_domain::prices`] keeps of LiteLLM's list to `crates/engine/data/prices.json`,
//! which a daemon prices with until it has downloaded a newer one. The numbers come from the
//! network alone, so run it before a release and read its diff: each model has its own line.
//!
//! `--check` opens no connection. It holds the committed file to the form this command writes, and
//! not to the prices of the day, which change without any commit.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use yunta_domain::breakdown::counted;
use yunta_domain::id::Timestamp;
use yunta_domain::prices::{PriceList, PriceListCopy};
use yunta_engine::prices::{download, Answer, HttpsListClient, ListAddress};
use yunta_engine::trust::DaemonCaBundle;

use crate::{workspace_root, Mode};

const BUILT_IN: &str = "crates/engine/data/prices.json";

/// Downloads the list and writes the built-in copy, or checks the committed one.
pub fn run(mode: Mode) -> Result<(), String> {
    let path = workspace_root()?.join(BUILT_IN);
    match mode {
        Mode::Write => {
            let copy = PriceListCopy {
                checked_at: now()?,
                prices: public_list()?,
            };
            let written = copy
                .write()
                .map_err(|err| format!("cannot write the prices as JSON: {err}"))?;
            std::fs::write(&path, &written)
                .map_err(|err| format!("cannot write `{}`: {err}", path.display()))?;
            println!(
                "wrote {} ({}, {})",
                path.display(),
                counted(copy.prices.len(), "model", "models"),
                counted(written.len(), "byte", "bytes")
            );
            Ok(())
        }
        Mode::Check => check(&path),
    }
}

fn now() -> Result<Timestamp, String> {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| format!("the clock of this machine is wrong: {err}"))?;
    i64::try_from(since.as_millis())
        .map(Timestamp::from_millis)
        .map_err(|err| format!("the clock of this machine is wrong: {err}"))
}

fn public_list() -> Result<PriceList, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("cannot start a runtime: {err}"))?;
    let client = HttpsListClient::new(
        &DaemonCaBundle::default(),
        include_str!("../../crates/cli/data/public-prices-url.txt").trim(),
    );
    match runtime.block_on(download(&client, &ListAddress::PUBLIC, None)) {
        Ok(Answer::New { list, .. }) => Ok(list),
        Ok(Answer::Unchanged) => Err("the server sent no list".to_string()),
        Err(why) => Err(format!("cannot download the public price list: {why}")),
    }
}

/// Fails when the file at `path` is not what this command writes for the prices in it.
fn check(path: &Path) -> Result<(), String> {
    let committed = std::fs::read_to_string(path)
        .map_err(|err| format!("cannot read `{}`: {err}", path.display()))?;
    let copy: PriceListCopy = serde_json::from_str(&committed).map_err(|err| {
        format!("`{BUILT_IN}` is not a price list ({err}); run `cargo xtask prices`")
    })?;
    let written = copy
        .write()
        .map_err(|err| format!("cannot write the prices as JSON: {err}"))?;
    if copy.prices.is_empty() || written != committed {
        return Err(format!(
            "`{BUILT_IN}` is not as `cargo xtask prices` writes it; run it and commit the result"
        ));
    }
    let models = counted(copy.prices.len(), "model", "models");
    println!("prices: {models} in their written form");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_committed_copy_passes_and_one_edited_by_hand_does_not() {
        let path = workspace_root().unwrap().join(BUILT_IN);
        check(&path).unwrap();

        let committed = std::fs::read_to_string(&path).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let edited = dir.path().join("prices.json");
        for by_hand in [
            String::new(),
            "{\"checked_at\": 0, \"prices\": {}}".to_string(),
            committed.replacen("    \"", "\"", 1),
            committed.replacen("\"input\":\"", "\"input\":\"0", 1),
        ] {
            assert_ne!(by_hand, committed);
            std::fs::write(&edited, by_hand).unwrap();
            check(&edited).unwrap_err();
        }
    }
}
