import { memo, useMemo } from "react";
import { rowsOfChange } from "../../../lib/diff";
import type { FileChange } from "../../../protocol/generated";
import { useRunChanges } from "../../../protocol/queries";
import { useRunScreen } from "../runScreen";
import { Counts } from "../thread/ChangesCard";
import { useOfWindow } from "../useLiveRun";
import type { Chosen } from "./evidence";
import { QuotableCode } from "./QuotableCode";
import { Reading } from "./Reading";

/** What the run changed in one file. */
export const FileEvidence = memo(function FileEvidence({
  path,
  chosen,
}: {
  path: string;
  chosen: Chosen | null;
}) {
  const { live } = useRunScreen();
  const head = useOfWindow(live, ({ run }) => run?.head_commit ?? "");
  const query = useRunChanges(live.model.id, path, head);
  return (
    <Reading query={query} what="the change">
      {({ files, unavailable }) => {
        const file = files.find((one) => one.path === path);
        if (unavailable) return <p className="run-quiet">{unavailable}</p>;
        if (!file) return <p className="run-quiet">This run does not change the file.</p>;
        return <Change file={file} chosen={chosen} />;
      }}
    </Reading>
  );
});

function Change({ file, chosen }: { file: FileChange; chosen: Chosen | null }) {
  const { path, previous_path: before, lines, cut } = file;
  const rows = useMemo(() => rowsOfChange(lines), [lines]);
  return (
    <>
      <p>
        <Counts file={file} />
        {before ? (
          <>
            {" "}
            · moved from <code>{before}</code>
          </>
        ) : null}
      </p>
      {rows.length > 0 ? (
        <p>Choose a line to quote it or to ask about it.</p>
      ) : (
        <p className="run-quiet">
          It has no lines to show: only its name, its mode or its bytes changed.
        </p>
      )}
      <QuotableCode
        path={path}
        rows={rows}
        folds="unchanged"
        isChange
        part={{ kind: "changed_file", path }}
        document={null}
        block=""
        chosen={chosen}
      />
      {cut > 0 ? (
        <p className="run-quiet">
          {cut.toLocaleString()} more lines are left out. Read the whole file in the run’s branch.
        </p>
      ) : null}
    </>
  );
}
