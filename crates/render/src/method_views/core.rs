//! Core protocol method renderers: projects, workflows, runs, events,
//! decisions, providers, configuration, and combined doctor reports.

use serde_json::Value;
use surco_core::{Block, Document, IconKind, KeyValueRow, RichText, TableRow};
use surco_tokens::Tone;
use yunta_domain::breakdown::counted;
use yunta_domain::config::{provider_name, AgentProfile, Config};
use yunta_domain::event::Event;
use yunta_domain::mark::{Mark, Marked};
use yunta_domain::model::{effort_name, Model, ModelRule, ProviderModels};
use yunta_domain::relay::conversations;
use yunta_protocol::methods::{
    readiness_verdict, DecisionResolveResult, RunDeleteResult, RunGrantResult, RunPruneResult,
    RunResumeResult, RunStartResult, WorkflowSaveResult,
};
use yunta_protocol::views::{
    ConfigSourceView, DaemonStatusView, DecisionSummaryView, MigrationPlanView, ModelListSource,
    NodeRouteView, ProjectInitView, ProjectView, ProviderModelsView, ProviderStatusView, RunView,
    WorkflowCheckView,
};

use super::labels::{ask_policy_label, read_mode_label, workflow_place_label};
use super::render_generic_value;
use crate::blocks::{
    cell_plain, cell_strong, cell_toned, code_block, col_left, col_right, headline_doc, kv,
    kv_block, kv_code, note, problem_callout, prose, ribbon_doc, section, section_toned,
    table_block, titled_doc,
};
use crate::mark::{step_word, tone_of};
use crate::plan::{applied_lines, goes_on_lines};
use crate::run_window::record::step_says;
use crate::usage::limit_says;
use crate::views::{
    by_family, daemon_notice_blocks, daemon_status_rows, decision_kind_label, decision_stands,
    default_model_name, notes_after, render_run_status, visits_cell,
};

/// Renders registered projects (`yunta project list`).
#[must_use]
pub fn render_project_list(items: &[String]) -> Document {
    if items.is_empty() {
        return titled_doc("Projects").with(prose("No projects registered."));
    }
    let rows = items
        .iter()
        .map(|item| {
            let (name, path) = item.split_once('=').unwrap_or((item.as_str(), ""));
            TableRow::new(vec![cell_strong(name), cell_plain(path)])
        })
        .collect();
    titled_doc("Projects").with(table_block(
        vec![col_left("Project"), col_left("Path")],
        rows,
    ))
}

/// Newest branches `yunta project show` names: enough to recognize what is in progress on one
/// line; the rest are counted.
const PROJECT_BRANCHES_SHOWN: usize = 5;

/// Renders `project.get` (`yunta project show`): the project and what a run can start from.
#[must_use]
pub fn render_project(project: &ProjectView) -> Document {
    let mut rows = Vec::new();
    if let Some(path) = &project.path {
        rows.push(kv_code("path", path));
    }
    if !project.has_config {
        let how = RichText::plain("none yet, run ").push_code("yunta init");
        rows.push(KeyValueRow::new("config", how));
    }
    rows.push(kv_code("runs start from", &project.base));
    rows.push(match &project.checked_out {
        Some(branch) => kv_code("checked out", branch),
        None => kv("checked out", "no branch"),
    });
    if !project.branches.is_empty() {
        let shown: Vec<&str> = project
            .branches
            .iter()
            .map(String::as_str)
            .take(PROJECT_BRANCHES_SHOWN)
            .collect();
        let more = match project.branches.len() - shown.len() {
            0 => String::new(),
            hidden => format!(" and {hidden} more"),
        };
        rows.push(kv("branches", format!("{}{more}", shown.join(", "))));
    }
    rows.push(kv(
        "uncommitted files",
        project.uncommitted_files.to_string(),
    ));
    titled_doc(&project.name).with(kv_block(rows))
}

/// Renders `workflow.save` result (`yunta new`).
#[must_use]
pub fn render_workflow_save(res: &WorkflowSaveResult) -> Document {
    headline_doc(
        Tone::Success,
        Some(IconKind::Check),
        "Workflow saved",
        &res.name,
    )
    .with(kv_block(vec![
        kv_code("workflow", &res.name),
        kv("layer", workflow_place_label(&res.place)),
        kv_code("revision", &res.revision),
    ]))
}

