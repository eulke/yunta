import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { ArrowRight, ChevronDown, Plus } from "lucide-react";
import { useMemo, useState } from "react";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import { counted } from "../../lib/words";
import { isConflictError, yuntaClient } from "../../protocol/client";
import type {
  ConnectorTarget,
  ProjectSourceAccount,
  SetProjectSourcesParams,
  ProjectSources as View,
} from "../../protocol/generated";
import { queryKeys } from "../../protocol/queries";
import { ConnectorMark } from "../connectors/ConnectorMark";
import { Picker } from "../connectors/Picker";
import { targetKey, targetLabel } from "../connectors/routes";
import { Status } from "../connectors/Status";
import { FORM_FIELD_CLASS } from "../workspace/workspaceForms";

const projectSources = queryKeys.projectSources;

function linkedHere(account: ProjectSourceAccount, target: ConnectorTarget) {
  const key = targetKey(target);
  return account.choices.filter(({ linked }) => linked.some((t) => targetKey(t) === key));
}

type Edit = { account: ProjectSourceAccount; target: ConnectorTarget };

function EditSources({
  edit: { account, target },
  approval,
  changed,
  close,
  saved,
}: {
  edit: Edit;
  approval: boolean;
  changed: boolean;
  close: () => void;
  saved: () => void;
}) {
  const qc = useQueryClient();
  const [before] = useState(() => new Set(linkedHere(account, target).map(({ id }) => id)));
  const [selected, setSelected] = useState(before);
  const choices = useMemo(
    () =>
      account.choices
        .toSorted(
          (a, b) =>
            Number(!!b.matches_remote) - Number(!!a.matches_remote) ||
            Number(before.has(b.id)) - Number(before.has(a.id)),
        )
        .map(({ id, title, matches_remote }) => ({
          id,
          label: title,
          ...(matches_remote && { detail: "Git remote" }),
        })),
    [account.choices, before],
  );
  const dirty = before.size !== selected.size || [...selected].some((id) => !before.has(id));
  const save = useMutation({
    mutationFn: (params: SetProjectSourcesParams) =>
      yuntaClient.call("connector.set_project_sources", params),
    onError: async (error) => {
      if (isConflictError(error)) await qc.invalidateQueries({ queryKey: projectSources });
    },
    onSuccess: async () => {
      await Promise.all(
        [projectSources, queryKeys.pullRequestDelivery, ["ruleSources"], ["preflight"]].map(
          (queryKey) => qc.invalidateQueries({ queryKey }),
        ),
      );
      saved();
    },
  });
  const stale = !save.isPending && (changed || isConflictError(save.error));
  const title = `Link ${account.source === "project" ? `${account.provider.title} ` : ""}${account.sources}`;
  return (
    <ModalDialog
      open
      title={title}
      description={`${targetLabel(target)} · ${account.account}`}
      onOpenChange={() => {
        if (!save.isPending) close();
      }}
      maxWidthClass="max-w-[31rem]"
      footer={
        <>
          <Button disabled={save.isPending} onClick={close}>
            {stale ? "Close" : "Cancel"}
          </Button>
          <Button
            disabled={!dirty || stale || save.isPending}
            variant={selected.size || !dirty ? "primary" : "danger"}
            onClick={() =>
              save.mutate({
                connection: account.connection,
                revision: account.revision,
                target,
                sources: [...selected],
              })
            }
          >
            {save.isPending ? "Saving…" : !selected.size && dirty ? "Unlink all" : "Save links"}
          </Button>
        </>
      }
    >
      <fieldset className="min-w-0 space-y-3" disabled={stale || save.isPending}>
        <Picker
          choices={choices}
          label={`Search ${account.sources}`}
          selected={selected}
          onChange={setSelected}
        />
        <p className="text-label text-ink-muted">
          {account.source === "repository"
            ? "Issues from these repositories can start work in this project. This keeps pull request permissions unchanged."
            : `Linked ${account.sources} can send requests to this project.`}
        </p>
        {approval && (
          <p className="text-label text-ink-muted">
            An approver reviews these changes before they take effect.
          </p>
        )}
        {stale ? (
          <p role="alert" className="text-label text-tone-warning-fg">
            This connection changed. Close and reopen the list to review the current links.
          </p>
        ) : save.isError ? (
          <ErrorBanner error={save.error} />
        ) : null}
      </fieldset>
    </ModalDialog>
  );
}

function Account({
  account,
  target,
  edit,
}: {
  account: ProjectSourceAccount;
  target: ConnectorTarget;
  edit: () => void;
}) {
  const linked = linkedHere(account, target);
  const available = account.choices.length;
  const names = linked.map((s) => s.title).join(" · ");
  const pending = account.state === "awaiting_approval";
  const label =
    account.source === "project" ? `${account.provider.title} ${account.sources}` : account.sources;
  return (
    <li className="flex min-w-0 flex-wrap items-start gap-x-3 gap-y-2 py-3.5">
      <ConnectorMark {...account.provider} size="compact" />
      <div className="min-w-0 flex-1 basis-40 text-label text-ink-muted [overflow-wrap:anywhere]">
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
          <h3 className="font-semibold text-ink-primary">{account.provider.title}</h3>
          <span>{account.account}</span>
          {account.state !== "running" && account.state !== "paused" && (
            <Status state={account.state} />
          )}
        </div>
        {linked.length > 3 ? (
          <details className="group mt-1">
            <summary className="inline-flex cursor-pointer items-center gap-1 text-tone-accent-fg">
              {counted(linked.length, account.source, account.sources)} linked
              <ChevronDown className="size-3.5 group-open:rotate-180" aria-hidden />
            </summary>
            <p className="mt-1">{names}</p>
          </details>
        ) : (
          <p className="mt-0.5">
            {names ||
              (available
                ? `${counted(available, account.source, account.sources)} available`
                : `No ${account.sources} available. Check account access in Connectors.`)}
          </p>
        )}
      </div>
      {available > 0 && !pending && (
        <Button size="sm" aria-haspopup="dialog" onClick={edit} className="max-[420px]:w-full">
          {linked.length ? (
            "Edit links"
          ) : (
            <>
              <Plus className="size-4" aria-hidden />
              Link {label}
            </>
          )}
        </Button>
      )}
    </li>
  );
}

