//! Private requests for a listener installed through Settings.
//!
//! A command and a mention offer the same private button. Its click gives Slack a fresh trigger
//! for the modal. The picker stays on the view stack beneath review, so Back keeps the selection.
//! Slack carries opaque identifiers. Only the bridge holds the request and reviewed destinations.
//! An operation on its own asks a workspace once. Only a followup names a consumer project.
//! Drafts expire in memory. Confirmation writes the batch before Slack gets its acknowledgment.
//! The journal resumes an interrupted batch without asking anyone else in the channel.

mod journal;
mod launch;
mod views;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio::time::timeout;
use yunta_bridge::domain::id::Digest;
use yunta_bridge::domain::workspaces::WorkSubmitParams;
use yunta_bridge::protocol::connectors::{
    ConnectorChoicesParams, ConnectorChoicesResult, ConnectorTarget,
};
use yunta_bridge::protocol::error::{ErrorCode, ProtocolError};
use yunta_bridge::{Bridge, Person};

use super::{
    place, tell_in_thread, workspaces, Place, SlackCommand, SlackInteractionPayload,
    SlackServerState, Told, MAX_PENDING_SLACK_CONFIRMS,
};
use journal::Batch;

/// A half hour lets someone return to a draft without keeping abandoned requests indefinitely.
const DRAFT_MS: i64 = 30 * 60 * 1_000;
/// Leave half a second of Slack's three seconds for saving the review and acknowledging it.
const RESPONSE_BUDGET: Duration = Duration::from_millis(2_500);

