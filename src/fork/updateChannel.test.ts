import { describe, expect, it } from "vitest";

import { channelAllows, isPrerelease } from "@/lib/updateChannel";

describe("fork build update channel", () => {
  it("treats -fork builds as stable releases and keeps upstream nightlies as prereleases", () => {
    expect(isPrerelease("1.14.1-fork.20261224.1948")).toBe(false);
    expect(channelAllows("stable", "1.14.1-fork.20261224.1948")).toBe(true);
    expect(channelAllows("nightly", "1.14.1-fork.20261224.1948")).toBe(true);
    expect(isPrerelease("1.14.1-nightly.202612250300")).toBe(true);
    expect(channelAllows("stable", "1.14.1-nightly.202612250300")).toBe(false);
  });
});
