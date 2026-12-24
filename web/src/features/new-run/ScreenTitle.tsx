import { ChevronDown } from "lucide-react";
import type { ComponentProps } from "react";
import { Picker, PickerList, RadioRow, RadioRows } from "../../components/Picker";
import type { ProjectChoices } from "../../components/projectChoices";
import type { Draft } from "./draft";
import { projectLabel, projectsToPick } from "./newRun";
import type { OpenPicker, PickerName } from "./openPicker";
import { StartFromPicker } from "./StartFromPicker";

/** The screen's title, whose project and branch open what they can change to. */
export function ScreenTitle({
  draft,
  projects,
  picker,
  onPicker,
}: {
  draft: Draft;
  /** `null` where the project cannot change. */
  projects: ProjectChoices | null;
  picker: OpenPicker | null;
  onPicker: (picker: OpenPicker | null) => void;
}) {
  const { model } = draft;
  const { lead, project, from, fromChanged, note } = model.title();
  const branches = model.startFromPicker();
  const offered = projects ? projectsToPick(projects.offered, projects.selected) : [];
  const opens = (name: PickerName) => ({
    open: picker?.name === name && !model.isStarting(),
    onOpenChange: (open: boolean) => onPicker(open ? { name } : null),
  });
  return (
    <header className="screen-title">
      <h1>
        <span>
          {lead}
          {project ? (
            <>
              {" in "}
              {projects && offered.length > 1 ? (
                <Picker
                  label="Project"
                  trigger={<TitleButton>{project}</TitleButton>}
                  {...opens("project")}
                >
                  <h3>Project</h3>
                  <PickerList>
                    <RadioRows label="Project">
                      {offered.map(({ name, path }) => (
                        <RadioRow
                          key={name}
                          label={projectLabel(name, path)}
                          picked={name === projects.selected}
                          onPick={() => {
                            onPicker(null);
                            projects.select(name);
                          }}
                        />
                      ))}
                    </RadioRows>
                  </PickerList>
                </Picker>
              ) : (
                <b>{project}</b>
              )}
            </>
          ) : null}
        </span>{" "}
        {from ? (
          <span>
            {"from "}
            {branches ? (
              <Picker
                label="Start from"
                trigger={<TitleButton data-changed={fromChanged}>{from}</TitleButton>}
                {...opens("start_from")}
              >
                <StartFromPicker
                  draft={draft}
                  branches={branches}
                  onPicked={() => onPicker(null)}
                />
              </Picker>
            ) : (
              <b>{from}</b>
            )}
          </span>
        ) : null}
      </h1>
      {note ? <p>{note}</p> : null}
    </header>
  );
}

function TitleButton({ children, ...rest }: ComponentProps<"button">) {
  return (
    <button type="button" {...rest}>
      {children}
      <ChevronDown aria-hidden />
    </button>
  );
}
