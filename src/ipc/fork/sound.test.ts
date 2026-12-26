import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Backend } from "../types";
import { remoteBackend } from "./backend";
import { reachHost, remoteHost, setRemoteHost } from "./remote";
import { createSoundPlayer, KIND, NoSamples, RATE } from "./sound";

/** An output whose clock the test moves. Each source is ended by hand, as its end is an event of the output. */
class Output {
  static last: Output | undefined;
  currentTime = 1;
  outputLatency = 0;
  state = "running";
  destination = {};
  started: { at: number; samples: Float32Array; onended: () => void; stopped: boolean }[] = [];
  constructor() { Output.last = this; }
  resume = () => { this.state = "running"; return Promise.resolve(); };
  suspend = () => { this.state = "suspended"; return Promise.resolve(); };
  close = () => { this.state = "closed"; return Promise.resolve(); };
  createBuffer = (_: number, frames: number) => {
    const channels = [new Float32Array(frames), new Float32Array(frames)];
    return { getChannelData: (channel: number) => channels[channel] };
  };
  createBufferSource = () => {
    const source = {
      buffer: null as ReturnType<Output["createBuffer"]> | null, onended: () => {}, connect: () => {},
      start: (at: number) => { this.started.push({ at, samples: source.buffer?.getChannelData(0) ?? new Float32Array(), onended: () => { source.onended(); }, stopped: false }); },
      stop: () => { for (const one of this.started) one.stopped = true; },
    };
    return source;
  };
}
const output = () => { if (!Output.last) throw new Error("nothing played yet"); return Output.last; };

/** A song of `frames` frames, each with its own number as sample. An answer ends after `piece` bytes, as one that `near.rs` holds does. */
const ranges: string[] = [];
const song = (frames: number, piece: number) => (_: string, init?: RequestInit) => {
  const range = String((init?.headers as Record<string, string>).range);
  ranges.push(range);
  const [, first, last] = /=(\d+)-(\d*)/.exec(range) ?? [];
  const from = Number(first);
  const size = frames * 4;
  const to = Math.min(size, from + piece, last ? Number(last) + 1 : size);
  const bytes = new Uint8Array(to - from);
  const view = new DataView(bytes.buffer);
  for (let at = 0; at + 4 <= bytes.length; at += 4) view.setInt16(at, ((from + at) / 4) % 30_000, true);
  return Promise.resolve(new Response(bytes, { status: 206, headers: { "content-type": KIND, "content-range": `bytes ${from}-${to - 1}/${size}` } }));
};
const fetch = vi.fn<(url: string, init?: RequestInit) => Promise<Response>>();
const player = () => createSoundPlayer(() => new Output() as unknown as AudioContext);
const settle = async () => { for (let i = 0; i < 40; i += 1) await new Promise((go) => setImmediate(go)); };

beforeEach(() => { vi.stubGlobal("fetch", fetch); });
afterEach(() => { fetch.mockReset(); ranges.length = 0; Output.last = undefined; vi.unstubAllGlobals(); });

