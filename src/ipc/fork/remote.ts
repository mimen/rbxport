/**
 * Server mode's client side: with a remote host set, commands and events go
 * to the host's library server instead of this machine's backend.
 *
 * Upstream reaches this through `tauriInvoke` (invoke.ts), `subscribe`
 * (client.ts) and `artworkUrl` (artwork.ts). With no host set every hook
 * hands back upstream's own behaviour.
 */
import type { InvokeArgs } from "@tauri-apps/api/core";
import { convertFileSrc } from "@tauri-apps/api/core";
import { IpcError } from "../invoke";
import type { ViewHandle } from "../types";
import { COMPAT, COMPAT_HEADER, mismatch, type HostBuild } from "./compat";
import { argument, changesNothing, createRowStore, createWarmer } from "./near";
import { createLink, type Link, type Outcome, type Reason } from "./link";

export interface RemoteHost {
  /** `http://<tailscale name>:<port>`, no trailing slash. The page reaches it through `reachHost`. */
  url: string;
  token: string;
}

const HOST_KEY = "rbxfork.remoteHost";

/** Names this build to the host; `COMPAT_HEADER` decides whether they work together. Must match `server.rs`. */
const VERSION_HEADER = "x-rbxport-version";

/** Names one edit, so its answer can be asked for again when the connection breaks. Must match `HEADER` in `once.rs`. */
const ONCE_HEADER = "x-rbxport-once";

/** Which run of the host's app this window works with, as its `/version` says; a host from before that says none. */
let hostRun = "";

export const BUILD_VERSION = typeof __APP_VERSION__ === "string" ? __APP_VERSION__ : "dev";

function parseHost(raw: unknown): RemoteHost | null {
  if (typeof raw !== "object" || raw === null) return null;
  const { url, token } = raw as Record<string, unknown>;
  if (typeof url !== "string" || typeof token !== "string") return null;
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== "http:") return null;
    return { url: parsed.origin, token };
  } catch {
    return null;
  }
}

export function remoteHost(): RemoteHost | null {
  try {
    const raw = localStorage.getItem(HOST_KEY);
    return raw === null ? null : parseHost(JSON.parse(raw));
  } catch {
    return null;
  }
}

export function setRemoteHost(host: RemoteHost | null): void {
  if (host === null) localStorage.removeItem(HOST_KEY);
  else localStorage.setItem(HOST_KEY, JSON.stringify(host));
}

/**
 * Where a command runs on a client. Unlisted commands go to the host.
 *
 * - `local`: this machine's own window, menus, updates, scripting, and the
 *   audio engine that the hidden decks would use.
 * - `hostOnly`: needs a file on this machine, a CDJ at the host, a stick's
 *   contents in the library, or plays through the host's speakers. Refused
 *   with `HOST_ONLY_NOTE`.
 * - `usb`: writes host library tracks to a stick on this machine, through
 *   `src-tauri/src/fork/usb.rs`.
 * - `noEstimate`: the Sync Manager's space estimate, which would need every
 *   file's size from the host. Answered here with no estimate.
 */
