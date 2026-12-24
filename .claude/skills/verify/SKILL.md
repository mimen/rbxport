---
name: verify
description: Check that a change to the rbxport fork works without touching any rekordbox library. Use before you say that a UI change, server mode, Remote USB, gig hold or fork config works, is fixed or is done.
---

# Verify an rbxport fork change

Never launch the Tauri desktop app on a Mac with `~/Library/Pioneer/rekordbox`.

```bash
~/Documents/milad-vault/ClaudeConfig/bin/proof run        # built mock UI in a browser (RBL_MOCK=1)
~/Documents/milad-vault/ClaudeConfig/bin/proof job all    # fork CSP, IPC shapes, identity, and fork tests
~/Documents/milad-vault/ClaudeConfig/bin/proof say        # lines and pictures for your reply
```

| Check | What it proves |
|---|---|
| `proof run` | The built mock frontend (`RBL_MOCK=1`) renders and responds without touching rekordbox |
| `proof job fork` | The fork CSP overlay, Rust/TS IPC shapes, fork bundle identity, gig-hold, and idle-restart rules hold |
| `scripts/fork/check.sh` | Full upstream and fork lint, typecheck, frontend tests, and Rust tests under `RB_LITE_TEST=1` |

Before merging any Rust or upstream sync change, run `scripts/fork/check.sh`.

This Mac has a rekordbox library, so the native Tauri window, audio playback, real USB sticks, and `scripts/fork/e2e-client.sh` cannot run here. Release builds run `scripts/fork/e2e-client.sh` on the Mac Mini instead.
