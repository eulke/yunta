//! Operational method renderers: diagnostics, confined box execution, tokens,
//! schedules, public events, webhooks, organization policy, and audit export.

use surco_core::components::{
    Cell, Code, Column, Fields, Heading, Headline, Holds, Note as SurcoNote, Prose, Row, Section,
    Table,
};
use surco_core::{Doc, Line, Mark, Tone};
use yunta_protocol::methods::{
    AuditExportPage, BoxRunResult, DiagnoseBundle, EventsSincePage, PolicyStatusView,
    ScheduleEntry, ScheduleFireResult, TokenCreatedView, TokenView, WebhookEntry,
};

use super::labels::{
    role_label, schedule_catchup_label, schedule_overlap_label, token_purpose_label,
};

/// Maximum log lines displayed inline in a diagnostic bundle view.
const DIAGNOSE_LOG_PREVIEW_LINES: usize = 20;

/// Renders a diagnostic bundle (`yunta diagnose`).
#[must_use]
pub fn render_diagnose(bundle: &DiagnoseBundle) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Diagnostic bundle")).with(
        Fields::new()
            .push_if("version", &bundle.version)
            .push_if("sandbox", &bundle.sandbox_backend)
            .push_if("log lines", bundle.daemon_log_tail.len().to_string())
            .push_if("run events", bundle.run_event_kinds.len().to_string()),
    );
    if !bundle.config_redacted.trim().is_empty() {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Redacted configuration"))
                .with(Code::whole("config.yaml", None, &bundle.config_redacted)),
        );
    }
    if !bundle.daemon_log_tail.is_empty() {
        let start = bundle
            .daemon_log_tail
            .len()
            .saturating_sub(DIAGNOSE_LOG_PREVIEW_LINES);
        let tail = bundle
            .daemon_log_tail
            .get(start..)
            .unwrap_or(&[])
            .join("\n");
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Daemon log tail")).with(Code::whole(
                "daemon.log",
                None,
                &tail,
            )),
        );
    }
    doc
}

/// Renders confined `yunta doctor --box` command output (`box.run`).
#[must_use]
pub fn render_box_run(res: &BoxRunResult) -> Doc {
    let ok = res.exit_code == Some(0);
    let exit_text = res
        .exit_code
        .map_or_else(|| "signal".to_string(), |c| format!("exit {c}"));
    let mut doc = Doc::new()
        .with(Headline::new(
            if ok { Mark::Done } else { Mark::Failed },
            "Box execution",
            &exit_text,
        ))
        .with(Fields::new().push_if("sandbox", &res.backend));
    if !res.stdout.is_empty() {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Stdout")).with(Code::whole(
                "stdout",
                None,
                res.stdout.trim_end(),
            )),
        );
    }
    if !res.stderr.is_empty() {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Caution, "Stderr")).with(Code::whole(
                "stderr",
                None,
                res.stderr.trim_end(),
            )),
        );
    }
    doc
}

/// Renders one-time created token output (`yunta token create`).
#[must_use]
pub fn render_token_created(created: &TokenCreatedView) -> Doc {
    let mut fields = Fields::new()
        .push_literal("id", &created.meta.id)
        .push_literal("name", &created.meta.name)
        .push_if("role", role_label(created.meta.role))
        .push_if("purpose", token_purpose_label(created.meta.purpose))
        .push_literal("token", &created.token);
    if let Some(proj) = &created.meta.project {
        fields = fields.push_if("project", proj);
    }
    Doc::new()
        .with(Headline::new(
            Mark::Done,
            "Token created",
            &created.meta.name,
        ))
        .with(fields)
        .with(SurcoNote::new(
            "Store this bearer token now; it is shown only once.",
        ))
}

/// Renders active and revoked access tokens (`yunta token list`).
#[must_use]
pub fn render_token_list(items: &[TokenView]) -> Doc {
    if items.is_empty() {
        return Doc::new().with(Prose::new("No tokens registered."));
    }
    let mut table = Table::new(vec![
        Column::new("Id", Holds::Id),
        Column::new("Name", Holds::Words),
        Column::new("Role", Holds::Words),
        Column::new("Purpose", Holds::Words),
        Column::new("State", Holds::State),
    ]);
    for t in items {
        let (mark, state, tone) = if t.revoked {
            (Mark::Failed, "revoked", Tone::Failed)
        } else {
            (Mark::Done, "active", Tone::Done)
        };
        table = table.row(Row::marked(
            mark,
            vec![
                Cell::toned(Tone::Strong, &t.id),
                Cell::plain(&t.name),
                Cell::plain(role_label(t.role)),
                Cell::plain(token_purpose_label(t.purpose)),
                Cell::toned(tone, state),
            ],
        ));
    }
    Doc::new().with(Heading::new("Tokens")).with(table)
}

/// Renders configured schedules (`yunta schedule list`).
#[must_use]
pub fn render_schedule_list(items: &[ScheduleEntry]) -> Doc {
    if items.is_empty() {
        return Doc::new().with(Prose::new("No schedules configured."));
    }
    let mut table = Table::new(vec![
        Column::new("Schedule", Holds::Id),
        Column::new("Workflow", Holds::Words),
        Column::new("Cron", Holds::Words),
        Column::new("Overlap", Holds::Words),
        Column::new("Catchup", Holds::Words),
    ]);
    for s in items {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &s.name),
            Cell::plain(&s.workflow),
            Cell::plain(&s.cron),
            Cell::plain(schedule_overlap_label(s.overlap)),
            Cell::plain(schedule_catchup_label(s.catchup)),
        ]));
    }
    Doc::new().with(Heading::new("Schedules")).with(table)
}

