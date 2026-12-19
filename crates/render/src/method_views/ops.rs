//! Operational method renderers: diagnostics, confined box execution, tokens,
//! schedules, public events, webhooks, organization policy, and audit export.

use surco_core::{Document, IconKind, TableRow};
use surco_tokens::Tone;
use yunta_protocol::methods::{
    AuditExportPage, BoxRunResult, DiagnoseBundle, EventsSincePage, PolicyStatusView,
    ProviderProbeResult, ScheduleEntry, ScheduleFireResult, TokenCreatedView, TokenView,
    WebhookEntry,
};

use super::labels::{
    role_label, schedule_catchup_label, schedule_overlap_label, token_purpose_label,
};
use crate::blocks::{
    cell_plain, cell_strong, cell_toned, code_block, col_left, col_right, headline_doc, kv,
    kv_block, kv_code, note, prose, section, section_toned, table_block, titled_doc,
};

/// Maximum log lines displayed inline in a diagnostic bundle view.
const DIAGNOSE_LOG_PREVIEW_LINES: usize = 20;

/// Renders a diagnostic bundle (`yunta diagnose`).
#[must_use]
pub fn render_diagnose(bundle: &DiagnoseBundle) -> Document {
    let mut doc = titled_doc("Diagnostic bundle").with(kv_block(vec![
        kv("version", &bundle.version),
        kv("sandbox", &bundle.sandbox_backend),
        kv("log lines", bundle.daemon_log_tail.len().to_string()),
        kv("run events", bundle.run_event_kinds.len().to_string()),
    ]));
    if !bundle.config_redacted.trim().is_empty() {
        doc = doc.with(section(
            "Redacted configuration",
            vec![code_block(
                "config.yaml",
                Some("yaml".to_string()),
                &bundle.config_redacted,
            )],
        ));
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
        doc = doc.with(section(
            "Daemon log tail",
            vec![code_block("daemon.log", None, &tail)],
        ));
    }
    doc
}

/// Renders confined `yunta doctor --box` command output (`box.run`).
#[must_use]
pub fn render_box_run(res: &BoxRunResult) -> Document {
    let ok = res.exit_code == Some(0);
    let exit_text = res
        .exit_code
        .map_or_else(|| "signal".to_string(), |c| format!("exit {c}"));
    let (tone, icon) = if ok {
        (Tone::Success, Some(IconKind::Check))
    } else {
        (Tone::Danger, Some(IconKind::Danger))
    };
    let mut doc = headline_doc(tone, icon, "Box execution", exit_text)
        .with(kv_block(vec![kv("sandbox", &res.backend)]));
    if !res.stdout.is_empty() {
        doc = doc.with(section(
            "Stdout",
            vec![code_block("stdout", None, res.stdout.trim_end())],
        ));
    }
    if !res.stderr.is_empty() {
        doc = doc.with(section_toned(
            Tone::Warning,
            "Stderr",
            vec![code_block("stderr", None, res.stderr.trim_end())],
        ));
    }
    doc
}

/// Renders confined provider readiness check output (`provider.probe` / `yunta doctor --provider`).
#[must_use]
pub fn render_provider_probe(res: &ProviderProbeResult) -> Document {
    let (tone, icon, state) = if res.ok {
        (Tone::Success, Some(IconKind::Check), "ready")
    } else {
        (Tone::Danger, Some(IconKind::Danger), "failed")
    };
    let mut meta = vec![
        kv_code("provider", &res.provider),
        kv("kind", &res.kind),
        kv("loads", &res.loads),
        kv("sandbox", &res.sandbox_backend),
    ];
    if res.canonical_provider != res.provider {
        meta.insert(1, kv_code("canonical", &res.canonical_provider));
    }
    let mut doc = headline_doc(tone, icon, "Provider readiness", state).with(kv_block(meta));
    let rows = res
        .checks
        .iter()
        .map(|c| {
            let (ctone, label) = if c.ok {
                (Tone::Success, "ok")
            } else {
                (Tone::Danger, "fail")
            };
            TableRow::new(vec![
                cell_strong(&c.name),
                cell_toned(ctone, label),
                cell_plain(&c.detail),
            ])
        })
        .collect();
    doc = doc.with(table_block(
        vec![col_left("Check"), col_left("Status"), col_left("Detail")],
        rows,
    ));
    let fixes: Vec<_> = res
        .checks
        .iter()
        .filter_map(|c| c.fix.as_ref().map(|f| note(format!("{}: {f}", c.name))))
        .collect();
    if !fixes.is_empty() {
        doc = doc.with(section_toned(Tone::Warning, "Recommended fixes", fixes));
    }
    doc
}

