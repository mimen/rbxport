//! What becomes of a stick when its record goes wrong during a sync, or is
//! there and cannot be read at one moment, as a stick gives it now and then.
#![cfg(unix)]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use fork_common::{audio, tree, World};
use rbl_export::{cbm, export_with_options, ExportOptions, ExportReport, ExportRoot, Manifest, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const RECORD: &str = "PIONEER/rbxport/manifest.json";
const SONGS: usize = 2;

fn library(folder: &Path) -> Vec<SourceTrack> {
    (0..SONGS).map(|number| {
        let song = folder.join(format!("song {number}.wav"));
        std::fs::write(&song, audio(false, u32::try_from(number).unwrap() + 1, 44_100)).unwrap();
        SourceTrack {
            id: number as u64 + 1, source_path: song, title: format!("Song {number}"), artist: "Artist".into(), album: "Album".into(),
            sample_rate: 44_100, duration_sec: 1, metadata: rbl_core::ExportMetadata { bit_depth: 16, ..Default::default() }, ..Default::default()
        }
    }).collect()
}

/// Syncs `tracks`, and calls `at` when each stage begins.
fn sync(stick: &Path, tracks: &[SourceTrack], xdj_r1_support: bool, mut at: impl FnMut(&str)) -> rbl_export::Result<ExportReport> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), xdj_r1_support, ..Default::default() };
    let mut last = "";
    export_with_options(stick, tracks, &[list], &[], &options, &mut |progress| {
        if progress.stage != last { last = progress.stage; at(progress.stage); }
    })
}

/// A stick with a sync on it, and the library with a change for the next.
fn filled(xdj_r1_support: bool) -> (tempfile::TempDir, tempfile::TempDir, Vec<SourceTrack>) {
    let (home, stick) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut tracks = library(home.path());
    sync(stick.path(), &tracks, xdj_r1_support, |_| {}).unwrap();
    tracks[0].title = "Another name".into();
    (home, stick, tracks)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Damage { CutOff, OneByte, Gone }

fn damage(file: &Path, how: Damage) {
    let mut bytes = std::fs::read(file).unwrap();
    let (time, half) = (std::fs::metadata(file).unwrap().modified().unwrap(), bytes.len() / 2);
    match how {
        Damage::CutOff => bytes.truncate(half),
        Damage::OneByte => bytes[half] ^= 1,
        Damage::Gone => return std::fs::remove_file(file).unwrap(),
    }
    std::fs::write(file, bytes).unwrap();
    std::fs::File::options().write(true).open(file).unwrap().set_modified(time).unwrap();
}

/// The stick is sound, its record too, and there is nothing left to do.
fn sound(stick: &Path, tracks: &[SourceTrack], xdj_r1_support: bool, case: &str) {
    assert!(rbl_export::verify(stick).unwrap().is_ok(), "{case}");
    assert!(Manifest::load(stick).is_some_and(|record| record.generation.is_some() && record.tracks.len() == SONGS), "{case}: the record is whole");
    assert!(sync(stick, tracks, xdj_r1_support, |_| {}).unwrap().up_to_date, "{case}: the next sync has nothing to do");
    let mut songs = 0;
    fork_common::walk(stick, &mut |path, _| songs += usize::from(path.starts_with("Contents/") && path.ends_with(".wav")));
    assert_eq!(songs, SONGS, "{case}: no song is there twice");
}

#[test]
fn a_record_damaged_during_the_switch_is_whole_after_the_sync() {
    for how in [Damage::CutOff, Damage::OneByte, Damage::Gone] {
        let (_home, stick, tracks) = filled(false);
        let mut done = false;
        sync(stick.path(), &tracks, false, |stage| if stage == "finalizing" { damage(&stick.path().join(RECORD), how); done = true; }).unwrap();
        assert!(done);
        sound(stick.path(), &tracks, false, &format!("{how:?}"));
    }
}

#[test]
fn a_players_own_library_damaged_during_the_switch_is_noticed_also_when_the_record_is_damaged() {
    for how in [None, Some(Damage::CutOff), Some(Damage::Gone)] {
        let (_home, stick, tracks) = filled(true);
        let own = || cbm::FILES.map(|name| std::fs::read(stick.path().join("PIONEER/DBH").join(name)).unwrap());
        let before = own();
        let Err(error) = sync(stick.path(), &tracks, true, |stage| if stage == "finalizing" {
            damage(&stick.path().join("PIONEER/DBH").join(cbm::FILES[0]), Damage::OneByte);
            if let Some(how) = how { damage(&stick.path().join(RECORD), how); }
        }) else { panic!("record {how:?}: the damage is not noticed") };
        let error = error.to_string();
        assert!(error.contains("R1 library or asset changed"), "record {how:?}: {error}");
        assert_eq!(own(), before, "record {how:?}: the previous set is back");
        sync(stick.path(), &tracks, true, |_| {}).unwrap();
        sound(stick.path(), &tracks, true, &format!("record {how:?}"));
    }
}

/// The digest of the staged record is of the bytes meant for it, so recovery
/// can tell that the stick has others. It then keeps them as another
/// program's, and that must not stand in the way of the next sync.
#[test]
fn a_record_that_went_wrong_before_a_pull_does_not_stop_the_next_sync() {
    for how in [Damage::CutOff, Damage::OneByte] {
        for late in [false, true] {
            let case = format!("{how:?}, late: {late}");
            let (_home, stick, tracks) = filled(false);
            let staged = || -> PathBuf {
                let stage = std::fs::read_dir(stick.path()).unwrap().flatten().map(|entry| entry.path()).find(|path| path.file_name().unwrap().to_string_lossy().starts_with(".rbxport-staging-"));
                stage.unwrap().join(RECORD)
            };
            let pulled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sync(stick.path(), &tracks, false, |stage| match stage {
                "publishing" => damage(&staged(), how),
                "finalizing" => panic!("pulled"),
                _ => {}
            })));
            assert!(pulled.is_err() && rbl_export::recovery_pending(stick.path()), "{case}");
            let record = stick.path().join(RECORD);
            // macOS 15 goes on changing file times for some seconds.
            if late { std::fs::File::options().write(true).open(&record).unwrap().set_modified(SystemTime::now() + Duration::from_secs(10)).unwrap(); }
            sync(stick.path(), &tracks, false, |_| {}).unwrap_or_else(|error| panic!("{case}: {error}"));
            sound(stick.path(), &tracks, false, &case);
            let kept = std::fs::read_dir(record.parent().unwrap()).unwrap().flatten().filter(|entry| entry.file_name().to_string_lossy().starts_with("recovered-")).count();
            assert_eq!(kept, usize::from(late), "{case}: told apart by its digest once its time is late");
        }
    }
}