export const ROUTES: Readonly<Record<string, "local" | "hostOnly" | "usb" | "noEstimate">> = {
  app_diagnostics: "local",
  app_version: "local",
  check_for_update: "local",
  ready_update: "local",
  download_update: "local",
  restart_to_update: "local",
  open_log: "local",
  open_log_window: "local",
  log_lines: "local",
  log_status_message: "local",
  open_log_folder: "local",
  save_log_text: "local",
  open_url: "local",
  open_preferences: "local",
  open_report_window: "local",
  report_attachment: "local",
  open_report_attachment: "local",
  script_ready: "local",
  script_reply: "local",
  script_preferences: "local",
  set_history_menu: "local",
  set_menu_labels: "local",
  set_menu_enabled: "local",
  set_menu_targets: "local",
  set_keyboard_capture: "local",
  set_update_channel: "local",
  show_window: "local",
  startup_milestone: "local",
  open_missing_files: "local",
  missing_files_ready: "local",
  remember_screen_assets: "local",
  audio_devices: "local",
  set_audio_device: "local",
  set_audio_config: "local",
  set_master_level: "local",
  master_limiter: "local",
  set_master_limiter: "local",
  set_metronome: "local",
  set_crossfade: "local",
  set_channel_band: "local",
  set_channel_kill: "local",
  set_channel_trim: "local",
  set_eq_curve: "local",
  deck_state: "local",
  deck_unload: "local",
  deck_play: "local",
  deck_play_after: "local",
  deck_pause: "local",
  deck_seek: "local",
  deck_move: "local",
  deck_move_loop: "local",
  deck_move_grid: "local",
  deck_set_loop: "local",
  deck_set_active_loop: "local",
  deck_loop_active: "local",
  deck_clear_loop: "local",
  deck_scrub_begin: "local",
  deck_scrub_to: "local",
  deck_scrub_end: "local",
  deck_tempo: "local",
  deck_master_tempo: "local",
  deck_metronome: "local",
  deck_metronome_grid: "local",
  deck_key_shift: "local",
  loaded_rows: "local",
  list_devices: "local",
  eject_device: "local",
  format_device: "local",
  cancel_export: "local",
  export_progress: "local",
  open_sync_window: "local",
  device_settings: "local",
  save_device_settings: "local",
  write_device_defaults: "local",
  reference_stick_settings: "local",
  device_libraries: "local",
  device_track_cues: "local",
  inspect_device_catalogs: "local",
  recover_device_catalogs: "local",
  review_device_duplicates: "local",
  remove_device_duplicates: "local",
  apply_device_playlist_migration: "local",
  device_catalog_backups: "local",
  backup_device_catalogs: "local",
  preview_device_catalog_restore: "local",
  restore_device_catalogs: "local",
  device_library_backups: "local",
  set_device_library_backup_on_eject: "local",
  backup_device_library: "local",
  restore_device_library: "local",
  permissions_wanted: "local",
  request_permission: "local",
  open_permission_settings: "local",

  sync_devices: "usb",
  export_playlist: "usb",
  export_tracks_to_device: "usb",
  device_sync_state: "usb",
  estimate_sync: "noEstimate",

  deck_load: "hostOnly",
  drag_tracks: "hostOnly",
  dropped_file_paths: "hostOnly",
  reveal_track: "hostOnly",
  open_backup_directory: "hostOnly",
  set_backup_directory: "hostOnly",
  start_link_export: "hostOnly",
  link_load_track: "hostOnly",
  link_set_master: "hostOnly",
  link_nudge_master: "hostOnly",
  link_take_master_tempo: "hostOnly",
  import_usb: "hostOnly",
  device_playlist_edit: "hostOnly",
  device_playlist_import: "hostOnly",
  device_playlist_import_plan: "hostOnly",
  device_playlist_add_files: "hostOnly",
  device_playlist_add_collection: "hostOnly",
  device_playlist_collection_tracks: "hostOnly",
  device_playlist_duplicates: "hostOnly",
  ensure_device_library: "hostOnly",
  import_files: "hostOnly",
  import_files_slice: "hostOnly",
  list_import_files: "hostOnly",
  import_folder_playlist: "hostOnly",
  import_xml: "hostOnly",
  import_itunes: "hostOnly",
  import_itunes_selected: "hostOnly",
  itunes_library_at: "hostOnly",
  export_xml: "hostOnly",
  export_playlist_file: "hostOnly",
  export_loop_wav: "hostOnly",
  relocate_track: "hostOnly",
  auto_relocate: "hostOnly",
  add_artwork: "hostOnly",
  add_playlist_artwork: "hostOnly",
};

/** Events this machine raises for itself; every other event is the host's. */
const LOCAL_EVENTS: ReadonlySet<string> = new Set([
  "menu", "preferences:reset", "script:request", "update:progress", "rbxfork:reload",
  "deck:tick", "deck:meters", "deck:loaded", "deck:error", "deck:reset",
  "export:progress", "export:done", "sync:progress", "devices:changed",
]);

export const HOST_ONLY_NOTE =
  "With a remote host set, the decks, PRO DJ LINK, importing from a USB stick, editing a stick's own playlists, and importing or exporting files run on the host machine.";

export const NO_ESTIMATE_NOTE = "No space estimate is available for a library on another machine.";

