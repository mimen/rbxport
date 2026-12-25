//! What a sync makes of the room there is. A renamed song keeps its old name,
//! and a changed cue its old file, until the libraries switch, as far as a
//! second copy of them fits. What a finished sync leaves on the stick is the
//! same with room, with some and with none, and it is never refused for a copy.
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use rbl_anlz::cues::ExportCue;
use rbl_export::{export_with_options, plan, verify, ExportOptions, ExportReport, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MB: u64 = 1024 * 1024;
/// Songs that only change their name, of 3 MB, 4 MB and so on.
const RENAMED: u64 = 6;
/// Songs that only get another cue. Their analysis is written anew, 400 KB each.
const CHANGED: u64 = 40;

fn hdiutil(args: &[&str]) -> bool {
    Command::new("hdiutil").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success()
}

struct Stick(PathBuf);

impl Stick {
    /// A new stick with blocks of a size that is common on real ones.
    fn new(folder: &Path, format: &[&str], size: &str) -> Self {
        let (image, at) = (folder.join("stick.sparseimage"), folder.join("mnt"));
        std::fs::create_dir_all(&at).unwrap();
        let mut create = vec!["create", "-quiet", "-size", size, "-type", "SPARSE", "-layout", "MBRSPUD", "-volname", "ROOM"];
        create.extend(format);
        create.extend(["-o", image.to_str().unwrap()]);
        assert!(hdiutil(&create));
        assert!(hdiutil(&["attach", "-quiet", "-nobrowse", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]));
        Self(at)
    }

    /// Fills it with another program's file, until only `free` bytes are left.
    fn leave(&self, free: u64) {
        use std::io::Write as _;
        let mut other = std::fs::File::create(self.0.join("other.bin")).unwrap();
        let block = vec![0x5a_u8; MB as usize];
        loop {
            let over = fs2::available_space(&self.0).unwrap().saturating_sub(free);
            if over == 0 { break; }
            other.write_all(&block[..over.min(MB) as usize]).unwrap();
            other.sync_all().unwrap();
        }
    }
}

impl Drop for Stick {
    fn drop(&mut self) {
        hdiutil(&["detach", "-quiet", "-force", self.0.to_str().unwrap()]);
    }
}

fn library(home: &Path) -> Vec<SourceTrack> {
    (1..=RENAMED + CHANGED).map(|id| {
        let (song, analysis) = (home.join(format!("song {id}.mp3")), home.join(format!("analysis {id}/ANLZ0000.DAT")));
        std::fs::create_dir_all(analysis.parent().unwrap()).unwrap();
        let size = if id <= RENAMED { (id + 2) * MB } else { 5_000 + id };
        std::fs::write(&song, vec![id as u8; size as usize]).unwrap();
        std::fs::write(&analysis, rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish()).unwrap();
        let wave = vec![id as u8; if id <= RENAMED { 1_000 } else { 400_000 }];
        std::fs::write(analysis.with_extension("EXT"), rbl_anlz::AnlzBuilder::new().path("/x.mp3").waveform_scroll(b"PWV5", 2, &wave).finish()).unwrap();
        SourceTrack {
            id, source_path: song, analysis_source: Some(analysis), title: format!("Song {id}"), artist: format!("Artist {id}"), album: "Album".into(),
            bpm_x100: 12_400, duration_sec: 300, cues: Some(vec![ExportCue { kind: 1, time_ms: 15_000, ..Default::default() }]), ..Default::default()
        }
    }).collect()
}

/// Syncs `tracks`, after `free` made of the space the sync asks for what is to be free. Also gives the songs that wait
/// in the stage under their new name, right before the first change, with their size in MB.
fn sync(stick: &Stick, tracks: &[SourceTrack], free: impl Fn(u64) -> Option<u64>) -> (rbl_export::Result<ExportReport>, BTreeSet<u64>) {
    let list = [SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() }];
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), ..Default::default() };
    let asked = plan::preview(&stick.0, tracks, &list, &[], &options).unwrap();
    assert!(!asked.unknown_size);
    if let Some(free) = free(asked.peak_bytes) { stick.leave(free); }
    let (mut twice, mut record) = (BTreeSet::new(), 0);
    let done = export_with_options(&stick.0, tracks, &list, &[], &options, &mut |progress| {
        if progress.stage != "publishing" { return; }
        let staged = || files(&stick.0).into_iter().filter(|(path, _)| path.starts_with(".rbxport-staging-"));
        twice = staged().filter(|(path, _)| path.contains("/Contents/")).map(|(_, bytes)| bytes.len() as u64 / MB).collect();
        record = staged().find(|(path, _)| path.ends_with("/rbxport/manifest.json")).unwrap().1.len();
    });
    if record > 0 && done.is_ok() {
        // Room is left for the finished record by the size of the staged one: see `fork_room::record` in rbl-core.
        let finished = std::fs::metadata(stick.0.join("PIONEER/rbxport/manifest.json")).unwrap().len() as usize;
        assert!(finished <= 2 * record, "the record grew from {record} to {finished} bytes");
    }
    (done, twice)
}

