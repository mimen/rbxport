//! A stick filled in turn by the Mac with the library and by two others that
//! borrow it. After every sync it must hold what the library's own Mac would
//! have put there, and no other Mac may find anything left to do.
//!
//! `SEED` runs one library, `RUNS` sets how many (12).
#![cfg(unix)]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use fork_common::{times, tree, Client, World};
use std::path::Path;

/// What the record says of the library, without this stick's times and ids.
fn record(stick: &Path) -> serde_json::Value {
    let record: serde_json::Value = serde_json::from_slice(&std::fs::read(rbl_export::Manifest::path(stick)).unwrap()).unwrap();
    let mut tracks = record["tracks"].clone();
    for track in tracks.as_array_mut().unwrap() {
        track.as_object_mut().unwrap().remove("copy_stamp");
    }
    let generation = &record["generation"];
    serde_json::json!({ "tracks": tracks, "playlists": record["playlists"], "request": generation["request"], "inputs": generation["inputs"], "recipes": generation["analysis_recipes"], "covers": generation["artwork_recipes"], "warnings": generation["warnings"] })
}

fn one_life(seed: u64) -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let (stick, twin) = (home.join("stick"), home.join("twin"));
    for stick in [&stick, &twin] {
        std::fs::create_dir_all(stick).unwrap();
    }
    let caches = ["host", "a", "b", "twin"].map(|mac| rbl_export::cache::PreparationCache::new(home.join(format!("cache-{mac}"))));
    let clients = ["a", "b"].map(|mac| Client::new(&home.join(format!("borrowed-{mac}"))));
    let mut world = World::new(seed, &home);
    let by = |mac: usize, world: &World| {
        let tracks = world.tracks();
        let tracks = if mac == 0 { tracks } else { clients[mac - 1].tracks(&tracks) };
        let report = fork_common::sync(&stick, &tracks, &world.playlists(), world.compatibility, &caches[mac], &mut |_| {});
        rbl_export::fork_sources::clear();
        report.map_err(|e| e.to_string())
    };
    for round in 0..8 {
        if round > 0 {
            for _ in 0..1 + world.rng.below(4) {
                world.edit();
            }
        }
        let mac = world.rng.below(3);
        world.log.push(format!("-- sync {round} from {}", ["the library's Mac", "client A", "client B"][mac]));
        let told = |world: &World, what: String| format!("seed {seed}, sync {round}: {what}\n{}", world.log.join("\n"));
        let report = by(mac, &world).map_err(|e| told(&world, e))?;
        let own = fork_common::sync(&twin, &world.tracks(), &world.playlists(), world.compatibility, &caches[3], &mut |_| {}).map_err(|e| told(&world, format!("on the twin: {e}")))?;
        world.synced();
        world.check(&twin).map_err(|e| told(&world, format!("on the twin: {e}")))?;
        world.check(&stick).map_err(|e| told(&world, format!("{e}, warnings {:?}", report.warnings)))?;
        let music = |stick: &Path| { let mut files = tree(stick); files.retain(|path, _| path.starts_with("Contents/") || path.contains("USBANLZ") || path.contains("Artwork")); files };
        let (here, there) = (music(&stick), music(&twin));
        if here != there {
            let differ: Vec<_> = here.keys().chain(there.keys()).filter(|path| here.get(*path) != there.get(*path)).collect();
            return Err(told(&world, format!("not what the library's Mac would write: {differ:?}")));
        }
        let (mine, theirs) = (record(&stick), record(&twin));
        for part in ["tracks", "playlists", "request", "inputs", "recipes", "covers", "warnings"] {
            if mine[part] != theirs[part] {
                return Err(told(&world, format!("the record's {part} differ: {:#} and {:#}", mine[part], theirs[part])));
            }
        }
        if (report.reused, report.bytes_copied, report.removed) != (own.reused, own.bytes_copied, own.removed) {
            return Err(told(&world, format!("told another story: {report:?} and {own:?}")));
        }
        let was = times(&stick);
        for next in 0..3 {
            clients.iter().for_each(|client| client.fetched.lock().unwrap().clear());
            let again = by(next, &world).map_err(|e| told(&world, e))?;
            let fetched: Vec<_> = clients.iter().flat_map(|client| client.fetched.lock().unwrap().clone()).collect();
            if !again.up_to_date || times(&stick) != was || !fetched.is_empty() {
                return Err(told(&world, format!("Mac {next} found something to do: up to date {}, fetched {fetched:?}", again.up_to_date)));
            }
        }
    }
    Ok(())
}

#[test]
fn whichever_mac_syncs_the_stick_is_the_same() {
    let _one = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let of = |name: &str| std::env::var(name).ok().and_then(|n| n.parse::<u64>().ok());
    let first = of("SEED").unwrap_or(u64::from(std::process::id()) << 20);
    let runs = if of("SEED").is_some() { 1 } else { of("RUNS").unwrap_or(12) };
    let failed: Vec<String> = (first..first + runs).filter_map(|seed| one_life(seed).err()).collect();
    assert!(failed.is_empty(), "{} of {runs} failed. {}", failed.len(), failed.iter().take(3).cloned().collect::<Vec<_>>().join("\n\n"));
}

/// The registry is the process's: one test at a time.
static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A song replaced on the library's Mac, with nothing of it here yet.
#[test]
fn a_replaced_song_is_fetched_and_not_taken_for_unreadable() {
    let _one = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let stick = home.join("stick");
    std::fs::create_dir_all(&stick).unwrap();
    let folder = home.join("library");
    std::fs::create_dir_all(&folder).unwrap();
    let song = rbl_export::SourceTrack { id: 1, source_path: folder.join("a.wav"), title: "Song 1".into(), artist: "Ann".into(), ..Default::default() };
    std::fs::write(&song.source_path, fork_common::audio(false, 1, 1500)).unwrap();
    for probes in [true, false] {
        let mut client = Client::new(&home.join(format!("borrowed-{probes}")));
        client.probes = probes;
        let cache = rbl_export::cache::PreparationCache::new(home.join(format!("cache-{probes}")));
        let sync = || {
            let report = fork_common::sync(&stick, &client.tracks(std::slice::from_ref(&song)), &[rbl_export::SourcePlaylist { id: 10, name: "Set".into(), track_indices: vec![0], ..Default::default() }], None, &cache, &mut |_| {}).unwrap();
            rbl_export::fork_sources::clear();
            report
        };
        for recording in [2, 3] {
            std::fs::write(&song.source_path, fork_common::audio(false, recording, 1500)).unwrap();
            let report = sync();
            let place = rbl_export::Manifest::load(&stick).unwrap().tracks[0].audio.clone();
            let plays = fork_common::recording(&std::fs::read(stick.join(place.trim_start_matches('/'))).unwrap()).unwrap();
            assert_eq!(plays, recording, "{:?}", report.warnings);
        }
    }
}