type Invoke = <T>(command: string, args?: InvokeArgs) => Promise<T>;

function hostName(host: RemoteHost): string {
  return new URL(host.url).hostname;
}

const forwards = new Map<string, Promise<string>>();
/** Where a host's calls, sound and covers go. WebKit opens about six connections to one address, so covers that load over a slow line would hold up a song that is already here. */
interface Roads { calls: string; sound: string; covers: string }
const forwarded = new Map<string, Roads>();

async function roads(calls: string): Promise<Roads> {
  const ports = await fetch(`${calls}/near/ports`).then((response) => response.json() as Promise<Partial<Record<"sound" | "covers", unknown>> | null>).catch(() => null);
  const road = (port: unknown) => (typeof port === "number" ? `http://127.0.0.1:${port}` : calls);
  return { calls, sound: road(ports?.sound), covers: road(ports?.covers) };
}

/**
 * Where this page reaches `host`: `http://127.0.0.1:<port>`, which the fork's
 * Rust side pipes to the host (`forward.rs`). A release window's page is
 * `tauri://localhost`, a secure origin, so WebKit blocks `http://` and `ws://`
 * to another machine as mixed content and allows them to 127.0.0.1.
 */
export function reachHost(host: RemoteHost): Promise<string> {
  let base = forwards.get(host.url);
  if (base === undefined) {
    const { hostname, port } = new URL(host.url);
    base = fetch(`${convertFileSrc("", "rbxfork")}forward`, {
      method: "POST",
      headers: { "content-type": "text/plain" },
      body: JSON.stringify({ host: hostname, port: Number(port || 80) }),
    }).then(async (response) => {
      const body: unknown = await response.json();
      if (!response.ok) throw new IpcError(body);
      const local = `http://127.0.0.1:${(body as { port: number }).port}`;
      forwarded.set(host.url, await roads(local));
      return local;
    });
    forwards.set(host.url, base);
    base.catch(() => forwards.delete(host.url));
  }
  return base;
}

const unreached = (host: RemoteHost) => `Could not reach the library host ${hostName(host)}.`;

async function hostFetch(host: RemoteHost, path: string, init: RequestInit = {}, once?: string): Promise<Response> {
  try {
    return await fetch(`${await reachHost(host)}${path}`, {
      ...init,
      headers: {
        authorization: `Bearer ${host.token}`,
        "content-type": "application/json",
        [VERSION_HEADER]: BUILD_VERSION,
        [COMPAT_HEADER]: String(COMPAT),
        ...(once === undefined ? {} : { [ONCE_HEADER]: once }),
      },
    });
  } catch (error) {
    if (error instanceof IpcError) throw error;
    throw new IpcError({ kind: "remote", message: unreached(host) });
  }
}

async function refusal(response: Response, host?: RemoteHost): Promise<IpcError> {
  const body: unknown = await response.json().catch(() => null);
  return new IpcError(body ?? { kind: "remote", message: response.status === 502 && host ? unreached(host) : `The library host answered ${response.status}.` });
}

/** Set by `watchHost` in every window; only the main one shows it. */
let link: Link | null = null;

/**
 * What upstream's page polls, as the host last said it: pushed over the
 * events socket (`watch` in server.rs), or answered to a request. Anything
 * this window does, and any change to the library, forgets them, so a read
 * after an edit is always the host's own. Without a live socket to keep
 * them true they are not used.
 */
const WATCHED: ReadonlySet<string> = new Set(["backup_progress", "library_summary"]);
const watched = new Map<string, unknown>();
let watching = false;
/** Counts what came in since, so an answer that was overtaken on its way is not kept. */
let news = 0;
const forgetWatched = () => {
  news += 1;
  watched.clear();
};

interface OpenList { args: InvokeArgs | undefined; len: number; gen: number; now: Promise<number> }
/**
 * The lists this window opened, by the id it knows them by. The host keeps
 * sixteen for every Mac together, so one can be dropped while it is on screen
 * here. It is opened again under another id, `now`.
 */
const lists = new Map<number, OpenList>();
const LISTS_KNOWN = 32;

