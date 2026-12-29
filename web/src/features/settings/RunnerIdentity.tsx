import { Check, ChevronDown } from "lucide-react";
import { RadioGroup } from "radix-ui";
import { useId, useState } from "react";
import { Picker } from "../../components/Picker";
import { RunnerFace } from "../../components/RunnerFace";
import {
  RUNNER_ICONS,
  RUNNER_PERSONALITY_MAX_CHARS,
  type RunnerIcon,
} from "../../protocol/generated";
import { FROM_OTHER_LAYERS, type RunnerRow, type RunnersAction } from "../models/runnerSettings";

function label(icon: RunnerIcon | null) {
  return icon ? icon.charAt(0).toUpperCase() + icon.slice(1) : "Default";
}

type Draft = { icon: RunnerIcon | null; personality: string };

export function RunnerIdentity({
  row: { runner, name, inherited, icon, personality },
  canEdit,
  act,
}: {
  row: RunnerRow;
  canEdit: boolean;
  act: (action: RunnersAction) => void;
}) {
  const id = useId();
  const [draft, setDraft] = useState<Draft | null>(null);
  const who = name || "new runner";
  const title = `Identity for ${who}`;
  const current = { icon, personality: personality ?? "" };
  const editing = draft ?? current;
  const chars = Array.from(editing.personality.trim());
  const over = chars.length - RUNNER_PERSONALITY_MAX_CHARS;
  const problem =
    over > 0
      ? `Remove ${over} character${over === 1 ? "" : "s"} to fit the limit.`
      : chars.some((c) => /\p{Cc}/u.test(c) && !"\n\r\t".includes(c))
        ? "Remove control characters from the personality."
        : null;
  const choose = (icon: RunnerIcon | null) => setDraft({ ...editing, icon });
  const finish = () => {
    if (!draft || problem) return;
    act({ kind: "set_identity", runner, ...draft });
    setDraft(null);
  };
  return (
    <Picker
      label={title}
      open={draft !== null}
      onOpenChange={(open) => (open ? setDraft(current) : finish())}
      onEscape={() => {
        setDraft(null);
        return true;
      }}
      startAt={`${id}-${icon ?? RUNNER_ICONS[0]}`}
      trigger={
        <button
          type="button"
          disabled={!canEdit}
          className="runner-identity-trigger"
          title={canEdit ? "Edit icon and personality" : label(icon)}
          aria-label={canEdit ? `Edit identity for ${who}` : who}
          aria-describedby={`${id}-current`}
        >
          <RunnerFace icon={editing.icon} size={25} />
          {runner.kind === "named" ? (
            <span>
              <b>{name}</b>
              {inherited ? <small>{FROM_OTHER_LAYERS}</small> : null}
            </span>
          ) : null}
          {canEdit ? <ChevronDown aria-hidden /> : null}
          <span id={`${id}-current`} className="sr-only">
            {label(icon)} icon.{personality ? " Custom personality." : ""}
            {inherited ? ` ${FROM_OTHER_LAYERS}` : ""}
          </span>
        </button>
      }
    >
      <div className="runner-identity-head">
        <strong>{title}</strong>
        <button type="button" onClick={() => setDraft(null)}>
          Cancel
        </button>
        <button type="button" onClick={finish} disabled={!!problem}>
          Done
        </button>
      </div>
      <div className="runner-identity-body">
        <div className="runner-identity-label">
          <span>
            Icon <span>{label(editing.icon)}</span>
          </span>
          {editing.icon ? (
            <button type="button" onClick={() => choose(null)}>
              Use default
            </button>
          ) : null}
        </div>
        <RadioGroup.Root
          aria-label="Icon"
          className="runner-icons"
          value={editing.icon ?? ""}
          onValueChange={(value) => choose(RUNNER_ICONS.find((key) => key === value) ?? null)}
        >
          {RUNNER_ICONS.map((key) => (
            <RadioGroup.Item
              id={`${id}-${key}`}
              key={key}
              value={key}
              aria-label={label(key)}
              title={label(key)}
            >
              <RunnerFace icon={key} size={25} />
              <RadioGroup.Indicator>
                <Check aria-hidden />
              </RadioGroup.Indicator>
            </RadioGroup.Item>
          ))}
        </RadioGroup.Root>
        <div className="runner-identity-label">
          <label htmlFor={`${id}-instructions`}>Personality</label>
          <span id={`${id}-limit`}>
            {chars.length} / {RUNNER_PERSONALITY_MAX_CHARS}
          </span>
        </div>
        <textarea
          id={`${id}-instructions`}
          aria-invalid={!!problem}
          aria-describedby={`${id}-limit ${id}-help`}
          rows={3}
          placeholder="Explain trade-offs and ask for evidence before suggesting changes."
          value={editing.personality}
          onChange={(event) => setDraft({ ...editing, personality: event.target.value })}
        />
        {problem ? <p role="alert">{problem}</p> : null}
        <p id={`${id}-help`}>
          Guides this runner on each new task. Sent to the provider and saved in the run record.
          Keep secrets out.
        </p>
      </div>
    </Picker>
  );
}
