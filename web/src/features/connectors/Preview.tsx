import { ArrowLeft, FolderClosed } from "lucide-react";
import { useEffect, useState } from "react";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import { yuntaClient } from "../../protocol/client";
import type { ConnectorCatalog, ConnectorScope, ConnectorTarget } from "../../protocol/generated";
import { Picker, projectChoices } from "./Picker";
import { projectCount, targetKey, targetLabel } from "./routes";

export function Preview({
  label,
  scope,
  organization,
  catalog,
  onClose,
}: {
  label: string;
  scope: ConnectorScope;
  organization: string | null | undefined;
  catalog: ConnectorCatalog;
  onClose: () => void;
}) {
  const [targets, setTargets] = useState<ConnectorTarget[]>();
  const [failure, setFailure] = useState<unknown>();
  const [selected, setSelected] = useState(new Set<string>());
  const [review, setReview] = useState(false);
  useEffect(() => {
    if (failure) return;
    const request = new AbortController();
    const { signal } = request;
    yuntaClient
      .call("connector.preview", organization ? { organization, scope } : { scope }, { signal })
      .then(
        (result) => {
          if (!signal.aborted) setTargets(result.targets);
        },
        (error) => {
          if (!signal.aborted) setFailure(error);
        },
      );
    return () => request.abort();
  }, [organization, scope, failure]);
  return (
    <ModalDialog
      open
      onOpenChange={onClose}
      maxWidthClass="max-w-[29rem]"
      title={review ? `Review ${projectCount(selected.size)}` : `Preview ${label}`}
      description="Preview only. No runs start and no requests are sent."
      footer={
        review ? (
          <>
            <Button onClick={() => setReview(false)}>
              <ArrowLeft className="size-4" aria-hidden />
              Back
            </Button>
            <Button variant="primary" onClick={onClose}>
              Done
            </Button>
          </>
        ) : (
          <>
            <Button onClick={onClose}>Close</Button>
            {targets?.length ? (
              <Button variant="primary" disabled={!selected.size} onClick={() => setReview(true)}>
                Review
              </Button>
            ) : null}
          </>
        )
      }
    >
      {failure ? (
        <ErrorBanner error={failure} onRetry={() => setFailure(undefined)} />
      ) : !targets ? (
        <LoadingSkeleton rows={2} label="Checking available projects" />
      ) : review ? (
        <div className="space-y-3 text-body text-ink-body">
          <p>
            A request in {label} targets only the selected projects. Yunta checks each person’s
            access.
          </p>
          <ul className="divide-y divide-border-subtle border-y border-border-subtle">
            {targets
              .filter((target) => selected.has(targetKey(target)))
              .map((target) => (
                <li
                  key={targetKey(target)}
                  className="flex items-center gap-2 py-2 [overflow-wrap:anywhere]"
                >
                  <FolderClosed className="size-4 shrink-0 text-ink-muted" aria-hidden />
                  {targetLabel(target)}
                </li>
              ))}
          </ul>
        </div>
      ) : targets.length ? (
        <div className="space-y-3">
          <p className="text-body text-ink-body">
            Choose projects for a sample request. Each person sees only the projects they can run.
          </p>
          <Picker
            choices={projectChoices(targets, catalog)}
            label="Search projects or teams"
            selected={selected}
            onChange={setSelected}
          />
        </div>
      ) : (
        <p className="text-body text-ink-muted">No projects are available for this request.</p>
      )}
    </ModalDialog>
  );
}
