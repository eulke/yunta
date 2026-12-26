import { Link } from "@tanstack/react-router";
import type { ReactNode } from "react";

export function RunLink({ run, children }: { run: string; children: ReactNode }) {
  return (
    <Link to="/runs/$runId" params={{ runId: run }} className="run-link">
      {children}
    </Link>
  );
}
