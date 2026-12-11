# Browser Web Workspace and Visual Workflow Editor

Yunta's browser interface runs the exact same host-independent `yunta-ui` application over `surco-web` in WebAssembly (`yunta-web`), built with pure Rust via `cargo xtask web` with zero Node or npm toolchain dependencies.

## Opening the web workspace

```bash
yunta open
yunta open <run-id>
```

`yunta open` asks the local daemon over its Unix socket for a single-use `web` token (60-second lifetime) via `token.create`. The daemon binds an ephemeral loopback HTTP and WebSocket listener on `127.0.0.1:<port>` on demand and returns `http://127.0.0.1:<port>/?t=<tok>` (appending `&next=/runs/<id>` when a run is passed). On first visit, the daemon redeems and spends the one-time token, sets an `HttpOnly; SameSite=Strict` session cookie (`yunta_session`), and redirects (`303 See Other`) to the destination route without the token in the URL. Every request must carry the daemon's own loopback `Host`, and every `POST /rpc` and `GET /ws` upgrade must carry the daemon's own `Origin` (foreign hosts or origins receive `403 Forbidden`). The daemon serves the embedded WebAssembly bundle with a strict Content Security Policy (`default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; connect-src 'self' ws://<host>:<port>`), pushes live updates over `/ws`, and closes the loopback listener automatically 10 minutes after the last browser connection ends.

Set `YUNTA_NO_BROWSER=1` or pass `--json` to print the login URL without launching the system browser.

## 3-layer calm workspace destinations

- **`Today`** — Layer 1 Glance showing at most 3 waiting decisions with one quiet factory activity line, or a calm `"All caught up"` state when zero decisions wait. Clicking any waiting decision opens Layer 2 with mandatory two-step confirmation.
- **`Work`** — Flat filterable view of runs, initiatives, and merge queue activity.
- **`Health`** — Four-quadrant telemetry summary (`Flow`, `Quality & Rework`, `Harness Health`, `Cost / Economics`) that automatically hides collection and renders a disabled notice when `policy.metrics.allowed` is `false`.
- **`Knowledge`** — Federated knowledge source status, search, and pending learning proposals.
- **`Settings`** — Three scopes (`Person`, `Project`, `Organization`) backed by `config.get`/`config.save` and read-only `policy.status` inspection, displaying active organization ceilings directly beside capped project settings.
- **Evidence drawer** — Layer 3 evidence panels open on demand and return focus to their exact triggering `PartId` when closed.

## Visual and keyboard workflow editor

The workflow editor runs in both the browser (with a pointer) and the terminal (with keys) from the same `WorkflowEditorState`:

- **Single source of truth:** Structural edits (`AddNode`, `RemoveNode`, `RenameNode`, `SetKey`, `RemoveKey`, `Connect`, `Disconnect`, `AddOption`, `RemoveOption`, `MoveOption`, `SetRoute`, `RemoveRoute`) patch only the touched lines of the YAML file via `yunta_domain::edit`, keeping untouched lines, comments, and key ordering byte-for-byte intact.
- **Live static verification:** Every edit immediately re-parses and runs `yunta_domain::check::check_workflow`, updating the Surco `Flowchart` canvas and highlighting faults on the responsible node.
- **Three save places and conflict safety:** Save to `project`, `other_project`, or `person` (`~/.yunta/workflows/`) using compare-and-swap revisions. On a revision conflict, the editor preserves the user's edited YAML text; on remote servers, saves carry forward the open draft pull request revision id.

## Building the WebAssembly bundle

```bash
cargo xtask web
```

`cargo xtask web` compiles `yunta-web` for `wasm32-unknown-unknown --release`, generates `target/web-dist/{index.html,surco.css,boot.js,pkg/}` via `surco-web::build_bundle`, and enforces the 2 MiB compressed WebAssembly download budget.
