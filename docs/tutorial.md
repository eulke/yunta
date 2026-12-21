# Run your first workflow in 5 minutes

Create a temporary Git repository, run a shell check, answer a human decision gate, and verify the receipt. This quickstart uses only Git, a shell, and [Yunta on macOS or Linux](guides/configure.md#install-yunta)—no model provider, API key, or GitHub account required.

**Your route:** Initialize a repository → Define a 2-node workflow → Run and pause at a gate → Decide → Verify the receipt

## 1. Prepare a disposable repository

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

`yunta init --dry-run` previews every file before writing. Initialization creates `.yunta/config.yaml` and installs the starter pack (`yunta/fix` and `yunta/review`). Those starter workflows invoke an agent; the workflow below runs purely with a shell command and a gate.

## 2. Add a check and a human gate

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

## 3. Check and start the run

```sh
yunta check intro
yunta run intro --json
```

`yunta check` validates references, routes, and types statically before anything executes. `yunta run` executes `check` and stops at `review` with **exit code `3`** (waiting on a human decision). Copy the `id` field from the JSON output.

> [!TIP]
> Exit code `3` is a normal pause, not an error. In shell scripts with `set -e`, handle exit code `3` explicitly. If `check` fails instead of opening `review`, make sure `README.md` is committed on `main` and [check host readiness](guides/configure.md#check-readiness).

## 4. Resolve the decision

Replace `<run-id>` with the ID from step 3 (any unique 4–26 character trailing suffix works):

```sh
yunta decide <run-id> --json
yunta decide <run-id> accept
```

To try the loop-back route first, resolve with `repeat` instead of `accept`, inspect the reopened decision, and then accept. You can also open the same waiting decision visually in the browser with `yunta open <run-id>`.

## 5. Verify the receipt

```sh
yunta receipt <run-id>
yunta verify <run-id> --json
```

Look for `"ok": true`. Verification confirms the event log and receipt digest match without re-running the shell command.

[Connect a provider and test suite](guides/configure.md) · [Build the multi-phase backoff workflow](guides/writing-workflows.md) · [Review changes in the browser](guides/web.md)
