import { useMemo, useSyncExternalStore } from "react";

export interface ReviewAnchor {
  place: string;
  lines: string;
  part: string;
  revision: number;
  selection?: { start: number; end: number; direction: "backward" | "forward" | "none" };
}

export interface DecisionDraftState {
  anchor?: ReviewAnchor | undefined;
  noteDrafts: Record<string, string>;
  questionAnswers: Record<string, unknown>;
  answerText: string;
  openedPlaces: string[];
}

const EMPTY_DRAFT: DecisionDraftState = {
  noteDrafts: {},
  questionAnswers: {},
  answerText: "",
  openedPlaces: [],
};

const STORAGE_PREFIX = "yunta.decision.draft.";

class DecisionDraftStore {
  private readonly cache = new Map<string, DecisionDraftState>();
  private readonly listeners = new Set<() => void>();

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  private emit(): void {
    for (const listener of this.listeners) {
      listener();
    }
  }

  get(key: string): DecisionDraftState {
    const existing = this.cache.get(key);
    if (existing) {
      return existing;
    }
    try {
      const raw = window.sessionStorage.getItem(`${STORAGE_PREFIX}${key}`);
      if (raw) {
        const parsed = JSON.parse(raw) as Partial<DecisionDraftState>;
        const hydrated: DecisionDraftState = {
          anchor:
            parsed.anchor &&
            typeof parsed.anchor.place === "string" &&
            typeof parsed.anchor.lines === "string" &&
            typeof parsed.anchor.part === "string" &&
            Number.isSafeInteger(parsed.anchor.revision)
              ? parsed.anchor
              : undefined,
          noteDrafts: parsed.noteDrafts ?? {},
          questionAnswers: parsed.questionAnswers ?? {},
          answerText: typeof parsed.answerText === "string" ? parsed.answerText : "",
          openedPlaces: Array.isArray(parsed.openedPlaces) ? parsed.openedPlaces : [],
        };
        this.cache.set(key, hydrated);
        return hydrated;
      }
    } catch {
      // sessionStorage unavailable or malformed.
    }
    return EMPTY_DRAFT;
  }

  private write(key: string, next: DecisionDraftState): void {
    this.cache.set(key, next);
    try {
      window.sessionStorage.setItem(`${STORAGE_PREFIX}${key}`, JSON.stringify(next));
    } catch {
      // Ignore storage failures.
    }
    this.emit();
  }

  setNoteDraft(key: string, composerKey: string, text: string, anchor?: ReviewAnchor): void {
    const cur = this.get(key);
    const nextNotes = { ...cur.noteDrafts };
    if (text.length === 0) {
      delete nextNotes[composerKey];
    } else {
      nextNotes[composerKey] = text;
    }
    const previous = cur.anchor;
    const nextAnchor =
      text.length === 0
        ? previous?.part === composerKey
          ? undefined
          : previous
        : anchor && previous?.part === composerKey && previous.lines === anchor.lines
          ? { ...anchor, revision: previous.revision }
          : (anchor ?? previous);
    this.write(key, { ...cur, noteDrafts: nextNotes, anchor: nextAnchor });
  }

  rememberSelection(key: string, selection: NonNullable<ReviewAnchor["selection"]>) {
    const cur = this.get(key);
    if (!cur.anchor) return;
    const prior = cur.anchor.selection;
    if (
      prior?.start === selection.start &&
      prior.end === selection.end &&
      prior.direction === selection.direction
    )
      return;
    this.write(key, { ...cur, anchor: { ...cur.anchor, selection } });
  }

  setQuestionAnswer(key: string, questionId: string, value: unknown): void {
    const cur = this.get(key);
    const nextAnswers = { ...cur.questionAnswers };
    if (value === undefined) {
      delete nextAnswers[questionId];
    } else {
      nextAnswers[questionId] = value;
    }
    this.write(key, { ...cur, questionAnswers: nextAnswers });
  }

  setAnswerText(key: string, text: string): void {
    const cur = this.get(key);
    if (cur.answerText === text) {
      return;
    }
    this.write(key, { ...cur, answerText: text });
  }

  markPlaceOpened(key: string, placeId: string): void {
    const cur = this.get(key);
    if (cur.openedPlaces.includes(placeId)) {
      return;
    }
    this.write(key, {
      ...cur,
      openedPlaces: [...cur.openedPlaces, placeId],
    });
  }

  resolve(key: string): void {
    const { anchor, noteDrafts } = this.get(key);
    if (Object.keys(noteDrafts).length === 0) {
      this.clear(key);
      return;
    }
    this.write(key, { ...EMPTY_DRAFT, anchor, noteDrafts });
  }

  clear(key: string): void {
    this.cache.delete(key);
    try {
      window.sessionStorage.removeItem(`${STORAGE_PREFIX}${key}`);
    } catch {
      // Ignore.
    }
    this.emit();
  }
}

export const decisionDraftStore = new DecisionDraftStore();

export function makeDecisionDraftKey(
  actorId: string | undefined,
  runId: string,
  decisionId: string,
): string {
  return `${actorId ?? "local"}:${runId}:${decisionId}`;
}

export function useDecisionDraft(actorId: string | undefined, runId: string, decisionId: string) {
  const key = makeDecisionDraftKey(actorId, runId, decisionId);
  const state = useSyncExternalStore(
    decisionDraftStore.subscribe,
    () => decisionDraftStore.get(key),
    () => EMPTY_DRAFT,
  );
  const actions = useMemo(
    () => ({
      setNoteDraft: (composerKey: string, text: string, anchor?: ReviewAnchor) =>
        decisionDraftStore.setNoteDraft(key, composerKey, text, anchor),
      rememberSelection: (selection: NonNullable<ReviewAnchor["selection"]>) =>
        decisionDraftStore.rememberSelection(key, selection),
      setQuestionAnswer: (questionId: string, value: unknown) =>
        decisionDraftStore.setQuestionAnswer(key, questionId, value),
      setAnswerText: (text: string) => decisionDraftStore.setAnswerText(key, text),
      markPlaceOpened: (placeId: string) => decisionDraftStore.markPlaceOpened(key, placeId),
      resolve: () => decisionDraftStore.resolve(key),
    }),
    [key],
  );
  return {
    key,
    state,
    ...actions,
  };
}
