//! The registration selects an owner and that owner's defaults in one store read.
//! The same inputs feed previews, live reads and checks against a target commit.
//! A cache entry includes the owner even when two owners write identical settings.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use yunta_domain::config::{resolve_layers, ConfigLayer, ConfigScope};
use yunta_domain::id::SourceId;
use yunta_domain::settings::{ConfigEdit, ConfigForm, ProjectDefaults, SettingsOwner};
use yunta_protocol::error::ProtocolError;

use super::{
    parse_config_layer_raw, parse_config_layer_text, raw_bytes_for_project_read,
    read_config_layer_raw, read_project_config_layer_raw, read_trusted_host_layers,
    resolve_org_config_path, show_policy_in_config, ConfigLayerLoadState, ConfigLayerRawRead,
    Engine, LoadedConfigReport, ProjectForge,
};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ProjectSettings {
    registration: String,
    defaults: Result<ProjectDefaults, String>,
    pub(super) include_person: bool,
}

impl ProjectSettings {
    pub(super) fn read(engine: &Engine, allow_person: bool) -> Self {
        Self::read_for(engine, &engine.registration, allow_person)
    }

    pub(super) fn read_for(engine: &Engine, registration: &str, allow_person: bool) -> Self {
        let defaults = engine
            .store
            .project_defaults(registration, engine.is_remote_mode())
            .map_err(|err| err.to_string());
        let include_person = allow_person
            && defaults
                .as_ref()
                .is_ok_and(|d| matches!(d.owner, SettingsOwner::Personal {}));
        Self {
            registration: registration.to_owned(),
            defaults,
            include_person,
        }
    }

    pub(super) fn check_unchanged(&self, other: &Self) -> Result<(), ProtocolError> {
        if self.defaults.is_err() || self != other {
            return Err(ProtocolError::refused(
                "project_defaults_changed",
                "Project ownership or shared defaults changed during launch.",
            )
            .with_fix("Check the project settings and retry the start."));
        }
        Ok(())
    }

