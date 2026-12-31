//! A switch shows the value in force. A saved request that conflicts with a
//! restriction stays in the draft until the person removes it. Once removed,
//! a locked switch has no further choice to offer.

use serde_json::Value;
use yunta_domain::settings::ConfigField;

/// A known boolean and the actions its parent permits.
#[derive(Clone, Copy)]
pub struct Switch<'a> {
    pub value: bool,
    /// A checked box follows the parent. An unchecked box can remove a local request.
    pub use_default: Option<bool>,
    /// The reason a person cannot change the switch, even after clearing the box.
    pub blocked: Option<&'a str>,
}

impl<'a> Switch<'a> {
    #[must_use]
    pub fn read(field: &'a ConfigField, local: Option<&Value>) -> Option<Self> {
        if field.kind != "toggle" {
            return None;
        }
        let rules = field.rules.as_ref();
        let inherited = rules.and_then(|r| r.inherited.as_deref());
        let value = match (field.effective.as_deref(), local) {
            (Some(effective), _) => effective.parse().ok()?,
            (None, Some(request)) => request.as_bool()?,
            (None, None) => inherited?.parse().ok()?,
        };
        let reason = |on: bool| {
            rules?
                .blocked
                .get(if on { "true" } else { "false" })
                .map(String::as_str)
        };
        let follows = local.is_none();
        let blocked = reason(!value).or_else(|| if follows { reason(value) } else { None });
        let use_default = inherited
            .and_then(|raw| raw.parse::<bool>().ok())
            .filter(|_| !follows || blocked.is_none())
            .map(|_| follows);
        Some(Self {
            value,
            use_default,
            blocked,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::config::{parse_config, ConfigScope};
    use yunta_domain::settings::layered_form;

    /// A required limit holds even when a project asks for a looser one.
    /// Reached by: `crates/domain/src/config.rs`, `crates/domain/src/settings/controls.rs`
    #[test]
    fn a_required_budget_stays_on_and_only_a_saved_exception_can_be_cleared() {
        let required = parse_config("limits: {strict_budget: true}", ConfigScope::Person).unwrap();
        for (source, follow) in [
            ("limits: {strict_budget: false}", Some(false)),
            ("limits: {strict_budget: true}", Some(false)),
            ("", None),
        ] {
            let form = layered_form(
                source,
                ConfigScope::Project,
                &[],
                vec![required.clone()],
                None,
                |_| {},
            )
            .unwrap();
            let field = form
                .fields
                .iter()
                .find(|f| f.path == ["limits", "strict_budget"])
                .unwrap();
            let local = form.values.pointer("/limits/strict_budget");
            let switch = Switch::read(field, local).unwrap();
            assert!(switch.value);
            assert_eq!(switch.use_default, follow);
            assert!(switch.blocked.is_some());
        }
    }
}
