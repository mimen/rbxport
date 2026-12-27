/**
 * What a client keeps of its host's library so the table and the preview
 * feel local. `near.rs` holds the songs; this says which ones are on screen
 * and holds the rows of the open lists.
 */
import type { InvokeArgs } from "@tauri-apps/api/core";

/** One request's worth of rows; at most the server's `ROWS_AT_ONCE`. */
const SPAN = 2048;
/** Lists held at once: the main table, a sub-browser, and the one just left. */
const LISTS = 4;
/** How long the first rows of a list wait for all of it, which comes in one answer, before they are asked for alone. */
const TOGETHER_MS = 400;
/** Only rows still on screen this long after their waveform is asked for are worth a song's start. */
const SETTLE_MS = 150;

type Rows = readonly unknown[];
type Get = (path: string) => Promise<Response>;

interface List {
  len: number;
  columns: string | null;
  spans: Map<number, Rows>;
  /** Set when the list is dropped, so a span still coming is not kept. */
  gone: boolean;
  /** Ends when the first span asked for is here, or cannot come, or after `TOGETHER_MS`. */
  begun?: Promise<unknown>;
}

/** Commands that change nothing. Any other forgets the rows, as an edit would show in them. */
const READS = /^(?:open_view|fetch_rows|playlist_tree|library_summary|backup_progress|view_ids_in_range|any_|list_|get_|link_|rekordbox_view|color_names|validate_|history_)|^(?:track|selection|playlist|deck)_(?:details|waveform|pcm_waveform|cues|phrases|playlists|histories|missing|grid|beats?|state)|_(?:info|settings|status|preview)$|^(?:selection_my_tags|track_lookups|track_vocals|grid_state|filter_values|playlist_duplicates|playlist_deletion_context|played_tracks|smart_rule|library_problem|analysis_stages|unanalysed_tracks|relocation_targets)$/;
export const changesNothing = (command: string): boolean => READS.test(command);

export function createRowStore(get: Get) {
  const lists = new Map<number, List>();

  const drop = (view: number) => {
    const list = lists.get(view);
    if (list) list.gone = true;
    lists.delete(view);
  };

  const load = async (view: number, list: List, first: number, begun: () => void) => {
    // The span on screen, the ones after it, then the ones before.
    const starts = Array.from({ length: Math.ceil(list.len / SPAN) }, (_, i) => i * SPAN);
    const order = [...starts.filter((s) => s + SPAN > first), ...starts.filter((s) => s + SPAN <= first).reverse()];
    const work = async () => {
      for (let start = order.shift(); start !== undefined && !list.gone; start = order.shift()) {
        const response = await get(`/rows/${view}?from=${start}&len=${Math.min(SPAN, list.len - start)}&columns=${encodeURIComponent(list.columns ?? "")}`);
        // An older host has no such route; its rows come page by page as before.
        if (!response.ok) { list.gone = true; begun(); return; }
        const rows = (await response.json()) as Rows;
        if (!list.gone) list.spans.set(start, rows);
        if (start + SPAN > first) begun();
      }
    };
    await Promise.all([work(), work()]);
  };

  return {
    opened(view: number, len: number) {
      lists.set(view, { len, columns: null, spans: new Map(), gone: false });
      for (const oldest of lists.keys()) {
        if (lists.size <= LISTS) break;
        drop(oldest);
      }
    },

    /** The rows if they are held. The first ask for a list starts holding all of it. */
    rows(view: number, offset: number, len: number, columns: readonly string[] | undefined): Rows | null {
      const list = lists.get(view);
      if (!list) return null;
      const wanted = [...(columns ?? [])].join(",");
      if (list.columns !== wanted) {
        const fresh: List = { len: list.len, columns: wanted, spans: new Map(), gone: false };
        list.gone = true;
        lists.set(view, fresh);
        // One page is what was asked for anyway.
        if (fresh.len > len) {
          fresh.begun = new Promise<void>((begun) => {
            setTimeout(begun, TOGETHER_MS);
            void load(view, fresh, offset, begun).catch(() => { fresh.gone = true; begun(); });
          });
        }
        return null;
      }
      const end = Math.min(offset + len, list.len);
      const out: unknown[] = [];
      for (let at = offset; at < end;) {
        const start = Math.floor(at / SPAN) * SPAN;
        const span = list.spans.get(start);
        const part = span?.slice(at - start, Math.min(end - start, SPAN));
        if (!part || part.length === 0) return null;
        out.push(...part);
        at += part.length;
      }
      return out;
    },

    /**
     * `rows` once the list has begun to come. Its first screen is drawn with the whole of it, or somebody who scrolls
     * right away outruns the rest on a slow line and sees empty rows. After `TOGETHER_MS` nothing waits any more.
     */
    async coming(view: number, offset: number, len: number, columns: readonly string[] | undefined): Promise<Rows | null> {
      const held = this.rows(view, offset, len, columns);
      const begun = lists.get(view)?.begun;
      if (held || !begun) return held;
      await begun;
      return this.rows(view, offset, len, columns);
    },

    forget() {
      for (const view of [...lists.keys()]) drop(view);
    },

    /** Reads each list again from its next ask on. For when news may have been missed and the lists may still stand. */
    renew() {
      for (const [view, list] of lists) {
        list.gone = true;
        lists.set(view, { len: list.len, columns: null, spans: new Map(), gone: false });
      }
    },
  };
}

/** Songs of one report, as many as `WARM_LIMIT` in `near.rs`. The list also shows rows below the screen, after those on it, so with less room the top of the screen falls out. */
const WARM_WINDOW = 96;

/**
 * Tells the forward which songs are on screen, once scrolling settles. `onScreen` reads them off the page, from the top.
 * Where it finds none, the songs whose rows were told count, the latest `WARM_WINDOW`.
 */
export function createWarmer(
  send: (tracks: string[]) => void,
  onScreen: () => string[] = () => [],
  later: (run: () => void) => () => void = (run) => {
    const timer = setTimeout(run, SETTLE_MS);
    return () => { clearTimeout(timer); };
  },
) {
  const waiting = new Set<string>();
  /** The songs `near.rs` still has in hand, the latest last. It drops those before them, so one of them that comes back is told again. */
  const sent = new Set<string>();
  let cancel: (() => void) | null = null;
  return (track: unknown) => {
    if (typeof track !== "string" || !/^\d+$/.test(track) || sent.has(track)) return;
    waiting.delete(track);
    waiting.add(track);
    if (waiting.size > WARM_WINDOW) {
      const oldest = waiting.values().next().value;
      if (oldest !== undefined) waiting.delete(oldest);
    }
    cancel?.();
    cancel = later(() => {
      cancel = null;
      const seen = onScreen().slice(0, WARM_WINDOW);
      const batch = seen.length > 0 ? seen : [...waiting];
      waiting.clear();
      for (const id of batch) {
        sent.delete(id);
        sent.add(id);
        if (sent.size > WARM_WINDOW) {
          const oldest = sent.values().next().value;
          if (oldest !== undefined) sent.delete(oldest);
        }
      }
      if (batch.length > 0) send(batch);
    });
  };
}

export const argument = (args: InvokeArgs | undefined, name: string): unknown => (args as Record<string, unknown> | undefined)?.[name];
