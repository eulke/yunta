import { Check, Search } from "lucide-react";
import { type KeyboardEvent, useEffect, useRef, useState } from "react";
import { PickerList } from "../../components/Picker";
import { type NewRun, NO_WORKFLOW_MATCHES } from "./newRun";

/** The workflows on offer, searched by what a person types. */
export function WorkflowPicker({
  model,
  onPick,
}: {
  model: NewRun;
  onPick: (workflow: string) => void;
}) {
  const [search, setSearch] = useState("");
  const [walked, setWalked] = useState<number | null>(null);
  const active = useRef<HTMLButtonElement>(null);
  const groups = model.workflowPicker(search);
  const rows = groups.flatMap((group) => group.rows);
  const onScreen = rows.findIndex((row) => row.picked);
  const at = walked ?? (search ? 0 : Math.max(0, onScreen));
  // biome-ignore lint/correctness/useExhaustiveDependencies: another row is the active one
  useEffect(() => {
    active.current?.scrollIntoView?.({ block: "nearest" });
  }, [at]);

  const walk = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.nativeEvent.isComposing) return;
    const step = { ArrowDown: 1, ArrowUp: -1 }[event.key];
    if (step && rows.length > 0) {
      event.preventDefault();
      setWalked((at + step + rows.length) % rows.length);
    } else if (event.key === "Enter" && !event.metaKey && !event.ctrlKey) {
      event.preventDefault();
      const row = rows[at];
      if (row) onPick(row.name);
    }
  };
  return (
    <>
      <div className="picker-search">
        <Search aria-hidden />
        <input
          role="combobox"
          aria-expanded
          aria-autocomplete="list"
          aria-controls="workflow-rows"
          aria-activedescendant={rows.length > 0 ? `workflow-row-${at}` : undefined}
          aria-label="Find a workflow"
          placeholder="Find a workflow"
          autoComplete="off"
          spellCheck={false}
          value={search}
          onChange={(event) => {
            setSearch(event.target.value);
            setWalked(null);
          }}
          onKeyDown={walk}
        />
      </div>
      <PickerList id="workflow-rows" role="listbox" aria-label="Workflows">
        {groups.map((group) => (
          // biome-ignore lint/a11y/useSemanticElements: a listbox groups its options by role
          <div role="group" key={group.heading} aria-label={group.heading}>
            <p aria-hidden className="picker-heading">
              {group.heading}
            </p>
            {group.rows.map((row) => {
              const index = rows.indexOf(row);
              return (
                <button
                  type="button"
                  tabIndex={-1}
                  role="option"
                  id={`workflow-row-${index}`}
                  key={row.name}
                  ref={index === at ? active : null}
                  aria-selected={row.picked}
                  data-active={index === at}
                  className="picker-row"
                  onClick={() => onPick(row.name)}
                >
                  <b>{row.name}</b> <small>{row.shape}</small>{" "}
                  {row.picked ? <Check aria-hidden /> : null}
                  <em>{row.description}</em>
                </button>
              );
            })}
          </div>
        ))}
        {groups.length === 0 ? <p className="picker-empty">{NO_WORKFLOW_MATCHES}</p> : null}
      </PickerList>
    </>
  );
}
