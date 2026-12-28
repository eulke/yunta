import { PlainText } from "../PlainText";

/** A heading over what a plan lists. Nothing when it lists nothing. */
export function PlainItems({
  title,
  items,
  code = false,
}: {
  title: string;
  items: readonly string[];
  /** Each is a path or a name of the code. */
  code?: boolean;
}) {
  if (items.length === 0) return null;
  return (
    <section>
      <h3>{title}</h3>
      <ul className="run-items plan-items">
        {items.map((item) => (
          <li key={item}>{code ? <code>{item}</code> : <PlainText text={item} />}</li>
        ))}
      </ul>
    </section>
  );
}
