import { ChevronDown } from "lucide-react";
import { type ReactNode, useEffect, useMemo, useSyncExternalStore } from "react";
import { Picker } from "../../components/Picker";
import { Button } from "../../components/ui";
import { useNow } from "../../lib/useNow";
import type { ModelPick, StoppedSessionView } from "../../protocol/generated";
import { useProviders } from "../../protocol/queries";
import { Connected } from "./connected";
import { ModelList, ModelsFooter } from "./ModelList";
import { modelWords, spokenModel } from "./model";
import { CHOOSE_A_MODEL } from "./modelPicker";
import { NextModel } from "./nextModel";
import { ProviderMark } from "./ProviderMark";

/** The model a person sends a stopped session on with. */
export interface NextPick {
  /** `null` when no version is known: the session goes on with what it has. */
  readonly pick: ModelPick | null;
  /** `GPT 6.2 Sol · Medium`. */
  readonly words: string;
}

/**
 * The way on from a session that stopped: `children`, which leave its model as it is, and an exact
 * model to continue with. It is only for a person who may answer.
 */
export function ContinueWith({
  stoppedOn,
  disabled = false,
  busy = false,
  verb = "Continue",
  onContinue,
  children,
}: {
  stoppedOn: StoppedSessionView;
  disabled?: boolean;
  busy?: boolean;
  /** `Continue…` where a confirmation follows. */
  verb?: "Continue" | "Continue…";
  onContinue: (next: NextPick) => void;
  children?: ReactNode;
}) {
  const next = useNextModel(stoppedOn);
  const choice = next.model.goesOnWith();
  return (
    <div className="flex flex-wrap items-center gap-2">
      {children}
      <span className="ml-auto flex min-w-0 max-w-full flex-wrap items-center justify-end gap-2">
        <NextModelPill next={next} disabled={disabled} />
        <Button
          variant="primary"
          disabled={disabled || busy || choice === null}
          onClick={() => {
            next.change((model) => model.close());
            if (choice) onContinue({ pick: next.model.pick(), words: modelWords(choice) });
          }}
        >
          {verb}
        </Button>
      </span>
    </div>
  );
}

/** The state of the way on from `stoppedOn`: a new one when the run stops on another session. */
function useNextModel(stoppedOn: StoppedSessionView): Connected<NextModel> {
  const session = JSON.stringify(stoppedOn);
  const next = useMemo(() => new Connected(new NextModel(JSON.parse(session))), [session]);
  useSyncExternalStore(next.subscribe, next.version);
  const { data: providers } = useProviders();
  useEffect(() => next.ask((model) => model.shown()), [next]);
  useEffect(() => {
    if (providers) next.change((model) => model.providersRead(providers));
  }, [next, providers]);
  return next;
}

function NextModelPill({ next, disabled }: { next: Connected<NextModel>; disabled: boolean }) {
  const now = useNow();
  const { model } = next;
  const choice = model.goesOnWith();
  const view = model.view(now);
  const provider = choice && model.providerName(choice);
  const spoken = choice && provider ? spokenModel(choice, provider) : null;
  return (
    <Picker
      label="Model"
      sheetTitle="Model"
      open={view !== null}
      onOpenChange={(open) => {
        if (open) next.ask((each) => each.open());
        else next.change((each) => each.close());
      }}
      trigger={
        <button
          type="button"
          className="pill"
          data-pill="open"
          disabled={disabled}
          aria-label={spoken ? `Continue with ${spoken}` : CHOOSE_A_MODEL}
        >
          {choice ? <ProviderMark cli={choice.cli} /> : null}
          <span>{choice ? modelWords(choice) : CHOOSE_A_MODEL}</span>
          <ChevronDown aria-hidden />
        </button>
      }
    >
      {view ? (
        <>
          <ModelList
            view={view}
            onAct={(action) => next.ask((each) => each.act(action))}
            onDone={() => next.change((each) => each.close())}
          />
          <ModelsFooter
            footer={view.footer}
            onLook={() => next.ask((each) => each.act({ kind: "look_for_new" }))}
          />
        </>
      ) : null}
    </Picker>
  );
}