    fn parse(&self) -> (ConfigLayerLoadState, Option<ConfigLayer>) {
        let path = PathBuf::from("shared defaults");
        match &self.defaults {
            Ok(defaults) if defaults.source.is_empty() => (ConfigLayerLoadState::Absent, None),
            Ok(defaults) => parse_config_layer_text(&defaults.source, path, ConfigScope::Shared),
            Err(message) => (
                ConfigLayerLoadState::Invalid {
                    path,
                    rule: "project_defaults_unavailable".into(),
                    message: format!("Cannot read the project's shared settings: {message}"),
                    fix: Some("Repair the project directory or shared defaults and retry.".into()),
                    line: None,
                    column: None,
                    length: None,
                },
                None,
            ),
        }
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct ConfigInputs {
    machine: ConfigLayerRawRead,
    organization: (PathBuf, ConfigLayerRawRead),
    settings: Arc<ProjectSettings>,
    person: ConfigLayerRawRead,
    project: ConfigLayerRawRead,
}

impl ConfigInputs {
    pub(super) fn read(engine: &Engine, allow_person: bool, project: ConfigLayerRawRead) -> Self {
        let settings = Arc::new(ProjectSettings::read(engine, allow_person));
        let path = resolve_org_config_path(&engine.data_dir);
        let organization = read_config_layer_raw(&path);
        let person = if settings.include_person {
            read_config_layer_raw(&engine.person_root.join("config.yaml"))
        } else {
            ConfigLayerRawRead::Absent
        };
        Self {
            machine: read_config_layer_raw(Path::new("/etc/yunta/config.yaml")),
            organization: (path, organization),
            settings,
            person,
            project,
        }
    }

    pub(super) fn resolve(
        &self,
        engine: &Engine,
        project_path: PathBuf,
    ) -> (LoadedConfigReport, Vec<ConfigLayer>) {
        let (machine, machine_layer) = parse_config_layer_raw(
            &self.machine,
            "/etc/yunta/config.yaml".into(),
            ConfigScope::Machine,
        );
        let (organization, operator_layer) = parse_config_layer_raw(
            &self.organization.1,
            self.organization.0.clone(),
            ConfigScope::Organization,
        );
        let (shared, shared_layer) = self.settings.parse();
        let (person, person_layer) = parse_config_layer_raw(
            &self.person,
            engine.person_root.join("config.yaml"),
            ConfigScope::Person,
        );
        let (project, project_layer) =
            parse_config_layer_raw(&self.project, project_path, ConfigScope::Project);
        let layers: Vec<_> = [
            machine_layer,
            operator_layer,
            shared_layer,
            person_layer,
            project_layer,
        ]
        .into_iter()
        .flatten()
        .collect();
        let mut effective = resolve_layers(&layers);
        if let Ok(defaults) = &self.settings.defaults {
            effective.run.settings_owner = Some(defaults.owner.clone());
            effective.run.settings_generation = defaults.generation;
        }
        let mut profile_sources = BTreeMap::new();
        for layer in &layers {
            if let Some(scope) = layer.scope {
                for name in layer.starter_agent_profiles.keys() {
                    profile_sources.entry(name.clone()).or_insert(scope);
                }
                profile_sources.extend(
                    layer
                        .config
                        .run
                        .agent_profiles
                        .keys()
                        .cloned()
                        .map(|name| (name, scope)),
                );
            }
        }
        let report = LoadedConfigReport {
            machine,
            organization,
            shared,
            person,
            project,
            effective: Arc::new(effective),
            revision: None,
            project_raw_bytes: raw_bytes_for_project_read(&self.project),
            settings: Arc::clone(&self.settings),
            profile_sources: Arc::new(profile_sources),
        };
        (report, layers)
    }
}

pub(super) struct CachedConfig {
    inputs: ConfigInputs,
    skills_dir_sig: Vec<(PathBuf, Option<(u64, u32)>)>,
    rag_sig: BTreeSet<SourceId>,
    report: LoadedConfigReport,
}

impl Engine {
    /// Whether this registration can use the local caller's private workflows, packs and settings.
    /// A directory read error withholds private files. Starts also report the broken layer.
    pub fn allows_person(&self, local: bool) -> bool {
        local && ProjectSettings::read(self, local).include_person
    }

    pub(super) fn live_project_layer(&self) -> ConfigLayerRawRead {
        if crate::workflows::is_unsafe_implicit_init_root(
            &self.project_root,
            &self.person_root,
            &self.host_paths.home,
        ) {
            ConfigLayerRawRead::Absent
        } else {
            read_project_config_layer_raw(&self.project_root)
        }
    }

    /// Resolves the layers the registration can use, with diagnostics for each one.
    pub fn load_config_report_scoped(&self, allow_person: bool) -> LoadedConfigReport {
        let inputs = ConfigInputs::read(self, allow_person, self.live_project_layer());
        let include_person = inputs.settings.include_person;
        let rag_sig: BTreeSet<_> = self
            .rag
            .sources()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|s| SourceId::parse(&s.source_id).ok())
            .collect();
        let signature = |report: &LoadedConfigReport| {
            crate::exec_loop::prompt::skills_roots_mtime_sig(
                &self.project_root,
                &self.person_root,
                &self.host_paths,
                self.is_remote_mode(),
                include_person,
                &report.effective.run.skills_paths,
            )
        };
        let matches = |entry: &&CachedConfig| entry.inputs == inputs && entry.rag_sig == rag_sig;
        let cached = self.config_cache.lock().ok().and_then(|cache| {
            let slot = if include_person { &cache.1 } else { &cache.0 };
            slot.as_ref()
                .filter(matches)
                .map(|entry| (entry.report.clone(), entry.skills_dir_sig.clone()))
        });
        if let Some((report, skills)) = cached {
            if signature(&report) == skills {
                return report;
            }
        }

        // Neither file reads nor YAML parsing hold the cache lock.
        let (mut report, _) = inputs.resolve(self, self.project_root.join(".yunta/config.yaml"));
        for (_, state) in report.invalid_layers() {
            if let ConfigLayerLoadState::Invalid {
                path,
                rule,
                message,
                ..
            } = state
            {
                tracing::warn!(path = %path.display(), rule = %rule, "configuration layer parse error: {message}");
            }
        }
        let skills_dir_sig = signature(&report);
        let run = &mut Arc::make_mut(&mut report.effective).run;
        run.available_skills
            .extend(crate::exec_loop::prompt::discover_available_skill_names(
                &self.project_root,
                &self.person_root,
                &self.host_paths,
                self.is_remote_mode(),
                include_person,
                &run.skills_paths,
            ));
        run.knowledge_rag_sources.extend(rag_sig.iter().cloned());
        if let Ok(mut cache) = self.config_cache.lock() {
            let slot = if include_person { &cache.1 } else { &cache.0 };
            if let Some(entry) = slot.as_ref().filter(matches) {
                if entry.skills_dir_sig == skills_dir_sig {
                    return entry.report.clone();
                }
            }
            let latest = [&cache.0, &cache.1]
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.report.revision)
                .max()
                .unwrap_or_default();
            report.revision = Some(latest.saturating_add(1));
            let slot = if include_person {
                &mut cache.1
            } else {
                &mut cache.0
            };
            *slot = Some(CachedConfig {
                inputs,
                skills_dir_sig,
                rag_sig,
                report: report.clone(),
            });
        }
        report
    }

