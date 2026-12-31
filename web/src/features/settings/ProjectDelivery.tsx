import { Link } from "@tanstack/react-router";
import { ArrowRight, CircleCheck, GitPullRequest } from "lucide-react";
import { useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button } from "../../components/ui";
import type {
  DeliveryAccount,
  DeliveryProjectChoice,
  PullRequestDelivery,
} from "../../protocol/generated";
import { usePullRequestDelivery, useSetPullRequestDelivery } from "../../protocol/queries";
import { ConnectorMark } from "../connectors/ConnectorMark";

type Review =
  | { kind: "enable"; revision: string; account: DeliveryAccount | undefined }
  | { kind: "disable"; revision: string };

function guidance(view: PullRequestDelivery) {
  if (view.source === "project_disabled")
    return "This project turns off pull requests in .yunta/config.yaml.";
  if (view.source === "trusted_disabled") return "The server turns off pull requests.";
  if (!view.repository) return "Add a Git remote to this checkout to publish pull requests.";
  if (view.source === "disabled") return "Pull requests are off in Delivery.";
  if (view.source === "unset") {
    if (!view.editor) return "Ask an administrator to set up pull requests.";
    return view.editor.needs_connection
      ? "Connect an account with access to this repository."
      : "Choose a provider in Delivery before confirming this repository.";
  }
  switch (view.connection.kind) {
    case "connected":
      return view.connection.account;
    case "pending_approval":
      return "An administrator needs to approve the account before this project can use it.";
    case "available":
      return (
        view.editor?.project?.accounts[0]?.account ?? "An administrator can enable this project."
      );
    case "ambiguous":
      if (!view.editor) return "Ask an administrator to choose a connection.";
      if (view.editor.project?.accounts.length)
        return "More than one account has access to this repository.";
      return "Check for duplicate repositories in Connectors.";
    case "unlinked":
      return view.editor
        ? "Connect an account with access to this repository."
        : "Ask an administrator to connect an account.";
  }
}

