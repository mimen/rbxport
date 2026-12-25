//! A sync changes no more on a stick than it has to, and still sees what
//! happened to it since the last one.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use rbl_anlz::cues::ExportCue;
use rbl_export::{export_with_options, ExportOptions, ExportReport, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

const SONGS: usize = 3;
/// A library whose rows a changed cue does not touch.
const SAME: [&str; 4] = ["export.pdb", "exportExt.pdb", "playlists3.sync", "playlists3Plus.sync"];

fn library(folder: &Path) -> Vec<SourceTrack> {
    (0..SONGS).map(|number| {
        let song = folder.join(format!("song {number}.mp3"));
        let analysis = folder.join(format!("analysis {number}/ANLZ0000.DAT"));
        std::fs::create_dir_all(analysis.parent().unwrap()).unwrap();
        std::fs::write(&song, vec![u8::try_from(number).unwrap() + 1; 5_000 + number]).unwrap();
        for kind in ["DAT", "EXT"] {
            std::fs::write(analysis.with_extension(kind), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish()).unwrap();
        }
        SourceTrack {
            id: number as u64 + 1, source_path: song, analysis_source: Some(analysis), title: format!("Song {number}"),
            artist: format!("Artist {number}"), album: "Album".into(), bpm_x100: 12_400, duration_sec: 300,
            cues: Some(vec![ExportCue { kind: 1, time_ms: 15_000, ..Default::default() }]), ..Default::default()
        }
    }).collect()
}

/// Syncs `tracks`, and calls `at` with the staging folder when each stage begins.
fn sync(stick: &Path, tracks: &[SourceTrack], mut at: impl FnMut(&str, &Path)) -> rbl_export::Result<ExportReport> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    let mut last = "";
    export_with_options(stick, tracks, &[list], &[], &options, &mut |progress| {
        if progress.stage == last { return; }
        last = progress.stage;
        let stage = std::fs::read_dir(stick).unwrap().flatten().map(|entry| entry.path()).find(|path| path.file_name().unwrap().to_string_lossy().starts_with(".rbxport-staging-"));
        if let Some(stage) = stage { at(progress.stage, &stage); }
    })
}

fn node(path: impl AsRef<Path>) -> u64 {
    std::fs::metadata(path).unwrap().ino()
}

fn change_a_cue(tracks: &mut [SourceTrack], time_ms: u32) {
    tracks[0].cues = Some(vec![ExportCue { kind: 1, time_ms, ..Default::default() }]);
}

#[test]
fn a_library_file_with_the_same_bytes_is_left_alone_and_a_damaged_one_is_not() {
    let (home, stick) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut tracks = library(home.path());
    sync(stick.path(), &tracks, |_, _| {}).unwrap();
    let libraries = stick.path().join("PIONEER/rekordbox");
    let nodes = || SAME.map(|name| node(libraries.join(name)));
    let bytes = || SAME.map(|name| std::fs::read(libraries.join(name)).unwrap());
    let (first, held, database) = (nodes(), bytes(), node(libraries.join("exportLibrary.db")));

    change_a_cue(&mut tracks, 20_000);
    assert!(!sync(stick.path(), &tracks, |_, _| {}).unwrap().up_to_date);
    assert_eq!((nodes(), bytes()), (first, held.clone()), "not one of them was written");
    assert_ne!(node(libraries.join("exportLibrary.db")), database, "the one with the cue was");
    assert!(rbl_export::verify(stick.path()).unwrap().is_ok());

    // Another program, or a worn stick, changed one without its size or time.
    let ext = libraries.join("exportExt.pdb");
    let time = std::fs::metadata(&ext).unwrap().modified().unwrap();
    let mut damaged = std::fs::read(&ext).unwrap();
    let last = damaged.len() - 1;
    damaged[last] ^= 0xff;
    std::fs::write(&ext, &damaged).unwrap();
    std::fs::File::options().write(true).open(&ext).unwrap().set_modified(time).unwrap();
    change_a_cue(&mut tracks, 30_000);
    sync(stick.path(), &tracks, |_, _| {}).unwrap();
    assert_eq!(bytes(), held, "the damaged one is whole again");
    assert!(sync(stick.path(), &tracks, |_, _| {}).unwrap().up_to_date);
}

/// Syncs `tracks` and gives the library files the stage held, once it was complete and again right before the switch.
fn staged_libraries(stick: &Path, tracks: &[SourceTrack]) -> [Vec<String>; 2] {
    let mut held = Vec::new();
    sync(stick, tracks, |at, stage| if ["verifying", "publishing"].contains(&at) {
        let mut names: Vec<String> = std::fs::read_dir(stage.join("PIONEER/rekordbox")).unwrap().flatten().map(|entry| entry.file_name().into_string().unwrap()).collect();
        names.sort();
        held.push(names);
    }).unwrap();
    held.try_into().unwrap()
}

