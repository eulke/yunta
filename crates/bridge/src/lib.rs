//! What a bridge between Yunta and another tool is built from.
//!
//! A bridge is a program of its own that listens to a tool, such as a chat or a tracker, and speaks
//! with a Yunta server as any other client does. Settings can install its program. What the tool has, what
//! is said in it, where and to whom, is for the bridge alone. The server offers every bridge the same
//! five things, and this crate is the short way to them:
//!
//! 1. **It presents itself.** Its name is the name of its token, of the role `bridge_relay`, and
//!    [`Bridge::connect`] says what screens call it, its facts and its accounts.
//! 2. **It acts for a person** of the tool with [`Bridge::person`], once an administrator has linked
//!    their account. The server says who they are and what they may do.
//! 3. **It brings work** with [`Bridge::work_item`] and [`Bridge::submit_event`], with labels and
//!    facts that the rules of the server read to say where it goes.
//! 4. **It finds its own again** by a [`Bridge::reference`], a text that only the bridge reads.
//! 5. **It hears what happens** in the runs with [`RunningBridge::follow`].
//!
//! Its map:
//!
//! - `connection`: the connection of a bridge, and the people it asks for.
//! - `work`: the work it brings, and what whoever asked for it is told of what did not start.
//! - [`command`], [`command_words`], [`written_command`]: `/yunta` commands, and the run each goes
//!   to. `apply` applies one and [`refusal`] says who is told that it is refused.
//! - `running`: what a bridge does until it is stopped. `events` is the part that hears from Yunta,
//!   and [`event_name`] names a message that tells one.
//! - [`webhook`], [`deliveries`]: how a tool signs, repeats and slows down its requests.
//! - [`links`]: addresses of a run and a decision in Yunta, safe to write where anybody reads.
//! - [`program`]: the options, the start and the end of the program.
//! - [`managed`]: how the host checks a connection and runs a bridge through a private pipe.
//!
//! A bridge kept outside Yunta needs no other crate of it: [`domain`], [`protocol`] and [`render`]
//! are those of this version. This one brings the items of a tracker and says how their runs end:
//!
//! ```no_run
//! use std::net::SocketAddr;
//! use std::process::ExitCode;
//! use std::sync::Arc;
//!
//! use axum::body::Bytes;
//! use axum::extract::State;
//! use axum::http::{HeaderMap, StatusCode};
//! use axum::response::{IntoResponse, Response};
//! use axum::{routing::post, Router};
//! use clap::Parser;
//! use serde_json::json;
//! use yunta_bridge::domain::{bridges::BridgeDescription, ingestion::WorkItemPayload};
//! use yunta_bridge::program::{self, BridgeOptions, NotStarted};
//! use yunta_bridge::{webhook, Bridge, DefaultPlace, RunningBridge};
//!
//! /// Connects the tracker with Yunta.
//! #[derive(Parser)]
//! struct Options {
//!     #[command(flatten)]
//!     bridge: BridgeOptions,
//!     #[arg(long, default_value = "127.0.0.1:8790")]
//!     listen: SocketAddr,
//!     /// What the tracker signs its events with.
//!     #[arg(long, env = "TRACKER_SECRET", hide_env_values = true)]
//!     secret: String,
//! }
//!
//! struct Tracker {
//!     bridge: Bridge,
//!     place: DefaultPlace,
//!     secret: String,
//! }
//!
//! /// What the tracker sends when somebody puts a label on an item.
//! #[derive(serde::Deserialize)]
//! struct Labeled {
//!     event: String,
//!     item: String,
//!     title: String,
//!     labels: Vec<String>,
//! }
//!
//! async fn labeled(
//!     State(tracker): State<Arc<Tracker>>,
//!     headers: HeaderMap,
//!     body: Bytes,
//! ) -> Response {
//!     let Tracker { bridge, place, secret } = &*tracker;
//!     let signature = headers.get("x-signature").and_then(|signed| signed.to_str().ok());
//!     if !webhook::is_signed(secret, "sha256=", &body, signature.unwrap_or_default()) {
//!         return StatusCode::UNAUTHORIZED.into_response();
//!     }
//!     let Ok(sent) = serde_json::from_slice::<Labeled>(&body) else {
//!         return StatusCode::BAD_REQUEST.into_response();
//!     };
//!     let item = WorkItemPayload {
//!         title: sent.title,
//!         labels: sent.labels,
//!         ..WorkItemPayload::default()
//!     };
//!     let work = bridge.work_item(sent.item, Some(&sent.event), place, item);
//!     let brought = bridge.submit_event(work).await;
//!     webhook::answer(brought.map(|places| json!({ "brought": places })))
//! }
//!
//! async fn start(options: Options) -> Result<RunningBridge, NotStarted> {
//!     let Options { bridge: common, listen, secret } = options;
//!     let bridge = common.connect(&BridgeDescription::new("Tracker", "1.0.0")).await?;
//!     let mut running = RunningBridge::new(&bridge);
//!     let (reader, every) = (common.reader(&bridge), common.poll_interval());
//!     let told = running.follow(reader, every, |event| async move {
//!         println!("{} of run {}", event.kind, event.run_id);
//!         Ok(())
//!     });
//!     told.await?;
//!     let tracker = Tracker { bridge, place: common.place, secret };
//!     let routes = Router::new().route("/webhook", post(labeled)).with_state(Arc::new(tracker));
//!     running.listen(listen, routes).await?;
//!     Ok(running)
//! }
//!
//! #[tokio::main]
//! async fn main() -> ExitCode {
//!     program::run(start(Options::parse())).await
//! }
//! ```

mod apply;
pub mod command;
pub mod command_words;
mod connection;
pub mod deliveries;
mod events;
pub mod links;
pub mod managed;
pub mod program;
pub mod refusal;
mod running;
pub mod webhook;
mod work;
pub mod written_command;

pub use connection::{Bridge, Person};
pub use events::event_name;
pub use running::RunningBridge;
pub use work::DefaultPlace;
pub use {yunta_domain as domain, yunta_protocol as protocol, yunta_render as render};
