//! A repair of a pulled stick can leave an empty file where a folder was half made. A sync says which one, or takes it off
//! when nothing but a stage can have had its name.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use fork_common::tree;
use rbl_export::{export, ExportOptions, ExportReport, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::path::Path;

fn song(folder: &Path, i: u32) -> SourceTrack {
    let home = folder.join(i.to_string());
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("a.wav"), fork_common::audio(false, i, 1500)).unwrap();
    for (ext, bytes) in fork_common::analysis(100 + i) { std::fs::write(home.join(format!("ANLZ0000.{ext}")), bytes).unwrap(); }
    SourceTrack { id: u64::from(i), source_path: home.join("a.wav"), title: format!("Song {i}"), artist: format!("Artist {i}"), sample_rate: 44_100, duration_sec: 1, analysis_source: Some(home.join("ANLZ0000.DAT")), ..Default::default() }
}

fn sync(stick: &Path, tracks: &[SourceTrack]) -> rbl_export::Result<ExportReport> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    export(stick, tracks, &[list], &ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() })
}

#[test]
fn a_file_where_a_folder_has_to_go_is_named_before_anything_changes() {
    let dir = tempfile::tempdir().unwrap();
    let tracks: Vec<_> = (1..=2).map(|i| song(&dir.path().join("library"), i)).collect();
    // The folders that the second song brings.
    let whole = dir.path().join("whole");
    std::fs::create_dir(&whole).unwrap();
    assert!(sync(&whole, &tracks).unwrap().verified);
    let cues = tree(&whole).keys().filter(|path| path.contains("USBANLZ")).map(|path| Path::new(path).parent().unwrap().to_str().unwrap().to_owned()).collect::<std::collections::BTreeSet<_>>();
    let one = dir.path().join("one");
    std::fs::create_dir(&one).unwrap();
    assert!(sync(&one, &tracks[..1]).unwrap().verified);
    let cues = cues.into_iter().find(|folder| !one.join(folder).exists()).unwrap();
    for place in ["Contents/Artist 2", &cues] { for (bytes, words) in [(&b""[..], "is an empty file where a folder has to go. Delete that file and sync again."), (b"theirs", "is a file where a folder has to go. Move it somewhere else and sync again.")] {
        let stick = dir.path().join("stick");
        fork_common::copy_tree(&one, &stick);
        std::fs::create_dir_all(stick.join(place).parent().unwrap()).unwrap();
        std::fs::write(stick.join(place), bytes).unwrap();
        let before = tree(&stick);
        let said = sync(&stick, &tracks).unwrap_err().to_string();
        assert!(said.contains(&format!("“{place}” on the USB {words}")), "{said}");
        assert!(tree(&stick) == before, "{place}");
        std::fs::remove_file(stick.join(place)).unwrap();
        let report = sync(&stick, &tracks).unwrap();
        assert!(report.verified && report.tracks_added == 1, "{report:?}");
        std::fs::remove_dir_all(&stick).unwrap();
    } }
}

#[test]
fn an_empty_file_with_the_name_of_a_stage_goes_with_the_next_sync() {
    let dir = tempfile::tempdir().unwrap();
    let (stick, tracks) = (dir.path().join("stick"), [song(&dir.path().join("library"), 1)]);
    std::fs::create_dir(&stick).unwrap();
    std::fs::write(stick.join(".rbxport-staging-Ab3dE6"), b"").unwrap();
    std::fs::write(stick.join(".rbxport-staging-theirs"), b"theirs").unwrap();
    assert!(sync(&stick, &tracks).unwrap().verified);
    assert!(!stick.join(".rbxport-staging-Ab3dE6").exists());
    assert_eq!(std::fs::read(stick.join(".rbxport-staging-theirs")).unwrap(), b"theirs");
}
