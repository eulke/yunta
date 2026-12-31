import type { ReactNode } from "react";

/** The selected tab names the group. A search can show several groups at once. */
export function SettingsGroupHeading({
  id,
  title,
  intro,
  children,
}: {
  id: string;
  title: string;
  intro: ReactNode;
  children: ReactNode;
}) {
  return (
    <div className="flex flex-wrap items-center justify-between gap-x-5 gap-y-2">
      <div className="min-w-0 flex-1 basis-80">
        <h3
          tabIndex={-1}
          data-group-title={id}
          className="mb-1 text-body font-semibold text-ink-primary group-data-[single]/settings:sr-only focus:not-sr-only"
        >
          {title}
        </h3>
        <p className="max-w-prose text-pretty text-label text-ink-muted">{intro}</p>
      </div>
      {children}
    </div>
  );
}
