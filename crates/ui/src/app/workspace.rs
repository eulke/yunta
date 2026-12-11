//! Workspace destinations (`Today`, `Work`, `Health`, `Knowledge`, `Settings`)
//! and the `WorkflowEditor` screen handlers and views.

use surco_core::components::{Legend, Prose};
use surco_core::{Doc, Leaving, Region, Screen, Step, Stroke};
use yunta_domain::edit::WorkflowEdit;
use yunta_protocol::methods::ConfigSaveParams;
use yunta_protocol::views::ExpectedRevision;

use super::{ScreenId, YuntaApp};
use crate::editor::WorkflowEditorState;
use crate::intent::Effect;
use crate::workspace_views::{
    render_health_doc, render_knowledge_doc, render_settings_doc, render_today_doc,
    render_work_doc, SettingsScope,
};

impl YuntaApp {
    pub(super) fn handle_workspace_nav_key(&mut self, stroke: Stroke) -> Step<Effect> {
        match stroke {
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Decline => {
                self.screen = ScreenId::Runs;
                Step::handled()
            }
            Stroke::Char('1') => {
                self.navigate_to_route("/today");
                Step::handled()
            }
            Stroke::Char('2') => {
                self.navigate_to_route("/work");
                Step::handled()
            }
            Stroke::Char('3') => {
                self.navigate_to_route("/health");
                Step::handled().with_effect(Effect::GetPolicyStatus)
            }
            Stroke::Char('4') => {
                self.navigate_to_route("/knowledge");
                Step::handled().with_effect(Effect::ListKnowledgeSources)
            }
            Stroke::Char(',') => {
                self.navigate_to_route("/settings");
                Step::handled()
                    .with_effect(Effect::GetPolicyStatus)
                    .with_effect(Effect::GetConfig {
                        scope: Some("project".into()),
                    })
                    .with_effect(Effect::GetConfig {
                        scope: Some("person".into()),
                    })
            }
            Stroke::Char('e') => self.open_workflow_editor(),
            Stroke::Enter => {
                if self.plan_review.is_some() {
                    self.screen = ScreenId::PlanReview;
                } else {
                    self.screen = ScreenId::Runs;
                }
                Step::handled()
            }
            _ => Step::ignored(),
        }
    }

