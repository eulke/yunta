import { Link, useLocation } from "@tanstack/react-router";
import { ArrowLeft, Ellipsis, MessageCircleQuestion } from "lucide-react";
import { DropdownMenu, Tooltip } from "radix-ui";
import { type ReactNode, useContext, useEffect, useRef, useState } from "react";
import { RouteRail } from "../../components/RouteRail";
import { markOf } from "../../lib/marks";
import { copyText } from "../../lib/ui-helpers";
import { useRunScreen } from "./runScreen";
import { type MenuAct, RESUME_FROM_CHECKPOINT, type Header as TopOfTheRun } from "./runWindow";
import { useClock, useWindow } from "./useLiveRun";
import { BuilderContext } from "./WorkflowBuilder";

/** What the run is doing, whether it needs the reader, and everything that opens from it. */
export function Header({
  leads,
  onPick,
  draftSwitch,
}: {
  /** Whether an item of the menu leads somewhere from here. */
  leads: (item: MenuAct) => boolean;
  onPick: (item: MenuAct) => void;
  draftSwitch: ReactNode;
}) {
  const { live, openChat, goTo } = useRunScreen();
  const builder = useContext(BuilderContext);
  const now = useClock(live);
  const model = useWindow(live);
  const header = model.header(now);
  // Where the thread goes says why there is none.
  const lines = header?.lines.filter(({ text }) => text !== model.untold?.text) ?? [];
  const back = useLocation({ select: ({ state }) => state.runList });
  const moment = model.thread?.moment;
  return (
    <header className="run-head">
      <div className="run-col">
        <div className="run-title">
          <Link
            to="/work"
            search={back?.filters ?? {}}
            state={{ returnRow: back?.id }}
            className="run-back"
            aria-label="Runs"
            title="Runs"
          >
            <ArrowLeft aria-hidden />
          </Link>
          <h1>{builder ? "Workflow Builder" : (header?.title ?? "Run")}</h1>
          {draftSwitch}
        </div>
        {header ? (
          <>
            <div className="run-meta">
              {builder?.run.status === "finished" ? (
                <Status
                  standing={header.standing}
                  says={
                    builder.saved
                      ? builder.remote
                        ? "Sent for review"
                        : "Workflow saved"
                      : builder.accepted
                        ? "Draft accepted"
                        : "Builder finished"
                  }
                  calm={builder.saved?.name ?? ""}
                />
              ) : (
                <Status {...header} />
              )}
              {model.sideChatIsOpen ? null : (
                <Tooltip.Provider>
                  <Tooltip.Root>
                    <Tooltip.Trigger asChild>
                      <button
                        type="button"
                        id={SIDE_CHAT_BUTTON}
                        className="run-opens-chat"
                        aria-label="Side chat"
                        aria-keyshortcuts="a"
                        onClick={openChat}
                      >
                        <MessageCircleQuestion aria-hidden />
                      </button>
                    </Tooltip.Trigger>
                    <Tooltip.Portal>
                      <Tooltip.Content side="bottom" sideOffset={4} className="run-tip">
                        Side chat <kbd>A</kbd>
                      </Tooltip.Content>
                    </Tooltip.Portal>
                  </Tooltip.Root>
                </Tooltip.Provider>
              )}
              <Menu items={header.menu.filter(({ does }) => leads(does))} onPick={onPick} />
            </div>
            {model.run ? (
              <RouteRail
                stops={model.run.route.stops ?? []}
                way={{ run: model.run, entryOf: (step) => model.entryOf(step), goTo }}
              />
            ) : null}
            {lines.map(({ tone, text }, at) => (
              <p key={text} className="run-line run-notice" data-tone={tone}>
                <span>{text}</span>
                {header.offersCheckpoint && at === lines.length - 1 ? (
                  <button
                    type="button"
                    className="run-link"
                    onClick={() => live.act({ kind: "resume_from_checkpoint" })}
                  >
                    {RESUME_FROM_CHECKPOINT}
                  </button>
                ) : null}
              </p>
            ))}
          </>
        ) : null}
        {/* The one thing the window says aloud while the run goes on by itself. */}
        <p className="sr-only" aria-live="polite">
          {moment}
        </p>
      </div>
    </header>
  );
}

