import { useEffect, useReducer } from "react";

/** How often words such as `Checked 2 min ago` are read again: twice within the unit they count. */
const TICK_MS = 30_000;

/** The time now, for a screen that says how long ago something was. It paints as time goes by. */
export function useNow(): number {
  const [, tick] = useReducer((count: number) => count + 1, 0);
  useEffect(() => {
    const timer = setInterval(tick, TICK_MS);
    return () => clearInterval(timer);
  }, []);
  return Date.now();
}