/// Renders one-time created token output (`yunta token create`).
#[must_use]
pub fn render_token_created(created: &TokenCreatedView) -> Document {
    let mut rows = vec![
        kv_code("id", &created.meta.id),
        kv_code("name", &created.meta.name),
        kv("role", role_label(created.meta.role)),
        kv("purpose", token_purpose_label(created.meta.purpose)),
        kv_code("token", &created.token),
    ];
    if let Some(proj) = &created.meta.project {
        rows.push(kv("project", proj));
    }
    headline_doc(
        Tone::Success,
        Some(IconKind::Check),
        "Token created",
        &created.meta.name,
    )
    .with(kv_block(rows))
    .with(note("Store this bearer token now; it is shown only once."))
}

/// Renders active and revoked access tokens (`yunta token list`).
#[must_use]
pub fn render_token_list(items: &[TokenView]) -> Document {
    if items.is_empty() {
        return titled_doc("Tokens").with(prose("No tokens registered."));
    }
    let rows = items
        .iter()
        .map(|t| {
            let (state, tone) = if t.revoked {
                ("revoked", Tone::Danger)
            } else {
                ("active", Tone::Success)
            };
            TableRow::new(vec![
                cell_strong(&t.id),
                cell_plain(&t.name),
                cell_plain(role_label(t.role)),
                cell_plain(token_purpose_label(t.purpose)),
                cell_toned(tone, state),
            ])
        })
        .collect();
    titled_doc("Tokens").with(table_block(
        vec![
            col_left("Id"),
            col_left("Name"),
            col_left("Role"),
            col_left("Purpose"),
            col_left("State"),
        ],
        rows,
    ))
}

/// Renders configured schedules (`yunta schedule list`).
#[must_use]
pub fn render_schedule_list(items: &[ScheduleEntry]) -> Document {
    if items.is_empty() {
        return titled_doc("Schedules").with(prose("No schedules configured."));
    }
    let rows = items
        .iter()
        .map(|s| {
            TableRow::new(vec![
                cell_strong(&s.name),
                cell_plain(&s.workflow),
                cell_plain(&s.cron),
                cell_plain(schedule_overlap_label(s.overlap)),
                cell_plain(schedule_catchup_label(s.catchup)),
            ])
        })
        .collect();
    titled_doc("Schedules").with(table_block(
        vec![
            col_left("Schedule"),
            col_left("Workflow"),
            col_left("Cron"),
            col_left("Overlap"),
            col_left("Catchup"),
        ],
        rows,
    ))
}

/// Renders a single schedule entry (`yunta schedule set`).
#[must_use]
pub fn render_schedule_entry(entry: &ScheduleEntry) -> Document {
    headline_doc(
        Tone::Success,
        Some(IconKind::Check),
        "Schedule saved",
        &entry.name,
    )
    .with(kv_block(vec![
        kv_code("name", &entry.name),
        kv("workflow", &entry.workflow),
        kv_code("cron", &entry.cron),
        kv("overlap", schedule_overlap_label(entry.overlap)),
        kv("catchup", schedule_catchup_label(entry.catchup)),
    ]))
}

/// Renders a manual schedule firing result (`yunta schedule fire`).
#[must_use]
pub fn render_schedule_fire(res: &ScheduleFireResult) -> Document {
    let mut rows = vec![kv("fired", if res.fired { "yes" } else { "no" })];
    if let Some(run_id) = &res.run_id {
        rows.push(kv_code("run", run_id.as_str()));
    }
    if let Some(reason) = &res.skipped_reason {
        rows.push(kv("skipped", reason));
    }
    let (tone, icon, state) = if res.fired {
        (Tone::Success, Some(IconKind::Check), "started")
    } else {
        (Tone::Muted, None, "skipped")
    };
    headline_doc(tone, icon, "Schedule fire", state).with(kv_block(rows))
}

