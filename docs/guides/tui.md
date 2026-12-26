# Work from the terminal

Run `yunta tui` in your repository. The Inbox shows decisions you can answer, stops you can recover from, work in progress and receipts you can verify. A read-only decision or a deliberate stop stays visible without adding to the number that needs your attention. Press `s` to start a run.

## Try a first run

On macOS or Linux, press `g` in a local Inbox to preview a separate Git repository. Read the destination and proposed files. Press `Esc` to cancel or `Enter` to create the repository and start the check. The example needs no AI provider. The daemon keeps the run history and your original project stays selected for other launches.

When the `intro` decision opens, choose `1` to accept, then press `Enter` to confirm. To check again first, choose `2` and confirm. When the map shows a new waiting decision, press `d` to open it. After the run finishes, press `3` and then `v` to verify its receipt. Press `i` to return to the Inbox. To try a failed check, follow the [shell guide](cli.md#recover-from-a-failed-step).

To jump to a known run, use `yunta status <run-id>` for the map or `yunta decide <run-id>` for review. Use `--json` to inspect the same run in a script.

When stdout or stdin is redirected, `--json`, `--tsv`, or `--no-tui` is supplied, `CI`/`YUNTA_NO_TUI` is set, `TERM=dumb`, or non-interactive flags (`--follow`, `--node`, option/note/answers) are passed, `yunta` prints stream output instead of entering full-screen mode. Pass `--glyphs ascii` (or set `YUNTA_GLYPHS=ascii`) to force strict 7-bit ASCII frames and sparklines. When connected to a remote `--server`, the cockpit header displays the active server target; clear saved remote credentials with `yunta logout`.

## Follow a run with the keyboard

| Where you are | What to do |
| --- | --- |
| Inbox | Use `j` and `k` to select a case. Type `/` to filter by workspace, project, repository, work item, run, step, or decision. Combine terms with spaces. Press `Enter` to apply the filter, `Esc` to undo an edit or `Esc` again to clear the applied filter. The preview follows the highlighted case, beside the list at 80 columns and below it on smaller screens. Press `Enter` for the decision, active session, receipt or map. Use `m` for the map, `l` for an active session, or `v` to verify a receipt. |
| New run | Write what the run is for and press `Enter`. `Ctrl+N` adds a line, `Tab` goes to the options, `Ctrl+S` starts from any of them and `Esc` goes back. |
| Work | Press `1` for runs, `2` for the queue or `6` for initiatives. Use `/` to filter runs and `Enter` to inspect one. |
| Run detail | Press `1` for the map, `2` for live output, `3` for the receipt or `4` for events. Press `d` to decide. Use `Esc` to return to the list. A run you start opens on `2`, ready to write to its agent. If it asks you something before any agent works, that decision opens as soon as it waits for you. |
| Live session | When several agents are active, select the step on the map. Use `m` to check the recipient and write a message, `Enter` to send it, `Ctrl+N` for another line, `!` to interrupt, `G` to follow the tail and `Esc` to return. |
| Review | Use `Tab` to switch places, `j` and `k` to move, `p` to reveal proof and `n` for notes. |

The footer shows what Enter opens on the selected row. The map starts on the step that needs attention. A message draft belongs to its run, agent and visit. If the visit ends, the draft stays unsent.

In **Voice** or a full-screen session, press `t` to expand tool groups and inspect available commands, arguments, exit codes, durations and results. Press `t` again to fold them. Failed and unfinished tools stay visible. Previews are redacted, length-limited and temporary.

Each answer says its runner, its step and the model that wrote it. When another model comes in, the conversation has a line for it, such as `⇄ Opus 5.6 → Opus 4.8 · flagged request`, and `┆` runs down the side of everything said until that model leaves. `t` opens why under that line. Where a CLI moved a flagged request to a model of its own, an admin can press `f` there to choose who takes over the next time: it opens the list of that runner in Settings, and `Esc` comes back. The map, the list of runs, the message box and the receipt say the same two models. A terminal without those signs shows `~`, `:` and `->`.

Press `Esc` to return from a review or live session to the screen where you opened it. From the runs list, map, session or review, press `i` for the Inbox when you are outside a text field or confirmation. The runs list also accepts `t`. Use `3` for packs, `4` for Health and `5` for Knowledge. In Knowledge, switch tabs with `Tab`. Use `/` to search. Check the selected item carefully before using `s` to sync a source or `x` to dismiss a proposal.

If a step fails, open **Failure review** to see the attempts, any recorded exit status and the workflow file. Check the named step against the base commit. A personal workflow lives under the daemon user's home directory. Retry repeats the step on the same commit. Stop keeps the history. In the Inbox or on the map, `x` asks to stop an active run and `u` asks to resume a stopped run. Press `Enter` to confirm or `Esc` to cancel.

When a session cannot go on, because its account is out of quota or its provider refuses the model, the map and the failure review say **Goes on with** and a model that can start. Press `o` to pick another model or effort, then `u` on the map or `1` in the review. The key bar says what `u` does: retry, resume or continue with the model you picked. The model applies from that step on, in that run. A run you stop in the middle of a session offers the same.

To use a committed fix, open the stopped run in the same project and press `C`. The screen keeps the original workflow, project and workspace, and fills in the request. Press `Enter` to start a separate run from the new base, or `Esc` to return without starting one. If the commit has not changed, nothing starts. Commit your fix and press `Ctrl+S`, or take **Repeat on the same commit** to test the same base. From a shell, use `yunta run <workflow> --corrects <stopped-run-id>`. The command looks up the original project and workspace. A workspace correction gets a new work item.

The same key can do different things on another screen. Press `?` for the active shortcuts.

## Start a run

Press `s` from Inbox or Runs, write what the run is for and press `Enter`. The title names the project the run works in and the branch it starts from. Move to either one and press `Enter` to change it.

`Tab` goes through the options under the text, and the arrows move among neighbours. `Enter` opens one, `Enter` again picks a row and `Esc` closes it:

- The **workflow** comes first. Press `/` while the text is empty to go straight to the list, then type to find one. `Ctrl+O` edits the YAML of the workflow on the cursor. Some workflows ask for other values instead of a request, and their fields take its place. Text they do not ask for stays as a note for the agents.
- The **model** says the exact version the run starts with, such as `Opus 5.6 · High`. Open it to [choose another](#choose-the-models-of-a-run) for this run only.
- **Decisions** answers a gate before the run reaches it. With **Ask at every gate**, nothing passes without you. That includes the workflows the run calls, whose gates the list does not show.
- **Options** holds the values the workflow does not require. A value left at its default is not sent, so the workflow applies its own.

An option shows when there is something to choose. The line under the box says what the run does and when it asks you, the steps show the same path, and **Details** lists the paths it writes. A line over the steps that starts with `!` is a warning and does not stop the run. It says, for example, that the provider of a model in use ran out of quota in the last hour. Until you write, the recent runs below offer their request and workflow.

- `Enter` waits for no check. When a value is missing, the screen names it and moves you to its field.
- When a model, or one it falls back to, cannot launch on this machine, or a step names a runner your configuration does not declare, the screen says why and offers a model that can. After you fix the provider, choose **Check again**. Move to a way out with `Tab` and take it with `Enter`. One that opens Settings, Providers or Migrations comes back to the same request with `Esc`.
- The run's screen opens as soon as the daemon accepts the request. `Esc` leaves New run meanwhile, and the run starts all the same.
- The start checks the run once more and can warn of something New run had not shown, such as a model its provider does not list. The run's screen says it under its header, as `warning: Claude Code does not list claude-opus-6-0. Yunta passes it as you wrote it.`
- While `yunta tui` runs, leaving the screen keeps the text and what you chose for each workflow. A start clears the text and the choices for its workflow.

In Providers (`7`), press `p` to check a provider's setup, or `T` to send it one paid test turn after you confirm. Each provider shows its models by family, the one it runs by default and when its list was checked. Press `r` to look for new models.

### Choose the models of a run

Open the model with `Enter`. Each provider lists the newest version of each family, and `Enter` on **older versions** opens the rest. Move with `↑` and `↓`, change the effort with `←` and `→`, and press `Enter` when you are done. Press `/` to find a model by its name, its ID or its provider, and `r` to look for new ones.

- When the steps use different runners, the panel starts with **All steps** and a row for each runner, with the steps that share it. Open **All steps** to pick one model for the whole run, or a row to change only its steps. In the list, `c` splits a row that covers several steps and `d` goes back to the defaults.
- Reviewers that must differ keep their own rows, even when their runner also works in other steps. A model another reviewer uses cannot be picked for them.
- A provider that cannot start says why under its name, such as **Not signed in**, and its models cannot be picked. The last line of a provider counts the models your organization does not allow, and a search finds each one with that reason.
- **Ran out of quota** beside a provider describes a past refusal, and its models can still be picked. The warning over the steps says which ones would go on with another model and where the run would stop.
- **Workflow default** marks what the workflow runs without a choice.

## Edit settings with the keyboard

Press `S` from Inbox or Runs. Switch layers with `Tab`, `←` or `→`. Project and personal drafts stay separate. Organization policy is read-only. Personal settings require a local connection.

- Press `/` to search labels, paths and runner values. Use `↑` and `↓` to select a match and `Enter` to focus it. Outside search, `j` and `k` move between fields. Check the effective value and any constraint below the list.
- Press `Enter` to edit a field. Press `Space` to toggle a local switch. In a picker, type to filter and use the arrows to choose. A blocked choice shows the reason. `Enter` keeps a value in the draft, `Ctrl+U` clears text and `Esc` cancels.
- Under **Runners**, each row says what a runner uses, the version it stands for and what takes over **If it can't run**. Press `Enter` on its model to change it. `Tab` moves between **Latest version**, where a family such as **Opus** moves to each new version your organization allows and **Default** leaves the choice to the CLI, and **Fixed version**, which stays on one until you change it. A fixed version also takes an ID you type. `←` and `→` change the effort.
- Press `→` on a runner and `Enter` to choose who takes over, in order, when its provider refuses the account or a request is flagged. `Enter` adds the runner you are on. On **Another model** it opens the models of every provider: `/` searches them, `Enter` adds one and `Esc` closes them. A [model in the list](../reference/language.md#fallbacks-and-picks) shows its name and level, with its provider at the right. `x` removes a row and, from two on, `←` and `→` move it. With an empty list, the run stops and waits for you, and on a flagged request Claude Code and Codex go on with a model they choose.
- Press `+` to add a runner: write its name, then choose its model. `x` removes one after you confirm, and says which runners fall back to it.
- Guards and command secret names are lists too. Press `+` to add a name, move it with `←` or `→` and remove it with `x`. Enter only secret names.
- Press `c` to add a command. Use `Ctrl+N` for a new line or paste a multiline command. Select its environment by name. Use `a` to add a dotted key with a JSON value.
- Enter an exact integer for a count. For time or size, type the amount and press `Tab` to cycle units. You can also type a complete value such as `1h 30m` or `16MiB`.
- Outside the editor, `x` removes a local override. On a command's command line, confirm removal of the whole entry with `Enter`.
- Use `y` to inspect Advanced YAML and `e` for the external editor. Invalid YAML opens in the source view for repair. An Admin saves the current draft with `w`. Yunta checks the source and the file revision before writing.

## Command palette, keymap overlay, and external editor

- Press `:` or `Ctrl+K` from any screen (when not editing text) to open the fuzzy command palette and jump across views, open runs, or run actions.
- Press `?` to toggle the contextual keymap overlay for the active screen.
- Press `Ctrl+O` in the workflow list of New run (workflow YAML) or `e` in Settings (Person/Project config YAML) to release raw mode and alternate screen, launch `$VISUAL` or `$EDITOR` directly without a shell, preserve comments and key order, display inline `(line, column, length)` caret diagnostics on invalid YAML, and recover cleanly from compare-and-swap revision conflicts.
- Pressing `Ctrl+Z` on POSIX terminals suspends the TUI cleanly (`SIGTSTP`), restores normal shell mode, and re-enters raw mode and alternate screen on `fg` (`SIGCONT`).

## Leaving inline notes and confirming decisions

Check the destination in the review header. If the decision includes **Operation inputs**, inspect each quoted value before you approve. For a **Read only** decision, ask an authorized approver to review it.

Press `b` for the overview or `f` for findings. Press `w` to jump to the first line of the next file in a task, wrapping at the end. Press `p` to switch between changes and proof. Each view remembers your line and horizontal position while you stay on the task. From the overview, either key takes you to the first task. Press `n` to start a note.

- Move the mark with `↑` and `↓` over parts, per-criterion proof items, and source/proof lines (or pre-select a range with `v` then `j`/`k`).
- Press `tab` to stretch the passage over additional lines and `shift+tab` to shrink it, writing the exact same `decision_noted` passage as `yunta decide <run-id> --note <start>-<end>@<part> "<text>"`.
- Press `Ctrl+E` to edit the draft in `$VISUAL` or `$EDITOR`. Saving in the editor returns to the same passage. The draft remains private until you press `Enter` in Yunta.
- Press `Enter` to save the note to the daemon or `Esc` to close the composer and keep the draft on that passage during this session.

Press `Q` to jump to questions. Answer any required questions. For a yes or no, press `y` or `n`. Use the number keys for choices and `a` to edit free text. A default assumption can satisfy a question. If an answer is missing, Yunta moves the cursor to that question.

Choose an option with `1` through `9`. Outside questions, `a` selects approve or accept when the menu offers exactly one of them. Use `x` for adjust when available. Each shortcut opens the same confirmation as the numbered choice. Read the confirmation footer, including note routing, proof changes and any unresolved findings. Scroll with `j` and `k` if necessary, or with `Up` and `Down` while the confirmation's field holds text; the footer names the keys that scroll. Press `Enter` to confirm or `Esc` to cancel. Each option keeps its own draft feedback. A stale review or a lost connection requires another look before you can confirm.

## Failure and cap decisions

A failure or cap decision reads in the engine's words, the same as `yunta decide <run-id>` prints them. The options show their labels alone, because a number key chooses here:

```text
Claude Code ran out of quota
The builder step was using Opus 5.6, and builder has no fallback. Wait and retry, or go on with another model.

Your .yunta/config.yaml changed since this run started:
  runners.builder  Latest Opus on Claude Code -> GPT 6.3 Astra on Codex

1. retry as it was | 2. apply the new runner from here | 3. stop
```

- The review reads the decision again when the terminal window regains focus. Edit your configuration in another window, come back, and the change shows without a restart. Pressing an option the decision withholds, such as `rebind` before anything changed, says why and reads the decision again; if the fresh decision offers it and you have not opened another confirmation meanwhile, the confirmation opens. If that read fails, the press is forgotten.
- After `rebind`, the run screen says what the engine applied, which is what your configuration gave when you answered, one line per runner: `applied runners.builder  Latest Opus on Claude Code -> GPT 6.3 Astra on Codex`. After a retry with another model, it says `goes on with GPT 6.3 Astra · Low`. After `grant`, it says what the engine granted: `granted node sort 7m 30s more of wall time`. These lines show under that run's header alone, and go when you leave the run's screens.
- A cap decision's `grant` opens with the proposed amount in its field, such as `grant this node 7m 30s more: 7m 30s`. Press `Enter` to grant it, or press `Ctrl+U`, type another amount in the same notation as `yunta grant` takes, and press `Enter`. An empty field grants the proposal.
- When the engine refuses your answer, such as an amount it cannot read or a runner the organization forbids, its words show in the confirmation, your text stays in the field and the decision stays open. The review reads the decision again: if the decision changed, such as the option no longer being on offer, the confirmation closes and the engine's words stay on the review's message line. A refusal that arrives after you left the review shows on the screen you are on.

On the runs list (`Space g`) and the run detail (`g`), Yunta raises the run's token budget without a decision. The keymap names the amount (`grant the run 500,000 more weighted tokens`), and the screen shows the engine's answer, such as `granted the run 500,000 more weighted tokens`.

## Environment variables

The TUI honors standard terminal controls and Yunta appearance variables on the client side (`NO_COLOR`, `YUNTA_LOOK`, `YUNTA_HYPERLINKS`, `YUNTA_GLYPHS`, `YUNTA_MOTION`, `YUNTA_NO_TUI`). None of these reach the daemon or affect run execution.

[Start a local run](../tutorial.md) · [Open a visual diff](web.md) · [Look up process exit codes](../reference/protocol.md#cli-output-modes-and-exit-codes)
