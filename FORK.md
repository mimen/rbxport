---
upstream: chrisle/rbxport
sync_tags: v*
check: scripts/fork/check.sh
release: scripts/fork/release.sh
hold: scripts/fork/gig-hold.mjs
---

# rbxport fork

Milad's fork of [chrisle/rbxport](https://github.com/chrisle/rbxport), started from upstream `v1.8.2` on 2026-10-16. It exists to ship its own signed builds, to follow upstream releases, and to carry server mode. Rules for changing anything here are in the `fork` skill.

Upstream releases from `dev`, tags each release `vX.Y.Z`, and fast-forwards `main` to the tag. The fork tracks those tags, never `dev`, so `main` only ever holds released upstream code. The hub's nightly Updates job merges each new tag and runs the release.

**Identity.** The app ships as "rbxport (Fork)", bundle id `com.mimen.rbxport.fork`. All identity values live in [`src-tauri/tauri.fork.conf.json`](src-tauri/tauri.fork.conf.json), which `tauri build --config` merges over upstream's `tauri.conf.json`, so no upstream file is edited.

**Releases.** [`scripts/fork/release.sh`](scripts/fork/release.sh) builds on the Mac Mini, signs with the "T3 Code Fork Signing" certificate (team `458KZD965T`), and publishes the dmg, the updater archive, its signature, and `latest.json` as the latest release on mimen/rbxport. Versions are `<upstream version>-fork.<yyyymmdd>.<HHMM UTC>`, set in the build worktree only. Installed apps check `releases/latest/download/latest.json` and take updates signed by the key in the 1Password item "rbxport Fork Updater Key". Losing that key strands every installed copy.

**Switched off in fork builds.** Sentry stays off because the release builds with no DSN. Bug reports go to upstream's `report.rbxport.com`, so the release drops that origin from the CSP it passes to `tauri build`, and the Report a Bug window cannot reach it.

**Shared with upstream's app.** rbxport names its data directory `~/Library/Application Support/rbxport` in code rather than from the bundle id, so the fork and upstream's app share preferences, logs, and backups, and they act on the same rekordbox library and USB sticks. Install one or the other on a machine, never both.

**Checks.** [`scripts/fork/check.sh`](scripts/fork/check.sh) runs upstream's frontend lint, typecheck, and unit tests and the Rust workspace tests under `RB_LITE_TEST=1`, which refuses writes to an installed rekordbox library. It skips two wall-clock deck tests that upstream CI runs but the hub's headless sessions fail on timer coalescing; their reasons are in the script.

**Server mode.** One machine serves its library and the fork app on other machines browses and edits it over Tailscale. On the host, Preferences › Server › Serve this library starts a server on port 48650, on 127.0.0.1 and the machine's Tailscale address, saved in `~/Library/Application Support/rbxport/fork-server.json`. Off by default. A client enters the host's MagicDNS address and token under Remote host.

