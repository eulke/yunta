# Learn from work that keeps repeating

Every time a retry helper changes, reviewers keep adding the same missing upper-bound and overflow tests. How do you turn that recurring rework into durable guidance for the next run?

Yunta records outcomes, groups similar signals and can open a draft pull request. Your team investigates the cause, decides what to change and checks whether later runs improve. The knowledge lives in files and services you control. The model's weights stay unchanged.

![From knowledge to a run, outcome signals, a learning check, human review and a refreshed source for the next run.](../assets/cycle.svg)

## Find recurring signals

When policy permits, Yunta records a signal when a run finishes or closes. The merge queue can also record a clean merge, a repair or work by someone outside the run. Capture is best effort. A signal describes an outcome, so a record of human rework alone cannot tell you which assertion is missing.

```sh
yunta learning signals --json
yunta learning proposals --json
```

Imagine a batch of 20 signals. Four describe human rework in the same area and stack. Inspect the linked runs, commits and review notes. If three reviewers add the same test, you have a concrete improvement to try. If the edits cover unrelated problems, keep investigating.

## Ask Yunta to find a pattern

In **Knowledge → Learning proposals**, an administrator can choose **Run learning check**. The equivalent CLI action below targets `project-knowledge`. **This can create a branch and open a real draft PR.** Check the target project, forge access and organization policy before triggering it.

```sh
yunta learning trigger project-knowledge --json
yunta learning proposals
```

![The Knowledge view lists synced sources and open learning proposals ready for human review.](../assets/knowledge.png)

The [grouping logic](../../crates/domain/src/learning.rs) uses the failure category, stack, area and file pattern. A group qualifies with **at least three signals or at least 15% of the batch**. Four out of 20 qualify by both measures. A single signal can qualify in a small batch. Counts refer to signals, and even outcomes with no failure category can group together.

The [proposal process](../../crates/engine/src/learning.rs) reads up to 100 signals from a saved position. An explicit check with no new signals can revisit an earlier batch. It skips groups with an open draft or an active dismissal period and limits proposals to three per 24 hours. Inspect `clusters_considered`, `proposals_opened` and `skipped_cooldown` in the result.

## Turn the draft into useful guidance

The standard trigger creates a starting rule under `rules/` on a `learning/` branch in the project repository. The draft summarizes the category and its frequency. A source ID controls eligibility. It does not direct a write to an arbitrary external knowledge service.

Here is what a reviewer might write after examining recurring retry-backoff findings:

| Where the change belongs | Example |
| --- | --- |
| Guidance in a [knowledge source](knowledge-sources.md) | “Cap exponential backoff at 30 seconds (`30000 ms`) and use saturating arithmetic for high attempt counts.” |
| A workflow prompt | “List early, cap-boundary, and overflow attempts in the plan before editing `src/`.” |
| An executable check | Assert attempts `0`, `3`, `5`, and `10` in the [project test](writing-workflows.md#1-give-the-engine-a-test-it-can-trust). |

The reviewer supplies this diagnosis. A draft alone changes neither the active prompt nor the test command. If a property must hold on every delivery, put it in a check that the engine runs.

For integrations that supply edits through `learning.trigger`, Yunta checks paths and compares changes with the base branch. It rejects attempts to weaken protected checks and required-source visibility, and flags judge changes for human review. Organization policy can disable learning or limit writable source IDs.

## Close the loop

1. Review the diff and test it on a known failure. Merge useful changes through your normal repository process.
2. For a prompt or test, start a new run against the updated base. For a Git knowledge source, refresh the registered mirror and [verify the resolved document and pin](knowledge-sources.md#check-what-a-run-can-use). A file under `rules/` only informs an agent if its source or workflow actually supplies it.
3. Compare similar runs over a similar period in [Health](metrics-rag-and-learning.md). Look at rework and the boundary test together. Fewer repairs on a different mix of work do not establish a cause.

If the group is noise, dismiss the proposal for a chosen interval. This example uses 14 days. Manage the draft on the forge separately.

```sh
yunta learning dismiss <proposal-id> --cooldown-ms 1209600000
```

For retention requests, administrators can remove signal records with `yunta learning purge-run <run-id>` or `yunta learning purge-actor <actor-id>`. These are deletion operations. The run history and the forge review have their own lifecycles.

[Trace a knowledge source](knowledge-sources.md) · [Review policy limits](organizations.md) · [Inspect merge repairs](environments-and-merge-queue.md)
