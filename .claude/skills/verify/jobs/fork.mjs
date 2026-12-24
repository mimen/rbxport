// Checks rbxport's fork contracts without touching any rekordbox library: CSP overlay, IPC shapes,
// fork identity, and the fork's frontend test suite (compat, contract, gigHold, restartWhenIdle).
//
//   proof job fork
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";

const wrong = [];
const right = (what, ok, saw) => {
  if (ok) console.log(what);
  else wrong.push(`${what} (it was ${JSON.stringify(saw)?.slice(0, 160)})`);
};

try {
  const cspOut = execFileSync(process.execPath, ["scripts/fork/csp.mjs"], { encoding: "utf8" });
  const csp = JSON.parse(cspOut)?.app?.security?.csp ?? "";
  right(
    "the fork CSP drops upstream bug reports and allows server-mode forwarding",
    !csp.includes("report.rbxport.com") && csp.includes("rbxfork:") && csp.includes("127.0.0.1:*"),
    csp.slice(0, 160),
  );
} catch (error) {
  right("the fork CSP drops upstream bug reports and allows server-mode forwarding", false, String(error));
}

try {
  const actual = JSON.parse(execFileSync(process.execPath, ["scripts/fork/shapes.mjs"], { encoding: "utf8" }));
  const { compat: _compat, ...saved } = JSON.parse(readFileSync("scripts/fork/shapes.json", "utf8"));
  right(
    "saved IPC wire shapes match the Rust source",
    JSON.stringify(actual) === JSON.stringify(saved),
    JSON.stringify(actual) === JSON.stringify(saved) ? "match" : "drift",
  );
} catch (error) {
  right("saved IPC wire shapes match the Rust source", false, String(error));
}

try {
  const conf = JSON.parse(readFileSync("src-tauri/tauri.fork.conf.json", "utf8"));
  right(
    "fork identity stays separate from upstream rbxport",
    conf.identifier === "com.mimen.rbxport.fork" && conf.productName === "rbxport (Fork)",
    { identifier: conf.identifier, productName: conf.productName },
  );
} catch (error) {
  right("fork identity stays separate from upstream rbxport", false, String(error));
}

try {
  execFileSync(process.execPath, ["node_modules/vitest/vitest.mjs", "run", "src/fork/"], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  });
  right("fork compatibility, contract, gig-hold, and idle-restart tests pass", true);
} catch (error) {
  right(
    "fork compatibility, contract, gig-hold, and idle-restart tests pass",
    false,
    (error.stderr || error.stdout || String(error)).toString().slice(-240),
  );
}

if (wrong.length) {
  console.error(`NOT TRUE: ${wrong.join("; ")}`);
  process.exit(1);
}
