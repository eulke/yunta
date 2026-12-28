import type { AdoptionLevel, ConfigField } from "../../protocol/generated";
import { formatQuantity } from "./settingsQuantities";

export const adoptionLevels = [
  {
    id: "repro_only",
    label: "Level 0 · Repro only",
    effect: "Limit edits to configured test paths.",
  },
  {
    id: "guarded_unproven",
    label: "Level 1 · Guarded",
    effect: "Require review of tasks and changes at internal gates.",
  },
  {
    id: "full_evidence",
    label: "Level 2 · Full evidence",
    effect: "Require evidence for changes outside documentation.",
  },
  {
    id: "selective_auto_merge",
    label: "Level 3 · Auto-merge",
    effect: "Allow eligible projects to merge automatically after verification.",
  },
] satisfies { id: AdoptionLevel; label: string; effect: string }[];

export function adoptionLevelToNumber(level: AdoptionLevel | number) {
  return typeof level === "number" ? level : adoptionLevels.findIndex(({ id }) => id === level);
}

export function formatAdoptionLevel(level: AdoptionLevel | number) {
  return adoptionLevels[adoptionLevelToNumber(level)]?.label ?? String(level);
}

type Choice = { label: string; effect: string };

const choices: Record<string, Record<string, Choice>> = {
  "adoption.level": Object.fromEntries(adoptionLevels.map((level, index) => [index, level])),
  "defaults.ask": {
    when_needed: { label: "When needed", effect: "Ask when a decision requires review." },
    always: { label: "Always ask", effect: "Request a decision at every approval gate." },
  },
  "defaults.loads": {
    run: { label: "Run", effect: "Keep personal CLI settings out of the session." },
    person: { label: "Person", effect: "Load the user's CLI settings." },
  },
  // by hand: the ways to read of a setting, one of which is named as a state is
  "permissions.read.mode": {
    "private-home": {
      label: "Private home",
      effect: "Give the process an isolated home directory.",
    },
    allowlist: { label: "Allowed paths only", effect: "Limit reads to approved paths." },
    open: { label: "Open", effect: "Let the process read the host home directory." },
  },
  "permissions.scope_requests.mode": {
    rules: { label: "Apply rules", effect: "Use the configured rules to evaluate extra paths." },
    ask: { label: "Ask for approval", effect: "Let a reviewer decide on additional files." },
    deny: { label: "Deny requests", effect: "Keep the original file scope." },
  },
  "merge_queue.mode": {
    pr_api_strict: {
      label: "Yunta merges",
      effect: "Yunta syncs and verifies the branch, then merges through the forge API.",
    },
    external: {
      label: "Forge queue merges",
      effect: "The forge queues and merges the verified pull request.",
    },
    manual_pr_merge: {
      label: "A person merges",
      effect: "Yunta reports verification and leaves the merge to a reviewer.",
    },
  },
  "merge_queue.on_stale_approval": {
    sync_before_approval: {
      label: "Sync before approval",
      effect: "Update the branch against the base before requesting approval.",
    },
    require_reapproval: {
      label: "Ask again after sync",
      effect: "Pause for a new approval if syncing with the base changes the head commit.",
    },
  },
};

export function choiceFor(path: string[], value: string) {
  const group = choices[path.join(".")];
  return group && Object.hasOwn(group, value) ? group[value] : undefined;
}

export function displayValue(field: Pick<ConfigField, "path"> & Partial<ConfigField>, raw: string) {
  if (field.kind === "list" && !raw) return "None";
  if (field.kind === "toggle") return raw === "true" ? "On" : raw === "false" ? "Off" : raw;
  if (field.rules?.quantity) return formatQuantity(raw, field.rules.quantity);
  const choice = choiceFor(field.path, raw);
  if (choice) return choice.label;
  if (field.kind === "select") {
    if (field.path.at(-1) === "report")
      return raw === "junit_xml" ? "JUnit XML" : raw === "none" ? "None" : raw;
    if (field.path.at(-1) === "loads")
      return raw === "run" ? "Run" : raw === "person" ? "Person" : raw;
  }
  return raw;
}
