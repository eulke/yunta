//! What the screens show and send of the bridges a server knows, seen by a person who clicks and
//! types. No bridge here is one Yunta ships.

use gpui::{px, size, Modifiers};
use yunta_desktop::workspaces_model::AccountLink;
use yunta_domain::id::BridgeName;

use super::*;

/// A daemon that answers of bridges, accounts and rules as the server does.
struct BridgedDaemon {
    bridges: Value,
    links: Mutex<Vec<AccountLink>>,
    workspaces: Mutex<Vec<Value>>,
    work: Mutex<Vec<Value>>,
    /// Whether the person administers the whole server.
    unscoped: bool,
    calls: Mutex<Vec<(Method, Value)>>,
    notify: Notify,
}

impl BridgedDaemon {
    fn new(bridges: Value, workspaces: Vec<Value>) -> Self {
        Self {
            bridges,
            links: Mutex::new(Vec::new()),
            workspaces: Mutex::new(workspaces),
            work: Mutex::new(Vec::new()),
            unscoped: true,
            calls: Mutex::new(Vec::new()),
            notify: Notify::new(),
        }
    }

    fn answer(&self, method: Method, params: &Value) -> Result<Value, ProtocolError> {
        Ok(match method {
            Method::DaemonStatus => test_daemon_status(),
            Method::MigrationPlan => test_migration_plan(),
            Method::ProjectList => json!({"items": ["shop=/srv/shop"]}),
            Method::WorkflowList | Method::RunList | Method::DecisionList => {
                json!({"items": [], "next_cursor": null})
            }
            Method::WorkList => json!({"items": *self.work.lock().unwrap()}),
            Method::KnowledgeSources => json!({"sources": []}),
            Method::WorkspaceEnabled => json!(true),
            Method::OrganizationList => json!({
                "items": [], "can_manage": self.unscoped, "can_create": self.unscoped,
                "managed_ids": [],
            }),
            Method::TeamList => json!({"items": [], "can_manage": self.unscoped}),
            Method::WorkspaceList => {
                json!({"items": *self.workspaces.lock().unwrap(), "can_manage": true})
            }
            Method::WorkspaceSave => {
                let saved = params["workspace"].clone();
                let mut workspaces = self.workspaces.lock().unwrap();
                workspaces.retain(|workspace| workspace["id"] != saved["id"]);
                workspaces.push(saved.clone());
                saved
            }
            Method::BridgeList => json!({"items": self.bridges}),
            Method::IdentityList => json!({"items": *self.links.lock().unwrap()}),
            Method::IdentityLink => {
                let link: AccountLink = serde_json::from_value(params.clone()).unwrap();
                let mut links = self.links.lock().unwrap();
                let is_taken = |other: &&AccountLink| {
                    (&other.bridge, &other.account) == (&link.bridge, &link.account)
                };
                if let Some(holder) = links.iter().find(is_taken) {
                    if holder.subject != link.subject {
                        let taken = "the account is linked to somebody else; unlink it first";
                        let error = ProtocolError::conflict("account_linked", json!(holder), taken);
                        return Err(error);
                    }
                } else {
                    links.push(link.clone());
                }
                json!(link)
            }
            Method::IdentityUnlink => {
                let mut links = self.links.lock().unwrap();
                links.retain(|link| {
                    params["bridge"] != link.bridge.as_str() || params["account"] != link.account
                });
                json!({"ok": true})
            }
            Method::WorkSubmit if params["workspace"].is_null() => {
                let error = ProtocolError::invalid("workspace_required", "name a workspace");
                return Err(error.with_data(json!({"workspaces": ["billing", "shop"]})));
            }
            Method::WorkSubmit => {
                let item = json!({
                    "id": "wi-1", "source": "tracker", "external_ref": "PAY-7",
                    "workspace": params["workspace"], "request": params["request"],
                    "workflow": "review", "project": "shop", "choices": [], "actor": "alice",
                    "status": "ready", "can_respond": true,
                });
                self.work.lock().unwrap().push(item.clone());
                item
            }
            _ => json!({"ok": true}),
        })
    }

