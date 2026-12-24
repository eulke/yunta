import { Fragment } from "react";

/** The model's words, with what stands between backticks as code. */
export function Words({ of }: { of: string }) {
  return of.split("`").map((part, position) => {
    const Part = position % 2 === 1 ? "code" : Fragment;
    // biome-ignore lint/suspicious/noArrayIndexKey: the parts of one sentence never move
    return <Part key={position}>{part}</Part>;
  });
}