/** The rows of the open lists, and the songs on screen. */
const held = createRowStore(async (path) => {
  const host = remoteHost();
  if (host === null) throw new Error("no host");
  const view = Number(/^\/rows\/(\d+)/.exec(path)?.[1]);
  const now = await (lists.get(view)?.now ?? view);
  return hostFetch(host, path.replace(/^\/rows\/\d+/, `/rows/${now}`));
});

/** A command about an open list, opening it again if the host dropped it and it is still the same one. */
async function onList<T>(host: RemoteHost, command: string, args: InvokeArgs | undefined): Promise<T> {
  const view = argument(args, "viewId") as number;
  const list = lists.get(view);
  if (!list) return callHost<T>(host, command, args);
  const asked = list.now;
  const ask = async (now: Promise<number>) => callHost<T>(host, command, { ...(args as Record<string, unknown>), viewId: await now });
  try {
    return await ask(asked);
  } catch (error) {
    if (!(error instanceof IpcError) || error.kind !== "notFound") throw error;
    // Several pages can miss at once. The first opens it again for them all.
    if (list.now === asked) {
      list.now = callHost<ViewOpened>(host, "open_view", list.args).then(({ viewId, len, gen }) => {
        if (len !== list.len || gen !== list.gen) throw error;
        held.opened(view, len);
        return viewId;
      });
      list.now.catch(() => lists.delete(view));
    }
    return ask(list.now);
  }
}
/** What this needs of upstream's `ViewHandle`. */
type ViewOpened = Pick<ViewHandle, "viewId" | "len" | "gen">;
/** Songs whose cover the page has asked for. */
const covered = new Set<string>();
/** The songs whose covers are on the page now, from the top. */
const onScreen = () => typeof document === "undefined" ? [] : [...new Set(Array.from(document.images, (image) => /\/artwork\/(\d+)\?/.exec(image.src)?.[1] ?? "").filter(Boolean))];
const warm = createWarmer((tracks) => {
  const host = remoteHost();
  const base = host && forwarded.get(host.url);
  if (host && base) void fetch(`${base.sound}/near/warm`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ tracks, token: host.token, sound: true }) }).catch(() => {});
}, onScreen);

async function nearHost<T>(host: RemoteHost, command: string, args?: InvokeArgs): Promise<T> {
  if (command === "fetch_rows") {
    const rows = await held.coming(argument(args, "viewId") as number, argument(args, "offset") as number, argument(args, "len") as number, argument(args, "extraColumns") as string[] | undefined);
    if (rows) return rows as T;
  }
  // Without covers in the list, a row's waveform tells that it is on screen, and its song may be next. With them it
  // tells nothing: on a slow line the waveforms of rows long scrolled past are asked for for seconds.
  if (command === "track_waveform" && !covered.has(argument(args, "trackId") as string)) warm(argument(args, "trackId"));
  if (!changesNothing(command)) held.forget();
  const answer = await (argument(args, "viewId") === undefined ? callHost<T>(host, command, args) : onList<T>(host, command, args));
  if (!changesNothing(command)) held.forget();
  if (command === "open_view") {
    const { viewId, len, gen } = answer as ViewOpened;
    held.opened(viewId, len);
    lists.set(viewId, { args, len, gen, now: Promise.resolve(viewId) });
    const oldest = lists.keys().next().value;
    if (lists.size > LISTS_KNOWN && oldest !== undefined) lists.delete(oldest);
  }
  return answer;
}

async function askHost<T>(host: RemoteHost, command: string, args?: InvokeArgs): Promise<T> {
  const state = link?.state();
  if (state?.status === "unreachable") throw new IpcError({ kind: "remote", message: state.message });
  if (!WATCHED.has(command)) {
    forgetWatched();
    return nearHost<T>(host, command, args).finally(forgetWatched);
  }
  if (watching && watched.has(command)) return { ...(watched.get(command) as object) } as T;
  const before = news;
  const answer = await callHost<T>(host, command, args);
  if (before === news) watched.set(command, { ...answer });
  return answer;
}

