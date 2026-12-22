# Work from the terminal

Run `yunta tui` in your repository. The Inbox shows decisions you can answer, stops you can recover from, work in progress and receipts you can verify. A read-only decision or a deliberate stop stays visible without adding to the number that needs your attention. Press `s` to choose a workflow and read the readiness check.

To practice locally on macOS or Linux without an AI provider, run `yunta practice` and read the proposed files before you agree. A waiting run returns exit code 3. In `yunta tui`, select its `intro` decision and press `Enter`. Press `2` and confirm with `Enter` to repeat the check. When the map shows the new waiting decision, press `d` to open it, choose `1` to accept and confirm. Once the run finishes, press `3` and then `v` to verify its receipt.

To jump to a known run, use `yunta status <run-id>` for the map or `yunta decide <run-id>` for review. Use `--json` to inspect the same run in a script.

When stdout or stdin is redirected, `--json`, `--tsv`, or `--no-tui` is supplied, `CI`/`YUNTA_NO_TUI` is set, `TERM=dumb`, or non-interactive flags (`--follow`, `--node`, option/note/answers) are passed, `yunta` prints stream output instead of entering full-screen mode. Pass `--glyphs ascii` (or set `YUNTA_GLYPHS=ascii`) to force strict 7-bit ASCII frames and sparklines. When connected to a remote `--server`, the cockpit header displays the active server target; clear saved remote credentials with `yunta logout`.

## Follow a run with the keyboard

| Where you are | What to do |
| --- | --- |
| Inbox | Use `j` and `k` to select a case. Type `/` to filter by project, run, step or decision. Press `Enter` to inspect the selected case, `m` for its run map or `v` on a receipt to verify it. |
| Start | Choose a workflow with `j` and `k`, move between fields with `Tab` (or `j`/`k` on inputs), edit text with `i`, and cycle `bool` or `enum` inputs with `Space`, `Left`, or `Right`. Readiness preflight validates environment and workflow defaults without blocking on unsupplied form fields; press `r` to recheck readiness and `Enter` to validate form inputs and start. |
| Work | Press `1` for runs, `2` for the queue or `6` for initiatives. Use `/` to filter runs and `Enter` to inspect one. |
| Run detail | Press `1` for the map, `2` for live output, `3` for the receipt or `4` for events. Press `d` to decide. Use `Esc` to return to the list. |
| Live session | Use `m` to send a message, `!` to interrupt, `G` to follow the tail and `Esc` to return. |
| Review | Use `Tab` to switch places, `j` and `k` to move, `p` to reveal proof and `n` for notes. |

From the runs list, press `t` for the Inbox. Use `3` for packs, `4` for Health and `5` for Knowledge. In Knowledge, switch tabs with `Tab`. Use `/` to search. Check the selected item carefully before using `s` to sync a source or `x` to dismiss a proposal.

If a step fails, open **Failure review** to see the attempts and any recorded exit status. Retry repeats the step on the same commit. Stop keeps the history. On the map, `x` asks to stop an active run and `u` asks to resume a stopped run. Press `Enter` to confirm or `Esc` to cancel.

To use a committed fix, open the stopped run in the same project and press `C`. The form keeps the original workflow and request. Review the new base, choose any inputs and gate settings, then press `Enter` to start a separate run. Press `Esc` to return without launching. From a shell, use `yunta run <workflow> --corrects <stopped-run-id>`.

For a blocked start (including an unreachable provider gateway, which offers `[P] Check Providers`), check providers with `7` (showing each profile's gateway origin, access class, and static state), the daemon with `8`, migrations with `M` or settings with `S`. The same key can do different things on another screen. Press `?` for the active shortcuts.

## Command palette, keymap overlay, and external editor

- Press `:` or `Ctrl+K` from any screen (when not editing text) to open the fuzzy command palette and jump across views, open runs, or run actions.
- Press `?` to toggle the contextual keymap overlay for the active screen.
- Press `e` on Start Form (workflow YAML) or Settings (Person/Project config YAML) to release raw mode and alternate screen, launch `$VISUAL` or `$EDITOR` directly without a shell, preserve comments and key order, display inline `(line, column, length)` caret diagnostics on invalid YAML, and recover cleanly from compare-and-swap revision conflicts.
- Pressing `Ctrl+Z` on POSIX terminals suspends the TUI cleanly (`SIGTSTP`), restores normal shell mode, and re-enters raw mode and alternate screen on `fg` (`SIGCONT`).

## Leaving inline notes and confirming decisions

Press `n` in Plan Review to start a note.

- Move the mark with `↑` and `↓` over parts, per-criterion proof items, and source/proof lines (or pre-select a range with `v` then `j`/`k`).
- Press `tab` to stretch the passage over additional lines and `shift+tab` to shrink it, writing the exact same `decision_noted` passage as `yunta decide <run-id> --note <start>-<end>@<part> "<text>"`.
- Press `Ctrl+E` to edit the draft in `$VISUAL` or `$EDITOR`. Saving in the editor returns to the same passage. The draft remains private until you press `Enter` in Yunta.
- Press `Enter` to save the note to the daemon or `Esc` to close the composer and keep the draft on that passage during this session.

Answer any required questions. For a yes or no, press `y` or `n`. Use the number keys for choices and `a` to edit free text. A default assumption can satisfy a question. If an answer is missing, Yunta moves the cursor to that question.

Choose an option with `1` through `9`. Read the confirmation footer, including note routing, proof changes and any unresolved findings. Scroll with `j` and `k` if necessary. Press `Enter` to confirm or `Esc` to cancel. Each option keeps its own draft feedback. If the decision, connection or your permissions change, review the fresh details and choose again before confirming.

## Environment variables

The TUI honors standard terminal controls and Yunta appearance variables on the client side (`NO_COLOR`, `YUNTA_LOOK`, `YUNTA_HYPERLINKS`, `YUNTA_GLYPHS`, `YUNTA_MOTION`, `YUNTA_NO_TUI`). None of these reach the daemon or affect run execution.

[Start a local run](../tutorial.md) · [Open a visual diff](web.md) · [Look up process exit codes](../reference/protocol.md#cli-output-modes-and-exit-codes)