#[test]
fn a_library_file_with_the_same_bytes_is_not_written_to_the_stage_unless_the_stick_has_it_damaged() {
    let (home, stick) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut tracks = library(home.path());
    sync(stick.path(), &tracks, |_, _| {}).unwrap();
    let libraries = stick.path().join("PIONEER/rekordbox");
    let held = SAME.map(|name| std::fs::read(libraries.join(name)).unwrap());

    change_a_cue(&mut tracks, 20_000);
    assert_eq!(staged_libraries(stick.path(), &tracks), [["exportLibrary.db"], ["exportLibrary.db"]]);

    // The record says that the stick has each of them, and only its bytes say that one is damaged.
    for (number, name) in SAME.into_iter().enumerate() {
        let file = libraries.join(name);
        let time = std::fs::metadata(&file).unwrap().modified().unwrap();
        let mut damaged = held[number].clone();
        *damaged.last_mut().unwrap() ^= 0xff;
        std::fs::write(&file, &damaged).unwrap();
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(time).unwrap();
        change_a_cue(&mut tracks, 30_000 + u32::try_from(number).unwrap() * 1_000);
        let mut both = ["exportLibrary.db", name];
        both.sort_unstable();
        assert_eq!(staged_libraries(stick.path(), &tracks), [both, both], "{name}");
        assert_eq!(SAME.map(|name| std::fs::read(libraries.join(name)).unwrap()), held, "{name} is whole again");
        assert!(rbl_export::verify(stick.path()).unwrap().is_ok(), "{name}");
    }
    assert!(sync(stick.path(), &tracks, |_, _| {}).unwrap().up_to_date);
}

/// The choice not to write one again rests on what the sync read when it began.
#[test]
fn a_library_file_damaged_after_it_was_left_out_of_the_stage_stops_the_sync_and_the_next_one_mends_it() {
    for (name, when) in SAME.into_iter().flat_map(|name| ["database", "verifying", "publishing"].map(|when| (name, when))) {
        let (home, stick) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut tracks = library(home.path());
        sync(stick.path(), &tracks, |_, _| {}).unwrap();
        let (file, database) = (stick.path().join("PIONEER/rekordbox").join(name), stick.path().join("PIONEER/rekordbox/exportLibrary.db"));
        let (whole, before) = (std::fs::read(&file).unwrap(), std::fs::read(&database).unwrap());
        change_a_cue(&mut tracks, 20_000);
        let refused = sync(stick.path(), &tracks, |at, _| if at == when {
            let mut damaged = whole.clone();
            *damaged.last_mut().unwrap() ^= 0xff;
            std::fs::write(&file, damaged).unwrap();
        }).unwrap_err().to_string();
        assert!(refused.contains("device changed during sync"), "{name}, {when}: {refused}");
        assert_eq!(std::fs::read(&database).unwrap(), before, "{name}, {when}: nothing was switched");
        sync(stick.path(), &tracks, |_, _| {}).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), whole, "{name}, {when}");
        assert!(rbl_export::verify(stick.path()).unwrap().is_ok(), "{name}, {when}");
    }
}

fn everything_below(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(folder).unwrap().flatten() {
        found.push(entry.path());
        if entry.file_type().unwrap().is_dir() { everything_below(&entry.path(), found); }
    }
}

#[test]
fn a_blank_stick_gets_its_folders_whole_with_the_companions_macos_writes() {
    for companions in [false, true] {
        let (home, stick) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let tracks = library(home.path());
        let mut staged = (0, 0);
        sync(stick.path(), &tracks, |at, stage| {
            // What macOS does on FAT32 and exFAT: a `._` file beside each file and folder.
            if companions && at == "verifying" {
                let mut found = Vec::new();
                everything_below(stage, &mut found);
                for path in found {
                    std::fs::write(path.with_file_name(format!("._{}", path.file_name().unwrap().to_string_lossy())), b"x").unwrap();
                }
            }
            if at == "publishing" {
                assert!(!stick.path().join("PIONEER/USBANLZ").exists(), "it comes with the cues in it");
                staged = (node(stage.join("Contents/Artist 0")), node(stage.join("PIONEER/USBANLZ")));
            }
        }).unwrap();
        assert_eq!((node(stick.path().join("Contents/Artist 0")), node(stick.path().join("PIONEER/USBANLZ"))), staged, "the staged folders themselves, companions: {companions}");
        assert!(rbl_export::verify(stick.path()).unwrap().is_ok());
        assert!(sync(stick.path(), &tracks, |_, _| {}).unwrap().up_to_date);
    }
}

