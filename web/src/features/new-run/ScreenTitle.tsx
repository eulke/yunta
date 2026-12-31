import { ChevronDown } from "lucide-react";
import type { ComponentProps } from "react";
import { Picker } from "../../components/Picker";
import type { ProjectChoices } from "../../components/projectChoices";
import type { Draft } from "./draft";
import type { OpenPicker } from "./openPicker";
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
  return (
    <header className="screen-title">
      <h1>
        <span>
          {lead}
          {projects ? (
            <ProjectInTitle
              projects={projects}
              disabled={model.isStarting()}
              onOpen={() => onPicker(null)}
            />
          ) : project ? (
            <>
              {" in "}
              <b>{project}</b>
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
                open={picker?.name === "start_from" && !model.isStarting()}
                onOpenChange={(open) => onPicker(open ? { name: "start_from" } : null)}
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

export function ProjectInTitle({
  projects,
  disabled,
  onOpen,
}: {
  projects: ProjectChoices;
  disabled?: boolean;
  onOpen?: () => void;
}) {
  const hasProject = projects.status === "ready";
  return (
    <>
      {hasProject ? " in " : " "}
      <TitleButton
        aria-haspopup="dialog"
        data-empty={!hasProject}
        aria-expanded={projects.pickerOpen}
        disabled={disabled}
        title={`Switch project, ${projects.label}`}
        onClick={(event) => {
          onOpen?.();
          projects.openPicker(event);
        }}
      >
        {projects.label}
      </TitleButton>
    </>
  );
}

function TitleButton({ children, ...rest }: ComponentProps<"button">) {
  return (
    <button type="button" {...rest}>
      <span>{children}</span>
      <ChevronDown aria-hidden />
    </button>
  );
}
