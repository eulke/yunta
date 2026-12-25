import { PickerList, RadioRow, RadioRows } from "../../components/Picker";
import type { Draft } from "./draft";
import { type StartFromPicker as Branches, INCLUDE_UNCOMMITTED } from "./newRun";

/** The branch the run starts from, and whether it takes what no commit has. */
export function StartFromPicker({
  draft,
  branches: { branches, uncommitted },
  onPicked,
}: {
  draft: Draft;
  branches: Branches;
  onPicked: () => void;
}) {
  return (
    <>
      <h3>Start from</h3>
      <PickerList>
        <RadioRows label="Branch">
          {branches.map(({ branch, note, picked }) => (
            <RadioRow
              key={branch}
              label={branch}
              note={note}
              picked={picked}
              onPick={() => {
                draft.act({ kind: "start_from", branch });
                onPicked();
              }}
            />
          ))}
        </RadioRows>
        {uncommitted ? (
          <>
            <hr />
            <label className="picker-check">
              <input
                type="checkbox"
                checked={uncommitted.included}
                onChange={(event) =>
                  draft.act({ kind: "include_uncommitted", on: event.target.checked })
                }
              />
              <b>{INCLUDE_UNCOMMITTED}</b>
              <small>{uncommitted.detail}</small>
            </label>
          </>
        ) : null}
      </PickerList>
    </>
  );
}
