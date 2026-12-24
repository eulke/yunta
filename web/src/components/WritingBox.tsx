import { type ComponentProps, type ReactNode, useLayoutEffect, useRef } from "react";
import "./WritingBox.css";

/**
 * The box a person writes to a run in: a run begins in it, and while the run is live it is how
 * they talk to its agents. Both screens share it, so the browser can carry it from one to the
 * other when the run starts.
 */
export function WritingBox({ label, children }: { label: string; children: ReactNode }) {
  return (
    <section className="writing-box" aria-label={label}>
      {children}
    </section>
  );
}

/** A text of the box, as tall as what it holds up to where it scrolls. */
export function GrowingText({
  className = "",
  value,
  ref,
  ...rest
}: ComponentProps<"textarea"> & { value: string }) {
  const own = useRef<HTMLTextAreaElement | null>(null);
  // biome-ignore lint/correctness/useExhaustiveDependencies: the height follows the text it holds
  useLayoutEffect(() => {
    const text = own.current;
    if (!text) return;
    const grow = () => {
      text.style.height = "auto";
      text.style.height = `${text.scrollHeight}px`;
    };
    grow();
    window.addEventListener("resize", grow);
    return () => window.removeEventListener("resize", grow);
  }, [value]);
  return (
    <textarea
      rows={1}
      {...rest}
      ref={(text) => {
        own.current = text;
        if (typeof ref === "function") ref(text);
        else if (ref) ref.current = text;
      }}
      value={value}
      className={`growing-text ${className}`}
    />
  );
}
