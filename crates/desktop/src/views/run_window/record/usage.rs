//! What the run used: how much, who used it, in which step, and in which session.

use gpui::SharedString;
use yunta_domain::grant::grouped;
use yunta_domain::spend::Measure;
use yunta_protocol::views::RunView;
use yunta_render::run_window::record::{
    by_session, show_all, Spent, NOTHING_USED, OUTPUT_COUNTS_REASONING, SESSIONS_SHOWN,
};
use yunta_render::usage::{
    by_model, by_step, notes, Bar, ModelRow, StepRow, TokenKind, BY_PROVIDER, BY_SESSION, BY_STEP,
};

use crate::views::components::AgentProfileMark;
use crate::views::run_window::paint::usage::length;
use crate::views::run_window::piece::{Does, Piece, SessionLine, Telling, Voice, SECTION};

/// What opens every figure of the bars in rows.
const AS_TABLES: &str = "See the figures as tables";

/// In place of a figure nobody said.
const NOT_KNOWN: &str = "Not known";

pub(super) fn usage(tell: &mut Telling, run: &RunView) {
    match &run.usage.meter {
        Some(meter) => tell.put("meter", 12., Piece::Meter(Box::new(meter.clone()))),
        None => tell.say("nothing", 12., Voice::Soft, NOTHING_USED),
    }
    let notes = notes(&run.usage);
    if !notes.is_empty() {
        tell.say("notes", 10., Voice::Soft, notes.join(" "));
    }
    let (models, steps) = (by_model(&run.usage.models), by_step(run));
    if !models.is_empty() {
        let heading = Piece::KindsHeading(BY_PROVIDER.into());
        tell.put("models", SECTION, heading);
        let costs = models.iter().filter_map(|row| row.cost.as_ref());
        let widest = widest(costs.map(|cost| cost.says.as_str()));
        for (at, row) in models.iter().enumerate() {
            let piece = Piece::ModelUsed {
                row: Box::new(row.clone()),
                widest: widest.clone(),
            };
            let above = if at == 0 { 8. } else { 14. };
            tell.put(&format!("model:{at}"), above, piece);
        }
    }
    if !steps.is_empty() {
        tell.heading("steps", SECTION, BY_STEP);
        let widest = widest(steps.iter().map(|row| row.bar.says.as_str()));
        for row in &steps {
            let piece = Piece::StepUsed {
                row: Box::new(row.clone()),
                widest: widest.clone(),
            };
            tell.put(&format!("step:{}", row.node), 6., piece);
        }
    }
    if !(models.is_empty() && steps.is_empty()) {
        as_tables(tell, &models, &steps);
    }
    sessions(tell, &by_session(run));
}

/// The longest of `amounts`, which says how wide their column is.
fn widest<'a>(amounts: impl Iterator<Item = &'a str>) -> SharedString {
    let widest = amounts.max_by_key(|amount| amount.chars().count());
    widest.unwrap_or_default().to_string().into()
}

/// Every figure the bars draw, for who reads them better in rows.
fn as_tables(tell: &mut Telling, models: &[ModelRow], steps: &[StepRow]) {
    let key = tell.key("tables");
    let open = tell.is_open(&key, false);
    let fold = Piece::Fold {
        label: AS_TABLES.into(),
        open,
    };
    tell.press("tables", 12., fold);
    if !open {
        return;
    }
    let mut lines = 0;
    let mut line = |tell: &mut Telling, titles: bool, cells: Vec<String>| {
        let cells = cells.into_iter().map(SharedString::from).collect();
        let piece = Piece::Figures { cells, titles };
        tell.put(&format!("tables/{lines}"), 0., piece);
        lines += 1;
    };
    let words = |words: &[&str]| words.iter().map(|word| (*word).to_string()).collect();
    if !models.is_empty() {
        line(tell, true, words(&["Model", "Tokens", "Cost"]));
    }
    for row in models {
        let name = [Some(&row.model_name), row.in_progress.as_ref()];
        let name: Vec<&str> = name.into_iter().flatten().map(String::as_str).collect();
        let name = format!(
            "{} {}, {}",
            row.provider_name,
            name.join(", "),
            row.sessions
        );
        let cost = row.cost.as_ref();
        let cost_says = cost.map_or_else(|| NOT_KNOWN.to_string(), |cost| cost.says.clone());
        line(
            tell,
            true,
            vec![name, grouped(length(&row.tokens)), cost_says],
        );
        for kind in TokenKind::ALL {
            let tokens = figure_of(kind, Some(&row.tokens), grouped);
            let cost = figure_of(kind, cost, |cost| Measure::Cost.reading(cost));
            line(tell, false, vec![kind.name().to_string(), tokens, cost]);
        }
    }
    if !steps.is_empty() {
        line(tell, true, words(&["Step", "Used"]));
    }
    for row in steps {
        let name = [Some(row.node.to_string()), row.in_progress.clone()];
        let name: Vec<String> = name.into_iter().flatten().collect();
        line(tell, true, vec![name.join(", "), row.bar.says.clone()]);
        let visits = row.bar.parts.iter().filter(|_| row.bar.parts.len() > 1);
        for visit in visits {
            line(tell, false, vec![visit.says.clone()]);
        }
    }
}

