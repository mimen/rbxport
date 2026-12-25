//! A stick that this version was pulled on, that the released version then had, and that comes back. Three runs, on one
//! computer: `the_new_version_is_pulled`, `the_released_version_has_them`, `the_new_version_gets_them_back`.
#![cfg(unix)]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_anlz::cues::ExportCue;
use rbl_export::{export_with_options, ExportOptions, ExportReport, ExportRoot, Manifest, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const PLACE: &str = "/tmp/rbx-way-back-real-2";
const JOURNAL: &str = ".rbxport-publication";
const RECORD: &str = "PIONEER/rbxport/manifest.json";

/// Four songs, made once: every run has to find the same files with the same times.
fn library() -> Vec<SourceTrack> {
    (0..4_u8).map(|number| {
        let home = Path::new(PLACE).join("home");
        let song = home.join(format!("song {number}.mp3"));
        let analysis = home.join(format!("analysis {number}/ANLZ0000.DAT"));
        if !song.exists() {
            std::fs::create_dir_all(analysis.parent().unwrap()).unwrap();
            std::fs::write(&song, vec![number + 1; 5_000 + usize::from(number)]).unwrap();
            for kind in ["DAT", "EXT"] { std::fs::write(analysis.with_extension(kind), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish()).unwrap(); }
        }
        SourceTrack {
            id: u64::from(number) + 1, source_path: song, analysis_source: Some(analysis), title: format!("Song {number}"),
            artist: format!("Artist {number}"), album: "Album".into(), bpm_x100: 12_400, duration_sec: 300, cues: Some(cue(15_000)), ..Default::default()
        }
    }).collect()
}

fn cue(time_ms: u32) -> Vec<ExportCue> { vec![ExportCue { kind: 1, time_ms, ..Default::default() }] }

fn before() -> Vec<SourceTrack> { let mut all = library(); all.truncate(3); all }

/// Another cue in the first song, another title for the second, the third gone, and a new one.
fn after() -> Vec<SourceTrack> {
    let mut all = library();
    all.remove(2);
    all[0].cues = Some(cue(20_000));
    all[1].title = "Another name".into();
    all
}

/// `after`, and then an edit of another song than the one with the changed cue.
fn later() -> Vec<SourceTrack> { let mut all = after(); all[1].cues = Some(cue(33_000)); all }

fn sync(stick: &Path, tracks: &[SourceTrack], mut at: impl FnMut(&str)) -> rbl_export::Result<ExportReport> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    let mut last = "";
    export_with_options(stick, tracks, &[list], &[], &options, &mut |progress| if progress.stage != last { last = progress.stage; at(progress.stage); })
}

/// With the times of the files.
fn copy_of(from: &Path, to: &Path) { assert!(std::process::Command::new("cp").arg("-Rp").arg(from).arg(to).status().unwrap().success()); }

fn move_to(from: &Path, to: &Path) { std::fs::create_dir_all(to.parent().unwrap()).unwrap(); std::fs::rename(from, to).unwrap(); }

/// Every file but the libraries, the record and what recovery keeps aside, by its name.
fn files(stick: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, folder: &Path, found: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(folder).unwrap().flatten() {
            let (path, name) = (entry.path(), entry.path().strip_prefix(root).unwrap().to_string_lossy().into_owned());
            if path.is_dir() { walk(root, &path, found); } else if name.starts_with("Contents/") || name.starts_with("PIONEER/USBANLZ/") { found.insert(name, std::fs::read(&path).unwrap()); }
        }
    }
    let mut found = BTreeMap::new();
    walk(stick, stick, &mut found);
    found
}

/// What is not as in `want`.
fn differs(stick: &Path, want: &BTreeMap<String, Vec<u8>>) -> String {
    let have = files(stick);
    let mut found: Vec<String> = want.iter().filter(|(name, bytes)| have.get(*name) != Some(bytes)).map(|(name, _)| format!("{name} {}", if have.contains_key(name) { "is another" } else { "is gone" })).collect();
    found.extend(have.keys().filter(|name| !want.contains_key(*name)).map(|name| format!("{name} is too many")));
    match rbl_export::verify(stick) { Ok(check) if check.is_ok() => {}, Ok(_) => found.push("does not verify".into()), Err(error) => found.push(format!("verify: {error}")) }
    // The title that only the last sync gave. The other library is encrypted, and `verify` reads it.
    if !std::fs::read(stick.join("PIONEER/rekordbox/export.pdb")).unwrap_or_default().windows(12).any(|part| part == b"Another name") { found.push("export.pdb is not the new one".into()); }
    if !Manifest::load(stick).is_some_and(|record| record.generation.is_some() && record.tracks.len() == 3) { found.push("the record is not whole".into()); }
    if found.is_empty() { "all right".into() } else { found.join(", ") }
}

