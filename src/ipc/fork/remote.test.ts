import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { IpcError } from "../invoke";
import { COMPAT } from "./compat";
import { BUILD_VERSION, checkHost, isHostEvent, NO_ESTIMATE_NOTE, reachHost, remoteArtworkUrl, remoteAudioUrl, remoteHost, remoteSoundUrl, setRemoteHost, watchHost, withRemote } from "./remote";

const store = new Map<string, string>();
vi.stubGlobal("localStorage", {
  getItem: (key: string) => store.get(key) ?? null,
  setItem: (key: string, value: string) => store.set(key, value),
  removeItem: (key: string) => store.delete(key),
});
vi.stubGlobal("window", { __TAURI_INTERNALS__: { convertFileSrc: (path: string, scheme: string) => `${scheme}://localhost/${path}` } });
const FORWARD = "rbxfork://localhost/forward";
const REACH = "rbxfork://localhost/reach";
const fetch = vi.fn<(url: string, init?: RequestInit) => Promise<Response>>();
const isLocal = (url: string) => url === FORWARD || url.endsWith("/near/ports");
const forward = (url: string, init?: RequestInit) =>
  isLocal(url) ? Promise.resolve(Response.json(url === FORWARD ? { port: 50123 } : {})) : Promise.reject(new Error(`unexpected fetch ${url} ${init?.method}`));
fetch.mockImplementation(forward);
vi.stubGlobal("fetch", fetch);
/** The host's next answer; the forward is answered by `forward`. */
const hostAnswers = (answer: () => Promise<Response>) =>
  fetch.mockImplementation((url, init) => (isLocal(url) ? forward(url, init) : answer()));
const ran: string[] = [];
const local = <T,>(command: string): Promise<T> => {
  ran.push(command);
  return Promise.resolve(`local ${command}` as T);
};

beforeEach(() => setRemoteHost({ url: "http://host.example.ts.net:48650/", token: "t0k" }));
afterEach(() => {
  store.clear();
  fetch.mockReset();
  fetch.mockImplementation(forward);
  ran.length = 0;
});

it("has the songs on screen fetched ahead while waveforms of rows long scrolled past are still asked for", async () => {
  hostAnswers(() => Promise.resolve(new Response(new Uint8Array(1))));
  await reachHost({ url: "http://host.example.ts.net:48650", token: "t0k" });
  const cover = (id: string) => ({ src: `${remoteArtworkUrl(id) ?? ""}?retry=1` });
  ["1", "2", "3"].forEach(cover);
  vi.stubGlobal("document", { images: [{ src: "data:," }, ...["7", "8", "7"].map(cover)] });
  const invoke = withRemote(local);
  for (let at = 0; at < 1500; at += 40) setTimeout(() => { void invoke("track_waveform", { trackId: "1" }); }, at);
  const told = () => fetch.mock.calls.filter(([url]) => url.endsWith("/near/warm")).map(([, init]) => (JSON.parse(init?.body as string) as { tracks: string[] }).tracks);
  await vi.waitFor(() => { expect(told()).toEqual([["7", "8"]]); }, { timeout: 1000 });
  vi.stubGlobal("document", undefined);
});

describe("withRemote", () => {
  it("is upstream's own invoke with no host set", () => {
    setRemoteHost(null);
    expect(withRemote(local)).toBe(local);
    expect(isHostEvent("library:changed")).toBe(false);
  });

  it("sends a library command to the host with the token and build", async () => {
    hostAnswers(() => Promise.resolve(Response.json([{ id: "1" }])));
    await expect(withRemote(local)("playlist_tree", { a: 1 })).resolves.toEqual([{ id: "1" }]);
    const [url, init] = fetch.mock.calls.find(([called]) => !isLocal(called)) ?? [];
    expect(url).toBe("http://127.0.0.1:50123/invoke/playlist_tree");
    expect(init?.body).toBe('{"a":1}');
    expect(init?.headers).toMatchObject({ authorization: "Bearer t0k", "x-rbxport-version": BUILD_VERSION, "x-rbxport-compat": String(COMPAT) });
    expect(ran).toEqual([]);
  });

  it("asks for macOS permissions on this Mac, not the host", async () => {
    for (const command of ["permissions_wanted", "request_permission", "open_permission_settings"]) await withRemote(local)(command);
    expect(ran).toEqual(["permissions_wanted", "request_permission", "open_permission_settings"]);
  });

  it("hands back raw bytes as an ArrayBuffer", async () => {
    hostAnswers(() => Promise.resolve(new Response(new Uint8Array([1, 2, 3]), { headers: { "content-type": "application/octet-stream" } })));
    const bytes = await withRemote(local)<ArrayBuffer>("track_waveform", {});
    expect([...new Uint8Array(bytes)]).toEqual([1, 2, 3]);
  });

  it("keeps the host's own refusal, kind and all", async () => {
    hostAnswers(() => Promise.resolve(Response.json({ kind: "readOnly", message: "rekordbox is running." }, { status: 422 })));
    const call = withRemote(local)("create_playlist", { name: "x" });
    await expect(call).rejects.toBeInstanceOf(IpcError);
    await expect(call).rejects.toMatchObject({ kind: "readOnly", message: "rekordbox is running." });
  });

  it("runs window and update commands here, and refuses what only the host can do", async () => {
    await expect(withRemote(local)("check_for_update")).resolves.toBe("local check_for_update");
    await expect(withRemote(local)("import_usb", { path: "/Volumes/X" })).rejects.toMatchObject({ kind: "hostOnly" });
    await expect(withRemote(local)("device_playlist_edit", {})).rejects.toMatchObject({ kind: "hostOnly" });
    expect(fetch).not.toHaveBeenCalled();
  });

  it("says when the host cannot be reached", async () => {
    hostAnswers(() => Promise.reject(new TypeError("Load failed")));
    await expect(withRemote(local)("playlist_tree")).rejects.toMatchObject({ kind: "remote", message: expect.stringContaining("host.example.ts.net") });
  });
});

