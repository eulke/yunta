import type {
  DecisionView,
  EventBody,
  FindingView,
  NoteView,
  Part,
  QuestionItem,
  TaskItem,
} from "../../protocol/generated";

export type PlaceGroup = "primary" | "tasks" | "files" | "says" | "you";

export interface DecisionPlace {
  id: string;
  label: string;
  group: PlaceGroup;
  indexNumber?: number;
  caution?: boolean;
  noteCount: number;
  badge?: string;
}

/**
 * Every place except the personal notes summary counts toward canonical review coverage
 * across Web, TUI, and bridges (including `"overview"`).
 */
export function isReviewablePlace(place: Pick<DecisionPlace, "id">): boolean {
  return place.id !== "notes";
}

export function findingRelatesToTask(finding: FindingView, task: TaskItem): boolean {
  const loc = finding.location?.trim();
  if (!loc) {
    return false;
  }
  if (
    loc === task.id ||
    loc === `task:${task.id}` ||
    loc.startsWith(`task:${task.id}:`) ||
    loc.startsWith(`task:${task.id}/`)
  ) {
    return true;
  }
  const changePaths = new Set((task.changes ?? []).map((c) => c.at));
  const scopePaths = new Set(task.scope);
  return changePaths.has(loc) || scopePaths.has(loc);
}

export function placeIdForPart(part: Part): string {
  switch (part.kind) {
    case "decision":
    case "plan":
      return "overview";
    case "task":
    case "change":
    case "proof":
    case "proof_file":
      return `task:${part.task}`;
    case "changed_file":
      return `file:${part.path}`;
    case "choices":
    case "choice":
      return "choices";
    case "out_of_scope":
      return "out_of_scope";
    case "risks":
      return "risks";
    case "findings":
    case "finding":
      return "findings";
    case "shape":
    case "shown":
      return "overview";
    case "qualified_shown":
      return placeIdForPart(part.inner);
  }
}

export function buildDecisionPlaces(decision: DecisionView): DecisionPlace[] {
  const notesByPlace = new Map<string, number>();
  for (const note of decision.notes ?? []) {
    const pid = placeIdForPart(note.part);
    notesByPlace.set(pid, (notesByPlace.get(pid) ?? 0) + 1);
  }

  const places: DecisionPlace[] = [
    {
      id: "overview",
      label: "The change",
      group: "primary",
      noteCount: notesByPlace.get("overview") ?? 0,
    },
  ];

  const plan = decision.plan;
  const findings = decision.findings ?? [];

  if (plan) {
    plan.tasks.forEach((task, idx) => {
      const taskFindings = findings.filter((f) => !f.settled && findingRelatesToTask(f, task));
      const hasMajor = taskFindings.some(
        (f) => f.severity === "major" || f.severity === "blocking",
      );
      const unproven = Boolean(task.unproven) || task.criteria.length === 0;
      const pid = `task:${task.id}`;
      places.push({
        id: pid,
        label: task.id,
        group: "tasks",
        indexNumber: idx + 1,
        caution: hasMajor || unproven,
        noteCount: notesByPlace.get(pid) ?? 0,
      });
    });
  }

  const diffFiles = decision.diff_files ?? {};
  for (const path of Object.keys(diffFiles)) {
    const pid = `file:${path}`;
    places.push({
      id: pid,
      label: path,
      group: "files",
      noteCount: notesByPlace.get(pid) ?? 0,
    });
  }

  if (plan?.choices && plan.choices.length > 0) {
    places.push({
      id: "choices",
      label: "Decided for you",
      group: "says",
      badge: String(plan.choices.length),
      noteCount: notesByPlace.get("choices") ?? 0,
    });
  }
  if (plan?.out_of_scope && plan.out_of_scope.length > 0) {
    places.push({
      id: "out_of_scope",
      label: "Out of scope",
      group: "says",
      badge: String(plan.out_of_scope.length),
      noteCount: notesByPlace.get("out_of_scope") ?? 0,
    });
  }
  if (plan?.risks && plan.risks.length > 0) {
    places.push({
      id: "risks",
      label: "Risks",
      group: "says",
      badge: String(plan.risks.length),
      noteCount: notesByPlace.get("risks") ?? 0,
    });
  }
  if (findings.length > 0) {
    const openMajor = findings.filter(
      (f) => !f.settled && (f.severity === "major" || f.severity === "blocking"),
    ).length;
    places.push({
      id: "findings",
      label: "Findings",
      group: "says",
      caution: openMajor > 0,
      badge: String(findings.length),
      noteCount: notesByPlace.get("findings") ?? 0,
    });
  }
  if (decision.questions && decision.questions.questions.length > 0) {
    places.push({
      id: "questions",
      label: "Questions",
      group: "says",
      badge: String(decision.questions.questions.length),
      noteCount: 0,
    });
  }
  if ((decision.notes ?? []).length > 0) {
    places.push({
      id: "notes",
      label: "Your notes",
      group: "you",
      badge: String(decision.notes?.length ?? 0),
      noteCount: decision.notes?.length ?? 0,
    });
  }

  return places;
}

export function missingRequiredQuestions(
  questions: readonly QuestionItem[],
  answers: Record<string, unknown>,
): QuestionItem[] {
  const missing: QuestionItem[] = [];
  for (const q of questions) {
    if (!q.required) {
      continue;
    }
    const val = answers[q.id];
    const hasAssumes = q.assumes !== undefined && q.assumes !== null && q.assumes.trim().length > 0;
    if (val === undefined || val === null) {
      if (!hasAssumes) {
        missing.push(q);
      }
      continue;
    }
    if (typeof val === "string" && val.trim().length === 0 && !hasAssumes) {
      missing.push(q);
    }
  }
  return missing;
}

export function buildSubmitAnswers(
  questions: readonly QuestionItem[],
  draftAnswers: Record<string, unknown>,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const q of questions) {
    const raw = draftAnswers[q.id];
    if (raw !== undefined && raw !== null && (typeof raw !== "string" || raw.trim().length > 0)) {
      out[q.id] = typeof raw === "string" ? raw.trim() : raw;
    }
  }
  return out;
}

export function notesForPart(
  notes: readonly NoteView[],
  predicate: (part: Part) => boolean,
): NoteView[] {
  return notes.filter((n) => predicate(n.part));
}

/** Estimate only work that has not started, using observed spend on this node in the current plan. */
export function taskBudgetRisk(
  bodies: EventBody[],
  node: string,
  planned: number,
  remaining: number,
) {
  const tasks = new Set<string>();
  const sessions = new Set<string>();
  let spent = 0;
  for (const body of bodies) {
    if (body.kind === "document_accepted" && body.doc_kind === "tasks") {
      tasks.clear();
      sessions.clear();
      spent = 0;
    } else if (body.kind === "task_started" && body.node === node) {
      tasks.add(body.task);
    } else if (body.kind === "session_opened" && body.node === node && tasks.size > 0) {
      sessions.add(body.session);
    } else if (body.kind === "turn_finished" && sessions.has(body.session)) {
      spent += body.usage.weighted_tokens;
    }
  }
  const unstarted = planned - tasks.size;
  if (!tasks.size || unstarted <= 0) return null;
  const estimate = Math.ceil((spent * unstarted) / tasks.size);
  return estimate > remaining ? { unstarted, estimate } : null;
}