/// Renders `run.grant` result (`yunta grant`): what the grant raised, in the words the engine
/// wrote for it.
#[must_use]
pub fn render_run_grant(res: &RunGrantResult) -> Document {
    headline_doc(
        Tone::Success,
        Some(IconKind::Check),
        "Limit raised",
        res.run.id.short_id(),
    )
    .with(prose(&res.granted))
}

/// Renders `decision.resolve` result (`yunta decide`): the run, and what the answer applied.
#[must_use]
pub fn render_decision_resolve(res: &DecisionResolveResult) -> Document {
    run_with_lines(&res.run, applied_lines(res))
}

/// Renders `run.start` result (`yunta run`): the run, and what its start warns about.
#[must_use]
pub fn render_run_start(res: &RunStartResult) -> Document {
    run_with_lines(&res.run, goes_on_lines(None, &res.warnings))
}

/// Renders `run.resume` result (`yunta resume`): the run, and what it goes on with.
#[must_use]
pub fn render_run_resume(res: &RunResumeResult) -> Document {
    run_with_lines(&res.run, goes_on_lines(res.model.as_ref(), &res.warnings))
}

/// `run` with `lines` right under its header and before its details.
fn run_with_lines(run: &RunView, lines: Vec<String>) -> Document {
    let mut doc = render_run_status(run);
    let lines = lines.into_iter().map(prose);
    let header = doc
        .blocks
        .iter()
        .take_while(|block| matches!(block, Block::BadgeRow { .. }))
        .count();
    doc.blocks.splice(header..header, lines);
    doc
}

/// Renders `run.delete` result (`yunta delete`).
#[must_use]
pub fn render_run_delete(res: &RunDeleteResult) -> Document {
    let mut rows = vec![
        kv_code("run", res.run_id.as_str()),
        kv("worktrees removed", res.removed_trees.len().to_string()),
        kv("blobs removed", res.removed_blobs.to_string()),
        kv("reclaimed bytes", res.reclaimed_bytes.to_string()),
    ];
    if let Some(ref branch) = res.removed_branch {
        rows.push(kv_code("branch removed", branch));
    }
    headline_doc(
        Tone::Success,
        Some(IconKind::Check),
        "Run deleted",
        res.run_id.short_id(),
    )
    .with(kv_block(rows))
}

/// Renders `run.prune` result (`yunta prune`).
#[must_use]
pub fn render_run_prune(res: &RunPruneResult) -> Document {
    let heading = if res.dry_run {
        "Prune preview (dry run)"
    } else {
        "Runs pruned"
    };
    let summary = counted(res.deleted_runs.len(), "run", "runs");
    let mut doc =
        headline_doc(Tone::Success, Some(IconKind::Check), heading, summary).with(kv_block(vec![
            kv("runs", res.deleted_runs.len().to_string()),
            kv("worktrees", res.removed_trees.len().to_string()),
            kv("branches", res.removed_branches.len().to_string()),
            kv("blobs", res.removed_blobs.to_string()),
            kv("reclaimed bytes", res.reclaimed_bytes.to_string()),
        ]));
    if !res.deleted_runs.is_empty() {
        let items = res
            .deleted_runs
            .iter()
            .map(|rid| note(format!("{} ({})", rid.short_id(), rid.as_str())))
            .collect();
        doc = doc.with(section("Runs", items));
    }
    doc
}

