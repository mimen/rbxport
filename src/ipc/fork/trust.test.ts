/** What a client may believe about its host: that it answered, that an edit was made, that nothing changed. */
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { attemptUrl } from "../artwork";
import { COMPAT } from "./compat";

class Socket {
  static OPEN = 1;
  static all: Socket[] = [];
  readyState = 1;
  sent: string[] = [];
  onopen: () => void = () => {};
  onmessage: (message: { data: string }) => void = () => {};
  onclose: () => void = () => {};
  constructor(readonly url: URL) { Socket.all.push(this); }
  static get last() { return Socket.all.at(-1) as Socket; }
  send(text: string) { this.sent.push(text); }
  close() {}
  says(event: string, payload: unknown = null) { this.onmessage({ data: JSON.stringify({ event, payload }) }); }
}

type Answer = (url: string, init?: RequestInit) => Promise<Response>;
let host: Answer;
let reached: unknown = null;
let run = "first";
const invoked: string[] = [];

/** A window that has just loaded: `remote.ts` keeps its link, rows and watched values for its whole life. */
async function page() {
  vi.resetModules();
  const remote = await import("./remote");
  remote.setRemoteHost({ url: "http://host.example.ts.net:48650", token: "t0k" });
  return { ...remote, call: <T,>(command: string, args?: Record<string, unknown>) => remote.withRemote(() => Promise.resolve(`local ${command}` as never))<T>(command, args) };
}

beforeEach(() => {
  vi.useFakeTimers();
  const store = new Map<string, string>();
  vi.stubGlobal("localStorage", {
    getItem: (key: string) => store.get(key) ?? null,
    setItem: (key: string, value: string) => store.set(key, value),
    removeItem: (key: string) => store.delete(key),
  });
  vi.stubGlobal("window", { __TAURI_INTERNALS__: { convertFileSrc: (path: string, scheme: string) => `${scheme}://localhost/${path}` } });
  vi.stubGlobal("WebSocket", Socket);
  Socket.all.length = 0;
  invoked.length = 0;
  reached = null;
  run = "first";
  host = () => Promise.resolve(Response.json(null));
  vi.stubGlobal("fetch", (url: string, init?: RequestInit) => {
    if (url.endsWith("/forward")) return Promise.resolve(Response.json({ port: 50123 }));
    if (url.endsWith("/near/ports")) return Promise.resolve(Response.json({}));
    if (url.endsWith("/reach")) return Promise.resolve(Response.json(reached));
    if (url.endsWith("/version")) return Promise.resolve(Response.json({ version: "x", compat: COMPAT, run }));
    if (url.endsWith("/up") || url.endsWith("/gone")) return url.endsWith("/up") && reached === null ? Promise.resolve(Response.json(true)) : new Promise(() => {});
    if (url.includes("/invoke/")) invoked.push(url.split("/invoke/")[1] ?? "");
    return host(url, init);
  });
});
afterEach(() => { vi.useRealTimers(); });

/** What `near.rs` answers for a host it could not get an answer from. */
const noAnswer = () => Promise.resolve(new Response(null, { status: 502 }));

