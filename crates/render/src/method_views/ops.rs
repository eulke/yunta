//! Operational method renderers: diagnostics, confined box execution, tokens,
//! schedules, public events, webhooks, organization policy, and audit export.

use surco_core::{Block, Document, IconKind, KeyValueRow, RichText, TableRow, WrapMode};
use surco_tokens::{Tone, TypeRole};
use yunta_domain::mark::Marked;
use yunta_domain::settings::SettingsOwner;
use yunta_protocol::methods::{
    AuditExportPage, BoxRunResult, DiagnoseBundle, EventsSincePage, PolicyStatusView, ProbeStep,
    ProjectUsageView, ProviderProbeResult, ScheduleEntry, ScheduleFireResult, TokenCreatedView,
    TokenView, WebhookEntry,
};
use yunta_protocol::settings::{SettingsDirectory, SharedSettingsSource};

use super::core::format_utc_timestamp_ms;
use super::labels::{
    role_label, schedule_catchup_label, schedule_overlap_label, token_purpose_label,
};
use super::platform::place;
use crate::blocks::{
    cell_plain, cell_strong, cell_toned, code_block, col_left, col_right, headline_doc, kv,
    kv_block, kv_code, note, prose, section, section_toned, table_block, titled_doc,
};
use crate::mark::tone_of;
use crate::usage;
use crate::views::icon_of;

/// An organization name can change or coincide with a standalone label.
#[must_use]
pub fn settings_owner(owner: &SettingsOwner) -> String {
    match owner {
        SettingsOwner::Personal {} => "Personal".to_owned(),
        SettingsOwner::Server {} => "Server".to_owned(),
        SettingsOwner::Organization { id } => format!("Organization {id}"),
    }
}

/// A manager's project list can be filtered by workspace access.
#[must_use]
pub fn settings_projects(projects: &[String]) -> String {
    if projects.is_empty() {
        "No visible projects".to_owned()
    } else {
        format!("Visible projects · {}", projects.join(", "))
    }
}

pub(super) fn render_settings_list(directory: &SettingsDirectory) -> Document {
    let mut doc = titled_doc("Shared defaults");
    if directory.items.is_empty() {
        return doc.with(note("No settings owners are visible."));
    }
    for group in &directory.items {
        let owner = settings_owner(&group.owner);
        let label = if group.label == owner {
            owner
        } else {
            format!("{} ({owner})", group.label)
        };
        let access = if group.can_manage {
            "Can manage"
        } else {
            "Project access only"
        };
        doc = doc.with(section(
            label,
            vec![prose(format!(
                "{access} · {}",
                settings_projects(&group.projects)
            ))],
        ));
    }
    doc
}

pub(super) fn render_settings_source(layer: &SharedSettingsSource) -> Document {
    let mut doc = titled_doc(format!("{} defaults", settings_owner(&layer.owner)))
        .with(prose(settings_projects(&layer.projects)))
        .with(kv_block(vec![kv_code("rev", layer.revision.to_string())]));
    if layer.source.trim().is_empty() {
        doc = doc.with(note("No defaults set. Projects inherit the host settings."));
    } else {
        doc = doc.with(code_block("Defaults", Some("yaml".into()), &layer.source));
    }
    doc
}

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
    if let Some(refused) = &res.refused {
        doc = doc.with(section_toned(
            Tone::Warning,
            "Sandbox",
            vec![code_block("sandbox", None, refused.trim_end())],
        ));
    }
    doc
}

/// Renders `provider.probe` (`yunta provider probe`): the CLI, what this machine imposes, the plan
/// of the launch with each problem on its part's line, the proof step by step, and the verdict.
#[must_use]
pub fn render_provider_probe(res: &ProviderProbeResult) -> Document {
    let mut title = res.cli.name.clone();
    if let Some(version) = &res.cli.version {
        title.push(' ');
        title.push_str(version);
    }
    if let Some(path) = &res.cli.path {
        title.push_str("  ");
        title.push_str(path);
    }
    let mut doc = titled_doc(title);
    if let Some(machine) = &res.machine {
        let mut rows: Vec<KeyValueRow> = Vec::new();
        for (index, file) in machine.files.iter().enumerate() {
            rows.push(kv(if index == 0 { "managed settings" } else { "" }, file));
        }
        for setting in &machine.settings {
            rows.push(kv(
                &setting.key,
                setting.value.as_deref().unwrap_or("set, not shown"),
            ));
        }
        for unreadable in &machine.unreadable {
            rows.push(KeyValueRow::new(
                "unreadable",
                RichText::toned(Tone::Warning, unreadable),
            ));
        }
        let mut blocks = Vec::new();
        if !rows.is_empty() {
            blocks.push(kv_block(rows));
        }
        blocks.push(note(&machine.note));
        doc = doc.with(section("This machine", blocks));
    }
    let loads = res.plan.loads.as_str();
    let mut rows: Vec<KeyValueRow> = Vec::new();
    for line in &res.plan.lines {
        match &line.problem {
            Some(problem) => {
                rows.push(KeyValueRow::new(
                    line.part.as_str(),
                    RichText::toned(Tone::Danger, &problem.message),
                ));
                rows.push(kv("", format!("fix: {}", problem.fix)));
            }
            None => rows.push(kv(
                line.part.as_str(),
                match &line.detail {
                    Some(detail) => format!("{}  {detail}", line.text),
                    None => line.text.clone(),
                },
            )),
        }
    }
    doc = doc.with(section(
        format!("Plan (loads: {loads})"),
        vec![kv_block(rows)],
    ));
    if !res.proof.is_empty() {
        doc = doc.with(section(
            "Proof",
            res.proof.iter().map(probe_step_block).collect(),
        ));
    }
    let tone = if res.ready() {
        Tone::Success
    } else {
        Tone::Danger
    };
    doc.with(Block::Paragraph {
        role: TypeRole::Body,
        wrap: WrapMode::Wrap,
        content: RichText::toned(tone, &res.verdict),
    })
}

