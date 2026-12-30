import { Link } from "@tanstack/react-router";
import {
  ArrowRight,
  CircleAlert,
  CircleCheck,
  GitPullRequest,
  GitPullRequestClosed,
} from "lucide-react";
import { useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button } from "../../components/ui";
import { shortRunId } from "../../lib/format";
import { useActiveProject } from "../../lib/project";
import { counted } from "../../lib/words";
import type {
  DeliveryChoice,
  DeliveryConnection,
  DeliveryEditor,
  DeliveryOwner,
  PullRequestDelivery,
} from "../../protocol/generated";
import { usePullRequestDelivery, useSetPullRequestDelivery } from "../../protocol/queries";
import { ConnectorMark } from "../connectors/ConnectorMark";

function scope(owner: DeliveryOwner) {
  switch (owner.kind) {
    case "personal":
      return "Applies to your projects on this computer.";
    case "server":
      return "Applies to projects on this server without an organization.";
    case "organization":
      return `${owner.name} manages this setting for all its projects.`;
  }
}

function connectionProblem(connection: DeliveryConnection) {
  switch (connection.kind) {
    case "no_repository":
      return "Check that this project has a Git remote pointing to a hosted repository.";
    case "ambiguous":
      return "Multiple accounts have access. Keep one matching link in Project settings.";
    case "unlinked":
      return "No authorized connection matches this repository. Check the links in Project settings.";
    case "connected":
      return null;
  }
}

function providerNote(view: PullRequestDelivery) {
  switch (view.source) {
    case "project_disabled":
      return "This project turns off pull requests in .yunta/config.yaml.";
    case "trusted_disabled":
      return "The host configuration turns off pull requests.";
    case "trusted":
      return "The host configuration sets the provider.";
    case "disabled":
      return view.editor && !view.editor.choices.length
        ? "Link a repository, then choose a provider here to turn on pull requests."
        : "New runs cannot open pull requests. Existing connections stay in place.";
    case "unset":
      if (!view.editor)
        return view.owner.kind === "organization"
          ? "An organization owner can select a provider for this project."
          : "Ask the administrator to link this repository.";
      if (view.editor.choices.length)
        return "Choose a provider for publishing and tracking pull requests.";
      return "Yunta uses the only authorized provider automatically. If several qualify, you choose.";
    case "automatic":
      return "Selected automatically";
    case "selected":
      return null;
  }
}

function candidateNote(link: DeliveryConnection, view: PullRequestDelivery) {
  switch (link.kind) {
    case "connected":
      return link.account;
    case "ambiguous":
      return `Multiple connections match ${view.repository}.`;
    case "unlinked":
      return `No authorized link for ${view.repository}.`;
    case "no_repository":
      return `No Git repository detected for ${view.project}.`;
  }
}

function Impact({ editor }: { editor: DeliveryEditor }) {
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
        New runs use this setting immediately unless the project turns off pull requests. Existing
        runs keep their provider and wait if you switch or turn it off.
      </p>
    </div>
  );
}

