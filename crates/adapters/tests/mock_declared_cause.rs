//! A fixture's declared cause is validated against the shared failure
//! classifier table.

use yunta_adapters::MockFixture;

#[test]
fn a_mismatched_declared_cause_is_refused() {
    let yaml =
        "sessions:\n  - outcome: { type: failed, message: \"401 Unauthorized\", cause: final }\n";
    let refused = MockFixture::parse_without_a_run(yaml)
        .expect_err("auth error classifies as authentication, not final");
    let said = refused.to_string();
    assert!(
        said.contains("final") && said.contains("authentication"),
        "the refusal names both causes: {said}"
    );
}

#[test]
fn a_matching_declared_cause_is_accepted() {
    let yaml =
        "sessions:\n  - outcome: { type: failed, message: \"ECONNREFUSED\", cause: unreachable }\n";
    MockFixture::parse_without_a_run(yaml).expect("transport failure classifies as unreachable");
}
