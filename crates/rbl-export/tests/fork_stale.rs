//! A stick that loses track of a file for a moment: one call for it answers
//! "Stale NFS file handle", as a small FAT32 stick on macOS 26 did in the check
//! after the switch.
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use fork_common::{audio, copy_tree, tree};
use rbl_export::{export_with_options, ExportError, ExportOptions, ExportReport, ExportRoot, PublicationError, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SONGS: u32 = 3;

fn library(folder: &Path) -> Vec<SourceTrack> {
    (1..=SONGS).map(|id| {
        let home = folder.join(id.to_string());
        if !home.exists() {
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(home.join("a.wav"), audio(false, id, 1500)).unwrap();
            for name in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] { std::fs::write(home.join(name), format!("cover {id} {name}")).unwrap(); }
        }
        let analysis = |ext: &str| (ext.to_owned(), rbl_anlz::AnlzBuilder::new().path(&format!("/{id}.wav")).finish());
        SourceTrack {
            id: u64::from(id), source_path: home.join("a.wav"), title: format!("Song {id}"), artist: format!("Artist {id}"), sample_rate: 44_100, duration_sec: 1,
            analysis: vec![analysis("DAT"), analysis("EXT")], artwork: Some(home.join("artwork.jpg")), ..Default::default()
        }
    }).collect()
}

