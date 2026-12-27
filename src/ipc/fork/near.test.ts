import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it, vi } from "vitest";
import { changesNothing, createRowStore, createWarmer } from "./near";
import { ROUTES } from "./remote";

const settled = () => new Promise((resolve) => { setTimeout(resolve, 0); });

function library(len: number) {
  const get = vi.fn((path: string) => {
    const query = new URL(path, "http://x").searchParams;
    const [from, count] = [Number(query.get("from")), Number(query.get("len"))];
    return Promise.resolve(Response.json(Array.from({ length: count }, (_, i) => ({ id: String(from + i), columns: query.get("columns") }))));
  });
  const store = createRowStore(get);
  store.opened(3, len);
  return { get, store };
}

describe("commands that change nothing", () => {
  // Every command the client may send to the host, by `lib.rs`.
  const lib = readFileSync(join(import.meta.dirname, "../../../src-tauri/src/lib.rs"), "utf8");
  const start = lib.indexOf("generate_handler![") + "generate_handler![".length;
  const hosts = lib.slice(start, lib.indexOf("]", start)).split("\n")
    .map((line) => (line.split("//")[0] ?? "").trim().replace(/,$/, "").split("::").pop() ?? "").filter((name) => name && !(name in ROUTES));

  it("are never edits", () => {
    const edit = /^(?:set|add|remove|delete|create|move|rename|put|clear|reset|write|save|undo|redo|edit|merge|convert|reorder|sort|analyse|relocate|start|stop|cancel|switch|use|reload|record|disable|back_up)_|^grid_(?:edit|undo|redo|lock)$/;
    expect(hosts.filter((name) => edit.test(name)).length).toBeGreaterThan(50);
    expect(hosts.filter((name) => edit.test(name) && changesNothing(name))).toEqual([]);
  });

  it("include every look a click or a panel takes, or each one drops the rows on screen", () => {
    const looks = ["selection_my_tags", "track_lookups", "grid_state", "track_vocals", "filter_values", "playlist_duplicates", "playlist_deletion_context",
      "played_tracks", "smart_rule", "library_problem", "analysis_stages", "unanalysed_tracks", "relocation_targets", "track_details", "track_waveform"];
    expect(looks.filter((name) => !hosts.includes(name))).toEqual([]);
    expect(looks.filter((name) => !changesNothing(name))).toEqual([]);
  });
});

