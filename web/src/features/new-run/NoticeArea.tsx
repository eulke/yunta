import type { ReactNode, Ref } from "react";
import { ErrorBanner } from "../../components/StateNotice";
import { Words } from "../../components/Words";
import type { RemediationAction } from "../../protocol/generated";
import { useProjectInitMutation } from "../../protocol/queries";
import type { Draft } from "./draft";
import { type Notice, type WayOut, wayOutLabel } from "./newRun";
import { ProjectSetup } from "./ProjectSetup";

/** What stops the start and the ways out of it, read out once when it comes. */
export function NoticeArea({
  draft,
  notice,
  project,
  isAdmin,
  onElsewhere,
  more,
  ref,
}: {
  draft: Draft;
  notice: Notice | null;
  /** The project a setup writes into. */
  project: string | null;
  isAdmin: boolean;
  onElsewhere: (action: RemediationAction) => void;
  /** A way out only this app has. */
  more?: ReactNode;
  ref: Ref<HTMLDivElement>;
}) {
  const setup = useProjectInitMutation();
  const needsSetup = notice?.waysOut.some(isSetup) ?? false;
  const setUp = () =>
    setup.mutate(project ? { dry_run: false, project } : { dry_run: false }, {
      onSuccess: () => draft.act({ kind: "take", remedy: { kind: "check_again" } }),
    });
  const take = (wayOut: WayOut) => {
    if (wayOut.at === "here") draft.act({ kind: "take", remedy: wayOut.remedy });
    else onElsewhere(wayOut.action);
  };
  // A start that waits for its workspace fails the same way until somebody says which one.
  const workspaces = notice?.waysOut.some(isTryAgain) ? draft.workspacesToChoose() : [];
  const others =
    notice?.waysOut.filter(
      (wayOut) => !isSetup(wayOut) && !(isTryAgain(wayOut) && workspaces.length > 0),
    ) ?? [];
  return (
    <>
      <div role="alert">
        {notice ? (
          <div className="start-notice" ref={ref} tabIndex={-1}>
            {notice.says.map(({ lead, text }) => (
              <p key={lead + text}>
                <strong>
                  <Words of={lead} />
                </strong>{" "}
                <Words of={text} />
              </p>
            ))}
            {needsSetup && isAdmin ? <ProjectSetup project={project} /> : null}
            {needsSetup && !isAdmin ? (
              <p>
                Ask a project Admin to initialize <code>.yunta/config.yaml</code>.
              </p>
            ) : null}
            {setup.isError ? <ErrorBanner error={setup.error} /> : null}
            {(needsSetup && isAdmin) || others.length > 0 || workspaces.length > 0 || more ? (
              <div className="ways-out">
                {needsSetup && isAdmin ? (
                  <button
                    type="button"
                    data-way-out={wayOutLabel(SETUP)}
                    disabled={setup.isPending}
                    onClick={setUp}
                  >
                    {setup.isPending ? "Initializing…" : wayOutLabel(SETUP)}
                  </button>
                ) : null}
                {workspaces.map((id) => (
                  <WayOutButton
                    key={id}
                    label={`Start in ${id}`}
                    onTake={() => draft.startIn(id)}
                  />
                ))}
                {others.map((wayOut) => (
                  <WayOutButton
                    key={wayOutLabel(wayOut)}
                    label={wayOutLabel(wayOut)}
                    onTake={() => take(wayOut)}
                  />
                ))}
                {more}
              </div>
            ) : null}
          </div>
        ) : null}
      </div>
      {setup.isSuccess && !needsSetup ? (
        <p role="status" className="start-notice" data-tone="success">
          {setup.data.wrote_config
            ? "Initialized .yunta/config.yaml."
            : "Project configuration is already initialized."}
        </p>
      ) : null}
    </>
  );
}

const SETUP: WayOut = { at: "elsewhere", action: { kind: "init_project" } };

function isSetup(wayOut: WayOut): boolean {
  return wayOut.at === "elsewhere" && wayOut.action.kind === "init_project";
}

function isTryAgain(wayOut: WayOut): boolean {
  return wayOut.at === "here" && wayOut.remedy.kind === "try_again";
}

/** A way out. On a narrow screen the effort of a model gives its place. */
function WayOutButton({ label, onTake }: { label: string; onTake: () => void }) {
  const [short, ...rest] = label.split(" · ");
  return (
    <button type="button" data-way-out={label} aria-label={label} onClick={onTake}>
      {short}
      {rest.length > 0 ? <span className="roomy"> · {rest.join(" · ")}</span> : null}
    </button>
  );
}
