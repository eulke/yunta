//! What Jira says in an event, read into one shape.
//!
//! A service account needs Jira Cloud's native JSON to check the site and project together.
//! An independent relay can send a [`JiraWebhookEvent`] directly. An issue counts as internal
//! only when Jira vouches for everybody who had a hand in it.

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use yunta_bridge::domain::id::{DecisionId, RunId};
use yunta_bridge::domain::ingestion::{ContentTrust, Facts, WorkItemPayload};
use yunta_bridge::protocol::error::{ErrorCode, ProtocolError};

use crate::api::{validate_issue_key, JIRA_BRIDGE_PROPERTY_KEY};
use crate::issue::Issue;
use crate::{JiraBridgeConfig, PROJECT, SITE, TYPE};

/// Who an event is by when Jira names nobody. No account id has parentheses, so nobody is linked to
/// it, and Yunta does not take the event for one of the bridge itself, as it would without an
/// account.
pub(crate) const NOBODY: &str = "(nobody)";

/// Normalized inbound Jira issue or comment webhook payload.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct JiraWebhookEvent {
    pub(crate) webhook_event_id: String,
    pub(crate) issue_key: String,
    pub(crate) summary: String,
    #[serde(default)]
    pub(crate) description_markdown: String,
    #[serde(default)]
    pub(crate) issue_type: Option<String>,
    #[serde(default)]
    pub(crate) labels: Vec<String>,
    #[serde(default)]
    pub(crate) status_name: Option<String>,
    pub(crate) actor_account_id: String,
    pub(crate) actor_account_type: String,
    #[serde(default)]
    pub(crate) actor_groups: Vec<String>,
    /// Optional issue reporter account type (`atlassian`, `customer`, etc.) checked alongside the triggering actor.
    #[serde(default)]
    pub(crate) reporter_account_type: Option<String>,
    /// Optional issue reporter org groups checked alongside the triggering actor.
    #[serde(default)]
    pub(crate) reporter_groups: Vec<String>,
    /// Optional issue creator account type checked alongside actor and reporter.
    #[serde(default)]
    pub(crate) creator_account_type: Option<String>,
    /// Optional issue creator org groups checked alongside actor and reporter.
    #[serde(default)]
    pub(crate) creator_groups: Vec<String>,
    #[serde(default)]
    pub(crate) comment_body: Option<String>,
    /// Whether only some of those who see the issue can read the comment.
    #[serde(default)]
    pub(crate) comment_is_restricted: bool,
    #[serde(default)]
    pub(crate) has_bridge_property: bool,
    #[serde(default)]
    pub(crate) run_id: Option<RunId>,
    #[serde(default)]
    pub(crate) decision_id: Option<DecisionId>,
    /// Optional Unix timestamp (milliseconds or seconds) carried by the webhook payload.
    #[serde(default)]
    pub(crate) event_timestamp_ms: Option<i64>,
    /// What the event changed in the issue, in order. Empty when it tells no change.
    #[serde(default)]
    pub(crate) changes: Vec<JiraChange>,
}

/// A field that an update of an issue changed, with what it said before as the changelog shows it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct JiraChange {
    pub(crate) field: String,
    #[serde(default)]
    pub(crate) from: String,
}

/// Extracts group names from either a flat JSON string array (`["eng"]`) or
/// Jira Cloud's paginated object shape (`{"items": [{"name": "eng"}]}`).
fn extract_jira_groups(user_obj: Option<&Value>) -> Vec<String> {
    let Some(groups) = user_obj.and_then(|u| u.get("groups")) else {
        return Vec::new();
    };
    if let Some(arr) = groups.as_array() {
        return arr
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("name").and_then(Value::as_str))
                    .map(ToString::to_string)
            })
            .collect();
    }
    if let Some(items) = groups.get("items").and_then(Value::as_array) {
        return items
            .iter()
            .filter_map(|item| {
                item.get("name")
                    .and_then(Value::as_str)
                    .or_else(|| item.as_str())
                    .map(ToString::to_string)
            })
            .collect();
    }
    Vec::new()
}