fn sync(stick: &Path, tracks: &[SourceTrack], stage: &mut dyn FnMut(&'static str)) -> rbl_export::Result<ExportReport> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    export_with_options(stick, tracks, &[list], &[], &options, &mut |p| stage(p.stage))
}

/// What the stick has for each song that both of its libraries list, and what else it has: its cover by what is in
/// it, since the number a cover gets depends on what the stick held before.
fn holds(stick: &Path) -> Result<BTreeMap<u32, [Vec<u8>; 4]>, String> {
    let check = rbl_export::verify(stick).map_err(|e| e.to_string())?;
    if !check.is_ok() { return Err(format!("{check:?}")); }
    let snapshot = rbl_export::snapshot::Snapshot::read(stick).map_err(|e| e.to_string())?;
    let read = |path: &str| std::fs::read(stick.join(path.trim_start_matches('/'))).map_err(|e| format!("{path}: {e}"));
    let (legacy, one) = (snapshot.legacy.ok_or("no export.pdb")?, snapshot.one.ok_or("no exportLibrary.db")?);
    if legacy != one { return Err("the two libraries differ".into()); }
    let mut songs = BTreeMap::new();
    for track in &rbl_export::Manifest::load(stick).ok_or("no record")?.tracks {
        let row = one.tracks.iter().find(|row| row.id == track.export_id).ok_or("a song that the library does not list")?;
        if row.path != track.audio { return Err(format!("{} in the library, {} in the record", row.path, track.audio)); }
        let anlz = |ext: &str| read(&format!("{}/ANLZ0000.{ext}", track.anlz_dir));
        songs.insert(u32::try_from(track.library_id).unwrap(), [read(&row.path)?, anlz("DAT")?, anlz("EXT")?, read(&track.artwork)?]);
    }
    Ok(songs)
}

fn given(name: &str) -> PathBuf { PathBuf::from(std::env::var_os(name).unwrap()) }

/// The sync of the process that the calls fail in.
#[test]
fn a_sync_with_a_call_that_fails() {
    if std::env::var_os("FAIL_ROOT").is_none() { return; }
    let (stick, tracks, arm, from) = (given("FAIL_ROOT"), library(&given("LIBRARY")), given("FAIL_ARM"), std::env::var("FAIL_FROM").unwrap());
    if from.is_empty() { std::fs::write(&arm, b"").unwrap(); }
    let done = sync(&stick, &tracks, &mut |stage| if stage == from { std::fs::write(&arm, b"").unwrap(); });
    std::fs::remove_file(&arm).unwrap();
    std::fs::write(given("SAID"), match done {
        Ok(report) => format!("ok\nverified {}, skipped {:?}, failed {:?}", report.verified, report.skipped, report.failed),
        Err(error) => format!("stopped\n{error}"),
    }).unwrap();
}

struct Case {
    /// Which call it was, and for what.
    call: String,
    stopped: bool,
    said: String,
    /// What is wrong with the stick, right after and after another sync.
    now: Option<String>,
    next: Option<String>,
}

/// One first sync for each call it makes on the stick from the stage `from` on, in which that call and the ones after
/// it for the same file fail, `lasts` of them in all.
fn each_call(from: &str, lasts: usize) -> Vec<Case> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let shim = root.join("failing_calls.dylib");
    std::fs::write(root.join("failing_calls.c"), include_str!("fork_common/failing_calls.c")).unwrap();
    assert!(Command::new("cc").args(["-dynamiclib", "-O1", "-w", "-o"]).arg(&shim).arg(root.join("failing_calls.c")).status().unwrap().success());
    let tracks = library(&root.join("library"));
    let run = |at: usize| {
        let here = root.join(at.to_string());
        let stick = here.join("stick");
        std::fs::create_dir_all(&stick).unwrap();
        let out = Command::new(std::env::current_exe().unwrap()).args(["--exact", "a_sync_with_a_call_that_fails"])
            .env("DYLD_INSERT_LIBRARIES", &shim).env("FAIL_ROOT", &stick).env("FAIL_ARM", here.join("arm")).env("FAIL_LOG", here.join("log"))
            .env("FAIL_AT", at.to_string()).env("FAIL_FOR", lasts.to_string()).env("FAIL_FROM", from).env("LIBRARY", root.join("library")).env("SAID", here.join("said")).output().unwrap();
        let said = std::fs::read_to_string(here.join("said")).unwrap_or_else(|_| panic!("call {at}: {}", String::from_utf8_lossy(&out.stdout)));
        (stick, said, std::fs::read_to_string(here.join("log")).unwrap_or_default())
    };
    let (stick, said, log) = run(0);
    assert_eq!(said, "ok\nverified true, skipped [], failed []");
    let right = holds(&stick).unwrap();
    assert_eq!(right.len(), SONGS as usize);
    let calls: usize = log.lines().last().unwrap().split(' ').next().unwrap().parse().unwrap();
    let (turn, cases) = (AtomicUsize::new(1), Mutex::new(BTreeMap::new()));
    std::thread::scope(|scope| for _ in 0..6 {
        scope.spawn(|| loop {
            let at = turn.fetch_add(1, Ordering::SeqCst);
            if at > calls { break; }
            let (stick, said, log) = run(at);
            let wrong = |holds: Result<BTreeMap<u32, [Vec<u8>; 4]>, String>| match holds { Ok(songs) if songs == right => None, Ok(songs) => Some(format!("songs {:?} are right", songs.iter().filter(|(id, song)| right.get(id) == Some(song)).map(|(id, _)| id).collect::<Vec<_>>())), Err(e) => Some(e) };
            let (how, said) = said.split_once('\n').unwrap();
            let stopped = how == "stopped";
            let now = if stopped { None } else { wrong(holds(&stick)) };
            let next = match sync(&stick, &tracks, &mut |_| {}) {
                Ok(report) if report.verified && report.skipped.is_empty() && report.failed.is_empty() => wrong(holds(&stick)),
                Ok(report) => Some(format!("skipped {:?}, failed {:?}", report.skipped, report.failed)),
                Err(e) => Some(e.to_string()),
            };
            let case = Case { call: log.lines().next().unwrap_or("not met").to_owned(), stopped, said: said.replace(&*stick.to_string_lossy(), ""), now, next };
            cases.lock().unwrap().insert(at, case);
            std::fs::remove_dir_all(stick.parent().unwrap()).unwrap();
        });
    });
    cases.into_inner().unwrap().into_values().collect()
}

