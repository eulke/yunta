import { Check, ChevronDown, Plus, RefreshCw, Search } from "lucide-react";
import {
  type KeyboardEvent,
  type ReactNode,
  useId,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { PickerList } from "../../components/Picker";
import { Words } from "../../components/Words";
import {
  type Dock,
  EFFORT,
  type EffortView,
  type Footer,
  LOOK_FOR_NEW_MODELS,
  MODEL_DEFAULT,
  type PickerAction,
  type Row,
  SEARCH_MODELS,
  type Section,
  shownRows,
} from "./modelPicker";
import { ProviderMark } from "./ProviderMark";
import "./model-list.css";

/** What an open picker over models shows, whatever a row of it stands for. */
export interface ModelListView<P> {
  /** The text of the search. `null` for a list without one. */
  readonly search: string | null;
  readonly sections: ReadonlyArray<Section<P>>;
  readonly noMatch: string | null;
  readonly dock: Dock;
}

/** The levels over which a row of them needs smaller letters, and over which it needs two rows. */
const DENSE_OVER = 5;
const TWO_ROWS_OVER = 7;

/**
 * Models to pick one of, each under its provider, and the effort of the picked one.
 *
 * Up and down pick as they move, so what is picked is always what the focus is on. Left and right
 * change its effort from there too. Enter ends the picking, and Space picks the row in focus.
 */
export function ModelList<P>({
  view: { search, sections, noMatch, dock },
  searchLabel = SEARCH_MODELS,
  slide,
  aside,
  onAct,
  onDone,
}: {
  view: ModelListView<P>;
  searchLabel?: string;
  /** Where the list comes from, when the person went into it from another. */
  slide?: "in" | undefined;
  /** What the picked model can still do, beside what is said of it. */
  aside?: ReactNode;
  onAct: (action: PickerAction<P>) => void;
  /** The person settled on what is picked. */
  onDone: () => void;
}) {
  const box = useRef<HTMLDivElement>(null);
  /** The group whose picked one takes the focus once the step is on screen. */
  const lands = useRef<"models" | "effort" | null>(null);
  const [held, setHeld] = useState<number>();
  const rows = sections.flatMap(shownRows);
  const enters = rows.find((row) => row.picked) ?? rows.find((row) => row.forbidden === null);

  const land = (group: "models" | "effort") => {
    const radios = box.current?.querySelector(`[data-group=${group}]`);
    const at =
      radios?.querySelector<HTMLElement>("[role=radio][aria-checked=true]") ??
      radios?.querySelector<HTMLElement>("[role=radio][tabindex='0']");
    at?.focus({ preventScroll: true });
    at?.scrollIntoView?.({ block: "nearest" });
  };
  useLayoutEffect(() => {
    if (lands.current) land(lands.current);
    lands.current = null;
  });
  // The list opens with what is picked in view, under the name of its provider when both fit, and
  // with the person on it when they came from a list that is gone.
  // biome-ignore lint/correctness/useExhaustiveDependencies: it opens once
  useLayoutEffect(() => {
    if (document.activeElement === document.body) land("models");
    // Before the first paint, once the popover knows the room it has.
    const frame = requestAnimationFrame(() => {
      const picked = box.current?.querySelector("[role=radio][aria-checked=true]");
      const list = picked?.closest(".picker-list");
      const section = picked?.closest(".model-section");
      if (!picked || !list || !section) return;
      const { bottom } = picked.getBoundingClientRect();
      if (bottom <= list.getBoundingClientRect().bottom) return;
      const fits = bottom - section.getBoundingClientRect().top < list.clientHeight;
      (fits ? section : picked).scrollIntoView?.({ block: fits ? "start" : "center" });
    });
    return () => cancelAnimationFrame(frame);
  }, []);

  const move = (action: PickerAction<P>, to: "models" | "effort" | null) => {
    lands.current = to;
    onAct(action);
  };
  const keys = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.nativeEvent.isComposing || event.metaKey || event.ctrlKey || event.altKey) return;
    const at = event.target as HTMLElement;
    const typing = at instanceof HTMLInputElement;
    const on = at.closest("[role=radio]") ? at.closest<HTMLElement>("[data-group]") : null;
    const group = on?.dataset.group;
    if (!typing && !group && event.key !== "/") return;
    const take = (step: () => void) => {
      event.preventDefault();
      step();
    };
    switch (event.key) {
      case "/":
        if (!typing && search !== null) {
          const field = box.current?.querySelector("input");
          take(() => {
            field?.focus();
            field?.select();
          });
        }
        return;
      case "Enter":
        return take(() => {
          if (typing) onAct({ kind: "take_first_match" });
          onDone();
        });
      case "ArrowDown":
      case "ArrowUp": {
        const down = event.key === "ArrowDown";
        if (group === "effort") {
          return take(() => move({ kind: down ? "raise_effort" : "lower_effort" }, "effort"));
        }
        // Out of the search, the first step lands on the picked one when it is on screen.
        if (typing && enters?.picked) return take(() => land("models"));
        return take(() => move({ kind: down ? "pick_next" : "pick_previous" }, "models"));
      }
      case "ArrowRight":
      case "ArrowLeft": {
        if (typing) return;
        const kind = event.key === "ArrowRight" ? "raise_effort" : "lower_effort";
        return take(() => move({ kind }, group === "effort" ? "effort" : null));
      }
    }
  };
  return (
    // biome-ignore lint/a11y/noStaticElementInteractions: it hears the keys of the controls in it
    <div ref={box} className="model-list" onKeyDown={keys}>
      {search === null ? null : (
        <div className="picker-search">
          <Search aria-hidden />
          <input
            aria-label={searchLabel}
            placeholder={searchLabel}
            autoComplete="off"
            spellCheck={false}
            value={search}
            onChange={(event) => {
              const text = event.target.value;
              // What a search leaves out would shrink the picker under the hand that types.
              const list = box.current?.querySelector<HTMLElement>(".picker-list");
              if (!text) setHeld(undefined);
              else if (!search) setHeld(list?.offsetHeight);
              onAct({ kind: "search", text });
            }}
          />
        </div>
      )}
      <PickerList
        role="radiogroup"
        aria-label="Model"
        data-group="models"
        data-slide={slide}
        style={{ flexBasis: held }}
      >
        {sections.map((section) => (
          <ModelSection
            key={section.provider}
            section={section}
            enters={enters}
            onFold={() => onAct({ kind: "fold_older", provider: section.provider })}
            onPick={(picks) => onAct({ kind: "pick", picks })}
          />
        ))}
        {noMatch === null ? null : <p className="picker-empty">{noMatch}</p>}
      </PickerList>
      <div className="model-dock">
        <p>
          {dock.about.kind === "id" ? <code>{dock.about.text}</code> : dock.about.text}
          {aside ? <> {aside}</> : null}
        </p>
        <Effort
          effort={dock.effort}
          onTake={(level) => onAct({ kind: "take_effort", level })}
          onTakeOwn={() => move({ kind: "take_own_effort" }, "effort")}
        />
      </div>
    </div>
  );
}

