#!/usr/bin/env node
// What a client and a host must agree on, read from the Rust source: every command a client
// sends to the host with its arguments and answer, the Remote USB wire, and every type those
// name. `src/fork/compat.test.ts` compares it with the saved `scripts/fork/shapes.json`.
//
//   node scripts/fork/shapes.mjs            print the shapes as JSON
//   node scripts/fork/shapes.mjs --save     save them, after a decision about COMPAT
//   node scripts/fork/shapes.mjs --against <git ref>   say what changed since a ref
import { execFileSync } from "node:child_process";
import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..", "..");
export const SAVED = join(root, "scripts/fork/shapes.json");
/** Remote USB's bodies, which no command names. */
const WIRE = ["SelectionRequest", "Answer", "SyncStateRequest"];
/** Handed to a command by Tauri, never sent. */
const INJECTED = /^(?:tauri::)?(?:State|AppHandle|WebviewWindow|Window|Webview|ipc::Request|ipc::CommandScope)\b/;

function working() {
  const files = {};
  const walk = (dir) => {
    for (const entry of readdirSync(join(root, dir), { withFileTypes: true })) {
      const path = `${dir}/${entry.name}`;
      if (entry.isDirectory()) walk(path);
      else if (path.endsWith(".rs")) files[path] = readFileSync(join(root, path), "utf8");
    }
  };
  walk("src-tauri/src");
  for (const crate of readdirSync(join(root, "crates"), { withFileTypes: true })) {
    if (crate.isDirectory()) walk(`crates/${crate.name}/src`);
  }
  return files;
}

function atRef(ref) {
  const git = (...args) => execFileSync("git", ["-C", root, ...args], { encoding: "utf8", maxBuffer: 1 << 28 });
  const paths = git("ls-tree", "-r", "--name-only", ref, "src-tauri/src", "crates")
    .split("\n").filter((p) => p.endsWith(".rs") && /^(?:src-tauri\/src|crates\/[^/]+\/src)\//.test(p));
  return Object.fromEntries(paths.map((p) => [p, git("show", `${ref}:${p}`)]));
}

/** Blanks comments, keeping string literals. */
const uncomment = (text) => text.replace(/"(?:\\.|[^"\\])*"|\/\*[\s\S]*?\*\/|\/\/[^\n]*/g, (m) => (m[0] === '"' ? m : ""));

/** From an opening bracket at `at`, the index past its partner. */
function closing(text, at) {
  const pairs = { "(": ")", "{": "}", "[": "]", "<": ">" };
  const open = text[at];
  const close = pairs[open];
  let depth = 0;
  for (let i = at; i < text.length; i++) {
    if (text[i] === '"') { while (text[++i] !== '"') if (text[i] === "\\") i++; continue; }
    if (text[i] === open) depth++;
    else if (text[i] === close && !(close === ">" && text[i - 1] === "-") && --depth === 0) return i + 1;
  }
  return text.length;
}

function split(text) {
  const parts = [];
  let depth = 0, start = 0;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === '"') { while (text[++i] !== '"') if (text[i] === "\\") i++; continue; }
    if ("([{<".includes(c)) depth++;
    else if (")]}".includes(c) || (c === ">" && text[i - 1] !== "-")) depth--;
    else if (c === "," && depth === 0) { parts.push(text.slice(start, i)); start = i + 1; }
  }
  parts.push(text.slice(start));
  return parts.map((p) => p.trim()).filter(Boolean);
}

const tidy = (text) => text.replace(/\s+/g, " ").replace(/\b(?:crate|super|self|std|core)::/g, "").trim();
const attributes = (text) => {
  const found = [];
  let rest = text.trim();
  while (rest.startsWith("#[")) {
    const end = closing(rest, 1);
    const inner = tidy(rest.slice(2, end - 1));
    if (inner.startsWith("serde")) found.push(inner);
    rest = rest.slice(end).trim();
  }
  return { serde: found.sort(), rest };
};