    /// The parameters `method` was last called with.
    fn last(&self, method: Method) -> Value {
        let calls = self.calls.lock().unwrap();
        let last = calls.iter().rev().find(|(called, _)| *called == method);
        let (_, params) = last.unwrap_or_else(|| panic!("{method:?} was never called"));
        params.clone()
    }

    fn was_asked(&self, method: Method) -> bool {
        let calls = self.calls.lock().unwrap();
        calls.iter().any(|(called, _)| *called == method)
    }
}

impl DesktopTransport for BridgedDaemon {
    fn connected_role(&self) -> Option<Role> {
        Some(Role::Admin)
    }

    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move {
            let answer = self.answer(method, &params);
            self.calls.lock().unwrap().push((method, params));
            self.notify.notify_waiters();
            answer
        })
    }
}

/// The main window, tall enough for the longest form, on a [`BridgedDaemon`].
struct Desk {
    rt: tokio::runtime::Runtime,
    daemon: Arc<BridgedDaemon>,
    store: gpui::Entity<DesktopStore>,
    connection: gpui::Entity<DaemonConnection>,
    main: gpui::WindowHandle<MainWindow>,
    cx: VisualTestContext,
}

impl Desk {
    fn open(cx: &mut TestAppContext, daemon: BridgedDaemon) -> Self {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let daemon = Arc::new(daemon);
        let at = DaemonOption {
            id: "local:/tmp/yunta-bridges.sock".into(),
            label: "local".into(),
            is_remote: false,
            is_preview: false,
        };
        let transport = Arc::clone(&daemon);
        let (store, connection) = cx.update(|cx| {
            let store = cx.new(|_| {
                DesktopStore::new(
                    at.clone(),
                    vec![at],
                    PersistedWorkspaceGeometry::default(),
                    None,
                )
            });
            let handle = rt.handle().clone();
            let connection =
                cx.new(|cx| DaemonConnection::new(transport, handle, store.clone(), cx));
            (store, connection)
        });
        let main = cx.add_window(|window, cx| {
            MainWindow::new(store.clone(), connection.clone(), window, cx)
        });
        let mut cx = VisualTestContext::from_window(main.into(), cx);
        cx.simulate_resize(size(px(1600.), px(2400.)));
        cx.simulate_accessibility_activation();
        let mut desk = Self {
            rt,
            daemon,
            store,
            connection,
            main,
            cx,
        };
        desk.wait("the daemon never connected", |s| {
            s.connected_role == Some(Role::Admin) && !s.workspace_admin.workspaces.is_empty()
        });
        desk
    }

