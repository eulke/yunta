//! Negotiated-capability evaluation after opening or resuming a session.

use yunta_core::events::{EventPayload, SessionEvent};
use yunta_core::port::{absence_of, Absence, AgentSession, ProviderRuntime, SessionOpenRequest};
use yunta_core::{AdapterError, Capabilities, Capability, TieredCapabilities};

use super::super::dispatch::{DispatchError, Opening};
use super::super::stream::emit_audit;
use super::super::SessionObserver;

/// Evaluates `runtime.tiered_capabilities()` against `session.capabilities()`
/// before Turn 1 starts, failing if a required `FailAtCheck` capability dropped
/// and emitting one `CapabilityDegraded` event per degraded capability.
pub(super) async fn evaluate_tiered(
    runtime: &dyn ProviderRuntime,
    session: &mut dyn AgentSession,
    request: &SessionOpenRequest,
    opening: &Opening<'_>,
    audit: Option<(&dyn SessionObserver, &yunta_core::NodeId)>,
    emitted: &mut Vec<Capability>,
) -> Result<Capabilities, DispatchError> {
    let tiered = runtime.tiered_capabilities();
    let resolved = TieredCapabilities {
        minimum: tiered.minimum,
        negotiated: session.capabilities(),
    };
    let effective = resolved.effective();
    for cap in resolved.degraded() {
        if emitted.contains(&cap) {
            continue;
        }
        record_or_fail_degraded(
            runtime, session, request, opening, audit, emitted, effective, cap,
        )
        .await?;
    }
    Ok(effective)
}

#[allow(clippy::too_many_arguments)]
async fn record_or_fail_degraded(
    runtime: &dyn ProviderRuntime,
    session: &mut dyn AgentSession,
    request: &SessionOpenRequest,
    opening: &Opening<'_>,
    audit: Option<(&dyn SessionObserver, &yunta_core::NodeId)>,
    emitted: &mut Vec<Capability>,
    effective: Capabilities,
    cap: Capability,
) -> Result<(), DispatchError> {
    match absence_of(cap) {
        Absence::Resting => Ok(()),
        Absence::FailAtCheck => {
            handle_fail_at_check(runtime, session, request, opening, audit, emitted, cap).await
        }
        Absence::DegradeWith(policy) => {
            if !capability_requested(request, opening, effective, cap) {
                return Ok(());
            }
            emit_degraded(runtime, audit, emitted, cap, *policy).await
        }
    }
}

fn capability_requested(
    request: &SessionOpenRequest,
    opening: &Opening<'_>,
    effective: Capabilities,
    cap: Capability,
) -> bool {
    match cap {
        Capability::ResumeSession => opening.resume.is_some(),
        Capability::Skills => !request.skills.is_empty(),
        Capability::UsageReporting => request.budget.max_tokens.is_some(),
        Capability::MidSessionTokenCap => {
            request.budget.max_tokens.is_some() && effective.usage_reporting
        }
        Capability::Fence => {
            request.fence.allowed.is_some() || !request.confinement.writes_worktree()
        }
        Capability::NetworkIsolation => !request.confinement.network,
        Capability::PermissionProfiles | Capability::CustomAgents | Capability::RunTools => true,
    }
}

async fn handle_fail_at_check(
    runtime: &dyn ProviderRuntime,
    session: &mut dyn AgentSession,
    request: &SessionOpenRequest,
    opening: &Opening<'_>,
    audit: Option<(&dyn SessionObserver, &yunta_core::NodeId)>,
    emitted: &mut Vec<Capability>,
    cap: Capability,
) -> Result<(), DispatchError> {
    let required = match cap {
        Capability::PermissionProfiles => true,
        Capability::CustomAgents => request.agent.is_some(),
        Capability::RunTools => opening.run_tools_required,
        _ => true,
    };
    if required {
        // best-effort: releasing a session whose negotiated capabilities failed
        let _ = session.release().await;
        return Err(DispatchError::Adapter(AdapterError::Adapter {
            adapter: runtime.id().clone(),
            message: format!("negotiated session dropped required capability `{cap}`"),
        }));
    }
    if cap == Capability::RunTools && request.run_tools_endpoint.is_some() {
        emit_degraded(
            runtime,
            audit,
            emitted,
            cap,
            yunta_core::port::Policy::NoRunTools,
        )
        .await?;
    }
    Ok(())
}

async fn emit_degraded(
    runtime: &dyn ProviderRuntime,
    audit: Option<(&dyn SessionObserver, &yunta_core::NodeId)>,
    emitted: &mut Vec<Capability>,
    cap: Capability,
    policy: yunta_core::port::Policy,
) -> Result<(), DispatchError> {
    emitted.push(cap);
    let degraded =
        yunta_core::events::CapabilityDegradedPayload::new(cap, runtime.id().clone(), policy);
    emit_audit(
        audit,
        EventPayload::Session(SessionEvent::CapabilityDegraded(degraded)),
    )
    .await
    .map_err(DispatchError::Audit)
}
