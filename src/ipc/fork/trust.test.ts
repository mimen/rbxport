/** What a client may believe about its host: that it answered, that an edit was made, that nothing changed. */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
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
  host = () => Promise.resolve(Response.json(null));
  vi.stubGlobal("fetch", (url: string, init?: RequestInit) => {
    if (url.endsWith("/forward")) return Promise.resolve(Response.json({ port: 50123 }));
    if (url.endsWith("/reach")) return Promise.resolve(Response.json(reached));
    if (url.endsWith("/version")) return Promise.resolve(Response.json({ version: "x", compat: COMPAT }));
    if (url.endsWith("/up") || url.endsWith("/gone")) return url.endsWith("/up") && reached === null ? Promise.resolve(Response.json(true)) : new Promise(() => {});
    if (url.includes("/invoke/")) invoked.push(url.split("/invoke/")[1] ?? "");
    return host(url, init);
  });
});
afterEach(() => { vi.useRealTimers(); });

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
