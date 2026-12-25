//! What the scripts' drivers have in common: how a step fails, and a picker of the model in the
//! words the scripts state it.

use std::fmt::Debug;

use yunta_render::model_picker::{About, Dock, EffortNote, EffortView, Row, Section};
use yunta_testkit::model_picker::{ShownDock, ShownFold, ShownRow, ShownSection};

/// What keeps a step from holding.
pub type Outcome = Result<(), String>;

pub fn same<T: PartialEq + Debug>(seen: &T, stated: &T) -> Outcome {
    if seen == stated {
        Ok(())
    } else {
        Err(format!("the model has {seen:?}"))
    }
}

pub fn shown_section<P>(section: &Section<P>) -> ShownSection {
    let shown = |rows: &[Row<P>]| {
        let row = |row: &Row<P>| ShownRow {
            label: row.label.clone(),
            tag: row.tag.clone(),
            picked: row.picked,
            forbidden: row.forbidden.clone(),
        };
        rows.iter().map(row).collect()
    };
    ShownSection {
        provider: section.name.clone(),
        status: section.status.clone(),
        rows: shown(&section.rows),
        older: section.older.as_ref().map(|older| ShownFold {
            label: older.label.clone(),
            rows: shown(&older.rows),
        }),
        refused: section.refused.clone(),
    }
}

/// The provider's name and the label of each picked row on screen.
pub fn picked_rows<P>(sections: &[Section<P>]) -> Vec<(String, String)> {
    let rows = sections.iter().flat_map(|section| {
        let picked = section.shown().filter(|row| row.picked);
        picked.map(|row| (section.name.clone(), row.label.clone()))
    });
    rows.collect()
}

/// What the row that reads `label` under `provider` stands for, when a person can pick it.
pub fn row_called<P: Clone>(
    sections: &[Section<P>],
    provider: &str,
    label: &str,
) -> Result<P, String> {
    let mut rows = section_called(sections, provider)?.shown();
    let row = rows.find(|row| row.label == label);
    let row = row.ok_or("the provider has no such row")?;
    same(&row.forbidden, &None)?;
    Ok(row.picks.clone())
}

pub fn section_called<'a, P>(
    sections: &'a [Section<P>],
    provider: &str,
) -> Result<&'a Section<P>, String> {
    let found = sections.iter().find(|section| section.name == provider);
    found.ok_or_else(|| "the picker has no such provider".into())
}

/// What a person takes with the level that reads `label`.
pub fn level_called(dock: &Dock, label: &str) -> Result<String, String> {
    let EffortView::Levels { levels, .. } = &dock.effort else {
        return Err("the model has no levels".into());
    };
    let found = levels.iter().find(|each| each.label == label);
    Ok(found.ok_or("it has no such level")?.level.clone())
}

pub fn shown_dock(dock: &Dock) -> ShownDock {
    let about = match &dock.about {
        About::Words(about) | About::Id(about) => about.clone(),
    };
    let mut shown = ShownDock {
        about,
        ..ShownDock::default()
    };
    match &dock.effort {
        EffortView::Unsaid => {}
        EffortView::None(words) => shown.note = Some(words.clone()),
        EffortView::Levels { levels, note } => {
            shown.levels = levels.iter().map(|level| level.label.clone()).collect();
            let picked = levels.iter().find(|level| level.picked);
            shown.level = picked.map(|level| level.label.clone());
            match note {
                Some(EffortNote::Says(words)) => shown.note = Some(words.clone()),
                Some(EffortNote::TakeOwn(words)) => shown.action = Some(words.clone()),
                None => {}
            }
        }
    }
    shown
}
