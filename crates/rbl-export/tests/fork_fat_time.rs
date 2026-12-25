//! Try only: a first sync of 30 songs by 30 artists to a FAT32 image, on the slow stick of `speed-c18`.
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_export::{export_with_options, ExportOptions, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn run(program: &str, args: &[&str]) -> (i32, String) {
    let out = Command::new("perl").args(["-e", "alarm 90; exec @ARGV", program]).args(args).stdin(Stdio::null()).output().unwrap();
    let code = out.status.code().unwrap_or(-1);
    if code == -1 { println!("HUNG: {program} {args:?}"); std::process::exit(9); }
    (code, String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

fn song(folder: &Path, i: usize) -> SourceTrack {
    let source_path = folder.join(format!("t{i:03}.mp3"));
    let artwork = folder.join(format!("cover{i:03}/artwork.jpg"));
    if !source_path.exists() {
        std::fs::write(&source_path, vec![i as u8; 2_000_000]).unwrap();
        std::fs::create_dir_all(artwork.parent().unwrap()).unwrap();
        for name in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] { std::fs::write(artwork.with_file_name(name), vec![i as u8; 4000]).unwrap(); }
    }
    let analysis = |ext: &str| (ext.to_owned(), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish());
    SourceTrack {
        id: i as u64 + 1, source_path, title: format!("T {i:03}"), artist: format!("Artist {i}"), album: format!("Album {}", i % 7),
        analysis: vec![analysis("DAT"), analysis("EXT")], artwork: Some(artwork), ..Default::default()
    }
}

/// While the switch-over's journal is there: the new folders in its list that have left it, those still in it, and the
/// new files that went by themselves.
fn moved(stick: &Path) -> Option<(usize, usize, Vec<String>)> {
    let journal = stick.join(".rbxport-publication");
    let list: Vec<PathBuf> = serde_json::from_slice(&std::fs::read(journal.join(".at-home")).ok()?).ok()?;
    let record: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(journal.join("publication.json")).ok()?).ok()?;
    let (here, whole): (Vec<_>, Vec<_>) = list.into_iter().partition(|folder| journal.join(folder).is_dir());
    let single = record.iter().filter(|entry| entry["present"] == true).filter_map(|entry| entry["path"].as_str()).filter(|path| !whole.iter().any(|folder| Path::new(path).starts_with(folder))).map(str::to_owned).collect();
    Some((whole.len(), here.len(), single))
}

#[test]
fn the_sync() {
    let Some(stick) = std::env::var_os("TIME_STICK").map(PathBuf::from) else { return };
    let arm = PathBuf::from(std::env::var_os("SLOWSTICK_ARM").unwrap());
    let mut tracks: Vec<_> = (0..30).map(|i| song(&PathBuf::from(std::env::var_os("TIME_SONGS").unwrap()), i)).collect();
    let list = |tracks: &[SourceTrack]| SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    std::fs::write(&arm, b"1").unwrap();
    let start = Instant::now();
    let mut stages: Vec<(&'static str, u128)> = Vec::new();
    assert!(export_with_options(&stick, &tracks, &[list(&tracks)], &[], &options, &mut |p| if stages.last().map(|last| last.0) != Some(p.stage) { stages.push((p.stage, start.elapsed().as_millis())); }).unwrap().verified);
    let all = start.elapsed().as_millis();
    std::fs::remove_file(&arm).unwrap();
    println!("TIME first sync {all} ms, stages begin at {stages:?}");
    // The driver of macOS 15 gives files a later time for some seconds after a sync.
    std::thread::sleep(Duration::from_secs(15));
    let more: Vec<_> = (30..31).map(|i| song(&PathBuf::from(std::env::var_os("TIME_SONGS").unwrap()), i)).collect();
    tracks.extend(more);
    std::fs::write(&arm, b"1").unwrap();
    let start = Instant::now();
    assert!(export_with_options(&stick, &tracks, &[list(&tracks)], &[], &options, &mut |_| {}).unwrap().verified);
    println!("TIME one song more {} ms", start.elapsed().as_millis());
    std::fs::remove_file(&arm).unwrap();
}

/// How the new folders and files of ordinary syncs get to their place: whole, or one by one.
#[test]
fn what_moves_whole() {
    let dir = tempfile::tempdir().unwrap();
    let (image, at) = (dir.path().join("stick.dmg"), dir.path().join("mnt"));
    let (code, said) = run("hdiutil", &["create", "-quiet", "-size", "300m", "-type", "UDIF", "-layout", "MBRSPUD", "-fs", "MS-DOS FAT32", "-volname", "WHOLE", image.to_str().unwrap()]);
    assert_eq!(code, 0, "{said}");
    std::fs::create_dir_all(&at).unwrap();
    let (code, said) = run("hdiutil", &["attach", "-quiet", "-nobrowse", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]);
    assert_eq!(code, 0, "{said}");
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    for (what, count, other) in [("a first sync of 30 songs", 30, false), ("one song more, of a new artist", 31, false), ("one more, on a new album of an artist that is there", 32, true)] {
        let mut tracks: Vec<_> = (0..count).map(|i| song(dir.path(), i)).collect();
        if other { let last = tracks.last_mut().unwrap(); last.artist = "Artist 1".into(); last.album = "Another".into(); }
        let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
        std::thread::sleep(Duration::from_secs(20));
        let mut last = None;
        assert!(export_with_options(&at, &tracks, &[list], &[], &options, &mut |_| if let Some(now) = moved(&at) { last = Some(now); }).unwrap().verified);
        let (whole, here, single) = last.expect("a look while the journal was there");
        println!("WHOLE {what}: {whole} new folders went whole, {here} did not, {} files by themselves: {single:?}", single.len());
        let left: Vec<_> = std::fs::read_dir(&at).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        println!("WHOLE left at the top: {left:?}, verify: {:?}", rbl_export::verify(&at).map(|report| report.errors));
    }
    let (code, said) = run("hdiutil", &["detach", at.to_str().unwrap()]);
    if code != 0 { println!("STAYS ATTACHED: {said}"); std::process::exit(9); }
}

#[test]
fn a_first_sync_on_the_slow_stick() {
    if std::env::var_os("TIME_STICK").is_some() { return; }
    let dir = tempfile::tempdir().unwrap();
    let slow = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".cache/rbxport-burn/speed-c18/slowstick.dylib");
    assert!(slow.is_file());
    let songs = dir.path().join("songs");
    std::fs::create_dir_all(&songs).unwrap();
    for turn in 0..3 {
        let (image, at) = (dir.path().join(format!("{turn}.dmg")), dir.path().join("mnt"));
        let (code, said) = run("hdiutil", &["create", "-quiet", "-size", "300m", "-type", "UDIF", "-layout", "MBRSPUD", "-fs", "MS-DOS FAT32", "-volname", "TIME", image.to_str().unwrap()]);
        assert_eq!(code, 0, "{said}");
        std::fs::create_dir_all(&at).unwrap();
        let (code, said) = run("hdiutil", &["attach", "-quiet", "-nobrowse", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]);
        assert_eq!(code, 0, "{said}");
        std::thread::sleep(Duration::from_secs(50));
        let out = Command::new(std::env::current_exe().unwrap()).args(["--exact", "the_sync", "--nocapture"]).env("TIME_STICK", &at).env("TIME_SONGS", &songs)
            .env("SLOWSTICK_ARM", dir.path().join("arm")).env("DYLD_INSERT_LIBRARIES", &slow).output().unwrap();
        for line in (String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)).lines().filter(|line| ["TIME", "SLOWSTICK", "panicked"].iter().any(|word| line.contains(word))) { println!("{turn}: {line}"); }
        let (code, said) = run("hdiutil", &["detach", at.to_str().unwrap()]);
        if code != 0 { println!("STAYS ATTACHED: {said}"); std::process::exit(9); }
        std::fs::remove_file(&image).unwrap();
    }
}
