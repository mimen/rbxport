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
import { readFileSync, realpathSync } from "node:fs";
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

const real = (day) => {
  const at = Date.parse(`${day}T00:00:00Z`);
  return Number.isFinite(at) && new Date(at).toISOString().slice(0, 10) === day;
};

/**
 * First and last day of each row in the table whose first column is headed Date or Dates; other
 * tables hold other dates. Only the Milestone column can say a gig is off, since the notes of a
 * real one may begin with "Cancelled". A date this cannot read is an error, never a gig missed.
 */
export function gigs(ledger) {
  const lines = ledger.split("\n");
  const cells = (line) => line.split("|").slice(1).map((cell) => cell.trim());
  const top = lines.findIndex((line) => /^\|\s*Dates?\s*\|/i.test(line));
  if (top < 0) throw new Error("it has no table that starts with a Date column");
  const milestone = cells(lines[top]).findIndex((name) => /^milestone$/i.test(name));
  const found = [];
  for (let at = top + 1; lines[at]?.startsWith("|"); at++) {
    const row = cells(lines[at]);
    if (/^:?-*:?$/.test(row[0]) || /^(?:declined|lapsed|cancelled|canceled)\b/i.test(row[milestone] ?? "")) continue;
    const [, first, last = first] = /^(\d{4}-\d{2}-\d{2})(?:\s+to\s+(\d{4}-\d{2}-\d{2}))?$/.exec(row[0]) ?? [];
    if (!first || !real(first) || !real(last) || last < first) throw new Error(`the date on line ${at + 1} is not one`);
    found.push([first, last]);
  }
  return found;
}

/** Every day a page of the site puts a date on. More holds than shows costs nothing. */
export const shows = (page) => [...new Set(page.match(/\b20\d{2}-[01]\d-[0-3]\d(?!\d)/g) ?? [])].filter(real).map((day) => [day, day]);

export function heldDays(events) {
  const days = new Set();
  for (const [first, last] of events) {
    for (let day = shift(first, -BEFORE); day <= shift(last, AFTER); day = shift(day, 1)) days.add(day);
  }
  return [...days].sort();
}

// Real paths: started through a link, it must not end quietly with "go ahead".
if (process.argv[1] && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const now = process.env.RBXFORK_NOW ? new Date(process.env.RBXFORK_NOW) : new Date();
  let days;
  try {
    const events = [];
    for (const table of TABLES) {
      const text = readFileSync(join(process.env.RBXFORK_GIGS ?? VAULT, table), "utf8");
      try {
        events.push(...gigs(text));
      } catch (error) {
        throw new Error(`${table}: ${error.message}`);
      }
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
    // With --days the output goes into a file, where nobody would see why.
    (process.argv[2] === "--days" ? console.error : console.log)(`held: the gig dates could not be read (${error.message})`);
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
