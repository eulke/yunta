//! Core protocol method renderers: projects, workflows, runs, events,
//! decisions, providers, configuration, and combined doctor reports.

use std::collections::BTreeMap;

use serde_json::Value;
use surco_core::components::{
    Cell, Column, Fields, Fix, Heading, Headline, Holds, Note as SurcoNote, Problem, Prose, Row,
    Section, Severity, Table,
};
use surco_core::{Doc, Line, Mark, Tone};
use yunta_domain::config::Config;
use yunta_domain::event::Event;
use yunta_protocol::methods::{RunDeleteResult, RunPruneResult, WorkflowSaveResult};
use yunta_protocol::views::{
    DaemonStatusView, DecisionSummaryView, NodeRouteView, ProviderStatusView, RunView,
    WorkflowCheckView,
};

use super::labels::{ask_policy_label, loads_policy_label, read_mode_label, workflow_place_label};
use super::render_generic_value;
use crate::pieces::Ribbon;
use crate::views::{daemon_status_fields, decision_kind_label, provider_status_table};

/// Renders registered projects (`yunta project list`).
#[must_use]
pub fn render_project_list(items: &[String]) -> Doc {
    if items.is_empty() {
        return Doc::new().with(Prose::new("No projects registered."));
    }
    let mut table = Table::new(vec![
        Column::new("Project", Holds::Id),
        Column::new("Path", Holds::Rest),
    ]);
    for item in items {
        let (name, path) = item.split_once('=').unwrap_or((item.as_str(), ""));
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, name),
            Cell::plain(path),
        ]));
    }
    Doc::new().with(Heading::new("Projects")).with(table)
}

/// Renders `workflow.save` result (`yunta new`).
#[must_use]
pub fn render_workflow_save(res: &WorkflowSaveResult) -> Doc {
    Doc::new()
        .with(Headline::new(Mark::Done, "Workflow saved", &res.name))
        .with(
            Fields::new()
                .push_literal("workflow", &res.name)
                .push_if("layer", workflow_place_label(&res.place))
                .push_literal("revision", &res.revision),
        )
}

/// Renders `run.delete` result (`yunta delete`).
#[must_use]
pub fn render_run_delete(res: &RunDeleteResult) -> Doc {
    let mut fields = Fields::new()
        .push_literal("run", res.run_id.as_str())
        .push_if("worktrees removed", res.removed_trees.len().to_string())
        .push_if("blobs removed", res.removed_blobs.to_string())
        .push_if("reclaimed bytes", res.reclaimed_bytes.to_string());
    if let Some(ref branch) = res.removed_branch {
        fields = fields.push_literal("branch removed", branch);
    }
    Doc::new()
        .with(Headline::new(
            Mark::Done,
            "Run deleted",
            res.run_id.short_id(),
        ))
        .with(fields)
}

/// Renders `run.prune` result (`yunta prune`).
#[must_use]
pub fn render_run_prune(res: &RunPruneResult) -> Doc {
    let heading = if res.dry_run {
        "Prune preview (dry run)"
    } else {
        "Runs pruned"
    };
    let summary = format!("{} runs", res.deleted_runs.len());
    let mut doc = Doc::new()
        .with(Headline::new(Mark::Done, heading, &summary))
        .with(
            Fields::new()
                .push_if("runs", res.deleted_runs.len().to_string())
                .push_if("worktrees", res.removed_trees.len().to_string())
                .push_if("branches", res.removed_branches.len().to_string())
                .push_if("blobs", res.removed_blobs.to_string())
                .push_if("reclaimed bytes", res.reclaimed_bytes.to_string()),
        );
    if !res.deleted_runs.is_empty() {
        let mut sec = Section::new(Line::new().push(Tone::Strong, "Runs"));
        for rid in &res.deleted_runs {
            sec = sec.with(SurcoNote::new(format!(
                "{} ({})",
                rid.short_id(),
                rid.as_str()
            )));
        }
        doc = doc.with(sec);
    }
    doc
}

