/** @vitest-environment jsdom */
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { __setBackend } from "@/ipc/client";
import type { Backend } from "@/ipc/types";
import { editing, mayRestart } from "./restartWhenIdle";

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
