//! Antigravity's list: what `agy models` prints, one line for each level of each model. It opens
//! no conversation, unlike the ACP session that would also name them.
//!
//! It never says which model a session runs by default, so nothing here does.

use yunta_domain::config::KnownCli;
use yunta_domain::model::ListedModel;

use super::{failure, NoList, Offer, Question};
use crate::probe::run_confined_oneshot;

pub(super) async fn ask(question: &Question<'_>) -> Result<Offer, NoList> {
    // The launch's own arguments belong to a session, and this command refuses them.
    let args = ["models".to_owned()];
    let printed = run_confined_oneshot(
        &question.launch.confinement,
        &question.launch.program,
        &args,
        question.process_mark,
        question.bound,
    )
    .await
    .map_err(|why| failure(&why, question.redactor))?;
    if printed.timed_out {
        return Err(NoList::TooSlow);
    }
    if printed.exit_code != Some(0) {
        return Err(question.ended(printed.exit_code, &printed.stderr));
    }
    Ok(Offer {
        models: read(&printed.stdout),
        default: None,
    })
}

/// Reads lines of `<id><TAB><label>`. A level ends both, `gemini-9-neon-high` and
/// `Gemini Neon (High)`, and the lines of one model become one entry with its levels in order,
/// whatever order they are printed in. A label that ends in something else,
/// `Orchestrator (Neon)`, is a whole name.
fn read(printed: &str) -> Vec<ListedModel> {
    let levels = KnownCli::Antigravity.profile().efforts;
    let mut models: Vec<ListedModel> = Vec::new();
    for (id, label) in printed.lines().filter_map(|line| line.split_once('\t')) {
        let (id, label) = (id.trim(), label.trim());
        let split = levels.iter().find_map(|level| {
            let base = id.strip_suffix(level)?.strip_suffix('-')?;
            let (name, said) = label.strip_suffix(')')?.rsplit_once(" (")?;
            said.eq_ignore_ascii_case(level)
                .then_some((base, name, *level))
        });
        let (id, name, level) = split.map_or((id, label, None), |(id, name, level)| {
            (id, name, Some(level.to_owned()))
        });
        if id.is_empty() {
            continue;
        }
        match models.iter_mut().find(|model| model.id == id) {
            Some(known) => known.efforts.get_or_insert_default().extend(level),
            None => models.push(ListedModel {
                id: id.to_owned(),
                name: Some(name.to_owned()),
                efforts: Some(level.into_iter().collect()),
                ..ListedModel::default()
            }),
        }
    }
    for efforts in models.iter_mut().filter_map(|model| model.efforts.as_mut()) {
        efforts.sort_by_key(|level| levels.iter().position(|each| each == level));
        efforts.dedup();
    }
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One model a line for each level, in any order; one without levels, whose name ends in a
    /// word between parentheses; and lines that are no model.
    #[test]
    fn the_lines_of_one_model_are_one_entry() {
        let printed = "Available models\n\
             gemini-9-neon-high\tGemini Neon (High)\n\
             gemini-9-neon-xhigh\tGemini Neon (XHigh)\n\
             gemini-9-neon-low\tGemini Neon (Low)\n\
             gemini-9-neon-medium\tGemini Neon (Medium)\n\
             gemini-9-neon-low\tGemini Neon (Low)\n\
             gemini-pro-planner-high\tPlanner (Neon)\n\
             gemini-pro-planner\tPlanner\n\
             \n";
        let read: Vec<_> = read(printed)
            .into_iter()
            .map(|model| {
                let levels = model.efforts.unwrap().join(" ");
                (model.id, model.name.unwrap(), levels)
            })
            .collect();
        let expected = [
            ("gemini-9-neon", "Gemini Neon", "low medium high xhigh"),
            ("gemini-pro-planner-high", "Planner (Neon)", ""),
            ("gemini-pro-planner", "Planner", ""),
        ];
        let expected = expected.map(|(id, name, levels)| (id.into(), name.into(), levels.into()));
        assert_eq!(read, expected);
    }
}
