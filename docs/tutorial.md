# Run a workflow without a model

Create a repository, check that its introduction exists, then decide whether to accept it. This exercise uses Git, a shell and [Yunta on macOS or Linux](guides/configure.md#install-yunta). It needs no provider account, remote repository or API token.

**Your route** · Create a repository → Run a check → Review the result → Verify the receipt

## Prepare a small project

Start in a directory where you can create a new project. Git needs a name and email for the first commit.

```sh
git init -b main yunta-intro
cd yunta-intro
printf '%s\n' '# My shop' > README.md
git add README.md
git commit -m "Introduce the shop"
yunta init --dry-run
yunta init
yunta list
```

The preview shows what Yunta intends to write. Initialization creates the project configuration and installs the starter pack. Look for `yunta/fix` and `yunta/review` in the list. Both use an agent. The workflow you add next uses only a command and a decision.

## Add a check and a decision

Create the directory with `mkdir -p .yunta/workflows`. Save this file as `.yunta/workflows/intro.yaml`.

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
    message: Accept the project introduction?
    options:
      - { id: accept, label: Accept }
      - { id: repeat, label: Check again, to: check, max: 2 }
```

The shell command succeeds when the file has content. The dependency `after: [check]` keeps review behind the check. The reviewer can send it back up to twice.

## Start the run

```sh
yunta check intro
yunta run intro --json
```

The first command checks the definition. The second runs it against the base commit. Copy the run's `id` from the JSON. Exit code **3** means the run is waiting for you. In a script with `set -e`, handle that code explicitly.

If you see a failed command instead of the question, check that `README.md` has content **in the base commit**. Fix and commit the file, then start a new run. [Troubleshoot setup and confinement](guides/configure.md#check-readiness) if the command cannot start.

## Make the decision

Replace `<run-id>` with your ID. The first command shows the question and the choices. The second records your answer.

```sh
yunta decide <run-id> --json
yunta decide <run-id> accept
```

To explore the other path, choose `repeat` in place of `accept`, inspect the new decision and then accept. To use a visual interface, open `yunta open <run-id>` while the decision is waiting.

## Verify your result

```sh
yunta receipt <run-id>
yunta verify <run-id> --json
```

Look for `"ok": true`. The workflow finishes without changing any files. You have a record of the check and your answer. Verification checks the receipt's integrity and leaves the shell command untouched.

[Add a coding agent](guides/configure.md#connect-a-provider-and-a-real-test) · [Build a workflow with a delivery check](guides/writing-workflows.md) · [Inspect a decision in the browser](guides/web.md)