function SourceList({ view, workspace }: { view: View; workspace: string | null }) {
  const [picked, setPicked] = useState("");
  const [edit, setEdit] = useState<Edit>();
  const [notice, setNotice] = useState("");
  const { accounts, targets, can_connect, organization } = view;
  const target =
    workspace || picked
      ? targets.find((t) => t.workspace === (workspace || picked))
      : targets.length === 1
        ? targets[0]
        : undefined;
  const hasAccess = can_connect || accounts.length > 0;
  const connect = hasAccess && (
    <Link
      to="/settings/$scope"
      params={{ scope: "connectors" }}
      search={organization ? { organization } : {}}
      className="inline-flex min-h-10 shrink-0 items-center gap-1.5 text-label font-medium text-tone-accent-fg hover:underline"
    >
      {accounts.length ? "Manage accounts" : "Connect an account"}{" "}
      <ArrowRight className="size-4" aria-hidden />
    </Link>
  );
  return (
    <details className="group/sources border-b border-border-subtle pb-3">
      <summary className="flex min-h-11 cursor-pointer list-none items-center justify-between gap-3 text-ink-primary [&::-webkit-details-marker]:hidden">
        <span className="text-title3">Incoming requests</span>
        <span className="inline-flex min-w-0 items-center gap-2 text-label text-ink-muted">
          {!hasAccess
            ? "Restricted"
            : target && accounts.some((account) => linkedHere(account, target).length)
              ? counted(
                  accounts.reduce(
                    (total, account) => total + linkedHere(account, target).length,
                    0,
                  ),
                  "source",
                  "sources",
                )
              : target || !accounts.length
                ? "None"
                : "Choose workspace"}
          <ChevronDown aria-hidden className="size-4 shrink-0 group-open/sources:rotate-180" />
        </span>
      </summary>
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-1 py-2 text-label text-ink-muted">
        <p className="min-w-0 flex-1 basis-60">
          {hasAccess
            ? "Choose which repositories and issue trackers can send work here. This keeps the project’s Git remote and pull request access unchanged."
            : "A connection editor manages incoming requests for this project."}
        </p>
        {connect}
      </div>
      {accounts.length > 0 && (
        <>
          {!workspace && targets.length > 1 && (
            <label className="flex flex-wrap items-center gap-2 text-label text-ink-muted">
              Workspace for links
              <select
                className={`${FORM_FIELD_CLASS} max-w-60`}
                value={target?.workspace ?? ""}
                onChange={(event) => {
                  setPicked(event.target.value);
                  setNotice("");
                }}
              >
                <option value="" disabled>
                  Choose a workspace
                </option>
                {targets.map((t) => (
                  <option key={targetKey(t)} value={t.workspace ?? ""}>
                    {t.workspace}
                  </option>
                ))}
              </select>
            </label>
          )}
          {target ? (
            <ul className="divide-y divide-border-subtle">
              {accounts.map((account) => (
                <Account
                  key={account.connection}
                  account={account}
                  target={target}
                  edit={() => {
                    setNotice("");
                    setEdit({ account, target });
                  }}
                />
              ))}
            </ul>
          ) : workspace || targets.length === 0 ? (
            <p className="text-body text-ink-muted">
              This project needs an accessible workspace before you can link sources.
            </p>
          ) : null}
        </>
      )}
      {notice && (
        <p role="status" className="text-label text-tone-success-fg">
          {notice}
        </p>
      )}
      {edit && (
        <EditSources
          edit={edit}
          approval={view.requires_approval}
          changed={
            !target ||
            targetKey(edit.target) !== targetKey(target) ||
            !accounts.some(
              (a) =>
                a.connection === edit.account.connection && a.revision === edit.account.revision,
            )
          }
          close={() => setEdit(undefined)}
          saved={() => {
            setEdit(undefined);
            setNotice(view.requires_approval ? "Links submitted for approval." : "Links saved.");
          }}
        />
      )}
    </details>
  );
}

export function ProjectSources({
  project,
  workspace,
}: {
  project: string;
  workspace: string | null;
}) {
  const query = useQuery({
    queryKey: [...projectSources, project],
    queryFn: ({ signal }) => yuntaClient.call("connector.project_sources", { project }, { signal }),
    gcTime: 0,
    refetchOnWindowFocus: "always",
    retry: false,
  });
  if (query.isError)
    return <ErrorBanner error={query.error} onRetry={() => void query.refetch()} />;
  if (!query.data) return <LoadingSkeleton label="Loading project connections" />;
  return (
    <SourceList
      key={JSON.stringify([project, workspace, query.data.organization])}
      view={query.data}
      workspace={workspace}
    />
  );
}
