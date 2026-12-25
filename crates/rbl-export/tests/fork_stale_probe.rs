//! Try: a first sync in which one call on the stick answers ESTALE, for every call there is.
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use fork_common::audio;
use rbl_export::{export_with_options, ExportOptions, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

fn library(folder: &Path) -> Vec<SourceTrack> {
    (1..=3u32).map(|id| {
        let home = folder.join(id.to_string());
        if !home.exists() {
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(home.join("a.wav"), audio(false, id, 1500)).unwrap();
            for name in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] { std::fs::write(home.join(name), format!("cover {id} {name}")).unwrap(); }
        }
        let analysis = |ext: &str| (ext.to_owned(), rbl_anlz::AnlzBuilder::new().path("/x.wav").finish());
        SourceTrack {
            id: u64::from(id), source_path: home.join("a.wav"), title: format!("Song {id}"), artist: format!("Artist {id}"), sample_rate: 44_100, duration_sec: 1,
            analysis: vec![analysis("DAT"), analysis("EXT")], artwork: Some(home.join("artwork.jpg")), ..Default::default()
        }
    }).collect()
}

fn sync(stick: &Path, tracks: &[SourceTrack], stage: &mut dyn FnMut(&'static str)) -> rbl_export::Result<rbl_export::ExportReport> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    export_with_options(stick, tracks, &[list], &[], &options, &mut |p| stage(p.stage))
}

/// Songs, analysis and covers, by name. The databases and the record hold random ids and times.
fn media(stick: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    fork_common::walk(stick, &mut |name, path| if name.starts_with("Contents/") || name.contains("USBANLZ") || name.contains("Artwork") { files.insert(name, std::fs::read(path).unwrap()); });
    files
}

fn folder(name: &str) -> PathBuf { PathBuf::from(std::env::var_os(name).unwrap()) }

#[test]
fn one_sync_of_the_probe() {
    if std::env::var_os("STALE_ROOT").is_none() { return; }
    let (stick, tracks, arm) = (folder("STALE_ROOT"), library(&folder("STALE_LIBRARY")), folder("STALE_ARM"));
    if std::env::var_os("STALE_SECOND").is_some() { sync(&stick, &tracks[..2], &mut |_| {}).unwrap(); }
    let mut last = "start";
    std::fs::write(&arm, b"").unwrap();
    let done = sync(&stick, &tracks, &mut |stage| last = stage);
    std::fs::remove_file(&arm).unwrap();
    let said = match &done {
        Ok(report) => format!("ok\nverified {}, skipped {:?}, failed {:?}, warnings {}", report.verified, report.skipped, report.failed, report.warnings.len()),
        Err(error) => format!("stopped\n{error}"),
    };
    std::fs::write(folder("STALE_SAID"), format!("{last}\n{said}")).unwrap();
}

fn probe(second: bool, lasts: usize) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("stale.c"), include_str!("stale.c")).unwrap();
    let shim = root.join("stale.dylib");
    assert!(Command::new("cc").args(["-dynamiclib", "-O1", "-w", "-o"]).arg(&shim).arg(root.join("stale.c")).status().unwrap().success());
    let tracks = library(&root.join("library"));
    let run = |at: usize| -> (PathBuf, Vec<String>, String) {
        let here = root.join(format!("{at}"));
        let stick = here.join("stick");
        std::fs::create_dir_all(&stick).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "one_sync_of_the_probe"]).env("DYLD_INSERT_LIBRARIES", &shim).env("STALE_ROOT", &stick).env("STALE_LIBRARY", root.join("library"))
            .env("STALE_ARM", here.join("arm")).env("STALE_SAID", here.join("said")).env("STALE_LOG", here.join("log")).env("STALE_AT", at.to_string()).env("STALE_FOR", lasts.to_string());
        if second { child.env("STALE_SECOND", "1"); }
        let out = child.output().unwrap();
        let said = std::fs::read_to_string(here.join("said")).unwrap_or_else(|_| format!("?\ndied\n{}", String::from_utf8_lossy(&out.stdout)));
        let log = std::fs::read_to_string(here.join("log")).unwrap_or_default();
        (stick, said.splitn(3, '\n').map(str::to_owned).collect(), log)
    };
    let (twin, said, log) = run(0);
    assert_eq!(said[1], "ok", "{said:?}");
    let twin = media(&twin);
    let calls: usize = log.lines().last().unwrap().split(' ').next().unwrap().parse().unwrap();
    eprintln!("second {second}, stale for {lasts}: {calls} calls on the stick");
    let (next, told) = (AtomicUsize::new(1), Mutex::new(BTreeMap::<String, Vec<String>>::new()));
    std::thread::scope(|scope| for _ in 0..6 {
        scope.spawn(|| loop {
            let at = next.fetch_add(1, Ordering::SeqCst);
            if at > calls { break; }
            let (stick, said, log) = run(at);
            let hit = log.lines().next().unwrap_or("none").splitn(2, ' ').nth(1).unwrap_or("none").to_owned();
            let file = hit.rsplit('/').next().unwrap_or("").to_owned();
            let mut wrong = Vec::new();
            if said[1] == "ok" {
                if media(&stick) != twin { wrong.push("done, and other files on the stick".to_owned()); }
                if !said[2].starts_with("verified true, skipped [], failed []") { wrong.push(said[2].clone()); }
            }
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sync(&stick, &tracks, &mut |_| {}))) {
                Ok(Ok(report)) if report.verified && report.skipped.is_empty() && report.failed.is_empty() => {
                    if media(&stick) != twin { wrong.push("the next sync leaves other files".to_owned()); }
                    match rbl_export::verify(&stick) { Ok(check) if check.is_ok() => {} other => wrong.push(format!("the next sync leaves {other:?}")) }
                }
                Ok(other) => wrong.push(format!("the next sync: {:?}", other.map(|r| (r.verified, r.skipped, r.failed)).map_err(|e| e.to_string()))),
                Err(_) => wrong.push("the next sync panics".to_owned()),
            }
            let names = said[1] == "ok" || !file.is_empty() && said[2].contains(&file);
            let class = format!("{}{}{}", said[1], if names { "" } else { ", without the file's name" }, if wrong.is_empty() { String::new() } else { format!(", WRONG {}", wrong.join("; ")) });
            told.lock().unwrap().entry(class).or_default().push(format!("{at} [{}] {hit} => {}", said[0], if said[1] == "ok" { "" } else { &said[2] }));
            std::fs::remove_dir_all(stick.parent().unwrap()).unwrap();
        });
    });
    for (class, cases) in told.lock().unwrap().iter() {
        eprintln!("== {} times: {class}", cases.len());
        for case in cases { eprintln!("   {}", case.replace(&*root.to_string_lossy(), "")); }
    }
}

#[test]
fn a_first_sync() { if std::env::var_os("STALE_ROOT").is_none() { probe(false, 1); } }

#[test]
fn a_first_sync_on_a_file_that_stays_stale_for_four_calls() { if std::env::var_os("STALE_ROOT").is_none() { probe(false, 4); } }

#[test]
fn a_second_sync() { if std::env::var_os("STALE_ROOT").is_none() { probe(true, 1); } }
