//! A sync changes no more on a stick than it has to, and still sees what
//! happened to it since the last one.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use rbl_anlz::cues::ExportCue;
use rbl_export::{export_with_options, ExportOptions, ExportReport, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::path::{Path, PathBuf};

const SONGS: usize = 3;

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

fn everything_below(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(folder).unwrap().flatten() {
        found.push(entry.path());
        if entry.file_type().unwrap().is_dir() { everything_below(&entry.path(), found); }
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
