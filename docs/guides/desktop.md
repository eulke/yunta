# Native Desktop Application

`yunta-desktop` is a thin native desktop host mounting the shared `yunta-ui` application over `surco-desktop` across macOS, Linux, and Windows.

## Architecture and separation

- **Zero direct graphics dependencies in Yunta**: `yunta-desktop` configures windows, menus, system tray items, and geometry callbacks purely through `surco-desktop`, while `yunta-ui` renders screens under `Posture::Desktop` (`cargo xtask deps --check` enforces this boundary).
- **Isolated sub-workspace**: `crates/desktop` carries its own `Cargo.lock` and `deny.toml` outside `[workspace].default-members` so routine CLI, server, and engine builds stay fast.
- **Multi-daemon connectivity**: connects to a local Unix daemon (`--socket <path>` on macOS and Linux) or any remote team server (`--server <host:port> --token <tok>` on macOS, Linux, and Windows), and opens in an offline preview mode when launched without flags.

## Single-foreground continuity and safety

- **Session/worktree continuity (`DesktopContinuityState`)**: switching between foreground sessions preserves open file, scroll offset, focused `PartId`, and unsent draft across live incoming `News`.
- **Evidence drawer focus restoration**: closing an invoked evidence drawer returns keyboard focus to the exact originating `PartId`.
- **Non-destructive tray and notifications**: the system tray and OS notifications display pending decision counts and route strictly to Layer 2 evidence confirmation rather than approving decisions in one click.
- **File handoff**: clicking a file link hands off to `$EDITOR` when attached to a local daemon, or opens a read-only file drawer when attached to a remote team server.
- **Window geometry persistence**: passing `--geometry <file>` persists window size and position across launches.

## Launching locally

```bash
# Launch connected to a local daemon socket
yunta-desktop --socket ~/.yunta/daemon.sock

# Launch connected to a remote team server
yunta-desktop --server yunta.example.internal:8443 --token "$YUNTA_TOKEN"
```
