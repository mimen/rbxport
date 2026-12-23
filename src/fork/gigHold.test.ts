import { expect, it } from "vitest";
// @ts-expect-error a plain script, shared with the command line
import { gigs, heldDays, mark, shows } from "../../scripts/fork/gig-hold.mjs";
import { inGigHold } from "./gigHold";

const ledger = `| Date | Gig | City | Milestone | Notes |
|---|---|---|---|---|
| | A past one | | paid | |
| 2026-12-31 to 2027-01-01 | New Year | W | | |
| 2027-01-31 | One | X | confirmed | Cancelled the hotel, not the gig |
| 2027-04-30 to 2027-05-03 | Two | Y | invited | |
| 2027-06-10 | Three | Z | declined, too far | |

## Listeners

| Window | Listeners |
|---|---|
| 2027-07-01 to 2027-07-28 | 5 |`;
const days = heldDays(gigs(ledger)) as string[];
const marks = days.map(mark as (day: string) => string);

it("reads the gig table alone, and only its milestone says a gig is off", () => {
  expect(gigs(ledger)).toEqual([["2026-12-31", "2027-01-01"], ["2027-01-31", "2027-01-31"], ["2027-04-30", "2027-05-03"]]);
});

it("holds from two days before until the day after", () => {
  expect(days.filter((day) => day.startsWith("2027-0") && day < "2027-03")).toEqual(["2027-01-01", "2027-01-02", "2027-01-29", "2027-01-30", "2027-01-31", "2027-02-01"]);
  expect(days).toContain("2027-05-04");
  expect(days).not.toContain("2027-06-10");
});

it.each([
  ["2026-12-29T07:59:59Z", false], // Dec 28, 11:59 PM in Los Angeles
  ["2026-12-29T08:00:00Z", true],
  ["2026-12-31T20:00:00Z", true],
  ["2027-01-03T07:59:59Z", true],
  ["2027-01-03T08:00:00Z", false],
  ["2027-05-05T06:59:59Z", true], // summer time
  ["2027-05-05T07:00:00Z", false],
])("at %s the app is held: %s", (now, held) => {
  expect(inGigHold(new Date(now), marks)).toBe(held);
});

it("reads each show's day from the site once", () => {
  expect(shows('<time datetime="2027-01-16">Jan 16</time><a href="/e/2027-01-16"></a> 2027-03-18T20:00')).toEqual([["2027-01-16", "2027-01-16"], ["2027-03-18", "2027-03-18"]]);
});

it("skips a day the calendar does not have, and keeps the rest", () => {
  expect(shows("2027-02-31 2027-00-10 2027-01-16")).toEqual([["2027-01-16", "2027-01-16"]]);
});

it("takes a table with no gigs yet, and refuses one it cannot read", () => {
  const table = (date: string) => `| Dates | Why |\n|---|---|\n${date && `| ${date} | x |`}`;
  expect(gigs(table(""))).toEqual([]);
  for (const date of ["Jan 31", "2027-02-31", "2027-05-03 to 2027-04-30"]) expect(() => gigs(table(date)) as unknown, date).toThrow("line 3");
  expect(() => gigs("| Window |\n|---|\n| 2027-01-01 |") as unknown).toThrow("no table");
});
