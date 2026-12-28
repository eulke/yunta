//! What the workflows of the project are and what its agents do in them. One story goes from a
//! request to a pull request: the retries of a webhook wait twice as long each time, and nothing
//! limits the wait. The small ones each stop at one thing a run can wait for.

use serde_json::{json, Value};
use yunta_providers::port::SessionFailureCause;

use crate::cast::{answers_notes, runs, says, stays_in, submits, writes, Act, Scene};
use crate::project::GUIDE;

pub const REQUEST: &str =
    "Cap webhook retry backoff at 30 seconds and cover the attempt 64 overflow";

pub const SMALL_REQUEST: &str = "Say in the guide when the wait stops growing";

pub const WEBHOOKS: &str = r#"version: 1
description: Plans a change, builds it with proof and ships it.
inputs: { request: { type: text } }
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  plan:
    kind: agent
    permissions: read
    prompt: "Write the plan of this change: ${inputs.request}"
    outputs: { tasks: tasks }
  spec:
    kind: agent
    permissions: read
    prompt: Write one proof for each task of the plan.
    context: [nodes.plan.tasks]
    outputs: { spec: spec }
  approve-plan:
    kind: gate
    message: Approve the plan and its proofs before anyone writes code?
    shows: [nodes.plan.tasks, nodes.spec.spec]
    options:
      - { id: approve, label: Approve plan }
      - { id: adjust, label: Ask for changes, to: plan }
  implement:
    kind: tasks
    plan: nodes.plan.tasks
    spec: nodes.spec.spec
    after: [approve-plan]
    prompt: Build the task you are given.
    concurrency: 2
  review:
    kind: agent
    runners: [reviewer, reviewer-alt]
    after: [implement]
    prompt: Review the whole change.
    context: [changes]
    criteria:
      - { expect: 'open("major") == 0', proves: Nothing major is open }
  tests: { kind: command, run: test, invariant: true }
  ship:
    kind: gate
    after: [review]
    message: Ship the change as a pull request?
    shows: [changes, findings]
    options:
      - { id: ship, label: Ship pull request }
      - { id: adjust, label: Ask for changes, to: plan }
  pr:
    kind: pull_request
    after: [ship]
    title: Cap the wait between webhook retries
"#;

const CAPPED: &str = "use crate::attempt::Attempt;

/// Longest wait between webhook retries, in milliseconds.
const MAX_RETRY_DELAY_MS: u64 = 30_000;

pub fn retry_delay_ms(attempt: Attempt) -> u64 {
    1_000u64
        .saturating_mul(attempt.factor())
        .min(MAX_RETRY_DELAY_MS)
}
";

fn proof(name: &str, looks_for: &str, file: &str, says: &str) -> String {
    format!(
        "#!/bin/sh\n# {name}\ngrep -q '{looks_for}' {file} || {{ echo '{says}' >&2; exit 1; }}\n"
    )
}

