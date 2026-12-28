/**
 * Restarts into an update that is already downloaded, once nothing here is
 * playing, syncing or being edited (Milad, 2026-12-23), so no Mac runs an
 * old build for days. `idle.rs` answers for the app and the Mac; the page
 * adds what only it knows.
 */
import { useEffect, useRef } from "react";

import { getBackend } from "@/ipc/client";
import { appBusy } from "@/ipc/fork/remote";
import { inGigHold } from "./gigHold";
import type { Updater } from "@/store/useUpdater";

const EVERY_MS = 60_000;
/** The version last restarted into, so one that does not take is not tried forever. */
const TRIED_KEY = "rbxfork.restartedInto";

/** A dialog, or a text field with something half typed in it. */
export function editing(): boolean {
  // Native <dialog> elements (such as the always-mounted ConfirmHost) stay in the DOM when closed.
  // The first launch's permissions question stays up until someone answers it, which on an unattended host is never;
  // a restart only asks it again.
  if (document.querySelector("[role=dialog]:not(dialog), [role=alertdialog]:not(dialog):not(#rbxfork-unreachable), dialog[open]:not([aria-labelledby=permissions-title])")) return true;
  const at = document.activeElement;
  return at instanceof HTMLTextAreaElement || (at instanceof HTMLElement && at.isContentEditable) ||
    (at instanceof HTMLInputElement && at.value !== "" && !["checkbox", "radio", "range", "button"].includes(at.type));
}

export async function mayRestart(version: string, busy: boolean): Promise<boolean> {
  if (busy || editing() || localStorage.getItem(TRIED_KEY) === version || inGigHold()) return false;
  if ((await (await getBackend()).previewState()).playing) return false;
  return (await appBusy()) === null;
}

export function useRestartWhenIdle(updater: Updater, busy: boolean): void {
  const latest = useRef({ updater, busy });
  useEffect(() => { latest.current = { updater, busy }; });
  const version = updater.state.phase === "ready" ? updater.state.ready.version : null;
  useEffect(() => {
    if (version === null || !("__TAURI_INTERNALS__" in window)) return;
    let live = true;
    let timer: ReturnType<typeof setTimeout>;
    const look = async () => {
      const may = await mayRestart(version, latest.current.busy).catch(() => false);
      if (!live) return;
      // Asked again: the answers above took a moment.
      if (may && !latest.current.busy && !editing()) {
        localStorage.setItem(TRIED_KEY, version);
        latest.current.updater.restart();
        return;
      }
      timer = setTimeout(() => void look(), EVERY_MS);
    };
    timer = setTimeout(() => void look(), EVERY_MS);
    return () => { live = false; clearTimeout(timer); };
  }, [version]);
}