pub(super) struct Picker {
    directory: PathBuf,
    drafts: Mutex<BTreeMap<Digest, Arc<Mutex<Draft>>>>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Request {
    place: Place,
    user: String,
    delivery: String,
    identity: String,
    work: WorkSubmitParams,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
enum Destination {
    Workspace(String),
    Project(ConnectorTarget),
}

fn workspace_only(work: &WorkSubmitParams) -> bool {
    work.operation.is_some() && work.project.is_none() && work.workflow.is_empty()
}

struct Draft {
    request: Request,
    expires: i64,
    stage: Stage,
}

enum Stage {
    Offered,
    Choosing {
        trigger: String,
        view: String,
        review: Option<Box<Review>>,
    },
    Confirmed,
}

struct Review {
    metadata: String,
    batch: Batch,
}

impl Request {
    fn person(&self, bridge: &Bridge) -> Person {
        self.place.person(bridge, &self.user, &self.delivery)
    }

    fn matches(&self, payload: &SlackInteractionPayload) -> bool {
        let Some(team) = payload.team() else {
            return false;
        };
        let container = payload.container.as_ref();
        // Slack can identify an Enterprise user by the organization that owns this team.
        let organization = payload
            .team
            .as_ref()
            .and_then(|team| team.enterprise_id.as_deref());
        let channels = [
            payload.channel.as_ref().map(|channel| channel.id.as_str()),
            container.and_then(|c| c.channel_id.as_deref()),
        ];
        // A message button identifies its channel. A modal identifies the originating view.
        self.user == payload.user.id
            && self.place.team() == team
            && payload
                .user
                .team_id
                .as_deref()
                .is_none_or(|from| from == team || Some(from) == organization)
            && (payload.kind != "block_actions" || channels.iter().any(Option::is_some))
            && channels
                .into_iter()
                .flatten()
                .all(|id| id == self.place.channel())
            && container
                .and_then(|c| c.view_id.as_ref())
                .is_none_or(|id| payload.view.as_ref().is_some_and(|view| &view.id == id))
    }

    async fn choices(&self, bridge: &Bridge) -> Result<BTreeSet<Destination>, ProtocolError> {
        let (identity, targets) = destinations(&self.person(bridge), &self.work).await?;
        if identity != self.identity {
            return Ok(BTreeSet::new());
        }
        Ok(targets)
    }
}

async fn destinations(
    person: &Person,
    work: &WorkSubmitParams,
) -> Result<(String, BTreeSet<Destination>), ProtocolError> {
    let params = ConnectorChoicesParams {
        facts: work.facts.clone(),
        workflow: (!work.workflow.is_empty()).then(|| work.workflow.clone()),
        operation: work.operation.clone(),
    };
    let query = person.call("connector.choices", &params);
    let allowed: ConnectorChoicesResult =
        timeout(RESPONSE_BUDGET, query).await.map_err(|_| {
            ProtocolError::new(ErrorCode::Unavailable, None, "Search takes too long.")
        })??;
    let mut destinations = BTreeSet::new();
    for target in allowed.targets {
        if work
            .workspace
            .as_ref()
            .is_some_and(|ws| target.workspace.as_ref() != Some(ws))
            || work
                .project
                .as_ref()
                .is_some_and(|project| &target.project != project)
            || (work.operation.is_some() && target.workspace.is_none())
        {
            continue;
        }
        if workspace_only(work) {
            if let Some(workspace) = target.workspace {
                destinations.insert(Destination::Workspace(workspace));
            }
        } else {
            destinations.insert(Destination::Project(target));
        }
    }
    Ok((allowed.identity, destinations))
}

fn digest(value: Value) -> Digest {
    Digest::of_bytes(value.to_string().as_bytes())
}

fn target_key(id: &Digest, target: &Destination) -> Digest {
    digest(json!([id, target]))
}

impl Picker {
    pub(super) fn managed() -> Result<Option<Self>, ProtocolError> {
        if !yunta_bridge::managed::is_running() {
            return Ok(None);
        }
        let directory = std::env::var_os("YUNTA_DATA_DIR")
            .filter(|path| !path.is_empty())
            .ok_or_else(|| {
                ProtocolError::internal("The Slack listener needs a private data directory.")
            })?;
        Ok(Some(Self {
            directory: PathBuf::from(directory).join("slack-requests"),
            drafts: Mutex::default(),
        }))
    }

    pub(super) async fn command(
        &self,
        state: &SlackServerState,
        sent: &SlackCommand,
    ) -> Option<Response> {
        let verb = sent.text.split_whitespace().next().unwrap_or("");
        match verb {
            flag if flag.starts_with("--run=") => return None,
            "status" | "workflows" | "diagnose" | "say" | "decide" | "note" | "stop" | "resume"
            | "grant" | "close" | "--run" => return None,
            "select" | "start" => {
                return Some(super::ephemeral_reply(&[
                    "Choose projects and confirm the request in the private dialog.".into(),
                ]))
            }
            _ => {}
        }
        let delivery = format!("cmd:{}", sent.name);
        let told = self
            .offer(state, &sent.place, &sent.user, &delivery, sent.text.trim())
            .await;
        Some(Json(json!({
            "response_type": "ephemeral", "mrkdwn": false, "text": told.text, "blocks": told.blocks
        })).into_response())
    }

    pub(super) async fn offer(
        &self,
        state: &SlackServerState,
        place: &Place,
        user: &str,
        delivery: &str,
        text: &str,
    ) -> Told {
        let unavailable = || Told::from(vec![workspaces::unavailable_text().to_owned()]);
        if place::named("user", Some(user)).is_err() {
            return unavailable();
        }
        let id = digest(json!([place, user, delivery]));
        let origin = workspaces::work_from(&state.bridge, place, delivery, id.as_str());
        let work = match text.split_whitespace().next() {
            Some("run" | "request") => match workspaces::requested(text, origin) {
                Ok(work) => work,
                Err(why) => return vec![why.to_owned()].into(),
            },
            _ => WorkSubmitParams {
                request: text.into(),
                ..origin
            },
        };
        let event = format!("offer/{}", id.hex());
        let result = state
            .deliveries
            .handle(&event, async {
                let person = place.person(&state.bridge, user, delivery);
                let (identity, targets) = destinations(&person, &work).await?;
                if targets.is_empty() {
                    return Ok(unavailable());
                }
                let now = (state.now_ms)();
                let mut drafts = self.drafts.lock().await;
                drafts.retain(|_, held| held.try_lock().map_or(true, |draft| draft.expires > now));
                if drafts.len() >= MAX_PENDING_SLACK_CONFIRMS {
                    return Ok(unavailable());
                }
                let invite = views::invite(&id, targets.len(), &work);
                let draft = Draft {
                    request: Request {
                        place: place.clone(),
                        user: user.into(),
                        delivery: delivery.into(),
                        identity,
                        work,
                    },
                    expires: now.saturating_add(DRAFT_MS),
                    stage: Stage::Offered,
                };
                drafts.insert(id.clone(), Arc::new(Mutex::new(draft)));
                Ok(invite)
            })
            .await;
        match result {
            Ok(told) => told,
            Err(error) if error.rule.as_deref() == Some(super::rule::DELIVERY_SEEN) => {
                Vec::new().into()
            }
            Err(error) if super::is_not_linked(&error) => {
                vec!["Link your Slack account in Yunta before you request work.".to_owned()].into()
            }
            Err(_) => unavailable(),
        }
    }

    /// Handles the picker before the workspace guard discards interactions for public run threads.
    pub(super) async fn interaction(
        &self,
        state: &Arc<SlackServerState>,
        payload: &SlackInteractionPayload,
    ) -> Option<Response> {
        let action = payload.actions.first();
        let view = payload.view.as_ref();
        let key = match payload.kind.as_str() {
            "block_actions" if action?.action_id == views::OPEN => action?.value.as_deref(),
            "block_actions" if action?.action_id == views::RETRY => {
                if let Some(id) = action?
                    .value
                    .as_deref()
                    .and_then(|raw| Digest::parse(raw).ok())
                {
                    self.retry(state, id, payload).await;
                }
                return Some(Json(json!({"ok": true})).into_response());
            }
            "block_suggestion" if payload.action_id.as_deref() == Some(views::PROJECTS) => {
                view.map(|view| view.private_metadata.as_str())
            }
            "view_submission"
                if matches!(view?.callback_id.as_str(), views::CHOOSE | views::CONFIRM) =>
            {
                view?.private_metadata.split('|').next()
            }
            _ => return None,
        };
        let fallback = || match payload.kind.as_str() {
            "block_suggestion" => json!({"options": []}),
            "view_submission" => views::unavailable(),
            _ => json!({"ok": true}),
        };
        let Some(id) = key.and_then(|key| Digest::parse(key).ok()) else {
            return Some(Json(fallback()).into_response());
        };
        let entry = self.drafts.lock().await.get(&id).cloned();
        let Some(entry) = entry else {
            return Some(Json(fallback()).into_response());
        };
        let mut draft = entry.lock().await;
        if !draft.request.matches(payload) || draft.expires <= (state.now_ms)() {
            return Some(Json(fallback()).into_response());
        }
        let response = self
            .act(state, payload, id, &mut draft)
            .await
            .unwrap_or_else(fallback);
        Some(Json(response).into_response())
    }

    async fn act(
        &self,
        state: &Arc<SlackServerState>,
        payload: &SlackInteractionPayload,
        id: Digest,
        draft: &mut Draft,
    ) -> Option<Value> {
        if payload.kind == "block_actions" {
            let trigger = payload.trigger_id.as_deref()?;
            match &draft.stage {
                Stage::Confirmed => return None,
                Stage::Choosing { trigger: used, .. } if used == trigger => return None,
                _ => {}
            }
            let modal = views::choose(&id, &draft.request.work);
            let api = state.api.as_ref()?;
            let opening = api.open_view(trigger, &modal);
            match timeout(RESPONSE_BUDGET, opening).await {
                Ok(Ok(view)) if !view.is_empty() => {
                    draft.stage = Stage::Choosing {
                        trigger: trigger.into(),
                        view,
                        review: None,
                    };
                }
                _ => tell_in_thread(
                    state,
                    draft.request.place.clone(),
                    draft.request.user.clone(),
                    vec!["Slack cannot open the picker. Try again.".into()].into(),
                ),
            }
            return Some(json!({"ok": true}));
        }
        let view = payload.view.as_ref()?;
        let Stage::Choosing {
            view: root, review, ..
        } = &mut draft.stage
        else {
            return None;
        };
        if view.callback_id == views::CONFIRM && payload.kind == "view_submission" {
            let pending = review.as_ref()?;
            if view.root_view_id.as_deref() != Some(root.as_str())
                || view.private_metadata != pending.metadata
            {
                return None;
            }
            let pending = review.take()?;
            let live = pending.batch.request.choices(&state.bridge).await.ok()?;
            if !pending
                .batch
                .remaining
                .iter()
                .all(|target| live.contains(target))
            {
                return Some(views::changed());
            }
            self.save(&id, &pending.batch).await.ok()?;
            draft.stage = Stage::Confirmed;
            self.drafts.lock().await.remove(&id);
            self.launch(state, id, false);
            return Some(json!({"response_action": "clear"}));
        }
        if view.id != *root
            || view.callback_id != views::CHOOSE
            || view.private_metadata != id.as_str()
        {
            return None;
        }
        if payload.kind == "block_suggestion" {
            if payload.block_id.as_deref() != Some(views::PROJECTS) {
                return None;
            }
            let targets = draft.request.choices(&state.bridge).await.ok()?;
            return Some(views::suggestions(&id, targets, payload.value.as_deref()?));
        }
        *review = None;
        let mut request = draft.request.clone();
        let values = view.state.as_ref()?.get("values")?;
        if let Err(why) = views::read_request(&mut request.work, values) {
            return Some(why);
        }
        let live = request.choices(&state.bridge).await.ok()?;
        let targets = match views::selection(&id, live, values) {
            Some(targets) => targets,
            None => return Some(views::select_again()),
        };
        let revision = digest(json!([root, request.work, targets]));
        let metadata = format!("{}|{}", id.as_str(), revision.hex());
        let shown = views::review(&metadata, &request.work, &targets);
        *review = Some(Box::new(Review {
            metadata,
            batch: Batch::new(request, targets),
        }));
        Some(json!({"response_action": "push", "view": shown}))
    }
}
