import { memo, useId, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { UsageMeter } from "../../../components/UsageMeter";
import { formatCount, formatDollars, formatTokens } from "../../../lib/format";
import type { RunView } from "../../../protocol/generated";
import { AgentName } from "../../models/AgentName";
import { ModelFigure } from "../../models/ModelFigure";
import { ProviderMark } from "../../models/ProviderMark";
import { alone, figureOf } from "../../models/relay";
import { bySession, SENTENCES, SESSIONS_SHOWN, type SessionUse, showAll } from "../recordWords";
import {
  type Bar,
  byModel,
  byStep,
  lengthOf,
  type ModelRow,
  notesOn,
  type StepUsage,
  TOKEN_KINDS,
  type TokenKind,
} from "../usageWords";
import { PartsBar } from "./PartsBar";

/** What the run used: how much, who used it, in which step, and in which session. */
export const Usage = memo(function Usage({ run }: { run: RunView }) {
  const { meter } = run.usage;
  const models = byModel(run.usage.models);
  const steps = byStep(run);
  const sessions = bySession(run);
  const notes = notesOn(run.usage);
  return (
    <>
      <div className="usage-all">
        <UsageMeter of={meter} size="block" />
        {meter ? null : SENTENCES.nothing_used}
        {notes.length > 0 ? <p>{notes.join(" ")}</p> : null}
      </div>
      {models.length > 0 ? <ByProvider models={models} /> : null}
      {steps.length > 0 ? <ByStep steps={steps} /> : null}
      {models.length + steps.length > 0 ? <AsTables models={models} steps={steps} /> : null}
      {sessions.length > 0 ? <BySession sessions={sessions} /> : null}
    </>
  );
});

function ByProvider({ models }: { models: readonly ModelRow[] }) {
  return (
    <section>
      <div className="usage-head">
        <h3>By provider</h3>
        <ul className="usage-kinds">
          {TOKEN_KINDS.map(({ kind, name }) => (
            <li key={kind} data-kind={kind}>
              {name}
            </li>
          ))}
        </ul>
      </div>
      <ul className="usage-models">
        {models.map((row) => (
          <li key={row.key}>
            <p className="usage-model">
              <ProviderMark cli={row.cli} />
              <span>
                <b>{row.provider_name}</b> {aboutRow(row)}
              </span>
            </p>
            <Measured name="Tokens" bar={row.tokens} says={formatTokens(lengthOf(row.tokens))} />
            {row.cost ? <Measured name="Cost" bar={row.cost} says={row.cost.says} /> : null}
          </li>
        ))}
      </ul>
    </section>
  );
}

/** `Fable 5.2, 15 sessions, $5.56 in progress`. */
function aboutRow({ model_name, sessions, in_progress }: ModelRow): string {
  return [model_name, sessions, in_progress?.says].filter(Boolean).join(", ");
}

function Measured({ name, bar, says }: { name: "Tokens" | "Cost"; bar: Bar; says: string }) {
  return (
    <div className="usage-measured" data-measure={name}>
      <span>{name}</span>
      <PartsBar of={bar} name={name} />
      <strong>{says}</strong>
    </div>
  );
}

function ByStep({ steps }: { steps: readonly StepUsage[] }) {
  return (
    <section>
      <h3>By step</h3>
      <ul className="usage-steps">
        {steps.map(({ node, in_progress, bar }) => (
          <li key={node}>
            <span>
              {node}
              {in_progress ? <small>{in_progress}</small> : null}
            </span>
            <PartsBar of={bar} name="Used" />
            <strong>{bar.says}</strong>
          </li>
        ))}
      </ul>
    </section>
  );
}

/** Every figure the bars draw, for who reads them better in rows. */
function AsTables({ models, steps }: { models: readonly ModelRow[]; steps: readonly StepUsage[] }) {
  return (
    <details className="usage-tables">
      <summary>See the figures as tables</summary>
      {models.length > 0 ? (
        <table>
          <caption>By provider</caption>
          <thead>
            <tr>
              <th scope="col">Model</th>
              <th scope="col">Tokens</th>
              <th scope="col">Cost</th>
            </tr>
          </thead>
          {models.map((row) => (
            <tbody key={row.key}>
              <tr>
                <th scope="rowgroup">
                  {row.provider_name} {aboutRow(row)}
                </th>
                <td>{formatCount(lengthOf(row.tokens))}</td>
                <td>{row.cost?.says ?? NO_COST}</td>
              </tr>
              {TOKEN_KINDS.map(({ kind, name }) => (
                <tr key={kind}>
                  <th scope="row">{name}</th>
                  <td>{amountOf(kind, row.tokens, formatCount)}</td>
                  <td>{row.cost ? amountOf(kind, row.cost, formatDollars) : NO_COST}</td>
                </tr>
              ))}
            </tbody>
          ))}
        </table>
      ) : null}
      {steps.length > 0 ? (
        <table>
          <caption>By step</caption>
          <thead>
            <tr>
              <th scope="col">Step</th>
              <th scope="col">Used</th>
            </tr>
          </thead>
          {steps.map(({ node, in_progress, bar }) => (
            <tbody key={node}>
              <tr>
                <th scope="rowgroup">{[node, in_progress].filter(Boolean).join(", ")}</th>
                <td>{bar.says}</td>
              </tr>
              {bar.parts.length > 1
                ? bar.parts.map(({ says }) => (
                    <tr key={says}>
                      <td colSpan={2}>{says}</td>
                    </tr>
                  ))
                : null}
            </tbody>
          ))}
        </table>
      ) : null}
    </details>
  );
}

const NO_COST = "Not known";

/** What a bar has of `kind`. Nobody knows it when none of its parts says a kind. */
function amountOf(kind: TokenKind, { parts }: Bar, says: (amount: number) => string): string {
  if (parts.every((part) => part.kind === null)) return NO_COST;
  return says(parts.find((part) => part.kind === kind)?.amount ?? 0);
}

function BySession({ sessions }: { sessions: readonly SessionUse[] }) {
  const [all, setAll] = useState(false);
  const rows = useRef<HTMLUListElement>(null);
  const heading = useId();
  const more = all ? null : showAll(sessions.length);
  const show = () => {
    flushSync(() => setAll(true));
    // The button goes, and the first of the rows it brought takes the focus.
    rows.current?.children[SESSIONS_SHOWN]?.querySelector("summary")?.focus();
  };
  return (
    <section aria-labelledby={heading}>
      <div className="usage-head">
        <h3 id={heading}>By session</h3>
        {more ? (
          <button type="button" className="run-link" onClick={show}>
            {more}
          </button>
        ) : null}
      </div>
      <ul ref={rows} className="usage-sessions">
        {(all ? sessions : sessions.slice(0, SESSIONS_SHOWN)).map((use) => (
          <OneSession key={use.session.id} use={use} />
        ))}
      </ul>
    </section>
  );
}

function OneSession({ use }: { use: SessionUse }) {
  const { session, about, marks, cost, title, lines } = use;
  return (
    <li>
      <details>
        <summary title={title}>
          <b>
            {about === session.agent_profile ? (
              <AgentName name={about} icon={session.icon} />
            ) : (
              about
            )}
            {marks.map((mark) => `, ${mark}`)}
          </b>
          <span>
            {about !== session.agent_profile && (
              <AgentName name={session.agent_profile} icon={session.icon} />
            )}{" "}
            <ModelFigure of={figureOf(alone(session))} /> <span>visit {session.visit}</span>
          </span>
          <strong>{cost}</strong>
        </summary>
        {lines.map((line) => (
          <p key={line}>{line}</p>
        ))}
        <p>{SENTENCES.output_counts_reasoning}</p>
      </details>
    </li>
  );
}
