import type { Painted, PlanPlace } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { Amounts } from "./drawings/Amounts";
import { Fork } from "./drawings/Fork";
import { Image } from "./drawings/Image";
import { Parts } from "./drawings/Parts";
import { Route } from "./drawings/Route";
import { Screens } from "./drawings/Screens";
import { Stages } from "./drawings/Stages";
import { Strips } from "./drawings/Strips";
import { Tree } from "./drawings/Tree";
import { Words } from "./drawings/Words";
import { Place } from "./Place";
import { Steps } from "./Steps";

/** The drawing of a plan, under its heading, which names it for who cannot see it. */
export function Picture({
  heading,
  named,
  painted,
  numbers,
  note,
  place,
}: {
  heading: string;
  /** The id of the heading. */
  named: string;
  painted: Painted;
  /** What the numbers alone in it are. */
  numbers?: string | null | undefined;
  note?: string | null | undefined;
  place: PlanPlace;
}) {
  return (
    <Place place={place} words={heading}>
      <figure aria-labelledby={named}>
        <Drawn painted={painted} numbers={numbers ?? null} />
      </figure>
      {note ? (
        <p className="plan-quiet plan-note">
          <PlainText text={note} />
        </p>
      ) : null}
    </Place>
  );
}

function Drawn({ painted, numbers }: { painted: Painted; numbers: string | null }) {
  switch (painted.kind) {
    case "words":
      return <Words {...painted} />;
    case "screens":
      return <Screens {...painted} numbers={numbers} />;
    case "parts":
      return <Parts parts={painted.parts} />;
    case "stages":
      return <Stages {...painted} numbers={numbers} />;
    case "lanes":
      return <Strips {...painted} />;
    case "calendar":
      return <Steps view={painted} isCalendar />;
    case "route":
      return <Route map={painted} />;
    case "amounts":
      return <Amounts {...painted} />;
    case "tree":
      return <Tree {...painted} />;
    case "fork":
      return <Fork {...painted} />;
    case "image":
      return <Image {...painted} />;
    default:
      return null;
  }
}
