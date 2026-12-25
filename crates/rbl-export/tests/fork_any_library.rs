//! Random libraries, random edits, a sync after each few. After every sync
//! both libraries on the stick are read back, every song is played, and every
//! step of the switch-over is looked at as a player pulled right then would.
//!
//! `SEED` runs one library, `RUNS` sets how many (12), `RUST_TEST_THREADS` how many at a time.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use fork_common::{changes, copy_tree, every_moment, pull_back, times, tree, World};

fn seeds() -> Vec<u64> {
    let of = |name: &str| std::env::var(name).ok().and_then(|n| n.parse::<u64>().ok());
    of("SEED").map_or_else(|| {
        let first = u64::from(std::process::id()) << 20;
        (first..first + of("RUNS").unwrap_or(12)).collect()
    }, |seed| vec![seed])
}

/// Every seed's story that went wrong.
fn failures(life: fn(u64) -> Result<(), String>) -> Vec<String> {
    let seeds = std::sync::Mutex::new(seeds().into_iter());
    let failed = std::sync::Mutex::new(Vec::new());
    let next = || seeds.lock().unwrap().next();
    // Two tests share the threads.
    let threads = std::env::var("RUST_TEST_THREADS").ok().and_then(|n| n.parse::<usize>().ok()).map_or(1, |n| n.div_ceil(2));
    std::thread::scope(|scope| for _ in 0..threads {
        scope.spawn(|| while let Some(seed) = next() {
            let told = std::panic::catch_unwind(|| life(seed)).unwrap_or_else(|_| Err(format!("seed {seed} panicked")));
            if let Err(story) = told { failed.lock().unwrap().push(story); }
        });
    });
    failed.into_inner().unwrap()
}

fn one_life(seed: u64) -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let stick = dir.path().join("stick");
    std::fs::create_dir_all(&stick).unwrap();
    let cache = rbl_export::cache::PreparationCache::new(dir.path().join("cache"));
    let mut world = World::new(seed, dir.path());
    for round in 0..8 {
        if round > 0 {
            for _ in 0..1 + world.rng.below(4) {
                world.edit();
            }
        }
        let before = tree(&stick);
        let mut moments = Ok(());
        let tracks = world.tracks();
        let told = |world: &World, what: String| format!("seed {seed}, sync {round}: {what}\n{}", world.log.join("\n"));
        let report = fork_common::sync(&stick, &tracks, &world.playlists(), world.compatibility, &cache, &mut |stage| {
            if stage == "finalizing" && moments.is_ok() && stick.join(fork_common::JOURNAL).exists() {
                moments = every_moment(&before, &stick);
            }
        }).map_err(|e| told(&world, e.to_string()))?;
        world.synced();
        world.check(&stick).map_err(|e| told(&world, format!("{e}, warnings {:?}", report.warnings)))?;
        moments.map_err(|e| told(&world, e))?;
        if !report.failed.is_empty() {
            return Err(told(&world, format!("left out: {:?}", report.failed)));
        }
        let was = times(&stick);
        let again = fork_common::sync(&stick, &tracks, &world.playlists(), world.compatibility, &cache, &mut |_| {}).map_err(|e| told(&world, e.to_string()))?;
        if !again.up_to_date || times(&stick) != was {
            return Err(told(&world, "a second sync with nothing changed did something".into()));
        }
        world.log.push(format!("-- sync {round}"));
    }
    Ok(())
}

#[test]
fn whatever_was_edited_the_stick_plays_the_library() {
    let failed: Vec<String> = failures(one_life);
    assert!(failed.is_empty(), "{} failed. {}", failed.len(), failed.iter().take(6).cloned().collect::<Vec<_>>().join("\n\n"));
}

/// Pulled after some of the changes, then synced again: the stick must take
/// the new set whole, whatever was left of the first try.
fn one_pull(seed: u64) -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let (stick, done) = (dir.path().join("stick"), dir.path().join("done"));
    std::fs::create_dir_all(&stick).unwrap();
    let cache = rbl_export::cache::PreparationCache::new(dir.path().join("cache"));
    let mut world = World::new(seed, dir.path());
    let sync = |stick: &std::path::Path, world: &World, look: &mut dyn FnMut(&str)| fork_common::sync(stick, &world.tracks(), &world.playlists(), world.compatibility, &cache, look).map_err(|e| format!("{e}"));
    sync(&stick, &world, &mut |_| {})?;
    world.synced();
    for _ in 0..3 + world.rng.below(5) {
        world.edit();
    }
    let told = |world: &World, what: String| format!("seed {seed}: {what}\n{}", world.log.join("\n"));
    sync(&stick, &world, &mut |stage| if stage == "finalizing" && !done.exists() { copy_tree(&stick, &done) }).map_err(|e| told(&world, e))?;
    world.synced();
    if !done.exists() {
        return Ok(());
    }
    let steps = changes(&done);
    for _ in 0..6 {
        let (at, half) = (world.rng.below(steps.len() + 1), world.rng.one_in(2));
        let pulled = dir.path().join("pulled");
        copy_tree(&done, &pulled);
        pull_back(&pulled, at, half);
        let when = format!("pulled after change {at} of {} ({:?}), half of the next: {half} ({:?})", steps.len(), at.checked_sub(1).map(|at| &steps[at]), steps.get(at));
        sync(&pulled, &world, &mut |_| {}).map_err(|e| told(&world, format!("{when}: {e}")))?;
        world.check(&pulled).map_err(|e| told(&world, format!("{when}: {e}")))?;
        std::fs::remove_dir_all(&pulled).unwrap();
    }
    Ok(())
}

#[test]
fn a_pulled_stick_takes_the_next_sync_whole() {
    let failed: Vec<String> = failures(one_pull);
    assert!(failed.is_empty(), "{} failed. {}", failed.len(), failed.iter().take(6).cloned().collect::<Vec<_>>().join("\n\n"));
}
