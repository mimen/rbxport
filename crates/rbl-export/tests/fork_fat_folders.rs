//! On FAT32 each new folder is made in the library first and costs several flushes (`rbl_core`'s `fork_keep/beside.rs`). So a
//! sync makes them all in one go, no more of them than it needs, and hears a cancel in between.
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use rbl_export::{export_cancellable, ExportError, ExportOptions, ExportReport, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// With a time limit. A disk tool that hangs ends the whole test, and is not asked again.
fn hdiutil(args: &[&str]) {
    let out = Command::new("perl").args(["-e", "alarm 60; exec @ARGV", "hdiutil"]).args(args).stdin(Stdio::null()).output().unwrap();
    if out.status.code().is_none() { println!("HUNG: hdiutil {args:?}"); std::process::exit(9); }
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// A FAT32 stick, one at a time.
struct Stick { at: PathBuf, dir: tempfile::TempDir, _one: MutexGuard<'static, ()> }
impl Stick {
    fn new() -> Self {
        static ONE: Mutex<()> = Mutex::new(());
        let one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let (image, at) = (dir.path().join("stick.dmg"), dir.path().join("mnt"));
        std::fs::create_dir_all(&at).unwrap();
        hdiutil(&["create", "-quiet", "-size", "80m", "-type", "UDIF", "-layout", "MBRSPUD", "-fs", "MS-DOS FAT32", "-fsargs", "-c 1", "-volname", "FOLDERS", image.to_str().unwrap()]);
        hdiutil(&["attach", "-quiet", "-nobrowse", "-noverify", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]);
        Self { at, dir, _one: one }
    }

    /// The highest folders in the stage that the library does not have. Those of the journal have a dot.
    fn brought(&self) -> BTreeSet<PathBuf> {
        let folders = |of: &Path| std::fs::read_dir(of).into_iter().flatten().flatten().map(|entry| entry.path()).filter(|path| path.is_dir()).collect::<Vec<_>>();
        let mut found = BTreeSet::new();
        for stage in folders(&self.at).into_iter().filter(|folder| folder.file_name().unwrap().to_string_lossy().starts_with(".rbxport-staging-")) {
            let mut left: Vec<_> = folders(&stage).into_iter().filter(|folder| !folder.file_name().unwrap().to_string_lossy().starts_with('.')).collect();
            while let Some(folder) = left.pop() {
                let path = folder.strip_prefix(&stage).unwrap();
                if self.at.join(path).is_dir() { left.extend(folders(&folder)); } else { found.insert(path.to_owned()); }
            }
        }
        found
    }
}
impl Drop for Stick {
    fn drop(&mut self) { hdiutil(&["detach", "-quiet", "-force", self.at.to_str().unwrap()]); }
}

/// A song as the app hands it over: its analysis is a file that the exporter reads later.
fn song(folder: &Path, i: u32) -> SourceTrack {
    let home = folder.join(i.to_string());
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("a.wav"), fork_common::audio(false, i, 1500)).unwrap();
    for (ext, bytes) in fork_common::analysis(100 + i) { std::fs::write(home.join(format!("ANLZ0000.{ext}")), bytes).unwrap(); }
    SourceTrack { id: u64::from(i), source_path: home.join("a.wav"), title: format!("Song {i}"), artist: format!("Artist {i}"), sample_rate: 44_100, duration_sec: 1, analysis_source: Some(home.join("ANLZ0000.DAT")), ..Default::default() }
}

fn sync(stick: &Stick, tracks: &[SourceTrack], xdj_r1_support: bool, stage: &mut dyn FnMut(&'static str), cancelled: &dyn Fn() -> bool) -> rbl_export::Result<ExportReport> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), xdj_r1_support, ..Default::default() };
    export_cancellable(&stick.at, tracks, &[list], &[], &options, &mut |progress| stage(progress.stage), cancelled)
}

#[test]
fn the_folders_for_new_cues_are_all_there_before_the_first_song() {
    let stick = Stick::new();
    let tracks: Vec<_> = (1..=10).map(|i| song(&stick.dir.path().join("library"), i)).collect();
    assert!(sync(&stick, &tracks[..2], false, &mut |_| {}, &|| false).unwrap().verified);
    let cues = || stick.brought().into_iter().filter(|path| path.starts_with("PIONEER/USBANLZ")).collect::<BTreeSet<_>>();
    let (mut first, all) = (None, RefCell::new(BTreeSet::new()));
    let report = sync(&stick, &tracks, false, &mut |stage| if stage == "checking" && first.is_none() { first = Some(cues()); }, &|| { all.borrow_mut().extend(cues()); false }).unwrap();
    assert!(report.verified && report.tracks_added == 8, "{report:?}");
    let all = all.into_inner();
    assert!(all.len() > 4, "{all:?}");
    assert_eq!(first, Some(all));
}

/// The XDJ-R1 gets nothing for a song it can't play, so it needs no folder for that either.
#[test]
fn a_song_that_the_xdj_r1_cannot_play_gets_no_folder_with_every_sync() {
    let stick = Stick::new();
    let library = stick.dir.path().join("library");
    let mut tracks: Vec<_> = (1..=4).map(|i| song(&library, i)).collect();
    // Without cues of its own the library has no folder for it.
    let flac = tracks[3].source_path.with_extension("flac");
    std::fs::rename(&tracks[3].source_path, &flac).unwrap();
    (tracks[3].source_path, tracks[3].analysis_source) = (flac, None);
    let report = sync(&stick, &tracks, true, &mut |_| {}, &|| false).unwrap();
    assert!(report.verified && report.warnings.iter().any(|warning| warning.reason == "r1-format-excluded"), "{report:?}");
    let [(_, cues), _] = fork_common::analysis(777);
    std::fs::write(tracks[0].analysis_source.as_ref().unwrap(), cues).unwrap();
    let brought = RefCell::new(BTreeSet::new());
    let report = sync(&stick, &tracks, true, &mut |_| {}, &|| { brought.borrow_mut().extend(stick.brought()); false }).unwrap();
    assert!(report.verified && !report.up_to_date, "{report:?}");
    assert_eq!(brought.into_inner(), BTreeSet::new());
}

#[test]
fn a_cancel_is_heard_between_two_folders() {
    let stick = Stick::new();
    let tracks: Vec<_> = (1..=10).map(|i| song(&stick.dir.path().join("library"), i)).collect();
    assert!(sync(&stick, &tracks[..2], false, &mut |_| {}, &|| false).unwrap().verified);
    let folders = || {
        let (mut found, mut left) = (BTreeSet::new(), vec![stick.at.clone()]);
        while let Some(folder) = left.pop() {
            for entry in std::fs::read_dir(folder).unwrap().flatten().filter(|entry| entry.path().is_dir()) { left.push(entry.path()); found.insert(entry.path()); }
        }
        found
    };
    let (before, files) = (folders(), fork_common::tree(&stick.at));
    let made = RefCell::new(None);
    let said = sync(&stick, &tracks, false, &mut |_| {}, &|| {
        let songs = stick.brought().iter().filter(|path| path.starts_with("Contents")).count();
        if songs > 0 { made.borrow_mut().get_or_insert(songs); }
        made.borrow().is_some()
    });
    assert!(matches!(said, Err(ExportError::Cancelled)), "{said:?}");
    assert_eq!(made.into_inner(), Some(1), "of 8 new folders for songs");
    assert_eq!(folders(), before);
    assert!(fork_common::tree(&stick.at) == files);
    assert!(sync(&stick, &tracks, false, &mut |_| {}, &|| false).unwrap().verified);
}