/// Renders `document.shape` (`yunta schema`).
#[must_use]
pub fn render_document_shape(val: &Value) -> Document {
    let doc = titled_doc("Document schemas");
    if let Some(obj) = val.as_object() {
        if obj.contains_key("$schema")
            || obj.contains_key("properties")
            || obj.contains_key("title")
        {
            let title = obj
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Document");
            let mut rows = vec![kv("title", title)];
            if let Some(desc) = obj.get("description").and_then(Value::as_str) {
                rows.push(kv("description", desc));
            }
            if let Some(props) = obj.get("properties").and_then(Value::as_object) {
                let keys: Vec<&str> = props.keys().map(String::as_str).collect();
                rows.push(kv("fields", keys.join(", ")));
            }
            if let Some(req) = obj.get("required").and_then(Value::as_array) {
                let names: Vec<&str> = req.iter().filter_map(Value::as_str).collect();
                if !names.is_empty() {
                    rows.push(kv("required", names.join(", ")));
                }
            }
            return doc.with(kv_block(rows));
        }
        let rows = obj
            .iter()
            .map(|(name, schema)| {
                let title = schema
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(name.as_str());
                let prop_count = schema
                    .get("properties")
                    .and_then(Value::as_object)
                    .map_or(0, serde_json::Map::len);
                TableRow::new(vec![
                    cell_strong(name),
                    cell_plain(prop_count.to_string()),
                    cell_plain(title),
                ])
            })
            .collect();
        return doc.with(table_block(
            vec![col_left("Document"), col_right("Fields"), col_left("Title")],
            rows,
        ));
    }
    doc.with(prose("No document schemas available."))
}

/// Milliseconds per second for UTC timestamp conversion.
const MILLIS_PER_SECOND: i64 = 1_000;

/// Seconds per civil day for UTC timestamp conversion.
const SECONDS_PER_DAY: i64 = 86_400;

/// Seconds per hour for UTC timestamp conversion.
const SECONDS_PER_HOUR: i64 = 3_600;

/// Seconds per minute for UTC timestamp conversion.
const SECONDS_PER_MINUTE: i64 = 60;

/// Days between 0000-03-01 and the Unix epoch 1970-01-01 (Howard Hinnant's civil calendar offset).
const HINNANT_EPOCH_SHIFT_DAYS: i64 = 719_468;

/// Number of days in one 400-year proleptic Gregorian era.
const DAYS_PER_400_YEAR_ERA: i64 = 146_097;

/// Formats a Unix epoch timestamp in milliseconds into a human-readable UTC RFC 3339 timestamp.
#[must_use]
pub fn format_utc_timestamp_ms(ms: i64) -> String {
    let secs = ms.div_euclid(MILLIS_PER_SECOND);
    let millis = ms.rem_euclid(MILLIS_PER_SECOND);
    let days = secs.div_euclid(SECONDS_PER_DAY);
    let sod = secs.rem_euclid(SECONDS_PER_DAY);
    let hour = sod / SECONDS_PER_HOUR;
    let minute = (sod % SECONDS_PER_HOUR) / SECONDS_PER_MINUTE;
    let second = sod % SECONDS_PER_MINUTE;

    let z = days + HINNANT_EPOCH_SHIFT_DAYS;
    let era = z.div_euclid(DAYS_PER_400_YEAR_ERA);
    let doe = z - era * DAYS_PER_400_YEAR_ERA;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }

    if millis == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    }
}

/// Renders raw run event log rows (`yunta events <run>`).
#[must_use]
pub fn render_run_events(events: &[Event]) -> Document {
    if events.is_empty() {
        return titled_doc("Run events").with(prose("No events recorded."));
    }
    let rows = events
        .iter()
        .map(|ev| {
            TableRow::new(vec![
                cell_plain(ev.seq.get().to_string()),
                cell_strong(ev.body.kind_name()),
                cell_plain(ev.actor.id.as_str()),
                cell_toned(Tone::Muted, format_utc_timestamp_ms(ev.at.as_millis())),
            ])
        })
        .collect();
    titled_doc("Run events").with(table_block(
        vec![
            col_right("Seq"),
            col_left("Event"),
            col_left("Actor"),
            col_left("At"),
        ],
        rows,
    ))
}

