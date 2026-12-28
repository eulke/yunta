import { memo } from "react";
import type { FileChange } from "../../../protocol/generated";
import { useRunChanges } from "../../../protocol/queries";
import { cutSays, SENTENCES } from "../evidenceWords";
import { useRunScreen } from "../runScreen";
import { Counts } from "../thread/ChangesCard";
import { useOfWindow } from "../useLiveRun";
import type { Chosen } from "./evidence";
import { NotesOn } from "./PlaceActs";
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
        if (!file) return <p className="run-quiet">{SENTENCES.no_change}</p>;
        return <Change file={file} chosen={chosen} />;
      }}
    </Reading>
  );
});

function Change({ file, chosen }: { file: FileChange; chosen: Chosen | null }) {
  const { path, previous_path: before, lines, cut } = file;
  const part = { kind: "changed_file", path } as const;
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
      {lines.length > 0 ? (
        <p>Choose a line to quote it or to ask about it.</p>
      ) : (
        <p className="run-quiet">{SENTENCES.no_lines}</p>
      )}
      <QuotableCode
        path={path}
        code={{ kind: "change", lines }}
        part={part}
        document={null}
        block=""
        chosen={chosen}
      />
      <NotesOn part={part} document={null} />
      {cut > 0 ? <p className="run-quiet">{cutSays(cut)}</p> : null}
    </>
  );
}
