/**
 * Plays a song's samples as they come from the host (`sound.rs`), for the preview.
 *
 * An `<audio>` element waits 0.3 to 4 seconds before a long song sounds, even with its first bytes at hand. This one
 * starts as soon as `START` of sound is there.
 */

export const RATE = 44_100;
/** Two channels of 16 bits. */
const FRAME = 4;
export const KIND = "audio/x-rbxport-sound";
/** Seconds of sound held before it starts, or goes on after it ran dry: a lost packet on a slow line costs about as much. */
const START = 0.2;
/** Seconds held ahead of the playhead. No more is asked for, so little is fetched that nobody plays. */
const AHEAD = 20;
/** Seconds asked for at once. WebKit takes a whole answer as fast as it comes, however slowly it is read here. */
const PART = 5;
/** The output sleeps this long after the last play, as an open one keeps the Mac's audio awake. Waking takes 0.6 s. */
const SLEEP_MS = 300_000;
/** An output whose clock stands still this long never sounds again, and a new one takes its place. */
const STILL_MS = 2000;
/** How many outputs one play tries. */
const OUTPUTS = 3;

/** The host cannot give this song's samples, so the file has to be played. */
export class NoSamples extends Error {}

interface Play {
  /** The song's frame that `began` stands for. */
  frame: number;
  /** When `frame` sounds, on the output's clock, or null while it waits for sound. */
  began: number | null;
  /** The song's frame after the last one put on the clock. */
  next: number;
  total: number;
  over: boolean;
  stop: AbortController;
  sources: Set<AudioBufferSourceNode>;
  /** Looks whether the output's clock runs. */
  look?: ReturnType<typeof setTimeout>;
}

export interface SoundPlayer {
  /** Resolves when it sounds. `lost` is told when it breaks off later. */
  play: (url: string, positionMs: number, lost: (error: Error) => void) => Promise<void>;
  stop: () => void;
  /** Whether it plays and has nothing to sound. */
  dry: () => boolean;
  state: () => { playing: boolean; positionMs: number; durationMs: number };
}

