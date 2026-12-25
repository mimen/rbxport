//! Only to be tested: a playlist edited on the stick is in one of its two libraries and not in the other, as the released
//! version leaves it after a pull at the last step. What either kind of player shows, and what a sync makes of it.
#![cfg(unix)]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use std::path::Path;

use rbl_export::device_library::{self, Edit, Format};
use rbl_export::{catalogs, SourcePlaylist, SourceTrack};

fn library(dir: &Path) -> Vec<SourceTrack> {
    (1..=4_u64).map(|id| {
        let path = dir.join(format!("source {id}.mp3"));
        std::fs::write(&path, vec![id as u8; 2048]).unwrap();
        SourceTrack { id, source_path: path, title: format!("Song {id}"), artist: "Artist".into(), bpm_x100: 12_800, duration_sec: 300,
            analysis: vec![("DAT".into(), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish())], ..Default::default() }
    }).collect()
}

fn sync(stick: &Path, tracks: &[SourceTrack]) -> String {
    let lists = [SourcePlaylist { id: 10, name: "Set".into(), track_indices: vec![0, 1], ..Default::default() }, SourcePlaylist { id: 11, name: "Rest".into(), track_indices: vec![2, 3], ..Default::default() }];
    let tree = lists.iter().map(|list| rbl_export::sync_record::SyncNode { id: list.id, parent: 0, attribute: 0 }).collect();
    let source = rbl_export::SyncSource { db_id: 77, tree, ..Default::default() };
    match rbl_export::export_full(stick, tracks, &lists, &[], None, Some(&source), &mut |_| {}) {
        Ok(report) if report.up_to_date => "up to date".into(),
        Ok(report) => format!("syncs, warned {:?}", report.warnings.iter().map(|w| (&w.title, &w.reason)).collect::<Vec<_>>()),
        Err(error) => format!("refuses: {error}"),
    }
}

/// The playlists as a player that reads `format` lists them, and whether each song in them plays.
fn shows(stick: &Path, format: Format) -> String {
    let library = match device_library::read(stick, format) { Ok(library) => library, Err(error) => return format!("cannot be read: {error}") };
    let mut lists: Vec<String> = library.nodes.iter().map(|node| format!("{}: {}", node.name, node.tracks.iter().map(|id| library.track(*id).map_or("no such song".to_owned(), |track| {
        if stick.join(track.path.trim_start_matches('/')).is_file() { track.title.clone() } else { format!("{} WITHOUT A FILE", track.title) }
    })).collect::<Vec<_>>().join(" + "))).collect();
    lists.sort();
    lists.join("; ")
}

fn both(stick: &Path) -> String { format!("older players [{}], newer players [{}]", shows(stick, Format::DeviceLibrary), shows(stick, Format::OneLibrary)) }

#[test]
fn a_playlist_edit_that_reached_only_one_library() {
    let dir = tempfile::tempdir().unwrap();
    let tracks = library(dir.path());
    let mut later = tracks.clone();
    later[3].title = "Song 4, renamed".into();
    for what in ["add a song", "rename", "remove a song", "a new playlist", "delete"] {
        for behind in ["none", "export.pdb", "exportLibrary.db"] {
            for (next, with) in [("nothing else changed", &tracks), ("another song edited", &later)] {
                let stick = tempfile::tempdir().unwrap();
                let stick = stick.path();
                assert!(sync(stick, &tracks).starts_with("syncs"));
                let libraries = stick.join("PIONEER/rekordbox");
                let keep = dir.path().join("keep");
                let copy = |from: &Path, to: &Path| assert!(std::process::Command::new("cp").arg("-p").arg(from).arg(to).status().unwrap().success());
                if behind != "none" { copy(&libraries.join(behind), &keep); }
                let one = device_library::read(stick, Format::OneLibrary).unwrap();
                let id = one.nodes.iter().find(|node| node.name == "Set").unwrap().id;
                let song = |title: &str| one.tracks.iter().find(|track| track.title == title).unwrap().id;
                let edit = match what {
                    "add a song" => Edit::Add { playlist: id, tracks: vec![song("Song 3")], duplicates: false },
                    "rename" => Edit::Rename { id, name: "Tonight".into() },
                    "remove a song" => Edit::Remove { playlist: id, tracks: vec![song("Song 2")] },
                    "a new playlist" => Edit::Create { parent: 0, name: "Tonight".into(), folder: false },
                    _ => Edit::Delete { id },
                };
                let revision = device_library::paired_edit_revision(stick).unwrap().expect("both can be edited");
                device_library::apply_paired(stick, &revision, &edit).unwrap();
                if behind != "none" { copy(&keep, &libraries.join(behind)); }
                let before = both(stick);
                let found = catalogs::inspect(stick);
                let again = device_library::paired_edit_revision(stick).map(|revision| revision.is_some());
                let said = sync(stick, with);
                eprintln!("BEHIND {what} | old: {behind} | before the sync: {before} | the app finds {:?}, {} differences, can edit {again:?} | {next}: {said} | then {} | and again: {}", found.state, found.differences.len(), both(stick), sync(stick, with));
            }
        }
    }
}
