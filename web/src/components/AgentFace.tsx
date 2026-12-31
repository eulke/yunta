import type { AgentProfileIcon } from "../protocol/generated";
import "./AgentFace.css";

/** The surrounding name or button identifies the agent to assistive technology. */
export function AgentFace({
  icon,
  size = 20,
  className,
}: {
  icon?: AgentProfileIcon | null;
  size?: number;
  className?: string;
}) {
  return (
    <span
      aria-hidden="true"
      className={className ? `agent-face ${className}` : "agent-face"}
      data-face={icon ?? "helmet"}
      style={{ width: size, height: size }}
    />
  );
}
