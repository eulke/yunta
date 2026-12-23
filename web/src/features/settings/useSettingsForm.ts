import { useEffect, useRef, useState } from "react";
import { yuntaClient } from "../../protocol/client";
import type { ConfigEdit, ConfigForm } from "../../protocol/generated";

export type Change = (...edits: ConfigEdit[]) => void;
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
  scope: "project" | "person",
  project: string | null,
  source: string,
  setSource: (source: string) => void,
  enabled: boolean,
) {
  const [form, setForm] = useState<ConfigForm>();
  const [edits, setEdits] = useState<ConfigEdit[]>([]);
  const [issue, setIssue] = useState<string>();
  const generation = useRef(0);
  const current = form?.source === source ? form : undefined;
  const pending = edits.length > 0;
  const reset = () => {
    generation.current++;
    setIssue(undefined);
    setEdits([]);
  };
  const change: Change = (...changes) => {
    generation.current++;
    setIssue(undefined);
    setEdits((old) => [
      ...old.filter(
        (edit) => !changes.some((next) => next.path.every((key, i) => edit.path[i] === key)),
      ),
      ...changes,
    ]);
  };
  useEffect(() => {
    if (!enabled || (current && !pending)) return;
    const request = ++generation.current;
    setIssue(undefined);
    const check = async () => {
      try {
        const next = await yuntaClient.call("config.edit", {
          scope,
          source,
          ...(project ? { project } : {}),
          ...(pending ? { edits } : {}),
        });
        if (request !== generation.current) return;
        if (!Array.isArray(next.fields) || typeof next.source !== "string")
          throw new Error("This daemon does not support the settings form.");
        setForm(next);
        setEdits([]);
        if (pending) setSource(next.source);
      } catch (error) {
        if (request === generation.current)
          setIssue(error instanceof Error ? error.message : "Unable to check these settings.");
      }
    };
    const timer = window.setTimeout(check, pending ? 180 : 0);
    return () => {
      generation.current++;
      window.clearTimeout(timer);
    };
  }, [enabled, scope, project, source, setSource, current, edits, pending]);
  return {
    form: current,
    values: edits.reduce<unknown>((values, edit) => overlay(values, edit), current?.values),
    pending,
    issue,
    reset,
    change,
  };
}
