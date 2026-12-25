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
        let plain: &[&str] = if image.extension().is_some_and(|kind| kind == "raw") { &["-imagekey", "diskimage-class=CRawDiskImage"] } else { &[] };
        hdiutil(&[&["attach", "-quiet", "-nobrowse", "-mountpoint", at.to_str().unwrap()], plain, &[image.to_str().unwrap()]].concat()).then_some(Self(at))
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
                // A folder pulled while it was made can be a name that answers nothing.
                let Ok(meta) = entry.metadata() else { continue };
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
#[ignore = "has macOS mount pulled images without a check first, which no Mac may do"]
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

/// The Mac's own check of an image that is not mounted: its exit code, and what it says. With `repair` it puts right what
/// it finds. It gets a minute.
fn check(image: &Path, repair: bool) -> (Option<i32>, String) {
    let attached = Command::new("hdiutil").args(["attach", "-nomount", "-noverify", "-noautofsck"]).arg(image).output().unwrap();
    let listing = String::from_utf8_lossy(&attached.stdout).into_owned();
    let device = listing.lines().rev().find_map(|line| line.split_whitespace().next()).expect("the image attaches").to_owned();
    let found = fsck(Path::new(&device.replace("/dev/disk", "/dev/rdisk")), repair);
    hdiutil(&["detach", "-quiet", "-force", &device]);
    found
}

