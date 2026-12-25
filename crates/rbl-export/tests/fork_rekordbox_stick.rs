//! The first sync of a stick that rekordbox exported counts only the songs it
//! copies. The helpers are those of upstream's `rekordbox_stick.rs`.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::path::Path;

use rbl_export::{SourcePlaylist, SourceTrack};

const DB_ID: u64 = 4_242;

fn track(dir: &Path, id: u64) -> SourceTrack {
    let path = dir.join(format!("source-{id}.mp3"));
    std::fs::write(&path, vec![id as u8; 2048]).unwrap();
    SourceTrack {
        id,
        source_path: path,
        title: format!("Track {id}"),
        artist: "TRIODE".into(),
        bpm_x100: 12_800,
        duration_sec: 300,
        analysis: vec![("DAT".into(), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish())],
        ..SourceTrack::default()
    }
}

fn library() -> rbl_export::SyncSource {
    rbl_export::SyncSource { db_id: DB_ID, ..Default::default() }
}

fn sync_to(dest: &Path, tracks: &[SourceTrack], playlists: &[SourcePlaylist]) -> rbl_export::Result<rbl_export::ExportReport> {
    rbl_export::export_full(dest, tracks, playlists, &[], None, Some(&library()), &mut |_| {})
}

/// Tracks 1 to 4 in a playlist, without rbxport's own record of the export:
/// the stick as rekordbox leaves it.
fn exported_elsewhere(src: &Path, dest: &Path) {
    let tracks: Vec<SourceTrack> = (1..=4).map(|id| track(src, id)).collect();
    let playlists = vec![SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() }];
    sync_to(dest, &tracks, &playlists).unwrap();
    std::fs::remove_file(rbl_export::Manifest::path(dest)).unwrap();
}

#[test]
fn the_tracks_a_rekordbox_stick_keeps_are_not_counted_as_copies() {
    let (src, dest) = (tempfile::tempdir().unwrap(), common::stick());
    exported_elsewhere(src.path(), dest.path());
    let tracks = vec![track(src.path(), 5)];
    let playlists = vec![SourcePlaylist { id: 20, name: "New".into(), track_indices: vec![0], ..Default::default() }];
    let library = library();
    let options = rbl_export::ExportOptions { sync: Some(&library), ..Default::default() };

    let plan = rbl_export::plan::preview(dest.path(), &tracks, &playlists, &[], &options).unwrap();
    assert_eq!(plan.tracks.len(), 5, "the stick's own four tracks are carried");
    assert_eq!((plan.estimate.copy_bytes, plan.estimate.tracks_new), (2048, 1), "only the selected track is copied: {:?}", plan.estimate);

    let report = sync_to(dest.path(), &tracks, &playlists).unwrap();
    assert_eq!(report.bytes_copied, 2048);
}
