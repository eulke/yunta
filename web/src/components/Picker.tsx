import { Check, ChevronDown } from "lucide-react";
import { Dialog, Popover } from "radix-ui";
import {
  type ComponentProps,
  type KeyboardEvent,
  type ReactNode,
  useCallback,
  useEffect,
  useRef,
} from "react";
import { useKeyboardInset } from "../lib/keyboardInset";
import { useNarrowScreen } from "../lib/useNarrowScreen";
import { Words } from "./Words";
import "./picker.css";

/**
 * What a picker puts the person in: the search of a list they came to find something in, else what
 * is picked, else where Tab enters its list, else its first control.
 */
const FIRST_CONTROLS = [
  "[role=combobox]",
  "[role=radio][aria-checked=true]",
  "[role=radio][tabindex='0']",
  "button, select:not(:disabled), input, textarea",
];

/**
 * What a control opens to pick something: beside it, or from the bottom edge of a narrow screen.
 * Closing gives the focus back to `trigger`, unless what was picked took it elsewhere.
 */
export function Picker({
  label,
  trigger,
  open,
  onOpenChange,
  sheetTitle,
  onEscape,
  staysOn,
  startAt,
  align = "start",
  children,
}: {
  label: string;
  trigger: ReactNode;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /**
   * What its sheet is headed with, beside the button that closes it. A picker that a pick closes
   * goes without.
   */
  sheetTitle?: string | undefined;
  /** Takes Escape before it closes the picker. False leaves it to close. */
  onEscape?: (() => boolean) | undefined;
  /**
   * Whether a press on a control outside it leaves it open: one that takes what is picked as it
   * is, and closes it by itself.
   */
  staysOn?: ((control: Element) => boolean) | undefined;
  /** The id of the control to put the person in, over the first one. */
  startAt?: string | undefined;
  /** The edge of the control it stands at: the one that stays put while its words change. */
  align?: "start" | "end";
  children: ReactNode;
}) {
  const sheet = useNarrowScreen();
  const content = useRef<HTMLDivElement>(null);
  const shared = {
    ref: content,
    "aria-label": label,
    onOpenAutoFocus: (event: Event) => {
      event.preventDefault();
      const at = startAt ? document.getElementById(startAt) : null;
      const first = FIRST_CONTROLS.map((query) => content.current?.querySelector(query));
      const control = at ?? first.find((found) => found) ?? content.current;
      if (control instanceof HTMLElement) control.focus({ preventScroll: at === null });
    },
    onEscapeKeyDown: (event: Event) => {
      if (onEscape?.()) event.preventDefault();
    },
    onPointerDownOutside: (event: Event) => {
      if (event.target instanceof Element && staysOn?.(event.target)) event.preventDefault();
    },
    onCloseAutoFocus: (event: Event) => {
      if (document.activeElement && document.activeElement !== document.body) {
        event.preventDefault();
      }
    },
  };
  if (sheet) {
    return (
      <Dialog.Root open={open} onOpenChange={onOpenChange}>
        <Dialog.Trigger asChild>{trigger}</Dialog.Trigger>
        <Dialog.Portal>
          <Dialog.Content {...shared} aria-describedby={undefined} className="picker picker-sheet">
            {sheetTitle === undefined ? (
              <Dialog.Title className="sr-only">{label}</Dialog.Title>
            ) : (
              <header className="picker-sheet-head">
                <Dialog.Title>{sheetTitle}</Dialog.Title>
                <Dialog.Close>Done</Dialog.Close>
              </header>
            )}
            <OverKeyboard>{children}</OverKeyboard>
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>
    );
  }
  return (
    <Popover.Root open={open} onOpenChange={onOpenChange}>
      <Popover.Trigger asChild>{trigger}</Popover.Trigger>
      <Popover.Portal>
        <Popover.Content
          {...shared}
          align={align}
          alignOffset={-1}
          sideOffset={5}
          collisionPadding={12}
          className="picker"
        >
          {children}
        </Popover.Content>
      </Popover.Portal>
    </Popover.Root>
  );
}

