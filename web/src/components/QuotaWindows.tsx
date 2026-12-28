// How much of each window of a plan is used, and when it starts again.

import { formatWhen } from "../lib/format";
import { ALL_OF_IT, levelAt } from "../lib/meterLevel";
import type { MeterLevel, QuotaWindow } from "../protocol/generated";
import { LevelMark, LimitBar } from "./UsageMeter";

const LEVEL_INK: Record<MeterLevel, string> = {
  clear: "text-ink-primary",
  near: "text-tone-warning-fg",
  reached: "text-tone-danger-fg",
};

/** `Resets at 18:00`, `Resets on Friday at 18:00`. `null` when its provider does not say. */
export function resetsAt({ resets_at }: QuotaWindow, now: number): string | null {
  return resets_at == null ? null : `Resets ${formatWhen(resets_at, now)}`;
}

/** The windows of one plan, side by side. A provider names its own, and some name none. */
export function QuotaWindows({
  of: provider,
  windows,
  now,
}: {
  /** Whose plan it is, for who hears each bar. */
  of: string;
  windows: readonly QuotaWindow[];
  now: number;
}) {
  return (
    <ul className="grid grid-cols-[repeat(auto-fill,minmax(min(100%,230px),1fr))] gap-x-6 gap-y-4">
      {windows.map((window) => {
        const level = levelAt(window.used_percent);
        const used = `${window.used_percent}% used`;
        const resets = resetsAt(window, now);
        return (
          <li key={window.id} className="min-w-0 space-y-2 text-label tabular-nums">
            <p className="flex items-center justify-between gap-3">
              <span className="min-w-0 truncate font-medium text-ink-primary">{window.name}</span>
              <span className={`flex shrink-0 items-center gap-1.5 ${LEVEL_INK[level]}`}>
                <LevelMark level={level} />
                {used}
              </span>
            </p>
            <LimitBar
              role="meter"
              aria-label={`${provider}, ${window.name}`}
              aria-valuemin={0}
              aria-valuemax={ALL_OF_IT}
              aria-valuenow={Math.min(window.used_percent, ALL_OF_IT)}
              aria-valuetext={[used, resets].filter(Boolean).join(". ")}
              parts={{ spent: window.used_percent }}
              limit={ALL_OF_IT}
              level={level}
              size="line"
            />
            {resets ? <p className="text-caption text-ink-muted">{resets}</p> : null}
          </li>
        );
      })}
    </ul>
  );
}
