import { Link } from "@tanstack/react-router";
import type { ReactNode } from "react";

/** The way to another run. */
export function RunLink({ run, children }: { run: string; children: ReactNode }) {
  return (
    <Link to="/runs/$runId" params={{ runId: run }} className="run-link">
      {children}
    </Link>
  );
}
