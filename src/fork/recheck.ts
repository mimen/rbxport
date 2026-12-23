/** Update checks while the app stays open; upstream only checks at launch. */
import { useEffect, useRef } from "react";

export const RECHECK_MS = 60 * 60 * 1000;

export function useRecheck(on: boolean, recheck: () => void): void {
  const latest = useRef(recheck);
  useEffect(() => { latest.current = recheck; });
  useEffect(() => {
    if (!on) return;
    let timer: ReturnType<typeof setTimeout>;
    const again = () => { timer = setTimeout(() => { latest.current(); again(); }, RECHECK_MS); };
    again();
    return () => clearTimeout(timer);
  }, [on]);
}
