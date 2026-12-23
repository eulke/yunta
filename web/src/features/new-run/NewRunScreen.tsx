import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import {
  useContext,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { ProjectChoicesContext } from "../../components/projectChoices";
import { ErrorBanner } from "../../components/StateNotice";
import { useKeyboardInset } from "../../lib/keyboardInset";
import { useActiveProject } from "../../lib/project";
import { isMotionReduced } from "../../lib/ui-helpers";
import type { RemediationAction } from "../../protocol/generated";
import {
  useConfig,
  useInitialize,
  useProject,
  useRuns,
  useWorkflows,
} from "../../protocol/queries";
import { MESSAGE_FIELD, RunPage } from "../runs/runPage";
import { type PausedSetup, setupKey } from "../work/SetupReturn";
import type { Draft } from "./draft";
import { fieldId } from "./InputField";
import { NoticeArea } from "./NoticeArea";
import { type Focus, type Notice, TEXT, wayOutLabel } from "./newRun";
import { Outline } from "./Outline";
import type { OpenPicker } from "./Picker";
import { RecentRuns } from "./RecentRuns";
import { RunBox } from "./RunBox";
import { ScreenTitle } from "./ScreenTitle";
import type { StartAccess } from "./startAccess";
import { useWayElsewhere } from "./useWayElsewhere";
import "./new-run.css";

/** What a repository with no configuration and no workflow says, which no check can: it has none. */
const NOT_SET_UP: Notice = {
  says: [
    {
      lead: "Repository is not initialized",
      text: "(missing `.yunta/config.yaml` and no starter workflows installed).",
    },
  ],
  waysOut: [{ at: "elsewhere", action: { kind: "init_project" } }],
};

/** One draft on screen. A person writes in it from the moment it opens. */
export function NewRunScreen({
  draft,
  access: { target, refusal, mayRead, mayStart, isAdmin },
  corrects,
  workflow,
}: {
  draft: Draft;
  access: StartAccess;
  /** The stopped run this one corrects. */
  corrects: string | null;
  /** The workflow the address asks for. */
  workflow: string | undefined;
}) {
  const painted = useSyncExternalStore(draft.subscribe, draft.version);
  useKeyboardInset();
  const { model } = draft;
  const navigate = useNavigate();
  const main = useRef<HTMLElement>(null);
  const noticeBox = useRef<HTMLDivElement>(null);
  const [picker, setPicker] = useState<OpenPicker | null>(null);

  // What the daemon reads for the screen. Each answer goes to the draft, the ones kept from an
  // earlier visit before it opens, so it asks about them once.
  const project = useProject(target.project, mayRead);
  const workflows = useWorkflows(mayRead, target.project);
  const runs = useRuns(true, mayRead && project.isSuccess, project.data?.name, target.workspace);
  // biome-ignore lint/correctness/useExhaustiveDependencies: a list read again says so by its time
  useLayoutEffect(() => {
    if (workflows.data) draft.workflowsListed(workflows.data.items);
  }, [draft, workflows.data, workflows.dataUpdatedAt]);
  useLayoutEffect(() => {
    if (project.data) draft.projectRead(project.data);
  }, [draft, project.data]);
  useLayoutEffect(() => {
    if (runs.data) draft.runsListed(runs.data.items);
  }, [draft, runs.data]);
  useLayoutEffect(() => {
    if (!mayStart) return;
    draft.act({ kind: "open" });
    return () => draft.act({ kind: "leave" });
  }, [draft, mayStart]);

  // The address picks the workflow once: from then on the person does.
  const listed = workflows.data !== undefined;
  useLayoutEffect(() => {
    if (!workflow || !listed) return;
    draft.act({ kind: "pick_workflow", workflow });
    void navigate({ to: "/new", search: {}, replace: true });
  }, [draft, workflow, listed, navigate]);

  // The run's page loads while the person writes, so it paints whole when the run exists.
  useEffect(() => void RunPage.preload?.(), []);
  useEffect(
    () =>
      draft.onStarted(async (run) => {
        await navigate({
          to: "/runs/$runId",
          params: { runId: run.id },
          viewTransition: !isMotionReduced(),
        });
        // The same box, to talk to the agent. On a phone it would raise the keyboard over the run.
        if (window.matchMedia?.("(pointer: fine)").matches) {
          document.getElementById(MESSAGE_FIELD)?.focus({ preventScroll: true });
        }
      }),
    [draft, navigate],
  );

  const paused: PausedSetup = { workflow: model.workflow(), corrects };
  const { activeProject, activeWorkspace } = useActiveProject();
  const selected = { project: activeProject, workspace: activeWorkspace };
  const goElsewhere = useWayElsewhere(selected, paused);
  useEndPause(corrects);

  // Where a step of the person takes them. It waits for the picker they picked in to close, since
  // an open one holds the focus, and for the step to be on screen, with the control it goes to.
  const writes = useRef(false);
  useEffect(() => {
    if (painted !== draft.version()) return;
    const focus = draft.takeFocus();
    if (focus) moveTo(focus);
    else if (writes.current) write();
    writes.current = false;
  });
  const moveTo = (focus: Focus) => {
    if (focus.kind === "way_out") {
      const label = wayOutLabel(focus.wayOut);
      const ways = [...(noticeBox.current?.querySelectorAll("button") ?? [])];
      (ways.find((way) => way.dataset.wayOut === label) ?? ways[0] ?? noticeBox.current)?.focus();
      return;
    }
    const { field } = focus;
    // An input the box does not paint is an option. A text it does not paint is nowhere.
    if (!enter(fieldId(field)) && field.kind === "input") {
      setPicker({ name: "options", startAt: fieldId(field) });
    }
  };
  const write = () => {
    const [first] = model.fields();
    if (!enter(fieldId(TEXT)) && first) enter(fieldId({ kind: "input", name: first.input }));
  };

  const start = () => {
    if (refusal) {
      noticeBox.current?.focus();
      return;
    }
    setPicker(null);
    draft.act({ kind: "start" });
  };
  const startNow = useRef(start);
  startNow.current = start;
  useEffect(() => {
    const press = (event: KeyboardEvent) => {
      if (event.key !== "Enter" || !(event.metaKey || event.ctrlKey) || event.isComposing) return;
      const at = event.target;
      const here = at === document.body || main.current?.contains(at as Node);
      if (here || (at instanceof Element && at.closest(".picker"))) {
        event.preventDefault();
        startNow.current();
      }
    };
    window.addEventListener("keydown", press);
    return () => window.removeEventListener("keydown", press);
  }, []);

  const choices = useContext(ProjectChoicesContext);
  const offered = workflows.data?.items ?? [];
  const none = workflows.isSuccess && offered.length === 0 && corrects === null;
  const config = useConfig("project", mayRead && none, target.project);
  const bare = none && config.data && "source" in config.data && config.data.revision == null;
  const unread = [workflows, config, project].find((query) => query.isError);
  const notice = refusal ?? (none && !config.isSuccess ? null : bare ? NOT_SET_UP : model.notice());
  const elsewhere = (action: RemediationAction) => void goElsewhere(action, offered);

  return (
    <main ref={main} className="new-run">
      <ScreenTitle
        draft={draft}
        projects={corrects === null ? choices : null}
        picker={picker}
        onPicker={setPicker}
      />
      <RunBox
        draft={draft}
        withheld={refusal !== null}
        listing={workflows.isLoading}
        picker={picker}
        onPicker={setPicker}
        onWrite={() => {
          writes.current = true;
        }}
        onStart={start}
        onPress={() => settleAfterPress(draft)}
        notice={
          <>
            {unread && !refusal ? (
              <div className="box-unread">
                <ErrorBanner error={unread.error} onRetry={() => void unread.refetch()} />
              </div>
            ) : null}
            {none && config.isLoading ? (
              <p role="status" className="start-notice" data-tone="quiet">
                Checking project configuration…
              </p>
            ) : null}
            <NoticeArea
              ref={noticeBox}
              draft={draft}
              notice={notice}
              project={target.project}
              isAdmin={isAdmin}
              onElsewhere={elsewhere}
              more={
                none && !bare ? (
                  <button type="button" onClick={() => void navigate({ to: "/packs" })}>
                    Open Packs
                  </button>
                ) : null
              }
            />
          </>
        }
      />
      <Outline draft={draft} />
      <RecentRuns draft={draft} />
    </main>
  );
}

/** Focuses the control `id` names, at the end of a text no caret was in. */
function enter(id: string): boolean {
  const control = document.getElementById(id);
  if (!control) return false;
  control.focus({ preventScroll: true });
  const typed = control instanceof HTMLTextAreaElement || control instanceof HTMLInputElement;
  if (typed && control.selectionEnd === 0) {
    control.setSelectionRange(control.value.length, control.value.length);
  }
  return true;
}

/** Holds the screen still from the press of a pointer until after its click. */
function settleAfterPress(draft: Draft): void {
  draft.keepAnswersBack();
  const done = new AbortController();
  const release = () => {
    done.abort();
    setTimeout(() => draft.letAnswersLand(), 0);
  };
  window.addEventListener("pointerup", release, { signal: done.signal });
  window.addEventListener("pointercancel", release, { signal: done.signal });
}

/** Coming to the screen a setup was paused on ends the pause. */
function useEndPause(corrects: string | null): void {
  const queries = useQueryClient();
  const { activeProject, activeWorkspace } = useActiveProject();
  const actor = useInitialize().data?.actor_id;
  useEffect(() => {
    const key = setupKey(actor, activeProject, activeWorkspace);
    if (queries.getQueryData<PausedSetup | null>(key)?.corrects === corrects) {
      queries.setQueryData(key, null);
    }
  }, [queries, actor, activeProject, activeWorkspace, corrects]);
}
