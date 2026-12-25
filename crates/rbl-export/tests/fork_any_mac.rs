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

/// What the record says of the library, without this stick's times and ids. `away` are the songs whose file is.
fn record(stick: &Path, away: &[String]) -> serde_json::Value {
    let record: serde_json::Value = serde_json::from_slice(&std::fs::read(rbl_export::Manifest::path(stick)).unwrap()).unwrap();
    let mut tracks = record["tracks"].clone();
    for track in tracks.as_array_mut().unwrap() {
        track.as_object_mut().unwrap().remove("copy_stamp");
    }
    let generation = &record["generation"];
    let mut recipes = generation["analysis_recipes"].clone();
    let mut covers = generation["artwork_recipes"].clone();
    // Only songs whose file is away are left out, and nothing else may be. Such
    // a song is carried as the stick has it, so its recipe and its cover's are
    // made from the stick's own copies: their paths, their times and their
    // numbers on that disk. No two sticks have the same ones, whichever Mac
    // synced. The files themselves are still compared, and what it costs is in
    // `a_song_that_was_away_is_written_again_only_for_what_is_new`.
    away.iter().for_each(|song| { recipes.as_object_mut().unwrap().remove(song); });
    for track in tracks.as_array().unwrap().iter().filter(|track| away.contains(&format!("#{}", track["library_id"]))) {
        // `/PIONEER/Artwork/00001/a7.jpg` is `PIONEER/Artwork/7`.
        let number: String = track["artwork"].as_str().unwrap_or_default().rsplit('/').next().unwrap().chars().filter(char::is_ascii_digit).collect();
        covers.as_object_mut().unwrap().remove(&format!("PIONEER/Artwork/{number}"));
    }
    serde_json::json!({ "tracks": tracks, "playlists": record["playlists"], "request": generation["request"], "inputs": generation["inputs"], "recipes": recipes, "covers": covers, "warnings": generation["warnings"] })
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
        world.check(&twin).map_err(|e| told(&world, format!("on the twin: {e}, warnings {:?}", own.warnings)))?;
        world.check(&stick).map_err(|e| told(&world, format!("{e}, warnings {:?}", report.warnings)))?;
        let music = |stick: &Path| { let mut files = tree(stick); files.retain(|path, _| path.starts_with("Contents/") || path.contains("USBANLZ") || path.contains("Artwork")); files };
        let (here, there) = (music(&stick), music(&twin));
        if here != there {
            let differ: Vec<_> = here.keys().chain(there.keys()).filter(|path| here.get(*path) != there.get(*path)).collect();
            return Err(told(&world, format!("not what the library's Mac would write: {differ:?}, warnings {:?} and {:?}", report.warnings, own.warnings)));
        }
        let away: Vec<_> = world.songs.iter().filter(|song| song.away).map(|song| format!("#{}", song.id)).collect();
        let (mine, theirs) = (record(&stick, &away), record(&twin, &away));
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

/// A library's Mac with one 96 kHz song in it, its analysis and its cover, and a client with nothing of it.
struct Pair {
    dir: tempfile::TempDir,
    client: Client,
    cache: rbl_export::cache::PreparationCache,
    song: rbl_export::SourceTrack,
    /// The library's own Mac syncs, not the client.
    at_home: bool,
}

impl Pair {
    fn new(probes: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        for folder in ["stick", "library"] {
            std::fs::create_dir_all(home.join(folder)).unwrap();
        }
        let mut client = Client::new(&home.join("borrowed"));
        client.probes = probes;
        let folder = home.join("library");
        let song = rbl_export::SourceTrack {
            id: 1, source_path: folder.join("a.aiff"), title: "Song 1".into(), artist: "Ann".into(), sample_rate: 96_000, duration_sec: 1,
            analysis_source: Some(folder.join("ANLZ0000.DAT")), artwork: Some(folder.join("artwork.jpg")), ..Default::default()
        };
        let pair = Self { cache: rbl_export::cache::PreparationCache::new(home.join("cache")), dir, client, song, at_home: false };
        pair.put_song(1);
        pair.put_analysis(11);
        pair.put_cover("sunrise");
        pair
    }

    fn stick(&self) -> std::path::PathBuf {
        self.dir.path().canonicalize().unwrap().join("stick")
    }

    fn put_song(&self, recording: u32) {
        std::fs::write(&self.song.source_path, fork_common::audio(true, recording, 1500)).unwrap();
    }

    fn put_analysis(&self, beat: u32) {
        for (ext, bytes) in fork_common::analysis(beat) {
            std::fs::write(self.song.source_path.with_file_name(format!("ANLZ0000.{ext}")), bytes).unwrap();
        }
    }

    fn put_cover(&self, name: &str) {
        for size in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] {
            std::fs::write(self.song.source_path.with_file_name(size), format!("{name} {size}")).unwrap();
        }
    }

    fn sync(&self, compatibility: Option<rbl_export::CompatibilityFormat>, verify_all: bool) -> rbl_export::ExportReport {
        let source = rbl_export::SyncSource { db_id: 123, tree: vec![rbl_export::SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
        let options = rbl_export::ExportOptions { sync: Some(&source), compatibility, cache: Some(&self.cache), verify_all, ..Default::default() };
        let list = rbl_export::SourcePlaylist { id: 10, name: "Set".into(), track_indices: vec![0], ..Default::default() };
        let tracks = if self.at_home { vec![self.song.clone()] } else { self.client.tracks(std::slice::from_ref(&self.song)) };
        let report = rbl_export::export_with_options(&self.stick(), &tracks, &[list], &[], &options, &mut |_| {}).unwrap();
        rbl_export::fork_sources::clear();
        report
    }

    /// The recording, the beat and the small cover the stick has for the song.
    fn holds(&self) -> (u32, Option<u32>, String) {
        let stick = self.stick();
        let track = rbl_export::Manifest::load(&stick).unwrap().tracks.first().cloned().expect("the song is on the stick");
        let read = |path: &str| std::fs::read(stick.join(path.trim_start_matches('/'))).unwrap();
        let (_, beat, _) = fork_common::heard(&read(&format!("{}/ANLZ0000.EXT", track.anlz_dir))).unwrap();
        (fork_common::recording(&read(&track.audio)).unwrap(), beat, String::from_utf8(read(&track.artwork)).unwrap())
    }
}

const WAV: Option<rbl_export::CompatibilityFormat> = Some(rbl_export::CompatibilityFormat::Wav);

/// Changes one thing at the host, and says what the stick must hold after the next sync.
fn replaced_at_the_host(change: impl Fn(&Pair), want: (u32, Option<u32>, &str)) {
    let _one = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for (probes, compatibility) in [(true, None), (false, None), (true, WAV), (false, WAV)] {
        let pair = Pair::new(probes);
        pair.sync(compatibility, false);
        assert_eq!(pair.holds(), (1, Some(11), "sunrise artwork_s.jpg".into()), "at first. Probes {probes}, {compatibility:?}");
        change(&pair);
        let report = pair.sync(compatibility, false);
        assert_eq!(pair.holds(), (want.0, want.1, want.2.into()), "probes {probes}, {compatibility:?}: {:?}", report.warnings);
        assert!(!report.warnings.iter().any(|warning| warning.reason == "source-unavailable"), "{:?}", report.warnings);
    }
}

#[test]
fn a_replaced_song_that_is_converted_arrives() {
    replaced_at_the_host(|pair| { pair.put_song(2); pair.put_analysis(12); }, (2, Some(12), "sunrise artwork_s.jpg"));
}

#[test]
fn a_replaced_cue_file_arrives() {
    replaced_at_the_host(|pair| pair.put_analysis(12), (1, Some(12), "sunrise artwork_s.jpg"));
}

#[test]
fn a_replaced_cover_arrives() {
    replaced_at_the_host(|pair| pair.put_cover("sunset"), (1, Some(11), "sunset artwork_s.jpg"));
}

/// A full check works without this Mac's own cache, which is what fetches a song before looking into it.
#[test]
fn a_full_check_of_an_empty_stick_fetches_a_song_it_has_to_convert() {
    let _one = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for probes in [true, false] {
        let pair = Pair::new(probes);
        let report = pair.sync(WAV, true);
        assert!(report.failed.is_empty() && report.skipped.is_empty(), "probes {probes}: {report:?}");
        assert_eq!(pair.holds(), (1, Some(11), "sunrise artwork_s.jpg".into()), "probes {probes}");
    }
}

/// What a carried song's own recipe costs: the next sync reads its small
/// analysis files and its cover again. It writes only what the library has new.
#[test]
fn a_song_that_was_away_is_written_again_only_for_what_is_new() {
    let _one = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for (at_home, compatibility) in [(true, None), (false, None), (true, WAV), (false, WAV)] {
        let mut pair = Pair::new(true);
        pair.at_home = at_home;
        let told = |what: &str| format!("{what}. By the library's Mac: {at_home}, {compatibility:?}");
        let (here, away) = (pair.song.source_path.clone(), pair.song.source_path.with_file_name("away"));
        let sync = || { let report = pair.sync(compatibility, false); (report.up_to_date, report.kept_existing, report.analysis_files, report.artwork_files, report.bytes_copied) };
        let first = (1, Some(11), "sunrise artwork_s.jpg".to_owned());
        sync();
        std::fs::rename(&here, &away).unwrap();
        assert_eq!((sync(), pair.holds()), ((false, 1, 0, 0, 0), first.clone()), "{}", told("gone"));
        assert_eq!((sync(), pair.holds()), ((true, 1, 0, 0, 0), first.clone()), "{}", told("still gone"));
        std::fs::rename(&away, &here).unwrap();
        assert_eq!((sync(), pair.holds()), ((false, 0, 0, 0, 0), first.clone()), "{}", told("back as it was"));
        assert!(sync().0, "{}", told("nothing is left to do"));

        std::fs::rename(&here, &away).unwrap();
        sync();
        pair.put_analysis(12);
        pair.put_cover("sunset");
        sync();
        std::fs::rename(&away, &here).unwrap();
        assert_eq!((sync(), pair.holds()), ((false, 0, 2, 4, 0), (1, Some(12), "sunset artwork_s.jpg".to_owned())), "{}", told("back with new cues and another cover"));
        assert!(sync().0, "{}", told("nothing is left to do after that"));
    }
}