/// Renders `document.shape` (`yunta schema`).
#[must_use]
pub fn render_document_shape(val: &Value) -> Doc {
    let doc = Doc::new().with(Heading::new("Document schemas"));
    if let Some(obj) = val.as_object() {
        if obj.contains_key("$schema")
            || obj.contains_key("properties")
            || obj.contains_key("title")
        {
            let title = obj
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Document");
            let mut fields = Fields::new().push_if("title", title);
            if let Some(desc) = obj.get("description").and_then(Value::as_str) {
                fields = fields.push_if("description", desc);
            }
            if let Some(props) = obj.get("properties").and_then(Value::as_object) {
                let keys: Vec<&str> = props.keys().map(String::as_str).collect();
                fields = fields.push_if("fields", keys.join(", "));
            }
            if let Some(req) = obj.get("required").and_then(Value::as_array) {
                let names: Vec<&str> = req.iter().filter_map(Value::as_str).collect();
                if !names.is_empty() {
                    fields = fields.push_if("required", names.join(", "));
                }
            }
            return doc.with(fields);
        }
        let mut table = Table::new(vec![
            Column::new("Document", Holds::Id),
            Column::new("Fields", Holds::Figure),
            Column::new("Title", Holds::Prose),
        ]);
        for (name, schema) in obj {
            let title = schema
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(name.as_str());
            let prop_count = schema
                .get("properties")
                .and_then(Value::as_object)
                .map_or(0, serde_json::Map::len);
            table = table.row(Row::new(vec![
                Cell::toned(Tone::Strong, name),
                Cell::plain(prop_count.to_string()),
                Cell::plain(title),
            ]));
        }
        return doc.with(table);
    }
    doc.with(Prose::new("No document schemas available."))
}

/// Renders raw run event log rows (`yunta events <run>`).
#[must_use]
pub fn render_run_events(events: &[Event]) -> Doc {
    if events.is_empty() {
        return Doc::new().with(Prose::new("No events recorded."));
    }
    let mut table = Table::new(vec![
        Column::new("Seq", Holds::Figure),
        Column::new("Event", Holds::Words),
        Column::new("Actor", Holds::Words),
        Column::new("At", Holds::Rest),
    ]);
    for ev in events {
        table = table.row(Row::new(vec![
            Cell::plain(ev.seq.get().to_string()),
            Cell::toned(Tone::Strong, ev.body.kind_name()),
            Cell::plain(ev.actor.id.as_str()),
            Cell::toned(Tone::Muted, ev.at.as_millis().to_string()),
        ]));
    }
    Doc::new().with(Heading::new("Run events")).with(table)
}

