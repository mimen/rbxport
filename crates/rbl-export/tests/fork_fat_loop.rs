//! Try: first syncs to small FAT32 sticks with clusters of 512 bytes, one after the other. Which call is answered with "Stale NFS file handle"?
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_export::{export_with_options, ExportOptions, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// With a time limit. One that hangs ends the whole test, and nothing is tried again.
fn run(program: &str, args: &[&str]) -> (i32, String) {
    let since = std::time::Instant::now();
    let out = Command::new("perl").args(["-e", "alarm 40; exec @ARGV", program]).args(args).stdin(Stdio::null()).output().unwrap();
    if since.elapsed().as_secs() >= 40 {
        println!("HUNG: {program} {args:?}");
        std::process::exit(9);
    }
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

fn number(name: &str, or: usize) -> usize { std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(or) }

fn library(folder: &Path, songs: usize) -> Vec<SourceTrack> {
    (0..songs).map(|i| {
        let home = folder.join(format!("{i:03}"));
        if !home.exists() {
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(home.join("a.mp3"), vec![i as u8; 30_000 + i * 700]).unwrap();
            for name in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] { std::fs::write(home.join(name), vec![i as u8; 4000]).unwrap(); }
        }
        let analysis = |ext: &str| (ext.to_owned(), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish());
        SourceTrack {
            id: i as u64 + 1, source_path: home.join("a.mp3"), title: format!("T {i:03}"), artist: format!("Artist {}", i % 30), album: format!("Album {}", i % 45),
            analysis: vec![analysis("DAT"), analysis("EXT")], artwork: Some(home.join("artwork.jpg")), ..Default::default()
        }
    }).collect()
}

#[test]
fn one() {
    let Some(stick) = std::env::var_os("SEEN_ROOT").map(PathBuf::from) else { return };
    let tracks = library(Path::new(&std::env::var_os("LIBRARY").unwrap()), number("SONGS", 60));
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    let since = std::time::Instant::now();
    let mut stages = Vec::new();
    let done = export_with_options(&stick, &tracks, &[list], &[], &options, &mut |p| if stages.last().is_none_or(|(stage, _)| *stage != p.stage) {
        stages.push((p.stage, since.elapsed().as_millis()));
        // The stick goes away as the check after the switch begins. The image is not attached again.
        if p.stage == "finalizing" && std::env::var_os("PULL").is_some() && !stages.iter().any(|(stage, _)| *stage == "pulled") {
            let pulled = std::time::Instant::now();
            let (code, said) = run("hdiutil", &["detach", "-force", stick.to_str().unwrap()]);
            println!("pulled in {} ms: {code} {}", pulled.elapsed().as_millis(), said.trim());
            std::env::set_var("SEEN_ERRNO", "0");
            stages.push(("pulled", since.elapsed().as_millis()));
        }
    });
    println!("it took {} ms, its folder: {:?}, stages {stages:?}", since.elapsed().as_millis(), std::fs::metadata(&stick).map(|m| m.is_dir()));
    println!("SAID {}", match done { Ok(report) => format!("ok, verified {}, skipped {:?}, failed {:?}", report.verified, report.skipped, report.failed), Err(error) => format!("stopped in {:?}: {error}", stages.last()) });
}

#[test]
fn many() {
    if std::env::var_os("SEEN_ROOT").is_some() { return; }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("seen.c"), include_str!("fork_common/seen.c")).unwrap();
    assert!(Command::new("cc").args(["-dynamiclib", "-O1", "-w", "-o"]).arg(root.join("seen.dylib")).arg(root.join("seen.c")).status().unwrap().success());
    let (rounds, seconds, since) = (number("ROUNDS", 3), number("SECONDS", 500), std::time::Instant::now());
    let mut told = BTreeMap::<String, usize>::new();
    for round in 0..rounds {
        if since.elapsed().as_secs() as usize > seconds { println!("stopped after {round} rounds, out of time"); break; }
        // Under a folder of its own, where the system makes and removes the stick's folder as in /Volumes.
        let (image, at, log) = (root.join("stick.dmg"), root.join("volumes/STALE"), root.join("log"));
        let (code, said) = run("hdiutil", &["create", "-quiet", "-size", &format!("{}m", number("MB", 48)), "-type", "UDIF", "-layout", "MBRSPUD", "-fs", "MS-DOS FAT32", "-fsargs", "-c 1", "-volname", "STALE", image.to_str().unwrap()]);
        assert_eq!(code, 0, "{said}");
        std::fs::create_dir_all(root.join("volumes")).unwrap();
        let (code, said) = run("hdiutil", &["attach", "-quiet", "-nobrowse", "-noverify", "-mountroot", root.join("volumes").to_str().unwrap(), image.to_str().unwrap()]);
        assert!(code == 0 && at.is_dir(), "{code} {said}");
        if round == 0 { println!("{}", run("mount", &[]).1.lines().filter(|l| l.contains("volumes/STALE")).collect::<String>()); }
        let turn = std::time::Instant::now();
        let out = Command::new(std::env::current_exe().unwrap()).args(["--exact", "one", "--nocapture"]).env("DYLD_INSERT_LIBRARIES", root.join("seen.dylib"))
            .env("SEEN_ROOT", &at).env("SEEN_LOG", &log).env("LIBRARY", root.join("library")).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let said = text.lines().find_map(|line| line.split("SAID ").nth(1)).unwrap_or("died").replace(&*at.to_string_lossy(), "");
        let seen = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        *told.entry(format!("{} stale answers: {}", if seen.is_empty() { "no" } else { "with" }, said.split(',').next().unwrap_or(""))).or_default() += 1;
        if round == 0 || std::env::var_os("PULL").is_some() { println!("{}", text.lines().filter(|line| line.starts_with("pulled") || line.starts_with("it took")).collect::<Vec<_>>().join("\n")); }
        if !seen.is_empty() || !said.starts_with("ok, verified true, skipped [], failed []") { println!("round {round}, {} ms: {said}\n{seen}", turn.elapsed().as_millis()); }
        if std::env::var_os("PULL").is_none() { assert_eq!(run("hdiutil", &["detach", "-quiet", "-force", at.to_str().unwrap()]).0, 0, "it stays attached"); }
        std::fs::remove_file(&image).unwrap();
    }
    println!("ALL {told:#?}, {} s", since.elapsed().as_secs());
}
