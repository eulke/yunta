import { RunnerFace } from "../../components/RunnerFace";
import type { RunnerIcon } from "../../protocol/generated";

/** A runner keeps its name when the project gives it no icon. */
export function RunnerName({ name, icon }: { name: string; icon?: RunnerIcon | null | undefined }) {
  return (
    <span className="inline-block min-w-0 max-w-full overflow-hidden text-ellipsis align-middle [overflow-wrap:anywhere]">
      {icon ? <RunnerFace icon={icon} size={18} className="mr-1.5" /> : null}
      {name}
    </span>
  );
}
