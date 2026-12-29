#!/usr/bin/env bash
# The gate every fork change and upstream sync must pass before landing: upstream's own
# frontend and Rust checks, minus its Windows and Linux legs. RB_LITE_TEST makes the Rust
# tests refuse writes to an installed rekordbox library.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
# Upstream CI uses Node 24; the Mini's default node is older.
[[ -d /opt/homebrew/opt/node@24/bin ]] && PATH="/opt/homebrew/opt/node@24/bin:$PATH"
# Hub sessions start without /usr/sbin, and upstream's removable-media tests run diskutil.
PATH="$HOME/.cargo/bin:$PATH:/usr/sbin:/sbin"
# mp3lame-sys runs autotools, which breaks on a space in its out dir (hub worktrees live under "Application Support").
# The release cache holds release builds only; a test build there added 17G on 2026-12-07.
[[ "${CARGO_TARGET_DIR:-}" == */rbxport-fork-release/* ]] && unset CARGO_TARGET_DIR
[[ "$PWD" == *" "* ]] && export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/rbxport-fork-target}"
managed_target=false
[[ "${CARGO_TARGET_DIR:-}" == "$HOME/.cache/rbxport-fork-target" ]] && managed_target=true

# Debug info and incremental caches made ~/.cache/rbxport-fork-target grow to 42G on the Mac Mini
# and churn 15-20 GiB per upstream sync under hourly Time Machine local snapshots (2026-12-21).
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}"

prune_target_cache() {
  local dir="$1" cap_kb=6291456 # 6 GiB
  [[ -d "$dir" ]] || return 0
  rm -rf "$dir/debug/incremental" "$dir/debug/examples" "$dir/debug/rbxport" "$dir/debug/rbxport.dSYM"
  if [[ -d "$dir/debug/deps" ]]; then
    find "$dir/debug/deps" -maxdepth 1 -type f -perm +111 ! -name '*.dylib' ! -name '*.so' -delete 2>/dev/null || true
    find "$dir/debug/deps" -maxdepth 1 -name '*.dSYM' -exec rm -rf {} + 2>/dev/null || true
    # Not debug/build: cargo does not notice a build script's missing output (libsqlite3-sys's bindgen.rs), so it never reruns it.
    find "$dir/debug" -type f -mtime +3 ! -path "$dir/debug/build/*" -delete 2>/dev/null || true
  fi
  local size_kb
  size_kb="$(du -sk "$dir" 2>/dev/null | awk '{print $1}')"
  if [[ -n "$size_kb" && "$size_kb" -gt "$cap_kb" ]]; then
    rm -rf "$dir"
  fi
}

if $managed_target; then
  prune_target_cache "$CARGO_TARGET_DIR"
  trap 'prune_target_cache "$CARGO_TARGET_DIR"; du -sh "$CARGO_TARGET_DIR" 2>/dev/null || true' EXIT
fi

# Over ssh a Mac allows 256 open files, and the app crate's tests run hosts, clients and sticks side by side in one process.
ulimit -n 2560 2>/dev/null || true

pnpm install --frozen-lockfile
pnpm lint
pnpm typecheck
# One page test gets a second try, by itself, and only when nothing else failed. It reads the playhead on the real clock
# and allows 5 ms between its last tick and that read. On 2026-12-24 the Mini took 1.6 ms longer, and the check stopped here.
# Upstream's test and the code it tests are as upstream wrote them.
page_tests() {
  local log status=0
  local clock_test=" FAIL  src/store/usePlaybackScrub.test.tsx > letting go > holds where the drag ended until the seek it asked for lands"
  log="$(mktemp "${TMPDIR:-/tmp}/rbxport-page-tests.XXXXXX")"
  NO_COLOR=1 pnpm test 2>&1 | tee "$log" || status=$?
  if [[ $status -ne 0 && "$(grep '^ FAIL ' "$log")" == "$clock_test" ]] && ! grep -q 'Unhandled Error' "$log"; then
    echo "check.sh: only upstream's test on the real clock failed, so its file runs once more"
    status=0
    pnpm test src/store/usePlaybackScrub.test.tsx || status=$?
    if [[ $status -eq 0 ]]; then echo "check.sh: it passed the second time, going on"; fi
  fi
  rm -f "$log"
  return "$status"
}
page_tests
# Two wall-clock tests upstream's CI runs but the hub's headless sessions cannot pass: their timers are
# coalesced (a 5 ms sleep takes 30 ms), so the decks underrun and the meter ticker misses its 2 s deadline.
# Upstream already ignores their sibling, the_limiter_keeps_two_full_decks_under_its_ceiling (dc6ba4b1).
# the_space_check_covers_a_large_cluster_stick needs statfs to report an exFAT image's 128 KiB clusters, which upstream
# observed on macOS 26; this Mac's macOS 15 reports 4 KiB, so its first assertion fails before the space check runs.
# a_changed_source_is_copied_again and a_rewrite_of_the_same_length_is_still_noticed expect another recording under
# the old song's name. The fork gives it a new one (FORK.md, A pulled stick still plays); tests/fork_replaced.rs has the rest.
# The next eight expect the name of a song, or the number of a cover, to go to another one in the same sync. The fork
# leaves it free until the libraries have switched, or a pulled stick plays the wrong song. tests/fork_left_names.rs has the rest.
# sysinfo asks macOS about each disk, and a disk that goes at that moment gives an empty answer. The app passes over it, but a
# test build panics there on purpose. Tests that pull disk images side by side met that on 2026-12-25, so they get it as the app does.
sysinfo_as_shipped='profile.dev.package.sysinfo.debug-assertions=false'
# Skip examples (--lib --bins --tests, plus --doc): cargo test builds ~4.2G of example binaries it never runs.
# One Rust test gets a second try, by itself, and only when nothing else failed. It fills a FAT32 image to the last byte
# and makes room again, and upstream then compares what macOS says of a library before and after it copied it. On
# 2026-12-29 that differed, once in 22 checks, though nothing else had the image open. Why is not known; the Mini was very
# busy. Upstream's test and the code it tests are as upstream wrote them.
rust_tests() {
  local log status=0
  local full_stick=a_full_fat32_mount_preserves_the_reviewed_playlists_and_allows_retry
  log="$(mktemp "${TMPDIR:-/tmp}/rbxport-rust-tests.XXXXXX")"
  RB_LITE_TEST=1 cargo test --config "$sysinfo_as_shipped" --workspace --lib --bins --tests --no-fail-fast -- \
    --skip the_space_check_covers_a_large_cluster_stick \
    --skip a_changed_source_is_copied_again \
    --skip a_rewrite_of_the_same_length_is_still_noticed \
    --skip ordinary_move_before_source_replacement_standard \
    --skip ordinary_move_before_source_replacement_hidden \
    --skip ordinary_source_replacement_before_move_standard \
    --skip ordinary_source_replacement_before_move_hidden \
    --skip ordinary_overlapping_relocations_are_included_in_temporary_staging_space \
    --skip converted_relocations_reserve_the_device_image_not_the_source_size \
    --skip relocating_audio_can_replace_its_old_path_in_either_publication_order \
    --skip a_new_cover_takes_the_id_a_removed_cover_left \
    --skip the_limiter_off_leaves_the_clamp_to_flat_top_the_sum \
    --skip paused_scrubs_on_either_deck_keep_emitting_audio_peaks_until_released \
    2>&1 | tee "$log" || status=$?
  if [[ $status -ne 0 && "$(grep -E '^test .* FAILED$' "$log")" == "test $full_stick ... FAILED" ]] && grep -q '^error: 1 target failed:$' "$log"; then
    echo "check.sh: only upstream's test on a full stick failed, so it runs once more"
    status=0
    RB_LITE_TEST=1 cargo test --config "$sysinfo_as_shipped" -p rbl-export --test removable_media -- --exact "$full_stick" || status=$?
    if [[ $status -eq 0 ]]; then echo "check.sh: it passed the second time, going on"; fi
  fi
  rm -f "$log"
  return "$status"
}
rust_tests
RB_LITE_TEST=1 cargo test --config "$sysinfo_as_shipped" --workspace --doc
