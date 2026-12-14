# Guide: Interactive Terminal Interface (TUI)

Running `yunta`, `yunta status <run-id>`, or `yunta decide <run-id>` in an interactive terminal (or `yunta tui` explicitly) opens the full-screen terminal interface directly on the Runs overview, Run Map, or Plan Review screen over the same daemon JSON-RPC protocol used by the CLI and MCP server.

When stdout or stdin is redirected, `--json` or `--tsv` is supplied, `CI`/`YUNTA_NO_TUI` is set, `TERM=dumb`, or non-interactive flags (`--follow`, `--node`, option/note/answers) are passed, `yunta` prints stream output instead of entering full-screen mode. Pass `--glyphs ascii` (or set `YUNTA_GLYPHS=ascii`) to force strict 7-bit ASCII frames and sparklines.

## Screens

| Screen | Purpose | Key shortcuts |
|---|---|---|
| **Today** | Action-first summary of waiting gates, active runs, stopped runs, merge queue items, and initiatives | `d`/`enter` open waiting decision, `1`/`2`/`6` switch Work tab (`Runs`/`Queue`/`Initiatives`), `3` packs, `4` health, `5` knowledge, `7` providers, `8` daemon, `s` start, `S` settings, `r` refresh, `q` quit |
| **Work (Runs / Queue / Initiatives)** | Grouped runs (`needs you`, `running`, `stopped`, `finished / closed`) with 6-character short IDs, live `/` fuzzy filter, side preview from 80 columns (canonical workflow DAG), merge queue controls (`p` pause, `u` resume, `e` evict with 2-step confirmation), and initiative controls | `1` runs, `2` queue, `6` initiatives, `3` packs, `4` health, `5` knowledge, `7` providers, `8` daemon, `j`/`k` select, `/` filter, `a` toggle finished, `Space` quick actions, `enter` open, `d` decision, `s` start, `x` stop, `u` resume, `y` sync, `c` close (2-step), `D` delete (2-step), `e` evict queue item (2-step), `t` today, `S` settings, `r` refresh, `q` quit |
| **Start form** | Grouped project and pack workflows with selectable gate options, declared inputs, external `$EDITOR` editing (`e`), and live canonical workflow DAG preview from 100 columns | `j`/`k` select, `tab`/`shift+tab` next field, `g` cycle gate, `i` edit text (`enter`/`esc` finish), `e` edit YAML in `$EDITOR`, `enter` start, `esc` back |
| **Run detail** | Four-tab inspection (`1` DAG, `2` Voice, `3` Receipt, `4` Events) with canonical DAG rendering, node cursor, waiting decisions, delivery judgment, live steering, and run lifecycle actions | `tab` or `1..4` switch tab, `j`/`k` inspect node, `d` decision, `v` full live voice, `m` steer, `!` interrupt, `u` resume, `o` runner override, `g` grant, `y` sync, `x` stop, `c` close (2-step), `D` delete (2-step), `r` refresh, `esc` back |
| **Plan review** | Per-place review desk (`the change`, `questions`, numbered tasks, `decided for you`, `out of scope`, `risks`, `findings`, `your notes`) with scrollable side rail at >= 102 columns and single-row strip below | `[`/`]` or `tab` switch place, `j`/`k` move line/item, `h`/`l` pan long diffs (`0` reset), `p` proof toggle, `v` visual range (`esc` clears), `f` findings, `b` brief, `n` leave note, `y`/`n`/`a`/`1..9`/`<`/`>` answer structured questions, `d` switch digits to decision options, `1..9` arm decision, `r` refresh, `esc` back |
| **Live session** | Ephemeral session voice and tool activity ring (`run:<id>/voice`) updated via push subscription with unread indicator when scrolled back, message steering, and interrupt | `j`/`k` scroll, `G` jump to tail, `m` send message, `!` interrupt, `esc` back |
| **Packs** | Installed workflow packs and audit status | `3` jump, `j`/`k` select, `r` refresh, `esc` back |
| **Health** | Four-quadrant factory telemetry table with Braille, Unicode block, or ASCII sparklines drawn from one bucket array, raw bucket inspection, and policy-disabled handling | `4` jump, `j`/`k` select metric, `enter` inspect raw buckets, `b` toggle block fallback, `r` refresh, `esc` back |
| **Knowledge** | Federated knowledge sources, live search query, and continuous learning proposals | `5` jump, `tab` switch sub-tab, `j`/`k` select, `/` search, `s` sync source, `x` dismiss proposal, `r` refresh, `esc` back |
| **Providers** | Configured agent providers, auth status, and available hosts | `7` jump, `j`/`k` select, `r` refresh, `esc` back |
| **Daemon** | Daemon runtime status, sandbox backend, active clients, failed deliveries, and stream revision | `8` jump, `r` refresh, `esc` back |
| **Settings** | Scoped `Person · Project` YAML configuration backed by `config.get` and compare-and-swap `config.save`, plus read-only `Organization` effective policy via `policy.status` | `S` jump, `tab` scope, `e` edit YAML in `$EDITOR`, `i` append YAML line (Person/Project), `w` save (Person/Project), `r` refresh, `esc` back |