async function callHost<T>(host: RemoteHost, command: string, args?: InvokeArgs): Promise<T> {
  const once = changesNothing(command) ? undefined : `${hostRun}.${crypto.randomUUID()}`;
  const response = await hostFetch(host, `/invoke/${command}`, { method: "POST", body: JSON.stringify(args ?? {}) }, once)
    .catch((error: unknown) => {
      link?.failed();
      throw error;
    });
  // 502 is this Mac's own proxy (`near.rs`): the host did not answer.
  if (response.status === 401 || response.status === 409 || response.status === 502) link?.failed();
  else link?.answered();
  if (!response.ok) throw await refusal(response, host);
  if (response.headers.get("content-type")?.includes("json")) return (await response.json()) as T;
  return (await response.arrayBuffer()) as T;
}

/** This window's stick commands that have not answered yet. A window that starts over would lose their reports. */
const filling = new Set<Promise<unknown>>();

/** One of `usb.rs`'s commands: this machine's stick, the host's library. */
function callUsb<T>(host: RemoteHost, command: string, args?: InvokeArgs): Promise<T> {
  const answer = askUsb<T>(host, command, args);
  filling.add(answer);
  const done = () => filling.delete(answer);
  answer.then(done, done);
  return answer;
}

async function askUsb<T>(host: RemoteHost, command: string, args?: InvokeArgs): Promise<T> {
  const response = await fetch(`${convertFileSrc("", "rbxfork")}usb/${command}`, {
    method: "POST",
    headers: { "content-type": "text/plain" },
    body: JSON.stringify({ host, args: args ?? {} }),
  });
  const body: unknown = await response.json().catch(() => null);
  if (!response.ok) throw new IpcError(body ?? { kind: "remote", message: `The USB export answered ${response.status}.` });
  return body as T;
}

function noEstimate<T>(args?: InvokeArgs): T {
  const { destinations } = (args ?? {}) as { destinations?: string[] };
  return (destinations ?? []).map((path) => ({
    path, copyBytes: 0, reuseBytes: 0, freeBytes: 0, tracksNew: 0, tracksChanged: 0, tracksKept: 0, tracksRemoved: 0, tracksMissing: 0,
    approximate: true, unknownSize: true, error: NO_ESTIMATE_NOTE,
  })) as T;
}

/** `tauriInvoke`'s function, routed per `ROUTES` when a host is set. */
export function withRemote(local: Invoke): Invoke {
  const host = remoteHost();
  if (host === null) return local;
  return async <T>(command: string, args?: InvokeArgs): Promise<T> => {
    switch (ROUTES[command]) {
      case "local": return local<T>(command, args);
      case "hostOnly": throw new IpcError({ kind: "hostOnly", message: HOST_ONLY_NOTE });
      case "usb": return callUsb<T>(host, command, args);
      case "noEstimate": return noEstimate<T>(args);
      default: return askHost<T>(host, command, args);
    }
  };
}

/** Whether `subscribe` should take this event from the host. */
export function isHostEvent(event: string): boolean {
  return remoteHost() !== null && !LOCAL_EVENTS.has(event);
}

type Listener = (payload: unknown) => void;

/** The host says something at least every 10 s; after this long without, it is asleep or gone. */
const SILENCE_MS = 25_000;