/// The plan as the agent first writes it, or after a person asked for one more proof.
pub fn plan(adjusted: bool) -> Value {
    let mut plan = json!({
        "summary": "Every wait goes through one capped function, and attempt 64 stops overflowing.",
        "description": "Retries double their wait without a limit. Past attempt 5 a customer waits minutes, and attempt 64 overflows the shift.",
        "design": "`retry_delay_ms` multiplies with saturation and takes the smaller of the result and `MAX_RETRY_DELAY_MS`. `Attempt::factor` shifts with a check.",
        "choices": [
            { "id": "where", "question": "Where does the cap live?", "choice": "One constant in src/retry.rs",
              "alternatives": ["A setting per customer", "An environment variable"],
              "why": "Every caller goes through retry_delay_ms, so one place covers them all." },
            { "id": "past-64", "question": "What happens from attempt 64 on?", "choice": "It keeps waiting 30 seconds",
              "alternatives": ["Stop retrying", "Return an error"],
              "why": "The delivery queue already decides when to give up." }
        ],
        "shapes": [],
        "risks": ["A customer that relies on waits above 30 seconds sees more requests."],
        "out_of_scope": ["Jitter between customers"],
        "tasks": [
            { "id": "cap", "title": "Cap the delay at 30 seconds",
              "scope": ["src/retry.rs", "tests/caps_at_thirty_seconds.sh"],
              "criteria": [{ "cmd": "grep -q 'min(MAX_RETRY_DELAY_MS)' src/retry.rs", "proves": "Attempt 9 waits 30 seconds, not 512", "proof": [] }],
              "changes": [{ "at": "src/retry.rs", "what": "Take the smaller of the doubled wait and one constant", "code": "const MAX_RETRY_DELAY_MS: u64 = 30_000;" }] },
            { "id": "overflow", "title": "Stop attempt 64 from overflowing", "depends_on": ["cap"],
              "scope": ["src/attempt.rs", "tests/attempt_64_stays_bounded.sh"],
              "criteria": [{ "cmd": "grep -q 'checked_shl' src/attempt.rs", "proves": "Attempt 64 stays bounded", "proof": [] }],
              "changes": [{ "at": "src/attempt.rs", "what": "Shift with a check" }] },
            { "id": "docs", "title": "State the cap in the webhook guide", "depends_on": ["cap"],
              "scope": ["docs/webhooks.md", "tests/guide_names_the_cap.sh"],
              "criteria": [{ "cmd": "grep -q 'up to 30 seconds' docs/webhooks.md", "proves": "The guide names the cap", "proof": [] }],
              "changes": [{ "at": "docs/webhooks.md", "what": "Name the longest wait" }] }
        ]
    });
    if adjusted {
        let cap = &mut plan["tasks"][0];
        cap["notes"] = json!("Attempts 0 to 4 stay at 1, 2, 4, 8 and 16 seconds.");
        cap["criteria"].as_array_mut().unwrap().push(json!({
            "cmd": "grep -q 'attempt.factor()' src/retry.rs", "guard": true, "proof": [],
            "proves": "Attempts 0 to 4 keep the waits they have today",
        }));
    }
    plan
}

fn proofs() -> Value {
    let task = |file: &str, content: String, proves: &str| {
        json!({
            "files": [{ "path": file, "content": content }],
            "tests": [{ "cmd": format!("sh {file}"), "proves": proves }],
        })
    };
    json!({ "tasks": {
        "cap": task(
            "tests/caps_at_thirty_seconds.sh",
            proof("caps_at_thirty_seconds", "min(MAX_RETRY_DELAY_MS)", "src/retry.rs", "attempt 9 waits 512 seconds, not 30"),
            "Attempt 9 waits 30 seconds",
        ),
        "overflow": task(
            "tests/attempt_64_stays_bounded.sh",
            proof("attempt_64_stays_bounded", "checked_shl", "src/attempt.rs", "attempt 64 overflows: 1 << 64"),
            "Attempt 64 stays bounded",
        ),
        "docs": task(
            "tests/guide_names_the_cap.sh",
            proof("guide_names_the_cap", "up to 30 seconds", "docs/webhooks.md", "the guide does not name the cap"),
            "The guide names the cap",
        ),
    } })
}

fn guide() -> String {
    GUIDE.replace("the one before.", "the one before, up to 30 seconds.")
}

fn overflow() -> String {
    crate::project::ATTEMPT.replace(
        "1 << self.0",
        "1u64.checked_shl(self.0).unwrap_or(u64::MAX)",
    )
}

pub fn webhooks(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told("### Current Task (`") {
        return builds(scene);
    }
    if scene.is_told("Write the plan of this change") {
        plans(scene)
    } else if scene.is_told("Write one proof for each task") {
        let mut acts = vec![says(
            "I am writing one proof for each task, before anyone writes the change.",
        )];
        acts.extend(answers_notes(
            scene,
            "The proof of the first task covers it.",
        ));
        acts.push(submits("spec", proofs()));
        acts.push(says(
            "All three proofs fail on today's code, as they should.",
        ));
        acts
    } else {
        reviews(scene)
    }
}

