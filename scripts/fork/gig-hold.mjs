#!/usr/bin/env node
// No release, download or restart from 48 hours before a gig until 24 hours after it, by the
// days in Los Angeles: new code that writes sticks must never reach a Mac right before a show.
//
//   scripts/fork/gig-hold.mjs           exit 0 to go ahead; exit 75 and one line when held
//   scripts/fork/gig-hold.mjs --days    print the held days a build carries, scrambled
//
// The dates come from two tables in the vault (outside gigs, and extra holds) and from every
// show on AUF's public site, since Milad may play any of them. If one cannot be read it holds.
// This repository and its builds are public, so a build carries scrambled days and no date belongs
// here: one that is not announced goes in the vault. RBXFORK_NOW, RBXFORK_GIGS (a folder)
// and RBXFORK_SITE (a file) are for tests.
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const VAULT = join(homedir(), "Documents/milad-vault/Workspaces/Music/Sprout");
const TABLES = ["Gigs.md", "Update holds.md"];
const SITE = ["https://afternoonumbrellafriends.com/", "https://afternoonumbrellafriends.com/events"];
const BEFORE = 2, AFTER = 1;

const DAY = 86_400_000;
const shift = (day, by) => new Date(Date.parse(`${day}T00:00:00Z`) + by * DAY).toISOString().slice(0, 10);
export const dayIn = (now) => new Intl.DateTimeFormat("en-CA", { timeZone: "America/Los_Angeles" }).format(now);
/** Must match `gigHold.ts`. It keeps a date from being read at a glance, not from being worked out. */
export function mark(day) {
  let a = 0x811c9dc5, b = 0x1b873593;
  for (const c of `rbxport gig hold ${day}`) {
    a = Math.imul(a ^ c.charCodeAt(0), 0x01000193) >>> 0;
    b = Math.imul(b ^ c.charCodeAt(0), 0x85ebca6b) >>> 0;
  }
  return `${a.toString(16)}-${b.toString(16)}`;
}

/** First and last day of each row that begins with a date. A lapsed or declined one is no gig. */
export function gigs(ledger) {
  return ledger.split("\n").flatMap((row) => {
    const found = /^\|\s*(\d{4}-\d{2}-\d{2})(?:\s+to\s+(\d{4}-\d{2}-\d{2}))?\s*\|/.exec(row);
    return found && !/\|\s*(?:declined|lapsed|cancelled)\b/i.test(row) ? [[found[1], found[2] ?? found[1]]] : [];
  });
}

/** Every day a page of the site puts a date on. More holds than shows costs nothing. */
export const shows = (page) => [...new Set(page.match(/\b20\d{2}-[01]\d-[0-3]\d(?!\d)/g) ?? [])].map((day) => [day, day]);

export function heldDays(events) {
  const days = new Set();
  for (const [first, last] of events) {
    for (let day = shift(first, -BEFORE); day <= shift(last, AFTER); day = shift(day, 1)) days.add(day);
  }
  return [...days].sort();
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const now = process.env.RBXFORK_NOW ? new Date(process.env.RBXFORK_NOW) : new Date();
  let days;
  try {
    const events = [];
    for (const table of TABLES) {
      const found = gigs(readFileSync(join(process.env.RBXFORK_GIGS ?? VAULT, table), "utf8"));
      if (found.length === 0) throw new Error(`no date in ${table}`);
      events.push(...found);
    }
    const pages = process.env.RBXFORK_SITE ? [readFileSync(process.env.RBXFORK_SITE, "utf8")]
      : await Promise.all(SITE.map(async (url) => {
        const response = await fetch(url, { signal: AbortSignal.timeout(20_000) });
        if (!response.ok) throw new Error(`${url} answered ${response.status}`);
        return response.text();
      }));
    const listed = pages.flatMap(shows);
    if (listed.length === 0) throw new Error("no show on AUF's site");
    days = heldDays([...events, ...listed]);
  } catch (error) {
    console.log(`held: the gig dates could not be read (${error.message})`);
    process.exit(75);
  }
  const today = dayIn(now);
  if (process.argv[2] === "--days") console.log(JSON.stringify(days.filter((day) => day >= today).map(mark)));
  else if (days.includes(today)) {
    let until = today;
    while (days.includes(until)) until = shift(until, 1);
    console.log(`held for a gig until ${until}`);
    process.exit(75);
  } else console.log("no gig near");
}
