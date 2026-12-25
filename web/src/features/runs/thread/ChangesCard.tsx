import { FileDiff } from "lucide-react";
import type { ChangedFile, ThreadEntryBody } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import { changesSay } from "../runWindow";

/** What the run changed, one row per file. */
export function ChangesCard({
  changes: { files },
}: {
  changes: Extract<ThreadEntryBody, { kind: "changes" }>;
}) {
  return (
    <section className="run-card" aria-label="Changes">
      <header>
        <h2>Changes</h2>
        <span className="run-counts">
          <Tinted words={changesSay(files)} />
        </span>
      </header>
      {files.map((file) => (
        <FileRow key={file.path} file={file} />
      ))}
    </section>
  );
}

/** Words with what was added and what was removed in the colours a file has them. */
function Tinted({ words }: { words: string }) {
  return words.split(/([+−]\d+)/).map((piece) => {
    const added = piece.startsWith("+");
    if (!added && !piece.startsWith("−")) return piece;
    return (
      <span key={piece} className={added ? "run-added" : "run-removed"}>
        {piece}
      </span>
    );
  });
}

function FileRow({ file }: { file: ChangedFile }) {
  const { open } = useRunScreen();
  return (
    <button
      type="button"
      className="run-row"
      onClick={() => open({ kind: "file", path: file.path })}
    >
      <FileDiff aria-hidden />
      <strong>
        <code>{file.path}</code>
      </strong>
      <em>
        <Counts file={file} />
      </em>
      {file.previous_path ? (
        <small>
          moved from <code>{file.previous_path}</code>
        </small>
      ) : null}
    </button>
  );
}

export function Counts({
  file: { added, removed },
}: {
  file: Pick<ChangedFile, "added" | "removed">;
}) {
  return (
    <span className="run-counts">
      <span className="run-added">+{added}</span> <span className="run-removed">−{removed}</span>
    </span>
  );
}
