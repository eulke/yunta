# Guide: Interactive Terminal Interface (TUI)

Running `yunta`, `yunta status <run-id>`, or `yunta decide <run-id>` in an interactive terminal (or `yunta tui` explicitly) opens the full-screen terminal interface directly on the Runs overview, Run Map, or Plan Review screen over the same daemon JSON-RPC protocol used by the CLI and MCP server.

When stdout or stdin is redirected, `--json` is supplied, `CI`/`YUNTA_NO_TUI` is set, `TERM=dumb`, or non-interactive flags (`--follow`, `--node`, option/note/answers) are passed, `yunta` prints stream output instead of entering full-screen mode.

## Screens

| Screen | Purpose | Key shortcuts |
|---|---|---|
| **Runs** | Grouped runs (`needs you`, `running`, `stopped`, `finished / closed`) showing 6-character short IDs, loaded automatically on startup with live push updates and a side glance panel from 102 columns (`View.beside`) | `↑`/`↓` select, `enter` open, `s` start, `t` workspace, `e` editor, `h` daemon, `r` refresh, `q` quit |
| **Start form** | Lists all discovered workflows (project, person, and installed packs) with selectable gate options and declared inputs | `↑`/`↓` select, `tab` next field, `g` cycle gate, `i` edit text (`enter` done), `enter` start, `esc` back |
| **Run map** | Derived walk nodes with node cursor and live detail panel, waiting decisions, delivery judgment, and run lifecycle actions | `↑`/`↓` inspect node, `d` decision, `v` live session, `u` resume, `o` runner override, `g` grant, `y` sync, `x` stop, `c` close, `r` refresh, `esc` back |
| **Plan review** | Per-place review desk (`the change`, numbered tasks, `decided for you`, `out of scope`, `risks`, `findings`, `questions`, `your notes`) with side rail at >= 102 columns and single-row strip below | `tab` next place, `↑`/`↓` scroll/select, `p` proof, `d` choices, `f` findings, `n` leave note, `a` answer question (on `questions`), `1..9` pick option, `esc` back |
| **Live session** | Ephemeral session voice and tool activity ring (`run:<id>/voice`) updated via push subscription with message steering and interrupt | `m` send message, `!` interrupt, `esc` back |
| **Daemon status** | Daemon version, uptime, OS confinement backend, live/waiting run counts, and provider status | `r` refresh, `esc` back |
| **Settings** | Scoped `Person · Project · Organization` configuration (open via `t` → `,`) backed by `config.get` and compare-and-swap `config.save` | `tab` scope, `i` append YAML line, `w` save, `r` refresh, `esc` back |

## Leaving inline notes and confirming decisions

Press `n` on any place in Plan Review to open the single-line note editor:

- Move the mark with `↑` and `↓` over parts and source/proof lines.
- Press `tab` to stretch the passage over additional lines and `shift+tab` to shrink it, writing the exact same `decision_noted` passage as `yunta decide <run-id> --note <start>-<end>@<part> "<text>"`.
- Press `enter` to save the note to the daemon immediately or `esc` to discard the draft.

Pressing an option number (`1..9`) enters a mandatory two-step confirmation showing the selected option summary, which places have not yet been opened during this visit, and answered question counts when present. Press `enter` to confirm or `esc` to return without resolving.

## Environment variables

The TUI honors standard terminal controls and Yunta appearance variables on the client side (`NO_COLOR`, `YUNTA_LOOK`, `YUNTA_HYPERLINKS`, `YUNTA_GLYPHS`, `YUNTA_MOTION`, `YUNTA_NO_TUI`). None of these reach the daemon or affect run execution.