function Provider({ project }: { project: string }) {
  const query = usePullRequestDelivery(project);
  const save = useSetPullRequestDelivery();
  const [reviewing, setReviewing] = useState<string | null>(null);
  const [choice, setChoice] = useState<DeliveryChoice | null>(null);
  if (query.isError)
    return <ErrorBanner error={query.error} onRetry={() => void query.refetch()} />;
  if (!query.data) return <LoadingSkeleton label="Loading pull request provider" />;
  const view = query.data;
  const { editor, provider, connection, source } = view;
  const locked =
    source === "trusted" || source === "trusted_disabled" || source === "project_disabled";
  const off =
    source === "disabled" || source === "trusted_disabled" || source === "project_disabled";
  const active = !off && !!provider;
  const note = providerNote(view);
  const problem =
    active || (!off && connection.kind === "no_repository") ? connectionProblem(connection) : null;
  const canChoose = editor && !locked && (editor.choices.length > 0 || !off);
  const unchanged = choice?.kind === "disable" ? off : choice?.provider === provider?.name;
  const firstLink = source === "unset" && editor?.choices.length === 0;
  const action = active
    ? "Change provider"
    : editor?.choices.length
      ? "Choose provider"
      : "Turn off automatic setup";
  const linkText = firstLink ? "Set up project links" : "Project connections";
  const changeProvider = canChoose && (
    <Button
      variant={firstLink ? "ghost" : active ? "secondary" : "primary"}
      disabled={save.isPending}
      onClick={() => {
        save.reset();
        setChoice(editor.choices.length ? null : { kind: "disable" });
        setReviewing(editor.revision);
        void query.refetch();
      }}
    >
      {action}
    </Button>
  );
  const connections = editor && (
    <Link
      to="/settings/$scope"
      params={{ scope: "project" }}
      className={
        firstLink
          ? "inline-flex min-h-11 items-center gap-2 rounded-sm bg-ctrl-primary-bg px-3 text-label font-medium text-ctrl-primary-ink hover:bg-ctrl-primary-highlight sm:min-h-10 pointer-coarse:min-h-11"
          : "inline-flex min-h-11 items-center gap-1 font-medium text-tone-accent-fg hover:underline sm:min-h-8 pointer-coarse:min-h-11"
      }
    >
      {linkText} <ArrowRight aria-hidden className="size-4" />
    </Link>
  );
  return (
    <section
      aria-labelledby="pr-provider"
      className="min-w-0 text-body text-ink-body [overflow-wrap:anywhere]"
    >
      <h2 id="pr-provider" className="text-title2 text-ink-primary">
        Pull request provider
      </h2>
      <p className="mt-1 text-label text-ink-muted">{scope(view.owner)}</p>
      <div className="my-5 flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between sm:gap-6">
        <div className="flex min-w-0 items-center gap-3.5">
          {active && provider ? (
            <ConnectorMark {...provider} />
          ) : (
            <div className="grid size-9 shrink-0 place-items-center rounded-md bg-surface-subtle text-ink-muted sm:size-10">
              {off ? (
                <GitPullRequestClosed aria-hidden className="size-5" />
              ) : (
                <GitPullRequest aria-hidden className="size-5" />
              )}
            </div>
          )}
          <div className="min-w-0 max-w-prose">
            <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
              <span className="text-title3 text-ink-primary">
                {off
                  ? "Off"
                  : (provider?.title ??
                    (firstLink ? "No provider connected" : "No provider selected"))}
              </span>
              {active && connection.kind === "connected" && (
                <span className="inline-flex items-center gap-1 text-label text-tone-success-fg">
                  <CircleCheck aria-hidden className="size-3.5" /> Connected
                </span>
              )}
            </div>
            {active && provider?.publisher && (
              <p className="text-label">Published by {provider.publisher}</p>
            )}
            {note && <p className="mt-0.5 text-label text-ink-muted">{note}</p>}
            {locked && editor && source !== "project_disabled" && (
              <p className="mt-1 text-label">
                Remove <code>forge.connector</code> from the trusted configuration to choose here.
              </p>
            )}
          </div>
        </div>
        {canChoose && (
          <div className="flex shrink-0 flex-wrap items-center gap-x-2">
            {firstLink ? connections : changeProvider}
          </div>
        )}
      </div>
      <div className="flex flex-wrap items-center justify-between gap-x-5 gap-y-1 border-t border-border-subtle pt-4 text-label">
        <dl className="flex min-w-0 flex-1 basis-64 flex-wrap gap-x-10 gap-y-3 sm:gap-x-12">
          <div className="min-w-0">
            <dt className="text-caption text-ink-muted">Repository from Git</dt>
            <dd className="mt-1 font-medium text-ink-primary">
              {view.repository ?? "No repository detected"}
            </dd>
          </div>
          {active && connection.kind === "connected" && connection.account && (
            <div className="min-w-0">
              <dt className="text-caption text-ink-muted">Account</dt>
              <dd className="mt-1 text-ink-primary">{connection.account}</dd>
            </div>
          )}
        </dl>
        {firstLink ? changeProvider : connections}
      </div>
      {problem && (
        <p className="mt-2 flex max-w-prose items-start gap-2 text-label">
          <CircleAlert aria-hidden className="mt-0.5 size-4 shrink-0 text-tone-warning-fg" />
          {editor || connection.kind === "no_repository"
            ? problem
            : "Ask the project administrator to check this repository’s connection."}
        </p>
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
          title={
            firstLink
              ? "Turn off automatic setup?"
              : active
                ? "Change pull request provider"
                : "Set up pull requests"
          }
          description={scope(view.owner)}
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
              { project, expected: reviewing, choice },
              {
                onSuccess: () => setReviewing(null),
              },
            );
          }}
        >
          {editor.choices.length === 0 ? (
            <p>
              Pull requests stay off when you link a repository. You can choose a provider here
              later.
            </p>
          ) : (
            <fieldset
              className="divide-y divide-border-subtle border-y border-border-subtle"
              disabled={save.isPending || reviewing !== editor.revision}
            >
              <legend className="sr-only">Provider for new runs</legend>
              {editor.choices.map(({ provider: option, connection: link }) => (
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
                    <span className="text-label text-ink-muted">{candidateNote(link, view)}</span>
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
                    Keep pull requests off even when you link another repository.
                  </span>
                </span>
              </label>
            </fieldset>
          )}
          <Impact editor={editor} />
          {save.isError && <ErrorBanner error={save.error} />}
        </ConfirmModal>
      )}
    </section>
  );
}

export function PullRequestSettings() {
  const { activeProject } = useActiveProject();
  const project = activeProject ?? "default";
  return <Provider key={project} project={project} />;
}
