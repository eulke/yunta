//! Sessions of the sample runs whose model changes: a CLI that goes on with another one by itself,
//! and somebody who takes over.

use yunta_domain::config::KnownCli;
use yunta_domain::id::{NodePath, SessionId};
use yunta_domain::session_model::{RelayCause, StandInView, TookOverView};
use yunta_protocol::views::SessionView;

/// A session of `step` on a model of `cli`, at work.
pub(crate) fn session(
    id: &str,
    step: &str,
    runner: &str,
    cli: KnownCli,
    name: &str,
) -> SessionView {
    SessionView {
        accounting: None,
        id: SessionId::parse(id).unwrap_or_else(|_| SessionId::example()),
        node: NodePath::parse(step).unwrap_or_else(|_| NodePath::example()),
        visit: 1,
        runner: runner.to_owned(),
        provider: cli.profile().id.to_owned(),
        cli: Some(cli),
        model: name.to_lowercase().replace(' ', "-"),
        model_name: name.to_owned(),
        effort: Some("high".to_owned()),
        distinct: None,
        goes_on_from: None,
        took_over: None,
        stand_in: None,
        earlier_stand_ins: Vec::new(),
        active: true,
        parked: false,
        backend: yunta_domain::launch::SandboxBackend::Seatbelt,
    }
}

/// `next` goes on with the work of `before`, which ended on `because`.
pub(crate) fn takes_over(
    before: &mut SessionView,
    because: RelayCause,
    next: SessionView,
) -> SessionView {
    before.active = false;
    let from = before.stand_in.as_ref().map(|it| &it.model_name);
    SessionView {
        goes_on_from: Some(before.id.clone()),
        took_over: Some(TookOverView {
            from: from.unwrap_or(&before.model_name).clone(),
            because,
        }),
        ..next
    }
}

/// `name`, which the CLI of `session` puts in the place of its model.
pub(crate) fn stand_in(session: &SessionView, name: &str, because: RelayCause) -> StandInView {
    StandInView {
        model_name: name.to_owned(),
        effort: session.effort.clone(),
        from: session.model_name.clone(),
        because: Some(because),
    }
}