## Command palette, keymap overlay, and external editor

- Press `:` or `Ctrl+K` from any screen (when not editing text) to open the fuzzy command palette and jump across views, open runs, or run actions.
- Press `?` to toggle the contextual keymap overlay for the active screen.
- Press `e` on Start Form (workflow YAML) or Settings (Person/Project config YAML) to release raw mode and alternate screen, launch `$VISUAL` or `$EDITOR` directly without a shell, preserve comments and key order, display inline `(line, column, length)` caret diagnostics on invalid YAML, and recover cleanly from compare-and-swap revision conflicts.
- Pressing `Ctrl+Z` on POSIX terminals suspends the TUI cleanly (`SIGTSTP`), restores normal shell mode, and re-enters raw mode and alternate screen on `fg` (`SIGCONT`).

## Leaving inline notes and confirming decisions

Press `n` on any place in Plan Review to open the single-line note editor:

- Move the mark with `↑` and `↓` over parts, per-criterion proof items, and source/proof lines (or pre-select a range with `v` then `j`/`k`).
- Press `tab` to stretch the passage over additional lines and `shift+tab` to shrink it, writing the exact same `decision_noted` passage as `yunta decide <run-id> --note <start>-<end>@<part> "<text>"`.
- Press `enter` to save the note to the daemon immediately or `esc` to close the composer while keeping the unsent draft anchored to its exact passage across live daemon updates.

When a decision includes structured questions (`questions` place), answer them inline before arming a decision option:

- Boolean questions accept `y`, `n`, or `space` to toggle.
- Choice questions accept `1..9` on the active page (`<` and `>` paginate lists longer than 9 choices); press `d` to switch digits `1..9` directly to the decision menu while keeping focus on `questions`.
- Free-text questions open the inline editor on `a` or `space` (`enter` commits, `esc` reverts).
- Optional questions and questions carrying a default assumption (`assumes`) never block confirmation; any declared `assumes` value pre-populates and submits automatically if unchanged.
- Pressing an option number (`1..9`) while any required question without a default assumption lacks an answer refuses to arm confirmation, jumps directly to `questions` focused on the first missing question (resetting choice pagination to page 1), and shows the inline validation error naming the missing question IDs.

Once required questions are satisfied, pressing `1..9` enters the mandatory two-step confirmation footer showing the selected option summary, answered question counts when present, per-note routing and proof-edit disclosures, accepted open major or blocking findings, and any places not yet opened during this visit. If wrapped consequence disclosures overflow the footer (or after a terminal resize reflow), scroll with `j`/`k` until all consequences have been read; `enter` requires a focused terminal, a non-repeat keypress, a verified snapshot revision, and an active daemon connection. Press `esc` to disarm without resolving.

## Environment variables

The TUI honors standard terminal controls and Yunta appearance variables on the client side (`NO_COLOR`, `YUNTA_LOOK`, `YUNTA_HYPERLINKS`, `YUNTA_GLYPHS`, `YUNTA_MOTION`, `YUNTA_NO_TUI`). None of these reach the daemon or affect run execution.
