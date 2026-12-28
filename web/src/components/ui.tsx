import { X } from "lucide-react";
import { Dialog as RadixDialog } from "radix-ui";
import { type ButtonHTMLAttributes, type ReactNode, type Ref, useRef } from "react";

export type ButtonVariant = "primary" | "secondary" | "ghost" | "danger";
export type ButtonSize = "sm" | "md";

const BUTTON_VARIANTS: Record<ButtonVariant, string> = {
  primary:
    "bg-ctrl-primary-bg text-ctrl-primary-ink border border-transparent hover:bg-ctrl-primary-highlight active:bg-ctrl-primary-active disabled:bg-ctrl-disabled-bg disabled:text-ink-disabled aria-disabled:bg-ctrl-disabled-bg aria-disabled:text-ink-disabled",
  secondary:
    "bg-surface-base text-ink-primary border border-border-default hover:bg-ctrl-highlight active:bg-ctrl-active disabled:bg-ctrl-disabled-bg disabled:text-ink-disabled aria-disabled:bg-ctrl-disabled-bg aria-disabled:text-ink-disabled",
  ghost:
    "bg-transparent text-ink-body border border-transparent hover:bg-ctrl-highlight hover:text-ink-primary active:bg-ctrl-active disabled:text-ink-disabled aria-disabled:text-ink-disabled",
  danger:
    "bg-tone-danger-solid text-ink-inverse border border-transparent hover:opacity-95 active:opacity-90 disabled:bg-ctrl-disabled-bg disabled:text-ink-disabled aria-disabled:bg-ctrl-disabled-bg aria-disabled:text-ink-disabled",
};

const BUTTON_SIZES: Record<ButtonSize, string> = {
  sm: "min-h-11 sm:min-h-8 px-2.5 text-label gap-1.5 rounded-sm",
  md: "min-h-11 sm:min-h-10 px-3 text-label gap-2 rounded-sm",
};

export interface ButtonProps extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: ButtonVariant;
  size?: ButtonSize;
  ref?: Ref<HTMLButtonElement>;
}

/**
 * A button. With `aria-disabled` it looks and acts as a `disabled` one, a click does nothing, but
 * it stays in the Tab order: a keyboard or screen-reader user still lands on it and hears the
 * description that says why it is withheld. Not `disabled`, which drops the button and its
 * description out of reach.
 */
export function Button({
  variant = "secondary",
  size = "md",
  className = "",
  type = "button",
  onClick,
  ...rest
}: ButtonProps) {
  const withheld = rest["aria-disabled"] === true || rest["aria-disabled"] === "true";
  return (
    <button
      type={type}
      className={`inline-flex items-center justify-center font-medium transition-colors duration-150 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-border-focus disabled:cursor-not-allowed aria-disabled:cursor-not-allowed cursor-pointer select-none ${BUTTON_VARIANTS[variant]} ${BUTTON_SIZES[size]} ${className}`}
      onClick={withheld ? (event) => event.preventDefault() : onClick}
      {...rest}
    />
  );
}

export type SemanticTone = "neutral" | "accent" | "success" | "warning" | "danger" | "info";

const TONE_STYLES: Record<SemanticTone, string> = {
  neutral: "bg-surface-subtle text-ink-muted border-border-subtle",
  accent: "bg-tone-accent-bg text-tone-accent-fg border-tone-accent-border",
  success: "bg-tone-success-bg text-tone-success-fg border-tone-success-border",
  warning: "bg-tone-warning-bg text-tone-warning-fg border-tone-warning-border",
  danger: "bg-tone-danger-bg text-tone-danger-fg border-tone-danger-border",
  info: "bg-tone-info-bg text-tone-info-fg border-tone-info-border",
};

export function TonePill({
  tone = "neutral",
  className = "",
  children,
}: {
  tone?: SemanticTone;
  className?: string;
  children: ReactNode;
}) {
  return (
    <span
      className={`inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-caption font-medium leading-[1.2] whitespace-nowrap ${TONE_STYLES[tone]} ${className}`}
    >
      {children}
    </span>
  );
}

/** What has the focus before a dialog: an item of a menu leaves with it, and its button stays. */
function opener(focused: HTMLElement): HTMLElement {
  const button = focused.closest('[role="menu"]')?.getAttribute("aria-labelledby");
  return (button && document.getElementById(button)) || focused;
}

