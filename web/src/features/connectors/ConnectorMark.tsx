import { Plug } from "lucide-react";
import { useState } from "react";
import type { ConnectorProgram } from "../../protocol/generated";

const marks = import.meta.glob<string>("../../../../crates/bridge-*/mark.svg", {
  eager: true,
  query: "?url",
  import: "default",
});

// An SVG loaded through an image cannot inherit the surrounding text color.
const drawings = import.meta.glob<string>("../../../../crates/bridge-*/mark.svg", {
  eager: true,
  query: "?raw",
  import: "default",
});

type MarkProps = Pick<ConnectorProgram, "name" | "publisher" | "icon_png"> & {
  size?: "compact" | "regular" | "large";
};

const sizes = {
  compact: "size-7",
  regular: "size-8 sm:size-10",
  large: "size-10 sm:size-11.5",
};

export function ConnectorMark({ name, icon_png, publisher, size = "regular" }: MarkProps) {
  const [failed, setFailed] = useState<string>();
  const native = publisher == null ? `../../../../crates/bridge-${name}/mark.svg` : undefined;
  const src = native ? marks[native] : icon_png && `data:image/png;base64,${icon_png}`;
  const ink =
    native && drawings[native]?.includes("currentColor")
      ? "[[data-theme=dark]_&]:invert dark:[:root:not([data-theme])_&]:invert"
      : "";
  return src && src !== failed ? (
    <img
      src={src}
      className={`${sizes[size]} ${ink} shrink-0 object-contain`}
      alt=""
      onError={() => setFailed(src)}
    />
  ) : (
    <Plug className={`${sizes[size]} shrink-0 text-ink-muted`} aria-hidden />
  );
}
