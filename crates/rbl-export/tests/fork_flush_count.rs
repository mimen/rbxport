//! Try: the changes and the flushes of a sync, step by step, on a plain folder.
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_export::{export_with_options, ExportOptions, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::path::{Path, PathBuf};
use std::process::Command;

fn song(folder: &Path, i: usize, length: usize) -> SourceTrack {
    let source_path = folder.join(format!("t{i:03}.mp3"));
    std::fs::write(&source_path, vec![(length % 251) as u8; length]).unwrap();
    let artwork = folder.join(format!("cover{i:03}/artwork.jpg"));
    std::fs::create_dir_all(artwork.parent().unwrap()).unwrap();
    for name in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] { std::fs::write(artwork.with_file_name(name), vec![(i + length) as u8; 4000]).unwrap(); }
    let analysis = |ext: &str| (ext.to_owned(), rbl_anlz::AnlzBuilder::new().path(&format!("/{length}.mp3")).finish());
    SourceTrack {
        id: i as u64 + 1, source_path, title: format!("T {i:03}"), artist: format!("Artist {}", i % 30), album: format!("Album {}", i % 45),
        analysis: vec![analysis("DAT"), analysis("EXT")], artwork: Some(artwork), ..Default::default()
    }
}

fn sync(stick: &Path, tracks: &[SourceTrack], stage: &mut dyn FnMut(&'static str)) {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    export_with_options(stick, tracks, &[list], &[], &options, &mut |p| stage(p.stage)).unwrap();
}

#[test]
fn the_syncs() {
    let Some(stick) = std::env::var_os("COUNT_ROOT").map(PathBuf::from) else { return };
    let source = PathBuf::from(std::env::var_os("LIBRARY").unwrap());
    let folder = |name: &str| { let at = source.join(name); std::fs::create_dir_all(&at).unwrap(); at };
    let mut tracks: Vec<SourceTrack> = (0..160).map(|i| song(&folder("a"), i, 60_000 + i * 100)).collect();
    let mark = |what: &str| { let _ = std::fs::metadata(format!("/stage/{what}")); };
    let run = |name: &str, tracks: &[SourceTrack]| {
        mark(&format!("SYNC {name}"));
        let mut last = "";
        sync(&stick, tracks, &mut |stage| if stage != last { last = stage; mark(stage); });
        mark("END");
    };
    run("first sync, 120 songs", &tracks[..120]);
    run("nothing to do", &tracks[..120]);
    tracks[5].analysis = vec![("DAT".into(), rbl_anlz::AnlzBuilder::new().path("/other.mp3").finish()), ("EXT".into(), rbl_anlz::AnlzBuilder::new().path("/other.mp3").finish())];
    run("one song's cues", &tracks[..120]);
    tracks[7].title = "Another title".into();
    run("one title", &tracks[..120]);
    run("one new song", &tracks[..121]);
    for i in 0..20 { let again = song(&folder("covers"), i, 1000 + i); tracks[i].artwork = again.artwork; }
    run("20 covers", &tracks[..121]);
    for i in 40..60 { tracks[i].artist = format!("Someone {i}"); }
    for i in 60..70 { tracks[i] = song(&folder("again"), i, 90_000 + i * 100); }
    run("40 leave, 39 arrive, 20 move, 10 replaced", &tracks[40..]);
}

#[test]
fn count() {
    if std::env::var_os("COUNT_ROOT").is_some() { return; }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("count.c"), include_str!("fork_common/count.c")).unwrap();
    assert!(Command::new("cc").args(["-dynamiclib", "-O1", "-w", "-o"]).arg(root.join("count.dylib")).arg(root.join("count.c")).status().unwrap().success());
    std::fs::create_dir(root.join("stick")).unwrap();
    let out = Command::new(std::env::current_exe().unwrap()).args(["--exact", "the_syncs"]).env("DYLD_INSERT_LIBRARIES", root.join("count.dylib"))
        .env("COUNT_ROOT", root.join("stick")).env("COUNT_LOG", root.join("log")).env("LIBRARY", root.join("library")).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    println!("LOG BEGINS\n{}LOG ENDS", std::fs::read_to_string(root.join("log")).unwrap());
}