    fn wait(&mut self, why: &str, holds: impl Fn(&DesktopStore) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.cx.run_until_parked();
            if self.store.read_with(&self.cx, |s, _| holds(s)) {
                return;
            }
            assert!(Instant::now() < deadline, "{why}");
            let answered = self.daemon.notify.notified();
            let _ = (self.rt).block_on(async {
                tokio::time::timeout(Duration::from_millis(25), answered).await
            });
        }
    }

    fn goes_to(&mut self, section: FactorySection) {
        self.store.update(&mut self.cx, |s, cx| {
            s.open_factory_tab(section);
            cx.notify();
        });
        self.connection
            .update(&mut self.cx, |c, cx| c.hydrate_factory_section(section, cx));
        self.wait("the bridges never came", |s| {
            !s.workspace_admin.bridges.is_empty() || !s.workspace_admin.loading
        });
    }

    /// Goes to the tab of the linked accounts, once the server said them.
    fn goes_to_the_accounts(&mut self) {
        self.goes_to(FactorySection::Workspaces);
        self.wait("the accounts never came", |s| {
            s.workspace_admin.account_links.is_some()
        });
        self.store.update(&mut self.cx, |s, cx| {
            s.workspace_admin.active_tab = WorkspaceAdminTab::LinkedAccounts;
            cx.notify();
        });
        self.cx.run_until_parked();
    }

    fn is_painted(&mut self, selector: &str) -> bool {
        self.cx.run_until_parked();
        let selector = Box::leak(selector.to_string().into_boxed_str());
        self.cx.debug_bounds(selector).is_some()
    }

    fn click(&mut self, selector: &str) {
        self.cx.run_until_parked();
        let named = Box::leak(selector.to_string().into_boxed_str());
        let at = self.cx.debug_bounds(named);
        let at = at.unwrap_or_else(|| panic!("`{selector}` is not painted"));
        self.cx.simulate_click(at.center(), Modifiers::none());
        self.cx.run_until_parked();
    }

    fn write(&mut self, selector: &str, text: &str) {
        self.click(selector);
        self.cx.simulate_input(text);
        self.cx.run_until_parked();
    }

    /// Every word on the screen, one line for each.
    fn screen(&mut self) -> String {
        self.cx.run_until_parked();
        let tree = self
            .cx
            .update_window(self.main.into(), |_, window, _| {
                window.debug_a11y_tree_json()
            })
            .unwrap()
            .expect("the window has an accessibility tree");
        let tree: Value = serde_json::from_str(&tree).unwrap();
        let mut words = Vec::new();
        for node in tree["nodes"].as_object().unwrap().values() {
            for said in ["label", "value", "placeholder"] {
                words.extend(node["aria"][said].as_str().map(str::to_string));
            }
        }
        words.join("\n")
    }

    fn assert_says(&mut self, words: &[&str]) {
        let screen = self.screen();
        for word in words {
            assert!(screen.contains(word), "missing `{word}` in:\n{screen}");
        }
    }

    /// Clicks the button that arms `selector` and then the one that does it.
    fn confirms(&mut self, selector: &str) {
        self.click(selector);
        let view = self
            .main
            .read_with(&self.cx, |win, _| win.factory_view.clone());
        view.unwrap().update(&mut self.cx, |view, cx| {
            let armed = view.armed_destructive().expect("it is armed").clone();
            let later = view.armed_destructive_at().unwrap() + Duration::from_secs(1);
            assert!(view.try_confirm_destructive(&armed, later, cx));
        });
        self.cx.run_until_parked();
    }
}

fn known_bridges() -> Value {
    json!([
        {
            "name": "tracker", "title": "Acme Tracker", "version": "1.4.0",
            "facts": {
                "board": {"title": "Board", "example": "PAY", "hint": "Before the dash of a key"},
                "kind": {"title": "Kind", "example": "Bug"},
            },
            "account": {"title": "Badge", "example": "A-420", "hint": "It is on your profile"},
        },
        {"name": "alarms", "title": "Acme Alarms", "version": "0.1.0"},
    ])
}

fn shop(rules: Value) -> Value {
    json!({
        "id": "shop", "name": "Shop", "revision": 3, "projects": ["shop"],
        "members": [{"subject": "alice", "project": "shop", "access": "approve"}],
        "automations": rules, "can_manage": true, "can_configure": true,
        "project_access": {"shop": "approve"},
    })
}

/// The server takes a bridge, a fact and a label that nobody describes, so a form that dropped one
/// would change what starts by itself without a word.
/// Reached by: `crates/desktop/src/workspaces_model/rule_draft.rs`, `crates/desktop/src/views/factory_views/workspace_admin/rules.rs`
#[gpui::test]
fn a_rule_nobody_describes_is_shown_and_saved_as_it_came(cx: &mut TestAppContext) {
    let rules = json!([
        {
            "id": "disks", "source": "pager", "pattern": "disk*", "project": "shop",
            "workflow": "review", "enabled": true,
            "conditions": {"labels": ["night, urgent"], "facts": {"region": "eu-*"}},
        },
        {"id": "board", "source": "tracker", "pattern": "*", "project": "shop", "enabled": true,
         "conditions": {"facts": {"board": "PAY"}}},
    ]);
    let daemon = BridgedDaemon::new(known_bridges(), vec![shop(rules.clone())]);
    let mut desk = Desk::open(cx, daemon);
    desk.goes_to(FactorySection::Workspaces);
    desk.assert_says(&[
        "pager  ·  disk*  ·  label: night, urgent  ·  region: eu-*  →  shop / review",
        "Acme Tracker  ·  board: PAY  →  shop  ·  default",
    ]);

    desk.click("ws-card-edit-shop");
    desk.assert_says(&["Board: Before the dash of a key", "+ Kind", "eu-*"]);
    desk.click("ws-editor-save");
    desk.wait("it was never saved", |s| {
        s.workspace_admin.workspace_draft.is_none()
    });
    let saved: Workspace =
        serde_json::from_value(desk.daemon.last(Method::WorkspaceSave)["workspace"].clone())
            .unwrap();
    let came: Workspace = serde_json::from_value(shop(rules)).unwrap();
    assert_eq!(saved.automations, came.automations);
}

