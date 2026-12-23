// What the start form holds, what it sends, and where the engine's verdict on an input lands.
//
// The form holds the request text, one across workflows, and per workflow one text for each input
// the person set to something other than its default (`heldText`). A field that holds nothing
// shows its default, which the engine applies as the workflow wrote it. The engine is the only
// judge of a value: the form sends what it holds (`requestFor`), the same in `run.preflight` and
// `run.start`, and paints the report that comes back at the field each input issue names
// (`issueField`).
//
// What a form holds lives in `StartDraftsProvider`, above every page, per project while the app
// runs, so closing the form, cancelling it or switching the workflow and back shows it again. A
// draft kept in the dialog would be lost each time a page unmounts it. For the same reason a
// start in flight is read from the mutation cache (`useStartInFlight`), not from one dialog: every
// form of the project holds still until its answer lands, including one opened from another page.

import { useMutationState } from "@tanstack/react-query";
import {
  createContext,
  type Dispatch,
  type ReactNode,
  type SetStateAction,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
} from "react";
import type { PreflightIssue, RunRequest, WorkflowInputView } from "../../protocol/generated";
import { mutationKeys } from "../../protocol/queries";

/** The field of the request text, as a step or an issue names it; no other input takes it. */
export const REQUEST_FIELD = "request";

/** What the start form holds for one project. */
export interface StartDraft {
  /** The workflow the form showed last, or `null` before the person picked one. */
  readonly workflow: string | null;
  /** The request text, trimmed when its field was left; `""` for none. */
  readonly request: string;
  /** Per workflow, the text of each input the person set: only what `heldText` returns. */
  readonly inputs: Readonly<Record<string, Readonly<Record<string, string>>>>;
}

const EMPTY_DRAFT: StartDraft = { workflow: null, request: "", inputs: {} };

/**
 * The text the form holds for `input` once a person leaves it as `text`: the trimmed text, or
 * `null` when that is empty or the declared default, which the engine applies itself. Not what the
 * field showed before: a text chosen back to the default holds nothing, whatever came between.
 */
export function heldText(input: WorkflowInputView, text: string): string | null {
  const trimmed = text.trim();
  return trimmed.length === 0 || trimmed === input.default ? null : trimmed;
}

/** The text `input` of `workflow` shows: the person's, else the workflow's default. */
export function shownInput(draft: StartDraft, workflow: string, input: WorkflowInputView): string {
  return draft.inputs[workflow]?.[input.name] ?? input.default ?? "";
}

/** The draft once the person leaves `input` of `workflow` as `text`, or picks `text` as its value. */
export function withInput(
  draft: StartDraft,
  workflow: string,
  input: WorkflowInputView,
  text: string,
): StartDraft {
  const held = heldText(input, text);
  const { [input.name]: was = null, ...others } = draft.inputs[workflow] ?? {};
  if (was === held) {
    return draft;
  }
  const inputs = held === null ? others : { ...others, [input.name]: held };
  return { ...draft, inputs: { ...draft.inputs, [workflow]: inputs } };
}

/** The draft once the person leaves the request field as `text`. */
export function withRequest(draft: StartDraft, text: string): StartDraft {
  const request = text.trim();
  return request === draft.request ? draft : { ...draft, request };
}

/** What is left once a run of `workflow` starts: no request, and none of that workflow's inputs. */
export function afterStart(draft: StartDraft, workflow: string): StartDraft {
  const { [workflow]: _started, ...others } = draft.inputs;
  return { ...draft, request: "", inputs: others };
}

/** Isolates a start form's draft and in-flight state per workspace and project pair. */
export function draftScopeKey(project: string | null, workspace: string | null = null): string {
  return JSON.stringify([workspace || null, project || null]);
}

/**
 * What the form sends for `workflow`, the same in `run.preflight` and `run.start`: the request text
 * and each text the form holds for an input. A default is never in it.
 */
export function requestFor(
  draft: StartDraft,
  workflow: string,
  project: string | null,
  workspace: string | null = null,
  runners: RunRequest["runners"] = {},
): RunRequest {
  const inputs = draft.inputs[workflow] ?? {};
  return {
    workflow,
    request: draft.request || null,
    ...(Object.keys(runners).length ? { runners } : {}),
    ...(Object.keys(inputs).length > 0 ? { inputs: { ...inputs } } : {}),
    ...(project ? { project } : {}),
    ...(workspace ? { workspace } : {}),
  };
}

/**
 * The field an input issue names among `declared`: the request text for a request-bound input, and
 * `null` for any other issue, which paints with the blockers.
 */
