//! Keep an editor local until Apply. Validations use the latest preview for
//! the same source. Record edits touch only changed keys, even for extensions.

use super::*;
use yunta_domain::id::{CommandName, McpServerName, ProviderId, RunnerName};

impl Field {
    pub(super) fn text<'a>(&'a self, cx: &'a App) -> &'a str {
        self.input.read(cx).text()
    }

    fn value(&self, owner: &str, cx: &App) -> Result<Value, String> {
        let raw = self.text(cx);
        match self.kind {
            Kind::Reference(reference) => {
                if !raw.is_empty() {
                    return Err(format!(
                        "Add the name or clear the search under {}.",
                        self.label
                    ));
                }
                let mut seen = Vec::new();
                for name in &self.names {
                    reference.validate(name, owner, &seen)?;
                    seen.push(name.clone());
                }
                Ok(Value::from(seen))
            }
            Kind::Program => {
                if raw.is_empty() && self.arguments.is_empty() {
                    return Ok(Value::Array(Vec::new()));
                }
                if raw.trim().is_empty() || raw.contains(['\r', '\n']) {
                    return Err(format!("Enter the executable for {}.", self.label));
                }
                if raw.split_whitespace().count() > 1
                    && (!raw.contains(['/', '\\'])
                        || raw
                            .split_whitespace()
                            .skip(1)
                            .any(|arg| arg.starts_with('-')))
                    && self
                        .original
                        .as_ref()
                        .and_then(|v| v.get(0))
                        .and_then(Value::as_str)
                        != Some(raw)
                {
                    return Err(
                        "Enter the program name or path alone. Add each argument separately."
                            .into(),
                    );
                }
                let mut argv = vec![Value::from(raw)];
                argv.extend(
                    self.arguments
                        .iter()
                        .map(|item| Value::from(item.read(cx).text())),
                );
                Ok(Value::Array(argv))
            }
            _ => {
                if let Some(old) = self.original.as_ref().filter(|v| as_text(v) == raw) {
                    return Ok(old.clone());
                }
                self.kind.parse(raw)
            }
        }
    }

    fn scalar(&self, field: &ConfigField, cx: &App) -> Result<Value, String> {
        let raw = self.text(cx);
        let value = self.value("", cx)?;
        let amount = if let Some(q) = quantity(field) {
            Some(magnitude(q, raw)?)
        } else {
            value.as_u64()
        };
        if let (Some(n), Some(rules)) = (amount, &field.rules) {
            if rules.min.is_some_and(|min| n < min) || rules.max.is_some_and(|max| n > max) {
                return Err("Enter an amount within the allowed range.".into());
            }
        }
        if let Some(reason) = field
            .rules
            .as_ref()
            .and_then(|rules| rules.blocked.get(&as_text(&value)))
        {
            return Err(reason.clone());
        }
        Ok(value)
    }

    fn record_value(&self, owner: &str, cx: &App) -> Result<Option<Value>, String> {
        if self.text(cx).is_empty() && !matches!(self.kind, Kind::Reference(_) | Kind::Program) {
            return Ok(self.original.clone().filter(|v| as_text(v).is_empty()));
        }
        let value = self.value(owner, cx)?;
        if value.as_array().is_some_and(Vec::is_empty) && self.original.as_ref() != Some(&value) {
            return Ok(None);
        }
        Ok(Some(value))
    }
}

impl Editor {
    pub(super) fn text<'a>(&'a self, key: &str, cx: &'a App) -> &'a str {
        self.fields
            .iter()
            .find(|field| field.key == key)
            .map_or("", |field| field.text(cx))
    }

    pub(super) fn owner<'a>(&'a self, cx: &'a App) -> &'a str {
        match &self.editing {
            Editing::Record(_, Some(name)) => name,
            _ => self.text("name", cx),
        }
    }

    pub(super) fn needs_review(&self, cx: &App) -> bool {
        let model = self.text("model", cx).trim();
        !model.is_empty()
            && !model.eq_ignore_ascii_case("auto")
            && self.model_provider != self.text("provider", cx)
    }

