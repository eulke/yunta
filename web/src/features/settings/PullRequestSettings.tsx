import { Link } from "@tanstack/react-router";
import { ArrowRight, GitPullRequest, GitPullRequestClosed } from "lucide-react";
import { useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button } from "../../components/ui";
import { shortRunId } from "../../lib/format";
import { counted } from "../../lib/words";
import type {
  DeliveryProviderChoice,
  DeliveryProviderSettings,
  SettingsGroup,
} from "../../protocol/generated";
import {
  ownerKey,
  useDeliveryProvider,
  useSaveDeliveryProvider,
} from "../../protocol/ownerSettings";
import { ConnectorMark } from "../connectors/ConnectorMark";
import { scopeLabel } from "./SettingsDirectory";

function Impact({ editor }: { editor: DeliveryProviderSettings }) {
  const { projects, open_runs: runs } = editor;
  return (
    <div className="space-y-3 [overflow-wrap:anywhere]">
      <div>
        <h3 className="font-medium text-ink-primary">
          {counted(projects.length, "visible project", "visible projects")}
        </h3>
        <p className="max-h-24 overflow-y-auto">{projects.join(", ")}</p>
      </div>
      {runs.length > 0 && (
        <details>
          <summary className="cursor-pointer font-medium text-ink-primary pointer-coarse:py-3">
            {counted(runs.length, "active run", "active runs")} with pull requests
          </summary>
          <ul className="mt-1 space-y-1">
            {runs.map((run) => (
              <li key={run.run_id}>
                <Link
                  to="/runs/$runId"
                  params={{ runId: run.run_id }}
                  className="text-tone-accent-fg hover:underline"
                  target="_blank"
                  rel="noopener"
                >
                  {run.project} #{run.number} · {shortRunId(run.run_id)}
                </Link>
              </li>
            ))}
          </ul>
        </details>
      )}
      <p className="text-label text-ink-muted">
        Projects need their own confirmation to use this provider. Existing runs keep their provider
        and wait if you switch or turn it off.
      </p>
    </div>
  );
}