/** One WebSocket per window, reconnecting, re-sending its subscriptions. */
const hostEvents = (() => {
  const listeners = new Map<string, Set<Listener>>();
  let socket: WebSocket | null = null;
  let started = false;
  let failures = 0;
  let opened = false;

  const tell = (event: string, payload: unknown) => {
    for (const listener of listeners.get(event) ?? []) listener(payload);
  };

  // The host tells nobody twice, so what it said while the socket was down is
  // made up for: everything is read again, as after an edit.
  const catchUp = (host: RemoteHost) => {
    held.renew();
    forgetWatched();
    tell("tag-list:changed", null);
    tell("played:changed", null);
    void callHost<{ generation: number }>(host, "library_summary").then(({ generation }) => tell("library:changed", generation)).catch(() => {});
  };

  const send = (message: object) => {
    if (socket?.readyState === WebSocket.OPEN) socket.send(JSON.stringify(message));
  };

  // Waits for the host to take connections before each try. One that takes
  // them and still refuses the socket is tried less and less often.
  const retry = (host: RemoteHost) => {
    socket = null;
    const delay = Math.min(500 * 2 ** failures++, 300_000);
    setTimeout(() => void hostWait(host, "up").finally(() => connect(host)), delay);
  };

  const connect = (host: RemoteHost) => {
    void reachHost(host).then((base) => {
      const url = new URL("/events", base);
      url.protocol = "ws:";
      url.searchParams.set("token", host.token);
      url.searchParams.set("v", BUILD_VERSION);
      url.searchParams.set("c", String(COMPAT));
      const next = new WebSocket(url);
      socket = next;
      let open = false;
      let over = false;
      let silence: ReturnType<typeof setTimeout> | undefined;
      const ended = () => {
        if (over) return;
        over = true;
        clearTimeout(silence);
        watching = false;
        forgetWatched();
        // One that never opened is the host still away, and the link is already checking.
        if (open) link?.failed();
        retry(host);
      };
      const heard = () => {
        clearTimeout(silence);
        // A socket to a sleeping host never closes by itself.
        silence = setTimeout(() => { ended(); next.close(); }, SILENCE_MS);
      };
      next.onopen = () => {
        open = true;
        failures = 0;
        link?.answered();
        for (const event of listeners.keys()) send({ listen: event });
        send({ watch: true });
        if (opened) catchUp(host);
        opened = true;
      };
      next.onmessage = (message) => {
        const { event, payload } = JSON.parse(String(message.data)) as { event: string; payload: unknown };
        if (watching || event === "rbxfork:alive") heard();
        if (event === "rbxfork:alive") {
          watching = true;
          return;
        }
        if (event === "rbxfork:state") {
          const { command, value } = payload as { command: string; value: unknown };
          news += 1;
          if (WATCHED.has(command)) watched.set(command, value);
          return;
        }
        // Any news but a progress report may show in a row.
        if (!event.endsWith(":progress")) held.forget();
        if (event === "library:changed") forgetWatched();
        tell(event, payload);
      };
      next.onclose = ended;
    }).catch(() => retry(host));
  };

  return (host: RemoteHost, event: string, listener: Listener): (() => void) => {
    let set = listeners.get(event);
    if (!set) {
      set = new Set();
      listeners.set(event, set);
      send({ listen: event });
    }
    set.add(listener);
    if (!started) {
      started = true;
      connect(host);
    }
    return () => {
      set.delete(listener);
      if (set.size === 0 && listeners.get(event) === set) {
        listeners.delete(event);
        send({ unlisten: event });
      }
    };
  };
})();

export function remoteSubscribe<T>(event: string, listener: (payload: T) => void): () => void {
  const host = remoteHost();
  if (host === null) return () => {};
  return hostEvents(host, event, listener as Listener);
}

/** Synchronous for `<img src>`; `boot.ts` waits for `reachHost` before the first render. */
function mediaUrl(kind: "artwork" | "audio" | "sound", trackId: string): string | undefined {
  const host = remoteHost();
  const base = host && forwarded.get(host.url);
  if (!host || !base || !/^\d+$/.test(trackId)) return undefined;
  return `${kind === "artwork" ? base.covers : base.sound}/${kind}/${trackId}?token=${encodeURIComponent(host.token)}`;
}

/**
 * Upstream puts `?retry=1` behind the address to ask again, which must not become part of the token.
 *
 * Every row asks for this when it appears, so it also tells that the screen has changed.
 */
export const remoteArtworkUrl = (trackId: string) => {
  covered.add(trackId);
  warm(trackId);
  const url = mediaUrl("artwork", trackId);
  return url && `${url}&again=`;
};
/** Each play has a name, so `near.rs` never goes on with another recording in the middle of one. */
const playUrl = (kind: "audio" | "sound", trackId: string) => {
  const url = mediaUrl(kind, trackId);
  return url && `${url}&play=${crypto.randomUUID()}`;
};
export const remoteAudioUrl = (trackId: string) => playUrl("audio", trackId);
/** The song's samples, for `sound.ts`. */
export const remoteSoundUrl = (trackId: string) => playUrl("sound", trackId);

/** Checks a host before it is saved: reachable, the token accepted, a build this one works with. */
export async function probeHost(host: RemoteHost): Promise<HostBuild> {
  const response = await hostFetch(host, "/version");
  if (!response.ok) throw await refusal(response);
  const build = (await response.json()) as HostBuild;
  const why = mismatch(build, BUILD_VERSION, hostName(host).split(".")[0] ?? "the library's Mac");
  if (why !== null) throw new IpcError({ kind: "versionMismatch", message: why });
  return build;
}