- Commands are not re-implemented. [`src-tauri/src/fork/server.rs`](src-tauri/src/fork/server.rs) turns `POST /invoke/<command>` into the `InvokeRequest` the webview would have sent and delivers it to the main webview, so upstream's `generate_handler!` runs it. The accepted names are that list, read from `lib.rs` at compile time ([`commands.rs`](src-tauri/src/fork/commands.rs)), so upstream adding a command needs no fork edit.
- `GET /events` is a WebSocket that forwards whichever app events the client names. `GET /artwork/<id>` runs `protocol.rs`. `GET /audio/<id>` serves the file with range requests. `GET /version` names the build.
- Every request from another machine needs the token. Loopback needs none unless it carries an `Origin` header, so a web page on the host cannot drive it. `/invoke`, `/events` and the USB routes refuse a client they can't work with, with a `versionMismatch` error that names the Mac to update.
- **Which builds work together.** Both sides compare `COMPAT` ([`compat.rs`](src-tauri/src/fork/compat.rs), [`compat.ts`](src/ipc/fork/compat.ts)), not versions, so a release on one Mac doesn't lock out the others. [`scripts/fork/shapes.mjs`](scripts/fork/shapes.mjs) reads every command, argument and type the two exchange, and `src/fork/compat.test.ts` fails when one changes. Its message says whether to raise `COMPAT` or only save the shapes. **An upstream sync that trips it must follow that message.** A client from before the number needs the very same version.
- On a client, [`src/ipc/fork/remote.ts`](src/ipc/fork/remote.ts) routes each command: window, menu, update, audio-engine and stick-only commands run locally, USB exports go through Remote USB below, file dialogs, importing from a stick, LINK and the decks are refused with a note, and everything else goes to the host. [`src/fork/remote.css`](src/fork/remote.css) hides the controls for what only the host can do.
- A client's page never talks to the host itself. A release window's page is `tauri://localhost`, which WebKit treats as secure, so it blocks `http://` and `ws://` to another machine as mixed content (a debug window, at `http://localhost:1420`, does not). [`src-tauri/src/fork/forward.rs`](src-tauri/src/fork/forward.rs) holds a port on 127.0.0.1 for each host, asked for over `rbxfork://localhost/forward`, and pipes its bytes to the host unchanged. It forwards only to a `*.ts.net` name.
- When the host does not answer, the client's main window says so instead of loading forever. [`src/ipc/fork/link.ts`](src/ipc/fork/link.ts) holds connecting, connected or unreachable, with why: refused, timed out, token refused, version mismatch. A check is the forward's own connection to the host (`rbxfork://localhost/reach`, three seconds at most) and then `/version`. A failed request or a dropped events socket runs one; while unreachable the client sends the host nothing. It waits in `forward.rs` for the host to take connections (`rbxfork://localhost/up`), or, after a refusal, for its app to go away (`/gone`), and then checks again. [`src/fork/unreachable.ts`](src/fork/unreachable.ts) shows the notice, logs `Can't reach the library on <host> (<reason>)`, and reloads the window once the host answers. A preview that errors or gets no audio for eight seconds stops and says so.
- **Idle is quiet.** Upstream's page polls `backup_progress` and `library_summary`. The host pushes both over `/events` when they change (`watch` in `server.rs`), and the client answers the polls from that until it sends a command or the library changes. The host also says it is alive every 10 seconds, so a client notices when it sleeps.
- **Updates itself.** The app looks for an update every hour, not only at launch, and restarts into it once nothing is playing, syncing or being edited, PRO DJ LINK is off, no client or script has used the server for 5 minutes, and nobody has touched the Mac for 10 ([`idle.rs`](src-tauri/src/fork/idle.rs), [`restartWhenIdle.ts`](src/fork/restartWhenIdle.ts)). It tries each version once.
- **Gig hold.** From two days before a gig until the day after, nothing is released, and the app neither fetches an update nor restarts into one by itself. Checking by hand still works. [`gig-hold.mjs`](scripts/fork/gig-hold.mjs) reads them from two tables in the vault and from every show on AUF's public site, and holds when it cannot read one; `release.sh` and the nightly job obey it, and each build carries the held days, scrambled, because builds are public. Any other date goes in the vault's `Workspaces/Music/Sprout/Update holds.md`, never in this public repository.
- The CSP allows that forward, `127.0.0.1`, through the overlay [`scripts/fork/csp.mjs`](scripts/fork/csp.mjs) prints for `tauri build --config`.
- **Remote USB.** A stick plugged into the client takes the host's playlists and tracks through the Sync Manager, Export Playlist and Export Track. The client sends the host the stick's manifest, sync record and export root. [`usb.rs`](src-tauri/src/fork/usb.rs) on the host runs upstream's own selection builders on those at `POST /usb/selection` and answers with the selection and every host file it names, each with its revision. The client then runs upstream's exporter on its own stick, with each host file registered in [`fork_sources.rs`](crates/rbl-export/src/fork_sources.rs) under the host's path and revision, so a stick's record is the same whichever Mac wrote it and a song it already holds needs no bytes. A file not here yet is an unreadable placeholder of the right size; the exporter's read of it fetches it.
  - [`fetch.rs`](src-tauri/src/fork/fetch.rs) downloads from `GET /usb/file`, up to four at once, into `cache/fork-remote/<host>/<host path>` under the state directory, at most 20 GB with the least recently used going first. A dropped download goes on where it stopped. A host silent for 8 seconds is asked again, for 75 seconds in all. A file that changes on the host is refused by revision, and the sync starts over with a new selection.
  - `device_sync_state` reads the stick here and asks `POST /usb/sync-state` for the last selection. The space estimate is not available on a client.
- **A pulled stick still plays.** [`fork_order.rs`](crates/rbl-export/src/fork_order.rs) publishes new files first, then the libraries, and removes last. [`fork_keep.rs`](crates/rbl-core/src/fork_keep.rs) copies a file aside before one rename replaces it, so no name is ever without a file. A renamed song keeps its old copy until the libraries have switched, when the stick has room for both.
- **The way back.** Preferences › Server goes back to the last release with the old stick writer ([`steady.rs`](src-tauri/src/fork/steady.rs)) and turns automatic updates off, until a stick from the new writer has played on a real player. Remove it then.
- The check covers it: every name in the table dispatches through the HTTP route, every command the client sends exists on the server, and wrong tokens and other versions are refused. Before publishing, `release.sh` runs [`scripts/fork/e2e-client.sh`](scripts/fork/e2e-client.sh), which launches the built release app as a client of a stopped stub host, fails unless it logs the host unreachable, then starts the stub and fails unless the client recovers and the host sees its invoke and its events socket.