/// The check reads only, so it can look again. What comes after it writes the record.
#[test]
fn a_file_lost_for_a_moment_in_the_check_after_the_switch_costs_no_sync() {
    let cases = each_call("finalizing", 1);
    // The record is written in there, after a look at the stick's own folder, whose name is empty here.
    let record = cases.iter().position(|case| case.call.contains("/.rbxport-publication")).unwrap();
    let check = 1 + cases[..record].iter().rposition(|case| !case.call.ends_with(' ')).unwrap();
    let stopped: Vec<_> = cases[..check].iter().filter(|case| case.stopped).map(|case| format!("{} => {}", case.call, case.said)).collect();
    eprintln!("{} calls after the switch, {check} of them in the check, {} of those stop the sync", cases.len(), stopped.len());
    assert!(check > 50, "{check}");
    assert!(stopped.is_empty(), "{stopped:#?}");
    let wrong = |case: &&Case| case.now.is_some() || case.next.is_some() || case.stopped && !case.said.contains("lost track of a file while it");
    let wrong: Vec<_> = cases.iter().filter(wrong).map(|case| format!("{} => {}, {:?}, {:?}", case.call, case.said, case.now, case.next)).collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Wherever it happens, the sync stops or finishes without a wrong song, says so, and the next one brings everything.
#[test]
#[ignore = "about 4,000 syncs, ten minutes"]
fn a_file_lost_at_any_call_of_a_first_sync_is_told_and_mended_by_the_next() {
    for lasts in [1, 4] {
        let (mut stopped, mut left_out, mut file, mut step, mut wrong) = (0, 0, 0, 0, Vec::new());
        let cases = each_call("", lasts);
        for case in &cases {
            if case.stopped {
                stopped += 1;
                step += usize::from(case.said.contains("while it"));
                file += usize::from(case.said.contains(".pdb") || case.said.contains(".db") || case.said.contains("Contents/") || case.said.contains("/PIONEER") || case.said.contains("Song "));
                if !case.said.contains("while it") { eprintln!("   no step: {} => {}", case.call, case.said); }
            } else if case.said != "verified true, skipped [], failed []" {
                left_out += 1;
                if !case.said.contains("failed [\"Song ") || !case.now.as_ref().is_some_and(|now| now.starts_with("songs [")) { wrong.push(format!("{} => {}, {:?}", case.call, case.said, case.now)); }
            } else if case.now.is_some() {
                wrong.push(format!("{} => {}, {:?}", case.call, case.said, case.now));
            }
            if let Some(next) = &case.next { wrong.push(format!("{} => {}, and after the next sync {next}", case.call, case.said)); }
        }
        eprintln!("lost for {lasts}: {} calls, {stopped} stop the sync ({step} say the step, {file} the file or the song), {left_out} leave out one song and name it, {} wrong", cases.len(), wrong.len());
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}

/// One of the two libraries says something else than the other: no second look, and the old set is back.
#[test]
fn what_is_really_wrong_after_the_switch_is_wrong_at_once() {
    type Harm = fn(&Path);
    let harms: [(&str, Harm); 2] = [
        ("a title that only one of them has", |rekordbox| {
            let db = rbl_onelibrary::playlists::open_read_write(&rekordbox.join("exportLibrary.db")).unwrap();
            db.execute("UPDATE content SET title = 'Another' WHERE title = 'Song 2'", []).unwrap();
        }),
        ("a library that is no library", |rekordbox| std::fs::write(rekordbox.join("export.pdb"), [7_u8; 9000]).unwrap()),
    ];
    let dir = tempfile::tempdir().unwrap();
    let tracks = library(&dir.path().join("library"));
    let first = dir.path().join("first");
    std::fs::create_dir(&first).unwrap();
    sync(&first, &tracks[..2], &mut |_| {}).unwrap();
    for (what, harm) in harms {
        // To look again takes a second and a half in all. A busy machine may need that long without it, but not each time.
        let at_once = (0..3).any(|turn| {
            let stick = dir.path().join(format!("{turn} {what}"));
            copy_tree(&first, &stick);
            let before = tree(&stick);
            let mut switched = None;
            let said = sync(&stick, &tracks, &mut |stage| match stage {
                // The check before the switch has passed.
                "publishing" => {
                    let stage = std::fs::read_dir(&stick).unwrap().flatten().find(|entry| entry.file_name().to_string_lossy().starts_with(".rbxport-staging-")).unwrap();
                    harm(&stage.path().join("PIONEER/rekordbox"));
                }
                "finalizing" => switched = Some(Instant::now()),
                _ => {}
            });
            let took = switched.expect("it got to the check").elapsed();
            let said = said.unwrap_err();
            assert!(matches!(&said, ExportError::Publication(PublicationError::PreviousLibraryRestored(_))), "{what}: {said}");
            assert!(!said.to_string().contains("lost track"), "{what}: {said}");
            assert!(tree(&stick) == before, "{what}: the old set is back as it was");
            sync(&stick, &tracks, &mut |_| {}).unwrap();
            assert_eq!(holds(&stick).unwrap().len(), SONGS as usize, "{what}: and the next sync brings the new one");
            eprintln!("{what}: {said}, after {took:?}");
            took < Duration::from_millis(1500)
        });
        assert!(at_once, "{what}: it looked again");
    }
}

/// Try: the copy of a song fails, and so does taking the half of it off the stage.
#[test]
fn try_a_copy_that_fails_and_stays() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let shim = root.join("failing_calls.dylib");
    std::fs::write(root.join("failing_calls.c"), include_str!("fork_common/failing_calls.c")).unwrap();
    assert!(Command::new("cc").args(["-dynamiclib", "-O1", "-w", "-o"]).arg(&shim).arg(root.join("failing_calls.c")).status().unwrap().success());
    let tracks = library(&root.join("library"));
    for (error, lasts) in [(34, 1), (34, 2), (34, 3), (34, 4), (22, 4), (5, 4), (70, 4)] {
        let here = root.join(format!("{error}-{lasts}"));
        let stick = here.join("stick");
        std::fs::create_dir_all(&stick).unwrap();
        Command::new(std::env::current_exe().unwrap()).args(["--exact", "a_sync_with_a_call_that_fails"])
            .env("DYLD_INSERT_LIBRARIES", &shim).env("FAIL_ROOT", &stick).env("FAIL_ARM", here.join("arm")).env("FAIL_LOG", here.join("log")).env("FAIL_WITH", error.to_string())
            .env("FAIL_AT", "233").env("FAIL_FOR", lasts.to_string()).env("FAIL_FROM", "").env("LIBRARY", root.join("library")).env("SAID", here.join("said")).output().unwrap();
        let show = |when: &str| {
            let files: Vec<_> = tree(&stick).into_iter().filter(|(name, _)| name.starts_with("Contents")).map(|(name, bytes)| format!("{name} {} bytes{}", bytes.len(), if bytes.iter().all(|byte| *byte == 0) { ", all zero" } else { "" })).collect();
            println!("   {when}: {files:?}\n      holds {:?}", holds(&stick).map(|songs| songs.iter().map(|(id, song)| (*id, song.each_ref().map(Vec::len))).collect::<Vec<_>>()));
        };
        println!("== error {error}, {lasts} times: {:?}\n   calls {:?}", std::fs::read_to_string(here.join("said")), std::fs::read_to_string(here.join("log")).unwrap_or_default().lines().collect::<Vec<_>>());
        show("after it");
        for turn in 1..=2 {
            println!("   sync {turn}: {:?}", sync(&stick, &tracks, &mut |_| {}).map(|r| (r.verified, r.up_to_date, r.tracks_added, r.tracks_updated, r.skipped, r.failed.len(), r.warnings.len())));
            show("then");
        }
    }
}
