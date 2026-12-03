//! What probing the host's OS sandbox answered, as its doctor row.

use surco::components::{Check, Fix, Found};

/// What probing the host's OS sandbox mechanism answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxReport {
    pub kind: String,
    pub filesystem_isolation: bool,
    pub network_isolation: bool,
    pub diagnostic: Option<String>,
}

pub(super) fn sandbox_check(report: &SandboxReport) -> Check {
    if report.filesystem_isolation && report.network_isolation {
        return Check::new(
            Found::Holds,
            "sandbox",
            format!("{} (filesystem and network)", report.kind),
        )
        .brief(report.kind.as_str());
    }
    if report.filesystem_isolation {
        let mut check = Check::new(
            Found::Caution,
            "sandbox",
            format!("{} (filesystem only)", report.kind),
        );
        if let Some(detail) = report.diagnostic.as_deref() {
            check = check.so(detail);
        }
        return check;
    }
    let said = report
        .diagnostic
        .as_deref()
        .unwrap_or("OS sandbox unavailable");
    Check::new(Found::Caution, "sandbox", said).fix(Fix::said(
        "install bubblewrap (`bwrap`) with unprivileged user namespaces enabled",
    ))
}
