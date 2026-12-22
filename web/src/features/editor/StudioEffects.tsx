import { useMemo, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { Button } from "../../components/ui";
import { computeLineDiff } from "../settings/yamlDiff";

export function StudioChanges({
  baseline,
  source,
  readOnly,
  pending,
  discard,
  showSource,
}: {
  baseline: string;
  source: string;
  readOnly: boolean;
  pending: string | null;
  discard: () => void;
  showSource: (line: number) => void;
}) {
  const [confirm, setConfirm] = useState(false);
  const diff = useMemo(() => computeLineDiff(baseline, source), [baseline, source]);
  const changed = diff.flatMap((line, i) => (line.kind === "context" ? [] : [i]));
  const added = diff.filter((line) => line.kind === "added").length;
  const visible = new Set(changed.flatMap((i) => [i - 2, i - 1, i, i + 1, i + 2]));
  if (!changed.length)
    return (
      <p className="p-4 text-ink-muted">
        {pending
          ? "Apply the pending field to review its YAML."
          : "No changes since the workflow opened or last saved."}
      </p>
    );
  return (
    <section aria-label="Changes since save" className="studio-changes">
      <div className="flex justify-between gap-2">
        <h2>Changes to YAML</h2>
        <span>
          +{added} −{changed.length - added}
        </span>
      </div>
      <div className="flex justify-between gap-2">
        <Button
          size="sm"
          onClick={() =>
            showSource(
              diff.find((line) => line.kind === "added")?.newLine ??
                diff.find((line) => line.kind === "removed")?.oldLine ??
                1,
            )
          }
        >
          Open YAML
        </Button>
        {!readOnly && (
          <Button
            size="sm"
            className="text-tone-danger-fg"
            disabled={!!pending}
            onClick={() => setConfirm(true)}
          >
            Discard changes
          </Button>
        )}
      </div>
      <div className="studio-diff">
        {diff.map(
          (row, i) =>
            visible.has(i) && (
              <div key={`${row.oldLine}:${row.newLine}`}>
                {i > 0 && !visible.has(i - 1) && <span>···</span>}
                <pre data-change={row.kind}>
                  {row.kind === "added" ? "+" : row.kind === "removed" ? "−" : " "}
                  {row.newLine ?? row.oldLine} {row.text}
                </pre>
              </div>
            ),
        )}
      </div>
      <ConfirmModal
        open={confirm}
        onOpenChange={setConfirm}
        title="Discard these changes?"
        description="Restore the source from the last load or save in this tab. Undo brings your edits back."
        confirmLabel="Discard changes"
        confirmTone="danger"
        revisionKey={JSON.stringify([baseline, source])}
        disabled={!!pending || readOnly}
        onConfirm={() => {
          discard();
          setConfirm(false);
        }}
      />
    </section>
  );
}