/// Renders a focused single-node inspection view (`yunta status <run> --node <node>`).
#[must_use]
pub fn render_run_node_status(run: &RunView, node: &NodeRouteView) -> Document {
    let mark = node.standing.mark();
    let mut doc = ribbon_doc(
        format!(
            "run {} ({}) / {}",
            run.id.short_id(),
            run.workflow,
            node.path.as_str()
        ),
        step_word(run, &node.path, node.standing),
        tone_of(mark),
        counted(node.visits as usize, "visit", "visits"),
    );

    let mut rows = vec![
        kv_code("id", run.id.as_str()),
        kv_code("node", node.path.as_str()),
        kv("kind", &node.kind),
        kv("state", step_says(run, node)),
        kv("in walk", if node.in_walk { "yes" } else { "no" }),
        kv("visits", visits_cell(node)),
    ];
    if let Some(decision) = &node.parked_by {
        rows.push(kv_code("waits on", decision.as_str()));
    }
    if let Some((_, wait)) = run
        .pull_request_waits()
        .find(|(path, _)| *path == &node.path)
    {
        rows.push(kv("progress", wait));
    }
    rows.extend(node.seats.iter().map(|seat| {
        let picked = if seat.picked {
            ", picked for this run"
        } else {
            ""
        };
        kv(seat.role.as_str(), format!("{}{picked}", seat.model))
    }));
    doc = doc.with(kv_block(rows));

    let mut conversations = conversations(&run.sessions);
    conversations.retain(|conversation| conversation.first().node == node.path);
    if !conversations.is_empty() {
        let srows = conversations
            .iter()
            .map(|conversation| {
                let last = conversation.last();
                let agent_profiles = conversation.each_once(|s| s.agent_profile.as_str());
                let providers = conversation.each_once(|s| s.provider.as_str());
                TableRow::new(vec![
                    cell_strong(last.id.as_str()),
                    cell_plain(agent_profiles.join(", ")),
                    cell_plain(providers.join(", ")),
                    cell_plain(conversation.figure().to_string()),
                    cell_plain(last.standing.word()),
                ])
            })
            .collect();
        let table = table_block(
            vec![
                col_left("Session"),
                col_left("Agent profile"),
                col_left("Provider"),
                col_left("Model"),
                col_left("State"),
            ],
            srows,
        );
        doc = doc.with(section("Sessions", vec![table]));
    }

    let decisions: Vec<_> = run
        .decisions
        .iter()
        .filter(|d| d.node == node.path)
        .collect();
    if !decisions.is_empty() {
        let items = decisions
            .into_iter()
            .map(|d| {
                let kind = decision_kind_label(d.kind);
                let notes = notes_after(d);
                note(format!("{} ({kind}, {}{notes})", d.id, decision_stands(d)))
            })
            .collect();
        doc = doc.with(section_toned(Tone::Warning, "Decisions", items));
    }

    doc
}

/// Renders open or closed decisions for a run (`decision.list`).
#[must_use]
pub fn render_decision_list(items: &[DecisionSummaryView]) -> Document {
    if items.is_empty() {
        return titled_doc("Decisions").with(prose("No decisions recorded."));
    }
    let rows = items
        .iter()
        .map(|d| {
            let mark = if d.open { d.kind.mark() } else { Mark::Done };
            TableRow::new(vec![
                cell_strong(d.id.as_str()),
                cell_plain(decision_kind_label(d.kind)),
                cell_plain(d.node.as_str()),
                cell_toned(tone_of(mark), decision_stands(d)),
                cell_plain(d.note_count.to_string()),
            ])
        })
        .collect();
    titled_doc("Decisions").with(table_block(
        vec![
            col_left("Decision"),
            col_left("Kind"),
            col_left("Node"),
            col_left("State"),
            col_right("Notes"),
        ],
        rows,
    ))
}

/// Renders the result of `project.init` (`yunta init` and `yunta init --dry-run`).
#[must_use]
pub fn render_project_init(view: &ProjectInitView) -> Document {
    let (title, state, tone) = if view.dry_run {
        ("Project init preview", "dry-run", Tone::Muted)
    } else if view.wrote_config {
        ("Project initialized", "ready", Tone::Success)
    } else {
        ("Project initialized", "kept", Tone::Success)
    };
    let mut rows = vec![
        kv_code("project", &view.project_root),
        kv("primary provider", &view.primary_provider),
    ];
    if let Some(sec) = &view.secondary_provider {
        rows.push(kv("secondary provider", sec));
    }
    rows.push(kv(
        "detected providers",
        if view.detected_providers.is_empty() {
            "none found on PATH".to_string()
        } else {
            view.detected_providers.join(", ")
        },
    ));
    rows.push(kv_code("test command", &view.test_command));
    if let Some(pack) = &view.starter_pack {
        rows.push(kv("starter pack", pack));
    }
    if !view.read_allow.is_empty() {
        rows.push(kv("read allow", view.read_allow.join(", ")));
    }
    rows.push(kv(
        "wrote config",
        if view.wrote_config { "yes" } else { "no" },
    ));

    let mut doc = headline_doc(tone, Some(IconKind::Check), title, state).with(kv_block(rows));
    if let Some(detail) = &view.detail {
        doc = doc.with(note(detail));
    }
    if !view.config_yaml.trim().is_empty() {
        let heading = if view.dry_run {
            "Proposed .yunta/config.yaml"
        } else {
            ".yunta/config.yaml"
        };
        doc = doc.with(section(
            heading,
            vec![code_block(
                ".yunta/config.yaml",
                Some("yaml".to_string()),
                &view.config_yaml,
            )],
        ));
    }
    doc
}