#[test]
fn a_sync_of_nothing_still_leaves_the_folders() {
    let stick = tempfile::tempdir().unwrap();
    sync(stick.path(), &[], |_, _| {}).unwrap();
    for folder in ["Contents", "PIONEER/USBANLZ", "PIONEER/rekordbox"] {
        assert!(stick.path().join(folder).is_dir(), "{folder}");
    }
}

#[test]
fn a_song_that_went_missing_or_changed_or_leads_off_the_stick_is_still_noticed() {
    let (home, stick, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let tracks = library(home.path());
    sync(stick.path(), &tracks, |_, _| {}).unwrap();
    let song = |number: usize| stick.path().join(format!("Contents/Artist {number}/Album/song {number}.mp3"));
    let right = |number: usize| std::fs::read(&tracks[number].source_path).unwrap();

    std::fs::remove_file(song(1)).unwrap();
    std::fs::write(song(2), vec![9_u8; right(2).len()]).unwrap();
    let analysis = {
        let mut found = Vec::new();
        everything_below(&stick.path().join("PIONEER/USBANLZ"), &mut found);
        found.into_iter().find(|path| path.extension().is_some_and(|kind| kind == "EXT")).unwrap()
    };
    std::fs::remove_file(&analysis).unwrap();
    sync(stick.path(), &tracks, |_, _| {}).unwrap();
    for number in 0..SONGS { assert_eq!(std::fs::read(song(number)).unwrap(), right(number), "song {number}"); }
    assert!(analysis.is_file());
    assert!(rbl_export::verify(stick.path()).unwrap().is_ok());

    // The folder two above a song is now a link to one off the stick that looks the same.
    let artist = stick.path().join("Contents/Artist 1");
    let away = elsewhere.path().join("Artist 1");
    assert!(std::process::Command::new("cp").arg("-Rp").arg(&artist).arg(&away).status().unwrap().success());
    std::fs::remove_dir_all(&artist).unwrap();
    std::os::unix::fs::symlink(&away, &artist).unwrap();
    let refused = sync(stick.path(), &tracks, |_, _| {}).unwrap_err().to_string();
    assert!(refused.contains("outside the USB"), "{refused}");
    assert_eq!(std::fs::read(away.join("Album/song 1.mp3")).unwrap(), right(1));
}

const JOURNAL: &str = ".rbxport-publication";

fn copy_of(folder: &Path, to: &Path) {
    assert!(std::process::Command::new("cp").arg("-Rp").arg(folder).arg(to).status().unwrap().success());
}

fn move_to(from: &Path, to: &Path) {
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::rename(from, to).unwrap();
}

/// Takes the last steps of the switch on `stick` back, so that it is as it was after `done` of them. With `half`,
/// the next one had begun: the file it replaces is copied aside. Gives the number of steps.
fn pull_back(stick: &Path, done: usize, half: bool) -> usize {
    let journal = stick.join(JOURNAL);
    let steps: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(journal.join("publication.json")).unwrap()).unwrap();
    for step in steps[done.min(steps.len())..].iter().rev() {
        let path = step["path"].as_str().unwrap();
        let (target, previous) = (stick.join(path), journal.join(".previous").join(path));
        if step["present"].as_bool().unwrap() { move_to(&target, &journal.join(path)); }
        if previous.exists() { move_to(&previous, &target); }
    }
    if let Some(next) = steps.get(done).filter(|next| half && !next["path"].as_str().unwrap().ends_with("manifest.json")) {
        let path = next["path"].as_str().unwrap();
        if stick.join(path).exists() { copy_of(&stick.join(path), &journal.join(".previous").join(path)); }
    }
    steps.len()
}

/// Another program's file at `path`: written now, some time after the sync.
fn written_later(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
    std::fs::File::options().write(true).open(path).unwrap().set_modified(later).unwrap();
}

