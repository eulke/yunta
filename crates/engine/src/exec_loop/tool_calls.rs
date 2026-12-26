//! One turn owns the provider IDs. Each update carries a complete preview
//! keyed by the first voice sequence, even when identical calls interleave.
//!
//! A call is of the model that made it, whoever answers when it ends: a CLI can
//! move to another model while a command runs.

use std::collections::BTreeMap;

use tokio::time::Instant;
use yunta_domain::event::TurnMetrics;
use yunta_domain::id::{RunId, SessionId, Timestamp};
use yunta_domain::session_model::StandInView;
use yunta_protocol::views::{ToolCallView, VoiceMessage};
use yunta_providers::port::{ToolDetails, ToolPhase};
use yunta_sandbox::env::SecretRedactor;

/// Bound pending previews even if a provider never closes its calls.
const MAX_OPEN: usize = 256;

/// A malformed identifier cannot pin a full provider frame in each slot.
const MAX_ID_BYTES: usize = 512;

#[derive(Default)]
pub(super) struct LiveTools {
    open: BTreeMap<String, Pending>,
}

#[derive(Clone)]
struct Pending {
    started: Option<Instant>,
    view: ToolCallView,
    /// The model that made the call, when the CLI put it in the place of the session's own.
    stand_in: Option<StandInView>,
}

pub(super) struct Update {
    phase: &'static str,
    view: ToolCallView,
    stand_in: Option<StandInView>,
}

impl LiveTools {
    /// Takes what a CLI said of one call. `stand_in` is the model that runs now, when it is not
    /// the session's own.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn observe(
        &mut self,
        seq: u64,
        call_id: String,
        tool: &str,
        phase: ToolPhase,
        details: ToolDetails,
        stand_in: Option<StandInView>,
        redactor: &SecretRedactor,
        metrics: &mut TurnMetrics,
        now: Instant,
    ) -> Update {
        let mut pending = self.open.remove(&call_id).unwrap_or_else(|| Pending {
            started: None,
            stand_in,
            view: ToolCallView {
                id: seq,
                name: "Tool".into(),
                ..Default::default()
            },
        });
        let view = &mut pending.view;
        if !tool.is_empty() && tool != "tool_result" {
            view.name = redactor.redact(tool);
        }
        for (target, value) in [
            (&mut view.command, details.command),
            (&mut view.arguments, details.arguments),
            (&mut view.result, details.result),
        ] {
            if let Some(value) = value {
                *target = Some(redactor.redact(&value));
            }
        }
        view.exit_code = details.exit_code.or(view.exit_code);
        match phase {
            ToolPhase::Started | ToolPhase::Updated => {
                if phase == ToolPhase::Started && pending.started.is_none() {
                    metrics.tool_calls = metrics.tool_calls.saturating_add(1);
                    pending.started = Some(now);
                }
                if call_id.is_empty() || call_id.len() > MAX_ID_BYTES || self.open.len() >= MAX_OPEN
                {
                    return pending.update("incomplete");
                }
                let update = pending.clone().update("started");
                self.open.insert(call_id, pending);
                update
            }
            ToolPhase::Finished { is_error } => {
                if is_error {
                    metrics.tool_errors = metrics.tool_errors.saturating_add(1);
                }
                view.duration_ms = details.duration_ms.or_else(|| {
                    pending.started.map(|start| {
                        u64::try_from(now.saturating_duration_since(start).as_millis())
                            .unwrap_or(u64::MAX)
                    })
                });
                pending.update(if is_error { "error" } else { "finished" })
            }
        }
    }

    pub(super) fn unfinished(self) -> impl Iterator<Item = Update> {
        let open = self.open.into_values();
        open.map(|pending| pending.update("incomplete"))
    }
}

impl Pending {
    fn update(self, phase: &'static str) -> Update {
        let Self { view, stand_in, .. } = self;
        Update {
            phase,
            view,
            stand_in,
        }
    }
}

impl Update {
    pub(super) fn frame(
        self,
        run: &RunId,
        session: &SessionId,
        turn: u32,
        seq: u64,
        at: Timestamp,
    ) -> VoiceMessage {
        let mut text = format!("{} ({})", self.view.name, self.phase);
        if self.phase == "error" {
            if let Some(result) = &self.view.result {
                text.push_str(": ");
                text.push_str(result.lines().next().unwrap_or_default());
            }
        }
        VoiceMessage {
            run_id: run.clone(),
            session_id: session.clone(),
            seq,
            first_seq: seq,
            at,
            turn: Some(turn),
            kind: format!("tool_{}", self.phase),
            text,
            tool_call: Some(Box::new(self.view)),
            stand_in: self.stand_in.map(Box::new),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn parallel_calls_keep_identity_timing_and_input_across_updates() {
        let mut tools = LiveTools::default();
        let mut metrics = TurnMetrics::default();
        let start = Instant::now();
        let mut observe = |seq, id: &str, phase, details| {
            tools.observe(
                seq,
                id.into(),
                "Bash",
                phase,
                details,
                None,
                &SecretRedactor::new(["private-key".into()]),
                &mut metrics,
                start + Duration::from_millis(seq * 40),
            )
        };
        let input = ToolDetails {
            command: Some("run private-key".into()),
            ..ToolDetails::default()
        };
        observe(1, "one", ToolPhase::Started, input.clone());
        observe(2, "two", ToolPhase::Started, input);
        observe(3, "one", ToolPhase::Updated, ToolDetails::default());
        let end = observe(
            4,
            "two",
            ToolPhase::Finished { is_error: true },
            ToolDetails {
                result: Some("missing".into()),
                ..ToolDetails::default()
            },
        );
        assert_eq!(end.view.id, 2);
        assert_eq!(end.view.duration_ms, Some(80));
        assert_eq!(end.view.command.as_deref(), Some("run [REDACTED]"));
        let early = observe(
            5,
            "other",
            ToolPhase::Finished { is_error: false },
            ToolDetails::default(),
        );
        assert_eq!((early.view.id, early.view.duration_ms), (5, None));
        assert_eq!(metrics.tool_errors, 1);
        assert_eq!(metrics.tool_calls, 2);
        assert!(tools
            .unfinished()
            .next()
            .is_some_and(|missing| missing.view.id == 1 && missing.phase == "incomplete"));
    }
}
