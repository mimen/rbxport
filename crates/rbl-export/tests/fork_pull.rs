//! Research probe (2026-12-23), never landed: a clone of the image's backing
//! file taken during a sync is a stick pulled at that moment.
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]
use rbl_export::{export_with_options, ExportOptions, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn hdiutil(args: &[&str]) -> bool { Command::new("hdiutil").args(args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap().success() }

/// What a player that knows nothing of rbxport's journal finds.
fn as_a_player_sees_it(mount: &Path, sizes: &BTreeMap<String, u64>) -> String {
    let root = ["PIONEER", ".PIONEER"].iter().map(|r| mount.join(r)).find(|r| r.join("rekordbox/export.pdb").exists());
    let Some(root) = root else { return "NO LIBRARY".into() };
    let Ok(bytes) = std::fs::read(root.join("rekordbox/export.pdb")) else { return "PDB UNREADABLE".into() };
    let Ok(pdb) = rbl_pdb::Pdb::parse(&bytes) else { return "PDB BROKEN".into() };
    let rows = pdb.table(rbl_pdb::PageType::Tracks).map(|t| pdb.track_rows(t)).unwrap_or_default();
    let legacy: BTreeSet<String> = rows.iter().map(|t| t.title.clone()).collect();
    let missing = rows.iter().filter(|t| {
        let want = sizes.get(&t.title).copied().unwrap_or(0);
        std::fs::metadata(mount.join(t.file_path.trim_start_matches('/'))).map(|m| m.len()).unwrap_or(0) != want
    }).count();
    let one = match rbl_onelibrary::ExportLibrary::open_read_only(&root.join("rekordbox/exportLibrary.db")) {
        Err(_) => return format!("ONELIBRARY BROKEN (legacy {} tracks, {missing} without audio)", legacy.len()),
        Ok(db) => {
            let mut q = db.connection().prepare("select title from content").unwrap();
            let names: BTreeSet<String> = q.query_map([], |r| r.get::<_, String>(0)).unwrap().flatten().collect();
            names
        }
    };
    if missing > 0 { return format!("TRACKS WITHOUT AUDIO: {missing} of {}", legacy.len()); }
    if one != legacy { return "THE TWO LIBRARIES DISAGREE".into(); }
    if legacy.contains("T 00") { "complete old".into() } else { "complete new".into() }
}

#[test]
fn every_moment_of_a_pull() {
    for format in ["MS-DOS FAT32", "ExFAT"].into_iter().filter(|f| std::env::var("PROBE_FORMAT").map_or(true, |o| o == *f)) {
        let dir = tempfile::tempdir().unwrap();
        let (image, mount) = (dir.path().join("stick.dmg"), dir.path().join("mnt"));
        std::fs::create_dir_all(&mount).unwrap();
        assert!(hdiutil(&["create", "-quiet", "-size", "200m", "-fs", format, "-volname", "PULL", "-o", image.to_str().unwrap()]));
        assert!(hdiutil(&["attach", "-quiet", "-nobrowse", "-mountpoint", mount.to_str().unwrap(), image.to_str().unwrap()]));
        let source = dir.path().join("src"); std::fs::create_dir_all(&source).unwrap();
        let mut sizes = BTreeMap::new();
        let tracks: Vec<SourceTrack> = (0..36_usize).map(|i| {
            let path = source.join(format!("t{i:02}.mp3"));
            let length = 1_500_000 + i * 1000;
            std::fs::write(&path, vec![i as u8 + 1; length]).unwrap();
            sizes.insert(format!("T {i:02}"), length as u64);
            SourceTrack { id: i as u64 + 1, source_path: path, title: format!("T {i:02}"), artist: "A".into(), album: "B".into(),
                analysis: vec![("DAT".into(), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish()), ("EXT".into(), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish())], ..Default::default() }
        }).collect();
        let run = |range: std::ops::Range<usize>, stage: &mut dyn FnMut(&'static str)| {
            let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..range.len()).collect(), ..Default::default() };
            let sync = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
            let options = ExportOptions { sync: Some(&sync), root: Some(ExportRoot::Standard), ..Default::default() };
            export_with_options(&mount, &tracks[range], &[list], &[], &options, &mut |p| stage(p.stage)).unwrap()
        };
        let mut marks: Vec<(&'static str, Instant)> = Vec::new();
        let clock = Instant::now();
        let mut first: Vec<(&'static str, Instant)> = Vec::new();
        run(0..24, &mut |s| if first.last().is_none_or(|m| m.0 != s) { first.push((s, Instant::now())) });
        let done = Instant::now();
        let mut spent: BTreeMap<&str, f64> = BTreeMap::new();
        for (i, m) in first.iter().enumerate() { *spent.entry(m.0).or_default() += first.get(i + 1).map_or(done, |n| n.1).duration_since(m.1).as_secs_f64(); }
        eprintln!("TIME {format}: first sync of 24 tracks {:.2}s | {spent:.2?}", clock.elapsed().as_secs_f64());
        if std::env::var("PROBE_TIME").is_ok_and(|v| v == "first") { let _ = hdiutil(&["detach", "-quiet", "-force", mount.to_str().unwrap()]); continue; }
        let clock = Instant::now();
        run(0..24, &mut |_| {});
        eprintln!("TIME {format}: nothing changed {:.2}s", clock.elapsed().as_secs_f64());
        {
            let mut one: Vec<SourceTrack> = tracks[0..24].to_vec();
            one[5].cues = Some(vec![rbl_anlz::cues::ExportCue { kind: 1, time_ms: 4321, color_code: 46, comment: "Drop".into(), ..Default::default() }]);
            let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..24).collect(), ..Default::default() };
            let sync = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
            let options = ExportOptions { sync: Some(&sync), root: Some(ExportRoot::Standard), ..Default::default() };
            let clock = Instant::now();
            let report = export_with_options(&mount, &one, &[list], &[], &options, &mut |p| if marks.last().is_none_or(|m| m.0 != p.stage) { marks.push((p.stage, Instant::now())) }).unwrap();
            let end = Instant::now();
            let stages: Vec<String> = marks.iter().enumerate().map(|(i, m)| format!("{} {:.2}", m.0, marks.get(i + 1).map_or(end, |n| n.1).duration_since(m.1).as_secs_f64())).collect();
            eprintln!("TIME {format}: one cue changed {:.2}s, {} audio bytes | {}", clock.elapsed().as_secs_f64(), report.bytes_copied, stages.join(", "));
        }
        if std::env::var_os("PROBE_TIME").is_some() { let _ = hdiutil(&["detach", "-quiet", "-force", mount.to_str().unwrap()]); continue; }
        let (stop, now) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new("start")));
        let taker = { let (stop, now, image, dir) = (Arc::clone(&stop), Arc::clone(&now), image.clone(), dir.path().to_path_buf());
            std::thread::spawn(move || { let mut out: Vec<(PathBuf, &'static str)> = Vec::new();
                while !stop.load(Ordering::Relaxed) { let to = dir.join(format!("snap{:04}.dmg", out.len())); let stage = *now.lock().unwrap(); std::fs::copy(&image, &to).unwrap(); out.push((to, stage)); std::thread::sleep(Duration::from_millis(3)); }
                out }) };
        let clock = Instant::now();
        let report = run(12..36, &mut |s| *now.lock().unwrap() = s);
        std::thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::Relaxed);
        let snaps = taker.join().unwrap();
        eprintln!("PULL {format}: sync took {:.2}s ({:?} removed), {} pull moments captured", clock.elapsed().as_secs_f64(), report.removed, snaps.len());
        // All of the publishing window, an even sample of the rest.
        let late: Vec<_> = snaps.iter().filter(|(_, s)| !matches!(*s, "start" | "copying" | "preparing" | "planning" | "checking")).cloned().collect();
        let early: Vec<_> = snaps.iter().filter(|(_, s)| matches!(*s, "start" | "copying" | "preparing" | "planning" | "checking")).cloned().collect();
        let pick = |v: &[(PathBuf, &'static str)], n: usize| -> Vec<(PathBuf, &'static str)> { if v.is_empty() { return vec![] } (0..n.min(v.len())).map(|k| v[k * v.len() / n.min(v.len())].clone()).collect() };
        let chosen: Vec<_> = pick(&early, 6).into_iter().chain(pick(&late, std::env::var("PULLS").ok().and_then(|n| n.parse().ok()).unwrap_or(24))).collect();
        let work = Arc::new(Mutex::new(chosen.into_iter().enumerate().collect::<Vec<_>>()));
        let tally: Arc<Mutex<BTreeMap<(String, String), usize>>> = Arc::default();
        std::thread::scope(|scope| for _ in 0..6 { let (work, tally, sizes, dir) = (Arc::clone(&work), Arc::clone(&tally), &sizes, dir.path()); scope.spawn(move || loop {
            let Some((k, (snap, _stage))) = work.lock().unwrap().pop() else { return };
            let at = dir.join(format!("m{k}")); std::fs::create_dir_all(&at).unwrap();
            if !hdiutil(&["attach", "-quiet", "-nobrowse", "-mountpoint", at.to_str().unwrap(), snap.to_str().unwrap()]) { *tally.lock().unwrap().entry(("WOULD NOT MOUNT".into(), "-".into())).or_default() += 1; continue; }
            let raw = as_a_player_sees_it(&at, sizes);
            let healed = match rbl_export::verify(&at) { Ok(r) if r.is_ok() => as_a_player_sees_it(&at, sizes), Ok(r) => format!("VERIFY FAILED {:?}", r.errors.first()), Err(e) => format!("RECOVERY ERROR {e}") };
            let _ = hdiutil(&["detach", "-quiet", "-force", at.to_str().unwrap()]);
            *tally.lock().unwrap().entry((raw, healed)).or_default() += 1;
        }); });
        for ((raw, healed), n) in tally.lock().unwrap().iter() { eprintln!("PULL {format}: {n:3} x straight into a player: {raw:45} after rbxport repairs it: {healed}"); }
        let _ = hdiutil(&["detach", "-quiet", "-force", mount.to_str().unwrap()]);
    }
}