/// Renders a single schedule entry (`yunta schedule set`).
#[must_use]
pub fn render_schedule_entry(entry: &ScheduleEntry) -> Doc {
    Doc::new()
        .with(Headline::new(Mark::Done, "Schedule saved", &entry.name))
        .with(
            Fields::new()
                .push_literal("name", &entry.name)
                .push_if("workflow", &entry.workflow)
                .push_literal("cron", &entry.cron)
                .push_if("overlap", schedule_overlap_label(entry.overlap))
                .push_if("catchup", schedule_catchup_label(entry.catchup)),
        )
}

/// Renders a manual schedule firing result (`yunta schedule fire`).
#[must_use]
pub fn render_schedule_fire(res: &ScheduleFireResult) -> Doc {
    let mut fields = Fields::new().push_if("fired", if res.fired { "yes" } else { "no" });
    if let Some(run_id) = &res.run_id {
        fields = fields.push_literal("run", run_id.as_str());
    }
    if let Some(reason) = &res.skipped_reason {
        fields = fields.push_if("skipped", reason);
    }
    Doc::new()
        .with(Headline::new(
            if res.fired { Mark::Done } else { Mark::Absent },
            "Schedule fire",
            if res.fired { "started" } else { "skipped" },
        ))
        .with(fields)
}

/// Renders outward public events (`yunta events --public`).
#[must_use]
pub fn render_public_events(page: &EventsSincePage) -> Doc {
    let doc = Doc::new()
        .with(Heading::new("Public events"))
        .with(Fields::new().push_if("next cursor", page.next_cursor.to_string()));
    if page.events.is_empty() {
        return doc.with(Prose::new("No public events available."));
    }
    let mut table = Table::new(vec![
        Column::new("Pos", Holds::Figure),
        Column::new("Kind", Holds::Words),
        Column::new("Run", Holds::Id),
    ]);
    for ev in &page.events {
        table = table.row(Row::new(vec![
            Cell::plain(ev.position.to_string()),
            Cell::toned(Tone::Strong, &ev.kind),
            Cell::plain(ev.run_id.as_str()),
        ]));
    }
    doc.with(table)
}

/// Renders configured webhooks (`yunta webhook list`).
#[must_use]
pub fn render_webhook_list(items: &[WebhookEntry]) -> Doc {
    if items.is_empty() {
        return Doc::new().with(Prose::new("No webhooks configured."));
    }
    let mut table = Table::new(vec![
        Column::new("Webhook", Holds::Id),
        Column::new("Failures", Holds::Figure),
        Column::new("URL", Holds::Rest),
    ]);
    for w in items {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &w.name),
            Cell::plain(w.failed_deliveries.to_string()),
            Cell::plain(&w.url),
        ]));
    }
    Doc::new().with(Heading::new("Webhooks")).with(table)
}

/// Renders a single configured webhook (`yunta webhook set`).
#[must_use]
pub fn render_webhook_entry(entry: &WebhookEntry) -> Doc {
    Doc::new()
        .with(Headline::new(Mark::Done, "Webhook saved", &entry.name))
        .with(
            Fields::new()
                .push_literal("name", &entry.name)
                .push_literal("url", &entry.url)
                .push_if("failed deliveries", entry.failed_deliveries.to_string()),
        )
}

/// Renders active organization policy (`yunta policy status|save`).
#[must_use]
pub fn render_policy_status(view: &PolicyStatusView) -> Doc {
    let mut fields = Fields::new()
        .push_if("active", if view.active { "yes" } else { "no" })
        .push_if(
            "gateway",
            if view.gateway_enabled {
                "enabled"
            } else {
                "disabled"
            },
        )
        .push_if(
            "metrics allowed",
            if view.policy.metrics_allowed {
                "yes"
            } else {
                "no"
            },
        )
        .push_if(
            "learning allowed",
            if view.policy.learning_allowed {
                "yes"
            } else {
                "no"
            },
        )
        .push_if(
            "no self approval",
            if view.policy.no_self_approval {
                "yes"
            } else {
                "no"
            },
        );
    if let Some(key_id) = &view.key_id {
        fields = fields.push_literal("key id", key_id);
    }
    Doc::new()
        .with(Heading::new("Organization policy"))
        .with(fields)
}

/// Renders protocol audit records (`yunta audit export`).
#[must_use]
pub fn render_audit_export(page: &AuditExportPage) -> Doc {
    let doc = Doc::new()
        .with(Heading::new("Audit export"))
        .with(Fields::new().push_if("next seq", page.next_seq.to_string()));
    if page.records.is_empty() {
        return doc.with(Prose::new("No audit records found."));
    }
    let mut table = Table::new(vec![
        Column::new("Seq", Holds::Figure),
        Column::new("Actor", Holds::Words),
        Column::new("Role", Holds::Words),
        Column::new("Method", Holds::Id),
        Column::new("Result", Holds::State),
    ]);
    for r in &page.records {
        let (mark, state, tone) = if r.allowed {
            (Mark::Done, "allowed", Tone::Done)
        } else {
            (Mark::Failed, "denied", Tone::Failed)
        };
        table = table.row(Row::marked(
            mark,
            vec![
                Cell::plain(r.seq.to_string()),
                Cell::plain(&r.actor_id),
                Cell::plain(role_label(r.role)),
                Cell::toned(Tone::Strong, &r.method),
                Cell::toned(tone, state),
            ],
        ));
    }
    doc.with(table)
}