describe("a stick on this machine", () => {
  const USB = "rbxfork://localhost/usb/";

  it("lists, ejects and reads its sticks here", async () => {
    for (const command of ["list_devices", "eject_device", "format_device", "cancel_export", "export_progress", "device_settings", "open_sync_window"]) {
      await expect(withRemote(local)(command, { path: "/Volumes/X" })).resolves.toBe(`local ${command}`);
    }
    expect(fetch).not.toHaveBeenCalled();
  });

  it("writes host tracks to a stick here, with the host named for usb.rs", async () => {
    fetch.mockImplementation(() => Promise.resolve(Response.json([{ path: "/Volumes/X", ejected: false }])));
    const args = { playlists: ["5"], destinations: ["/Volumes/X"], ejectAfterSync: true };
    await expect(withRemote(local)("sync_devices", args)).resolves.toEqual([{ path: "/Volumes/X", ejected: false }]);
    const [url, init] = fetch.mock.calls[0] ?? [];
    expect(url).toBe(`${USB}sync_devices`);
    expect(JSON.parse(init?.body as string)).toEqual({ host: { url: "http://host.example.ts.net:48650", token: "t0k" }, args });
    expect(ran).toEqual([]);
  });

  it("routes each export entry point and the stick's sync state through usb.rs", async () => {
    fetch.mockImplementation(() => Promise.resolve(Response.json({})));
    for (const command of ["export_playlist", "export_tracks_to_device", "device_sync_state"]) await withRemote(local)(command, {});
    expect(fetch.mock.calls.map(([url]) => url)).toEqual(["export_playlist", "export_tracks_to_device", "device_sync_state"].map((c) => `${USB}${c}`));
  });

  it("keeps an export's own refusal", async () => {
    fetch.mockImplementation(() => Promise.resolve(Response.json({ kind: "cancelled", message: "Export cancelled." }, { status: 422 })));
    const call = withRemote(local)("export_playlist", { playlist: "5", destination: "/Volumes/X" });
    await expect(call).rejects.toBeInstanceOf(IpcError);
    await expect(call).rejects.toMatchObject({ kind: "cancelled", message: "Export cancelled." });
  });

  it("gives every stick no space estimate, without asking anyone", async () => {
    const found = await withRemote(local)<{ path: string; error: string; unknownSize: boolean }[]>("estimate_sync", { playlists: ["5"], destinations: ["/Volumes/A", "/Volumes/B"] });
    expect(found.map((e) => [e.path, e.error, e.unknownSize])).toEqual([["/Volumes/A", NO_ESTIMATE_NOTE, true], ["/Volumes/B", NO_ESTIMATE_NOTE, true]]);
    expect(fetch).not.toHaveBeenCalled();
    expect(ran).toEqual([]);
  });

  it("hears its own export and device events", () => {
    for (const event of ["export:progress", "export:done", "sync:progress", "devices:changed"]) expect(isHostEvent(event)).toBe(false);
    expect(isHostEvent("import:progress")).toBe(true);
  });
});