fn plans(scene: &Scene<'_>) -> Vec<Act> {
    let owed = answers_notes(
        scene,
        "The first task now proves that attempts 0 to 4 keep today's waits.",
    );
    if !owed.is_empty() {
        let mut acts = vec![says(
            "Your note asks for a proof that short waits stay the same. I am adding it to the first task.",
        )];
        acts.extend(owed);
        acts.push(submits("tasks", plan(true)));
        acts.push(says(
            "The first task now proves that the short waits stay as they are.",
        ));
        return acts;
    }
    vec![
        says("Every retry goes through `retry_delay_ms`, so I will start there and then look at who else computes a wait."),
        runs("cat src/retry.rs src/attempt.rs", 2, crate::project::RETRY),
        says("`Attempt::factor` shifts by the attempt number. At 64 the shift overflows, which panics in debug and wraps to 1 in release."),
        stays_in("plan", "grep -rn 'retry' docs"),
        says("One constant in `src/retry.rs` covers every caller. I am writing the plan with three tasks, each with a proof that fails today."),
        submits("tasks", plan(false)),
        says("The plan has three tasks, and each one is proved by a test that fails today."),
    ]
}

fn builds(scene: &Scene<'_>) -> Vec<Act> {
    let builds = |task: &str| scene.is_told(&format!("### Current Task (`{task}`)"));
    let mut acts = answers_notes(scene, "Done as you asked.");
    acts.extend(if builds("cap") {
        vec![
            says("The delay grows without a limit. I am capping it with one constant and a product that saturates."),
            writes("src/retry.rs", CAPPED),
            stays_in("cap", "sh tests/caps_at_thirty_seconds.sh"),
            says("Attempt 9 now waits 30 seconds and the short waits did not move."),
        ]
    } else if builds("overflow") {
        vec![
            says("A shift by 64 has no result in 64 bits. `checked_shl` says so, and the largest number stands in for it."),
            writes("src/attempt.rs", &overflow()),
            stays_in("overflow", "sh tests/attempt_64_stays_bounded.sh"),
            says("Attempt 64 stays bounded."),
        ]
    } else {
        vec![
            says("The guide promises a wait that doubles for ever. I am naming the limit."),
            writes("docs/webhooks.md", &guide()),
            stays_in("docs", "sh tests/guide_names_the_cap.sh"),
            says("The guide says 30 seconds now."),
        ]
    });
    acts
}

fn reviews(scene: &Scene<'_>) -> Vec<Act> {
    let mut acts = vec![
        says("I am reading the whole change against the request and the plan."),
        runs(
            "git diff --stat",
            1,
            " 4 files changed, 21 insertions(+), 3 deletions(-)",
        ),
    ];
    if scene.model == "claude-opus-5-6" {
        acts.push(says("The cap and the shift are right. One small thing: the guide does not say that the wait stops growing after attempt 5."));
        acts.push(Act::Calls(
            "post_finding",
            json!({
                "title": "The guide could say when the wait stops growing",
                "severity": "minor",
                "detail": "A reader learns the limit but not that it is reached at attempt 5.",
                "location": { "kind": "tree", "path": "docs/webhooks.md", "line": 3 },
            }),
        ));
        acts.push(says("Nothing major. One small thing is in the findings."));
    } else {
        acts.push(says("I tried attempts 0, 4, 5, 9, 63, 64 and 200 by hand. All of them stay at or below 30 seconds. I found nothing major."));
    }
    acts
}

pub const SMALL: &[(&str, &str)] = &[
    ("brief", BRIEF),
    ("guide", CHANGE_GUIDE),
    ("report", REPORT),
    ("table", TABLE),
    ("retry", CHANGE_RETRY),
    ("wording", WORDING),
    ("notes", NOTES),
    ("release", RELEASE),
    ("look", LOOK),
    ("waits", WAITS),
    ("fix", FIX),
];

/// An agent asks three things before it writes.
const BRIEF: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
inputs: { request: { type: text } }
nodes:
  brief: { kind: agent, permissions: read, prompt: "Write the brief for this: ${inputs.request}", outputs: { summary: text } }
