# Guide: Interactive Terminal Interface (TUI)

Running `yunta` in an interactive terminal (or `yunta tui` explicitly) opens the full-screen terminal interface built on Surco over the same daemon JSON-RPC protocol used by the CLI and MCP server.

When stdout is redirected or `--json` is supplied, `yunta` prints stream output instead of entering full-screen mode.

## Screens

| Screen | Purpose | Key shortcuts |
|---|---|---|
| **Runs** | Grouped runs (`needs you`, `running`, `finished`) with a side glance panel from 102 columns (`View.beside`) | `↑`/`↓` select, `enter` open, `s` start, `h` daemon, `r` refresh, `q` quit |
| **Start form** | Lists available workflows with their declared inputs and gates plus an inline request editor | `↑`/`↓` workflow, `i` edit request, `enter` start, `esc` back |
| **Run map** | Derived walk nodes with visit counts, status, waiting decisions, and delivery judgment | `d` decision, `v` live session, `x` stop, `r` refresh, `esc` back |
| **Plan review** | Full review desk (`the change`, numbered tasks, `decided for you`, `out of scope`, `risks`, `findings`, `your notes`) with rail at >= 102 columns and single-row strip below | `tab` next place, `↑`/`↓` scroll, `p` proof, `d` choices, `f` findings, `n` leave note, `1..9` pick option, `esc` back |
| **Live session** | Ephemeral session voice and tool activity ring (`run:<id>/voice`) with message steering and interrupt | `m` send message, `!` interrupt, `esc` back |
| **Daemon status** | Daemon version, uptime, OS confinement backend, live/waiting run counts, and provider status | `r` refresh, `esc` back |

## Leaving inline notes and confirming decisions

Press `n` on any place in Plan Review to open the single-line note editor:

- Move the mark with `↑` and `↓` over parts and source/proof lines.
- Press `tab` to stretch the passage over additional lines and `shift+tab` to shrink it, writing the exact same `decision_noted` passage as `yunta decide <run-id> --note <start>-<end>@<part> "<text>"`.
- Press `enter` to save the note to the daemon immediately or `esc` to discard the draft.

Pressing an option number (`1..9`) enters a mandatory two-step confirmation showing where the option leads, how notes route, which findings settle, and which places have not yet been opened during this visit. Press `enter` to confirm or `esc` to return without resolving.

## Environment variables

The TUI honors standard terminal controls and Yunta appearance variables on the client side (`NO_COLOR`, `YUNTA_LOOK`, `YUNTA_HYPERLINKS`, `YUNTA_GLYPHS`, `YUNTA_MOTION`). None of these reach the daemon or affect run execution.