/// Renders outward public events (`yunta events --public`).
#[must_use]
pub fn render_public_events(page: &EventsSincePage) -> Document {
    let doc = titled_doc("Public events").with(kv_block(vec![kv(
        "next cursor",
        page.next_cursor.to_string(),
    )]));
    if page.events.is_empty() {
        return doc.with(prose("No public events available."));
    }
    let rows = page
        .events
        .iter()
        .map(|ev| {
            TableRow::new(vec![
                cell_plain(ev.position.to_string()),
                cell_strong(&ev.kind),
                cell_plain(ev.run_id.as_str()),
            ])
        })
        .collect();
    doc.with(table_block(
        vec![col_right("Pos"), col_left("Kind"), col_left("Run")],
        rows,
    ))
}

/// Renders configured webhooks (`yunta webhook list`).
#[must_use]
pub fn render_webhook_list(items: &[WebhookEntry]) -> Document {
    if items.is_empty() {
        return titled_doc("Webhooks").with(prose("No webhooks configured."));
    }
    let rows = items
        .iter()
        .map(|w| {
            TableRow::new(vec![
                cell_strong(&w.name),
                cell_plain(w.failed_deliveries.to_string()),
                cell_plain(&w.url),
            ])
        })
        .collect();
    titled_doc("Webhooks").with(table_block(
        vec![col_left("Webhook"), col_right("Failures"), col_left("URL")],
        rows,
    ))
}

/// Renders a single configured webhook (`yunta webhook set`).
#[must_use]
pub fn render_webhook_entry(entry: &WebhookEntry) -> Document {
    headline_doc(
        Tone::Success,
        Some(IconKind::Check),
        "Webhook saved",
        &entry.name,
    )
    .with(kv_block(vec![
        kv_code("name", &entry.name),
        kv_code("url", &entry.url),
        kv("failed deliveries", entry.failed_deliveries.to_string()),
    ]))
}

/// Renders active organization policy (`yunta policy status|save`).
#[must_use]
pub fn render_policy_status(view: &PolicyStatusView) -> Document {
    let mut rows = vec![
        kv("active", if view.active { "yes" } else { "no" }),
        kv(
            "gateway",
            if view.gateway_enabled {
                "enabled"
            } else {
                "disabled"
            },
        ),
        kv(
            "metrics allowed",
            if view.policy.metrics_allowed {
                "yes"
            } else {
                "no"
            },
        ),
        kv(
            "learning allowed",
            if view.policy.learning_allowed {
                "yes"
            } else {
                "no"
            },
        ),
        kv(
            "no self approval",
            if view.policy.no_self_approval {
                "yes"
            } else {
                "no"
            },
        ),
    ];
    if let Some(key_id) = &view.key_id {
        rows.push(kv_code("key id", key_id));
    }
    titled_doc("Organization policy").with(kv_block(rows))
}

/// Renders protocol audit records (`yunta audit export`).
#[must_use]
pub fn render_audit_export(page: &AuditExportPage) -> Document {
    let doc =
        titled_doc("Audit export").with(kv_block(vec![kv("next seq", page.next_seq.to_string())]));
    if page.records.is_empty() {
        return doc.with(prose("No audit records found."));
    }
    let rows = page
        .records
        .iter()
        .map(|r| {
            let (state, tone) = if r.allowed {
                ("allowed", Tone::Success)
            } else {
                ("denied", Tone::Danger)
            };
            TableRow::new(vec![
                cell_plain(r.seq.to_string()),
                cell_plain(&r.actor_id),
                cell_plain(role_label(r.role)),
                cell_strong(&r.method),
                cell_toned(tone, state),
            ])
        })
        .collect();
    doc.with(table_block(
        vec![
            col_right("Seq"),
            col_left("Actor"),
            col_left("Role"),
            col_left("Method"),
            col_left("Result"),
        ],
        rows,
    ))
}
