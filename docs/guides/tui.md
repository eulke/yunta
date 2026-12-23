# Work from the terminal

Run `yunta tui` in your repository. The Inbox shows decisions you can answer, stops you can recover from, work in progress and receipts you can verify. A read-only decision or a deliberate stop stays visible without adding to the number that needs your attention. Press `s` to choose a workflow and read the readiness check.

## Try a first run

On macOS or Linux, press `g` in a local Inbox to preview a separate Git repository. Read the destination and proposed files. Press `Esc` to cancel or `Enter` to create the repository and start the check. The example needs no AI provider. The daemon keeps the run history and your original project stays selected for other launches.

When the `intro` decision opens, choose `1` to accept, then press `Enter` to confirm. To check again first, choose `2` and confirm. When the map shows a new waiting decision, press `d` to open it. After the run finishes, press `3` and then `v` to verify its receipt. Press `i` to return to the Inbox. To try a failed check, follow the [shell guide](cli.md#recover-from-a-failed-step).

To jump to a known run, use `yunta status <run-id>` for the map or `yunta decide <run-id>` for review. Use `--json` to inspect the same run in a script.

When stdout or stdin is redirected, `--json`, `--tsv`, or `--no-tui` is supplied, `CI`/`YUNTA_NO_TUI` is set, `TERM=dumb`, or non-interactive flags (`--follow`, `--node`, option/note/answers) are passed, `yunta` prints stream output instead of entering full-screen mode. Pass `--glyphs ascii` (or set `YUNTA_GLYPHS=ascii`) to force strict 7-bit ASCII frames and sparklines. When connected to a remote `--server`, the cockpit header displays the active server target; clear saved remote credentials with `yunta logout`.

## Follow a run with the keyboard

| Where you are | What to do |
| --- | --- |
| Inbox | Use `j` and `k` to select a case. Type `/` to filter by workspace, project, repository, work item, run, step, or decision. Combine terms with spaces. Press `Enter` to apply the filter, `Esc` to undo an edit or `Esc` again to clear the applied filter. The preview follows the highlighted case, beside the list at 80 columns and below it on smaller screens. Press `Enter` for the decision, active session, receipt or map. Use `m` for the map, `l` for an active session, or `v` to verify a receipt. |
| Start | Choose a workflow with `j` and `k`, then move between fields with `Tab` (or `j`/`k`). Press `i` to edit a text field and `Enter` or `Esc` to leave it. On a `bool` or `enum` input, `Left` and `Right` pick a choice and `Space` moves to the next one. Press `Enter` to start once the hints offer `Enter start`. |
| Work | Press `1` for runs, `2` for the queue or `6` for initiatives. Use `/` to filter runs and `Enter` to inspect one. |
| Run detail | Press `1` for the map, `2` for live output, `3` for the receipt or `4` for events. Press `d` to decide. Use `Esc` to return to the list. |
| Live session | When several agents are active, select the step on the map. Use `m` to check the recipient and write a message, Enter to send it, `!` to interrupt, `G` to follow the tail and `Esc` to return. |
| Review | Use `Tab` to switch places, `j` and `k` to move, `p` to reveal proof and `n` for notes. |

The footer shows what Enter opens on the selected row. The map starts on the step that needs attention. A message draft belongs to its run, agent and visit. If the visit ends, the draft stays unsent.

In **Voice** or a full-screen session, press `t` to expand tool groups and inspect available commands, arguments, exit codes, durations and results. Press `t` again to fold them. Failed and unfinished tools stay visible. Previews are redacted, length-limited and temporary.

Press `Esc` to return from a review or live session to the screen where you opened it. From the runs list, map, session or review, press `i` for the Inbox when you are outside a text field or confirmation. The runs list also accepts `t`. Use `3` for packs, `4` for Health and `5` for Knowledge. In Knowledge, switch tabs with `Tab`. Use `/` to search. Check the selected item carefully before using `s` to sync a source or `x` to dismiss a proposal.

If a step fails, open **Failure review** to see the attempts, any recorded exit status and the workflow file. Check the named step against the base commit. A personal workflow lives under the daemon user's home directory. Retry repeats the step on the same commit. Stop keeps the history. In the Inbox or on the map, `x` asks to stop an active run and `u` asks to resume a stopped run. Press `Enter` to confirm or `Esc` to cancel.

To use a committed fix, open the stopped run in the same project and press `C`. The form keeps the original workflow, request, project, and workspace. Check the destination and write scope. Review the new base, choose any inputs and gate settings, then press `Enter` to start a separate run. Press `Esc` to return without launching. From a shell, use `yunta run <workflow> --corrects <stopped-run-id>`. The command looks up the original project and workspace. A workspace correction gets a new work item.

The same key can do different things on another screen. Press `?` for the active shortcuts.

## Start a run

The start form holds the request and one text for each input you set to something other than its default. When you leave a field or pick a choice, its text is trimmed. A text that is then empty, or equal to the input's default, holds nothing: the field shows the default again and no request carries it, so the workflow applies its default as written. Leaving a field whose text changed, or picking a choice, runs the readiness check again with what the form holds; typing alone does not.

- The status line reads `ready for inputs` when nothing blocks filling the form in, `blocked` when something stops the run, and `checking` while the check runs. The readiness check does not look at required inputs left empty: those are checked when the run starts, where the daemon refuses the start and the form names the field.
- A missing or invalid input shows under its field in the engine's words, such as ``input `count` expects an integer``. Other blockers show above the form with their fix. A readiness check leaves the cursor where you are.
- `Enter start` shows in the hints only when the last check found nothing to fix in what the form holds. While a check is in flight, `Enter` starts nothing and the message line says why.
- While a start is in flight the form holds still: it takes no text, no choice and no workflow switch, and runs no check. A key pressed then says so on the message line, except `Esc` or `q`, which leaves the form. Pressing `s` brings back the same form, still held, until the daemon answers. The daemon answers once the run exists or the start is refused, not when the run ends: a started run opens its map while it runs, and the map follows it. When the daemon refuses the start, its blockers become the form's and the cursor moves to the first field they name. Any other failure shows its words and frees the form.
- A `bool` input shows `true` and `false` side by side. With a default, that one starts chosen; with none, neither is, and one key answers either.
- What you set stays while the TUI runs: closing the form or switching workflow and back shows it again. The request is one text across workflows, and each workflow keeps its own inputs. A started run clears the request and the inputs of the workflow it started. When the daemon lists the workflows again, the form stays on its workflow; if that workflow is gone, the form moves to the first one and checks again.

When the workflow uses providers, press `p` to inspect the steps and configured runners before starting. A runner binds a provider to a model or leaves the choice automatic. Check fallback runners, restrictions and recent failures. Available credits remain unknown until you check the provider account.

Use `↑` and `↓` to choose one step or all editable steps. Use `←` and `→` to select a runner. `Enter` applies the choice to this run and checks it again. `Esc` cancels. Choose workflow defaults to undo an override, or press `X` on the form to reset all choices. Fixed reviews stay intact. A partial plan only allows individual changes. From the start form, press `C` for Settings or `P` for Providers, then `Esc` to recheck the same draft against saved settings. Opening a new form or switching workflows clears runner overrides.

For a blocked start (including an unreachable provider gateway, which offers `[P] Check Providers`), check providers with `7` (showing each profile's gateway origin, access class, and static state), the daemon with `8`, migrations with `M` or settings with `S`. A launch the organization's policy refuses shows the policy's fix and offers no provider check.

## Edit settings with the keyboard

Press `S` from Inbox or Runs, or `C` on the start form. Switch layers with `Tab`, `←` or `→`. Project and personal drafts stay separate. Organization policy is read-only. Personal settings require a local connection.

- Press `/` to search labels, paths and runner values. Use `↑` and `↓` to select a match and `Enter` to focus it. Outside search, `j` and `k` move between fields. Check the effective value and any constraint below the list.
- Press `Enter` to edit a field. Press `Space` to toggle a local switch. In a picker, type to filter and use the arrows to choose. A blocked choice shows the reason. `Enter` keeps a value in the draft, `Ctrl+U` clears text and `Esc` cancels.
- Press `+` to name a runner and choose its provider. In **Model**, select Automatic, choose a suggestion or type a custom ID. **Reasoning effort** follows the provider's CLI. Custom ACP profiles accept text. When you switch providers, review existing overrides before you keep or reset them.
- Open **Fallback runners** to edit the retry order. Press `+`, find a runner or provider ID and press `Enter` to add it. Select a row with `↑` or `↓`, move it with `←` or `→`, and remove it with `x`. Press `Enter` to keep the list. Check unresolved names before launch. Guards and command secret names use the same controls. Enter only secret names.
- Press `c` to add a command. Use `Ctrl+N` for a new line or paste a multiline command. Select its environment by name. Use `a` to add a dotted key with a JSON value.
- Enter an exact integer for a count. For time or size, type the amount and press `Tab` to cycle units. You can also type a complete value such as `1h 30m` or `16MiB`.
- Outside the editor, `x` removes a local override. On a runner's provider or a command's command line, confirm removal of the whole entry with `Enter`.
- Use `y` to inspect Advanced YAML and `e` for the external editor. Invalid YAML opens in the source view for repair. An Admin saves the current draft with `w`. Yunta checks the source and the file revision before writing.

## Command palette, keymap overlay, and external editor

- Press `:` or `Ctrl+K` from any screen (when not editing text) to open the fuzzy command palette and jump across views, open runs, or run actions.
- Press `?` to toggle the contextual keymap overlay for the active screen.
- Press `e` on Start Form (workflow YAML) or Settings (Person/Project config YAML) to release raw mode and alternate screen, launch `$VISUAL` or `$EDITOR` directly without a shell, preserve comments and key order, display inline `(line, column, length)` caret diagnostics on invalid YAML, and recover cleanly from compare-and-swap revision conflicts.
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
builder failed: the provider account's quota is exhausted

Your .yunta/config.yaml changed since this run started:
  runners.builder  claude / opus -> codex / gpt-5.3-codex

1. retry as it was | 2. apply the new runner from here | 3. stop
```

- The review reads the decision again when the terminal window regains focus. Edit your configuration in another window, come back, and the change shows without a restart. Pressing an option the decision withholds, such as `rebind` before anything changed, says why and reads the decision again; if the fresh decision offers it and you have not opened another confirmation meanwhile, the confirmation opens. If that read fails, the press is forgotten.
- After `rebind`, the run screen says what the engine applied, which is what your configuration gave when you answered, one line per runner: `applied runners.builder  claude / opus -> codex / gpt-5.3-codex`. After `grant`, it says what the engine granted: `granted node sort 7m 30s more of wall time`. These lines show under that run's header alone, and go when you leave the run's screens.
- A cap decision's `grant` opens with the proposed amount in its field, such as `grant this node 7m 30s more: 7m 30s`. Press `Enter` to grant it, or press `Ctrl+U`, type another amount in the same notation as `yunta grant` takes, and press `Enter`. An empty field grants the proposal.
- When the engine refuses your answer, such as an amount it cannot read or a runner the organization forbids, its words show in the confirmation, your text stays in the field and the decision stays open. The review reads the decision again: if the decision changed, such as the option no longer being on offer, the confirmation closes and the engine's words stay on the review's message line. A refusal that arrives after you left the review shows on the screen you are on.

On the runs list (`Space g`) and the run detail (`g`), Yunta raises the run's token budget without a decision. The keymap names the amount (`grant the run 500,000 more weighted tokens`), and the screen shows the engine's answer, such as `granted the run 500,000 more weighted tokens`.

## Environment variables

The TUI honors standard terminal controls and Yunta appearance variables on the client side (`NO_COLOR`, `YUNTA_LOOK`, `YUNTA_HYPERLINKS`, `YUNTA_GLYPHS`, `YUNTA_MOTION`, `YUNTA_NO_TUI`). None of these reach the daemon or affect run execution.

[Start a local run](../tutorial.md) · [Open a visual diff](web.md) · [Look up process exit codes](../reference/protocol.md#cli-output-modes-and-exit-codes)