export function ModelSection<P>({
  section: { name, cli, status, rows, older, refused },
  enters,
  adds = false,
  onFold,
  onPick,
}: {
  section: Section<P>;
  /** The row Tab enters the list at. */
  enters: Row<P> | undefined;
  /** A pick adds a model to a list, so none here is ever the picked one. */
  adds?: boolean;
  onFold: () => void;
  onPick: (picks: P) => void;
}) {
  const id = useId();
  const row = (each: Row<P>, isOlder: boolean) => (
    <ModelRow
      key={JSON.stringify(each.picks)}
      row={each}
      isOlder={isOlder}
      isEntered={each === enters}
      adds={adds}
      onPick={() => onPick(each.picks)}
    />
  );
  return (
    // biome-ignore lint/a11y/useSemanticElements: a radio group groups its radios by role
    <div
      role="group"
      className="model-section"
      aria-labelledby={`${id}-name`}
      aria-describedby={status === null ? undefined : `${id}-status`}
      data-empty={rows.length === 0 && older === null}
    >
      <p className="model-provider">
        <ProviderMark cli={cli} />
        <span id={`${id}-name`}>{name}</span>
        {status === null ? null : (
          <small id={`${id}-status`}>
            <Words of={status} />
          </small>
        )}
      </p>
      {rows.map((each) => row(each, false))}
      {older ? (
        <button type="button" className="model-fold" aria-expanded={older.open} onClick={onFold}>
          {older.label}
          <ChevronDown aria-hidden />
        </button>
      ) : null}
      {older?.rows.map((each) => row(each, true))}
      {refused === null ? null : <p className="model-refused">{refused}</p>}
    </div>
  );
}