/// Renders a focused single-node inspection view (`yunta status <run> --node <node>`).
#[must_use]
pub fn render_run_node_status(run: &RunView, node: &NodeRouteView) -> Doc {
    let tone = match node.status.as_str() {
        "done" | "finished" => Tone::Done,
        "running" => Tone::Running,
        "failed" => Tone::Failed,
        "waiting" => Tone::NeedsYou,
        "parked" => Tone::Caution,
        _ => Tone::Muted,
    };
    let mut doc = Doc::new().with(Ribbon {
        title: format!(
            "run {} ({}) / {}",
            run.id.short_id(),
            run.workflow,
            node.path.as_str()
        ),
        state: node.status.clone(),
        tone,
        edge: format!("visit {}", node.visits),
    });

    let mut fields = Fields::new()
        .push_if("id", run.id.as_str())
        .push_literal("node", node.path.as_str())
        .push_if("kind", &node.kind)
        .push_if("status", &node.status)
        .push_if("in walk", if node.in_walk { "yes" } else { "no" })
        .push_if("visits", node.visits.to_string());
    if let Some(reason) = &node.excluded_reason {
        fields = fields.push_if("excluded", reason);
    }
    if let Some(parked) = &node.parked_by {
        fields = fields.push_literal("parked by", parked.as_str());
    }
    doc = doc.with(fields);

    let sessions: Vec<_> = run
        .sessions
        .iter()
        .filter(|s| s.node == node.path)
        .collect();
    if !sessions.is_empty() {
        let mut table = Table::new(vec![
            Column::new("Session", Holds::Id),
            Column::new("Runner", Holds::Words),
            Column::new("Provider", Holds::Words),
            Column::new("State", Holds::State),
        ]);
        for s in sessions {
            let state = if s.parked {
                "parked"
            } else if s.active {
                "active"
            } else {
                "ended"
            };
            table = table.row(Row::new(vec![
                Cell::toned(Tone::Strong, s.id.as_str()),
                Cell::plain(&s.runner),
                Cell::plain(&s.provider),
                Cell::plain(state),
            ]));
        }
        doc = doc.with(Section::new(Line::new().push(Tone::Strong, "Sessions")).with(table));
    }

    let decisions: Vec<_> = run
        .decisions
        .iter()
        .filter(|d| d.node == node.path)
        .collect();
    if !decisions.is_empty() {
        let mut sec = Section::new(Line::new().push(Tone::Caution, "Decisions"));
        for d in decisions {
            let state = if d.open {
                "open".to_string()
            } else {
                d.resolved_option
                    .as_ref()
                    .map(|o| format!("resolved ({})", o.as_str()))
                    .unwrap_or_else(|| "resolved".to_string())
            };
            sec = sec.with(SurcoNote::new(format!(
                "{} ({}, {}, {} notes)",
                d.id.as_str(),
                decision_kind_label(d.kind),
                state,
                d.note_count
            )));
        }
        doc = doc.with(sec);
    }

    doc
}

/// Renders open or closed decisions for a run (`decision.list`).
#[must_use]
pub fn render_decision_list(items: &[DecisionSummaryView]) -> Doc {
    if items.is_empty() {
        return Doc::new().with(Prose::new("No decisions recorded."));
    }
    let mut table = Table::new(vec![
        Column::new("Decision", Holds::Id),
        Column::new("Kind", Holds::Words),
        Column::new("Node", Holds::Words),
        Column::new("State", Holds::State),
        Column::new("Notes", Holds::Figure),
    ]);
    for d in items {
        let (mark, state, tone) = if d.open {
            (Mark::NeedsYou, "open".to_string(), Tone::Caution)
        } else {
            let opt = d
                .resolved_option
                .as_ref()
                .map(|o| format!("resolved ({})", o.as_str()))
                .unwrap_or_else(|| "resolved".to_string());
            (Mark::Done, opt, Tone::Done)
        };
        table = table.row(Row::marked(
            mark,
            vec![
                Cell::toned(Tone::Strong, d.id.as_str()),
                Cell::plain(decision_kind_label(d.kind)),
                Cell::plain(d.node.as_str()),
                Cell::toned(tone, state),
                Cell::plain(d.note_count.to_string()),
            ],
        ));
    }
    Doc::new().with(Heading::new("Decisions")).with(table)
}

/// Renders provider model catalogs (`yunta provider models`).
#[must_use]
pub fn render_provider_models(models: &BTreeMap<String, Vec<String>>) -> Doc {
    if models.is_empty() {
        return Doc::new().with(Prose::new("No provider models registered."));
    }
    let mut fields = Fields::new();
    for (provider, list) in models {
        fields = fields.push_if(provider, list.join(", "));
    }
    Doc::new()
        .with(Heading::new("Provider models"))
        .with(fields)
}

