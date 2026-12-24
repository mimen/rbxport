# rbxport

> **This checkout is a fork.** Read [FORK.md](FORK.md) and the `fork` skill before changing anything: fork code goes in fork-owned files, upstream files get only small `fork:` hooks, and every touched upstream file is listed in FORK.md.
>
> **Protect the rekordbox library.** Never launch the app (`pnpm dev`, `pnpm tauri dev`, or a built bundle) on a machine that has a rekordbox library at `~/Library/Pioneer/rekordbox`. Run Rust tests only with `RB_LITE_TEST=1`. Launches and update tests happen on the Mac Mini, which has no library.
>
> **Before you say a change works,** run `~/Documents/milad-vault/ClaudeConfig/bin/proof run` for UI or `~/Documents/milad-vault/ClaudeConfig/bin/proof job all` for fork contracts, plus `scripts/fork/check.sh` for Rust changes ([verify](.claude/skills/verify/SKILL.md)).

Upstream's developer docs start at [docs/README.md](docs/README.md) and [CONTRIBUTING.md](CONTRIBUTING.md).
