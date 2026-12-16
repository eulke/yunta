import { type ReactNode, useEffect, useRef, useState } from "react";
import { CONFIRM_ARM_DELAY_MS } from "../lib/ui-helpers";
import { Button, ModalDialog } from "./ui";

/**
 * Reusable 2-step confirmation dialog enforcing a >= 400 ms arm lock and
 * optional revision invalidation so destructive or signed actions cannot be
 * triggered accidentally or against stale state.
 */
export function ConfirmModal({
  open,
  onOpenChange,
  title,
  description,
  confirmLabel,
  confirmTone = "primary",
  busy = false,
  disabled = false,
  revisionKey,
  armKey,
  onConfirm,
  children,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  description?: string;
  confirmLabel: string;
  confirmTone?: "primary" | "danger";
  busy?: boolean;
  disabled?: boolean;
  revisionKey?: string | number;
  armKey?: string | number;
  onConfirm: () => void;
  children?: ReactNode;
}) {
  const [armed, setArmed] = useState(false);
  const [openedRevision, setOpenedRevision] = useState<string | number | undefined>(revisionKey);
  const latestRevisionRef = useRef(revisionKey);
  latestRevisionRef.current = revisionKey;
  const stale =
    open &&
    revisionKey !== undefined &&
    openedRevision !== undefined &&
    revisionKey !== openedRevision;

  // biome-ignore lint/correctness/useExhaustiveDependencies: armKey intentionally re-arms confirmation when user switches preview scope
  useEffect(() => {
    if (!open) {
      setArmed(false);
      return;
    }
    setOpenedRevision(latestRevisionRef.current);
    setArmed(false);
    const timer = setTimeout(() => {
      setArmed(true);
    }, CONFIRM_ARM_DELAY_MS);
    return () => clearTimeout(timer);
  }, [open, armKey]);

  const handleOpenChange = (next: boolean) => {
    if (!next && busy) {
      return;
    }
    onOpenChange(next);
  };

  return (
    <ModalDialog
      open={open}
      onOpenChange={handleOpenChange}
      dismissDisabled={busy}
      title={title}
      {...(description ? { description } : {})}
      footer={
        <>
          <Button variant="secondary" onClick={() => handleOpenChange(false)} disabled={busy}>
            Cancel
          </Button>
          <Button
            variant={confirmTone}
            disabled={!armed || busy || disabled || stale}
            onClick={onConfirm}
          >
            {busy ? "Working…" : confirmLabel}
          </Button>
        </>
      }
    >
      <div className="space-y-3 text-body text-ink-body">
        {stale ? (
          <div
            role="alert"
            className="rounded-sm border border-tone-warning-border bg-tone-warning-bg px-3 py-2 text-label text-tone-warning-fg"
          >
            The underlying state changed while this confirmation was open. Close and review the
            updated details before confirming.
          </div>
        ) : null}
        {children}
      </div>
    </ModalDialog>
  );
}