export function PullRequestSettings({ group }: { group: SettingsGroup }) {
  const { owner } = group;
  const query = useDeliveryProvider(owner);
  const save = useSaveDeliveryProvider();
  const [reviewing, setReviewing] = useState<string | null>(null);
  const [choice, setChoice] = useState<DeliveryProviderChoice | null>(null);
  if (query.isError)
    return <ErrorBanner error={query.error} onRetry={() => void query.refetch()} />;
  if (!query.data) return <LoadingSkeleton label="Loading pull request provider" />;
  const editor = query.data;
  const { provider, source, choices } = editor;
  const locked = source === "trusted" || source === "trusted_disabled";
  const off = source === "disabled" || source === "trusted_disabled";
  const active = !off && Boolean(provider);
  const unchanged = choice?.kind === "disable" ? off : choice?.provider === provider?.name;
  const note = locked
    ? "The host configuration controls this provider."
    : off
      ? "Existing project permissions stay in place."
      : active
        ? "Confirm repository access in each project before publishing."
        : choices.length
          ? "Choose a provider, then confirm access in each project."
          : "Connect an account to publish and track pull requests.";
  const search = { owner: ownerKey(owner) };
  return (
    <section aria-labelledby="provider-heading" className="min-w-0 space-y-3">
      <h2 id="provider-heading" className="text-title2 text-ink-primary">
        Pull requests
      </h2>
      <div className="flex flex-wrap items-center justify-between gap-x-5 gap-y-2 border-y border-border-subtle py-4">
        <div className="flex min-w-0 flex-1 basis-64 items-start gap-3">
          {active && provider ? (
            <ConnectorMark {...provider} size="compact" />
          ) : (
            <GitPullRequest className="mt-0.5 size-5 shrink-0 text-ink-muted" aria-hidden />
          )}
          <div className="min-w-0">
            <p className="text-body font-medium text-ink-primary">
              {active ? provider?.title : off ? "Off" : "No provider selected"}
            </p>
            <p className="mt-1 max-w-prose text-label text-ink-muted">{note}</p>
          </div>
        </div>
        {!locked &&
          (choices.length || active ? (
            <Button
              size="sm"
              aria-haspopup="dialog"
              onClick={() => {
                save.reset();
                setChoice(null);
                setReviewing(editor.revision);
                void query.refetch();
              }}
            >
              {active ? "Change provider" : "Choose provider"}
            </Button>
          ) : (
            <Link
              to="/settings/$scope"
              params={{ scope: "connectors" }}
              search={search}
              className="inline-flex min-h-11 items-center gap-1 text-label font-medium text-tone-accent-fg hover:underline"
            >
              Connect an account <ArrowRight aria-hidden className="size-4" />
            </Link>
          ))}
      </div>
      {editor.projects.length > 0 && source !== "unset" && (
        <Link
          to="/settings/$scope"
          params={{ scope: "projects" }}
          search={search}
          className="inline-flex min-h-10 items-center gap-1 text-label font-medium text-tone-accent-fg hover:underline"
        >
          Manage project access <ArrowRight aria-hidden className="size-4" />
        </Link>
      )}
      {save.isSuccess && (
        <p role="status" className="mt-2 text-label text-tone-success-fg">
          Pull request settings saved.
        </p>
      )}
      {editor && !locked && (
        <ConfirmModal
          open={reviewing !== null}
          onOpenChange={(open) => {
            if (!open) setReviewing(null);
          }}
          title={active ? "Change pull request provider" : "Choose pull request provider"}
          description={scopeLabel(group)}
          confirmLabel={choice?.kind === "disable" ? "Turn off" : "Save provider"}
          confirmTone={choice?.kind === "disable" ? "danger" : "primary"}
          busy={save.isPending}
          revisionKey={editor.revision}
          disabled={
            !choice ||
            unchanged ||
            reviewing !== editor.revision ||
            query.isFetching ||
            query.isPaused
          }
          onConfirm={() => {
            if (!choice || reviewing !== editor.revision) return;
            save.mutate(
              { owner, expected: reviewing, choice },
              {
                onSuccess: () => setReviewing(null),
              },
            );
          }}
        >
          <fieldset
            className="divide-y divide-border-subtle border-y border-border-subtle"
            disabled={save.isPending || reviewing !== editor.revision}
          >
            <legend className="sr-only">Provider for new runs</legend>
            {editor.choices.map((option) => (
              <label
                key={option.name}
                className="flex min-h-11 cursor-pointer items-start gap-3 py-3 [overflow-wrap:anywhere]"
              >
                <input
                  type="radio"
                  name="pr-provider"
                  className="mt-1 size-4 shrink-0 accent-ctrl-primary-bg"
                  checked={
                    choice
                      ? choice.kind === "use" && choice.provider === option.name
                      : provider?.name === option.name
                  }
                  onChange={() => setChoice({ kind: "use", provider: option.name })}
                />
                <ConnectorMark {...option} size="compact" />
                <span>
                  <span className="block font-medium text-ink-primary">{option.title}</span>
                  {option.publisher && (
                    <span className="block text-label">Published by {option.publisher}</span>
                  )}
                </span>
              </label>
            ))}
            <label className="flex min-h-11 cursor-pointer items-start gap-3 py-3">
              <input
                type="radio"
                name="pr-provider"
                className="mt-1 size-4 shrink-0 accent-ctrl-primary-bg"
                checked={choice ? choice.kind === "disable" : off}
                onChange={() => setChoice({ kind: "disable" })}
              />
              <GitPullRequestClosed className="size-7 shrink-0 p-1 text-ink-muted" aria-hidden />
              <span>
                <span className="block font-medium text-ink-primary">Off</span>
                <span className="text-label text-ink-muted">
                  Pause pull requests for all projects in this scope.
                </span>
              </span>
            </label>
          </fieldset>
          {reviewing !== editor.revision && (
            <p role="alert" className="text-label text-tone-warning-fg">
              The provider or affected projects changed. Close and reopen to review them.
            </p>
          )}
          <Impact editor={editor} />
          {save.isError && <ErrorBanner error={save.error} />}
        </ConfirmModal>
      )}
    </section>
  );
}
