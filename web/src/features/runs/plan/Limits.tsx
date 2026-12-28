import { TriangleAlert } from "lucide-react";
import type { LimitGroup, LimitRow, PlanLink } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { placeKey, SIGNS } from "./card";
import { Place } from "./Place";
import { PlanLink as Leads, NoteLink } from "./PlanLink";
import { StepsInText } from "./StepChips";
import { Changed } from "./Worded";

/** What the plan leaves as it is, what it leaves out and what nobody checked. */
export function Limits({ groups }: { groups: readonly LimitGroup[] }) {
  return (
    <dl className="plan-limits">
      {groups.map(({ name, rows }) => (
        <div key={name}>
          <dt>{name}</dt>
          <dd>
            {rows.map((row) => (
              <Limit key={placeKey(row.place)} row={row} />
            ))}
          </dd>
        </div>
      ))}
    </dl>
  );
}

function Limit({ row }: { row: LimitRow }) {
  const { what, says, unprotected, step, link, place, changed } = row;
  const steps = step ? [step] : [];
  return (
    <Place place={place} words={what ?? says} steps={steps} className="plan-limit">
      <p>
        {what ? (
          <b>
            <PlainText text={what} />
          </b>
        ) : null}
        {unprotected ? (
          <em className="plan-unprotected">
            <TriangleAlert aria-hidden />
            {SIGNS.unprotected}
          </em>
        ) : null}{" "}
        <PlainText text={says} />
        <StepsInText steps={steps} />
        {changed ? <Changed /> : null}
      </p>
      {link ? <Adds link={link} about={what ?? says} /> : null}
    </Place>
  );
}

function Adds({ link, about }: { link: PlanLink; about: string }) {
  return link.to.kind === "note" ? (
    <NoteLink label={link.label} to={link.to} about={about} adds />
  ) : (
    <Leads link={link} about={about} />
  );
}
