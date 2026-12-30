import type {
  AgentProfileIcon,
  RoleBinding,
  RoleSource,
  RunView,
  SeatView,
  SessionView,
} from "../../protocol/generated";

/** A public name and, for a workflow role, what selected it. */
export interface AgentProfileLabel {
  readonly name: string;
  readonly icon?: AgentProfileIcon | null | undefined;
  readonly binding?: RoleBinding | null | undefined;
}

export const ROLE_ORIGIN: Record<RoleSource, string> = {
  workflow: "workflow default",
  machine: "server assignment",
  organization: "host assignment",
  shared: "shared assignment",
  person: "personal assignment",
  project: "project assignment",
  run_flags: "run assignment",
};

export function spokenAgentProfile({ name, binding }: AgentProfileLabel): string {
  if (!binding) return `agent profile ${name}`;
  const choice =
    binding.source === "workflow" || binding.role === name
      ? binding.role
      : `${binding.role} → ${name}`;
  return `${choice}, ${ROLE_ORIGIN[binding.source]}`;
}

/** The review key, not the model or profile, identifies a parallel session. */
export function sessionSeat(run: RunView | null, session: SessionView): SeatView | undefined {
  const seats = run?.route.nodes.find(({ path }) => path === session.node)?.seats;
  const role = session.accounting?.review_role;
  return role != null
    ? seats?.find((seat) => seat.role === role)
    : seats?.length === 1
      ? seats[0]
      : undefined;
}