/// Parses either a normalized [`JiraWebhookEvent`] or a native Jira Cloud REST webhook JSON body.
/// What it gives always names its delivery and who sent it.
pub(crate) fn parse_jira_webhook_payload(
    raw_body: &[u8],
    config: &JiraBridgeConfig,
) -> Result<JiraWebhookEvent, ProtocolError> {
    let mut event = if config.projects.is_some() {
        // Normalized relay events have no signed site or project.
        parse_native_payload(raw_body, config)?
    } else {
        serde_json::from_slice(raw_body).or_else(|_| parse_native_payload(raw_body, config))?
    };
    event.issue_key = validate_issue_key(&event.issue_key)?.to_string();
    if event.actor_account_id.trim().is_empty() {
        event.actor_account_id = NOBODY.into();
    }
    let delivery = event.webhook_event_id.trim();
    // The names of deliveries are kept one on each line.
    event.webhook_event_id = if delivery.is_empty() || delivery.contains(char::is_control) {
        format!("sha256:{}", const_hex::encode(Sha256::digest(raw_body)))
    } else {
        delivery.to_string()
    };
    Ok(event)
}

fn parse_native_payload(
    raw_body: &[u8],
    config: &JiraBridgeConfig,
) -> Result<JiraWebhookEvent, ProtocolError> {
    let val: Value = serde_json::from_slice(raw_body).map_err(|e| {
        tracing::debug!(%e, "malformed Jira webhook JSON");
        ProtocolError::invalid(
            "invalid_jira_payload",
            "The Jira webhook payload is not valid JSON.",
        )
    })?;
    let Some(issue) = val.get("issue") else {
        return Err(ProtocolError::invalid(
            "invalid_jira_payload",
            "Jira webhook payload missing `issue` object",
        ));
    };
    let issue_key = issue
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ProtocolError::invalid("invalid_jira_payload", "Jira webhook missing `issue.key`")
        })?
        .to_string();
    let fields = issue.get("fields").unwrap_or(&Value::Null);
    if let Some(projects) = &config.projects {
        let location = issue
            .get("self")
            .and_then(Value::as_str)
            .and_then(|s| url::Url::parse(s).ok());
        let same_site = location.is_some_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some(&config.site_id)
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
                && url.path().starts_with("/rest/api/")
        });
        let project = fields.pointer("/project/key").and_then(Value::as_str);
        let linked = issue_key.rsplit_once('-').is_some_and(|(prefix, number)| {
            project == Some(prefix)
                && projects.contains(prefix)
                && !number.is_empty()
                && number.bytes().all(|b| b.is_ascii_digit())
        });
        if !same_site || !linked {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("jira_source_mismatch"),
                "This issue does not belong to a linked project on this Jira site.",
            ));
        }
    }
    let summary = fields
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let description_markdown = fields
        .get("description")
        .map(extract_jira_text)
        .unwrap_or_default();
    let issue_type = fields
        .get("issuetype")
        .and_then(|t| t.get("name"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let labels: Vec<String> = fields
        .get("labels")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let status_name = fields
        .get("status")
        .and_then(|s| s.get("name"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let comment = val.get("comment");
    let is_comment_event = comment.is_some()
        || val
            .get("webhookEvent")
            .and_then(Value::as_str)
            .is_some_and(|e| e.starts_with("comment_"));
    let comment_body = if is_comment_event {
        Some(
            comment
                .and_then(|c| c.get("body"))
                .map(extract_jira_text)
                .unwrap_or_default(),
        )
    } else {
        None
    };
    let has_bridge_property = comment
        .and_then(|c| c.get("properties"))
        .and_then(Value::as_array)
        .is_some_and(|props| {
            props
                .iter()
                .any(|p| p.get("key").and_then(Value::as_str) == Some(JIRA_BRIDGE_PROPERTY_KEY))
        });

    // Jira shows a comment to one group or role alone, and a service desk to its own people alone.
    let comment_is_restricted = comment.is_some_and(|c| {
        let to_some = c.get("visibility").is_some_and(|only| !only.is_null());
        to_some || c.get("jsdPublic") == Some(&Value::Bool(false))
    });

    let actor_obj = comment
        .and_then(|c| c.get("author"))
        .or_else(|| val.get("user"))
        .or_else(|| fields.get("reporter"));
    let actor_account_id = actor_obj
        .and_then(|a| a.get("accountId").or_else(|| a.get("name")))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let actor_account_type = actor_obj
        .and_then(|a| a.get("accountType"))
        .and_then(Value::as_str)
        .unwrap_or("customer")
        .to_string();
    let actor_groups = extract_jira_groups(actor_obj);

    let reporter_obj = fields.get("reporter");
    // Fail closed to `customer` when a native Jira issue webhook omits `fields.reporter`.
    let reporter_account_type = Some(
        reporter_obj
            .and_then(|r| r.get("accountType"))
            .and_then(Value::as_str)
            .unwrap_or("customer")
            .to_string(),
    );
    let reporter_groups = extract_jira_groups(reporter_obj);

    let creator_obj = fields.get("creator");
    let creator_account_type = creator_obj.map(|c| {
        c.get("accountType")
            .and_then(Value::as_str)
            .unwrap_or("customer")
            .to_string()
    });
    let creator_groups = extract_jira_groups(creator_obj);

    let event_timestamp_ms = val.get("timestamp").and_then(Value::as_i64);
    let changes = val.pointer("/changelog/items").and_then(Value::as_array);
    let changes = changes.into_iter().flatten().map(|item| {
        let said = |key: &str| item.get(key).and_then(Value::as_str).unwrap_or_default();
        JiraChange {
            field: said("field").into(),
            from: said("fromString").into(),
        }
    });

    let webhook_event_id = val
        .get("webhook_event_id")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| {
            comment
                .and_then(|c| c.get("id"))
                .and_then(Value::as_str)
                .map(|cid| format!("jira-comment-{cid}"))
        })
        .or_else(|| {
            val.get("timestamp")
                .and_then(Value::as_u64)
                .map(|ts| format!("jira-{issue_key}-{ts}"))
        })
        .unwrap_or_default();

    Ok(JiraWebhookEvent {
        webhook_event_id,
        issue_key,
        summary,
        description_markdown,
        issue_type,
        labels,
        status_name,
        actor_account_id,
        actor_account_type,
        actor_groups,
        reporter_account_type,
        reporter_groups,
        creator_account_type,
        creator_groups,
        comment_body,
        comment_is_restricted,
        has_bridge_property,
        run_id: None,
        decision_id: None,
        event_timestamp_ms,
        changes: changes.collect(),
    })
}

fn extract_jira_text(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            if let Some(t) = map.get("text").and_then(Value::as_str) {
                return t.to_string();
            }
            let Some(children) = map.get("content").and_then(Value::as_array) else {
                return String::new();
            };
            let is_block = matches!(
                map.get("type").and_then(Value::as_str),
                Some("doc" | "bulletList" | "orderedList" | "listItem" | "blockquote")
            );
            let sep = if is_block { "\n" } else { "" };
            children
                .iter()
                .map(extract_jira_text)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(sep)
        }
        Value::Array(items) => items
            .iter()
            .map(extract_jira_text)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Whether Jira says that somebody is one of the organization's own: a person with an Atlassian
/// account, and in one of `allowed_org_groups` when there are any.
fn trust_from_jira_account(
    account_type: &str,
    actor_groups: &[String],
    allowed_org_groups: &[String],
) -> ContentTrust {
    let is_allowed = |group: &String| allowed_org_groups.contains(group);
    let is_own = account_type.eq_ignore_ascii_case("atlassian")
        && (allowed_org_groups.is_empty() || actor_groups.iter().any(is_allowed));
    if is_own {
        ContentTrust::Internal
    } else {
        ContentTrust::ExternalUntrusted
    }
}

/// Whether the person who did what `ev` says is one of the organization. Not
/// [`classify_jira_trust`], which also looks at who wrote the issue.
pub(crate) fn trust_of_actor(config: &JiraBridgeConfig, ev: &JiraWebhookEvent) -> ContentTrust {
    trust_from_jira_account(
        &ev.actor_account_type,
        &ev.actor_groups,
        &config.allowed_org_groups,
    )
}

/// Classifies whether an inbound Jira issue or comment webhook originates from an
/// internal staff member or untrusted external reporter/creator/author.
pub(crate) fn classify_jira_trust(
    config: &JiraBridgeConfig,
    ev: &JiraWebhookEvent,
) -> ContentTrust {
    if trust_of_actor(config, ev) != ContentTrust::Internal {
        return ContentTrust::ExternalUntrusted;
    }
    let Some(ref reporter_type) = ev.reporter_account_type else {
        return ContentTrust::ExternalUntrusted;
    };
    let reporter_trust = trust_from_jira_account(
        reporter_type,
        &ev.reporter_groups,
        &config.allowed_org_groups,
    );
    if reporter_trust != ContentTrust::Internal {
        return ContentTrust::ExternalUntrusted;
    }
    if let Some(ref creator_type) = ev.creator_account_type {
        let creator_trust =
            trust_from_jira_account(creator_type, &ev.creator_groups, &config.allowed_org_groups);
        if creator_trust != ContentTrust::Internal {
            return ContentTrust::ExternalUntrusted;
        }
    }
    ContentTrust::Internal
}

/// `issue` as `ev` shows it.
pub(crate) fn issue_now(issue: &Issue, ev: &JiraWebhookEvent) -> WorkItemPayload {
    let mut facts = Facts::from([
        (PROJECT, issue.project().into()),
        (SITE, issue.site().into()),
    ]);
    say_type(&mut facts, ev.issue_type.as_deref().unwrap_or_default());
    WorkItemPayload {
        title: ev.summary.clone(),
        body_markdown: ev.description_markdown.clone(),
        labels: ev.labels.clone(),
        facts,
        artifacts: Vec::new(),
    }
}

/// Says that an issue is of the type `kind`, or of none that Jira names when it is empty.
fn say_type(facts: &mut Facts, kind: &str) {
    if kind.is_empty() {
        facts.remove(&TYPE);
    } else {
        facts.insert(TYPE, kind.into());
    }
}

/// Whether a trigger of `config` holds for an issue with these `labels` and this `status`. `None`
/// when it has no trigger, and the server says which issues it takes.
pub(crate) fn is_triggered(
    config: &JiraBridgeConfig,
    labels: &[String],
    status: Option<&str>,
) -> Option<bool> {
    let label = Some(config.trigger_label.trim()).filter(|label| !label.is_empty());
    let has_label = label.map(|label| labels.iter().any(|has| has.eq_ignore_ascii_case(label)));
    let wanted = config.trigger_status.as_deref();
    let has_status = wanted.map(|wanted| status.is_some_and(|is| is.eq_ignore_ascii_case(wanted)));
    let holds = [has_label, has_status].into_iter().flatten();
    holds.reduce(|one, other| one || other)
}

/// `issue` as it was before the changes of `ev`. `None` when it is new to Yunta: `ev` tells no
/// change, or no trigger held before them.
pub(crate) fn issue_before(
    config: &JiraBridgeConfig,
    issue: &Issue,
    ev: &JiraWebhookEvent,
) -> Option<WorkItemPayload> {
    let mut before = (!ev.changes.is_empty()).then(|| issue_now(issue, ev))?;
    let mut status = ev.status_name.as_deref();
    for JiraChange { field, from } in ev.changes.iter().rev() {
        match field.to_ascii_lowercase().as_str() {
            "labels" => before.labels = from.split_whitespace().map(Into::into).collect(),
            "status" => status = Some(from),
            "summary" => before.title.clone_from(from),
            "description" => before.body_markdown.clone_from(from),
            "issuetype" => say_type(&mut before.facts, from),
            _ => {}
        }
    }
    let was_in = is_triggered(config, &before.labels, status) != Some(false);
    was_in.then_some(before)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;
    use crate::tests::config;
    use serde_json::json;

    pub(crate) fn read(payload: &Value) -> JiraWebhookEvent {
        parse_jira_webhook_payload(payload.to_string().as_bytes(), &crate::tests::config()).unwrap()
    }

    #[test]
    fn parses_jira_cloud_paginated_groups_items_and_flat_arrays() {
        let ev = read(&json!({
            "timestamp": 1_700_000_000_000i64,
            "issue": {
                "key": "PAY-7",
                "fields": {
                    "summary": "Cloud group test",
                    "labels": ["ai-ready"],
                    "reporter": {
                        "accountId": "rep-1",
                        "accountType": "atlassian",
                        "groups": { "size": 1, "items": [{ "name": "engineering" }] }
                    },
                    "creator": {
                        "accountId": "cr-1",
                        "accountType": "atlassian",
                        "groups": ["platform"]
                    }
                }
            },
            "user": {
                "accountId": "usr-1",
                "accountType": "atlassian",
                "groups": { "items": [{ "name": "engineering" }, { "name": "staff" }] }
            }
        }));
        assert_eq!(ev.actor_groups, vec!["engineering", "staff"]);
        assert_eq!(ev.reporter_groups, vec!["engineering"]);
        assert_eq!(ev.creator_groups, vec!["platform"]);
        assert_eq!(ev.event_timestamp_ms, Some(1_700_000_000_000));
    }

    #[test]
    fn attachment_only_adf_comment_preserves_comment_presence_without_triggering_ingestion() {
        let ev = read(&json!({
            "webhookEvent": "comment_created",
            "issue": {
                "key": "PAY-9",
                "fields": {
                    "summary": "Labeled issue",
                    "labels": ["ai-ready"]
                }
            },
            "comment": {
                "id": "c-1",
                "body": {
                    "type": "doc",
                    "version": 1,
                    "content": [{ "type": "mediaSingle", "content": [{ "type": "media" }] }]
                },
                "author": { "accountId": "acct-bob", "accountType": "atlassian" }
            }
        }));
        assert_eq!(ev.comment_body.as_deref(), Some(""));
    }

    /// Jira sends an event again as it was, and two events of an issue that Jira names none of are
    /// two. A name goes on a line of its own in a file.
    #[test]
    fn an_event_has_a_name_that_no_other_has() {
        let named = |name: &str, summary: &str| {
            let event = read(&json!({
                "webhook_event_id": name, "issue_key": "PAY-1", "summary": summary,
                "actor_account_id": "acct-1", "actor_account_type": "atlassian",
            }));
            event.webhook_event_id
        };
        assert_eq!(named(" ev-1 ", "Fix"), "ev-1");
        for name in ["", " ", "ev-1\nev-2"] {
            let first = named(name, "Fix");
            assert!(first.starts_with("sha256:"), "{first}");
            assert_eq!(first, named(name, "Fix"));
            assert_ne!(first, named(name, "Fix it"));
        }
        let of_jira = |more: Value| {
            let mut event = json!({"issue": {"key": "PAY-1", "fields": {"summary": "Fix"}}});
            let more = more.as_object().unwrap().clone();
            event.as_object_mut().unwrap().extend(more);
            read(&event).webhook_event_id
        };
        assert_eq!(of_jira(json!({"comment": {"id": "7"}})), "jira-comment-7");
        assert_eq!(of_jira(json!({"timestamp": 12})), "jira-PAY-1-12");
        assert!(of_jira(json!({})).starts_with("sha256:"));
    }

    /// An empty account is how a bridge says that it acts for itself, so an event of nobody never
    /// has one.
    /// Reached by: `crates/server/src/dispatch/bridges.rs`
    #[test]
    fn an_event_of_nobody_is_not_one_of_the_bridge() {
        let of_jira = json!({"issue": {"key": "PAY-1"}});
        let relayed = json!({
            "webhook_event_id": "ev-1", "issue_key": "PAY-1", "summary": "Fix",
            "actor_account_id": " ", "actor_account_type": "atlassian",
        });
        for event in [of_jira, relayed] {
            assert_eq!(read(&event).actor_account_id, NOBODY, "{event}");
        }
    }

    #[test]
    fn a_person_is_of_the_organization_by_their_account_and_by_a_group_when_one_is_asked_for() {
        let groups = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
        let is_own = |kind: &str, of: &[&str], allowed: &[&str]| {
            let (of, allowed): (Vec<_>, Vec<_>) = (groups(of), groups(allowed));
            trust_from_jira_account(kind, &of, &allowed) == ContentTrust::Internal
        };
        assert!(is_own("atlassian", &[], &[]));
        assert!(is_own("Atlassian", &["sales", "eng"], &["eng", "ops"]));
        assert!(!is_own("atlassian", &["sales"], &["eng", "ops"]));
        assert!(!is_own("atlassian", &[], &["eng"]));
        for kind in ["customer", "app", ""] {
            assert!(!is_own(kind, &["eng"], &["eng"]), "{kind}");
            assert!(!is_own(kind, &[], &[]), "{kind}");
        }
    }

    #[test]
    fn jira_creator_untrusted_and_missing_reporter_fail_closed() {
        // Jira names no reporter, and the person of the event is in an allowed group.
        let mut event = read(&json!({
            "webhookEvent": "jira:issue_updated",
            "user": { "accountId": "acct-staff", "accountType": "atlassian", "groups": ["eng"] },
            "issue": { "key": "SEC-10", "fields": { "summary": "Check", "labels": ["ai-ready"] } }
        }));
        let with_group = JiraBridgeConfig {
            allowed_org_groups: vec!["eng".to_string()],
            ..config()
        };
        assert_eq!(event.reporter_account_type.as_deref(), Some("customer"));
        for reporter in [event.reporter_account_type.clone(), None] {
            event.reporter_account_type = reporter;
            assert_eq!(
                classify_jira_trust(&with_group, &event),
                ContentTrust::ExternalUntrusted
            );
        }

        let written_by = |creator: &str| {
            let staff = json!({ "accountId": "acct-staff", "accountType": "atlassian" });
            let event = read(&json!({
                "webhookEvent": "jira:issue_updated",
                "user": staff,
                "issue": { "key": "SEC-11", "fields": {
                    "summary": "Check creator",
                    "reporter": staff,
                    "creator": { "accountId": "acct-1", "accountType": creator },
                } }
            }));
            classify_jira_trust(&config(), &event)
        };
        assert_eq!(written_by("customer"), ContentTrust::ExternalUntrusted);
        assert_eq!(written_by("atlassian"), ContentTrust::Internal);
    }

    /// Rules ask for the facts of an issue, and for those it had before an edit.
    #[test]
    fn an_issue_says_its_type_only_when_jira_does() {
        let issue = Issue::new("acme", "PAY-7");
        let mut event = read(&json!({
            "webhookEvent": "jira:issue_updated",
            "issue": { "key": "PAY-7", "fields": {
                "summary": "Fix", "labels": ["ai-ready"], "issuetype": { "name": "Bug" },
            } },
            "changelog": { "items": [
                { "field": "issuetype", "fromString": "Task", "toString": "Bug" },
            ] },
        }));
        let kind = |item: WorkItemPayload| item.facts.get(&TYPE).cloned();
        assert_eq!(kind(issue_now(&issue, &event)), Some("Bug".into()));
        let before = |event: &JiraWebhookEvent| issue_before(&config(), &issue, event).unwrap();
        assert_eq!(kind(before(&event)), Some("Task".into()));
        event.changes[0].from.clear();
        assert_eq!(kind(before(&event)), None);
        event.issue_type = None;
        assert_eq!(kind(issue_now(&issue, &event)), None);
    }
}
