/** @vitest-environment jsdom */
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ConfirmHost } from "@/components/ConfirmDialog";
import { __setBackend } from "@/ipc/client";
import { confirmHandler } from "@/ipc/confirmHost";
import type { Backend } from "@/ipc/types";
import { PermissionsDialog } from "@/views/library/PermissionsDialog";
import { editing, mayRestart } from "./restartWhenIdle";

declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean;
}

let playing = false;
let answer: string | null = null;
const store = new Map<string, string>();
beforeEach(() => {
  vi.stubGlobal("localStorage", { getItem: (k: string) => store.get(k) ?? null, setItem: (k: string, v: string) => store.set(k, v) });
  Object.assign(window, { __TAURI_INTERNALS__: { convertFileSrc: (path: string, scheme: string) => `${scheme}://localhost/${path}` } });
  vi.stubGlobal("fetch", vi.fn(() => Promise.resolve(Response.json({ busy: answer }))));
  __setBackend({ previewState: () => Promise.resolve({ track: null, playing, positionMs: 0, durationMs: 0 }) } as unknown as Backend);
});
afterEach(() => {
  playing = false;
  answer = null;
  store.clear();
  document.body.innerHTML = "";
});

it("restarts an idle app, once per version", async () => {
  await expect(mayRestart("2.0.0", false)).resolves.toBe(true);
  store.set("rbxfork.restartedInto", "2.0.0");
  await expect(mayRestart("2.0.0", false)).resolves.toBe(false);
  await expect(mayRestart("2.0.1", false)).resolves.toBe(true);
});

it("waits for a job, a preview, and whatever the app says", async () => {
  await expect(mayRestart("2.0.0", true)).resolves.toBe(false);
  playing = true;
  await expect(mayRestart("2.0.0", false)).resolves.toBe(false);
  playing = false;
  answer = "a stick is being written";
  await expect(mayRestart("2.0.0", false)).resolves.toBe(false);
});

it("waits for a dialog or a half-typed field, not for an empty search box", () => {
  document.body.innerHTML = '<input id="q"><input type="checkbox" id="c">';
  document.getElementById("q")?.focus();
  expect(editing()).toBe(false);
  (document.getElementById("q") as HTMLInputElement).value = "Sup";
  expect(editing()).toBe(true);
  document.getElementById("c")?.focus();
  expect(editing()).toBe(false);
  document.body.innerHTML = '<div role="alertdialog" id="rbxfork-unreachable"></div>';
  expect(editing()).toBe(false);
  document.body.innerHTML = '<div role="dialog"></div>';
  expect(editing()).toBe(true);
});

it("ignores a closed ConfirmHost dialog and waits only while it is open", async () => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  const showModalDesc = Object.getOwnPropertyDescriptor(HTMLDialogElement.prototype, "showModal");
  const closeDesc = Object.getOwnPropertyDescriptor(HTMLDialogElement.prototype, "close");
  Object.defineProperty(HTMLDialogElement.prototype, "showModal", {
    configurable: true,
    writable: true,
    value(this: HTMLDialogElement) { this.setAttribute("open", ""); },
  });
  Object.defineProperty(HTMLDialogElement.prototype, "close", {
    configurable: true,
    writable: true,
    value(this: HTMLDialogElement) { this.removeAttribute("open"); },
  });
  const host = document.createElement("div");
  document.body.append(host);
  const root = createRoot(host);
  try {
    act(() => root.render(createElement(ConfirmHost)));
    expect(editing()).toBe(false);

    let answer: Promise<boolean> | undefined;
    act(() => { answer = confirmHandler()?.("Remove track?"); });
    expect(editing()).toBe(true);

    act(() => host.querySelector<HTMLButtonElement>("button")?.click());
    await expect(answer).resolves.toBe(false);
    expect(editing()).toBe(false);

    // Upstream's first-launch permissions question, unanswered on a Mac nobody is at.
    act(() => root.render(createElement(PermissionsDialog, {
      wanted: ["folders"], onRequest: () => Promise.resolve("allowed" as const),
      onOpenSettings: () => Promise.resolve(), onDone: () => undefined,
    })));
    expect(host.querySelector("dialog[open]")).not.toBeNull();
    expect(editing()).toBe(false);
  } finally {
    act(() => root.unmount());
    host.remove();
    if (showModalDesc) Object.defineProperty(HTMLDialogElement.prototype, "showModal", showModalDesc);
    else Reflect.deleteProperty(HTMLDialogElement.prototype, "showModal");
    if (closeDesc) Object.defineProperty(HTMLDialogElement.prototype, "close", closeDesc);
    else Reflect.deleteProperty(HTMLDialogElement.prototype, "close");
  }
});