/// One proof step: passed, failed with what was seen and its fix, or not run with why.
fn probe_step_block(step: &ProbeStep) -> Block {
    let mark = step.state.mark();
    let tone = tone_of(mark);
    let mut body: Vec<Block> = step.seen.iter().map(prose).collect();
    if let Some(fix) = &step.fix {
        body.push(prose(format!("fix: {fix}")));
    }
    Block::Callout {
        tone,
        icon: icon_of(mark),
        title: Some(RichText::toned(tone, &step.text)),
        body,
    }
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
    for (what, limit) in [
        ("each run", view.policy.per_run),
        ("each project, a day", view.policy.per_day),
        ("each project, a month", view.policy.per_month),
    ] {
        let says = if view.prices_hidden && limit.is_none() {
            "no limit of tokens".to_owned()
        } else {
            usage::limit_says(&limit)
        };
        rows.push(kv(what, says));
    }
    if let Some(end) = view.expires_at_ms {
        rows.push(kv("ends", format_utc_timestamp_ms(end)));
    }
    if let Some(key_id) = &view.key_id {
        rows.push(kv_code("key id", key_id));
    }
    let mut doc = titled_doc("Organization policy").with(kv_block(rows));
    if view.prices_hidden {
        doc = doc.with(note(usage::PRICES_HIDDEN));
    }
    let closest: Vec<_> = [("today", &view.today), ("this month", &view.this_month)]
        .into_iter()
        .filter_map(|(when, closest)| {
            let ProjectUsageView { project, meter } = closest.as_ref()?;
            let name = format!("{project} {when}");
            Some(Block::Meter(usage::surco_meter(name, meter)))
        })
        .collect();
    if closest.is_empty() {
        return doc;
    }
    doc.with(section("Closest to its limit", closest))
}

/// Renders protocol audit records (`yunta audit export`). A record says which work it is about,
/// because one item leaves a record for each place it asks for work in, and through which bridge the
/// person asked.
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
            let actor = r.relayed_by.as_ref().map_or_else(
                || r.actor_id.clone(),
                |bridge| format!("{} via {bridge}", r.actor_id),
            );
            let project = r.project.as_deref();
            let project = project.map(|project| place(project, r.workspace.as_deref()));
            TableRow::new(vec![
                cell_plain(r.seq.to_string()),
                cell_plain(actor),
                cell_plain(role_label(r.role)),
                cell_strong(&r.method),
                cell_plain(project.as_deref().unwrap_or("-")),
                cell_plain(r.workflow.as_deref().unwrap_or("-")),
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
            col_left("Project"),
            col_left("Workflow"),
            col_left("Result"),
        ],
        rows,
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::json;
    use surco_cli::{ColorDepth, GlyphSet, Terminal};
    use surco_tokens::Theme;

    use super::*;

    /// Reached by: `crates/protocol/src/methods.rs`
    #[test]
    fn the_records_of_one_item_say_which_work_each_is_about() {
        let record = |seq: u64, project: &str, workspace: Option<&str>| {
            json!({
                "seq": seq, "timestamp_ms": 0, "actor_id": "alice", "role": "runner",
                "relayed_by": "tracker", "surface": "bridge", "method": "ingestion.submit",
                "allowed": true, "workspace": workspace, "project": project,
                "workflow": "yunta/fix",
            })
        };
        let page = json!({
            "records": [record(1, "shop", None), record(2, "mobile", Some("apps"))],
            "jsonl": "", "next_seq": 3,
        });
        let page = render_audit_export(&serde_json::from_value(page).unwrap());
        let (theme, plain) = (Theme::dark(), ColorDepth::Plain);
        let page = Terminal::new(120, theme, plain, GlyphSet::Unicode, false).draw(&page);
        for words in ["alice via tracker", "shop", "mobile (apps)", "yunta/fix"] {
            assert!(page.contains(words), "`{words}` is missing in:\n{page}");
        }
    }
}
