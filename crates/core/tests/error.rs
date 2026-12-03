//! [`AdapterError::Unsupported`] names the adapter and the capability it
//! does not have, and is a `std::error::Error` a caller can carry as a
//! source.

use yunta_core::{AdapterError, Capability};

#[test]
fn unsupported_displays_adapter_and_capability() {
    let err = AdapterError::Unsupported {
        adapter: "mock".into(),
        what: Capability::ResumeSession,
    };
    assert_eq!(
        err.to_string(),
        "provider `mock` does not support `resume_session`"
    );
}

#[test]
fn unsupported_is_a_std_error() {
    let err = AdapterError::Unsupported {
        adapter: "mock".into(),
        what: Capability::ResumeSession,
    };
    let _: &dyn std::error::Error = &err;
}
