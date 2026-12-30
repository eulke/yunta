//! CLI handlers for `yunta bridge` and `yunta identity`.

#[cfg(unix)]
use std::ffi::OsString;

use serde_json::json;
use yunta_domain::id::BridgeName;
use yunta_protocol::bridges::BridgeListResult;
#[cfg(unix)]
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;

use super::{CliOutput, CommandCtx};
#[cfg(unix)]
use crate::bridges::{self, Installed, Release};
#[cfg(unix)]
use crate::cli::GlobalFlags;
use crate::cli::{BridgeAction, IdentityAction};

#[cfg(unix)]
pub fn connector_catalog(
    directories: &[std::path::PathBuf],
    publisher: &str,
    flags: &GlobalFlags,
) -> CliOutput {
    let rendered = yunta_server::connectors::catalog_from_directories(directories, publisher)
        .and_then(|catalog| {
            serde_json::to_string_pretty(&catalog).map_err(|error| error.to_string())
        });
    match rendered {
        Ok(json) => CliOutput::ok(format!("{json}\n")),
        Err(why) => refused(&why, flags),
    }
}

/// Installs `bridge` on this computer, which asks nothing of a server.
#[cfg(unix)]
pub async fn install_bridge(
    installed: &Installed,
    bridge: &str,
    release: &Release,
    flags: &GlobalFlags,
) -> CliOutput {
    match installed.install(bridge, release).await {
        Ok((name, program)) if flags.json => {
            CliOutput::ok(format!("{}\n", json!({ "name": name, "program": program })))
        }
        Ok((name, program)) => CliOutput::ok(format!(
            "Installed the bridge `{name}` in {}\nRead its options with `yunta bridge {name} --help`\n",
            program.display()
        )),
        Err(why) => refused(&why, flags),
    }
}

/// Removes the program of the bridge `name` from this computer, which asks nothing of a server.
/// The bridge can go on in another place, so the server knows it as before.
#[cfg(unix)]
pub fn remove_bridge(installed: &Installed, name: &BridgeName, flags: &GlobalFlags) -> CliOutput {
    match installed.remove(name) {
        Ok(true) if flags.json => CliOutput::ok(format!("{}\n", json!({ "name": name }))),
        Ok(true) => CliOutput::ok(format!(
            "Removed the bridge `{name}` from this computer\nThe server forgets it with `yunta bridge forget {name}`\n"
        )),
        Ok(false) => refused(&format!("`{name}` is not installed here"), flags),
        Err(why) => refused(&format!("cannot remove `{name}`: {why}"), flags),
    }
}

/// Runs the bridge that `line` names, in the place of this process. What it gives is why it does
/// not run.
#[cfg(unix)]
pub fn run_bridge(installed: &Installed, line: &[OsString], flags: &GlobalFlags) -> CliOutput {
    let (server, token) = (flags.server.as_deref(), flags.token.as_deref());
    match bridges::run(installed, line, server, token) {
        Err(why) => refused(&why, flags),
        Ok(never) => match never {},
    }
}

#[cfg(unix)]
fn refused(why: &str, flags: &GlobalFlags) -> CliOutput {
    let error = ProtocolError::refused("bridge", why);
    super::render_error_output(&error, flags, super::StreamContext::detect())
}

/// Asks the server for what `action` wants of it. The bridges `installed` on this computer are told
/// with the ones it knows.
pub(super) async fn handle_bridge(
    ctx: &CommandCtx<'_>,
    installed: &[BridgeName],
    action: BridgeAction,
) -> CliOutput {
    match action {
        BridgeAction::List => list(ctx, installed).await,
        BridgeAction::Forget { name } => {
            ctx.exec(Method::BridgeForget, json!({ "name": name }))
                .await
        }
        #[cfg(unix)]
        BridgeAction::Catalog { .. }
        | BridgeAction::Install { .. }
        | BridgeAction::Remove { .. }
        | BridgeAction::Run(_) => ctx.render_usage_error(
            "bridge_binary_required",
            "Bridges are installed, removed, and run by the `yunta` binary.",
            2,
        ),
    }
}

/// The bridges the server knows and the `installed` ones. Those are told also when the server does
/// not answer who it knows, as it answers a bridge.
async fn list(ctx: &CommandCtx<'_>, installed: &[BridgeName]) -> CliOutput {
    let (mut answer, refused) = match ctx.invoke(Method::BridgeList, json!({})).await {
        Ok(known) => (known, None),
        Err(refused) if installed.is_empty() => return ctx.render_error(&refused),
        Err(refused) => (json!({ "items": [] }), Some(refused)),
    };
    let known = serde_json::from_value::<BridgeListResult>(answer.clone());
    let mut out = if ctx.flags.json || ctx.flags.tsv {
        if let Some(answer) = answer.as_object_mut() {
            answer.insert("installed".into(), json!(installed));
        }
        ctx.format_output(Method::BridgeList, &answer, None)
    } else {
        let known = known.map(|known| known.items).unwrap_or_default();
        let list = yunta_render::method_views::render_bridge_list(&known, installed);
        CliOutput::ok(ctx.draw(&list, false))
    };
    if let Some(refused) = refused {
        let refused = ctx.render_error(&refused);
        out.stderr = refused.stderr;
        out.exit_code = refused.exit_code;
    }
    out
}

pub(super) async fn handle_identity(ctx: &CommandCtx<'_>, action: IdentityAction) -> CliOutput {
    match action {
        IdentityAction::List { bridge, person } => {
            let of = json!({ "bridge": bridge, "subject": person });
            ctx.exec(Method::IdentityList, of).await
        }
        IdentityAction::Link {
            bridge,
            account,
            person,
        } => {
            let link = json!({ "bridge": bridge, "account": account, "subject": person });
            ctx.exec(Method::IdentityLink, link).await
        }
        IdentityAction::Unlink { bridge, account } => {
            let link = json!({ "bridge": bridge, "account": account });
            ctx.exec(Method::IdentityUnlink, link).await
        }
    }
}
