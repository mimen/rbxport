//! A stick pulled at any moment of a sync still plays, with no repair, and
//! the next sync finishes the job.
//!
//! The stick is a disk image. A clone of its backing file taken during the
//! sync is the stick pulled at that moment. `PULLS` sets how many moments of
//! the switch-over are read per format (24), and `KEEP_BROKEN` names a folder
//! for a copy of each stick that was not right, as it was when it was pulled.
#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_export::{export_with_options, ExportOptions, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

fn hdiutil(args: &[&str]) -> bool {
    Command::new("hdiutil").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success()
}

struct Mounted(PathBuf);
impl Mounted {
    fn new(image: &Path, at: PathBuf) -> Option<Self> {
        std::fs::create_dir_all(&at).unwrap();
        hdiutil(&["attach", "-quiet", "-nobrowse", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]).then_some(Self(at))
    }
}
impl Drop for Mounted {
    fn drop(&mut self) {
        hdiutil(&["detach", "-quiet", "-force", self.0.to_str().unwrap()]);
    }
}

/// Title, path, size and analysis of every song a library lists.
type Songs = Vec<(String, String, u64, String)>;

fn legacy(root: &Path) -> Result<Songs, String> {
    let bytes = std::fs::read(root.join("rekordbox/export.pdb")).map_err(|e| format!("export.pdb: {e}"))?;
    let pdb = rbl_pdb::Pdb::parse(&bytes).map_err(|e| format!("export.pdb: {e}"))?;
    let rows = pdb.table(rbl_pdb::PageType::Tracks).map(|table| pdb.track_rows(table)).unwrap_or_default();
    Ok(rows.into_iter().map(|t| (t.title, t.file_path, u64::from(t.file_size), t.analyze_path)).collect())
}

fn one_library(root: &Path) -> Result<Songs, String> {
    let read = || -> Result<Songs, Box<dyn std::error::Error>> {
        let db = rbl_onelibrary::ExportLibrary::open_read_only(&root.join("rekordbox/exportLibrary.db"))?;
        let mut rows = db.connection().prepare("select title, path, fileSize, analysisDataFilePath from content")?;
        let songs = rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0), r.get(3)?)))?.collect::<Result<_, _>>()?;
        Ok(songs)
    };
    read().map_err(|e| format!("exportLibrary.db: {e}"))
}

/// What a player finds that knows nothing of rbxport: for each library which
/// generation it is, or what is wrong. A song is right when its file has the
/// size the library gives, which differs for every recording here, and its
/// analysis was made for that very path.
fn as_a_player(stick: &Path, generations: &[BTreeSet<String>; 2]) -> Result<[&'static str; 2], String> {
    let root = stick.join("PIONEER");
    let judge = |songs: Songs| {
        for (title, path, size, analysis) in &songs {
            let found = std::fs::metadata(stick.join(path.trim_start_matches('/'))).map(|meta| meta.len()).map_err(|_| format!("{title} has no file"))?;
            if found != *size {
                return Err(format!("{title} is another recording"));
            }
            let analysis = std::fs::read(stick.join(analysis.trim_start_matches('/'))).map_err(|_| format!("{title} has no analysis"))?;
            let made_for: Vec<u8> = path.encode_utf16().flat_map(u16::to_be_bytes).collect();
            if !analysis.windows(made_for.len()).any(|at| at == made_for) {
                return Err(format!("{title} has another song's analysis"));
            }
        }
        let titles: BTreeSet<String> = songs.into_iter().map(|song| song.0).collect();
        match generations.iter().position(|generation| *generation == titles) {
            Some(0) => Ok("old"),
            Some(_) => Ok("new"),
            None => Err(format!("a library lists {} songs of neither sync", titles.len())),
        }
    };
    Ok([judge(legacy(&root)?)?, judge(one_library(&root)?)?])
}

fn song(folder: &Path, i: usize, length: usize) -> SourceTrack {
    let source_path = folder.join(format!("t{i:02}.mp3"));
    std::fs::write(&source_path, vec![u8::try_from(length % 251).unwrap(); length]).unwrap();
    let analysis = |ext: &str| (ext.to_owned(), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish());
    SourceTrack { id: i as u64 + 1, source_path, title: format!("T {i:02}"), artist: "A".into(), album: "B".into(), analysis: vec![analysis("DAT"), analysis("EXT")], ..Default::default() }
}