    pub(super) fn handle_settings_key(&mut self, stroke: Stroke) -> Step<Effect> {
        if self.settings_editing {
            return match stroke {
                Stroke::Decline => {
                    self.settings_editing = false;
                    self.settings_edit_line.clear();
                    Step::handled()
                }
                Stroke::Backspace => {
                    self.settings_edit_line.pop();
                    Step::handled()
                }
                Stroke::Char(c) => {
                    self.settings_edit_line.push(c);
                    Step::handled()
                }
                Stroke::Enter => {
                    let line = std::mem::take(&mut self.settings_edit_line);
                    self.settings_editing = false;
                    if !line.trim().is_empty() {
                        let target = match self.settings_scope {
                            SettingsScope::Person => &mut self.person_config_source,
                            _ => &mut self.project_config_source,
                        };
                        if !target.is_empty() && !target.ends_with('\n') {
                            target.push('\n');
                        }
                        target.push_str(&line);
                        target.push('\n');
                    }
                    Step::handled()
                }
                _ => Step::ignored(),
            };
        }

        match stroke {
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Decline => {
                self.navigate_to_route("/today");
                Step::handled()
            }
            Stroke::Tab => {
                self.settings_scope = self.settings_scope.next();
                match self.settings_scope {
                    SettingsScope::Project if !self.project_config_loaded => Step::handled()
                        .with_effect(Effect::GetConfig {
                            scope: Some("project".into()),
                        }),
                    SettingsScope::Person if !self.person_config_loaded => Step::handled()
                        .with_effect(Effect::GetConfig {
                            scope: Some("person".into()),
                        }),
                    SettingsScope::Organization => {
                        Step::handled().with_effect(Effect::GetPolicyStatus)
                    }
                    _ => Step::handled(),
                }
            }
            Stroke::Char('i') => match self.settings_scope {
                SettingsScope::Project => {
                    if !self.project_config_loaded {
                        self.notice = Some("Loading project configuration before editing.".into());
                        return Step::handled().with_effect(Effect::GetConfig {
                            scope: Some("project".into()),
                        });
                    }
                    self.settings_editing = true;
                    self.settings_edit_line.clear();
                    Step::handled()
                }
                SettingsScope::Person => {
                    if !self.person_config_loaded {
                        self.notice = Some("Loading person configuration before editing.".into());
                        return Step::handled().with_effect(Effect::GetConfig {
                            scope: Some("person".into()),
                        });
                    }
                    self.settings_editing = true;
                    self.settings_edit_line.clear();
                    Step::handled()
                }
                SettingsScope::Organization => Step::handled(),
            },
            Stroke::Char('w') => match self.settings_scope {
                SettingsScope::Project => {
                    if !self.project_config_loaded {
                        self.notice = Some("Loading project configuration before saving.".into());
                        return Step::handled().with_effect(Effect::GetConfig {
                            scope: Some("project".into()),
                        });
                    }
                    let expected = match &self.project_config_revision {
                        Some(sha256) => ExpectedRevision::Revision {
                            sha256: sha256.clone(),
                        },
                        None => ExpectedRevision::Absent,
                    };
                    let source = if self.project_config_source.trim().is_empty()
                        && self.project_config_revision.is_none()
                    {
                        "version: 1\n".to_string()
                    } else {
                        self.project_config_source.clone()
                    };
                    Step::handled().with_effect(Effect::SaveConfig(ConfigSaveParams {
                        scope: "project".into(),
                        source,
                        expected,
                    }))
                }
                SettingsScope::Person => {
                    if !self.person_config_loaded {
                        self.notice = Some("Loading person configuration before saving.".into());
                        return Step::handled().with_effect(Effect::GetConfig {
                            scope: Some("person".into()),
                        });
                    }
                    let expected = match &self.person_config_revision {
                        Some(sha256) => ExpectedRevision::Revision {
                            sha256: sha256.clone(),
                        },
                        None => ExpectedRevision::Absent,
                    };
                    let source = if self.person_config_source.trim().is_empty()
                        && self.person_config_revision.is_none()
                    {
                        "version: 1\n".to_string()
                    } else {
                        self.person_config_source.clone()
                    };
                    Step::handled().with_effect(Effect::SaveConfig(ConfigSaveParams {
                        scope: "person".into(),
                        source,
                        expected,
                    }))
                }
                SettingsScope::Organization => Step::handled(),
            },
            Stroke::Char('r') => {
                let scope_eff = match self.settings_scope {
                    SettingsScope::Person => Effect::GetConfig {
                        scope: Some("person".into()),
                    },
                    SettingsScope::Project => Effect::GetConfig {
                        scope: Some("project".into()),
                    },
                    SettingsScope::Organization => Effect::GetPolicyStatus,
                };
                Step::handled()
                    .with_effect(Effect::GetPolicyStatus)
                    .with_effect(scope_eff)
            }
            _ => Step::ignored(),
        }
    }

    pub(super) fn open_workflow_editor(&mut self) -> Step<Effect> {
        if self.workflow_editor.is_none() {
            if let Some(detail) = self.workflow_details.values().next().cloned() {
                self.workflow_editor = Some(WorkflowEditorState::open(detail));
            } else {
                self.workflow_editor = Some(WorkflowEditorState::from_source(
                    "draft",
                    "version: 1\ndescription: Draft workflow\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step-1:\n    kind: command\n    run: test\n",
                ));
            }
        }
        self.screen = ScreenId::WorkflowEditor;
        self.current_route = "/editor".to_string();
        Step::handled()
    }

