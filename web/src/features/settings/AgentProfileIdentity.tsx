import { Check, ChevronDown } from "lucide-react";
import { RadioGroup } from "radix-ui";
import { useId, useState } from "react";
import { AgentFace } from "../../components/AgentFace";
import { Picker } from "../../components/Picker";
import {
  AGENT_PROFILE_ICONS,
  AGENT_PROFILE_PERSONALITY_MAX_CHARS,
  type AgentProfileIcon,
} from "../../protocol/generated";
import {
  type AgentProfileRow,
  type AgentProfilesAction,
  FROM_OTHER_LAYERS,
} from "../models/agentProfileSettings";

function label(icon: AgentProfileIcon | null) {
  return icon ? icon.charAt(0).toUpperCase() + icon.slice(1) : "Default";
}

type Draft = { icon: AgentProfileIcon | null; personality: string };

export function AgentProfileIdentity({
  row: { profile, name, inherited, icon, personality },
  canEdit,
  act,
}: {
  row: AgentProfileRow;
  canEdit: boolean;
  act: (action: AgentProfilesAction) => void;
}) {
  const id = useId();
  const [draft, setDraft] = useState<Draft | null>(null);
  const who = name || "new profile";
  const title = `Identity for ${who}`;
  const current = { icon, personality: personality ?? "" };
  const editing = draft ?? current;
  const chars = Array.from(editing.personality.trim());
  const over = chars.length - AGENT_PROFILE_PERSONALITY_MAX_CHARS;
  const problem =
    over > 0
      ? `Remove ${over} character${over === 1 ? "" : "s"} to fit the limit.`
      : chars.some((c) => /\p{Cc}/u.test(c) && !"\n\r\t".includes(c))
        ? "Remove control characters from the personality."
        : null;
  const choose = (icon: AgentProfileIcon | null) => setDraft({ ...editing, icon });
  const finish = () => {
    if (!draft || problem) return;
    act({ kind: "set_identity", profile, ...draft });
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
      startAt={`${id}-${icon ?? AGENT_PROFILE_ICONS[0]}`}
      trigger={
        <button
          type="button"
          disabled={!canEdit}
          className="profile-identity-trigger"
          title={canEdit ? "Edit icon and personality" : label(icon)}
          aria-label={canEdit ? `Edit identity for ${who}` : who}
          aria-describedby={`${id}-current`}
        >
          <AgentFace icon={editing.icon} size={25} />
          {profile.kind === "named" ? (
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
      <div className="profile-identity-head">
        <strong>{title}</strong>
        <button type="button" onClick={() => setDraft(null)}>
          Cancel
        </button>
        <button type="button" onClick={finish} disabled={!!problem}>
          Done
        </button>
      </div>
      <div className="profile-identity-body">
        <div className="profile-identity-label">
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
          className="profile-icons"
          value={editing.icon ?? ""}
          onValueChange={(value) =>
            choose(AGENT_PROFILE_ICONS.find((key) => key === value) ?? null)
          }
        >
          {AGENT_PROFILE_ICONS.map((key) => (
            <RadioGroup.Item
              id={`${id}-${key}`}
              key={key}
              value={key}
              aria-label={label(key)}
              title={label(key)}
            >
              <AgentFace icon={key} size={25} />
              <RadioGroup.Indicator>
                <Check aria-hidden />
              </RadioGroup.Indicator>
            </RadioGroup.Item>
          ))}
        </RadioGroup.Root>
        <div className="profile-identity-label">
          <label htmlFor={`${id}-instructions`}>Personality</label>
          <span id={`${id}-limit`}>
            {chars.length} / {AGENT_PROFILE_PERSONALITY_MAX_CHARS}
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
          Guides the agent on each new task. Sent to the provider and saved in the run record. Keep
          secrets out.
        </p>
      </div>
    </Picker>
  );
}
