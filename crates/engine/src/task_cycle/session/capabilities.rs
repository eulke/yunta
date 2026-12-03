//! Negotiated-capability evaluation after opening or resuming a session.

use std::time::Duration;

use yunta_core::events::{EventPayload, SessionEvent, TokenUsage};
use yunta_core::port::{absence_of, Absence, AgentSession, ProviderRuntime, SessionOpenRequest};
use yunta_core::{AdapterError, Capabilities, Capability, TieredCapabilities};

use super::super::dispatch::{BudgetCarry, DispatchError, Opening};
use super::super::stream::{emit_audit, Terms};
use super::super::SessionObserver;

pub(super) fn build_terms<'a>(
    runtime: &'a dyn ProviderRuntime,
    request: &SessionOpenRequest,
    audit: Option<(&'a dyn SessionObserver, &'a yunta_core::NodeId)>,
    capabilities: Capabilities,
    budget_carry: Option<BudgetCarry>,
) -> Terms<'a> {
    let carry = budget_carry.unwrap_or(BudgetCarry::of(
        request.budget,
        TokenUsage::default(),
        Duration::ZERO,
    ));
    Terms {
        adapter: runtime,
        capabilities,
        audit,
        agent: request.agent.as_ref().map(|agent| agent.name.clone()),
        effort: request.effort,
        budget: request.budget,
        initial_budget: carry.initial,
        earlier_tokens: carry.earlier_tokens,
        elapsed_before: carry.elapsed_before,
        confinement: yunta_core::events::ConfinementRecord::of(&request.confinement),
        counts_cap_mid_session: capabilities.mid_session_token_cap,
        redactor: request.redactor(),
    }
}

/// Records the degradation a session owes when its budget caps tokens and its
/// adapter does not count the cap mid-session: the cap is read once, when the
/// session closes. Recorded before the session opens, so the log says so
/// before the session can spend anything.
pub(super) async fn record_cap_at_session_end(terms: &Terms<'_>) -> Result<(), DispatchError> {
    if terms.budget.max_tokens.is_none()
        || terms.counts_cap_mid_session
        || !terms.capabilities.usage_reporting
    {
        return Ok(());
    }
    let degraded = yunta_core::events::CapabilityDegradedPayload::new(
        yunta_core::Capability::MidSessionTokenCap,
        terms.adapter.id().clone(),
        yunta_core::port::Policy::CapAtSessionEnd,
    );
    emit_audit(
        terms.audit,
        EventPayload::Session(SessionEvent::CapabilityDegraded(degraded)),
    )
    .await
    .map_err(DispatchError::Audit)
}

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