#[gpui::test]
fn a_rule_is_written_with_the_facts_its_bridge_describes(cx: &mut TestAppContext) {
    let daemon = BridgedDaemon::new(known_bridges(), vec![shop(json!([]))]);
    let mut desk = Desk::open(cx, daemon);
    desk.goes_to(FactorySection::Workspaces);
    desk.click("ws-card-edit-shop");
    desk.click("ws-draft-add-rule");
    assert!(
        !desk.is_painted("ws-draft-rule-fact-add-board-0"),
        "a rule for anywhere has no bridge to describe facts"
    );
    desk.click("ws-draft-rule-from-bridge-tracker-0");
    desk.click("ws-draft-rule-fact-add-board-0");
    desk.write("ws:1:rule:0:pattern", "*");
    desk.write("ws:1:rule:0:fact:0:value", "PAY");
    desk.assert_says(&["Without a workflow it starts nothing by itself"]);
    assert!(
        !desk.is_painted("ws-draft-rule-fact-add-board-0"),
        "it asks for the board already"
    );
    desk.click("ws-draft-rule-project-0");
    desk.assert_says(&["Project: as asked"]);

    desk.click("ws-editor-save");
    desk.wait("it was never saved", |s| {
        s.workspace_admin.workspace_draft.is_none()
    });
    assert_eq!(
        desk.daemon.last(Method::WorkspaceSave)["workspace"]["automations"],
        json!([{
            "id": "auto-1", "source": "tracker", "pattern": "*", "enabled": true,
            "conditions": {"facts": {"board": "PAY"}},
        }])
    );
}

/// The server hides the rules that start work from a delegated administrator and refuses one from
/// them, so their form has no place for a workflow.
/// Reached by: `crates/desktop/src/workspaces_model.rs`, `crates/desktop/src/views/factory_views/workspace_admin/rules.rs`
#[gpui::test]
fn a_delegated_administrator_saves_members_and_defaults(cx: &mut TestAppContext) {
    let mut delegated = shop(json!([]));
    delegated["can_configure"] = json!(false);
    let mut daemon = BridgedDaemon::new(known_bridges(), vec![delegated]);
    daemon.unscoped = false;
    let mut desk = Desk::open(cx, daemon);
    desk.goes_to(FactorySection::Workspaces);
    assert!(!desk.is_painted("ws-admin-tab-linked-accounts"));
    desk.click("ws-card-edit-shop");
    desk.click("ws-draft-add-rule");
    assert!(!desk.is_painted("ws:1:rule:0:workflow"));
    desk.click("ws-draft-rule-from-another-0");
    desk.write("ws:1:rule:0:bridge", "pager");
    desk.write("ws:1:rule:0:pattern", "disk*");
    desk.click("ws-draft-member-access-0");
    desk.click("ws-editor-save");
    desk.wait("it was never saved", |s| {
        s.workspace_admin.workspace_draft.is_none()
    });
    let saved = desk.daemon.last(Method::WorkspaceSave)["workspace"].clone();
    assert_eq!(
        saved["automations"],
        json!([{"id": "default-1", "source": "pager", "pattern": "disk*", "enabled": true}])
    );
    assert_ne!(saved["members"][0]["access"], "approve");
    assert!(
        !desk.daemon.was_asked(Method::IdentityList),
        "the server says the accounts only to an administrator of all of it"
    );
}

