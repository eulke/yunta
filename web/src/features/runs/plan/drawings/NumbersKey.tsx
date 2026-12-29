/** What the numbers alone in a drawing are: `a step of the plan`. */
export function NumbersKey({ says }: { says: string }) {
  return (
    <span>
      <span aria-hidden="true" className="plan-number">
        1
      </span>
      {says}
    </span>
  );
}