/** What a sheet holds, which the on-screen keyboard lifts while it is open. */
function OverKeyboard({ children }: { children: ReactNode }) {
  useKeyboardInset();
  return children;
}

/**
 * The part of a picker that scrolls. It fades at the bottom while more is under the edge, and a
 * line parts it from a title over it once something went under that one.
 */
export function PickerList({ children, ...rest }: Omit<ComponentProps<"div">, "ref">) {
  const list = useRef<HTMLDivElement>(null);
  const mark = useCallback(() => {
    const box = list.current;
    if (box) {
      box.dataset.more = String(box.scrollHeight - box.clientHeight - box.scrollTop > 6);
      box.dataset.scrolled = String(box.scrollTop > 0);
    }
  }, []);
  useEffect(mark);
  return (
    <div ref={list} {...rest} className="picker-list" onScroll={mark}>
      {children}
    </div>
  );
}

/** Rows of which one is picked. The arrows walk them and pick nothing. */
export function RadioRows({ label, children }: { label: string; children: ReactNode }) {
  const walk = (event: KeyboardEvent<HTMLDivElement>) => {
    const step = { ArrowDown: 1, ArrowUp: -1 }[event.key];
    if (!step) return;
    event.preventDefault();
    const rows = [...event.currentTarget.querySelectorAll<HTMLElement>("[role=radio]")];
    const at = rows.indexOf(event.target as HTMLElement);
    rows[(at + step + rows.length) % rows.length]?.focus();
  };
  return (
    <div role="radiogroup" aria-label={label} onKeyDown={walk}>
      {children}
    </div>
  );
}

export function RadioRow({
  label,
  detail = "",
  note,
  why,
  off = false,
  picked,
  onPick,
}: {
  label: string;
  detail?: string;
  /** A word or two at its right. */
  note?: string | null | undefined;
  /** What the note warns of, in full. */
  why?: string | null | undefined;
  /** It cannot be picked. It stays within reach, so a person can read why. */
  off?: boolean;
  picked: boolean;
  onPick: () => void;
}) {
  return (
    // biome-ignore lint/a11y/useSemanticElements: a native radio picks as the arrows walk
    <button
      type="button"
      role="radio"
      aria-checked={picked}
      aria-disabled={off}
      data-warns={why != null}
      className="picker-row"
      onClick={off ? undefined : onPick}
    >
      <b>{label}</b> <small>{note}</small> {picked ? <Check aria-hidden /> : null}
      {detail ? <em>{detail}</em> : null}{" "}
      {why == null ? null : (
        <em>
          <Words of={why} />
        </em>
      )}
    </button>
  );
}

/** A native list of values, for a row whose own words say what it picks. */
export function SelectOf({
  id,
  label,
  value,
  changed = false,
  disabled = false,
  invalid,
  describedBy,
  choices,
  onPick,
}: {
  id?: string;
  label: string;
  value: string;
  changed?: boolean;
  disabled?: boolean;
  /** The id of the words that say what is wrong with the value. */
  invalid?: string | undefined;
  /** The id of the words that say more of the value. */
  describedBy?: string | undefined;
  choices: readonly { value: string; label: string; disabled?: boolean }[];
  onPick: (value: string) => void;
}) {
  return (
    <span className="select-of" data-changed={changed}>
      <select
        id={id}
        aria-label={label}
        value={value}
        disabled={disabled}
        aria-invalid={invalid !== undefined}
        aria-errormessage={invalid}
        aria-describedby={invalid ?? describedBy}
        onChange={(event) => onPick(event.target.value)}
      >
        {choices.map((choice) => (
          <option key={choice.value} value={choice.value} disabled={choice.disabled}>
            {choice.label}
          </option>
        ))}
      </select>
      <ChevronDown aria-hidden />
    </span>
  );
}