/** The id of the button that opens the side chat, which takes the focus back from it. */
export const SIDE_CHAT_BUTTON = "run-side-chat-button";

export function Status({ standing, says, calm }: Pick<TopOfTheRun, "standing" | "says" | "calm">) {
  return (
    <>
      <span className="run-status" data-toned data-mark={markOf("Standing", standing)}>
        {says}
      </span>
      {calm ? <span className="run-calm">{calm}</span> : null}
    </>
  );
}

function Menu({
  items,
  onPick,
}: {
  items: readonly { readonly does: MenuAct; readonly label: string }[];
  onPick: (item: MenuAct) => void;
}) {
  const { open } = useRunScreen();
  const trigger = useRef<HTMLButtonElement>(null);
  const showRecord = useRef(false);
  const [isOpen, setIsOpen] = useState(false);
  return (
    <DropdownMenu.Root open={isOpen} onOpenChange={setIsOpen}>
      <DropdownMenu.Trigger asChild>
        <button ref={trigger} type="button" className="run-menu-button" aria-label="More actions">
          <Ellipsis aria-hidden />
        </button>
      </DropdownMenu.Trigger>
      <DropdownMenu.Portal>
        <DropdownMenu.Content
          align="end"
          sideOffset={6}
          collisionPadding={8}
          className="run-menu"
          // What was picked gives the focus: the confirmation it opened, or the button again.
          onCloseAutoFocus={(event) => {
            if (showRecord.current) {
              event.preventDefault();
              showRecord.current = false;
              // Record gives focus back to its opener. The menu item is gone when it closes.
              trigger.current?.focus({ preventScroll: true });
              open({ kind: "record", section: "events" });
            } else if (document.activeElement && document.activeElement !== document.body) {
              event.preventDefault();
            }
          }}
        >
          <DropdownMenu.Item
            aria-keyshortcuts="["
            onSelect={() => {
              showRecord.current = true;
            }}
          >
            Record
          </DropdownMenu.Item>
          {items.map(({ does, label }) => {
            const copies = COPIES[does];
            return copies ? (
              <CopyItem key={does} label={label} copies={copies} onDone={() => setIsOpen(false)} />
            ) : (
              <DropdownMenu.Item key={does} onSelect={() => onPick(does)}>
                {label}
              </DropdownMenu.Item>
            );
          })}
        </DropdownMenu.Content>
      </DropdownMenu.Portal>
    </DropdownMenu.Root>
  );
}

/** What an item copies, and what it says where the browser does not let it. */
interface Copies {
  readonly text: (run: string) => string;
  readonly elsewhere: string;
}

const COPIES: Partial<Record<MenuAct, Copies>> = {
  copy_link: { text: () => window.location.href, elsewhere: "Copy it from the address bar" },
  copy_run_id: { text: (run) => run, elsewhere: "Copy it from Record › Details" },
};
const COPIED = "Copied";
/** Long enough to read `Copied` before the menu goes. */
const COPIED_MS = 1_000;

/** An item that copies. The menu stays until it says what came of it. */
function CopyItem({
  label,
  copies,
  onDone,
}: {
  label: string;
  copies: Copies;
  onDone: () => void;
}) {
  const { live } = useRunScreen();
  const [came, setCame] = useState<string | null>(null);
  const done = useRef(onDone);
  done.current = onDone;
  useEffect(() => {
    if (came !== COPIED) return;
    const timer = setTimeout(() => done.current(), COPIED_MS);
    return () => clearTimeout(timer);
  }, [came]);
  return (
    <DropdownMenu.Item
      onSelect={(event) => {
        event.preventDefault();
        void copyText(copies.text(live.model.id)).then((copied) =>
          setCame(copied ? COPIED : copies.elsewhere),
        );
      }}
    >
      <span aria-live="polite">{came ?? label}</span>
    </DropdownMenu.Item>
  );
}