export function ModalDialog({
  open,
  onOpenChange,
  title,
  description,
  children,
  footer,
  dismissDisabled = false,
  onCloseAutoFocus,
  maxWidthClass = "max-w-[32rem]",
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  description?: string;
  children: ReactNode;
  footer?: ReactNode;
  dismissDisabled?: boolean;
  onCloseAutoFocus?: (event: Event) => void;
  maxWidthClass?: string;
}) {
  const previous = useRef<HTMLElement | null>(null);
  const handleOpenChange = (next: boolean) => {
    if (!next && dismissDisabled) {
      return;
    }
    onOpenChange(next);
  };
  return (
    <RadixDialog.Root open={open} onOpenChange={handleOpenChange}>
      <RadixDialog.Portal>
        <RadixDialog.Overlay className="fixed inset-0 z-50 bg-surface-scrim" />
        <RadixDialog.Content
          onOpenAutoFocus={() => {
            if (document.activeElement instanceof HTMLElement)
              previous.current = opener(document.activeElement);
          }}
          onCloseAutoFocus={(event) => {
            onCloseAutoFocus?.(event);
            if (
              !event.defaultPrevented &&
              previous.current?.isConnected &&
              previous.current !== document.body
            ) {
              event.preventDefault();
              previous.current.focus({ preventScroll: true });
            }
          }}
          {...(description ? {} : { "aria-describedby": undefined })}
          onEscapeKeyDown={(e) => {
            if (dismissDisabled) {
              e.preventDefault();
            }
          }}
          onPointerDownOutside={(e) => {
            if (dismissDisabled) {
              e.preventDefault();
            }
          }}
          className={`fixed left-1/2 top-1/2 z-50 w-[min(94vw,100%)] ${maxWidthClass} -translate-x-1/2 -translate-y-1/2 rounded-md border border-border-default bg-surface-overlay p-5 shadow-lg focus:outline-none max-h-[88dvh] flex flex-col`}
        >
          <div className="flex items-start justify-between gap-3">
            <div className="min-w-0 [overflow-wrap:anywhere]">
              <RadixDialog.Title className="text-title3 text-ink-primary">
                {title}
              </RadixDialog.Title>
              {description ? (
                <RadixDialog.Description className="mt-1 text-body text-ink-muted">
                  {description}
                </RadixDialog.Description>
              ) : null}
            </div>
            <RadixDialog.Close asChild>
              <button
                type="button"
                aria-label="Close dialog"
                disabled={dismissDisabled}
                className="grid size-11 -m-2.5 sm:size-8 sm:-m-1 pointer-coarse:size-11 pointer-coarse:-m-2.5 shrink-0 place-items-center rounded-sm text-ink-muted hover:bg-ctrl-highlight hover:text-ink-primary focus-visible:outline-2 focus-visible:outline-border-focus cursor-pointer disabled:cursor-not-allowed disabled:opacity-40"
              >
                <X className="h-4 w-4" />
              </button>
            </RadixDialog.Close>
          </div>
          <div className="mt-4 overflow-y-auto flex-1 min-h-0">{children}</div>
          {footer ? (
            <div className="mt-4 flex items-center justify-end gap-2 border-t border-border-subtle pt-3">
              {footer}
            </div>
          ) : null}
        </RadixDialog.Content>
      </RadixDialog.Portal>
    </RadixDialog.Root>
  );
}

/**
 * Layer 3 on-demand Evidence Drawer sliding from the right while preserving
 * the caller's reading scroll and restoring keyboard focus cleanly on close.
 */
export function EvidenceDrawer({
  open,
  onOpenChange,
  title,
  subtitle,
  wide = false,
  children,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  subtitle?: string;
  wide?: boolean;
  children: ReactNode;
}) {
  return (
    <RadixDialog.Root open={open} onOpenChange={onOpenChange}>
      <RadixDialog.Portal>
        <RadixDialog.Overlay className="fixed inset-0 z-50 bg-surface-scrim" />
        <RadixDialog.Content
          {...(subtitle ? {} : { "aria-describedby": undefined })}
          className={`fixed right-0 top-0 bottom-0 z-50 flex flex-col border-l border-border-default bg-surface-overlay shadow-lg focus:outline-none ${
            wide ? "w-[min(760px,95vw)]" : "w-[min(540px,92vw)]"
          }`}
        >
          <div className="flex items-start justify-between gap-3 border-b border-border-subtle px-5 py-4">
            <div className="min-w-0">
              <RadixDialog.Title className="text-title3 text-ink-primary truncate">
                {title}
              </RadixDialog.Title>
              {subtitle ? (
                <RadixDialog.Description className="mt-0.5 text-caption text-ink-muted truncate">
                  {subtitle}
                </RadixDialog.Description>
              ) : null}
            </div>
            <RadixDialog.Close asChild>
              <button
                type="button"
                aria-label="Close drawer"
                className="rounded-sm p-1.5 text-ink-muted hover:bg-ctrl-highlight hover:text-ink-primary focus-visible:outline-2 focus-visible:outline-border-focus cursor-pointer"
              >
                <X className="h-4 w-4" />
              </button>
            </RadixDialog.Close>
          </div>
          <div className="flex-1 overflow-y-auto p-5">{children}</div>
        </RadixDialog.Content>
      </RadixDialog.Portal>
    </RadixDialog.Root>
  );
}