    pub(super) fn effort_error(&self, form: &ConfigForm, cx: &App) -> Option<String> {
        let p = provider(form, self.text("provider", cx))?;
        let effort = self.text("effort", cx);
        (p.cli.is_some()
            && !effort.is_empty()
            && !p
                .efforts
                .iter()
                .any(|e| e.eq_ignore_ascii_case(effort.trim())))
        .then(|| {
            format!(
                "Choose a supported effort for {} or use the provider default.",
                p.id
            )
        })
    }

    pub(super) fn changes(&self, form: &ConfigForm, cx: &App) -> Result<Vec<ConfigEdit>, String> {
        if form.source != self.source {
            return Err(
                "This draft has newer changes. Copy your input before reopening the field.".into(),
            );
        }
        let mut edits = Vec::new();
        if let Editing::Single(spec) = &self.editing {
            let field = form
                .fields
                .iter()
                .find(|current| current.path == spec.path)
                .unwrap_or(spec);
            let input = self.fields.first().ok_or("Choose a field to edit.")?;
            let value = input.scalar(field, cx)?;
            if Some(&value) != value_at(&form.values, &field.path) {
                edits.push(ConfigEdit::Set {
                    path: field.path.clone(),
                    value,
                });
            }
            return Ok(edits);
        }
        let Editing::Record(record, existing) = &self.editing else {
            unreachable!()
        };
        let (_, group, label) = record.id();
        let name = self.owner(cx);
        let valid = match record {
            Record::Runner => RunnerName::parse(name).is_ok(),
            Record::Provider => ProviderId::parse(name).is_ok(),
            Record::Mcp => McpServerName::parse(name).is_ok(),
            Record::Command => CommandName::parse(name).is_ok(),
        };
        if !valid {
            return Err(format!("Enter a {label} name such as check-tests. Use lowercase letters, numbers and hyphens."));
        }
        let mut path = vec![group.to_string(), name.to_string()];
        let old = value_at(&form.values, &path);
        if existing.is_none() && old.is_some() {
            return Err(format!("A {label} named {name} already exists."));
        }
        match record {
            Record::Runner => {
                if ProviderId::parse(self.text("provider", cx)).is_err() {
                    return Err("Choose a provider or enter a provider ID.".into());
                }
                if self.needs_review(cx) {
                    return Err(
                        "Review the pinned model for this provider or choose Automatic.".into(),
                    );
                }
                if let Some(error) = self.effort_error(form, cx) {
                    return Err(error);
                }
            }
            Record::Command if self.text("cmd", cx).trim().is_empty() => {
                return Err("Enter a command before applying this change.".into());
            }
            Record::Provider
                if self.text("cli", cx).is_empty() && self.text("acp", cx).trim().is_empty() =>
            {
                return Err("Choose a CLI or enter an ACP executable.".into());
            }
            _ => {}
        }
        let mut new = serde_json::Map::new();
        for field in self.fields.iter().filter(|field| field.key != "name") {
            let value = if field.key == "acp" && !self.text("cli", cx).is_empty() {
                None
            } else {
                field.record_value(name, cx)?
            };
            if old.is_none_or(Value::is_string) {
                if let Some(value) = value {
                    new.insert(field.key.clone(), value);
                }
            } else if field.original != value {
                path.push(field.key.clone());
                edits.push(match value {
                    Some(value) => ConfigEdit::Set {
                        path: path.clone(),
                        value,
                    },
                    None => ConfigEdit::Unset { path: path.clone() },
                });
                path.pop();
            }
        }
        if old.is_none_or(Value::is_string) {
            let value = if old.is_some() && new.len() == 1 && new.contains_key("cmd") {
                new.remove("cmd").unwrap_or_default()
            } else {
                Value::Object(new)
            };
            if old != Some(&value) {
                edits.push(ConfigEdit::Set { path, value });
            }
        }
        Ok(edits)
    }
}
