//! A Greek artist in more than one spelling. exFAT takes `Νικος` and `Νικοσ`
//! for one folder. macOS 26 does so on the disk and not in its memory, where a
//! file made through one spelling is not there under the other.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use fork_common::{analysis, audio, recording};
use rbl_export::{ExportOptions, ExportReport, Manifest, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::path::Path;

/// One song each, with an album of its own.
fn songs(library: &Path, artists: &[&str]) -> Vec<SourceTrack> {
    artists.iter().zip(1..).map(|(artist, id)| song(library, id, artist, &format!("Album {id}"))).collect()
}

/// One song each, all in albums of one name, so their files have one name too.
fn namesakes(library: &Path, artists: &[&str]) -> Vec<SourceTrack> {
    artists.iter().zip(1..).map(|(artist, id)| song(library, id, artist, "Album")).collect()
}

fn song(library: &Path, id: u32, artist: &str, album: &str) -> SourceTrack {
    let folder = library.join(id.to_string());
    let source_path = folder.join("same.wav");
    if !source_path.exists() {
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&source_path, audio(false, id, 1500 + id as usize)).unwrap();
        for (ext, bytes) in analysis(id) { std::fs::write(folder.join(format!("ANLZ0000.{ext}")), bytes).unwrap(); }
    }
    SourceTrack {
        id: u64::from(id), source_path, title: format!("Song {id}"), artist: artist.into(), album: album.into(),
        analysis_source: Some(folder.join("ANLZ0000.DAT")), sample_rate: 44_100, duration_sec: 1, ..Default::default()
    }
}

fn sync(stick: &Path, tracks: &[SourceTrack]) -> Result<ExportReport, String> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), ..Default::default() };
    let mut stage = "";
    rbl_export::export_with_options(stick, tracks, &[list], &[], &options, &mut |p| stage = p.stage).map_err(|e| format!("{e}, while {stage}"))
}

/// Each song's folder, once its file is seen to play the song.
fn folders(stick: &Path) -> Vec<String> {
    Manifest::load(stick).unwrap().tracks.iter().map(|song| {
        assert_eq!(recording(&std::fs::read(stick.join(song.audio.trim_start_matches('/'))).unwrap()), Ok(song.library_id as u32), "{}", song.audio);
        song.audio.split('/').nth(2).unwrap().to_owned()
    }).collect()
}

const BEFORE: [&str; 4] = ["Νικος", "ΝΙΚΟΣ", "Νικοσ", "Ann"];
const AFTER: [&str; 4] = ["Νικοσ", "Νικος", "ΝΙΚΟΣ", "ANN"];

/// Only what macOS keeps apart is brought together: capitals stay as they are.
#[test]
fn a_folder_exfat_takes_for_another_has_its_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let stick = dir.path().join("stick");
    std::fs::create_dir_all(&stick).unwrap();
    sync(&stick, &songs(dir.path(), &BEFORE)).unwrap();
    assert_eq!(folders(&stick), ["Νικος", "ΝΙΚΟΣ", "Νικος", "Ann"]);
    // A new artist takes the spelling the stick has, whichever comes first in the library.
    let other = dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    sync(&other, &songs(dir.path(), &["Ann", "Νικοσ"])).unwrap();
    sync(&other, &songs(dir.path(), &["Νικος", "Νικοσ"])).unwrap();
    assert_eq!(folders(&other), ["Νικοσ", "Νικοσ"]);
}

/// One file for both would leave a song playing the other.
#[test]
fn songs_with_one_file_name_in_two_spellings_both_arrive() {
    let dir = tempfile::tempdir().unwrap();
    let stick = dir.path().join("stick");
    std::fs::create_dir_all(&stick).unwrap();
    sync(&stick, &namesakes(dir.path(), &["Νικος", "Νικοσ"])).unwrap();
    assert_eq!(folders(&stick), ["Νικος", "Νικος"]);
    let names: Vec<_> = Manifest::load(&stick).unwrap().tracks.into_iter().map(|song| song.audio.rsplit_once('/').unwrap().1.to_owned()).collect();
    assert_eq!(names[0], "same.wav");
    assert!(names[1].starts_with("same-") && names[1].ends_with(".wav"), "{names:?}");
}

#[cfg(target_os = "macos")]
#[test]
fn an_artist_in_three_spellings_syncs_to_an_exfat_stick() {
    syncs_to_exfat(songs);
}

#[cfg(target_os = "macos")]
#[test]
fn songs_with_one_file_name_in_three_spellings_sync_to_an_exfat_stick() {
    syncs_to_exfat(namesakes);
}

#[cfg(target_os = "macos")]
fn syncs_to_exfat(songs: fn(&Path, &[&str]) -> Vec<SourceTrack>) {
    struct Mounted<'a>(&'a Path);
    impl Drop for Mounted<'_> {
        fn drop(&mut self) {
            hdiutil(&["detach", "-quiet", "-force", self.0.to_str().unwrap()]);
        }
    }
    fn hdiutil(args: &[&str]) -> bool {
        std::process::Command::new("hdiutil").args(args).status().unwrap().success()
    }
    let dir = tempfile::tempdir().unwrap();
    let (image, at) = (dir.path().join("stick.sparseimage"), dir.path().join("stick"));
    std::fs::create_dir_all(&at).unwrap();
    if !hdiutil(&["create", "-quiet", "-size", "200m", "-type", "SPARSE", "-fs", "ExFAT", "-volname", "RBXT", "-layout", "MBRSPUD", image.to_str().unwrap()]) {
        eprintln!("skipped: no exFAT image can be made here");
        return;
    }
    let plug_in = || {
        assert!(hdiutil(&["attach", "-quiet", "-nobrowse", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]));
        Mounted(&at)
    };
    let stick = plug_in();
    // What a sync that stopped at this left behind. macOS may refuse to make the second here.
    let left = at.join(".rbxport-staging-left/Contents");
    for folder in ["Νικος/Album 1", "Νικοσ/Album 2"] {
        let folder = left.join(folder);
        let _ = std::fs::create_dir_all(&folder).and_then(|()| std::fs::write(folder.join("same.wav"), "left"));
    }
    assert!(left.exists());
    sync(&at, &songs(dir.path(), &BEFORE)).unwrap();
    sync(&at, &songs(dir.path(), &AFTER)).unwrap();
    // Ejected, not pulled: nothing checks the volume before macOS mounts it again.
    assert!((0..10).any(|_| hdiutil(&["detach", "-quiet", at.to_str().unwrap()]) || { std::thread::sleep(std::time::Duration::from_secs(1)); false }));
    std::mem::forget(stick);
    // Plugged in again, macOS has forgotten what it knew and reads what is there.
    let _stick = plug_in();
    folders(&at);
    assert!(sync(&at, &songs(dir.path(), &AFTER)).unwrap().up_to_date);    let staging: Vec<_> = std::fs::read_dir(&at).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).filter(|name| name.starts_with(".rbxport-staging")).collect();
    assert!(staging.is_empty(), "{staging:?}");
}