export function createSoundPlayer(output: () => AudioContext = () => new AudioContext({ sampleRate: RATE, latencyHint: "interactive" })): SoundPlayer {
  let context: AudioContext | null = null;
  let current: Play | null = null;
  let sleep: ReturnType<typeof setTimeout> | undefined;

  const position = (play: Play): number => {
    if (play.began === null || context === null) return play.frame;
    const heard = context.currentTime - (context.outputLatency || 0) - play.began;
    return Math.min(play.next, play.frame + Math.max(0, heard) * RATE);
  };

  const end = (play: Play) => {
    if (play.over) return;
    play.frame = position(play);
    play.began = null;
    play.over = true;
    play.stop.abort();
    clearTimeout(play.look);
    for (const source of play.sources) source.stop();
    play.sources.clear();
    clearTimeout(sleep);
    sleep = setTimeout(() => void context?.suspend(), SLEEP_MS);
  };

  /** Puts samples on the clock right behind the last ones, or starts the clock anew if those are over. */
  const put = (play: Play, to: AudioContext, samples: Int16Array) => {
    const frames = samples.length / 2;
    const buffer = to.createBuffer(2, frames, RATE);
    for (let channel = 0; channel < 2; channel += 1) {
      const into = buffer.getChannelData(channel);
      for (let at = 0; at < frames; at += 1) into[at] = (samples[at * 2 + channel] ?? 0) / 32_768;
    }
    const now = to.currentTime + 0.005;
    if (play.began === null || play.began + (play.next - play.frame) / RATE < now) {
      play.began = now;
      play.frame = play.next;
    }
    const source = to.createBufferSource();
    source.buffer = buffer;
    source.connect(to.destination);
    source.onended = () => {
      play.sources.delete(source);
      if (play.sources.size === 0 && play.next >= play.total && !play.over) {
        play.frame = play.total;
        play.next = play.total;
        end(play);
      }
    };
    source.start(play.began + (play.next - play.frame) / RATE);
    play.sources.add(source);
    play.next += frames;
  };

  /** What sounds later than now, in seconds. */
  const ahead = (play: Play, to: AudioContext) => (play.began === null ? 0 : play.began + (play.next - play.frame) / RATE - to.currentTime);

  const run = async (play: Play, to: AudioContext, url: string, sounds: () => void) => {
    // Bytes that came and are not on the clock yet.
    let waiting = new Uint8Array(0);
    let asked = play.next;
    const flush = (last: boolean) => {
      const frames = Math.floor(waiting.length / FRAME);
      if (frames === 0 || (!last && ahead(play, to) <= 0 && frames < START * RATE)) return;
      put(play, to, new Int16Array(waiting.buffer.slice(waiting.byteOffset, waiting.byteOffset + frames * FRAME)));
      waiting = waiting.slice(frames * FRAME);
      sounds();
    };
    while (!play.over && asked < play.total) {
      while (ahead(play, to) + PART > AHEAD) {
        await new Promise((go) => setTimeout(go, 250));
        if (play.over) return;
      }
      const response = await fetch(url, { headers: { range: `bytes=${asked * FRAME}-${(asked + PART * RATE) * FRAME - 1}` }, signal: play.stop.signal });
      if (response.headers.get("content-type") !== KIND) throw new NoSamples();
      const size = Number(/\/(\d+)$/.exec(response.headers.get("content-range") ?? "")?.[1]);
      if (response.status !== 206 || !(size > 0) || !response.body) throw new NoSamples();
      play.total = Math.floor(size / FRAME);
      // An answer ends where the part that is held here ends, and the next question goes on from there.
      const reader = response.body.getReader();
      let got = 0;
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        got += value.length;
        const joined = new Uint8Array(waiting.length + value.length);
        joined.set(waiting);
        joined.set(value, waiting.length);
        waiting = joined;
        flush(asked * FRAME + got >= play.total * FRAME);
        if (play.over) return;
      }
      if (got < FRAME) throw new Error("The host sent no sound.");
      asked += Math.floor(got / FRAME);
      waiting = waiting.slice(0, waiting.length - (got % FRAME));
    }
    flush(true);
  };

  const start = (url: string, from: number, lost: (error: Error) => void, outputs: number) => new Promise<void>((resolve, reject) => {
    if (current) end(current);
    clearTimeout(sleep);
    const to = (context ??= output());
    const play: Play = { frame: from, began: null, next: from, total: Infinity, over: false, stop: new AbortController(), sources: new Set() };
    current = play;
    let [told, replaced] = [false, false];
    const sounds = () => { told = true; resolve(); };
    const fails = (error: unknown) => {
      const why = error instanceof Error ? error : new Error(String(error));
      if (told) lost(why);
      else reject(why);
      told = true;
    };
    let clock = to.currentTime;
    const look = () => {
      if (to.currentTime !== clock) {
        clock = to.currentTime;
        play.look = setTimeout(look, STILL_MS);
        return;
      }
      end(play);
      context = null;
      void to.close();
      replaced = outputs > 1;
      if (replaced) start(url, Math.round(play.frame), lost, outputs - 1).then(sounds, fails);
      else fails(new Error("This Mac's sound output does not start."));
    };
    play.look = setTimeout(look, STILL_MS);
    // Not waited for: what comes meanwhile sounds once it is awake, and `look` sees to one that never is.
    if (to.state !== "running") to.resume().catch(() => undefined);
    run(play, to, url, sounds).then(
      () => { if (!told) end(play); sounds(); },
      (error: unknown) => {
        // Stopped, or another play took its place: nobody waits for this one. A new output tells for itself.
        if (play.over) { if (!replaced) sounds(); return; }
        end(play);
        fails(error);
      },
    );
  });

  return {
    play: (url, positionMs, lost) => start(url, Math.max(0, Math.round((positionMs / 1000) * RATE)), lost, OUTPUTS),
    stop: () => {
      if (current) end(current);
    },
    dry: () => current !== null && !current.over && context !== null && ahead(current, context) <= 0,
    state: () => ({
      playing: current !== null && !current.over,
      positionMs: current ? (position(current) / RATE) * 1000 : 0,
      durationMs: current && Number.isFinite(current.total) ? (current.total / RATE) * 1000 : 0,
    }),
  };
}