"#;

/// An agent needs a file outside of what it may edit.
const CHANGE_GUIDE: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
inputs: { request: { type: text } }
nodes:
  change: { kind: agent, permissions: edit, scope: ["src/**"], prompt: "Change the code so it does this: ${inputs.request}" }
"#;

/// A step that fails each time it is tried.
const REPORT: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  report: { kind: command, script: "echo 'no such table: deliveries' >&2; exit 3" }
"#;

/// Two agents ask at once.
const TABLE: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
inputs: { request: { type: text } }
nodes:
  check:
    kind: agent
    permissions: read
    runners: [reviewer, reviewer-alt]
    prompt: "Look for what the table of waits is missing: ${inputs.request}"
    criteria: [{ expect: 'open("major") == 0', proves: Nothing major is missing }]
"#;

/// An agent that works for as long as the test wants.
const CHANGE_RETRY: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
inputs: { request: { type: text } }
nodes:
  change: { kind: agent, permissions: edit, scope: ["src/**"], prompt: "Change every place that names a wait: ${inputs.request}" }
"#;

/// Nothing but a question.
const WORDING: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  copy:
    kind: gate
    ask: always
    message: Which text goes in the guide?
    options: [{ id: short, label: Short }, { id: full, label: Full }]
"#;

/// The workflow [`RELEASE`] calls: it reads the notes and asks before they go out.
const NOTES: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  read: { kind: agent, permissions: read, prompt: Read the release notes., outputs: { summary: text } }
  approve:
    kind: gate
    after: [read]
    ask: always
    message: Publish the release notes?
    options: [{ id: publish, label: Publish }, { id: leave, label: Leave them }]
"#;

const RELEASE: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  build: { kind: command, script: "echo built" }
  notes: { kind: call, after: [build], workflow: notes }
  release: { kind: command, after: [notes], script: "echo released" }
"#;

const LOOK: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  look: { kind: command, script: "echo nothing to change" }
"#;

/// A check sends the run to an agent until the table has its four rows, and nobody has a part in it.
const WAITS: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  write: { kind: agent, permissions: edit, scope: ["docs/**"], prompt: Write a table of waits. }
  check:
    kind: command
    after: [write]
    script: "rows=$(grep -c '^| ' docs/webhooks.md); echo \"$rows of 4 waits are in the table\"; test $rows -ge 4"
    on_failure: { command: { to: fix, max: 5 }, "*": ask }
  fix: { kind: agent, standby: true, permissions: edit, scope: ["docs/**"], prompt: Fix what the check found. }
  publish:
    kind: gate
    after: [check]
    ask: always
    message: Publish the guide?
    options: [{ id: publish, label: Publish }, { id: leave, label: Leave it }]
"#;

/// The guide with the waits of the first `attempts`.
fn guide_with_waits(attempts: u32) -> String {
    let rows = (0..attempts).map(|attempt| format!("| {attempt} | {} s |\n", 1 << attempt));
    format!("{GUIDE}\n{}", rows.collect::<String>())
}

/// One agent plans and builds in the same step.
const FIX: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
inputs: { request: { type: text } }
nodes:
  fix: { kind: tasks, plan: self, prompt: "Plan and fix this: ${inputs.request}" }
"#;

/// How a session starts when somebody answered what the one before it asked.
pub const ANSWERED: &str = "resolved as `";