**Date Created.** `set_track_field` takes `dateCreated` with a `YYYY-MM-DD` date and refuses anything else. Milad's library uses DateCreated for the date a track was discovered, while Date Added (`StockDate`) stays the import date. It goes through the same undo history and rekordbox-running refusal as every field edit. A smart rule on Date Created reads DateCreated, in the app and at export, and exports carry it in the pdb's DATE_CREATED slot and OneLibrary while players keep showing DATE ADDED from StockDate. The panel's Date Created box stays read-only; the field is for scripted and remote callers.

| Path | Why |
| ---- | --- |
| `src-tauri/src/lib.rs` | Server mode: `mod fork;` and `.plugin(crate::fork::plugin())` |
| `src-tauri/Cargo.toml` | Server mode: axum, tokio, tower, tower-http and if-addrs for the library server; reqwest and filetime for Remote USB's downloads |
| `Cargo.lock` | The server's and Remote USB's dependencies |
| `src-tauri/src/commands.rs` | Remote USB: `pub(crate)` on the selection builders (including `ExportSelection::for_stick_inspected`), `reserve_export`, `ExportReservation` and the fields and check it uses, `write_export_registered`, `set_export_stage`, `set_export_failure` |
| `crates/rbl-export/src/estimate.rs` | Upstream fix carried: a track carried from the stick whose file is still at its own path counts as kept, not copied, as the export already treats it (`retained_audio`). Without it the first sync of a stick rekordbox exported asks for space for every track already on it |
| `crates/rbl-export/tests/rekordbox_stick.rs` | The test for that fix |
| `crates/rbl-export/src/plan.rs` | That fix, in upstream's legacy-owner test: it checked `reuse_bytes == 0` to mean track 42's old copy is not adopted, which the stick's own catalog track now adds to; the test checks track 42's action instead |
| `crates/rbl-core/src/lib.rs` | Pulled sticks: `mod fork_keep;` |
| `crates/rbl-core/src/durable.rs` | Pulled sticks: a replaced file is copied aside, not moved, before the new one takes its name, in a publication and its rollback. A moved song goes back in its place in the order |
| `crates/rbl-export/src/lib.rs` | Pulled sticks: `fork_order::sort` and `old_names`. Remote USB: `fork_sources::ready` before a source is read, `name` in artwork recipes, `published` for the sealed manifest |
| `crates/rbl-export/src/incremental.rs` | Remote USB: revisions, names and reads of a source that lives on the host go through `fork_sources` |
| `crates/rbl-export/src/manifest.rs` | Remote USB: revisions, names and reads of a source that lives on the host go through `fork_sources` |
| `crates/rbl-export/src/cache.rs` | Remote USB: revisions, names and reads of a source that lives on the host go through `fork_sources` |
| `crates/rbl-export/src/prepared_audio.rs` | Pulled sticks: a song that is another recording now gets a new name, so the old libraries keep the old one until they are replaced |
| `crates/rbl-export/src/fat_limit.rs` | Remote USB: revisions, names and reads of a source that lives on the host go through `fork_sources` |
| `src/ipc/invoke.ts` | Server mode: `tauriInvoke` wraps its function in `withRemote` |
| `src/ipc/client.ts` | Server mode: `subscribe` takes host events, `getBackend` wraps the backend, native drag-out off on a client |
| `src/ipc/artwork.ts` | Server mode: artwork from the host on a client |
| `src/main.tsx` | Server mode: `import "./fork/boot"` |
| `src/views/settings/Preferences.tsx` | Server mode: the Server pane |
| `src/app/App.tsx` | Server mode: `useRestartWhenIdle` beside the updater, given the page's running jobs |
| `src/store/useUpdater.ts` | Server mode: `useRecheck` looks for updates every hour while the app is open, by the same preference |
| `crates/rbl-db/src/write.rs` | Date Created: `TrackField::DateCreated` (wire name `dateCreated`, `YYYY-MM-DD` only, checked in fork-owned `fork_date_created.rs`) and `DateCreated` in `WRITABLE_COLUMNS` so undo can restore it. `StockDate` is never written |
| `crates/rbl-db/src/lib.rs` | Date Created: `mod fork_date_created;` |
| `crates/rbl-index/src/smart.rs` | Upstream fix carried: a Date Created smart rule read `StockDate`; it now reads `DateCreated` |
