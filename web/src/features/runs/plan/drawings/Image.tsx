/**
 * A drawing an agent made. It is an image and never a part of the page: what is in it runs nothing,
 * loads nothing and reaches nothing.
 */
export function Image({ svg, says }: { svg: string; says: string }) {
  return (
    <img
      className="plan-image"
      src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`}
      alt={says}
    />
  );
}
