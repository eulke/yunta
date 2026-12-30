//! Workflow roles in native Settings. The source holds only the assignments of the
//! selected layer. The resolved catalog supplies inherited choices and problems.

use std::collections::BTreeSet;

use serde_json::Value;
use yunta_domain::id::AgentName;
use yunta_domain::settings::{ConfigField, ConfigForm, FieldRules};

pub const SECTION: &str = "Workflow roles";
pub const KEY: &str = "assignments";
pub const GUIDE: &str = "Assign a role to an agent profile. Without an assignment, the workflow default or a profile with the same name applies.";

/// The profiles in scope. A resolved empty catalog is authoritative.
#[must_use]
pub fn profiles(form: &ConfigForm) -> Vec<String> {
    match &form.catalog {
        Some(catalog) => catalog
            .agent_profiles
            .iter()
            .map(|profile| profile.name.clone())
            .collect(),
        None => form
            .values
            .get("agent_profiles")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|entries| entries.keys().cloned())
            .collect(),
    }
}

/// A preview may arrive while a name is being entered. Check the target against the same
/// catalog the picker now offers, allowing a manual entry when resolution is unavailable.
pub fn check_target(form: &ConfigForm, name: &str) -> Result<(), &'static str> {
    AgentName::parse(name).map_err(|_| "Choose an agent profile.")?;
    if let Some(catalog) = &form.catalog {
        if !catalog
            .agent_profiles
            .iter()
            .any(|profile| profile.name == name)
        {
            return Err("Choose an agent profile in this layer or above.");
        }
    }
    Ok(())
}

/// The roles available to edit, including any with a missing target.
#[must_use]
pub fn fields(form: &ConfigForm) -> Vec<ConfigField> {
    let local = form.values.get(KEY).and_then(Value::as_object);
    let mut names: BTreeSet<_> = local
        .into_iter()
        .flat_map(|entries| entries.keys().cloned())
        .collect();
    let catalog = form.catalog.as_ref();
    if let Some(catalog) = catalog {
        names.extend(catalog.assignments.keys().map(ToString::to_string));
    }
    let options = profiles(form);
    names
        .into_iter()
        .map(|name| {
            let target = catalog
                .and_then(|catalog| catalog.assignments.get(&name.parse::<AgentName>().ok()?));
            let effective = target.map(|target| target.agent_profile.to_string());
            let rules = target
                .filter(|_| local.is_none_or(|entries| !entries.contains_key(&name)))
                .map(|target| FieldRules {
                    inherited: effective.clone(),
                    origin: Some(format!("{} settings", target.source.adjective())),
                    ..FieldRules::default()
                });
            ConfigField {
                path: vec![KEY.into(), name.clone()],
                label: name,
                section: SECTION.into(),
                kind: "select".into(),
                description: target
                    .and_then(|entry| entry.problem.clone())
                    .unwrap_or_default(),
                row: None,
                effective,
                options: options.clone(),
                rules,
                leeway: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::config::ConfigScope;
    use yunta_domain::settings::{form, ConfigCatalog};

    /// A missing catalog allows typing a profile, a resolved empty one offers no profile.
    /// Reached by: `crates/domain/src/settings.rs`
    #[test]
    fn a_resolved_catalog_supersedes_local_names() {
        let mut form = form(
            "version: 1\nagent_profiles:\n  build: {provider: claude}\n",
            ConfigScope::Project,
            &[],
            None,
        )
        .unwrap();
        assert_eq!(profiles(&form), ["build"]);
        assert!(check_target(&form, "other").is_ok());
        assert!(check_target(&form, "bad name").is_err());
        form.catalog = Some(ConfigCatalog::default());
        assert!(profiles(&form).is_empty());
        assert!(check_target(&form, "build").is_err());
    }
}
