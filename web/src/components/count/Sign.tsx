// The drawing of a mark: the one sign that a state has on every screen, alone and inside a count.
//
// All of them are a ring with a drawing inside. It is a solid disc while the answer of a person is
// missing, so what asks for something stands out by its shape and not only by its color. Its words
// come from whoever places it, once, and a screen reader never hears the drawing.

import { type ReactNode, useId } from "react";
import type { Marked } from "../../lib/marks";
import type { Mark } from "../../protocol/generated";
import "./count.css";

const CROSS = "M8.6 8.6l6.8 6.8M15.4 8.6l-6.8 6.8";
const QUESTION = "M9.2 9.4a2.85 2.85 0 0 1 5.55.9c0 1.9-2.75 2.3-2.75 3.7M12 17.3v.01";

// by hand: the one drawing of each mark
const DRAWINGS: Readonly<Record<Mark, ReactNode>> = {
  failed_needs_you: <Solid without={CROSS} />,
  failed: <Ring around={<path d={CROSS} />} />,
  needs_you: <Solid without={QUESTION} />,
  running: (
    <>
      <circle cx="12" cy="12" r="10" opacity="0.3" />
      <path d="M12 2a10 10 0 0 1 8.66 15" strokeWidth="2.4" />
    </>
  ),
  stopped: (
    <Ring around={<rect x="7.5" y="7.5" width="9" height="9" rx="1" className="sign-full" />} />
  ),
  not_started: <circle cx="12" cy="12" r="10" strokeDasharray="3.8 4.05" strokeDashoffset="1.9" />,
  not_needed: <Ring around={<path d="M7.5 12h9" />} />,
  done: <Ring around={<path d="M7.8 12.4l2.9 2.9 5.6-6" />} />,
  sent_back: <Ring around={<path d="M16.5 12h-9M11 8.5 7.5 12l3.5 3.5" />} />,
  asked: <Ring around={<path d={QUESTION} />} />,
};

function Ring({ around }: { around: ReactNode }) {
  return (
    <>
      <circle cx="12" cy="12" r="10" />
      {around}
    </>
  );
}

/** A disc with its drawing cut out of it, so that what is behind shows through on any ground. */
function Solid({ without }: { without: string }) {
  const id = useId();
  return (
    <>
      <mask id={id}>
        <rect width="24" height="24" fill="#fff" stroke="none" />
        <path d={without} stroke="#000" strokeWidth="2.7" />
      </mask>
      <circle cx="12" cy="12" r="11" mask={`url(#${id})`} className="sign-full" />
    </>
  );
}

/** In its color while it is about now. With `plain` it takes the ink of its place, as what is over
 *  does. */
export function Sign({ of, plain = false }: { of: Mark; plain?: boolean }) {
  return (
    <svg
      aria-hidden
      viewBox="0 0 24 24"
      width={14}
      height={14}
      className="sign"
      data-mark={of}
      data-toned={!plain}
    >
      {DRAWINGS[of]}
    </svg>
  );
}

/** How one thing stands, as its sign and its word. The word is in color too when it asks for
 *  somebody or says that something failed. */
export function Stands({ of: { mark, word } }: { of: Marked }) {
  return (
    <span className="count-stands" data-mark={mark}>
      <Sign of={mark} />
      <span>{word}</span>
    </span>
  );
}
