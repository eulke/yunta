//! The input a workflow reads as what the person asks a run for: the one that says
//! `request: true`, else the one string input it requires that says nothing of it.

use yunta_core::Workflow;

/// A workflow of one step whose `inputs:` block is `inputs`.
fn taking(inputs: &str) -> Workflow {
    let text = format!(
        "name: shape\ninputs:\n{inputs}nodes:\n  - {{ id: only, kind: bash, run: \"true\" }}\n"
    );
    Workflow::parse(&text).expect("a workflow")
}

/// The name of the input `workflow` reads as its request, where it reads one.
fn request(workflow: &Workflow) -> Option<String> {
    workflow.request().map(|(name, _)| name.to_string())
}

/// A workflow that needs one thing typed in words reads it as the request with nothing
/// marked: neither an optional string nor a required number stands in its way.
#[test]
fn the_one_required_string_that_says_nothing_is_the_request() {
    let workflow = taking(
        "  idea: { type: string }\n  tone: { type: string, default: plain }\n  \
         count: { type: number }\n",
    );
    assert_eq!(request(&workflow).as_deref(), Some("idea"));
}

/// `request: false` says an input is not the request: alone, it leaves the workflow with
/// none; beside another required string, that other one is the request.
#[test]
fn an_input_that_says_request_false_is_never_the_request() {
    let alone = taking("  idea: { type: string, request: false }\n");
    assert_eq!(request(&alone), None);
    let beside = taking("  idea: { type: string }\n  title: { type: string, request: false }\n");
    assert_eq!(request(&beside).as_deref(), Some("idea"));
}

/// Two required strings that say nothing leave the workflow with no request: neither is
/// taken for the other.
#[test]
fn two_required_strings_that_say_nothing_leave_no_request() {
    let workflow = taking("  idea: { type: string }\n  title: { type: string }\n");
    assert_eq!(request(&workflow), None);
}

/// The input that says `request: true` is the request, beside a required string that says
/// nothing and comes first.
#[test]
fn the_input_that_says_request_true_is_the_request() {
    let workflow = taking("  idea: { type: string }\n  topic: { type: string, request: true }\n");
    assert_eq!(request(&workflow).as_deref(), Some("topic"));
}

/// A string with a `default` is not required, so it is never taken for the request.
#[test]
fn a_string_with_a_default_is_not_taken_for_the_request() {
    let workflow = taking("  branch: { type: string, default: main }\n");
    assert_eq!(request(&workflow), None);
}
