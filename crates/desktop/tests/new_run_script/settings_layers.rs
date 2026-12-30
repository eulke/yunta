//! What Settings asks the daemon of a layer, and what it says of the layers beside it.

use yunta_domain::config::ConfigScope;
use yunta_domain::outside_plan::OutsidePlan;
use yunta_domain::settings::layered_form;
use yunta_protocol::methods::{ConfigEditParams, ConfigGetParams};

use super::*;

const PERSON: &str = "version: 1\npermissions: { outside_plan: go_on }\n";

/// Only beside the project they look at can a person's layer say that the project is stricter.
///
/// Reached by: `crates/desktop/src/connection.rs`, `crates/desktop/src/workspace.rs`
#[gpui::test]
fn the_settings_of_a_person_are_read_beside_their_project(cx: &mut TestAppContext) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let mut daemon = ScriptDaemon::new(script());
    let hears = Arc::clone(&asked);
    daemon.config = Some(Box::new(move |method, params| match method {
        Method::ConfigGet => {
            let asked: ConfigGetParams = serde_json::from_value(params).unwrap();
            Some(json!({ "scope": asked.scope?, "source": PERSON, "revision": "rev" }))
        }
        Method::ConfigEdit => {
            let asked: ConfigEditParams = serde_json::from_value(params).unwrap();
            let never = asked.project.as_ref().map(|_| OutsidePlan::Never);
            let form = layered_form(
                &asked.source,
                ConfigScope::Person,
                &asked.edits,
                Vec::new(),
                never.as_ref(),
                |_| {},
            );
            hears.lock().unwrap().push((asked.scope, asked.project));
            Some(json!(form.unwrap()))
        }
        _ => None,
    }));
    let mut desk = Desk::on(cx, daemon);
    let project = desk.daemon.script.project.name.clone();
    desk.click("nav-settings");
    desk.click("settings-scope-person");
    desk.click("settings-section");
    desk.click("settings-section-Permissions");
    let asked = asked.lock().unwrap().last().cloned();
    assert_eq!(asked, Some(("person".to_owned(), Some(project))));
    let note = desk.at("settings-leeway-note").label;
    assert_eq!(note, "This project is stricter, and the strictest wins.");
}