/// Up to `tries` syncs until one goes through, and what each said.
fn tried(stick: &Path, tracks: &[SourceTrack], tries: usize) -> String {
    let mut said = Vec::new();
    for _ in 0..tries {
        match sync(stick, tracks, |_| {}) {
            Ok(report) => { said.push(if report.up_to_date { "up to date".into() } else { format!("syncs ({} of {} songs reused, {} cue files)", report.reused, report.tracks, report.analysis_files) }); break; }
            Err(error) => said.push(format!("refuses: {error}")),
        }
    }
    said.dedup();
    said.join(" THEN ")
}

fn cases() -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = std::fs::read_dir(Path::new(PLACE).join("cases")).unwrap().flatten().map(|entry| entry.path()).collect();
    all.sort();
    all
}

#[test]
#[ignore = "one of three runs, on two versions"]
fn the_new_version_is_pulled() {
    let place = Path::new(PLACE);
    std::fs::create_dir(place).expect("the folder of the last run is still there");
    let (stick, seen) = (place.join("whole"), place.join("seen"));
    std::fs::create_dir(&stick).unwrap();
    std::fs::create_dir(place.join("cases")).unwrap();
    sync(&stick, &before(), |_| {}).unwrap();
    copy_of(&stick, &place.join("old"));
    // So that a file of the next sync has another time, also on a stick that counts in steps of two seconds.
    std::thread::sleep(std::time::Duration::from_secs(3));
    sync(&stick, &after(), |stage| if stage == "finalizing" && !seen.exists() { copy_of(&stick, &seen); }).unwrap();

    let steps: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(seen.join(JOURNAL).join("publication.json")).unwrap()).unwrap();
    let of = |step: &serde_json::Value| (step["path"].as_str().unwrap().to_owned(), step["present"].as_bool().unwrap(), step["had_target"].as_bool() == Some(true));
    // The stick after `done` steps. Of the files that are replaced, all but the record have their copy aside from the start.
    let pulled = |name: &str, done: usize, lost: bool| {
        let stick = place.join("cases").join(name).join("stick");
        std::fs::create_dir_all(stick.parent().unwrap()).unwrap();
        copy_of(&seen, &stick);
        let journal = stick.join(JOURNAL);
        for (path, present, had) in steps[done..].iter().rev().map(of) {
            let (target, previous) = (stick.join(&path), journal.join(".previous").join(&path));
            if present { move_to(&target, &journal.join(&path)); }
            if present && had && path != RECORD { copy_of(&previous, &target); } else if had { move_to(&previous, &target); }
        }
        if lost { std::fs::remove_file(journal.join(of(&steps[done]).0)).unwrap(); }
        // The old record is set aside, with a barrier after it, before the new one takes its name.
        if lost && of(&steps[done]).0 == RECORD { move_to(&stick.join(RECORD), &journal.join(".previous").join(RECORD)); }
        stick
    };
    for (at, (path, present, had)) in steps.iter().map(of).enumerate() {
        let name = format!("{at:02} {} {}", if !present { "takes away" } else if had { "replaces" } else { "brings" }, path.replace('/', ":"));
        pulled(&name, at, false);
        if present { pulled(&format!("{name}, lost"), at, true); }
        if path == RECORD {
            let stick = pulled(&format!("{name}, the old one set aside"), at, false);
            move_to(&stick.join(RECORD), &stick.join(JOURNAL).join(".previous").join(RECORD));
        }
    }
    // The finished record takes its name: it is there, or there and empty.
    for empty in [false, true] {
        let stick = pulled(&format!("{:02} the finished record{}", steps.len(), if empty { ", empty" } else { "" }), steps.len(), false);
        let finished = place.join("whole").join(RECORD);
        std::fs::create_dir_all(stick.join(JOURNAL).join(".sealed").join(RECORD).parent().unwrap()).unwrap();
        copy_of(&finished, &stick.join(JOURNAL).join(".sealed").join(RECORD));
        if empty { std::fs::write(stick.join(RECORD), b"").unwrap(); } else { copy_of(&finished, &stick.join(RECORD)); }
    }
    eprintln!("REAL {} cases, {} steps", cases().len(), steps.len());
}