fn files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let (mut found, mut folders) = (BTreeMap::new(), vec![root.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap().flatten().filter(|entry| !common::is_os_metadata(&entry.file_name())) {
            if entry.file_type().unwrap().is_dir() { folders.push(entry.path()); continue; }
            found.insert(entry.path().strip_prefix(root).unwrap().to_str().unwrap().to_owned(), std::fs::read(entry.path()).unwrap());
        }
    }
    found.remove("other.bin");
    found
}

/// A first sync, and one with new names and cues for which `free` says what is free. What that one left, and which songs
/// had both their names on the stick until it switched.
fn stick_after(home: &Path, format: &[&str], free: impl Fn(u64) -> Option<u64>) -> Result<(BTreeMap<String, Vec<u8>>, BTreeSet<u64>), String> {
    let folder = tempfile::tempdir().unwrap();
    let stick = Stick::new(folder.path(), format, "320m");
    let mut tracks = library(home);
    sync(&stick, &tracks, |_| None).0.unwrap();
    for track in &mut tracks {
        if track.id <= RENAMED { track.artist = format!("Also {}", track.id); } else { track.cues.as_mut().unwrap()[0].time_ms = 20_000; }
    }
    let (done, twice) = sync(&stick, &tracks, free);
    assert!(done.map_err(|error| format!("refused, though it can do without copies: {error}"))?.verified);
    assert!(verify(&stick.0).unwrap().is_ok());
    let left = files(&stick.0);
    assert!(sync(&stick, &tracks, |_| None).0.unwrap().up_to_date);
    Ok((left, twice))
}

#[test]
fn a_sync_keeps_what_fits_and_leaves_the_same_whatever_the_room() {
    let mut wrong = Vec::new();
    for format in [&["-fs", "MS-DOS FAT32", "-fsargs", "-F 32 -c 8"], &["-fs", "ExFAT", "-fsargs", "-b 32768"]] {
        let home = tempfile::tempdir().unwrap();
        let (all, twice) = stick_after(home.path(), format, |_| None).unwrap();
        assert_eq!(twice, (3..3 + RENAMED).collect(), "{format:?}: with room every song keeps its old name");
        // Some files hold a time or a number of their own, and differ from sync to sync.
        let differ = |other: &BTreeMap<String, Vec<u8>>| all.keys().chain(other.keys()).filter(|path| all.get(*path) != other.get(*path)).cloned().collect::<BTreeSet<_>>();
        let own = differ(&stick_after(home.path(), format, |_| None).unwrap().0);
        assert!(own.iter().all(|path| path.contains("/rekordbox/") || path.contains("/rbxport/")), "{format:?}: {own:?}");

        // What the sync asks for, and then 64 MB to spare and what the three smallest take, or next to nothing.
        for (room, free) in [("some", (64 + 3 + 4 + 5) * MB), ("no", 256 * 1024)] {
            let (left, twice) = match stick_after(home.path(), format, |asked| Some(asked + free)) {
                Ok(after) => after,
                Err(why) => { wrong.push(format!("{format:?} with {room} room: {why}")); continue; }
            };
            eprintln!("ROOM {format:?} with {room} room: songs of {twice:?} MB kept both names; {} files, {own:?} with a time of their own", left.len());
            // The smallest, so that they are the most.
            let fits = if room == "no" { twice.is_empty() } else { !twice.is_empty() && twice.len() < RENAMED as usize && twice == (3..3 + twice.len() as u64).collect() };
            if !fits { wrong.push(format!("{format:?} with {room} room: songs of {twice:?} MB kept both names")); }
            let other: Vec<_> = differ(&left).difference(&own).cloned().collect();
            if !other.is_empty() { wrong.push(format!("{format:?} with {room} room: {other:?} are not as with room")); }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