function ModelRow<P>({
  row: { label, tag, picked, forbidden },
  isOlder,
  isEntered,
  adds,
  onPick,
}: {
  row: Row<P>;
  isOlder: boolean;
  isEntered: boolean;
  adds: boolean;
  onPick: () => void;
}) {
  return (
    // biome-ignore lint/a11y/useSemanticElements: a native radio leaves no room for its words
    <button
      type="button"
      role="radio"
      className="model-row"
      tabIndex={isEntered ? 0 : -1}
      aria-checked={picked}
      aria-disabled={forbidden !== null}
      data-older={isOlder}
      onClick={(event) => {
        event.currentTarget.focus({ preventScroll: true });
        if (forbidden === null) onPick();
      }}
    >
      <b>{label}</b> {tag === null ? null : <small>{tag}</small>}
      {picked ? <Check aria-hidden /> : null}
      {adds && forbidden === null ? <Plus aria-hidden /> : null}
      {forbidden === null ? null : (
        <em>
          <Words of={forbidden} />
        </em>
      )}
    </button>
  );
}

function Effort({
  effort,
  onTake,
  onTakeOwn,
}: {
  effort: EffortView;
  onTake: (level: string) => void;
  onTakeOwn: () => void;
}) {
  if (effort.kind === "unsaid") return null;
  const { note, levels } = effort.kind === "levels" ? effort : { note: null, levels: [] };
  const entered = levels.find((each) => each.picked) ?? levels[0];
  const said = note?.kind === "says" ? note.words : null;
  return (
    <>
      <div className="effort-head">
        <span aria-hidden>{EFFORT}</span>
        {note?.kind === "take_own" ? (
          <button type="button" className="picker-link" onClick={onTakeOwn}>
            {note.words}
          </button>
        ) : null}
        {/* What changed by itself is read out: the picked model does not have the last effort. */}
        <span role="status">{said === MODEL_DEFAULT ? null : said}</span>
        {said === MODEL_DEFAULT ? <span>{said}</span> : null}
      </div>
      {effort.kind === "none" ? (
        <p className="effort-none">{effort.words}</p>
      ) : (
        <div
          role="radiogroup"
          aria-label={EFFORT}
          className="effort-levels"
          data-group="effort"
          data-dense={levels.length > DENSE_OVER}
          data-rows={levels.length > TWO_ROWS_OVER ? 2 : 1}
          data-count={levels.length}
        >
          {levels.map(({ level, label, picked }) => (
            // biome-ignore lint/a11y/useSemanticElements: a native radio cannot look like a segment
            <button
              type="button"
              role="radio"
              key={level}
              aria-checked={picked}
              tabIndex={level === entered?.level ? 0 : -1}
              onClick={(event) => {
                event.currentTarget.focus({ preventScroll: true });
                onTake(level);
              }}
            >
              {label}
            </button>
          ))}
        </div>
      )}
    </>
  );
}

/** Asks every CLI for its models. It turns while they answer. */
export function LookForNew({
  checking,
  checked,
  onLook,
}: {
  checking: boolean;
  /** How old the lists are, where nothing beside it says so. */
  checked?: string;
  onLook: () => void;
}) {
  return (
    <button
      type="button"
      className="picker-icon"
      aria-label={LOOK_FOR_NEW_MODELS}
      title={checked === undefined ? LOOK_FOR_NEW_MODELS : `${checked}. ${LOOK_FOR_NEW_MODELS}.`}
      onClick={onLook}
    >
      <RefreshCw aria-hidden className={checking ? "motion-safe:animate-spin" : undefined} />
    </button>
  );
}

/** The last line of a picker over exact models. */
export function ModelsFooter({
  footer: { scope, checked, checking },
  onLook,
}: {
  footer: Footer;
  onLook: () => void;
}) {
  return (
    <footer className="picker-foot">
      <span>{scope}</span>
      <span>
        {/* That they are on their way is read out, and not how old they are as time goes by. */}
        <span role="status">{checking ? checked : null}</span>
        {checking ? null : checked}
        <LookForNew checking={checking} onLook={onLook} />
      </span>
    </footer>
  );
}