describe("held rows", () => {
  it("holds a whole list after the first page is asked for", async () => {
    const { get, store } = library(5000);
    expect(store.rows(3, 0, 64, ["genre"])).toBeNull();
    await settled();
    expect(get).toHaveBeenCalledTimes(3);
    const rows = store.rows(3, 2040, 64, ["genre"]) as { id: string; columns: string }[];
    expect(rows.map((row) => row.id)).toEqual(Array.from({ length: 64 }, (_, i) => String(2040 + i)));
    expect(rows[0]?.columns).toBe("genre");
    expect(store.rows(3, 4992, 64, ["genre"])).toHaveLength(8);
  });

  it("starts again for other columns, and forgets after an edit", async () => {
    const { store } = library(3000);
    store.rows(3, 0, 64, []);
    await settled();
    expect(store.rows(3, 0, 64, [])).toHaveLength(64);
    expect(store.rows(3, 0, 64, ["genre"])).toBeNull();
    await settled();
    expect(store.rows(3, 0, 64, ["genre"])).toHaveLength(64);
    store.forget();
    expect(store.rows(3, 0, 64, ["genre"])).toBeNull();
  });

  it("never keeps rows that arrive after an edit", async () => {
    let answer: (response: Response) => void = () => {};
    const store = createRowStore(() => new Promise((resolve) => { answer = resolve; }));
    store.opened(1, 2000);
    store.rows(1, 0, 64, []);
    store.forget();
    store.opened(1, 2000);
    answer(Response.json([{ id: "old" }]));
    await settled();
    expect(store.rows(1, 0, 1, [])).toBeNull();
  });

  it("draws the first screen with the whole list, but does not wait long for it", async () => {
    let answer: (response: Response) => void = () => {};
    const store = createRowStore(() => new Promise((resolve) => { answer = resolve; }));
    store.opened(1, 1200);
    const first = store.coming(1, 0, 64, []);
    const next = store.coming(1, 64, 64, []);
    await settled();
    answer(Response.json(Array.from({ length: 1200 }, (_, i) => ({ id: String(i) }))));
    expect(await first).toHaveLength(64);
    expect((await next)?.[0]).toEqual({ id: "64" });
    expect(await store.coming(1, 1100, 64, [])).toHaveLength(64);

    store.opened(2, 1200);
    const began = Date.now();
    expect(await store.coming(2, 0, 64, [])).toBeNull();
    expect(Date.now() - began).toBeGreaterThan(300);
    const later = Date.now();
    expect(await store.coming(2, 900, 64, [])).toBeNull();
    expect(Date.now() - later).toBeLessThan(100);
  });

  it("asks page by page at once when the list cannot come", async () => {
    const store = createRowStore(() => Promise.resolve(new Response(null, { status: 404 })));
    store.opened(1, 9000);
    const began = Date.now();
    expect(await store.coming(1, 0, 64, [])).toBeNull();
    expect(Date.now() - began).toBeLessThan(100);
  });

  it("leaves an older host to answer page by page", async () => {
    const get = vi.fn(() => Promise.resolve(new Response(null, { status: 404 })));
    const store = createRowStore(get);
    store.opened(1, 9000);
    store.rows(1, 0, 64, []);
    await settled();
    expect(store.rows(1, 0, 64, [])).toBeNull();
    expect(get.mock.calls.length).toBeLessThanOrEqual(2);
  });
});

it("tells reads from edits", () => {
  for (const read of ["open_view", "fetch_rows", "track_waveform", "track_details", "playlist_tree", "any_analysis_locked"]) expect(changesNothing(read), read).toBe(true);
  for (const edit of ["set_track_field", "create_playlist", "add_tracks_to_playlist", "analyse_track", "relocate_track", "undo", "reload_library", "track_rate"]) expect(changesNothing(edit), edit).toBe(false);
});

it("names each song on screen once, after scrolling settles, capped to one view", () => {
  const send = vi.fn();
  let run: () => void = () => {};
  const cancelled = vi.fn();
  const warm = createWarmer(send, undefined, (later) => {
    run = later;
    return cancelled;
  });
  for (const track of ["1", "2", "1", "file:/x", 5]) warm(track);
  expect(cancelled).toHaveBeenCalledTimes(2);
  run();
  warm("2");
  expect(send.mock.calls).toEqual([[["2", "1"]]]);

  // 28 rows on screen and 15 kept ready below them, as the judge's window has it. The top ones count most.
  const screen = Array.from({ length: 43 }, (_, i) => String(100 + i));
  screen.forEach(warm);
  run();
  expect(send.mock.calls[1]?.[0]).toEqual(screen);

  for (let i = 200; i < 350; i++) warm(String(i));
  run();
  expect(send.mock.calls[2]?.[0]).toEqual(Array.from({ length: 96 }, (_, i) => String(254 + i)));
});

it("names a screen again once the list came back to it, because the forward has dropped it by then", () => {
  const send = vi.fn();
  let run: () => void = () => {};
  const warm = createWarmer(send, undefined, (later) => {
    run = later;
    return () => {};
  });
  const rows = (from: number, count: number) => Array.from({ length: count }, (_, i) => String(from + i));
  const top = rows(0, 40);
  for (const screen of [top, rows(500, 40), rows(900, 40)]) {
    screen.forEach(warm);
    run();
  }
  // The last two screens and part of the first are still in hand there.
  top.forEach(warm);
  run();
  expect(send.mock.calls[3]?.[0]).toEqual(rows(0, 24));
});