describe("the preview's sound", () => {
  it("begins at the place asked for and goes on without a gap", async () => {
    fetch.mockImplementation(song(RATE * 3, 65_536));
    const it = player();
    await it.play("u", 1000, () => {});
    await settle();
    expect(ranges[0]).toMatch(`bytes=${RATE * 4}-`);
    expect(ranges[1]).toMatch(`bytes=${RATE * 4 + 65_536}-`);
    let [at, frame] = [output().started[0]?.at ?? 0, RATE];
    for (const part of output().started) {
      expect(part.at).toBeCloseTo(at, 6);
      expect(part.samples[0]).toBeCloseTo((frame % 30_000) / 32_768, 6);
      at += part.samples.length / RATE;
      frame += part.samples.length;
    }
    expect(frame).toBe(RATE * 3);
    output().currentTime += 0.505;
    expect(it.state()).toMatchObject({ playing: true, durationMs: 3000 });
    expect(it.state().positionMs).toBeCloseTo(1500, 0);
  });

  it("is over at the song's end", async () => {
    fetch.mockImplementation(song(RATE, 1_000_000));
    const it = player();
    await it.play("u", 0, () => {});
    await settle();
    output().currentTime += 1.01;
    for (const part of output().started) part.onended();
    expect(it.state()).toEqual({ playing: false, positionMs: 1000, durationMs: 1000 });
  });

  // WebKit takes a whole answer at once, however slowly the page reads it.
  it.each([65_536, 100_000_000])("asks for twenty seconds ahead and no more, with answers of up to %i bytes", async (piece) => {
    let given = 0;
    const give = song(RATE * 300, piece);
    fetch.mockImplementation(async (url, init) => {
      const answer = await give(url, init);
      const [, from, to] = /(\d+)-(\d+)/.exec(answer.headers.get("content-range") ?? "") ?? [];
      given += Number(to) - Number(from) + 1;
      return answer;
    });
    const it = player();
    await it.play("u", 0, () => {});
    for (let i = 0; i < 6; i += 1) await settle();
    expect(given / 4 / RATE).toBeGreaterThan(10);
    expect(given / 4 / RATE).toBeLessThan(21);
    it.stop();
  });

  it("waits where it ran dry, and goes on from there", async () => {
    let more: (response: Response) => void = () => {};
    const give = song(RATE * 10, 65_536);
    fetch.mockImplementationOnce(give).mockImplementationOnce(() => new Promise((go) => { more = go; })).mockImplementation(give);
    const it = player();
    await it.play("u", 0, () => {});
    await settle();
    output().currentTime += 5;
    const dry = (65_536 / 4 / RATE) * 1000;
    expect(it.state().positionMs).toBeCloseTo(dry, 3);
    more(await give("u", { headers: { range: "bytes=65536-" } }));
    await settle();
    expect(output().started[1]?.at).toBeGreaterThan(output().currentTime);
    output().currentTime += 0.105;
    expect(it.state().positionMs).toBeCloseTo(dry + 100, 0);
  });

  it("stops the last play when another begins", async () => {
    fetch.mockImplementation(song(RATE * 3, 1_000_000));
    const it = player();
    await it.play("a", 0, () => {});
    const first = output().started.length;
    await it.play("b", 2000, () => {});
    expect(output().started.slice(0, first).every((part) => part.stopped)).toBe(true);
    expect(it.state().positionMs).toBeCloseTo(2000, 0);
    it.stop();
    expect(it.state().playing).toBe(false);
  });

  it("says when it breaks off later", async () => {
    fetch.mockImplementationOnce(song(RATE * 3, 65_536)).mockImplementation(() => Promise.reject(new Error("gone")));
    const lost = vi.fn();
    const it = player();
    await it.play("u", 0, lost);
    await settle();
    expect(lost).toHaveBeenCalledWith(new Error("gone"));
    expect(it.state().playing).toBe(false);
  });

  it("takes a new output when the old one stands still, and gives up after three", async () => {
    vi.useFakeTimers();
    try {
      fetch.mockImplementation(song(RATE * 300, 100_000_000));
      const it = player();
      const lost = vi.fn();
      await it.play("u", 1000, lost);
      const first = output();
      first.currentTime += 1;
      await vi.advanceTimersByTimeAsync(2000);
      expect(output()).toBe(first);
      await vi.advanceTimersByTimeAsync(2000);
      expect(first.state).toBe("closed");
      const second = output();
      expect(second).not.toBe(first);
      expect(second.started[0]?.samples[1]).toBeCloseTo(((Math.round(RATE * 1.995) + 1) % 30_000) / 32_768, 4);
      expect(it.state().playing).toBe(true);
      await vi.advanceTimersByTimeAsync(4000);
      expect(lost).toHaveBeenCalledOnce();
      expect(it.state().playing).toBe(false);
      expect(output().state).toBe("closed");
    } finally {
      vi.useRealTimers();
    }
  });

  it("sounds from a new output when the old one never wakes, and ends at once when stopped meanwhile", async () => {
    vi.useFakeTimers();
    try {
      fetch.mockImplementation(song(RATE * 300, 100_000_000));
      const asleep = new Output();
      asleep.state = "suspended";
      asleep.resume = () => new Promise(() => {});
      const outputs = [asleep, new Output()];
      const it = createSoundPlayer(() => outputs.shift() as unknown as AudioContext);
      const [sounds, lost] = [vi.fn(), vi.fn()];
      void it.play("u", 0, lost).then(sounds);
      await vi.advanceTimersByTimeAsync(2000);
      expect(asleep.state).toBe("closed");
      expect(output().started.length).toBeGreaterThan(0);
      expect(sounds).toHaveBeenCalledOnce();
      it.stop();
      await vi.advanceTimersByTimeAsync(10_000);
      expect(lost).not.toHaveBeenCalled();
      expect(outputs).toEqual([]);

      const never = createSoundPlayer(() => asleep as unknown as AudioContext);
      fetch.mockImplementation((_, init) => new Promise((__, reject) => { init?.signal?.addEventListener("abort", () => { reject(new Error("aborted")); }); }));
      const play = never.play("u", 0, lost);
      never.stop();
      await play;
    } finally {
      vi.useRealTimers();
    }
  });

  it.each([[404, "application/json"], [415, "text/plain"], [206, "audio/mpeg"]])("leaves the song to the file's player on %i with %s", async (status, kind) => {
    fetch.mockImplementation(() => Promise.resolve(new Response("x", { status, headers: { "content-type": kind } })));
    await expect(player().play("u", 0, () => {})).rejects.toBeInstanceOf(NoSamples);
  });
});

