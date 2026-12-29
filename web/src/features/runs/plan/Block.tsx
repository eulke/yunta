import { Diamond } from "lucide-react";
import { memo } from "react";
import type { PlanBlock, PlanBlockBody } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { Choices } from "./Choices";
import { Claim } from "./Claim";
import { blockId, headingId, useCardOnScreen } from "./card";
import { Differs } from "./Differs";
import { Facts } from "./Facts";
import { HowItWorks } from "./HowItWorks";
import { Limits } from "./Limits";
import { LookFirst } from "./LookFirst";
import { Money } from "./Money";
import { Outcomes } from "./Outcomes";
import { Picture } from "./Picture";
import { Risks } from "./Risks";
import { Since } from "./Since";
import { Source } from "./Source";
import { Steps } from "./Steps";
import { Why } from "./Why";

/** One part of the card. A link of the card comes here, and the focus with it. */
export const Block = memo(function Block({
  block,
  opens,
}: {
  block: PlanBlock;
  /** It is of the opening of the card, which reads as one piece with no line between its parts. */
  opens: boolean;
}) {
  const { entry } = useCardOnScreen();
  const { id, heading, body } = block;
  const named = headingId(entry, id);
  const painted = paint(body, heading ?? "", named);
  if (painted === null) return null;
  return (
    <section
      id={blockId(entry, id)}
      className="plan-block"
      data-kind={body.kind}
      data-opens={opens}
      data-held
      tabIndex={-1}
    >
      {heading ? (
        <h3 id={named}>
          {body.kind === "first" ? <Diamond aria-hidden /> : null}
          <PlainText text={heading} />
        </h3>
      ) : null}
      {painted}
    </section>
  );
});

function paint(body: PlanBlockBody, heading: string, named: string) {
  switch (body.kind) {
    case "since":
      return <Since rows={body.rows} />;
    case "differs":
      return <Differs rows={body.rows} />;
    case "claim":
      return <Claim {...body} />;
    case "why":
      return <Why {...body} />;
    case "steps":
      return <Steps view={body} />;
    case "picture":
      return <Picture {...body} heading={heading} named={named} />;
    case "facts":
      return <Facts facts={body.facts} />;
    case "first":
      return <LookFirst rows={body.rows} />;
    case "outcomes":
      return <Outcomes {...body} named={named} />;
    case "how":
      return <HowItWorks {...body} changed={body.changed ?? false} heading={heading} />;
    case "money":
      return <Money money={body} />;
    case "choices":
      return <Choices rows={body.rows} />;
    case "risks":
      return <Risks {...body} named={named} />;
    case "limits":
      return <Limits groups={body.groups} />;
    case "nothing":
      return (
        <p>
          <PlainText text={body.text} />
        </p>
      );
    case "source":
      return <Source {...body} />;
    // A block of a daemon that knows more kinds than this page.
    default:
      return null;
  }
}