describe("a host that did not answer", () => {
  it("does not count as one that did", async () => {
    const { watchHost, call } = await page();
    let recovered = 0;
    let refuse: (response: Response) => void = () => {};
    host = () => new Promise((resolve) => { refuse = resolve; });
    const early = call("playlist_tree").catch(() => {});
    await vi.advanceTimersByTimeAsync(0);
    reached = { reason: "timedOut", message: "No answer in 3 seconds." };
    const link = watchHost(() => { recovered += 1; });
    await vi.advanceTimersByTimeAsync(0);
    expect(link?.state().status).toBe("unreachable");
    refuse(new Response(null, { status: 502 }));
    await early;
    await vi.advanceTimersByTimeAsync(0);
    expect(recovered, "the window reloads for a host that is still away").toBe(0);
    expect(link?.state().status).toBe("unreachable");
  });

  it("is checked, and named to the person", async () => {
    const { watchHost, call } = await page();
    const link = watchHost(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(link?.state().status).toBe("connected");
    host = noAnswer;
    reached = { reason: "refused", message: "Connection refused" };
    await expect(call("playlist_tree")).rejects.toMatchObject({ kind: "remote", message: expect.stringContaining("host.example.ts.net") });
    await vi.advanceTimersByTimeAsync(0);
    expect(link?.state()).toMatchObject({ status: "unreachable", reason: "refused" });
  });
});

describe("news missed while the events socket was down", () => {
  it("is made up for once it is back", async () => {
    const { remoteSubscribe, call } = await page();
    const heard: unknown[] = [];
    remoteSubscribe("library:changed", (generation) => heard.push(generation));
    await vi.advanceTimersByTimeAsync(0);
    Socket.last.onopen();
    const rows = (rating: number): Answer => (url) => {
      if (url.endsWith("open_view")) return Promise.resolve(Response.json({ viewId: 1, len: 200 }));
      if (url.endsWith("library_summary")) return Promise.resolve(Response.json({ generation: rating }));
      return Promise.resolve(Response.json(Array.from({ length: 200 }, (_, id) => ({ id, rating }))));
    };
    host = rows(1);
    await call("open_view", {});
    const first = () => call<{ rating: number }[]>("fetch_rows", { viewId: 1, offset: 0, len: 64 }).then((page) => page[0]?.rating);
    await first();
    await vi.advanceTimersByTimeAsync(0);
    expect(await first()).toBe(1);

    // The Wi-Fi drops. The library's Mac changes a rating and says so to nobody.
    Socket.last.onclose();
    host = rows(5);
    await vi.advanceTimersByTimeAsync(1000);
    expect(Socket.all).toHaveLength(2);
    Socket.last.onopen();
    await vi.advanceTimersByTimeAsync(0);
    expect(await first(), "the row as the library has it").toBe(5);
    expect(heard, "the page is told to read the library again").toEqual([5]);
  });
});

describe("a list the host dropped", () => {
  it("is opened again, since every Mac shares the host's sixteen", async () => {
    const { call } = await page();
    let next = 1;
    const open = new Map<number, string>();
    host = (url, init) => {
      const { spec, viewId } = JSON.parse((init?.body as string | undefined) ?? "{}") as { spec?: string; viewId?: number };
      if (url.endsWith("open_view")) {
        open.set(next, spec ?? "");
        return Promise.resolve(Response.json({ viewId: next++, len: 9000, gen: 4 }));
      }
      if (url.includes("/rows/")) return Promise.resolve(Response.json(null, { status: 422 }));
      if (url.endsWith("view_ids_in_range") && open.has(viewId ?? 0)) return Promise.resolve(Response.json(["7"]));
      return Promise.resolve(open.has(viewId ?? 0) ? Response.json([{ title: open.get(viewId ?? 0) }]) : Response.json({ kind: "notFound", message: "That list is no longer open. Reselect it to continue." }, { status: 422 }));
    };
    const mine = await call<{ viewId: number }>("open_view", { spec: "mine" });
    const rows = () => call("fetch_rows", { viewId: mine.viewId, offset: 8000, len: 64 });
    await expect(rows()).resolves.toEqual([{ title: "mine" }]);
    open.clear(); // Another Mac typed a search.
    await expect(Promise.all([rows(), rows()])).resolves.toEqual([[{ title: "mine" }], [{ title: "mine" }]]);
    await expect(rows()).resolves.toEqual([{ title: "mine" }]);
    expect(invoked.filter((command) => command === "open_view"), "opened again once").toHaveLength(2);
    // Select All asks for the songs' ids, not their rows.
    open.clear();
    await expect(call("view_ids_in_range", { viewId: mine.viewId, from: 0, to: 8999 })).resolves.toEqual(["7"]);
    // One that is another list by now is not passed off as the old one.
    open.clear();
    next = 50;
    const before = host;
    host = (url, init) => url.endsWith("open_view") ? Promise.resolve(Response.json({ viewId: 50, len: 9000, gen: 5 })) : before(url, init);
    await expect(rows(), "the library changed").rejects.toMatchObject({ kind: "notFound" });
  });
});

describe("a cover", () => {
  it("keeps the token when upstream asks for it again", async () => {
    const { reachHost, remoteArtworkUrl, remoteHost } = await page();
    await reachHost(remoteHost() as { url: string; token: string });
    // The library was still loading the first time. `<Artwork>` puts this behind the address it was given.
    const again = new URL(attemptUrl(remoteArtworkUrl("7") ?? "", 1));
    expect(again.searchParams.get("token")).toBe("t0k");
    expect(again.href).not.toBe(remoteArtworkUrl("7"));
  });
});

describe("a host that restarted unseen", () => {
  it("starts the window over, for its views and counts begin again", async () => {
    const { watchHost, remoteSubscribe } = await page();
    let recovered = 0;
    const link = watchHost(() => { recovered += 1; });
    remoteSubscribe("library:changed", () => {});
    await vi.advanceTimersByTimeAsync(0);
    Socket.last.onopen();
    // A short drop, and the same app there.
    Socket.last.onclose();
    await vi.advanceTimersByTimeAsync(1000);
    Socket.last.onopen();
    expect(recovered).toBe(0);
    // This Mac slept while the other one restarted into an update.
    run = "second";
    Socket.last.onclose();
    await vi.advanceTimersByTimeAsync(1000);
    expect(link?.state().status).toBe("connected");
    expect(recovered).toBe(1);
  });
});

describe("an edit", () => {
  it("carries a name of its own, so its answer can be asked for again", async () => {
    const { watchHost, call } = await page();
    watchHost(() => {});
    await vi.advanceTimersByTimeAsync(0);
    const names: (string | undefined)[] = [];
    host = (_url, init) => {
      names.push((init?.headers as Record<string, string>)["x-rbxport-once"]);
      return Promise.resolve(Response.json(null));
    };
    await call("create_playlist", { name: "x" });
    await call("create_playlist", { name: "x" });
    await call("playlist_tree");
    expect(names[0]).toMatch(/^first\.[\w-]{20,}$/);
    expect(names[1]).toMatch(/^first\./);
    expect(names[1]).not.toBe(names[0]);
    expect(names[2], "a read may simply be asked again").toBeUndefined();
  });

  it("asks for nothing the proxy on this Mac would not let a page send", async () => {
    const { watchHost, call } = await page();
    watchHost(() => {});
    await vi.advanceTimersByTimeAsync(0);
    let sent: string[] = [];
    host = (_url, init) => {
      sent = Object.keys(init?.headers as Record<string, string>);
      return Promise.resolve(Response.json(null));
    };
    await call("create_playlist", { name: "x" });
    const near = readFileSync(join(import.meta.dirname, "../../../src-tauri/src/fork/near.rs"), "utf8");
    const allowed = /ACCESS_CONTROL_ALLOW_HEADERS, "([^"]+)"/.exec(near)?.[1]?.split(", ") ?? [];
    expect(sent).toContain("x-rbxport-once");
    expect(sent.filter((header) => !allowed.includes(header)), "WebKit blocks the request").toEqual([]);
  });
});

