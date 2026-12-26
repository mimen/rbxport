/** The answers upstream's page polls for come from the events socket, not from requests. */
import { beforeAll, beforeEach, expect, it, vi } from "vitest";
import { remoteSubscribe, setRemoteHost, withRemote } from "./remote";

const store = new Map<string, string>();
vi.stubGlobal("localStorage", {
  getItem: (key: string) => store.get(key) ?? null,
  setItem: (key: string, value: string) => store.set(key, value),
  removeItem: (key: string) => store.delete(key),
});
vi.stubGlobal("window", { __TAURI_INTERNALS__: { convertFileSrc: (path: string, scheme: string) => `${scheme}://localhost/${path}` } });

class Socket {
  static OPEN = 1;
  static last: Socket;
  readyState = 1;
  sent: string[] = [];
  onopen: () => void = () => {};
  onmessage: (message: { data: string }) => void = () => {};
  onclose: () => void = () => {};
  constructor(readonly url: URL) { Socket.last = this; }
  send(text: string) { this.sent.push(text); }
  close() {}
  says(event: string, payload: unknown = null) { this.onmessage({ data: JSON.stringify({ event, payload }) }); }
}
vi.stubGlobal("WebSocket", Socket);

const asked: string[] = [];
let summary = { trackCount: 1 };
vi.stubGlobal("fetch", vi.fn((url: string) => {
  if (url.endsWith("/forward")) return Promise.resolve(Response.json({ port: 50123 }));
  if (url.endsWith("/near/ports")) return Promise.resolve(Response.json({}));
  if (!url.includes("/invoke/")) return new Promise(() => {});
  asked.push(url.split("/invoke/")[1] ?? "");
  return Promise.resolve(Response.json(url.endsWith("library_summary") ? summary : null));
}));
const call = (command: string) => withRemote(() => Promise.reject(new Error("local")))(command);

beforeAll(async () => {
  vi.useFakeTimers();
  setRemoteHost({ url: "http://host.example.ts.net:48650", token: "t0k" });
  remoteSubscribe("library:changed", () => {});
  await vi.advanceTimersByTimeAsync(0);
  Socket.last.onopen();
});
beforeEach(() => { asked.length = 0; });

it("names its compatibility number and asks to be told", () => {
  expect(Socket.last.url.searchParams.get("c")).toBe("1");
  expect(Socket.last.sent).toContain('{"watch":true}');
});

it("asks a host that does not push every time", async () => {
  await call("library_summary");
  await call("library_summary");
  expect(asked).toHaveLength(2);
});

it("answers polls from what the host pushed", async () => {
  Socket.last.says("rbxfork:alive");
  Socket.last.says("rbxfork:state", { command: "library_summary", value: { trackCount: 5 } });
  Socket.last.says("rbxfork:state", { command: "backup_progress", value: { running: false } });
  for (let i = 0; i < 50; i++) await call("backup_progress");
  await expect(call("library_summary")).resolves.toEqual({ trackCount: 5 });
  expect(asked).toEqual([]);
});

it("asks again after an edit here or a change to the library", async () => {
  summary = { trackCount: 6 };
  await call("create_playlist");
  await expect(call("library_summary")).resolves.toEqual({ trackCount: 6 });
  summary = { trackCount: 7 };
  Socket.last.says("library:changed", 3);
  await expect(call("library_summary")).resolves.toEqual({ trackCount: 7 });
  await call("library_summary");
  expect(asked).toEqual(["create_playlist", "library_summary", "library_summary"]);
});

it("stops trusting a host that has gone silent", async () => {
  Socket.last.says("rbxfork:alive");
  await vi.advanceTimersByTimeAsync(25_000);
  await call("library_summary");
  await call("library_summary");
  expect(asked).toHaveLength(2);
});
