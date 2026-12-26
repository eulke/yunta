import type { UseQueryResult } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { ErrorBanner } from "../../../components/StateNotice";

/** What a read gave, or how it goes. What was read before stays while it is read again. */
export function Reading<T>({
  query,
  what,
  children,
}: {
  query: UseQueryResult<T>;
  what: string;
  children: (read: T) => ReactNode;
}) {
  if (query.data !== undefined) return children(query.data);
  if (query.isError) {
    return <ErrorBanner error={query.error} onRetry={() => void query.refetch()} />;
  }
  return (
    <p role="status" className="run-quiet">
      Reading {what}…
    </p>
  );
}
