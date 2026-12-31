# Work from the terminal

Run `yunta tui` in your repository. The Inbox shows decisions you can answer, stops you can recover from, work in progress and receipts you can verify. A read-only decision or a run you stopped yourself stays visible without adding to the number that needs your attention. Press `s` to start a run.

## Try a first run

On macOS or Linux, press `g` in a local Inbox to preview a separate Git repository. Read the destination and proposed files. Press `Esc` to cancel or `Enter` to create the repository and start the check. The example needs no AI provider. The daemon keeps the run history and your original project stays selected for other launches.

When the run asks about its README, press `1` to accept, then `Enter` to confirm. To check again first, press `2` and confirm. The new decision takes the same box. After the run finishes, press `i` to return to the Inbox. Select the run under **Verify receipts** and press `v`. To try a failed check, follow the [shell guide](cli.md#recover-from-a-failed-step).

To jump to a known run, use `yunta status <run-id>`. `yunta decide <run-id>` opens the same run at its decision. Use `--json` to inspect a run in a script.

When stdout or stdin is redirected, `--json`, `--tsv`, or `--no-tui` is supplied, `CI`/`YUNTA_NO_TUI` is set, `TERM=dumb`, or non-interactive flags (`--follow`, `--node`, option/note/answers) are passed, `yunta` prints stream output instead of entering full-screen mode. Pass `--glyphs ascii` (or set `YUNTA_GLYPHS=ascii`) to force strict 7-bit ASCII frames and sparklines. When connected to a remote `--server`, the cockpit header displays the active server target; clear saved remote credentials with `yunta logout`.

## Move between screens

| Where you are | What to do |
| --- | --- |
| Inbox | Use `j` and `k` to select a case and `Enter` to open its run at what it asks. Press `v` on a finished run to verify its receipt. Type `/` to filter by workspace, project, repository, work item, run, step, or decision. Combine terms with spaces. Press `Enter` to apply the filter, `Esc` to undo an edit or `Esc` again to clear the applied filter. The preview follows the highlighted case, beside the list at 80 columns and below it on smaller screens. |
| New run | Write what the run is for and press `Enter`. `Ctrl+N` adds a line, `Tab` goes to the options, `Ctrl+S` starts from any of them and `Esc` goes back. |
| Runs | Press `Enter` to open a run, or `d` to open it at its decision. Use `/` to filter and `a` to switch between active and all runs. `x` stops the selected run, `u` resumes it and `y` refreshes its pull request. |

Press `i` for the Inbox when you are not writing. From the Inbox or the list of runs, press `1` for runs, `2` for the queue, `3` for packs, `4` for Health, `5` for Knowledge or `6` for initiatives. In Knowledge, switch tabs with `Tab`. Use `/` to search. Check the selected item carefully before using `s` to sync a source or `x` to dismiss a proposal.

The same key can do different things on another screen. The last row shows the keys that work where you are, and `?` lists all of them.

## Follow and answer a run

A run has the same thread, box and side chat as [in the browser](web.md#follow-a-run). It opens ready to read, at the question or the failure when there is one. Press `m` to write in the box and `Esc` to go back to reading.

1. Use `↑` and `↓` to scroll, and `Tab` to go from one thing to the next. Press `Enter` to open a step, a part of the [plan](web.md#read-a-plan) or a file. `G` goes to the end.
2. To comment on a passage, open it, choose its lines with `Shift+↑` and `Shift+↓`, and press `n`. Write the note and keep it.
3. Press the number of an option, or write first and then choose the option with `Tab`. `↩` points back to a step. `→` shows where the run goes next. In ASCII these read `<-` and `->`. `Enter` on an empty text never answers.
4. Read the confirmation. `Enter` shows the rest when it does not fit, and signs at its end. `Space` checks that you go on without opening everything. `Esc` goes back.

When you write a note on a plan with one way back, **Request changes** appears both in the box and in the confirmation. If the workflow offers several ways back, each keeps its own name.

A key that you hold down signs nothing. [Answer a decision](web.md#answer-a-decision), [a failure or a limit](web.md#answer-a-failure-or-a-limit) and [go on with another model](web.md#go-on-with-another-model) say what each option does.

Each step, check and run starts with its sign. A step of a plan starts with its number, and its sign goes after it. The [states](web.md#what-each-sign-means) are the ones of the browser. A reversed sign waits for a person's answer. In a terminal without these signs, or with `--glyphs ascii`, the second one shows.

| Sign | State |
| --- | --- |
| `?` reversed | It needs you. |
| `✕` or `x` | It failed. Reversed while somebody must say how to go on. |
| `●` or `*` | It is running. |
| `■` or `#` | It stopped before its work was done. |
| `·` or `.` | It has not started. A gate ahead shows `◆` or `<>`. |
| `−` or `-` | It is not needed in this run. |
| `✓` or `+` | It is done. |
| `←` or `<` | An earlier visit, whose work a decision sent back. |
| `?` or `q` | An earlier visit, whose agent asked something. |

`↻ 4` beside a step says that [the run came back to it](web.md#when-a-run-comes-back-to-a-step). Without those signs it reads `4 visits`. Press `Enter` on the row of the step to read how its visits ended, and on that line to list them.

- [When another model answers](web.md#when-another-model-answers), `⇄` starts the line where it came in and `┆` runs beside what it does. Press `Enter` on that line to read what happened, and `f` to choose who takes over the next time, which an administrator can. `Esc` comes back. A terminal without those signs shows `~`, `:` and `->`.
- Evidence and the side chat open beside the thread from 120 columns, and over it in a narrower terminal. The smallest size is 60 columns by 24 rows.
- When you come back to the terminal window, Yunta reads the open decision again. A change to your configuration shows without a restart.
- When the daemon stops, nothing can be signed. The header displays the connection error detail, and Yunta looks for it every second so the run catches up when it is back.
- An error stays until the failed operation succeeds or you dismiss it. When you finish typing, press `E` to see the full message, recovery steps, and technical details. Scroll with `j` and `k` or jump to the bottom with `End`. Press `E` again to collapse the message or `X` to dismiss it. `Esc` dismisses the details. On a filtered list, `Esc` clears the filter first.
- What you write stays while `yunta tui` runs.

### Keys while you read a run

| Key | What it does |
| --- | --- |
| `m` | Write in the box |
| `1` to `9` | Choose an option of the decision |
| `d` | Go to the decision that waits |
| `o` | While you approve a plan, say how far its steps go [outside it](web.md#when-a-step-needs-something-outside-the-plan) |
| `a` | Ask in the side chat |
| `r` | Open the record |
| `t` | Open or fold the tools of the step |
| `!` | Interrupt the agent's turn |
| `x` | Stop the run |
| `u`, `o` | Go on with a stopped run or a failed step, or pick its model first |
| `g` | Raise a limit |
| `f` | Choose who takes over from a model that was flagged, while its line is in sight |
| `y` | Refresh the pull request |
| `c`, `D` | Close or delete the run |
| `e`, `l`, `I` | Open the workflow, copy the link or copy the run ID |
| `H` | Compare in Health |

An act that changes the run asks first. `a` and `r` work while it asks, and the question stays open. A key shows only when the run allows its act.

### Keys while you write, ask or read evidence

| Where you are | What to do |
| --- | --- |
| The box | `Enter` sends. `Ctrl+N` adds a line, `Tab` goes to the buttons and `Ctrl+E` opens the text in `$VISUAL` or `$EDITOR`. |
| The plan | `[` and `]` go to the previous or the next part. `Enter` opens a step or follows a link. `n` quotes what you are on, and `a` asks about it. [What a plan says](web.md#read-a-plan) |
| Evidence | `↑` and `↓` move by line. `[` and `]` open the previous or the next thing. `n` quotes the lines, `a` asks about them, and `e` opens the file in your editor. `Tab` goes to the run. |
| The side chat | `Enter` asks and `Ctrl+N` adds a line. `↑` goes to the suggestions, and `Tab` goes to the run. [What the chat can do](web.md#ask-about-a-run) |
| The record | `[` and `]` open the previous or the next section. `Enter` opens an event, and `v` verifies the receipt. |

`Esc` closes one thing at a time.

To test a commit with a fix, open the stopped run, write what should change and choose **Start over**. [Stop, resume and start over](web.md#stop-resume-and-start-over) says what each act keeps.

On the list of runs, each run shows its cost and, when there is room, a bar with its limit. `Space g` raises the limit of the selected run without a decision. The key list names the amount, such as `Grant the run $7 more`. When the run has two limits, or none, a dialog asks which one. Resume a stopped run separately. [Other ways to raise a limit](costs-and-limits.md#raise-a-limit-before-a-run-reaches-it)

## Start a run

Press `s` from Inbox or Runs, write what the run is for and press `Enter`. The title names the project the run works in and the branch it starts from. Move to either one and press `Enter` to change it.

`Tab` goes through the options under the text, and the arrows move among neighbours. `Enter` opens one, `Enter` again picks a row and `Esc` closes it:

- The **workflow** comes first. Press `/` while the text is empty to go straight to the list, then type to find one. `Ctrl+O` edits the YAML of the workflow on the cursor. Some workflows ask for other values instead of a request, and their fields take its place. Text they do not ask for stays as a note for the agents.
- The **model** says the exact version the run starts with, such as `Opus 5.6 · High`. Open it to [choose another](#choose-the-models-of-a-run) for this run only.
- **Decisions** answers a gate before the run reaches it. With **Ask at every gate**, nothing passes without you. That includes the workflows the run calls, whose gates the list does not show.
- **No limit** says that nothing limits what the run may cost. Open it to write a cost, a number of tokens, or both, and to see what the last runs of the workflow used. When Settings, the workflow or your organization set a limit, the button shows it. [How limits work](costs-and-limits.md#set-a-limit)
- **Options** holds the values the workflow does not require. A value left at its default is not sent, so the workflow applies its own.

An option shows when there is something to choose. The line under the box says what the run does and when it asks you, the steps show the same path, and **Details** lists the paths it writes. A line over the steps that starts with `!` is a warning and does not stop the run. It says, for example, that the provider of a model in use ran out of quota in the last hour, or how much of your plan is used when it is 80% or more. Until you write, the recent runs below offer their request and workflow.

- `Enter` waits for no check. When a value is missing, the screen names it and moves you to its field.
- When a model or one of its fallbacks cannot launch on this machine, the screen says why and offers a model that can. After you fix the provider, choose **Check again**.
- If a role lacks a profile or its assignment is invalid, select **Open agent settings** with `Tab` and press `Enter`. When offered, choose the project or personal layer. Use `Esc` to return from Settings, Providers or Migrations to the same request.
- The run opens as soon as the daemon accepts the request, ready for you to write to its agent. `Esc` leaves New run without canceling the request. If the connection drops, check your runs before retrying. **Try again** reuses the same request key until you edit the draft. After a daemon restart, a retry can start a second run.
- The start checks the run once more and can warn of something New run had not shown, such as a model its provider does not list. The run says it over the box: `Claude Code does not list claude-opus-6-0. Yunta passes it as you wrote it.`
- While `yunta tui` runs, leaving the screen keeps the text and what you chose for each workflow. A start clears the text and the choices for its workflow.

In Providers (`7`), press `p` to check a provider's setup, or `T` to send it one paid test turn after you confirm. Each provider shows its models by family, the one it runs by default and when its list was checked. Press `r` to look for new models. The screen also shows how much of each plan is used and [what each model costs](costs-and-limits.md#where-the-price-comes-from).

### Choose the models of a run

Open the model with `Enter`. Each provider lists the newest version of each family, and `Enter` on **older versions** opens the rest. Move with `↑` and `↓`, change the effort with `←` and `→`, and press `Enter` when you are done. Press `/` to find a model by its name, its ID or its provider, and `r` to look for new ones.

- When the steps use different roles, the panel shows **All steps** and a row for each role. Two roles that share an agent profile still have separate rows. Open **All steps** to pick one model for the whole run, or a row to change only its steps. In the list, `c` splits a row that covers several steps and `d` goes back to the defaults.
- Reviewers that must differ keep their own rows, even if other steps use the same role. Choose a different model or provider for each, as the workflow requires.
- A provider that cannot start says why under its name, such as **Not signed in**, and its models cannot be picked. The last line of a provider counts the models your organization does not allow, and a search finds each one with that reason.
- **Ran out of quota** beside a provider describes a past refusal, and its models can still be picked. The warning over the steps says which ones would go on with another model and where the run would stop.
- **Workflow default** marks what the workflow runs without a choice.

## Edit settings with the keyboard

Press `S` from Inbox or Runs to open the current project's settings. Press `A` for shared **Agents**, `D` for shared **Delivery** or `P` to choose a project and edit its exceptions. Choose the owner when prompted. Check the affected projects before saving. `H` opens private settings on a local connection. `O` opens the read-only policy.

In **Delivery**, use `PgDn` to see affected projects and open pull requests. Select the provider and press `Enter` to review, then `Enter` to confirm or `Esc` to cancel. Under **Projects**, highlight a project and press `d` to review its repository and choose an account. Confirm that grant separately. Connect a missing account in Yunta Web under **Settings → Connectors**.

- Press `/` to choose a section. Type to search field labels, paths and agent profiles instead. Use `↑` and `↓` to select a result and `Enter` to jump to it. Outside search, `j` and `k` move between fields. Check the effective value and any constraint below the list.
- Press `Enter` to edit a field. In a picker, type to filter and use the arrows to choose. A blocked choice shows the reason. `Enter` keeps a value in the draft, `Ctrl+U` clears text and `Esc` cancels.
- A switch shows the effective value. Press `d` to keep that value here and unlock the switch, then `Space` or `Enter` to toggle it. Press `d` again to follow the default. If a rule locks the switch, the detail shows any conflicting request. Press `d` to remove that exception. The checkbox disappears while the rule holds.
- Under **Agent profiles**, each row shows a profile’s model rule, the current version and what takes over **If it can't run**. Press `Enter` on its model to change it. `Tab` moves between **Latest version**, where a family such as **Opus** moves to each new version your organization allows and **Default** leaves the choice to the CLI, and **Fixed version**, which stays on one until you change it. A fixed version also takes an ID you type. `←` and `→` change the effort.
- Press `→` on a profile and `Enter` to choose who takes over, in order, when its provider refuses the account or a request is flagged. `Enter` adds the selected profile. On **Another model** it opens the models of every provider: `/` searches them, `Enter` adds one and `Esc` closes them. A [model in the list](../reference/language.md#fallbacks-and-picks) shows its name and level, with its provider at the right. `x` removes a row and, from two on, `←` and `→` move it. With an empty list, the run stops and waits for you, and on a flagged request Claude Code and Codex go on with a model they choose.
- Press `f` on a profile to edit its [identity](../reference/language.md#agent-profile-identity). Use `←` and `→` to choose an icon or `Home` to reset it. Press `Tab` for **Personality** and `Ctrl+N` for a new line. `Enter` keeps the edit in the draft and `Esc` cancels it. Press `w` to save.
- Press `+` to add an agent profile. Enter its name, then choose its model. Press `x` to see which profiles fall back to it and confirm removal.
- In **Workflow roles**, choose **Assign role**. Enter a [role name](../reference/language.md#workflow-roles-and-agent-profiles) such as `reviewer` and select an agent profile. Press `x` on the row to remove this layer’s assignment and restore inheritance.
- Press `Enter` on **When a step needs something outside the plan** to see [its options](web.md#when-a-step-needs-something-outside-the-plan). Move with `↑` and `↓`, and pick one with `Enter`. `e` writes the places where a step asks or goes on, `x` removes one, and `r` goes back to what the other layers say.
- Guards and command secret names are lists too. Press `+` to add a name, move it with `←` or `→` and remove it with `x`. Enter only secret names.
- Press `c` to add a command. Use `Ctrl+N` for a new line or paste a multiline command. Select its environment by name. Use `a` to add a dotted key with a JSON value.
- Each limit of cost and tokens is one line with two amounts, such as `$25` and `40M`. An empty amount is no limit.
- Enter an exact integer for a count. For time or size, type the amount and press `Tab` to cycle units. You can also type a complete value such as `1h 30m` or `16MiB`.
- Outside the editor, `x` removes a local override. On a command's command line, confirm removal of the whole entry with `Enter`.
- Use `y` to inspect Advanced YAML and `e` for the external editor. Invalid YAML opens in the source view for repair. An Admin saves the current draft with `w`. Yunta checks the source and the file revision before writing.

## Command palette, keymap overlay, and external editor

- Press `:` or `Ctrl+K` from any screen (when not editing text) to open the fuzzy command palette and jump across views, open runs, or run actions.
- Press `?` to toggle the contextual keymap overlay for the active screen.
- Press `Ctrl+O` in the workflow list of New run (workflow YAML) or `e` in Settings (Person/Project config YAML) to release raw mode and alternate screen, launch `$VISUAL` or `$EDITOR` directly without a shell, preserve comments and key order, display inline `(line, column, length)` caret diagnostics on invalid YAML, and recover cleanly from compare-and-swap revision conflicts.
- Pressing `Ctrl+Z` on POSIX terminals suspends the TUI cleanly (`SIGTSTP`), restores normal shell mode, and re-enters raw mode and alternate screen on `fg` (`SIGCONT`).

## Environment variables

The TUI honors standard terminal controls and Yunta appearance variables on the client side (`NO_COLOR`, `YUNTA_LOOK`, `YUNTA_HYPERLINKS`, `YUNTA_GLYPHS`, `YUNTA_MOTION`, `YUNTA_NO_TUI`). None of these reach the daemon or affect run execution.

[Start a local run](../tutorial.md) · [Open the same run in a browser](web.md) · [Look up process exit codes](../reference/protocol.md#cli-output-modes-and-exit-codes)
