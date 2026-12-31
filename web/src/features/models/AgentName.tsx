import { ArrowRight } from "lucide-react";
import type { ReactNode } from "react";
import { AgentFace } from "../../components/AgentFace";
import { type AgentProfileLabel, ROLE_ORIGIN } from "./roleBinding";

/** An agent profile keeps its name when the project gives it no icon. */
export function AgentName({
  name,
  icon,
  binding,
  children,
}: AgentProfileLabel & { children?: ReactNode }) {
  const profile = (
    <span className="inline-block min-w-0 max-w-full overflow-hidden text-ellipsis align-middle [overflow-wrap:anywhere]">
      {icon ? <AgentFace icon={icon} size={18} className="mr-1.5" /> : null}
      {children ?? (binding?.source === "workflow" ? binding.role : name)}
    </span>
  );
  if (!binding) return profile;
  return (
    <span className="inline-flex max-w-full flex-wrap items-center gap-x-1.5 align-middle [overflow-wrap:anywhere]">
      {binding.source !== "workflow" && binding.role !== name && (
        <>
          <span>{binding.role}</span> <ArrowRight aria-hidden size={13} />{" "}
          <span className="sr-only"> uses </span>
        </>
      )}
      {profile} <span className="text-ink-muted">· {ROLE_ORIGIN[binding.source]}</span>
    </span>
  );
}