#[test]
#[ignore = "one of three runs, on two versions"]
fn the_released_version_has_them() {
    for case in cases() {
        let name = case.file_name().unwrap().to_string_lossy().into_owned();
        // It recovers a stick by itself when a client shows it, and in a sync.
        let (recovered, synced) = (case.join("recovered"), case.join("synced"));
        copy_of(&case.join("stick"), &recovered);
        let mut said: Vec<String> = (0..2).map(|_| rbl_export::recover(&recovered).map_or_else(|error| format!("refuses: {error}"), |()| "recovers".into())).collect();
        said.dedup();
        std::fs::write(case.join("recovered.txt"), said.join(" THEN ")).unwrap();
        copy_of(&case.join("stick"), &synced);
        std::fs::write(case.join("synced.txt"), tried(&synced, &after(), 3)).unwrap();
        eprintln!("REAL old | {name} | alone: {} | in a sync: {}", std::fs::read_to_string(case.join("recovered.txt")).unwrap(), std::fs::read_to_string(case.join("synced.txt")).unwrap());
    }
}

#[test]
#[ignore = "one of three runs, on two versions"]
fn the_new_version_gets_them_back() {
    let place = Path::new(PLACE);
    let whole = files(&place.join("whole"));
    let last = { let stick = place.join("whole, later"); copy_of(&place.join("whole"), &stick); tried(&stick, &later(), 1); files(&stick) };
    // Without the old version: a whole stick with one thing wrong.
    let old_cue = files(&place.join("old")).into_keys().find(|name| name.ends_with(".DAT") && whole.get(name) != std::fs::read(place.join("old").join(name)).ok().as_ref() && whole.contains_key(name)).unwrap();
    let garbage = |stick: &Path| { let file = stick.join(RECORD); let (len, time) = std::fs::metadata(&file).map(|meta| (meta.len(), meta.modified().unwrap())).unwrap(); std::fs::write(&file, vec![0x5a; usize::try_from(len).unwrap()]).unwrap(); std::fs::File::options().write(true).open(&file).unwrap().set_modified(time).unwrap(); };
    for wrong in ["nothing", "an old cue file", "the record is empty", "the record is garbage", "the record is gone", "export.pdb of the sync before"] {
        for (what, tracks, want) in [("nothing else changed", after(), &whole), ("another song edited", later(), &last)] {
            let stick = place.join(format!("{wrong}, {what}"));
            copy_of(&place.join("whole"), &stick);
            match wrong {
                "an old cue file" => { std::fs::remove_file(stick.join(&old_cue)).unwrap(); copy_of(&place.join("old").join(&old_cue), &stick.join(&old_cue)); }
                "the record is empty" => std::fs::write(stick.join(RECORD), b"").unwrap(),
                "the record is garbage" => garbage(&stick),
                "the record is gone" => std::fs::remove_file(stick.join(RECORD)).unwrap(),
                "export.pdb of the sync before" => copy_of(&place.join("old/PIONEER/rekordbox/export.pdb"), &stick.join("PIONEER/rekordbox/export.pdb")),
                _ => {}
            }
            let was = differs(&stick, &whole);
            let first = tried(&stick, &tracks, 3);
            let found = differs(&stick, want);
            eprintln!("REAL whole | before: {was} | {wrong} | {what}: {first} | {found} | and again: {}", tried(&stick, &tracks, 1));
        }
    }
    for case in cases() {
        let name = case.file_name().unwrap().to_string_lossy().into_owned();
        for how in ["recovered", "synced"] {
            let old = std::fs::read_to_string(case.join(format!("{how}.txt"))).unwrap();
            for damaged in [false, true] {
                // The old one had finished with the record under two names, and then deleted one.
                if damaged && !(name.ends_with("the finished record") && how == "recovered") { continue; }
                for (what, tracks, want) in [("nothing else changed", after(), &whole), ("another song edited", later(), &last)] {
                    let stick = case.join(format!("{how}, {what}, {damaged}"));
                    copy_of(&case.join(how), &stick);
                    if damaged { garbage(&stick); }
                    let first = tried(&stick, &tracks, 3);
                    let found = differs(&stick, want);
                    eprintln!("REAL new | {name}{} | the old one {how}: {old} | {what}: {first} | {found} | and again: {}", if damaged { ", then garbage" } else { "" }, tried(&stick, &tracks, 1));
                }
            }
        }
    }
}
