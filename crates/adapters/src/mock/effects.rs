//! What a scripted session writes, which of it its fence or its confinement
//! keeps out, and how writes judged one by one are asked of the engine's
//! [`PolicyBroker`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use yunta_core::fence::{Fence, Verdict};
use yunta_core::port::{PolicyBroker, SessionOpenRequest, WriteDecision};
use yunta_core::{AdapterError, FenceLevel, ProviderId, Result, SessionId};

use super::fixture::{MockEffect, Via};

/// A turn's effects, each asked of the engine's policy broker before it is written.
pub(super) struct Asked {
    pub(super) provider: ProviderId,
    pub(super) broker: Arc<dyn PolicyBroker>,
    pub(super) cwd: PathBuf,
    pub(super) effects: Vec<MockEffect>,
}

impl Asked {
    /// Whether any effect is asked of the engine: a write made through a shell
    /// command reaches no policy broker write check.
    pub(super) fn asks(&self) -> bool {
        self.effects.iter().any(|effect| effect.via == Via::Tool)
    }

    /// Asks the policy broker about each tool effect and writes the ones it
    /// allows, then notifies `on_file_written`. A refused write is skipped: the
    /// broker's refusal is the answer, not a failed session. A write made
    /// through a shell command reaches no tool write check, so the command
    /// effects handed here, which have landed, are written as they are made.
    pub(super) async fn written(&self, session: &SessionId) -> std::result::Result<(), String> {
        for effect in &self.effects {
            if effect.via == Via::Command {
                write_effect(&self.provider, &self.cwd, effect).map_err(|e| e.to_string())?;
                continue;
            }
            let decision = self
                .broker
                .authorize_write(session, std::slice::from_ref(&effect.path))
                .await;
            if decision != WriteDecision::Allow {
                continue;
            }
            write_effect(&self.provider, &self.cwd, effect).map_err(|e| e.to_string())?;
            self.broker
                .on_file_written(session, std::slice::from_ref(&effect.path))
                .await;
        }
        Ok(())
    }
}

/// Whether an effect lands. A command effect lands by the confinement's
/// judgement of its write by directory, as a filesystem sandbox judges it.
/// A tool effect under a filesystem fence lands by the same judgement of
/// its path: that sandbox knows nothing of globs, so no scope is judged
/// here. A fence judged per tool call, or none at all, lets a tool effect
/// land, and the engine's policy broker or its post-check judges what follows.
fn lands(req: &SessionOpenRequest, fence_level: FenceLevel, effect: &MockEffect) -> bool {
    match effect.via {
        Via::Command => req
            .confinement
            .command_may_write(&req.cwd, &req.cwd.join(&effect.path)),
        Via::Tool => match fence_level {
            FenceLevel::None | FenceLevel::ToolCalls => true,
            FenceLevel::Filesystem => matches!(
                Fence::everything(req.fence.advice).judge(&req.cwd, &effect.path, &req.confinement),
                Verdict::Allowed
            ),
        },
    }
}

/// The effects a session that asks the engine per write is handed: every
/// tool effect, which the policy broker judges as it is asked, and each command
/// effect that lands, since no broker sees a command's write.
pub(super) fn landing(
    req: &SessionOpenRequest,
    fence_level: FenceLevel,
    effects: &[MockEffect],
) -> Vec<MockEffect> {
    effects
        .iter()
        .filter(|effect| effect.via == Via::Tool || lands(req, fence_level, effect))
        .cloned()
        .collect()
}

/// Applies one turn's effects under the request's `cwd`, leaving out
/// the ones that do not land: a write the fence or the confinement refuses
/// is blocked before it lands. A refused write is reported by nothing, as
/// a sandbox reports nothing.
pub(super) fn apply_effects(
    provider: &ProviderId,
    effects: &[MockEffect],
    req: &SessionOpenRequest,
    fence_level: FenceLevel,
) -> Result<()> {
    for effect in effects {
        if !lands(req, fence_level, effect) {
            continue;
        }
        write_effect(provider, &req.cwd, effect)?;
    }
    Ok(())
}

/// Writes one scripted effect under `cwd`, creating what it lies under.
pub(super) fn write_effect(provider: &ProviderId, cwd: &Path, effect: &MockEffect) -> Result<()> {
    let full_path = cwd.join(&effect.path);
    let io_err = |action: String, source: std::io::Error| AdapterError::AdapterIo {
        adapter: provider.clone(),
        action,
        source,
    };
    if let Some(parent) = full_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| io_err(format!("create directories for {}", full_path.display()), e))?;
    }
    std::fs::write(&full_path, &effect.content)
        .map_err(|e| io_err(format!("write {}", full_path.display()), e))
}
