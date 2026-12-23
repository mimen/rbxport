/**
 * Whether today is held for a gig, when the app neither fetches an update
 * nor restarts into one by itself. `release.sh` writes the held days into
 * `heldDays.json`, scrambled because builds are public
 * (`scripts/fork/gig-hold.mjs`, whose `mark` this must match).
 */
import held from "./heldDays.json";

const today = (now: Date) => new Intl.DateTimeFormat("en-CA", { timeZone: "America/Los_Angeles" }).format(now);

function mark(day: string): string {
  let a = 0x811c9dc5, b = 0x1b873593;
  for (const c of `rbxport gig hold ${day}`) {
    a = Math.imul(a ^ c.charCodeAt(0), 0x01000193) >>> 0;
    b = Math.imul(b ^ c.charCodeAt(0), 0x85ebca6b) >>> 0;
  }
  return `${a.toString(16)}-${b.toString(16)}`;
}

export const inGigHold = (now = new Date(), days: readonly string[] = held): boolean => days.includes(mark(today(now)));
