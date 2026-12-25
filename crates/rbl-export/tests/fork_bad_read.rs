//! Try: a stick whose record does not open for one moment, on upstream's own release.
#![cfg(unix)]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_export::{export_with_options, ExportOptions, ExportReport, Manifest, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

fn wav(sound: i16) -> Vec<u8> {
    let data: Vec<u8> = std::iter::repeat_n(sound.to_le_bytes(), 88_200).flatten().collect();
    let mut out = b"RIFF".to_vec();
    out.extend((36 + data.len() as u32).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16_u32.to_le_bytes());
    for (value, wide) in [(1_u32, false), (2, false), (44_100, true), (176_400, true), (4, false), (16, false)] {
        if wide { out.extend(value.to_le_bytes()) } else { out.extend((value as u16).to_le_bytes()) }
    }
    out.extend(b"data");
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    out
}

fn sync(stick: &Path, tracks: &[SourceTrack], look: &mut dyn FnMut()) -> rbl_export::Result<ExportReport> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    export_with_options(stick, tracks, &[list], &[], &ExportOptions { sync: Some(&source), ..Default::default() }, &mut |_| look())
}

/// The songs a player lists, and the song files there are.
fn has(stick: &Path) -> (Vec<String>, usize) {
    let bytes = std::fs::read(stick.join("PIONEER/rekordbox/export.pdb")).unwrap();
    let pdb = rbl_pdb::Pdb::parse(&bytes).unwrap();
    let mut titles: Vec<String> = pdb.track_rows(pdb.table(rbl_pdb::PageType::Tracks).unwrap()).into_iter().map(|row| row.title).collect();
    titles.sort();
    let (mut files, mut folders) = (0, vec![stick.join("Contents")]);
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap().flatten() {
            if entry.path().is_dir() { folders.push(entry.path()) } else { files += usize::from(entry.path().extension().is_some_and(|ext| ext == "wav")) }
        }
    }
    (titles, files)
}

#[test]
fn a_song_that_left_the_library_leaves_the_stick_also_when_the_record_did_not_open_once() {
    let (home, stick) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let stick = stick.path();
    let tracks: Vec<_> = (1..=3_u16).map(|id| {
        let source_path = home.path().join(format!("{id}.wav"));
        std::fs::write(&source_path, wav(id as i16 * 100)).unwrap();
        SourceTrack { id: u64::from(id), source_path, title: format!("Song {id}"), artist: "Ann".into(), album: "Album".into(), sample_rate: 44_100, duration_sec: 1, ..Default::default() }
    }).collect();
    sync(stick, &tracks, &mut || {}).unwrap();
    assert_eq!(has(stick).0.len(), 3);
    let record = Manifest::path(stick);
    let lock = |mode| std::fs::set_permissions(&record, std::fs::Permissions::from_mode(mode)).unwrap();
    lock(0o000);
    let first = sync(stick, &tracks[..2], &mut || lock(0o644));
    lock(0o644);
    let told = first.as_ref().map(|r| (r.verified, r.failed.len(), r.skipped.len(), r.warnings.len())).map_err(ToString::to_string);
    let then = has(stick);
    let next = sync(stick, &tracks[..2], &mut || {}).map(|r| r.up_to_date).map_err(|e| e.to_string());
    let now = has(stick);
    eprintln!("the sync: {told:?}, the stick has {then:?}. The next one, up to date: {next:?}, the stick has {now:?}");
    assert_eq!(now, (vec!["Song 1".to_owned(), "Song 2".to_owned()], 2));
    assert!(first.is_err() || then == now);
}
