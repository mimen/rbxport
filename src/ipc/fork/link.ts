/**
 * Whether a client can reach its library host, for the notice `boot.ts`
 * shows over the main window when it cannot.
 *
 * Only a check decides: the forward's own connection to the host
 * (`rbxfork://localhost/reach`), then the host's `/version` with the token.
 * Traffic only asks for one. A failed request or a dropped events socket
 * runs a check, and an answered request counts as one that passed, so a
 * host that answers checks but fails requests cannot reload the window in
 * a loop.
 *
 * Between failed checks it waits for `deps.wait`, which knows when another
 * is worth making, rather than asking the host again and again.
 */
export type Reason = "refused" | "timedOut" | "tokenRefused" | "versionMismatch" | "other";

/** `run` names the host's app as it runs now, so one that restarted between two checks shows. */
export type Outcome = { ok: true; run?: string } | { ok: false; reason: Reason; message: string };

export type LinkState =
  | { status: "connecting" }
  | { status: "connected" }
  | { status: "unreachable"; reason: Reason; message: string; checking: boolean };

export interface Link {
  state(): LinkState;
  subscribe(listener: (state: LinkState) => void): () => void;
  /** Checks now, unless a check is already running. */
  check(): void;
  /** The host answered a request. */
  answered(): void;
  /** A request to the host failed, so check unless already known unreachable. */
  failed(): void;
}

/** Before the next check: 1, 2, then 4 s, and a minute once a host that answers has failed eight times. */
export const retryDelay = (failures: number) => (failures > 8 ? 60_000 : Math.min(1000 * 2 ** (failures - 1), 4000));

export function createLink(deps: { check: () => Promise<Outcome>; recovered: () => void; wait?: (reason: Reason) => Promise<unknown> }): Link {
  let state: LinkState = { status: "connecting" };
  let failures = 0;
  let checking = false;
  let run: string | undefined;
  let retry: ReturnType<typeof setTimeout> | undefined;
  /** Counts outcomes, so a wait from an earlier one starts nothing. */
  let outcomes = 0;
  const listeners = new Set<(state: LinkState) => void>();

  const set = (next: LinkState) => {
    state = next;
    for (const listener of listeners) listener(state);
  };

  const settle = (outcome: Outcome) => {
    clearTimeout(retry);
    const mine = ++outcomes;
    if (outcome.ok) {
      failures = 0;
      // The views this window holds, and the counts it compares, ended with the app that gave them.
      const restarted = run !== undefined && outcome.run !== undefined && outcome.run !== run;
      run = outcome.run ?? run;
      const was = state.status;
      if (was !== "connected") set({ status: "connected" });
      if (was === "unreachable" || restarted) deps.recovered();
      return;
    }
    failures += 1;
    set({ status: "unreachable", reason: outcome.reason, message: outcome.message, checking: false });
    const again = () => {
      if (mine === outcomes) retry = setTimeout(check, retryDelay(failures));
    };
    if (!deps.wait) return again();
    const began = Date.now();
    const waited = () => {
      // A wait that took a while saw something change, so check right away.
      if (mine === outcomes && Date.now() - began > 1500) check();
      else again();
    };
    void deps.wait(outcome.reason).then(waited, again);
  };

  const check = () => {
    if (checking) return;
    checking = true;
    if (state.status === "unreachable") set({ ...state, checking: true });
    void deps.check()
      .catch((error: unknown): Outcome => ({ ok: false, reason: "other", message: String(error) }))
      .then((outcome) => {
        checking = false;
        settle(outcome);
      });
  };

  return {
    state: () => state,
    subscribe: (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    check,
    answered: () => {
      if (state.status !== "connected") settle({ ok: true });
    },
    // While unreachable, the backoff decides when the next check runs.
    failed: () => {
      if (state.status !== "unreachable") check();
    },
  };
}
