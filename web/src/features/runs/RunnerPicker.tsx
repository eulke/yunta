import { useState } from "react";
import { RunnerField } from "../../components/RunnerField";
import { Button, ModalDialog } from "../../components/ui";
import { useProviders } from "../../protocol/queries";

/** Asks which runner goes on with a stopped run. What follows from it is confirmed in the box. */
export function RunnerPicker({
  onPick,
  onClose,
}: {
  onPick: (runner: string) => void;
  onClose: () => void;
}) {
  const first = useProviders().data?.[0]?.id ?? "";
  const [typed, setTyped] = useState<string>();
  const runner = typed ?? first;
  const picked = runner.trim();
  return (
    <ModalDialog
      open
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
      title="Switch runner"
      footer={
        <>
          <Button variant="secondary" onClick={onClose}>
            Cancel
          </Button>
          <Button variant="primary" aria-disabled={!picked} onClick={() => onPick(picked)}>
            Continue
          </Button>
        </>
      }
    >
      <RunnerField value={runner} onChange={setTyped} />
    </ModalDialog>
  );
}
