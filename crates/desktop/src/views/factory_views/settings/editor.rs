//! Keep an editor local until Apply. Validations use the latest preview for
//! the same source. Record edits touch only changed keys, even for extensions.

use super::*;
use yunta_domain::id::{CommandName, McpServerName, ProviderId};

impl Field {
    pub(super) fn text<'a>(&'a self, cx: &'a App) -> &'a str {
        self.input.read(cx).text()
    }

    fn value(&self, cx: &App) -> Result<Value, String> {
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
                    reference.validate(name, &seen)?;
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
        let value = self.value(cx)?;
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
            .and_then(|rules| rules.blocked.get(&field.option_of(&value)))
        {
            return Err(reason.clone());
        }
        Ok(value)
    }

    fn record_value(&self, cx: &App) -> Result<Option<Value>, String> {
        if self.text(cx).is_empty() && !matches!(self.kind, Kind::Reference(_) | Kind::Program) {
            return Ok(self.original.clone().filter(|v| as_text(v).is_empty()));
        }
        let value = self.value(cx)?;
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
            if field.section == role_assignments::SECTION {
                role_assignments::check_target(form, input.text(cx))?;
            }
            if Some(&value) != value_at(&form.values, &field.path) {
                edits.push(ConfigEdit::Set {
                    path: field.path.clone(),
                    value,
                });
            }
            return Ok(edits);
        }
        if let Editing::Line(_, specs) = &self.editing {
            for (input, spec) in self.fields.iter().zip(specs) {
                let mut current = form.fields.iter();
                let field = current
                    .find(|field| field.path == spec.path)
                    .unwrap_or(spec);
                let path = field.path.clone();
                let old = value_at(&form.values, &path);
                if input.text(cx).trim().is_empty() {
                    edits.extend(old.map(|_| ConfigEdit::Unset { path }));
                    continue;
                }
                let value = input.scalar(field, cx);
                let value = value.map_err(|reason| format!("{}: {reason}", field.label))?;
                if Some(&value) != old {
                    edits.push(ConfigEdit::Set { path, value });
                }
            }
            return Ok(edits);
        }
        let Editing::Record(record, existing) = &self.editing else {
            return Ok(edits);
        };
        let (_, group, label) = record.id();
        let name = self.owner(cx);
        let valid = match record {
            Record::Assignment => yunta_domain::id::AgentName::parse(name).is_ok(),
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
            Record::Assignment => {
                let target = self.text("agent_profile", cx);
                role_assignments::check_target(form, target)?;
                return Ok(vec![ConfigEdit::Set {
                    path,
                    value: Value::String(target.to_owned()),
                }]);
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
                field.record_value(cx)?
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