/// What `bar` has of `kind`. Nobody knows it when none of its parts says a kind.
fn figure_of(kind: TokenKind, bar: Option<&Bar>, says: impl Fn(u64) -> String) -> String {
    let told = bar.filter(|bar| bar.parts.iter().any(|part| part.kind.is_some()));
    let Some(bar) = told else {
        return NOT_KNOWN.to_string();
    };
    let part = bar.parts.iter().find(|part| part.kind == Some(kind));
    says(part.map_or(0, |part| part.amount))
}

fn sessions(tell: &mut Telling, sessions: &[Spent]) {
    if sessions.is_empty() {
        return;
    }
    let key = tell.key("sessions");
    let more = show_all(sessions.len()).zip(sessions.get(SESSIONS_SHOWN));
    let more = more.filter(|_| !tell.is_open(&key, false));
    let shown = if more.is_some() {
        SESSIONS_SHOWN
    } else {
        sessions.len()
    };
    match more {
        Some((label, first)) => {
            // The button goes, and the first of the rows it brings takes the focus.
            let does = Does::ShowTheRest {
                row: key,
                first: tell.key(&name_of(first)),
            };
            tell.heading_and("sessions", SECTION, BY_SESSION, label.into(), does);
        }
        None => tell.heading("sessions", SECTION, BY_SESSION),
    }
    let costs: Vec<String> = sessions.iter().filter_map(Spent::cost).collect();
    let widest = widest(costs.iter().map(String::as_str));
    for (at, spent) in sessions.iter().take(shown).enumerate() {
        one_session(tell, spent, &widest, if at == 0 { 8. } else { 0. });
    }
}

fn name_of(spent: &Spent) -> String {
    format!("session:{}", spent.session.id)
}

fn one_session(tell: &mut Telling, spent: &Spent, widest: &SharedString, above: f32) {
    let name = name_of(spent);
    let open = tell.is_open(&tell.key(&name), false);
    let mut about = vec![spent.about()];
    about.extend(spent.marks().into_iter().map(str::to_string));
    let cost = spent.cost();
    let heard = [Some(spent.title()), cost.clone()];
    let heard: Vec<String> = heard.into_iter().flatten().collect();
    let line = SessionLine {
        about: about.join(", ").into(),
        agent_profile: AgentProfileMark::new(&spent.session.agent_profile, spent.session.icon),
        figure: spent.figure(),
        visit: format!("visit {}", spent.session.visit).into(),
        cost: cost.unwrap_or_default().into(),
        widest: widest.clone(),
        heard: heard.join(", ").into(),
        open,
    };
    tell.press(&name, above, Piece::SessionUsed(Box::new(line)));
    if !open {
        return;
    }
    let lines = spent.lines().into_iter();
    for (at, says) in lines
        .chain([OUTPUT_COUNTS_REASONING.to_string()])
        .enumerate()
    {
        tell.say(&format!("{name}/{at}"), 2., Voice::Soft, says);
    }
}
