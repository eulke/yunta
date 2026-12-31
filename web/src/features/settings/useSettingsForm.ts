import { createContext, useContext, useEffect, useRef, useState } from "react";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type { ConfigEdit, ConfigForm, SettingsOwner } from "../../protocol/generated";
import type { WrittenWay } from "../outside-plan/written";

export type Change = (...edits: ConfigEdit[]) => void;

export type FieldIssue = {
  path?: string[] | undefined;
  message: string;
  rule?: string | undefined;
  location?: string | undefined;
};

type IncompleteInput = {
  path: string[];
  label: string;
  raw: string | string[] | WrittenWay;
  message: string;
  unit?: string | undefined;
};

// Keep unfinished input above the category switch. Only ConfigEdit crosses the wire.
export const FieldValidation = createContext<{
  incomplete: IncompleteInput[];
  reject: (input: IncompleteInput) => void;
  resolve: (path: string[]) => void;
  issue: FieldIssue | undefined;
} | null>(null);

export function samePath(left: string[] | undefined, right: string[]) {
  return left?.length === right.length && right.every((key, i) => left[i] === key);
}

export function useFieldValidation(path: string[]) {
  const validation = useContext(FieldValidation);
  const input = validation?.incomplete.find((item) => samePath(item.path, path));
  const issue = validation?.issue;
  return {
    input,
    issue: input ?? (samePath(issue?.path, path) ? issue : undefined),
    reject: (draft: Omit<IncompleteInput, "path">) => validation?.reject({ ...draft, path }),
    resolve: () => validation?.resolve(path),
  };
}

function editIssue(error: unknown, edits: ConfigEdit[]): FieldIssue {
  const rpc = error instanceof YuntaRpcError ? error : undefined;
  const path = record(rpc?.data).path;
  const single = edits.length === 1 && (!rpc || rpc.code === "invalid");
  const detail = error instanceof Error ? error.message : "Unable to check these settings.";
  const location =
    rpc?.rule === "config_edit" ? detail.match(/^\[[^\]]+\] line \d+:\d+: /)?.[0] : undefined;
  return {
    path:
      Array.isArray(path) && path.length && path.every((key) => typeof key === "string")
        ? path
        : single
          ? edits[0]?.path
          : undefined,
    message: location ? detail.slice(location.length) : detail,
    rule: rpc?.rule,
    location,
  };
}

export function record(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}
export function at(values: unknown, path: string[]): unknown {
  return path.reduce<unknown>(
    (node, key) => (Object.hasOwn(record(node), key) ? record(node)[key] : undefined),
    values,
  );
}

function overlay(values: unknown, edit: ConfigEdit, depth = 0): unknown {
  const key = edit.path[depth];
  if (key === undefined) return values;
  const next = { ...record(values) };
  if (depth + 1 < edit.path.length)
    return { ...next, [key]: overlay(at(next, [key]), edit, depth + 1) };
  else if (edit.op === "set") return { ...next, [key]: edit.value };
  else delete next[key];
  return next;
}

export function useSettingsForm(
  scope: "project" | "person" | SettingsOwner,
  project: string | null,
  source: string,
  setSource: (source: string) => void,
  enabled: boolean,
) {
  const [form, setForm] = useState<ConfigForm>();
  const [edits, setEdits] = useState<ConfigEdit[]>([]);
  const [issue, setIssue] = useState<FieldIssue>();
  const [incomplete, setIncomplete] = useState<IncompleteInput[]>([]);
  const generation = useRef(0);
  const current = form?.source === source ? form : undefined;
  const queued = edits.length > 0;
  const reset = () => {
    generation.current++;
    setIssue(undefined);
    setIncomplete([]);
    setEdits([]);
  };
  const reject = (input: IncompleteInput) => {
    setIncomplete((old) => [...old.filter((item) => !samePath(item.path, input.path)), input]);
    if (edits.some((edit) => samePath(edit.path, input.path))) {
      generation.current++;
      setIssue(undefined);
      setEdits((old) => old.filter((edit) => !samePath(edit.path, input.path)));
    }
  };
  const resolve = (path: string[]) =>
    setIncomplete((old) => old.filter((item) => !samePath(item.path, path)));
  const change: Change = (...changes) => {
    generation.current++;
    setIssue(undefined);
    const keep = (edit: { path: string[] }) =>
      !changes.some((next) => next.path.every((key, i) => edit.path[i] === key));
    // An unknown array is one wire edit, but its cells have separate input drafts.
    setIncomplete((old) =>
      old.filter(
        (item) =>
          !changes.some(
            (next) =>
              samePath(next.path, item.path) ||
              (next.op === "unset" && next.path.every((key, i) => item.path[i] === key)),
          ),
      ),
    );
    setEdits((old) => [...old.filter(keep), ...changes]);
  };
  useEffect(() => {
    if (!enabled || (current && !queued)) return;
    const request = ++generation.current;
    setIssue(undefined);
    const check = async () => {
      try {
        const next =
          typeof scope === "object"
            ? await yuntaClient.call("settings.edit", { owner: scope, source, edits })
            : await yuntaClient.call("config.edit", {
                scope,
                source,
                ...(project ? { project } : {}),
                ...(queued ? { edits } : {}),
              });
        if (request !== generation.current) return;
        if (!Array.isArray(next.fields) || typeof next.source !== "string")
          throw new Error("This daemon does not support the settings form.");
        setForm(next);
        setEdits([]);
        if (queued) setSource(next.source);
      } catch (error) {
        if (request === generation.current) setIssue(editIssue(error, edits));
      }
    };
    const timer = window.setTimeout(check, queued ? 180 : 0);
    return () => {
      generation.current++;
      window.clearTimeout(timer);
    };
  }, [enabled, scope, project, source, setSource, current, edits, queued]);
  return {
    form: current,
    values: edits.reduce<unknown>((values, edit) => overlay(values, edit), current?.values),
    pending: queued || incomplete.length > 0,
    incomplete,
    reject,
    resolve,
    issue,
    reset,
    change,
  };
}
