import { describe, expect, it, vi } from "vitest";
import { changesNothing, createRowStore, createWarmer } from "./near";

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
  const warm = createWarmer(send, (later) => {
    run = later;
    return cancelled;
  });
  for (const track of ["1", "2", "1", "file:/x", 5]) warm(track);
  expect(cancelled).toHaveBeenCalledTimes(2);
  run();
  warm("2");
  expect(send.mock.calls).toEqual([[["2", "1"]]]);

  for (let i = 10; i < 60; i++) warm(String(i));
  run();
  expect(send.mock.calls[1]?.[0]).toHaveLength(32);
  expect(send.mock.calls[1]?.[0]?.[0]).toBe("28");
  expect(send.mock.calls[1]?.[0]?.[31]).toBe("59");
});
