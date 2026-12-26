import type { RunThread, RunView } from "../../../protocol/generated";
import { RECORD_SECTIONS, type RecordSection } from "../evidence/evidence";
import { SENTENCES } from "../recordWords";
import { useRunScreen } from "../runScreen";
import { useWindow } from "../useLiveRun";
import { Details } from "./Details";
import { Events } from "./Events";
import { ReceiptSection } from "./Receipt";
import { Steps } from "./Steps";
import { Usage } from "./Usage";

const LABELS: Record<RecordSection, string> = {
  events: "Events",
  receipt: "Receipt",
  usage: "Usage",
  steps: "Steps",
  details: "Details",
};

/** What the run wrote down: the thread is one reading of it, and this is all of it. */
export function RecordEvidence({ section }: { section: RecordSection }) {
  const { live, open } = useRunScreen();
  const { run, thread } = useWindow(live);
  return (
    <>
      <p>{SENTENCES.record}</p>
      <nav className="run-tabs" aria-label="Sections of the record">
        {RECORD_SECTIONS.map((one) => (
          <button
            key={one}
            type="button"
            aria-current={one === section ? "true" : undefined}
            onClick={() => open({ kind: "record", section: one })}
          >
            {LABELS[one]}
          </button>
        ))}
      </nav>
      {run ? <Section section={section} run={run} thread={thread} /> : null}
    </>
  );
}

function Section({
  section,
  run,
  thread,
}: {
  section: RecordSection;
  run: RunView;
  thread: RunThread | null;
}) {
  switch (section) {
    case "events":
      return <Events run={run} />;
    case "receipt":
      return <ReceiptSection run={run} />;
    case "usage":
      return <Usage run={run} />;
    case "steps":
      return <Steps run={run} thread={thread} />;
    case "details":
      return <Details run={run} />;
  }
}