    pub(super) fn handle_editor_key(&mut self, stroke: Stroke) -> Step<Effect> {
        match stroke {
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Decline => {
                self.screen = ScreenId::Runs;
                Step::handled()
            }
            Stroke::Tab | Stroke::Down => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.select_next_node();
                }
                Step::handled()
            }
            Stroke::Up => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.select_prev_node();
                }
                Step::handled()
            }
            Stroke::Char('a') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    let next_num = ed.node_ids.len() + 1;
                    let edit = WorkflowEdit::AddNode {
                        id: format!("step-{next_num}"),
                        kind: "command".into(),
                        detail: "test".into(),
                    };
                    if let Err(err) = ed.apply(&edit) {
                        self.notice = Some(err.to_string());
                    }
                }
                Step::handled()
            }
            Stroke::Char('c') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    if ed.node_ids.len() >= 2 {
                        let from = ed
                            .node_ids
                            .get(ed.selected_node)
                            .cloned()
                            .unwrap_or_default();
                        let to = ed
                            .node_ids
                            .get((ed.selected_node + 1) % ed.node_ids.len())
                            .cloned()
                            .unwrap_or_default();
                        if from != to {
                            if let Err(err) = ed.apply(&WorkflowEdit::Connect { from, to }) {
                                self.notice = Some(err.to_string());
                            }
                        }
                    }
                }
                Step::handled()
            }
            Stroke::Char('p') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.cycle_save_place();
                }
                Step::handled()
            }
            Stroke::Char('w') => {
                if let Some(ed) = self.workflow_editor.as_ref() {
                    return Step::handled()
                        .with_effect(Effect::SaveWorkflow(ed.save_params(false)));
                }
                Step::handled()
            }
            Stroke::Char('W') => {
                if let Some(ed) = self.workflow_editor.as_ref() {
                    return Step::handled().with_effect(Effect::SaveWorkflow(ed.save_params(true)));
                }
                Step::handled()
            }
            _ => Step::ignored(),
        }
    }

    pub(super) fn build_today_screen(&self) -> Screen {
        let doc = render_today_doc(&self.runs);
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Today"])
            .legend(
                Legend::new()
                    .key(Stroke::Enter, "open")
                    .key(Stroke::Char('2'), "work")
                    .key(Stroke::Char('3'), "health")
                    .key(Stroke::Char('4'), "knowledge")
                    .key(Stroke::Char(','), "settings")
                    .key(Stroke::Char('e'), "editor")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
    }

    pub(super) fn build_work_screen(&self) -> Screen {
        let doc = render_work_doc(&self.runs, &self.work_filter);
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Work"])
            .legend(
                Legend::new()
                    .key(Stroke::Char('1'), "today")
                    .key(Stroke::Char('3'), "health")
                    .key(Stroke::Char('4'), "knowledge")
                    .key(Stroke::Char(','), "settings")
                    .key(Stroke::Char('e'), "editor")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
    }

    pub(super) fn build_health_screen(&self) -> Screen {
        let doc = render_health_doc(self.policy_status.as_ref(), &self.runs);
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Health"])
            .legend(
                Legend::new()
                    .key(Stroke::Char('1'), "today")
                    .key(Stroke::Char('2'), "work")
                    .key(Stroke::Char('4'), "knowledge")
                    .key(Stroke::Char(','), "settings")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
    }

    pub(super) fn build_knowledge_screen(&self) -> Screen {
        let doc = render_knowledge_doc(self.policy_status.as_ref(), &self.knowledge_sources);
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Knowledge"])
            .legend(
                Legend::new()
                    .key(Stroke::Char('1'), "today")
                    .key(Stroke::Char('2'), "work")
                    .key(Stroke::Char('3'), "health")
                    .key(Stroke::Char(','), "settings")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
    }

    pub(super) fn build_settings_screen(&self) -> Screen {
        let (source, revision, loaded) = match self.settings_scope {
            SettingsScope::Person => (
                self.person_config_source.as_str(),
                self.person_config_revision.as_deref(),
                self.person_config_loaded,
            ),
            _ => (
                self.project_config_source.as_str(),
                self.project_config_revision.as_deref(),
                self.project_config_loaded,
            ),
        };
        let editing_line = self
            .settings_editing
            .then_some(self.settings_edit_line.as_str());
        let doc = render_settings_doc(
            self.settings_scope,
            source,
            revision,
            loaded,
            editing_line,
            self.policy_status.as_ref(),
        );
        let legend = if self.settings_editing {
            Legend::new()
                .key(Stroke::Enter, "apply")
                .key(Stroke::Decline, "cancel")
        } else {
            Legend::new()
                .key(Stroke::Tab, "scope")
                .key(Stroke::Char('i'), "edit")
                .key(Stroke::Char('w'), "save")
                .key(Stroke::Char('r'), "refresh")
                .key(Stroke::Decline, "back")
                .key(Stroke::Char('q'), "quit")
        };
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Settings", self.settings_scope.label()])
            .legend(legend);
        self.decorate_screen(screen)
    }

    pub(super) fn build_workflow_editor_screen(&self) -> Screen {
        let doc = match &self.workflow_editor {
            Some(ed) => ed.render_doc(),
            None => Doc::new().with(Prose::new("No workflow loaded in editor.")),
        };
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Workflows", "Editor"])
            .legend(
                Legend::new()
                    .key(Stroke::Tab, "node")
                    .key(Stroke::Char('a'), "add")
                    .key(Stroke::Char('c'), "connect")
                    .key(Stroke::Char('p'), "place")
                    .key(Stroke::Char('w'), "save")
                    .key(Stroke::Decline, "back")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
    }
}