    /// The trusted settings a shared document inherits, independent of the active project.
    pub fn shared_base(&self) -> Result<Vec<ConfigLayer>, String> {
        read_trusted_host_layers(&self.data_dir, None)
            .map_err(|layer| layer.message(self.is_remote_mode()))
    }

    /// A standalone installation keeps its trusted connector choice, including an explicit opt-out.
    pub fn read_trusted_forge(
        &self,
    ) -> Result<ProjectForge, Box<yunta_domain::launch::InvalidConfigLayer>> {
        let person = (!self.is_remote_mode()).then_some(self.person_root.as_path());
        let layers = read_trusted_host_layers(&self.data_dir, person)?;
        Ok(ProjectForge::from_layers(&layers))
    }

    /// Previews an owner's choices without any repository or private overrides.
    pub fn preview_shared_defaults(
        &self,
        source: &str,
        edits: &[ConfigEdit],
    ) -> Result<ConfigForm, String> {
        self.preview_config(ConfigScope::Shared, source, edits, false)
    }

    /// Previews only the edited layer and its parents. A broken parent withholds inherited values.
    pub fn preview_config(
        &self,
        scope: ConfigScope,
        source: &str,
        edits: &[ConfigEdit],
        allow_person: bool,
    ) -> Result<ConfigForm, String> {
        let policy = self.active_policy();
        let policy = |resolved: &mut yunta_domain::config::Config| {
            if let Some(policy) = &policy {
                show_policy_in_config(resolved, policy);
                let ceiling = policy.adoption_max_level;
                resolved.run.adoption_level =
                    Some(resolved.run.adoption_level.unwrap_or(ceiling).min(ceiling));
            }
        };
        let parents = if scope == ConfigScope::Shared {
            self.shared_base()?
        } else {
            let inputs = ConfigInputs::read(
                self,
                scope == ConfigScope::Project && allow_person,
                ConfigLayerRawRead::Absent,
            );
            let (mut report, layers) =
                inputs.resolve(self, self.project_root.join(".yunta/config.yaml"));
            if !report.invalid_layers().is_empty() {
                policy(Arc::make_mut(&mut report.effective));
                return yunta_domain::settings::form_over_a_broken_layer(
                    source,
                    scope,
                    edits,
                    &report.effective.run.permissions.outside_plan,
                );
            }
            layers
        };
        let project =
            (scope == ConfigScope::Person).then(|| self.load_config_report_scoped(false).effective);
        let project = project
            .as_ref()
            .and_then(|config| config.run.permissions.outside_plan.project.as_ref());
        yunta_domain::settings::layered_form(source, scope, edits, parents, project, policy)
    }
}