/// [`check`] of a device, or of a FAT32 partition in a plain file.
fn fsck(at: &Path, repair: bool) -> (Option<i32>, String) {
    let out = Command::new("perl").args(["-e", "alarm 60; exec @ARGV", "/sbin/fsck_msdos", if repair { "-y" } else { "-n" }]).arg(at).output().unwrap();
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The FAT32 stick in a sparse image's file, read as it is: nothing attaches it.
struct Raw { file: std::fs::File, bands: BTreeMap<u64, u64>, band: u64, start: u64, size: u64, first: u64, block: u64, tables: Vec<u64>, table: Vec<u8> }

impl Raw {
    fn of(image: &Path) -> Self {
        use std::os::unix::fs::FileExt as _;
        let file = std::fs::File::open(image).unwrap();
        let mut head = vec![0; 4096];
        file.read_exact_at(&mut head, 0).unwrap();
        assert_eq!(&head[..4], b"sprs");
        let big = |at: usize| u64::from(u32::from_be_bytes(head[at..at + 4].try_into().unwrap()));
        let band = big(8) * 512;
        let bands = (0..1008).filter(|k| big(64 + 4 * k) != 0).map(|k| (big(64 + 4 * k) - 1, 4096 + k as u64 * band)).collect();
        let mut raw = Self { file, bands, band, start: 0, size: 0, first: 0, block: 0, tables: Vec::new(), table: Vec::new() };
        let [start, size] = [454, 458].map(|at| u64::from(u32::from_le_bytes(raw.at(at, 4).try_into().unwrap())) * 512);
        (raw.start, raw.size) = (start, size);
        let boot = raw.at(start, 64);
        let two = |at: usize| u64::from(u16::from_le_bytes([boot[at], boot[at + 1]]));
        let table = u64::from(u32::from_le_bytes(boot[36..40].try_into().unwrap())) * 512;
        raw.block = u64::from(boot[13]) * 512;
        raw.first = start + two(14) * 512 + u64::from(boot[16]) * table - 2 * raw.block;
        raw.tables = (0..u64::from(boot[16])).map(|k| start + two(14) * 512 + k * table).collect();
        raw.table = raw.at(raw.tables[0], table);
        raw
    }

    fn at(&self, from: u64, count: u64) -> Vec<u8> {
        use std::os::unix::fs::FileExt as _;
        let mut bytes = vec![0; usize::try_from(count).unwrap()];
        for (k, byte) in bytes.chunks_mut(512).enumerate() {
            let at = from + 512 * k as u64;
            // A band the image doesn't have reads as zeros, and so does its last one where the file ends early.
            if let Some(band) = self.bands.get(&(at / self.band)) { let _ = self.file.read_at(byte, band + at % self.band); }
        }
        bytes
    }

    /// Writes the partition to a plain file, with holes where it is empty.
    fn partition(&self, to: &Path) {
        use std::os::unix::fs::FileExt as _;
        let file = std::fs::File::create(to).unwrap();
        file.set_len(self.size).unwrap();
        for band in self.bands.keys() {
            let (from, until) = ((band * self.band).max(self.start), ((band + 1) * self.band).min(self.start + self.size));
            if from < until { file.write_all_at(&self.at(from, until - from), from - self.start).unwrap(); }
        }
    }

    /// The folders of the library that are not whole, but for those that wait for their names.
    fn torn(&self) -> Vec<String> {
        let (mut torn, mut left) = (Vec::new(), vec![(String::new(), 2)]);
        while let Some((above, place)) = left.pop() {
            for (name, place) in self.folders(place).into_iter().filter(|(name, _)| !name.starts_with(".rbxport-")) {
                let path = format!("{above}/{name}");
                if self.made(place) == "whole" { left.push((path, place)) } else { torn.push(path) }
            }
        }
        torn
    }

    /// The name and place of each folder in the one at `place`. None here is longer than a block.
    fn folders(&self, place: u32) -> Vec<(String, u32)> {
        let (mut found, mut long) = (Vec::new(), String::new());
        for entry in self.at(self.first + u64::from(place) * self.block, self.block).chunks(32).take_while(|entry| entry[0] != 0) {
            let part = |from: usize, to: usize| entry[from..to].chunks(2).map(|two| u16::from_le_bytes([two[0], two[1]])).take_while(|unit| *unit != 0 && *unit != 0xffff).collect::<Vec<_>>();
            if entry[0] == 0xe5 { long.clear(); continue; }
            if entry[11] == 0x0f { long = String::from_utf16_lossy(&[part(1, 11), part(14, 26), part(28, 32)].concat()) + &long; continue; }
            let name = if long.is_empty() { String::from_utf8_lossy(&entry[..11]).trim().to_owned() } else { std::mem::take(&mut long) };
            if entry[11] & 0x10 != 0 && !name.starts_with('.') || name.starts_with(".rbxport-") && entry[11] & 0x10 != 0 {
                found.push((name, u32::from(u16::from_le_bytes([entry[20], entry[21]])) << 16 | u32::from(u16::from_le_bytes([entry[26], entry[27]]))));
            }
        }
        found
    }

    /// How far the folder at `place` was made: its name is there.
    fn made(&self, place: u32) -> &'static str {
        let at = place as usize * 4;
        if self.table[at..at + 4] == [0; 4] { "without a place" } else if self.at(self.first + u64::from(place) * self.block, 512)[..2] == *b". " { "whole" } else { "without its list" }
    }

    /// The places of the folders that wait for their names.
    fn waiting(&self) -> Vec<u32> {
        let root = self.folders(2);
        let within = |of: &[(String, u32)], name: &str| of.iter().find(|(is, _)| is == name).map_or_else(Vec::new, |(_, place)| self.folders(*place));
        let library = [root.clone(), within(&root, "Contents"), within(&root, "PIONEER"), within(&within(&root, "PIONEER"), "USBANLZ")];
        library.iter().flatten().filter(|(name, _)| name.starts_with(".rbxport-new-")).map(|(_, place)| *place).collect()
    }

    /// Takes the list of the folder at `place` off `image`, or its place. macOS writes the name, the place and the list
    /// of a new folder one after another, and a pull is seldom so quick as to fall between two of them.
    fn unmake(&self, image: &Path, place: u32, list: bool) {
        use std::os::unix::fs::FileExt as _;
        let file = std::fs::File::options().write(true).open(image).unwrap();
        let clear = |from: u64, count: u64| file.write_all_at(&vec![0; usize::try_from(count).unwrap()], self.bands[&(from / self.band)] + from % self.band).unwrap();
        if list { clear(self.first + u64::from(place) * self.block, self.block) } else { for table in &self.tables { clear(table + 4 * u64::from(place), 4) } }
    }

    /// What this moment caught: the folder that waits for its name, if one does, and whether the stage has a folder that is not whole.
    fn kind(&self) -> String {
        let root = self.folders(2);
        let (mut staged, mut left) = (Vec::new(), root.iter().filter(|(name, _)| name.starts_with(".rbxport-staging-")).map(|(_, place)| *place).collect::<Vec<_>>());
        while let Some(place) = left.pop() {
            staged.push(place);
            if self.made(place) == "whole" { left.extend(self.folders(place).into_iter().map(|(_, place)| place)); }
        }
        let waits: Vec<String> = self.waiting().iter().map(|place| format!("one waits, {}{}", self.made(*place), if staged.contains(place) { ", and is in the stage too" } else { "" })).collect();
        let half: BTreeSet<&str> = staged.iter().map(|place| self.made(*place)).filter(|made| *made != "whole").collect();
        format!("{}{}", if waits.is_empty() { "none waits".to_owned() } else { waits.join(" and ") }, half.iter().map(|made| format!(", one in the stage is {made}")).collect::<String>())
    }
}

