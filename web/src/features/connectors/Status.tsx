import { Stands } from "../../components/count/Sign";
import { type Marked, markedAs } from "../../lib/marks";
import type {
  ConnectorListResult,
  ConnectorSettings,
  ConnectorState,
  ConnectorView,
} from "../../protocol/generated";

type ProgramStatus = Marked & { action?: "Manage" | "Review" };

// by hand: the program is installed once, each account reports its own activity.
const states: Record<ConnectorState, ProgramStatus | null> = {
  available: null,
  unavailable: { mark: "needs_you", word: "Unavailable", action: "Review" },
  external: { mark: "not_started", word: "Registered", action: "Manage" },
  installed: { mark: "done", word: "Installed" },
  needs_update: { mark: "needs_you", word: "Update needed", action: "Review" },
  // With no links the account is authorized and the listener has no work.
  paused: { mark: "done", word: "Connected" },
  running: markedAs("running"),
  stopped: markedAs("stopped"),
  suspended: { mark: "stopped", word: "Suspended" },
  awaiting_approval: { mark: "needs_you", word: "Awaiting approval" },
  reconnect: { mark: "needs_you", word: "Reconnect required" },
  locked: { mark: "needs_you", word: "Locked" },
  revoking: { mark: "stopped", word: "Revoking access" },
};

export function actionFor(item: ConnectorView, host: ConnectorListResult) {
  if (!host.supported && item.state !== "external") return "Set up";
  const status = states[item.state];
  if (!status) return host.can_install ? "Install" : "Ask admin";
  if (status.action) return status.action;
  if (item.connections.length) return "Configure";
  return host.can_manage && item.allowed ? "Set up" : "View";
}

export function pendingDelivery(connection: ConnectorSettings) {
  return (
    connection.state === "running" && connection.listeners.some((listener) => !listener.received)
  );
}

export function Status({ state }: { state: ConnectorState }) {
  const status = states[state];
  if (!status) return null;
  const { mark, word } = status;
  return (
    <span className="inline-flex text-caption font-medium text-ink-muted">
      <Stands of={{ mark, word: word.charAt(0).toUpperCase() + word.slice(1) }} />
    </span>
  );
}