function Consent({ project, label }: { project: string; label: string }) {
  const query = usePullRequestDelivery(project);
  const save = useSetPullRequestDelivery();
  const [review, setReview] = useState<Review>();
  if (query.isError)
    return <ErrorBanner error={query.error} onRetry={() => void query.refetch()} />;
  if (!query.data) return <LoadingSkeleton label="Loading repository" rows={2} />;

  const view = query.data;
  const { editor, repository, connection, source, owner } = view;
  const grant = editor?.project;
  const provider = view.provider;
  const accounts = grant?.accounts ?? [];
  const connected = connection.kind === "connected";
  const pending = connection.kind === "pending_approval";
  const configure =
    Boolean(repository) &&
    (source === "disabled" || (source === "unset" && !editor?.needs_connection));
  const destination =
    owner.kind === "organization" ? `organization:${editor?.organization}` : owner.kind;
  const canEnable = repository && !pending && provider && accounts.length > (connected ? 1 : 0);
  const withdraw = pending
    ? "Withdraw request"
    : connected
      ? "Disable pull requests"
      : "Remove saved access";
  const manage = () => {
    if (!editor) return;
    save.reset();
    setReview({
      kind: "enable",
      revision: editor.revision,
      account: accounts.length === 1 ? accounts[0] : undefined,
    });
    void query.refetch();
  };
  const remove = () => {
    if (!editor) return;
    save.reset();
    setReview({ kind: "disable", revision: editor.revision });
    void query.refetch();
  };
  const disabling = review?.kind === "disable";
  const action = connected ? "Change account" : "Enable pull requests";
  const stale = review?.revision !== editor?.revision;
  const choice: DeliveryProjectChoice | undefined = disabling
    ? { kind: "disable_project" }
    : review?.account &&
        accounts.some(({ connection }) => connection === review.account?.connection)
      ? { kind: "enable_project", connection: review.account.connection }
      : undefined;
  const ready = !stale && !query.isFetching && !query.isPaused && !save.isPending;
  const hint = guidance(view);
  return (
    <section
      aria-labelledby="project-pr"
      className="border-b border-border-subtle pb-5 [overflow-wrap:anywhere]"
    >
      <div className="flex flex-wrap items-center justify-between gap-x-5 gap-y-2">
        <div className="min-w-0 flex-1 basis-60">
          <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
            <h2 id="project-pr" className="text-title3 text-ink-primary">
              Pull requests
            </h2>
            {connected ? (
              <span className="inline-flex items-center gap-1 text-label text-tone-success-fg">
                <CircleCheck aria-hidden className="size-3.5" /> Enabled
              </span>
            ) : pending ? (
              <span className="text-label text-tone-warning-fg">Awaiting approval</span>
            ) : null}
          </div>
          <div className="mt-2 flex items-center gap-2 text-label">
            {provider ? (
              <ConnectorMark {...provider} size="compact" />
            ) : (
              <GitPullRequest aria-hidden className="size-4 shrink-0 text-ink-muted" />
            )}
            <div className="min-w-0">
              <p className="font-medium text-ink-primary">
                {repository ?? "No repository detected"}
              </p>
              {hint && (
                <p className="mt-0.5 text-ink-muted">
                  {provider && (connected || connection.kind === "available") && (
                    <>{provider.title} · </>
                  )}
                  {hint}
                </p>
              )}
            </div>
          </div>
        </div>
        {editor && (
          <div className="flex flex-wrap items-center gap-2">
            {canEnable ? (
              <Button
                variant={connected ? "secondary" : "primary"}
                onClick={manage}
                disabled={save.isPending}
                aria-haspopup="dialog"
              >
                {!connected && accounts.length > 1 ? "Choose account" : action}
              </Button>
            ) : configure ? (
              <Link
                to="/settings/$scope"
                params={{ scope: "delivery" }}
                search={{ owner: destination }}
                className="inline-flex min-h-11 items-center gap-1 text-label font-medium text-tone-accent-fg hover:underline"
              >
                Choose provider <ArrowRight aria-hidden className="size-4" />
              </Link>
            ) : (
              repository &&
              !connected &&
              !pending &&
              source !== "project_disabled" &&
              source !== "trusted_disabled" && (
                <Link
                  to="/settings/$scope"
                  params={{ scope: "connectors" }}
                  search={{ owner: destination }}
                  className="inline-flex min-h-11 items-center gap-1 text-label font-medium text-tone-accent-fg hover:underline"
                >
                  Connect an account <ArrowRight aria-hidden className="size-4" />
                </Link>
              )
            )}
            {grant?.granted && (
              <Button
                variant="ghost"
                onClick={remove}
                disabled={save.isPending}
                aria-haspopup="dialog"
              >
                {withdraw}
              </Button>
            )}
          </div>
        )}
      </div>
      {editor && (
        <ConfirmModal
          open={!!review}
          title={disabling ? `${withdraw}?` : `${action}?`}
          description={disabling ? label : `${label} · ${provider?.title ?? "Pull requests"}`}
          confirmLabel={
            disabling ? withdraw : grant?.requires_approval ? "Request approval" : action
          }
          confirmTone={disabling ? "danger" : "primary"}
          revisionKey={editor.revision}
          busy={save.isPending}
          disabled={!choice || !ready}
          onOpenChange={(open) => {
            if (!open) setReview(undefined);
          }}
          onConfirm={() => {
            if (!review || !choice || !ready) return;
            save.mutate(
              {
                project,
                expected: review.revision,
                choice,
              },
              { onSuccess: () => setReview(undefined) },
            );
          }}
        >
          {disabling ? (
            <p>
              This removes pull request access for this project across all providers. Runs waiting
              on a pull request pause. Incoming requests keep their settings.
            </p>
          ) : (
            <>
              <p>
                Allow workflows in this project to open, update, track and merge pull requests for{" "}
                <strong>{repository}</strong> using this account when the workflow and policy allow
                it.
              </p>
              {accounts.length === 1 ? (
                <p className="font-medium text-ink-primary">{accounts[0]?.account}</p>
              ) : (
                <fieldset
                  className="divide-y divide-border-subtle border-y border-border-subtle"
                  disabled={save.isPending || stale}
                >
                  <legend className="sr-only">Account for pull requests</legend>
                  {accounts.map((account) => (
                    <label
                      key={account.connection}
                      className="flex min-h-11 cursor-pointer items-center gap-2 py-2"
                    >
                      <input
                        type="radio"
                        name="project-pr-account"
                        className="size-4 shrink-0 accent-ctrl-primary-bg"
                        checked={
                          review?.kind === "enable" &&
                          review.account?.connection === account.connection
                        }
                        onChange={() =>
                          setReview({ kind: "enable", revision: editor.revision, account })
                        }
                      />
                      <span>
                        {account.account}
                        {accounts.filter((a) => a.account === account.account).length > 1 && (
                          <span className="block text-label text-ink-muted">
                            {account.connection}
                          </span>
                        )}
                      </span>
                    </label>
                  ))}
                </fieldset>
              )}
              {grant?.granted && provider && (
                <p>
                  This replaces any saved access for {provider.title}. Other providers keep their
                  permissions.
                </p>
              )}
              {grant?.requires_approval && (
                <p>The account pauses until another administrator approves this change.</p>
              )}
            </>
          )}
          {save.isError && <ErrorBanner error={save.error} />}
        </ConfirmModal>
      )}
    </section>
  );
}

export function ProjectDelivery({ project, label }: { project: string; label?: string }) {
  return (
    <Consent
      key={project}
      project={project}
      label={label ?? (project === "default" ? "Default project" : project)}
    />
  );
}