/// On FAT a sync makes each new folder in the folder it is for, before it copies the first song (`fork_keep/beside.rs`).
/// That is the one time it writes to the library's folders ahead of the switch-over. A stick pulled then has the old
/// set, the next sync goes through, and a Mac that repairs it before or after that loses no song.
///
/// The moments are sorted by what each caught, as [`Raw`] reads it. `FOLDER_PULLS` sets how many of each kind are read
/// (12). Then all are read that caught a folder which is not whole. Those are few, one in a thousand or none, so as many
/// more are made from moments that caught it whole.
#[test]
#[ignore = "has macOS mount pulled images without a check first, which no Mac may do"]
fn a_stick_pulled_while_new_folders_are_made_still_plays() {
    let asked: Option<usize> = std::env::var("FOLDER_PULLS").ok().and_then(|n| n.parse().ok());
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("stick.sparseimage");
    assert!(hdiutil(&["create", "-quiet", "-size", "4g", "-type", "SPARSE", "-layout", "MBRSPUD", "-fs", "MS-DOS FAT32", "-volname", "PULL", "-fsargs", "-F 32 -c 64", "-o", image.to_str().unwrap()]));
    let stick = Mounted::new(&image, dir.path().join("mnt")).unwrap();
    let source = dir.path().join("src");
    std::fs::create_dir_all(&source).unwrap();
    // Every new song has an artist of its own, and so a folder in Contents beside the one for its cues.
    let tracks: Vec<SourceTrack> = (0..224).map(|i| {
        let mut track = song(&source, i, 40_000 + i * 500);
        if i >= 24 { track.artist = format!("Artist {i}"); }
        track
    }).collect();
    let titles = |tracks: &[SourceTrack]| tracks.iter().map(|t| t.title.clone()).collect::<BTreeSet<_>>();
    let generations = [titles(&tracks[..24]), titles(&tracks[12..])];
    sync(&stick.0, &tracks[..24], &mut |_| {});
    settle(&stick.0);
    let staged = || std::fs::read_dir(&stick.0).unwrap().flatten().any(|entry| entry.file_name().to_string_lossy().starts_with(".rbxport-staging-") && entry.path().join("Contents").is_dir());
    let (stop, copying) = (AtomicBool::new(false), AtomicBool::new(false));
    let moments: Vec<PathBuf> = std::thread::scope(|scope| {
        let taker = scope.spawn(|| {
            let mut taken = Vec::new();
            while !stop.load(Ordering::Relaxed) && !copying.load(Ordering::Relaxed) {
                if !staged() { continue; }
                let to = dir.path().join(format!("moment{:05}.sparseimage", taken.len()));
                std::fs::copy(&image, &to).unwrap();
                taken.push(to);
            }
            taken
        });
        // The first song is looked at once all folders are there.
        let written = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sync(&stick.0, &tracks[12..], &mut |stage| copying.store(copying.load(Ordering::Relaxed) || matches!(stage, "checking" | "copying"), Ordering::Relaxed))));
        stop.store(true, Ordering::Relaxed);
        let taken = taker.join().unwrap();
        written.unwrap();
        taken
    });
    assert_eq!(as_a_player(&stick.0, &generations), Ok(["new", "new"]));
    drop(stick);
    let (code, said) = check(&image, false);
    assert_eq!(code, Some(0), "after a sync and a clean eject: {said}");
    let count = moments.len();
    let mut kinds = BTreeMap::<String, Vec<PathBuf>>::new();
    for moment in moments { kinds.entry(Raw::of(&moment).kind()).or_default().push(moment); }
    let whole = spread(kinds.get("one waits, whole").map_or(&[][..], Vec::as_slice), asked.unwrap_or(12));
    for (k, moment) in whole.iter().enumerate() {
        for (list, part) in [(true, "without its list"), (false, "without a place")] {
            let (raw, made) = (Raw::of(moment), dir.path().join(format!("made{k}-{list}.sparseimage")));
            std::fs::copy(moment, &made).unwrap();
            raw.unmake(&made, raw.waiting()[0], list);
            assert_eq!(Raw::of(&made).kind(), format!("one waits, {part}"));
            kinds.entry(format!("one waits, {part}, made here")).or_default().push(made);
        }
    }
    let mut chosen = Vec::new();
    for (kind, moments) in &kinds {
        let these = spread(moments, if asked.is_some() && kind.contains("without") { moments.len() } else { asked.unwrap_or(12) });
        eprintln!("{} moments, {} read: {kind}", moments.len(), these.len());
        for moment in moments.iter().filter(|moment| !these.contains(moment)) { std::fs::remove_file(moment).unwrap(); }
        chosen.extend(these.into_iter().map(|moment| (kind.clone(), moment)));
    }
    let work = Mutex::new(chosen.into_iter().enumerate().flat_map(|(k, (kind, moment))| [(k, kind.clone(), moment.clone(), false), (k, kind, moment, true)]).collect::<Vec<_>>());
    let seen = Mutex::new(BTreeMap::<String, usize>::new());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| loop {
                let Some((k, kind, moment, repaired)) = work.lock().unwrap().pop() else { return };
                // No Mac mounts a stick here that has half a folder. As pulled that is only read, and repaired as a plain file.
                let half = kind.contains("without");
                let (at, own) = (dir.path().join(format!("at{k}-{repaired}")), dir.path().join(format!("own{k}-{repaired}.{}", if half { "raw" } else { "sparseimage" })));
                if half { Raw::of(&moment).partition(&own) } else { std::fs::copy(&moment, &own).map(drop).unwrap() }
                let test = |repair| if half { fsck(&own, repair) } else { check(&own, repair) };
                let play = |pulled: &Mounted| as_a_player(&pulled.0, &generations);
                let found = (|| -> Result<String, String> {
                    if half && !repaired {
                        let torn = Raw::of(&moment).torn();
                        return if torn.is_empty() { Ok("read only, and all folders of the library are whole".into()) } else { Err(format!("half made: {torn:?}")) };
                    }
                    let mut repairs = 0;
                    while repaired {
                        repairs += 1;
                        let (code, said) = test(true);
                        if code != Some(0) { return Err(format!("the repair ends with {code:?}: {said}")); }
                        let (code, said) = test(false);
                        if code == Some(0) { break; }
                        // Of a name without a place macOS takes the short form off first, and the long one the next time.
                        if repairs == 2 { return Err(format!("the check after two repairs ends with {code:?}: {said}")); }
                    }
                    let pulled = Mounted::new(&own, at.clone()).ok_or("would not mount")?;
                    if play(&pulled) != Ok(["old", "old"]) { return Err(format!("as pulled: {:?}", play(&pulled))); }
                    let left = || ["Contents", "PIONEER", "PIONEER/USBANLZ"].iter().flat_map(|folder| std::fs::read_dir(pulled.0.join(folder)).unwrap().flatten()).filter(|entry| entry.file_name().to_string_lossy().starts_with(".rbxport-new-")).map(|entry| entry.path().symlink_metadata().is_err()).collect::<Vec<_>>();
                    let before = left();
                    settle(&pulled.0);
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sync(&pulled.0, &tracks[12..], &mut |_| {}))).map_err(|why| format!("the next sync: {}", why.downcast_ref::<String>().cloned().unwrap_or_default()))?;
                    if play(&pulled) != Ok(["new", "new"]) { return Err(format!("after the next sync: {:?}", play(&pulled))); }
                    // One that nothing can delete waits for a repair.
                    let after = left();
                    if after.contains(&false) { return Err("a folder without a name is left".into()); }
                    drop(pulled);
                    let (clean, _) = test(false);
                    let (code, said) = test(true);
                    if code != Some(0) { return Err(format!("the repair afterwards ends with {code:?}: {said}")); }
                    let mended = Mounted::new(&own, at.clone()).ok_or("would not mount once repaired")?;
                    if play(&mended) != Ok(["new", "new"]) { return Err(format!("after the next sync and a repair: {:?}, {said}", play(&mended))); }
                    let scraps = before.iter().filter(|scrap| **scrap).count();
                    // What a repair makes of one without its list is a file of its name, and the next sync takes that away too.
                    Ok(format!("fine, repaired {repairs} times, {} waited, {scraps} of them scraps, {} still there, then the Mac's check ends with {clean:?}", before.len(), after.len()))
                })();
                if let (Err(_), Some(folder)) = (&found, std::env::var_os("KEEP_BROKEN")) { std::fs::copy(&moment, PathBuf::from(folder).join(format!("folders-{k}-{repaired}.sparseimage"))).unwrap(); }
                std::fs::remove_file(&own).unwrap();
                let how = if repaired { "repaired first" } else { "as pulled" };
                *seen.lock().unwrap().entry(format!("{kind}, {how}: {}", found.unwrap_or_else(|why| format!("broken, {why}")))).or_default() += 1;
            });
        }
    });
    let seen = seen.into_inner().unwrap();
    eprintln!("making folders: {count} moments caught, read: {seen:#?}");
    assert!(!seen.keys().any(|found| found.contains("broken")), "{seen:#?}");
    assert!(count >= 8, "too few moments to say anything");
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