fn sync(stick: &Path, tracks: &[SourceTrack], stage: &mut dyn FnMut(&'static str)) {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    // Songs a second sync leaves alone until it switches over. macOS 15 was seen giving them a new time.
    let look = || ["t00", "t20"].map(|song| std::fs::metadata(stick.join(format!("Contents/A/B/{song}.mp3"))).and_then(|meta| meta.modified()).ok());
    let (clock, mut last, mut moved) = (std::time::Instant::now(), look(), Vec::new());
    let result = export_with_options(stick, tracks, &[list], &[], &options, &mut |p| {
        stage(p.stage);
        let now = look();
        if now != last {
            moved.push(format!("{:.2}s {} {}/{} {}: {last:?} to {now:?}", clock.elapsed().as_secs_f64(), p.stage, p.done, p.total, p.title));
            last = now;
        }
    });
    if let Err(error) = result {
        panic!("{error}. Songs whose time changed, and when: {moved:#?}, at the end {:?}", look());
    }
}

/// Waits until the files' times hold still. The FAT32 driver of macOS 15 goes
/// on writing folder entries for some ten seconds after a sync, and gives
/// each file a later time; a sync begun meanwhile sees "Exported media
/// changed" and asks to retry. macOS 26 and exFAT do not do it.
fn settle(stick: &Path) {
    let look = || {
        let (mut times, mut folders) = (BTreeMap::new(), vec![stick.join("Contents"), stick.join("PIONEER")]);
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap().flatten() {
                let meta = entry.metadata().unwrap();
                if meta.is_dir() { folders.push(entry.path()) } else { times.insert(entry.path(), meta.modified().unwrap()); }
            }
        }
        times
    };
    let (mut last, mut still) = (look(), 0);
    for _ in 0..80 {
        std::thread::sleep(Duration::from_millis(500));
        let now = look();
        still = if now == last { still + 1 } else { 0 };
        last = now;
        if still == 8 {
            return;
        }
    }
    panic!("the stick's times never held still");
}

/// `count` of `all`, evenly spread.
fn spread<T: Clone>(all: &[T], count: usize) -> Vec<T> {
    let count = count.min(all.len());
    (0..count).map(|k| all[k * all.len() / count].clone()).collect()
}