/// Renders the models each provider offers (`yunta provider models`), by family, the newest of
/// each first, with what a person writes to pick one: a family, an ID, a level.
#[must_use]
pub fn render_provider_models(lists: &[ProviderModelsView]) -> Document {
    if lists.is_empty() {
        return titled_doc("Provider models").with(prose("No providers configured."));
    }
    lists
        .iter()
        .fold(titled_doc("Provider models"), |doc, list| {
            doc.with(section(&list.provider_name, provider_models_blocks(list)))
        })
}

fn provider_models_blocks(list: &ProviderModelsView) -> Vec<Block> {
    let default = default_model_name(list).unwrap_or_else(|| "not reported".to_owned());
    let mut facts = vec![
        kv_code("provider", list.provider.as_str()),
        kv("default", default),
    ];
    let families = by_family(&list.models);
    if !families.is_empty() {
        let words: Vec<_> = families.iter().map(|(each, _)| each.id.as_str()).collect();
        facts.push(kv("families", words.join(", ")));
    }
    if let Some(at) = list.checked_at {
        let from = match list.source {
            ModelListSource::Observed => ", from the sessions that ran",
            ModelListSource::Live | ModelListSource::Unavailable => "",
        };
        let at = format_utc_timestamp_ms(at.as_millis());
        facts.push(kv("checked", format!("{at}{from}")));
    }
    if let Some(at) = list.out_of_quota_at {
        facts.push(kv(
            "ran out of quota",
            format_utc_timestamp_ms(at.as_millis()),
        ));
    }
    let mut blocks = vec![kv_block(facts)];
    let row = |(at, model): (usize, &&Model)| {
        let efforts = match model.efforts.as_deref() {
            None => "unknown".to_owned(),
            Some([]) => "none".to_owned(),
            Some(levels) => levels.join(", "),
        };
        let name = if list.refused.contains(&model.id) {
            format!("{} (not allowed)", model.name)
        } else {
            model.name.clone()
        };
        let newest = at == 0;
        TableRow::new(vec![
            if newest {
                cell_strong(name)
            } else {
                cell_plain(name)
            },
            cell_plain(&model.id),
            cell_plain(efforts),
        ])
    };
    let rows: Vec<TableRow> = families
        .iter()
        .flat_map(|(_, versions)| versions.iter().enumerate().map(row))
        .collect();
    if !rows.is_empty() {
        blocks.push(table_block(
            vec![col_left("Model"), col_left("ID"), col_left("Effort")],
            rows,
        ));
    }
    if let Some(words) = &list.note {
        blocks.push(note(words));
    } else if list.models.is_empty() {
        blocks.push(note("No list of its models."));
    }
    blocks
}

/// What the configuration of an agent profile says about its model, in words. The document has no list
/// beside it, so it says the rule and never which version that is.
fn rule_in_words(agent_profile: &AgentProfile, cfg: &Config) -> String {
    let cli = agent_profile.known_cli(cfg);
    let unlisted = ProviderModels {
        cli,
        ..ProviderModels::default()
    };
    ModelRule::read(agent_profile.model.as_deref(), &unlisted)
        .label(&provider_name(&agent_profile.provider, cli))
}