fn lock(path: &Path, locked: bool) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(if locked { 0o000 } else { 0o644 })).unwrap();
}

/// What a sync makes of a stick whose record does not open until the sync first says how far it is.
/// Taken for a stick without one, it no longer knows which songs, playlists and files are its own.
fn one_bad_read(seed: u64) -> Result<String, String> {
    let dir = tempfile::tempdir().unwrap();
    let stick = dir.path().join("stick");
    std::fs::create_dir_all(&stick).unwrap();
    let cache = rbl_export::cache::PreparationCache::new(dir.path().join("cache"));
    let mut world = World::new(seed, dir.path());
    let sync = |world: &World, look: &mut dyn FnMut(&str)| fork_common::sync(&stick, &world.tracks(), &world.playlists(), world.compatibility, &cache, look);
    sync(&world, &mut |_| {}).unwrap();
    world.synced();
    for _ in 0..5 {
        world.edit();
    }
    let record = Manifest::path(&stick);
    let before = tree(&stick);
    lock(&record, true);
    let mut stages = Vec::new();
    let done = sync(&world, &mut |stage| { lock(&record, false); stages.push(stage.to_owned()); });
    lock(&record, false);
    let log = world.log.join("\n");
    let told = |what: String| format!("seed {seed}: {what}\n{log}");
    match done {
        Err(error) => {
            if tree(&stick) != before { return Err(told(format!("said {error}, and changed the stick"))); }
            let said = error.to_string();
            sync(&world, &mut |_| {}).map_err(|e| told(format!("after {said}: {e}")))?;
            world.synced();
            world.check(&stick).map_err(|e| told(format!("after {said}: {e}")))?;
            Ok(said)
        }
        Ok(report) => {
            world.synced();
            world.check(&stick).map_err(|e| told(format!("verified {}, failed {:?}, skipped {:?}, warnings {:?}, and yet: {e}", report.verified, report.failed, report.skipped, report.warnings)))?;
            Ok(format!("finished, first stage {:?}", stages.first()))
        }
    }
}

#[test]
fn a_record_that_does_not_open_is_not_a_stick_without_one() {
    let told: Vec<_> = (1..=8).map(one_bad_read).collect();
    for told in &told { eprintln!("{told:?}"); }
    let wrong: Vec<_> = told.into_iter().filter_map(Result::err).collect();
    assert!(wrong.is_empty(), "{} of 8. {}", wrong.len(), wrong.join("\n\n"));
}