/// Only `exportLibrary.db` and the cues are switched, so both sets have the same `export.pdb`.
#[test]
fn a_pull_while_one_library_is_switched_leaves_the_others_right() {
    let (home, place) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (stick, seen) = (place.path().join("stick"), place.path().join("seen"));
    std::fs::create_dir(&stick).unwrap();
    let mut tracks = library(home.path());
    sync(&stick, &tracks, |_, _| {}).unwrap();
    let of = |stick: &Path| SAME.map(|name| std::fs::read(stick.join("PIONEER/rekordbox").join(name)).unwrap());
    let held = of(&stick);
    // Another program's own `export.pdb`, which a library with another title gives.
    let theirs = {
        let other = place.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let mut tracks = tracks.clone();
        tracks[1].title = "Theirs".into();
        sync(&other, &tracks, |_, _| {}).unwrap();
        std::fs::read(other.join("PIONEER/rekordbox/export.pdb")).unwrap()
    };
    assert_ne!(theirs, held[0]);

    change_a_cue(&mut tracks, 20_000);
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    export_with_options(&stick, &tracks, &[list], &[], &options, &mut |progress| {
        if progress.stage == "finalizing" && !seen.exists() { copy_of(&stick, &seen); }
    }).unwrap();
    let record = std::fs::read_to_string(seen.join(JOURNAL).join("publication.json")).unwrap();
    assert!(record.contains("exportLibrary.db\"") && SAME.iter().all(|name| !record.contains(name)), "{record}");

    let steps = pull_back(&seen, usize::MAX, false);
    for (done, half) in (0..=steps).flat_map(|done| [(done, false), (done, true)]) {
        // What was written since matters no more halfway than between two steps.
        for since in if half { &["nothing"][..] } else { &["nothing", "the same bytes", "other bytes"] }.iter().copied() {
            let at = format!("pulled after {done} of {steps} steps, halfway into the next: {half}, then {since} written");
            let pulled = place.path().join("pulled");
            copy_of(&seen, &pulled);
            pull_back(&pulled, done, half);
            assert_eq!(of(&pulled), held, "{at}");
            assert!(rbl_export::verify(&pulled).unwrap().is_ok(), "{at}: as it is pulled");
            let pdb = pulled.join("PIONEER/rekordbox/export.pdb");
            match since { "the same bytes" => written_later(&pdb, &held[0]), "other bytes" => written_later(&pdb, &theirs), _ => {} }
            let result = sync(&pulled, &tracks, |_, _| {});
            if since == "other bytes" {
                // Said as for any stick another program changed, and their file is not written over.
                let refused = result.unwrap_err().to_string();
                assert!(refused.contains("'Theirs' changed on the USB. Import its changes before syncing"), "{at}: {refused}");
                assert_eq!(std::fs::read(&pdb).unwrap(), theirs, "{at}");
            } else {
                result.unwrap_or_else(|error| panic!("{at}: {error}"));
                assert_eq!(of(&pulled), held, "{at}");
                assert!(rbl_export::verify(&pulled).unwrap().is_ok(), "{at}");
                assert!(sync(&pulled, &tracks, |_, _| {}).unwrap().up_to_date, "{at}: with the new cue");
            }
            std::fs::remove_dir_all(&pulled).unwrap();
        }
    }
}

#[test]
fn another_program_writing_a_library_during_the_sync_is_told_apart_by_its_bytes() {
    let (home, stick) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut tracks = library(home.path());
    sync(stick.path(), &tracks, |_, _| {}).unwrap();
    let libraries = stick.path().join("PIONEER/rekordbox");
    let (pdb, database) = (libraries.join("export.pdb"), libraries.join("exportLibrary.db"));
    let (held, before) = (std::fs::read(&pdb).unwrap(), std::fs::read(&database).unwrap());

    // Other bytes: after the choice to leave the file alone, and before anything on the stick changes.
    change_a_cue(&mut tracks, 20_000);
    let mut other = held.clone();
    let last = other.len() - 1;
    other[last] ^= 0xff;
    let refused = sync(stick.path(), &tracks, |at, _| if at == "publishing" { written_later(&pdb, &other); }).unwrap_err().to_string();
    assert!(refused.contains("device changed during sync"), "{refused}");
    assert_eq!((std::fs::read(&pdb).unwrap(), std::fs::read(&database).unwrap()), (other, before), "nothing was switched");

    // The same bytes: nothing changed, so the sync goes on and their file stays, with its time.
    written_later(&pdb, &held);
    let mut theirs = None;
    sync(stick.path(), &tracks, |at, _| if at == "publishing" {
        written_later(&pdb, &held);
        theirs = Some((node(&pdb), std::fs::metadata(&pdb).unwrap().modified().unwrap()));
    }).unwrap();
    assert_eq!(Some((node(&pdb), std::fs::metadata(&pdb).unwrap().modified().unwrap())), theirs);
    assert!(rbl_export::verify(stick.path()).unwrap().is_ok());
    assert!(sync(stick.path(), &tracks, |_, _| {}).unwrap().up_to_date, "a new time alone is no change");
}