#[gpui::test]
fn an_account_is_linked_refused_as_somebody_elses_and_unlinked(cx: &mut TestAppContext) {
    let daemon = BridgedDaemon::new(known_bridges(), vec![shop(json!([]))]);
    let mut desk = Desk::open(cx, daemon);
    desk.goes_to_the_accounts();
    desk.assert_says(&["No account is linked."]);
    assert!(
        !desk.is_painted("account:account"),
        "how the account is written depends on the bridge"
    );
    assert!(
        !desk.is_painted("account-bridge-alarms"),
        "a bridge without accounts has none to link"
    );
    desk.click("account-bridge-tracker");
    desk.assert_says(&["Badge", "A-420", "It is on your profile"]);
    desk.write("account:account", "A-700");
    desk.write("account:person", "alice");
    // Somebody else links it before the form is sent.
    let taken = AccountLink {
        bridge: BridgeName::parse("tracker").unwrap(),
        account: "A-700".into(),
        subject: "bob".into(),
    };
    desk.daemon.links.lock().unwrap().push(taken.clone());
    desk.click("account-link");
    desk.wait("it was never refused", |s| {
        s.workspace_admin.account_draft.refusal.is_some()
    });
    desk.assert_says(&[
        "`A-700` of Acme Tracker is linked to bob. Unlink it below, then link it again.",
        "Acme Tracker  ·  A-700",
    ]);

    desk.confirms("account-unlink-tracker-A-700");
    desk.wait("it was never unlinked", |s| {
        s.workspace_admin.account_links == Some(Vec::new())
    });
    assert_eq!(
        desk.daemon.last(Method::IdentityUnlink),
        json!({"bridge": "tracker", "account": "A-700"})
    );
    desk.click("account-link");
    let alice = AccountLink {
        subject: "alice".into(),
        ..taken
    };
    desk.wait("it was never linked", |s| {
        s.workspace_admin.account_links == Some(vec![alice.clone()])
    });
    assert_eq!(desk.daemon.last(Method::IdentityLink), json!(alice));
}

#[gpui::test]
fn a_server_without_bridges_says_how_one_is_connected_and_links_the_accounts_of_the_first(
    cx: &mut TestAppContext,
) {
    let daemon = BridgedDaemon::new(json!([]), vec![shop(json!([]))]);
    let mut desk = Desk::open(cx, daemon);
    desk.goes_to_the_accounts();
    desk.assert_says(&["`yunta bridge install <name>`", "`yunta bridge <name>`"]);

    desk.click("account-bridge-another");
    desk.write("account:bridge", "tracker");
    desk.write("account:account", "A-700");
    desk.write("account:person", "alice");
    desk.click("account-link");
    desk.wait("it was never linked", |s| {
        (s.workspace_admin.account_links.as_ref()).is_some_and(|links| links.len() == 1)
    });
    assert_eq!(
        desk.daemon.last(Method::IdentityLink),
        json!({"bridge": "tracker", "account": "A-700", "subject": "alice"})
    );
    desk.assert_says(&["A-700"]);
}

#[gpui::test]
fn a_request_several_workspaces_can_take_goes_to_the_one_the_person_says(cx: &mut TestAppContext) {
    let mut billing = shop(json!([]));
    billing["id"] = json!("billing");
    billing["name"] = json!("Billing");
    let daemon = BridgedDaemon::new(known_bridges(), vec![shop(json!([])), billing]);
    let mut desk = Desk::open(cx, daemon);
    desk.store.update(&mut desk.cx, |s, _| {
        s.work_subtab = WorkSubtab::WorkItems;
    });
    desk.goes_to(FactorySection::Delivery);
    desk.click("work-items-new-btn");
    desk.click("wi-compose-ws-auto");
    desk.store.update(&mut desk.cx, |s, cx| {
        s.work_inbox.submit_draft.request = "The receipt shows the wrong tax".into();
        cx.notify();
    });
    desk.click("wi-compose-submit");
    desk.wait("it was never refused", |s| {
        s.work_inbox.submit_draft.refusal.is_some()
    });
    desk.assert_says(&["Several workspaces can take this request."]);

    desk.click("wi-compose-send-to-billing");
    desk.wait("it was never taken", |s| !s.work_inbox.items.is_empty());
    let sent = desk.daemon.last(Method::WorkSubmit);
    assert_eq!(sent["workspace"], "billing");
    assert_eq!(sent["request"], "The receipt shows the wrong tax");
    desk.assert_says(&["via Acme Tracker  ·  PAY-7"]);
}