describe("the forward", () => {
  it("asks for one local port per host, by its Tailscale name and port", async () => {
    const host = remoteHost();
    if (!host) throw new Error("no host set");
    await expect(reachHost(host)).resolves.toBe("http://127.0.0.1:50123");
    await reachHost(host);
    const asked = fetch.mock.calls.filter(([url]) => url === FORWARD);
    expect(asked.length).toBeLessThanOrEqual(1);
    expect(asked.every(([, init]) => init?.body === '{"host":"host.example.ts.net","port":48650}')).toBe(true);
  });

  it("loads covers from a port of their own, so they hold up neither calls nor sound", async () => {
    const host = { url: "http://other.example.ts.net:48650", token: "t0k" };
    fetch.mockImplementation((url) => Promise.resolve(Response.json(url === FORWARD ? { port: 50200 } : { sound: 50201, covers: 50202 })));
    setRemoteHost(host);
    await expect(reachHost(host)).resolves.toBe("http://127.0.0.1:50200");
    expect(fetch).toHaveBeenCalledWith("http://127.0.0.1:50200/near/ports");
    expect(remoteArtworkUrl("42")).toBe("http://127.0.0.1:50202/artwork/42?token=t0k&again=");
    expect(remoteSoundUrl("42")).toContain("http://127.0.0.1:50201/sound/42?token=t0k&play=");
    expect(remoteAudioUrl("42")).toContain("http://127.0.0.1:50201/audio/42?token=t0k&play=");
  });

  it("passes on the forward's refusal", async () => {
    const host = { url: "http://not-a-tailnet.example:48650", token: "t" };
    fetch.mockImplementation(() => Promise.resolve(Response.json({ kind: "remote", message: "not a Tailscale name" }, { status: 400 })));
    await expect(reachHost(host)).rejects.toMatchObject({ kind: "remote", message: "not a Tailscale name" });
  });
});

describe("media and events", () => {
  it("loads artwork from the host, and only for library ids", async () => {
    const host = remoteHost();
    if (host) await reachHost(host);
    expect(remoteArtworkUrl("42")).toBe("http://127.0.0.1:50123/artwork/42?token=t0k&again=");
    expect(remoteArtworkUrl("file:/etc/passwd")).toBeUndefined();
  });

  it("takes library events from the host and window events from here", () => {
    expect(isHostEvent("library:changed")).toBe(true);
    expect(isHostEvent("menu")).toBe(false);
  });
});

describe("checking the host", () => {
  const host = { url: "http://host.example.ts.net:48650", token: "t0k" };
  /** The forward's check answers `reached`, and the host's `/version` answers `version`. */
  const answers = (reached: unknown, version?: () => Promise<Response>) =>
    fetch.mockImplementation((url, init) => {
      if (url === FORWARD) return forward(url, init);
      if (url === REACH) return Promise.resolve(Response.json(reached));
      return version ? version() : Promise.reject(new Error(`unexpected fetch ${url}`));
    });

  it("passes when the host answers with this build", async () => {
    answers(null, () => Promise.resolve(Response.json({ version: BUILD_VERSION })));
    await expect(checkHost(host)).resolves.toEqual({ ok: true });
    const reach = fetch.mock.calls.find(([url]) => url === REACH);
    expect(reach?.[1]?.body).toBe('{"host":"host.example.ts.net","port":48650}');
  });

  it("names a refused or silent connection as the forward saw it", async () => {
    answers({ reason: "timedOut", message: "No answer in 3 seconds." });
    await expect(checkHost(host)).resolves.toEqual({ ok: false, reason: "timedOut", message: "No answer in 3 seconds." });
    expect(fetch.mock.calls.some(([url]) => String(url).includes("/version"))).toBe(false);
  });

  it("names a refused token and another build", async () => {
    answers(null, () => Promise.resolve(Response.json({ kind: "unauthorized", message: "The host refused the token." }, { status: 401 })));
    await expect(checkHost(host)).resolves.toMatchObject({ ok: false, reason: "tokenRefused" });
    answers(null, () => Promise.resolve(Response.json({ version: "0.0.1" })));
    await expect(checkHost(host)).resolves.toMatchObject({ ok: false, reason: "versionMismatch", message: expect.stringMatching(/^Update rbxport on host\..*0\.0\.1/) });
    answers(null, () => Promise.resolve(Response.json({ version: "9.9.9", compat: COMPAT })));
    await expect(checkHost(host)).resolves.toEqual({ ok: true });
    answers(null, () => Promise.resolve(Response.json({ version: "9.9.9", compat: COMPAT + 1 })));
    await expect(checkHost(host)).resolves.toMatchObject({ reason: "versionMismatch", message: expect.stringMatching(/^Update rbxport on this Mac\./) });
  });

  it("checks when a request to the host fails", async () => {
    answers(null, () => Promise.resolve(Response.json({ version: BUILD_VERSION })));
    const link = watchHost(() => {});
    await vi.waitFor(() => expect(link?.state().status).toBe("connected"));
    answers({ reason: "refused", message: "Connection refused" });
    await expect(withRemote(local)("playlist_tree")).rejects.toMatchObject({ kind: "remote" });
    await vi.waitFor(() => expect(link?.state()).toMatchObject({ status: "unreachable", reason: "refused" }));
  });

  it("asks an unreachable host nothing", async () => {
    const link = watchHost(() => {});
    expect(link?.state().status).toBe("unreachable");
    fetch.mockClear();
    for (const command of ["backup_progress", "library_summary", "playlist_tree"]) {
      await expect(withRemote(local)(command)).rejects.toMatchObject({ kind: "remote" });
    }
    expect(fetch.mock.calls.filter(([url]) => String(url).includes("/invoke/"))).toEqual([]);
  });
});