export function shapes(files) {
  const commands = {};
  const types = {};
  for (const [path, source] of Object.entries(files)) {
    const text = uncomment(source).replace(/#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*mod \w+ \{[\s\S]*$/, "");
    for (const match of text.matchAll(/#\[tauri::command[^\]]*\]/g)) {
      const fn = /\bfn\s+(\w+)\s*/g;
      fn.lastIndex = match.index;
      const name = fn.exec(text);
      if (!name) continue;
      let at = fn.lastIndex;
      if (text[at] === "<") at = text.indexOf("(", closing(text, at));
      const end = closing(text, at);
      const args = Object.fromEntries(split(text.slice(at + 1, end - 1))
        .map((arg) => tidy(attributes(arg).rest).split(/\s*:\s*(.*)/s))
        .filter(([, type]) => type && !INJECTED.test(type))
        .map(([arg, type]) => [arg.replace(/^mut /, ""), type]));
      const answer = /^\s*->\s*([^{]+?)\s*(?:where\b[^{]*)?\{/.exec(text.slice(end))?.[1];
      commands[name[1]] = { args, answer: tidy(answer ?? "()") };
    }
    for (const match of text.matchAll(/((?:#\[(?:[^\][]|\[[^\]]*\])*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?(struct|enum)\s+(\w+)/g)) {
      const [all, attrs, kind, name] = match;
      if (!/\b(?:Serialize|Deserialize)\b/.test(attrs)) continue;
      let at = match.index + all.length;
      if (text[at] === "<") at = closing(text, at);
      while (/\s/.test(text[at])) at++;
      const fields = {};
      if (text[at] === "{" || text[at] === "(") {
        split(text.slice(at + 1, closing(text, at) - 1)).forEach((field, index) => {
          const { serde, rest } = attributes(field);
          const plain = tidy(rest).replace(/^pub(?:\([^)]*\))? /, "");
          const named = kind === "struct" && text[at] === "{" ? /^(\w+): (.*)$/s.exec(plain) : null;
          const variant = kind === "enum" ? /^(\w+)(.*)$/s.exec(plain) : null;
          const [key, type] = named ? [named[1], named[2]] : variant ? [variant[1], variant[2].trim()] : [String(index), plain];
          fields[key] = [...serde, type].filter(Boolean).join(" ");
        });
      }
      const shape = { kind, serde: attributes(attrs).serde, reads: /\bDeserialize\b/.test(attrs), fields };
      (types[name] ??= []).push({ path, ...shape });
    }
  }
  return { commands, types };
}

/** Only what the host's commands and the USB wire reach. */
export function shared(files, routes) {
  const { commands, types } = shapes(files);
  const lib = uncomment(files["src-tauri/src/lib.rs"]);
  const start = lib.indexOf("generate_handler![");
  const listed = new Set(split(lib.slice(lib.indexOf("[", start) + 1, closing(lib, lib.indexOf("[", start)) - 1)).map((e) => e.split("::").pop().trim()));
  const out = { commands: {}, types: {} };
  // Not saved: every command the host still takes, whether or not a client sends it.
  Object.defineProperty(out, "served", { value: listed });
  const visit = (text) => {
    for (const [name] of text.matchAll(/\b[A-Z]\w*/g)) {
      if (out.types[name] || !types[name]) continue;
      out.types[name] = types[name].map(({ path: _, ...shape }) => shape)
        .sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
      for (const shape of out.types[name]) for (const field of Object.values(shape.fields)) visit(field);
    }
  };
  for (const name of [...listed].sort()) {
    if (routes.has(name) || !commands[name]) continue;
    out.commands[name] = commands[name];
    visit(Object.values(commands[name].args).join(" "));
    visit(commands[name].answer);
  }
  WIRE.forEach(visit);
  out.types = Object.fromEntries(Object.entries(out.types).sort(([a], [b]) => a.localeCompare(b)));
  return out;
}

const optional = (type) => /\bOption<|serde\(default\b|, default\b/.test(type);
/** `AppResult<()>` and `()` reach the client as the same `null`. */
const answered = (type) => type.replace(/^AppResult<(.*)>$/, "$1");

/**
 * What changed from `before` to `now`. `breaking` means one build would misread or refuse
 * the other, so COMPAT goes up. `added` is safe: the older side ignores it or lacks a feature.
 */
export function compare(before, now) {
  const breaking = [], added = [];
  for (const [name, was] of Object.entries(before.commands)) {
    const is = now.commands[name];
    // One a client now runs itself is still there for an older client.
    if (!is && now.served?.has(name)) { added.push(`command ${name} is no longer sent`); continue; }
    if (!is) { breaking.push(`command ${name} is gone`); continue; }
    if (answered(is.answer) !== answered(was.answer)) breaking.push(`command ${name} answers ${is.answer}, was ${was.answer}`);
    for (const [arg, type] of Object.entries(was.args)) {
      if (is.args[arg] !== type) breaking.push(`command ${name} argument ${arg}: ${is.args[arg] ?? "gone"}, was ${type}`);
    }
    for (const [arg, type] of Object.entries(is.args)) {
      if (!(arg in was.args)) (optional(type) ? added : breaking).push(`command ${name} takes a new ${arg}: ${type}`);
    }
  }
  for (const name of Object.keys(now.commands)) if (!before.commands[name]) added.push(`command ${name} is new`);
  for (const [name, was] of Object.entries(before.types)) {
    const is = now.types[name];
    if (!is) continue; // Whatever used it changed too, and is reported there.
    if (was.length !== 1 || is.length !== 1) {
      if (JSON.stringify(was) !== JSON.stringify(is)) breaking.push(`one of the types named ${name} changed`);
      continue;
    }
    const [a, b] = [was[0], is[0]];
    if (a.kind !== b.kind || JSON.stringify(a.serde) !== JSON.stringify(b.serde)) breaking.push(`type ${name} is written differently`);
    for (const [field, type] of Object.entries(a.fields)) {
      if (b.fields[field] !== type) breaking.push(`${name}.${field}: ${b.fields[field] ?? "gone"}, was ${type}`);
    }
    for (const [field, type] of Object.entries(b.fields)) {
      if (field in a.fields) continue;
      // A page built for a new required field would find nothing there on an older host.
      const omitted = !b.reads && type.includes("skip_serializing_if");
      const safe = b.kind === "struct" && (optional(type) || omitted || b.serde.some((s) => /\bdefault\b/.test(s)));
      (safe ? added : breaking).push(`${name}.${field} is new: ${type}`);
    }
  }
  return { breaking, added };
}

/** Commands a client never sends to the host, from remote.ts's ROUTES. */
export function localRoutes(source) {
  const table = source.slice(source.indexOf("export const ROUTES"), source.indexOf("\n};", source.indexOf("export const ROUTES")));
  return new Set([...table.matchAll(/^\s+(\w+): "/gm)].map((m) => m[1]));
}

export function current() {
  return shared(working(), localRoutes(readFileSync(join(root, "src/ipc/fork/remote.ts"), "utf8")));
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [flag, ref] = process.argv.slice(2);
  const now = current();
  if (flag === "--save") {
    const compat = Number(/COMPAT: u32 = (\d+)/.exec(readFileSync(join(root, "src-tauri/src/fork/compat.rs"), "utf8"))[1]);
    writeFileSync(SAVED, `${JSON.stringify({ compat, ...now }, null, 1)}\n`);
  }
  else if (flag === "--against") {
    const routes = localRoutes(readFileSync(join(root, "src/ipc/fork/remote.ts"), "utf8"));
    const { breaking, added } = compare(shared(atRef(ref), routes), process.argv[4] ? shared(atRef(process.argv[4]), routes) : now);
    console.log([...breaking.map((l) => `BREAKING  ${l}`), ...added.map((l) => `added     ${l}`)].join("\n") || "no change");
  } else console.log(JSON.stringify(now, null, 1));
}
