import type { RunnerIcon } from "../protocol/generated";
import "./RunnerFace.css";

/** The surrounding name or button identifies the runner to assistive technology. */
export function RunnerFace({
  icon,
  size = 20,
  className,
}: {
  icon?: RunnerIcon | null;
  size?: number;
  className?: string;
}) {
  return (
    <span
      aria-hidden="true"
      className={className ? `runner-face ${className}` : "runner-face"}
      data-face={icon ?? "helmet"}
      style={{ width: size, height: size }}
    />
  );
}
