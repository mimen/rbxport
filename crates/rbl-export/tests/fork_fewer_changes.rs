//! A sync changes no more on a stick than it has to, and still sees what
//! happened to it since the last one.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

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
