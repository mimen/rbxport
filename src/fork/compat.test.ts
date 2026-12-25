/** Two builds may work together only while what they exchange is the same. See `scripts/fork/shapes.mjs`. */
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { COMPAT, COMPAT_HEADER, mismatch } from "@/ipc/fork/compat";
import { STEADY_VERSION } from "@/ipc/fork/remote";
// @ts-expect-error a plain script, shared with the command line
import { compare, current, SAVED } from "../../scripts/fork/shapes.mjs";

const rust = readFileSync(join(import.meta.dirname, "../../src-tauri/src/fork/compat.rs"), "utf8");

describe("compatibility", () => {
  it("is the same number and header on both sides", () => {
    expect(rust).toContain(`pub const COMPAT: u32 = ${COMPAT};`);
    expect(rust).toContain(`pub const HEADER: &str = "${COMPAT_HEADER}";`);
  });

  it("was decided for every shape a client and a host exchange", () => {
    const { compat, ...saved } = JSON.parse(readFileSync(SAVED as string, "utf8")) as { compat: number };
    const now = (current as () => object)();
    const { breaking, added } = (compare as (a: object, b: object) => { breaking: string[]; added: string[] })(saved, now);
    if (breaking.length > 0 && compat === COMPAT) {
      throw new Error(`Builds on either side of this change would misread each other:\n  ${breaking.join("\n  ")}\n` +
        "Raise COMPAT by one in src-tauri/src/fork/compat.rs and src/ipc/fork/compat.ts, then run: node scripts/fork/shapes.mjs --save");
    }
    if (compat !== COMPAT || JSON.stringify(saved) !== JSON.stringify(now)) {
      throw new Error(`The saved shapes are out of date${added.length ? `, with safe additions:\n  ${added.join("\n  ")}` : "."}\nRun: node scripts/fork/shapes.mjs --save`);
    }
  });

  it("notices a dropped field, a new required one and a changed argument, and allows additions", () => {
    const shape = (fields: Record<string, string>, args: Record<string, string>) => ({
      commands: { list: { args, answer: "Vec<Row>" } },
      types: { Row: [{ kind: "struct", serde: [], reads: false, fields }] },
    });
    const before = shape({ id: "String" }, { from: "u32" });
    const check = compare as (a: object, b: object) => { breaking: string[]; added: string[] };
    expect(check(before, shape({}, { from: "u32" })).breaking).toEqual(["Row.id: gone, was String"]);
    expect(check(before, shape({ id: "String", name: "String" }, { from: "u32" })).breaking).toHaveLength(1);
    expect(check(before, shape({ id: "String" }, { from: "u64" })).breaking).toHaveLength(1);
    expect(check(before, shape({ id: "String", note: "Option<String>" }, { from: "u32", to: "Option<u32>" })))
      .toMatchObject({ breaking: [], added: [expect.any(String), expect.any(String)] });
    const without = (served: string[]) => ({ commands: {}, types: {}, served: new Set(served) });
    expect(check(before, without([])).breaking).toEqual(["command list is gone"]);
    expect(check(before, without(["list"])), "a client runs it itself, and an older one can still send it").toMatchObject({ breaking: [], added: [expect.any(String)] });
  });
});

describe("mismatch", () => {
  it("lets different versions with one number work together", () => {
    expect(mismatch({ version: "9.9.9", compat: COMPAT }, "1.0.0", "m5")).toBeNull();
  });

  it("names the Mac to update", () => {
    expect(mismatch({ version: "9.9.9", compat: COMPAT + 1 }, "1.0.0", "m5")).toMatch(/^Update rbxport on this Mac\./);
    expect(mismatch({ version: "0.1.0", compat: COMPAT - 1 }, "1.0.0", "m5")).toMatch(/^Update rbxport on m5\./);
    expect(mismatch({ version: "0.1.0" }, "1.0.0", "m5")).toMatch(/^Update rbxport on m5\./);
    expect(mismatch({ version: "1.0.0" }, "1.0.0", "m5")).toBeNull();
  });
});

it("goes back to the same release on both sides", () => {
  const steady = readFileSync(join(import.meta.dirname, "../../src-tauri/src/fork/steady.rs"), "utf8");
  expect(steady).toContain(`pub const VERSION: &str = "${STEADY_VERSION}";`);
  expect(STEADY_VERSION, "a published release").toMatch(/^\d+\.\d+\.\d+-fork\.\d{8}\.\d{1,4}$/);
});