/// Renders resolved configuration (`yunta config show`).
#[must_use]
pub fn render_config_value(val: &Value) -> Doc {
    let Ok(cfg) = serde_json::from_value::<Config>(val.clone()) else {
        return render_generic_value("Configuration", val);
    };
    let mut doc = Doc::new().with(Heading::new("Configuration"));
    let summary = Fields::new()
        .push_if("base", &cfg.project_base)
        .push_if("ask", ask_policy_label(cfg.default_ask))
        .push_if("loads", loads_policy_label(cfg.default_loads))
        .push_if("read mode", read_mode_label(cfg.permissions.read_mode))
        .push_if(
            "run token cap",
            cfg.limits.weighted_tokens_per_run.to_string(),
        )
        .push_if(
            "session token cap",
            cfg.limits.weighted_tokens_per_session.to_string(),
        )
        .push_if("parallel runs", cfg.limits.parallel_runs.to_string())
        .push_if(
            "parallel sessions",
            cfg.limits.parallel_sessions.to_string(),
        );
    doc = doc.with(summary);

    if !cfg.runners.is_empty() {
        let mut table = Table::new(vec![
            Column::new("Runner", Holds::Id),
            Column::new("Provider", Holds::Words),
            Column::new("Model", Holds::Words),
            Column::new("Effort", Holds::Rest),
        ]);
        for (name, runner) in &cfg.runners {
            table = table.row(Row::new(vec![
                Cell::toned(Tone::Strong, name.as_str()),
                Cell::plain(runner.provider.as_str()),
                Cell::plain(&runner.model),
                Cell::toned(Tone::Muted, runner.effort.as_deref().unwrap_or("default")),
            ]));
        }
        doc = doc.with(Section::new(Line::new().push(Tone::Strong, "Runners")).with(table));
    }

    if !cfg.commands.is_empty() {
        let mut table = Table::new(vec![
            Column::new("Command", Holds::Id),
            Column::new("Shell", Holds::Prose),
        ]);
        for (name, spec) in &cfg.commands {
            table = table.row(Row::new(vec![
                Cell::toned(Tone::Strong, name.as_str()),
                Cell::plain(&spec.cmd),
            ]));
        }
        doc = doc.with(Section::new(Line::new().push(Tone::Strong, "Commands")).with(table));
    }

    if !cfg.network_hosts.is_empty() {
        doc = doc.with(Fields::new().push_if("network hosts", cfg.network_hosts.join(", ")));
    }

    doc
}

/// Renders the combined `yunta doctor` report covering daemon status,
/// provider availability, and configuration checks.
#[must_use]
pub fn render_doctor_report(
    daemon: &DaemonStatusView,
    providers: &[ProviderStatusView],
    config: &WorkflowCheckView,
) -> Doc {
    let available = providers.iter().filter(|p| p.available).count();
    let overall_ok = config.ok;
    let headline = Headline::new(
        if overall_ok { Mark::Done } else { Mark::Failed },
        "Doctor check",
        if overall_ok { "ready" } else { "attention" },
    );

    let mut doc = Doc::new().with(headline).with(
        Section::new(Line::new().push(Tone::Strong, "Daemon")).with(daemon_status_fields(daemon)),
    );

    let provider_sec = Section::new(Line::new().push(
        Tone::Strong,
        format!("Providers ({available}/{} available)", providers.len()),
    ));
    if providers.is_empty() {
        doc = doc.with(provider_sec.with(Prose::new("No providers configured.")));
    } else {
        doc = doc.with(provider_sec.with(provider_status_table(providers)));
    }

    let mut cfg_sec = Section::new(Line::new().push(Tone::Strong, "Configuration"));
    if config.ok {
        cfg_sec = cfg_sec.with(Prose::new(
            "Configuration check passed with zero diagnostics.",
        ));
    } else {
        for d in &config.diagnostics {
            cfg_sec = cfg_sec.with(
                Problem::new(Severity::Error, format!("[{}] {}", d.rule, d.message))
                    .fix(Fix::said(&d.fix)),
            );
        }
    }
    doc.with(cfg_sec)
}
