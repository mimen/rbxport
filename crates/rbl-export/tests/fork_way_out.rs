//! Only to be tested: what a person can do with a stick whose journal a pull took an image and the previous file from.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

#[allow(dead_code)]
mod fork_common;

use fork_common::{changes, copy_tree, heard, legacy, one_library, pull_back, tree, JOURNAL};
use rbl_export::{ExportOptions, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn export(stick: &Path, tracks: &[SourceTrack], synced: bool) -> Result<(), String> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: synced.then_some(&source), compatibility: Some(rbl_export::CompatibilityFormat::Wav), ..Default::default() };
    match rbl_export::export_with_options(stick, tracks, &[list], &[], &options, &mut |_| {}) {
        Ok(report) if report.verified && report.failed.is_empty() && report.skipped.is_empty() => Ok(()),
        Ok(report) => Err(format!("went through with {report:?}")),
        Err(error) => Err(error.to_string()),
    }
}

/// Every song of each library with the bytes its row names: recording, cover, and what its analysis says.
fn listed(stick: &Path) -> Result<Vec<BTreeMap<String, [String; 3]>>, String> {
    let read = |path: &str| std::fs::read(stick.join(path.trim_start_matches('/')));
    let one = read("PIONEER/rekordbox/exportLibrary.db").map_err(|e| format!("exportLibrary.db: {e}"))?;
    let log = read("PIONEER/rekordbox/exportLibrary.db-wal").ok();
    let old = read("PIONEER/rekordbox/export.pdb").map_err(|e| format!("export.pdb: {e}"))?;
    Ok([legacy(&old)?, one_library(&one, log.as_deref())?.0].into_iter().map(|rows| rows.into_iter().map(|row| {
        let bytes = |path: &str| read(path).map_or_else(|e| format!("{:?}", e.kind()), |bytes| format!("{:016x} {}", bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)), bytes.len()));
        let cues = ["DAT", "EXT"].map(|ext| read(Path::new(&row.analysis).with_extension(ext).to_str().unwrap()).map_or_else(|e| format!("{:?}", e.kind()), |bytes| format!("{:?}", heard(&bytes).map(|(_, beat, cue)| (beat, cue)))));
        (row.title.clone(), [bytes(&row.path), bytes(&row.cover), cues.join(" ")])
    }).collect()).collect())
}

/// What is wrong with a stick after a sync that went through, against the one whose sync was never pulled.
fn wrong(stick: &Path, twin: &Path) -> Vec<String> {
    let mut wrong = Vec::new();
    match rbl_export::verify(stick) { Ok(report) if report.is_ok() => {} other => wrong.push(format!("does not verify: {other:?}")) }
    match (listed(stick), listed(twin)) {
        (Ok(here), Ok(there)) => for (library, (here, there)) in ["export.pdb", "exportLibrary.db"].iter().zip(here.iter().zip(&there)) {
            if here.keys().ne(there.keys()) { wrong.push(format!("{library} lists {:?}", here.keys())); }
            for (title, now) in here { if let Some(want) = there.get(title) { for (what, (now, want)) in ["recording", "cover", "cues"].iter().zip(now.iter().zip(want)) { if now != want { wrong.push(format!("{library}: {title} has another {what}: {now}, not {want}")); } } } }
        },
        (here, _) => wrong.push(format!("does not read: {here:?}")),
    }
    let files = tree(stick);
    for theirs in ["Contents/Other/theirs.wav", "notes.txt"] { if !files.values().any(|bytes| *bytes == std::fs::read(twin.join(theirs)).unwrap()) { wrong.push(format!("{theirs} of another program is gone")); } }
    wrong
}

fn kind(path: &str) -> &'static str {
    if path.contains("/Artwork/") { "cover" } else if path.contains("/USBANLZ/") { "cues" } else if path.starts_with("Contents/") { "song" } else if path.ends_with("manifest.json") { "record" } else if path.ends_with("export.pdb") { "export.pdb" } else if path.ends_with("exportLibrary.db") { "exportLibrary.db" } else { "other" }
}

#[test]
fn the_ways_out_of_a_lost_image() {
    let place = Path::new("/tmp/rbx-way-out");
    let tracks: Vec<SourceTrack> = serde_json::from_slice(&std::fs::read(place.join("after.json")).unwrap()).unwrap();
    let (done, twin) = (place.join("done"), place.join("twin"));
    assert_eq!(wrong(&twin, &twin), Vec::<String>::new());
    let steps = changes(&done);
    let replaced = |path: &str| done.join(JOURNAL).join(".previous").join(path).exists();
    let mut tally = BTreeMap::<String, (usize, String)>::new();
    let mut count = |line: String, example: &str| { let entry = tally.entry(line).or_insert((0, example.to_owned())); entry.0 += 1; };
    for (at, step) in steps.iter().enumerate().filter(|(_, step)| step.present && step.from.is_none()) {
        let states: &[(usize, &str)] = if replaced(&step.path) { &[(at, "old"), (at + 1, "new"), (at + 1, "none"), (steps.len(), "new"), (steps.len(), "old"), (steps.len(), "none")] } else { &[(at, "none"), (steps.len(), "none")] };
        for (pulled, there) in states {
            for tried in [false, true] {
                let state = |name: &str| -> (tempfile::TempDir, PathBuf) {
                    let dir = tempfile::tempdir().unwrap();
                    let stick = dir.path().join(name);
                    copy_tree(&done, &stick);
                    pull_back(&stick, *pulled, false);
                    let (target, image, previous) = (stick.join(&step.path), stick.join(JOURNAL).join(&step.path), stick.join(JOURNAL).join(".previous").join(&step.path));
                    let _ = std::fs::remove_file(image);
                    if *there == "old" && previous.exists() { std::fs::rename(&previous, &target).unwrap(); }
                    let _ = std::fs::remove_file(previous);
                    if *there == "none" { let _ = std::fs::remove_file(target); }
                    if tried { std::fs::write(stick.join(JOURNAL).join(".incomplete"), &step.path).unwrap(); }
                    (dir, stick)
                };
                let name = format!("{} {}, {there} in place{}", if replaced(&step.path) { "replaced" } else { "new" }, kind(&step.path), if tried { ", the old version tried" } else { "" });
                let example = format!("change {pulled} of {}, {}", steps.len(), step.path);
                let short = |result: &Result<(), String>| result.as_ref().map_or_else(|error| error.replace(&step.path, "<file>"), |()| "goes through".into());
                let mut way = |what: &str, by_hand: &dyn Fn(&Path), exports: &[bool]| {
                    let (_dir, stick) = state("stick");
                    by_hand(&stick);
                    let said: Vec<String> = exports.iter().map(|synced| short(&export(&stick, &tracks, *synced))).collect();
                    let end = if said.last().unwrap() == "goes through" { let wrong = wrong(&stick, &twin); if wrong.is_empty() { "SOUND".into() } else { format!("WRONG {}", wrong.join("; ")) } } else { "STUCK".into() };
                    count(format!("{name} | {what} | {end} | {}", said.join(" / ")), &example);
                };
                way("synced three times", &|_| {}, &[true, true, true]);
                way("a fresh export, then a sync", &|_| {}, &[false, true]);
                way("the journal set aside on the stick, two syncs", &|stick| std::fs::rename(stick.join(JOURNAL), stick.join("journal-aside")).unwrap(), &[true, true]);
                way("the journal deleted, one sync", &|stick| std::fs::remove_dir_all(stick.join(JOURNAL)).unwrap(), &[true]);
            }
        }
    }
    for (line, (times, example)) in &tally { eprintln!("WAY {times:4} {line} [{example}]"); }
}