/// Renders resolved configuration (`yunta config show`) or raw scoped source (`yunta config show --scope ...`).
#[must_use]
pub fn render_config_value(val: &Value) -> Document {
    if let Ok(src) = serde_json::from_value::<ConfigSourceView>(val.clone()) {
        let mut rows = vec![kv("scope", &src.scope)];
        if let Some(ref rev) = src.revision {
            rows.push(kv_code("revision", rev));
        }
        let mut doc = titled_doc(format!("Configuration ({})", src.scope)).with(kv_block(rows));
        if src.source.trim().is_empty() {
            doc = doc.with(prose("No configuration file written for this scope yet."));
        } else {
            doc = doc.with(section(
                "YAML source",
                vec![code_block(
                    format!("{}.yaml", src.scope),
                    Some("yaml".to_string()),
                    &src.source,
                )],
            ));
        }
        return doc;
    }
    let Ok(cfg) = serde_json::from_value::<Config>(val.clone()) else {
        return render_generic_value("Configuration", val);
    };
    let mut doc = titled_doc("Configuration").with(kv_block(vec![
        kv("base", &cfg.run.project_base),
        kv("ask", ask_policy_label(cfg.run.default_ask)),
        kv("loads", cfg.run.default_loads.as_str()),
        kv("read mode", read_mode_label(cfg.host.read.mode)),
        kv("each run", limit_says(&cfg.run.limits.run)),
        kv("each session", limit_says(&cfg.run.limits.session)),
        kv("parallel runs", cfg.run.limits.parallel_runs.to_string()),
        kv(
            "parallel sessions",
            cfg.run.limits.parallel_sessions.to_string(),
        ),
    ]));

    if !cfg.run.agent_profiles.is_empty() {
        let rows = cfg
            .run
            .agent_profiles
            .iter()
            .map(|(name, agent_profile)| {
                TableRow::new(vec![
                    cell_strong(name.as_str()),
                    cell_plain(agent_profile.provider.as_str()),
                    cell_plain(rule_in_words(agent_profile, &cfg)),
                    cell_toned(
                        Tone::Muted,
                        (agent_profile.effort.as_deref())
                            .map_or_else(|| "Model default".to_owned(), effort_name),
                    ),
                ])
            })
            .collect();
        doc = doc.with(section(
            "Agent profiles",
            vec![table_block(
                vec![
                    col_left("Agent profile"),
                    col_left("Provider"),
                    col_left("Model"),
                    col_left("Effort"),
                ],
                rows,
            )],
        ));
    }

    if !cfg.run.assignments.is_empty() {
        let rows = cfg
            .run
            .assignments
            .iter()
            .map(|(role, assignment)| {
                let mut description = format!(
                    "{} · {} assignment",
                    assignment.agent_profile,
                    assignment.source.adjective()
                );
                if let Some(problem) = &assignment.problem {
                    description.push_str(" · ");
                    description.push_str(problem);
                }
                kv(role.as_str(), description)
            })
            .collect();
        doc = doc.with(section(
            crate::role_assignments::SECTION,
            vec![kv_block(rows)],
        ));
    }

    if !cfg.run.commands.is_empty() {
        let rows = cfg
            .run
            .commands
            .iter()
            .map(|(name, spec)| {
                TableRow::new(vec![cell_strong(name.as_str()), cell_plain(&spec.cmd)])
            })
            .collect();
        doc = doc.with(section(
            "Commands",
            vec![table_block(
                vec![col_left("Command"), col_left("Shell")],
                rows,
            )],
        ));
    }

    if !cfg.run.network_hosts.is_empty() {
        doc = doc.with(kv_block(vec![kv(
            "network hosts",
            cfg.run.network_hosts.join(", "),
        )]));
    }

    doc
}