describe("the preview on a client", () => {
  /** The file's player, as far as the preview uses it. */
  class FakeAudio {
    static last: FakeAudio;
    src = ""; preload = ""; currentTime = 0; duration = 120; paused = true; ended = false; error = null;
    constructor() { FakeAudio.last = this; }
    addEventListener = () => {};
    play = () => { this.paused = false; return Promise.resolve(); };
    pause = () => { this.paused = true; };
  }
  const tell = vi.fn(() => Promise.resolve());
  const client = async (answer: typeof fetch) => {
    const store = new Map<string, string>();
    vi.stubGlobal("localStorage", { getItem: (key: string) => store.get(key) ?? null, setItem: (key: string, value: string) => store.set(key, value), removeItem: (key: string) => store.delete(key) });
    vi.stubGlobal("window", { __TAURI_INTERNALS__: { convertFileSrc: (path: string, scheme: string) => `${scheme}://localhost/${path}` } });
    vi.stubGlobal("Audio", FakeAudio);
    vi.stubGlobal("AudioContext", Output);
    fetch.mockImplementation((url, init) => (url.endsWith("/forward") ? Promise.resolve(Response.json({ port: 50123 })) : url.endsWith("/reach") ? Promise.resolve(new Response(null, { status: 204 })) : answer(url, init)));
    setRemoteHost({ url: "http://host.example.ts.net:48650/", token: "t0k" });
    const host = remoteHost();
    if (host) await reachHost(host);
    return remoteBackend({ tell } as unknown as Backend);
  };

  it("stops and says so when no sound comes for eight seconds in the middle of a song", async () => {
    const give = song(RATE * 10, 65_536);
    const now = await client(vi.fn(give).mockImplementationOnce(give).mockImplementation((_, init) => new Promise((_go, no) => { init?.signal?.addEventListener("abort", () => { no(new Error("aborted")); }); })));
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "performance"] });
    try {
      await now.previewPlay("7", 0);
      await settle();
      const pass = async (seconds: number) => {
        for (let second = 0; second < seconds; second += 1) {
          output().currentTime += 1;
          await vi.advanceTimersByTimeAsync(1000);
        }
      };
      await pass(6);
      expect(await now.previewState()).toMatchObject({ playing: true });
      await pass(4);
      expect(await now.previewState()).toMatchObject({ playing: false });
      expect(tell).toHaveBeenCalledWith("The host sent no audio for 8 seconds.", "Preview stopped");
    } finally {
      vi.useRealTimers();
    }
  });

  it("plays samples from a host that has them, and the file from one that does not", async () => {
    const now = await client(vi.fn(song(RATE * 3, 1_000_000)));
    await now.previewPlay("7", 1000);
    expect(await now.previewState()).toMatchObject({ track: "7", playing: true, durationMs: 3000 });
    expect(FakeAudio.last.src).toBe("");
    await now.previewStop();
    expect(await now.previewState()).toMatchObject({ track: null, playing: false });

    const older = await client(vi.fn(() => Promise.resolve(new Response(null, { status: 404 }))));
    await older.previewPlay("7", 1000);
    expect(FakeAudio.last.src).toContain("/audio/7?token=t0k&play=");
    expect(await older.previewState()).toEqual({ track: "7", playing: true, positionMs: 1000, durationMs: 120_000 });
  });
});
