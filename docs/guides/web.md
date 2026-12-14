# Browser Web Workspace and Visual Workflow Studio

Yunta's browser control plane is a modern TypeScript and React single-page application built from `web/` into `target/web-dist/` and embedded directly inside the single `yunta` binary. End users need no Node.js runtime to open or use it.

## Opening the web workspace

```bash
yunta open
yunta open <run-id>
```

`yunta open` asks the local daemon over its Unix socket for a single-use `web` token (60-second lifetime) via `token.create`. The daemon binds an ephemeral loopback HTTP and WebSocket listener on `127.0.0.1:<port>` on demand and returns `http://127.0.0.1:<port>/?t=<tok>` (or a direct `/runs/<id>/decisions/<decision>?t=<tok>` gate link preserving authorized `?place=&lines=` query parameters). On first visit, the daemon redeems and spends the one-time token, sets an `HttpOnly; SameSite=Strict` session cookie (`yunta_session`), and redirects (`303 See Other`) to the destination route with the token removed from the URL.

Every request must carry the daemon's own loopback `Host`, and every `POST /rpc` and `GET /ws` upgrade must carry the daemon's own `Origin` (foreign hosts or origins receive `403 Forbidden`). Content-hashed `/assets/*` files are served with immutable cache headers, `index.html` is served `no-store` with a strict Content Security Policy (restricting scripts to `'self' 'wasm-unsafe-eval'`, framing via `frame-ancestors 'none'`, and zero external network hosts), live updates stream over `/ws`, and the local loopback listener closes automatically 10 minutes after the last browser connection ends.

Set `YUNTA_NO_BROWSER=1` or pass `--json` to print the login URL without launching the system browser. If the daemon does not return a loopback `web_url`, `yunta open` revokes any newly minted token and fails closed with `local_web_unavailable` rather than guessing an address; if the running binary has no embedded or configured web bundle (`web_bundle_available: false`), `yunta open` prints an actionable warning to `stderr` pointing to `cargo xtask web` or `YUNTA_WEB_DIST`.

## Workspace destinations

- **`Today` (`/today`)** — Editorial Layer 1 glance surfacing at most 3 waiting decisions with quiet background activity and recent deliveries, or a calm `"All caught up"` view when zero decisions wait. Opening **Start run** checks workflow readiness via `run.preflight` before allowing submission, surfacing structured remediation actions for uninitialized repositories (with an inline Admin preview and one-click `project.init`, or read-only Admin guidance for non-Admin roles), invalid configuration files, missing providers, or pending migrations.
- **`Work` (`/work`)** — URL-filterable workspace across **Runs**, **Merge Queue** (enqueue, pause, resume, evict, and rejudgment receipt verification), and **Initiatives**. Every run row exposes state-filtered lifecycle actions through both its action menu and right-click context menu, alongside a two-step previewed **Clean up** modal (`run.prune`) and worker recovery banners.
- **`Run Detail` (`/runs/<id>`)** — Live workflow map, streaming agent voice log with auto-tail and steer/interrupt bar, receipt verification and export, and raw event log.
- **`Plan & Diff Review` (`/runs/<id>/decisions/<decision>?place=&lines=`)** — Collapsible place rail, syntax-highlighted unified and side-by-side diffs with proof-file folding, click and `Shift+click` inline passage notes persisted across reloads and live updates, structured question forms, and a pinned two-step confirmation bar with a 400 ms arm lock and stale-revision protection. On narrow screens, it switches to a stacked mobile flow with zero horizontal overflow.
- **`Health` (`/health?range=7d|30d|90d&repo=`)** — Lazy-loaded four-quadrant factory telemetry (`Flow`, `Quality & rework`, `Harness health`, `Cost & economics`) with clickable outcome bars, interactive charts, drill-down links to `Work`, an accessible table toggle, and a calm disabled notice when organization policy or project configuration disables metrics.
- **`Knowledge` (`/knowledge?tab=sources|search|proposals`)** — Federated knowledge sources (`local`, `git`, `rag`) with admin sync, access-controlled search with on-demand document inspection, and guarded learning Draft PR proposals.
- **`Workflow Studio` (`/editor` and `/editor/<workflow>?run=<run>`)** — Lazy-loaded interactive node-and-edge canvas, node inspector, and synchronized YAML editor backed by client-side `yunta-domain-wasm` checking and all 12 comment-preserving structural edits, with optional live run overlays and compare-and-swap saving to `project`, `person`, or `other_project`.
- **`Settings` (`/settings/person|project|organization`)** — Three scopes covering local theme/density/motion preferences, project configuration with live workspace naming preview, an inline starter-config initialization card when `.yunta/config.yaml` is absent, advisory YAML migration diff previews with compare-and-swap apply, Admin-gated YAML editing with syntax-highlighted diff preview before saving, and organization policy ceilings (editable by admins via signed policy bundles).
- **Operations (`/packs`, `/providers`, `/daemon`)** — Reachable from the command palette (`⌘K` / `Ctrl+K`) and Settings. `/providers` renders truthful model catalogs (`Auto (provider default)`, discovery source badges for `Live`, `Observed`, `Rolling aliases`, and `Unavailable`, default model, and notes). `/daemon` includes **Storage & Config Migrations** (`migration.plan` and two-step Admin-confirmed `migration.apply` showing backup paths, or read-only status with the `yunta migrate --apply` CLI command for non-Admin roles). When the daemon enters Maintenance Mode, the top shell displays a recovery banner, pauses background run and workflow queries, and polls `daemon.status` every 5 seconds so recovery from another client clears the banner and reloads the workspace automatically.

## Building the browser bundle

```bash
cargo xtask web
```

`cargo xtask web` verifies committed schemas, the generated TypeScript SDK, and Surco tokens, compiles `yunta-domain-wasm` (`<= 350 KiB` gzipped) into `web/src/wasm/`, runs TypeScript typechecking, Biome linting, Vitest unit tests, and Vite bundling into `target/web-dist/`, and enforces the `250 KiB` gzipped initial route bundle ceiling.