/** Resolves once the host takes connections (`up`) or its app goes away (`gone`), or in five minutes. */
async function hostWait(host: RemoteHost, until: "up" | "gone"): Promise<void> {
  const { hostname, port } = new URL(host.url);
  await fetch(`${convertFileSrc("", "rbxfork")}${until}`, {
    method: "POST",
    headers: { "content-type": "text/plain" },
    body: JSON.stringify({ host: hostname, port: Number(port || 80) }),
  });
}

/** A host that refused this Mac's token or build has to restart before another check can end differently. */
async function worthChecking(host: RemoteHost, reason: Reason): Promise<void> {
  if (reason === "tokenRefused" || reason === "versionMismatch") await hostWait(host, "gone");
  await hostWait(host, "up");
}

/** The forward's own connection to the host, then `probeHost`. */
export async function checkHost(host: RemoteHost): Promise<Outcome> {
  const { hostname, port } = new URL(host.url);
  const response = await fetch(`${convertFileSrc("", "rbxfork")}reach`, {
    method: "POST",
    headers: { "content-type": "text/plain" },
    body: JSON.stringify({ host: hostname, port: Number(port || 80) }),
  });
  const unreachable = (await response.json()) as { reason: "refused" | "timedOut" | "other"; message: string } | null;
  if (unreachable) return { ok: false, ...unreachable };
  try {
    const { run } = await probeHost(host);
    if (run === undefined) return { ok: true };
    hostRun = run;
    return { ok: true, run };
  } catch (error) {
    const kind = error instanceof IpcError ? error.kind as string | undefined : undefined;
    const reason = kind === "unauthorized" ? "tokenRefused" : kind === "versionMismatch" ? "versionMismatch" : "other";
    return { ok: false, reason, message: error instanceof Error ? error.message : String(error) };
  }
}

/**
 * Starts checking the host, for the main window's notice too, and returns what
 * the notice follows. `recovered` runs when the host answers again after
 * it could not be reached, once no stick is being filled from this window.
 */
export function watchHost(recovered: () => void): Link | null {
  const host = remoteHost();
  if (host === null) return null;
  const whenFilled = async () => {
    while (filling.size > 0) await Promise.allSettled(filling);
    recovered();
  };
  link ??= createLink({ check: () => checkHost(host), recovered: () => void whenFilled(), wait: (reason) => worthChecking(host, reason) });
  link.check();
  return link;
}

/** What this app is in the middle of, or null when it may restart itself (`idle.rs`). */
export async function appBusy(): Promise<string | null> {
  const response = await fetch(`${convertFileSrc("", "rbxfork")}idle`);
  return response.ok ? ((await response.json()) as { busy: string | null }).busy : "it could not be asked";
}

/** The release `goBack` installs; `VERSION` in `steady.rs`. */
export const STEADY_VERSION = "1.14.1-fork.20261225.1856";

/** Installs the last proven release and restarts into it. Resolves never, or rejects with why not. */
export async function goBack(): Promise<void> {
  const response = await fetch(`${convertFileSrc("", "rbxfork")}steady`, { method: "POST", headers: { "content-type": "text/plain" }, body: "{}" });
  if (!response.ok) throw await refusal(response);
}

/** This machine's own server, as the host's Preferences pane shows it. */
export interface ServerStatus {
  serve: boolean;
  port: number;
  token: string;
  version: string;
  /** What a client enters: `http://<Tailscale name>:<port>`. */
  address: string | null;
  listening: string[];
  problems: string[];
}

async function serverRequest(init?: RequestInit): Promise<ServerStatus> {
  const response = await fetch(`${convertFileSrc("", "rbxfork")}server`, init);
  return (await response.json()) as ServerStatus;
}

export const serverStatus = () => serverRequest();

export const changeServer = (change: { serve?: boolean; newToken?: boolean }) =>
  serverRequest({ method: "POST", headers: { "content-type": "text/plain" }, body: JSON.stringify(change) });