export function issueField(
  issue: PreflightIssue,
  declared: ReadonlyArray<WorkflowInputView>,
): string | null {
  if (issue.kind.code !== "input_missing" && issue.kind.code !== "input_invalid") {
    return null;
  }
  const named = issue.kind.input;
  const input = declared.find((candidate) => candidate.name === named);
  if (input) {
    return input.is_request ? REQUEST_FIELD : input.name;
  }
  return named === REQUEST_FIELD ? REQUEST_FIELD : null;
}

/** Whether a person must give `input` a value: required, and the workflow gives no default. */
export function needsValue(input: WorkflowInputView): boolean {
  return input.required && input.default == null;
}

const DEFAULT_REQUEST_PLACEHOLDER = "Describe the change or issue for this run…";

/** The declared inputs as the form lays them out: the request text fills the request-bound ones. */
export interface StartFormFields {
  /** The inputs the form shows as fields of their own: every input the request text does not fill. */
  fields: WorkflowInputView[];
  /** The fields a person must fill in, shown first. */
  needed: WorkflowInputView[];
  /** The other fields, grouped under one disclosure. */
  optional: WorkflowInputView[];
  requestNeeded: boolean;
  /** The workflow takes inputs but none from the request text, so the request is only a note. */
  requestOptional: boolean;
  requestPlaceholder: string;
}

export function startFormFields(declared: ReadonlyArray<WorkflowInputView>): StartFormFields {
  const requestBound = declared.filter((input) => input.is_request);
  const fields = declared.filter((input) => !input.is_request);
  const description = requestBound
    .map((input) => input.description?.trim() ?? "")
    .find((text) => text.length > 0);
  return {
    fields,
    needed: fields.filter(needsValue),
    optional: fields.filter((input) => !needsValue(input)),
    requestNeeded: requestBound.some(needsValue),
    requestOptional: fields.length > 0 && requestBound.length === 0,
    requestPlaceholder: description ?? DEFAULT_REQUEST_PLACEHOLDER,
  };
}

type Drafts = Readonly<Record<string, StartDraft>>;

interface StartDraftsState {
  readonly actor: string | null;
  readonly drafts: Drafts;
}

const StartDrafts = createContext<
  readonly [StartDraftsState, Dispatch<SetStateAction<StartDraftsState>>] | null
>(null);

/** Keeps what every start form holds, per workspace and project, while the app runs. */
export function StartDraftsProvider({ children }: { children: ReactNode }) {
  const state = useState<StartDraftsState>({ actor: null, drafts: {} });
  return <StartDrafts.Provider value={state}>{children}</StartDrafts.Provider>;
}

/** What the start form holds for `workspace` and `project`, and the one way to change it. */
export function useStartDraft(
  project: string | null,
  workspace: string | null = null,
  actorId?: string | null,
): {
  draft: StartDraft;
  update: (change: (draft: StartDraft) => StartDraft) => void;
} {
  const held = useContext(StartDrafts);
  if (!held) {
    throw new Error("the start form needs a StartDraftsProvider above it");
  }
  const [state, setState] = held;
  const normalizedActor = actorId?.trim() || null;
  const actorChanged =
    normalizedActor !== null && state.actor !== null && state.actor !== normalizedActor;

  useEffect(() => {
    if (!normalizedActor) {
      return;
    }
    setState((prev) => {
      if (prev.actor === normalizedActor) {
        return prev;
      }
      if (prev.actor === null) {
        return { ...prev, actor: normalizedActor };
      }
      return { actor: normalizedActor, drafts: {} };
    });
  }, [normalizedActor, setState]);

  const key = draftScopeKey(project, workspace);
  const update = useCallback(
    (change: (draft: StartDraft) => StartDraft) =>
      setState((prev) => {
        const reset =
          normalizedActor !== null && prev.actor !== null && prev.actor !== normalizedActor;
        const baseDrafts = reset ? {} : prev.drafts;
        return {
          actor: normalizedActor ?? prev.actor,
          drafts: { ...baseDrafts, [key]: change(baseDrafts[key] ?? EMPTY_DRAFT) },
        };
      }),
    [key, normalizedActor, setState],
  );
  const draft = actorChanged ? EMPTY_DRAFT : (state.drafts[key] ?? EMPTY_DRAFT);
  return useMemo(() => ({ draft, update }), [draft, update]);
}

/**
 * Whether a `run.start` a start form of `workspace` and `project` sent is still in flight,
 * whichever form sent it: one that closed meanwhile, or one under the form asking.
 */
export function useStartInFlight(project: string | null, workspace: string | null = null): boolean {
  const targetProject = project || null;
  const targetWorkspace = workspace || null;
  const matches = useMutationState({
    filters: { mutationKey: mutationKeys.startRun, status: "pending" },
    select: (mutation) => {
      const vars = mutation.state.variables as RunRequest | undefined;
      return (
        (vars?.project ?? null) === targetProject && (vars?.workspace ?? null) === targetWorkspace
      );
    },
  });
  return matches.some(Boolean);
}