describe("a preview", () => {
  it("is told apart from the one before, so two recordings are never joined", async () => {
    const { reachHost, remoteAudioUrl, remoteHost } = await page();
    await reachHost(remoteHost() as { url: string; token: string });
    const [a, b] = [remoteAudioUrl("7"), remoteAudioUrl("7")];
    expect(a).toMatch(/\/audio\/7\?token=t0k&play=[\w-]+$/);
    expect(a).not.toBe(b);
  });
});

describe("a stick being filled", () => {
  it("keeps its window until its report is in, though the host went and came back", async () => {
    const { watchHost, call } = await page();
    let recovered = 0;
    const link = watchHost(() => { recovered += 1; });
    await vi.advanceTimersByTimeAsync(0);
    let written = (_: Response): void => {};
    host = (url) => url.includes("usb/") ? new Promise((resolve) => { written = resolve; }) : Promise.reject(new TypeError("gone"));
    const report = call("export_playlist", { playlist: "1", destination: "/Volumes/A" });
    reached = { reason: "timedOut", message: "No answer in 3 seconds." };
    await call("playlist_tree").catch(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(link?.state().status).toBe("unreachable");
    reached = null;
    link?.check();
    await vi.advanceTimersByTimeAsync(0);
    expect(link?.state().status).toBe("connected");
    expect(recovered, "a window that starts over forgets what it asked for").toBe(0);
    written(Response.json({ skipped: ["A song"] }));
    await expect(report).resolves.toEqual({ skipped: ["A song"] });
    await vi.advanceTimersByTimeAsync(0);
    expect(recovered).toBe(1);
  });
});

describe("a watched value", () => {
  it("is never replaced by an older answer that comes late", async () => {
    const { remoteSubscribe, call } = await page();
    remoteSubscribe("library:changed", () => {});
    await vi.advanceTimersByTimeAsync(0);
    Socket.last.onopen();
    Socket.last.says("rbxfork:alive");
    let answer: (response: Response) => void = () => {};
    host = () => new Promise((resolve) => { answer = resolve; });
    const late = call("library_summary");
    await vi.advanceTimersByTimeAsync(0);
    Socket.last.says("rbxfork:state", { command: "library_summary", value: { trackCount: 2 } });
    answer(Response.json({ trackCount: 1 }));
    await late;
    await expect(call("library_summary")).resolves.toEqual({ trackCount: 2 });
  });
});

describe("where a command runs", () => {
  it("looks at a stick on the Mac it is plugged into", async () => {
    const { call } = await page();
    for (const command of [
      "inspect_device_catalogs", "recover_device_catalogs", "review_device_duplicates", "remove_device_duplicates",
      "device_catalog_backups", "backup_device_catalogs", "preview_device_catalog_restore", "restore_device_catalogs", "apply_device_playlist_migration",
      "device_library_backups", "set_device_library_backup_on_eject", "backup_device_library", "restore_device_library",
    ]) await expect(call(command, { path: "/Volumes/X" }), command).resolves.toBe(`local ${command}`);
    expect(invoked).toEqual([]);
  });

  it("leaves the library's Mac its own menus, windows, decks and updates", async () => {
    const { call } = await page();
    for (const command of ["set_keyboard_capture", "set_menu_targets", "set_update_channel", "open_missing_files", "missing_files_ready", "deck_move_loop", "deck_move_grid"]) {
      await expect(call(command, {}), command).resolves.toBe(`local ${command}`);
    }
    expect(invoked).toEqual([]);
  });
});
