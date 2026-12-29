# Run your first workflow in 5 minutes

Run a local check, make a decision and verify the receipt. You need Git, a shell and [Yunta on macOS or Linux](guides/configure.md#install-yunta). The example runs without an AI provider, API key or remote repository.

## Practice in a new folder

Choose a folder name that does not exist. Preview the files and the commit before you create the project.

```sh
yunta practice --directory intro-demo --dry-run
yunta practice --directory intro-demo --yes
```

The check reads `README.md`. The run pauses with exit code `3` for your decision. Save the full run ID. Use it in place of `<run-id>` in the commands below.

```sh
cd intro-demo
yunta open <run-id>
```

Choose **Check again** in the browser and confirm. The check runs again and opens a new decision on the same run. Choose **Accept** and confirm, then [verify the receipt](#verify-the-receipt). To stay in the terminal, use these commands.

```sh
yunta decide <run-id> repeat
yunta decide <run-id> accept
```

## Recover from a failed command

Start from a directory outside the first example. The recovery workflow expects a file that does not exist yet.

```sh
yunta practice --failure --directory receipt-demo --dry-run
yunta practice --failure --directory receipt-demo --yes
cd receipt-demo
```

Copy the full ID of this run as `<failed-run-id>`. The check exits with code `7` twice, then asks you to decide. Retry uses the same base commit. Stop this run before you check a new commit.

```sh
yunta status <failed-run-id>
yunta decide <failed-run-id> stop
printf '%s\n' 'Example receipt' > receipt.txt
git add receipt.txt
git -c user.name=Practice -c user.email=practice@example.invalid commit -m "Add receipt"
yunta run check-receipt --follows <failed-run-id>
```

The new run links to the stopped run. In the browser, **Start over** on the stopped run does the same. Keep both IDs. [Verify the receipt](#verify-the-receipt) with the new ID. Use `yunta status <failed-run-id>` to see the original attempts.

## Build the workflow by hand

To see how the example works, start in a new directory and follow the steps below.

### 1. Prepare a disposable repository

Git requires a user name, email, and an initial commit on the base branch:

```sh
git init -b main yunta-intro
cd yunta-intro
printf '%s\n' '# Webhook service' > README.md
git add README.md
git commit -m "Initialize webhook service"
yunta init --dry-run
yunta init
yunta list
```

`yunta init --dry-run` previews the configuration and names the default packs. Initialization creates `.yunta/config.yaml` and installs `starter` and [`workflow-builder`](guides/writing-workflows.md#build-a-workflow-from-an-example). Their workflows use an agent. The workflow below needs only a shell command and a gate.

### 2. Add a check and a human gate

Create `.yunta/workflows/` (`mkdir -p .yunta/workflows`) and save `.yunta/workflows/intro.yaml`:

```yaml workflow=intro
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  check:
    kind: command
    script: test -s README.md
  review:
    kind: gate
    after: [check]
    ask: always
    message: Accept the repository introduction?
    options:
      - { id: accept, label: Accept }
      - { id: repeat, label: Check again, to: check, max: 2 }
```

- `check` runs `test -s README.md` inside a clean worktree checked out at the base commit.
- `review` waits on `after: [check]` and pauses for a person. Choosing `repeat` loops back to `check` at most twice.

### 3. Check and start the run

```sh
yunta check intro
yunta run intro --json
```

`yunta check` validates references, routes, and types statically before anything executes. `yunta run` executes `check` and stops at `review` with **exit code `3`** (waiting on a human decision). Copy the `id` field from the JSON output.

> [!TIP]
> Exit code `3` is a normal pause, not an error. In shell scripts with `set -e`, handle exit code `3` explicitly. If `check` fails instead of opening `review`, make sure `README.md` is committed on `main` and [check host readiness](guides/configure.md#check-readiness).

### 4. Resolve the decision

Replace `<run-id>` with the ID from step 3 (any unique 4–26 character trailing suffix works):

```sh
yunta decide <run-id> --json
yunta decide <run-id> accept
```

To try the loop-back route first, resolve with `repeat` instead of `accept`, read the decision that replaces it, and then accept. `yunta open <run-id>` opens the same decision in the browser.

## Verify the receipt

Replace `<run-id>` with the ID of a finished run.

```sh
yunta receipt <run-id>
yunta verify <run-id> --json
```

Look for `"ok": true`. Verification confirms the event log and receipt digest match without re-running the shell command.

[Connect a provider and test suite](guides/configure.md) · [Build the multi-phase backoff workflow](guides/writing-workflows.md) · [Answer a decision in the browser](guides/web.md#answer-a-decision)