pub fn small(scene: &Scene<'_>) -> Vec<Act> {
    let asks = |questions: Value| Act::Calls("ask", json!({ "questions": questions }));
    // The answer of a person comes to another session of the same agent.
    let is_answered = scene.is_told(ANSWERED);
    if scene.is_told("Write the brief for this") {
        if is_answered {
            return vec![
                submits("summary", json!("A short guide with a table of waits.")),
                says("The brief is written with your answers."),
            ];
        }
        vec![
            says("Two things change what I write, so I am asking before I start."),
            asks(json!([
                { "id": "reader", "text": "Who reads this guide?", "type": "choice", "values": ["Customers", "Our own support team"], "required": true },
                { "id": "table", "text": "Should it list every wait in a table?", "type": "bool", "required": true, "assumes": "true" },
                { "id": "tone", "text": "Any words to avoid?", "type": "text", "required": false },
            ])),
        ]
    } else if scene.is_told("Change the code so it does this") {
        if is_answered {
            return vec![
                writes("docs/webhooks.md", &guide()),
                says("The guide names the limit now."),
            ];
        }
        vec![
            says("The guide lives in `docs/`, outside of what I may edit."),
            Act::Calls(
                "request_scope",
                json!({
                    "paths": ["docs/webhooks.md"],
                    "reason": "The request changes a sentence of the guide, and it is in docs/webhooks.md.",
                }),
            ),
        ]
    } else if scene.is_told("Look for what the table of waits is missing") {
        if is_answered {
            return vec![says("The table has what it needs.")];
        }
        if scene.model == "claude-opus-5-6" {
            vec![
                says("The table needs to know who reads it."),
                stays_in("reader", "cat docs/webhooks.md"),
                asks(
                    json!([{ "id": "reader", "text": "Who reads this table?", "type": "choice", "values": ["Customers", "Our own support team"], "required": true }]),
                ),
            ]
        } else {
            vec![
                says("The table needs one number I cannot find in the code."),
                stays_in("limit", "grep -rn 'attempts' src docs"),
                asks(
                    json!([{ "id": "limit", "text": "How many attempts does the queue make?", "type": "text", "required": true }]),
                ),
            ]
        }
    } else if scene.is_told("Change every place that names a wait") {
        vec![
            says("I am looking for every place that names a wait."),
            writes("src/retry.rs", CAPPED),
            stays_in("change", "grep -rn 'delay' src"),
            says("One constant covers every wait."),
        ]
    } else if scene.is_told("Write a table of waits") {
        vec![
            writes("docs/webhooks.md", &guide_with_waits(1)),
            says("The table starts with the first attempt."),
        ]
    } else if scene.is_told("Fix what the check found") {
        let is_visit = |visit: &u32| scene.is_told(&format!("Visit `fix` (visit #{visit})"));
        let attempt = (1..).find(is_visit).unwrap_or_default();
        vec![
            writes("docs/webhooks.md", &guide_with_waits(attempt + 1)),
            says(&format!("The wait of attempt {attempt} is in the table.")),
        ]
    } else if scene.is_told("Read the release notes") {
        vec![
            says("I read the release notes. They name the cap and nothing else."),
            submits("summary", json!("The notes name the cap.")),
        ]
    } else if scene.is_told("Plan and fix this") {
        vec![
            says("One task is enough: a sentence of the guide, with a check that looks for it."),
            submits(
                "tasks",
                json!({
                    "summary": "The guide names the longest wait.",
                    "description": "It promises a wait that doubles for ever.",
                    "design": "One sentence of docs/webhooks.md.",
                    "choices": [{ "id": "place", "question": "Where does it say it?", "choice": "In the sentence that explains the retries",
                        "alternatives": ["A section of its own"], "why": "Whoever reads about retries reads that sentence." }],
                    "shapes": [], "risks": [], "out_of_scope": [],
                    "tasks": [{ "id": "docs", "title": "State the cap in the webhook guide", "scope": ["docs/webhooks.md"],
                        "criteria": [{ "cmd": "grep -q 'up to 30 seconds' docs/webhooks.md", "proves": "The guide names the cap", "proof": [] }],
                        "changes": [{ "at": "docs/webhooks.md", "what": "Name the longest wait" }] }],
                }),
            ),
            writes("docs/webhooks.md", &guide()),
            stays_in("fix", "grep -n '30 seconds' docs/webhooks.md"),
            says("The guide names the longest wait, and the check finds it."),
        ]
    } else {
        vec![Act::Fails(SessionFailureCause::ProtocolError {
            message: format!("no script for this prompt:\n{}", scene.prompt),
        })]
    }
}