/// Renders the combined `yunta doctor` report covering daemon status,
/// migrations, provider availability, and configuration checks.
#[must_use]
pub fn render_doctor_report(
    daemon: &DaemonStatusView,
    plan: Option<&MigrationPlanView>,
    providers: &[ProviderStatusView],
    config: &WorkflowCheckView,
) -> Document {
    let available = providers.iter().filter(|p| p.available).count();
    let sandbox_available = daemon.sandbox_backend != "unavailable";
    let ready = config.ok
        && sandbox_available
        && available > 0
        && daemon.maintenance_reason.is_none()
        && daemon.trust.missing.is_none();
    let (tone, icon, state) = if ready {
        (Tone::Success, Some(IconKind::Check), "ready")
    } else {
        (Tone::Danger, Some(IconKind::Danger), "attention")
    };

    let mut daemon_blocks = vec![kv_block(daemon_status_rows(daemon))];
    if !sandbox_available {
        daemon_blocks.push(problem_callout(
            "OS confinement sandbox backend is unavailable on this host.",
            Some("install bubblewrap (`bwrap`) on Linux or verify Seatbelt/AppContainer support"),
        ));
    }
    daemon_blocks.extend(daemon_notice_blocks(daemon));
    let mut doc =
        headline_doc(tone, icon, "Doctor check", state).with(section("Daemon", daemon_blocks));

    let mig_blocks = match plan {
        Some(p) if !p.items.is_empty() => p
            .items
            .iter()
            .map(|item| {
                if item.id == "config.project.auto_models" {
                    return prose(format!("Warning: {}", item.summary));
                }
                note(format!(
                    "[{}] {} (run `yunta migrate --apply --include-advisory`)",
                    item.id, item.summary
                ))
            })
            .collect(),
        Some(p) => vec![prose(format!(
            "Schema v{} and projection v{} are up to date with no pending migrations.",
            p.schema_version, p.projection_version
        ))],
        None => vec![prose("Migration inspection unavailable.")],
    };
    doc = doc.with(section("Migrations", mig_blocks));

    let provider_title = format!("Providers ({available}/{} available)", providers.len());
    let mut provider_blocks = if providers.is_empty() {
        vec![prose("No providers configured.")]
    } else {
        provider_verdict_blocks(providers)
    };
    if available == 0 {
        provider_blocks.push(problem_callout(
            "No supported AI provider CLI (`claude`, `codex`, `agy`) was found on PATH.",
            Some("install a supported provider CLI and ensure it is available on PATH"),
        ));
    }
    doc = doc.with(section(provider_title, provider_blocks));

    let cfg_blocks = if config.ok {
        vec![prose("Configuration check passed with zero diagnostics.")]
    } else {
        config
            .diagnostics
            .iter()
            .map(|d| problem_callout(format!("[{}] {}", d.rule, d.message), Some(&d.fix)))
            .collect()
    };
    doc.with(section("Configuration", cfg_blocks))
}

/// One line per provider: its verdict and its first problem, from the issues the launch value
/// names, then where the whole proof is.
fn provider_verdict_blocks(providers: &[ProviderStatusView]) -> Vec<Block> {
    let rows = providers
        .iter()
        .map(|provider| {
            let verdict = readiness_verdict(provider.issues.len());
            match provider.issues.first() {
                None => kv(&provider.id, verdict),
                Some(first) => KeyValueRow::new(
                    &provider.id,
                    RichText::toned(Tone::Danger, format!("{verdict} {}", first.message)),
                ),
            }
        })
        .collect();
    vec![
        kv_block(rows),
        note("`yunta provider probe <id>` shows how a provider would launch on this machine and proves each step."),
    ]
}

/// Renders the `yunta doctor` report when the local daemon is operating in Maintenance Mode,
/// showing daemon diagnostics alongside the pending migration plan without querying providers.
#[must_use]
pub fn render_doctor_maintenance_report(
    daemon: &DaemonStatusView,
    plan: &MigrationPlanView,
) -> Document {
    let mut doc = headline_doc(
        Tone::Danger,
        Some(IconKind::Danger),
        "Doctor check",
        "maintenance",
    )
    .with(section(
        "Daemon",
        vec![kv_block(daemon_status_rows(daemon))],
    ));

    let mut mig_blocks = Vec::new();
    if let Some(reason) = &daemon.maintenance_reason {
        mig_blocks.push(problem_callout(
            reason,
            Some("run `yunta migrate --apply` to repair and resume normal operation"),
        ));
    }
    for item in &plan.items {
        mig_blocks.push(problem_callout(
            format!("[{}] {}", item.id, item.summary),
            Some(&item.preview),
        ));
    }
    if mig_blocks.is_empty() {
        mig_blocks.push(prose(
            "Pending storage maintenance requires operator action.",
        ));
    }
    doc = doc.with(section("Pending migrations", mig_blocks));
    doc
}