#[test]
fn a_stick_pulled_at_any_moment_still_plays() {
    let pulls = std::env::var("PULLS").ok().and_then(|n| n.parse().ok()).unwrap_or(24);
    for format in ["MS-DOS FAT32", "ExFAT"] {
        let dir = tempfile::tempdir().unwrap();
        // Laid out like a real stick, whose blocks are 32 KB. `hdiutil` gives a small FAT32 image blocks of 512 bytes, and
        // a folder then outgrows its block every few songs; macOS 15 can leave one that is growing unreadable.
        let image = dir.path().join("stick.sparseimage");
        let mut create = vec!["create", "-quiet", "-size", "4g", "-type", "SPARSE", "-layout", "MBRSPUD", "-fs", format, "-volname", "PULL"];
        if format == "MS-DOS FAT32" {
            create.extend(["-fsargs", "-F 32 -c 64"]);
        }
        create.extend(["-o", image.to_str().unwrap()]);
        assert!(hdiutil(&create));
        let stick = Mounted::new(&image, dir.path().join("mnt")).unwrap();
        let source = dir.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        let mut tracks: Vec<SourceTrack> = (0..36).map(|i| song(&source, i, 1_500_000 + i * 1000)).collect();
        let titles = |tracks: &[SourceTrack]| tracks.iter().map(|t| t.title.clone()).collect::<BTreeSet<_>>();
        let generations = [titles(&tracks[..24]), titles(&tracks[12..])];
        sync(&stick.0, &tracks[..24], &mut |_| {});
        assert_eq!(as_a_player(&stick.0, &generations), Ok(["old", "old"]), "{format}");

        settle(&stick.0);

        // Twelve songs leave and twelve arrive. Of those that stay, one
        // moves to another artist's folder and one is another recording now.
        tracks[14].artist = "Someone else".into();
        tracks[16] = song(&source, 16, 1_700_500);
        let (stop, now) = (AtomicBool::new(false), Mutex::new("start"));
        let moments: Vec<(PathBuf, &str)> = std::thread::scope(|scope| {
            let taker = scope.spawn(|| {
                let mut taken = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let (to, stage) = (dir.path().join(format!("moment{:05}.sparseimage", taken.len())), *now.lock().unwrap());
                    std::fs::copy(&image, &to).unwrap();
                    taken.push((to, stage));
                    std::thread::sleep(Duration::from_millis(3));
                }
                taken
            });
            let written = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sync(&stick.0, &tracks[12..], &mut |stage| *now.lock().unwrap() = stage)));
            std::thread::sleep(Duration::from_millis(300));
            stop.store(true, Ordering::Relaxed);
            let taken = taker.join().unwrap();
            written.unwrap();
            taken
        });
        assert_eq!(as_a_player(&stick.0, &generations), Ok(["new", "new"]), "{format}");
        let (early, late): (Vec<_>, Vec<_>) = moments.into_iter().partition(|(_, stage)| matches!(*stage, "start" | "preparing" | "planning" | "checking" | "copying"));
        let work = Mutex::new(spread(&early, 6).into_iter().chain(spread(&late, pulls)).enumerate().collect::<Vec<_>>());
        let seen = Mutex::new(BTreeMap::<String, usize>::new());
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| loop {
                    let Some((k, (moment, stage))) = work.lock().unwrap().pop() else { return };
                    let as_pulled = std::env::var_os("KEEP_BROKEN").map(|folder| (dir.path().join(format!("kept{k}.sparseimage")), PathBuf::from(folder)));
                    if let Some((copy, _)) = &as_pulled {
                        std::fs::copy(&moment, copy).unwrap();
                    }
                    let found = match Mounted::new(&moment, dir.path().join(format!("at{k}"))) {
                        None => "broken: would not mount".to_owned(),
                        Some(pulled) => {
                            let raw = as_a_player(&pulled.0, &generations);
                            let healed = match rbl_export::verify(&pulled.0) {
                                Ok(report) if report.is_ok() => as_a_player(&pulled.0, &generations),
                                Ok(report) => Err(format!("{:?}", report.errors.first())),
                                Err(e) => Err(e.to_string()),
                            };
                            match (raw, healed) {
                                (Ok(raw), Ok([legacy, one])) if legacy == one => {
                                    let next = || {
                                        settle(&pulled.0);
                                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sync(&pulled.0, &tracks[12..], &mut |_| {})))
                                            .map_err(|why| why.downcast_ref::<String>().cloned().unwrap_or_default())
                                    };
                                    // The one message that means "try again" (see `settle`).
                                    let done = next().or_else(|why| if why.contains("Exported media changed during sync") { next() } else { Err(why) });
                                    let after = done.and_then(|()| as_a_player(&pulled.0, &generations));
                                    if after == Ok(["new", "new"]) { format!("{raw:?}, then {legacy}") } else { format!("broken for the next sync, at {stage}: {after:?}") }
                                }
                                (raw, healed) => format!("broken at {stage}: {raw:?}, then {healed:?}"),
                            }
                        }
                    };
                    if let Some((copy, folder)) = as_pulled {
                        if found.starts_with("broken") {
                            std::fs::copy(&copy, folder.join(format!("{}-{k}.sparseimage", format.replace(' ', "-")))).unwrap();
                        }
                        let _ = std::fs::remove_file(copy);
                    }
                    *seen.lock().unwrap().entry(found).or_default() += 1;
                });
            }
        });
        let seen = seen.into_inner().unwrap();
        eprintln!("{format}: {} moments of the switch-over caught, read: {seen:#?}", late.len());
        assert!(!seen.keys().any(|found| found.starts_with("broken")), "{format}: {seen:#?}");
        assert!(late.len() >= 8, "{format}: too few moments of the switch-over to say anything");
    }
}

/// Sticks an earlier run kept (`KEEP_BROKEN`): recovery must leave each one
/// set or the other, and the disk's own check must find nothing shared.
#[test]
#[ignore = "needs HEAL, a folder of kept sticks"]
fn kept_sticks_recover() {
    for entry in std::fs::read_dir(std::env::var("HEAL").unwrap()).unwrap().flatten() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join(entry.file_name());
        std::fs::copy(entry.path(), &image).unwrap();
        let titles = |range: std::ops::Range<usize>| range.map(|i| format!("T {i:02}")).collect::<BTreeSet<_>>();
        let generations = [titles(0..24), titles(12..36)];
        let stick = Mounted::new(&image, dir.path().join("mnt")).unwrap();
        let before = as_a_player(&stick.0, &generations);
        let recovered = rbl_export::verify(&stick.0).map(|report| report.errors).map_err(|e| e.to_string());
        let after = as_a_player(&stick.0, &generations);
        drop(stick);
        let attached = Command::new("hdiutil").args(["attach", "-nomount"]).arg(&image).output().unwrap();
        let listing = String::from_utf8_lossy(&attached.stdout).into_owned();
        let device = listing.lines().rev().find_map(|line| line.split_whitespace().next()).unwrap().replace("/dev/disk", "/dev/rdisk");
        let check = Command::new(if listing.contains("FAT") { "/sbin/fsck_msdos" } else { "/sbin/fsck_exfat" }).args(["-n", &device]).output().unwrap();
        hdiutil(&["detach", "-quiet", "-force", &device.replace("/dev/rdisk", "/dev/disk")]);
        eprintln!("{:?}: {before:?}, recovery {recovered:?}, then {after:?}\n{}", entry.file_name(), String::from_utf8_lossy(&check.stdout));
    }
}
