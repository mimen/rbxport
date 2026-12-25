//! Try: how a stick of each format comes out of a pull, by the step the sync was at. Runs on upstream's release too.
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_export::{export_with_options, ExportOptions, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::BTreeMap;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

const ROUNDS: usize = 4;
const MOMENTS: usize = 40;

/// With a time limit. `-1` means that it ran out of time.
fn run(program: &str, args: &[&str]) -> (i32, String) {
    let out = Command::new("perl").args(["-e", "alarm 60; exec @ARGV", program]).args(args).stdin(Stdio::null()).output().unwrap();
    let code = out.status.code().unwrap_or(-1);
    // One of the system's own tools that hangs ends all of it. Nothing is tried again.
    if code == -1 && program == "hdiutil" { println!("HUNG: {program} {args:?}"); std::process::exit(9); }
    (code, String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

struct Mounted(PathBuf);
impl Mounted {
    fn new(image: &Path, at: PathBuf) -> Self {
        std::fs::create_dir_all(&at).unwrap();
        let (code, said) = run("hdiutil", &["attach", "-quiet", "-nobrowse", "-noverify", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]);
        assert_eq!(code, 0, "{said}");
        Self(at)
    }
}
impl Drop for Mounted {
    fn drop(&mut self) {
        run("hdiutil", &["detach", "-quiet", "-force", self.0.to_str().unwrap()]);
    }
}

fn song(folder: &Path, i: usize, length: usize) -> SourceTrack {
    let source_path = folder.join(format!("t{i:03}.mp3"));
    std::fs::write(&source_path, vec![(length % 251) as u8; length]).unwrap();
    let artwork = folder.join(format!("cover{i:03}/artwork.jpg"));
    std::fs::create_dir_all(artwork.parent().unwrap()).unwrap();
    for name in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] { std::fs::write(artwork.with_file_name(name), vec![i as u8; 4000]).unwrap(); }
    let analysis = |ext: &str| (ext.to_owned(), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish());
    SourceTrack {
        id: i as u64 + 1, source_path, title: format!("T {i:03}"), artist: format!("Artist {}", i % 30), album: format!("Album {}", i % 45),
        analysis: vec![analysis("DAT"), analysis("EXT")], artwork: Some(artwork), ..Default::default()
    }
}

fn sync(stick: &Path, tracks: &[SourceTrack], stage: &mut dyn FnMut(&'static str)) {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    export_with_options(stick, tracks, &[list], &[], &options, &mut |p| stage(p.stage)).unwrap();
}

/// The volume as its blocks lie, read as a player does: names looked up from the root of the catalog's index. The journal is left alone.
struct Raw { file: std::fs::File, base: u64, block: u64, extents: Vec<(u64, u64)>, node: u64, root: u32, depth: u16 }

fn be16(b: &[u8], at: usize) -> u16 { u16::from_be_bytes(b[at..at + 2].try_into().unwrap()) }
fn be32(b: &[u8], at: usize) -> u32 { u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) }
fn fork(b: &[u8]) -> Vec<(u64, u64)> { (0..8).map(|i| (u64::from(be32(b, 16 + 8 * i)), u64::from(be32(b, 20 + 8 * i)))).collect() }

enum Entry { Folder(u32), File(Vec<(u64, u64)>, u64) }

impl Raw {
    fn open(image: &Path) -> Option<Self> {
        let file = std::fs::File::open(image).unwrap();
        let mut mbr = [0; 512];
        file.read_exact_at(&mut mbr, 0).unwrap();
        let base = u64::from(u32::from_le_bytes(mbr[454..458].try_into().unwrap())) * 512;
        let mut head = [0; 512];
        file.read_exact_at(&mut head, base + 1024).unwrap();
        if &head[..2] != b"H+" { return None; }
        let mut raw = Self { file, base, block: u64::from(be32(&head, 40)), extents: fork(&head[272..352]), node: 512, root: 0, depth: 0 };
        let tree = raw.at(&raw.extents, 0, 512)?;
        (raw.depth, raw.root, raw.node) = (be16(&tree, 14), be32(&tree, 16), u64::from(be16(&tree, 32)));
        Some(raw)
    }

    fn at(&self, extents: &[(u64, u64)], mut at: u64, mut length: u64) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        'next: while length > 0 {
            let mut inside = at;
            for (start, count) in extents {
                if inside < count * self.block {
                    let n = length.min(count * self.block - inside);
                    let mut part = vec![0; n as usize];
                    self.file.read_exact_at(&mut part, self.base + start * self.block + inside).ok()?;
                    out.extend(part);
                    (at, length) = (at + n, length - n);
                    continue 'next;
                }
                inside -= count * self.block;
            }
            return None;
        }
        Some(out)
    }

    fn find(&self, parent: u32, name: &str) -> Option<Entry> {
        let wanted = (parent, name.to_lowercase());
        let (mut number, mut height) = (self.root, self.depth);
        loop {
            let node = self.at(&self.extents, u64::from(number) * self.node, self.node)?;
            let (kind, count) = (node[8] as i8, usize::from(be16(&node, 10)));
            if height == 0 || kind != if height == 1 { -1 } else { 0 } || node[9] as u16 != height { return None; }
            let mut best = None;
            for i in 0..count {
                let offset = usize::from(be16(node.get(node.len().checked_sub(2 * (i + 1))?..)?, 0));
                if offset + 8 > node.len() { return None; }
                let (length, chars) = (usize::from(be16(&node, offset)), usize::from(be16(&node, offset + 6)));
                let text = node.get(offset + 8..offset + 8 + 2 * chars)?;
                let text = String::from_utf16_lossy(&text.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect::<Vec<_>>()).to_lowercase().replace('\0', "\u{ffff}");
                let key = (be32(&node, offset + 2), text);
                if key > wanted { break; }
                best = Some((key, offset + 2 + length));
            }
            let (key, data) = best?;
            let data = node.get(data..)?;
            if height > 1 {
                (number, height) = (be32(data, 0), height - 1);
                continue;
            }
            if key != wanted { return None; }
            return match be16(data, 0) {
                1 => Some(Entry::Folder(be32(data, 8))),
                2 => Some(Entry::File(fork(data.get(88..168)?), u64::from(be32(data, 88)) << 32 | u64::from(be32(data, 92)))),
                _ => None,
            };
        }
    }

    fn walk(&self, path: &str) -> Option<Entry> {
        let mut here = Entry::Folder(2);
        for name in path.trim_start_matches('/').split('/') {
            let Entry::Folder(id) = here else { return None };
            here = self.find(id, name)?;
        }
        Some(here)
    }

    fn read(&self, path: &str) -> Option<Vec<u8>> {
        match self.walk(path)? { Entry::File(extents, size) => self.at(&extents, 0, size), Entry::Folder(_) => None }
    }
}

/// What the disk's own check makes of a clone, its complaints, and how many songs of the library that is on it then are gone.
/// No clone is ever mounted: the check runs on the raw device as this user, and an HFS+ one is read as its blocks lie.
fn check(image: &Path, fs: &str) -> (&'static str, String, Option<(usize, usize)>) {
    let (_, said) = run("hdiutil", &["attach", "-nomount", "-noverify", "-noautofsck", image.to_str().unwrap()]);
    let device = said.lines().last().and_then(|line| line.split_whitespace().next()).filter(|device| device.starts_with("/dev/disk")).unwrap_or_else(|| panic!("no volume: {said}")).to_owned();
    let (raw, tool) = (device.replace("/dev/disk", "/dev/rdisk"), match fs { "ExFAT" => "fsck_exfat", "MS-DOS FAT32" => "fsck_msdos", _ => "fsck_hfs" });
    let fsck = |how: &str| { let mut args = vec![how]; if tool == "fsck_hfs" { args.push("-f"); } args.push(&raw); run(tool, &args) };
    let (code, first) = fsck("-n");
    let mut found = match code { 0 => "sound", -1 => "out of time", _ => "lost" };
    if found == "lost" {
        for _ in 0..2 {
            match fsck("-y").0 { 0 => { found = "repaired"; break; } -1 => { found = "out of time"; break; } _ => {} }
        }
        if found == "repaired" { found = match fsck("-n").0 { 0 => "repaired", -1 => "out of time", _ => "lost" }; }
    }
    let (code, said) = run("hdiutil", &["detach", "-force", &device]);
    if code != 0 { println!("STAYS ATTACHED: {device}: {said}"); std::process::exit(9); }
    let songs = if tool == "fsck_hfs" && matches!(found, "sound" | "repaired") { songs(image) } else { None };
    let first: Vec<_> = first.lines().map(str::trim).filter(|line| !line.starts_with("**") && !line.starts_with("Executing") && !line.is_empty()).take(4).map(str::to_owned).collect();
    (found, first.join(" / "), songs)
}

/// The songs in the players' library there, and how many of them have no file.
fn songs(image: &Path) -> Option<(usize, usize)> {
    let raw = Raw::open(image)?;
    let pdb = rbl_pdb::Pdb::parse(&raw.read("PIONEER/rekordbox/export.pdb")?).ok()?;
    let rows = pdb.table(rbl_pdb::PageType::Tracks).map(|table| pdb.track_rows(table)).unwrap_or_default();
    let gone = rows.iter().filter(|row| !matches!(raw.walk(&row.file_path), Some(Entry::File(_, size)) if size > 0)).count();
    Some((rows.len(), gone))
}

fn pull(fs: &str) {
    let keep = Path::new("/tmp/w-exporter-hfs/lost");
    let (mut all, mut by_stage, mut stories) = (BTreeMap::<&str, usize>::new(), BTreeMap::<(&str, &str), usize>::new(), Vec::new());
    let mut without = BTreeMap::<&str, usize>::new();
    let mut as_pulled = BTreeMap::<(&str, &str), usize>::new();
    for round in 0..ROUNDS {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("stick.dmg");
        let (code, said) = run("hdiutil", &["create", "-quiet", "-size", "120m", "-type", "UDIF", "-layout", "MBRSPUD", "-fs", fs, "-volname", "PULL", image.to_str().unwrap()]);
        assert_eq!(code, 0, "{said}");
        let source = dir.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        let mut tracks: Vec<SourceTrack> = (0..160).map(|i| song(&source, i, 60_000 + i * 100)).collect();
        { let stick = Mounted::new(&image, dir.path().join("mnt")); sync(&stick.0, &tracks[..120], &mut |_| {}); }
        let first = check(&image, fs);
        assert!(first.0 == "sound" && (first.2 == Some((120, 0)) || !fs.contains("HFS")), "before the second sync: {first:?}");
        // Forty songs leave and forty arrive, twenty move to another artist's folder and ten are other recordings.
        for i in 40..60 { tracks[i].artist = format!("Someone {i}"); }
        for i in 60..70 { tracks[i] = song(&source, i, 90_000 + i * 100); }
        let stick = Mounted::new(&image, dir.path().join("mnt"));
        let (stop, now, since) = (AtomicBool::new(false), Mutex::new("start"), std::time::Instant::now());
        let (moments, took) = std::thread::scope(|scope| {
            let taker = scope.spawn(|| {
                let mut taken = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let (to, stage) = (dir.path().join(format!("moment{:05}.dmg", taken.len())), *now.lock().unwrap());
                    std::fs::copy(&image, &to).unwrap();
                    taken.push((to, stage, since.elapsed().as_millis()));
                    std::thread::sleep(Duration::from_millis(5));
                }
                taken
            });
            sync(&stick.0, &tracks[40..], &mut |stage| *now.lock().unwrap() = stage);
            let took = since.elapsed().as_millis();
            stop.store(true, Ordering::Relaxed);
            (taker.join().unwrap(), took)
        });
        drop(stick);
        let caught = moments.len();
        for k in 0..MOMENTS.min(caught) {
            let (moment, stage, at) = &moments[k * caught / MOMENTS.min(caught)];
            let untouched = dir.path().join("untouched.dmg");
            std::fs::copy(moment, &untouched).unwrap();
            // What a player finds that checks nothing, before any repair.
            let as_it_is = if fs.contains("HFS") { match songs(&untouched) { Some((_, 0)) => "all songs there", Some(_) => "songs gone", None => "no library" } } else { "not read" };
            let (found, story, songs) = check(moment, fs);
            *as_pulled.entry((found, as_it_is)).or_default() += 1;
            *all.entry(found).or_default() += 1;
            *by_stage.entry((stage, found)).or_default() += 1;
            let place = format!("round {round}, {at} of {took} ms, {stage}");
            if matches!(found, "lost" | "out of time") {
                if stories.len() < 3 && std::fs::create_dir_all(keep).is_ok() { let _ = std::fs::copy(&untouched, keep.join(format!("{}-{}.dmg", std::process::id(), stories.len()))); }
                stories.push(format!("{place}, {found}, a reader finds {as_it_is}: {story}"));
            } else {
                if !fs.contains("HFS") { std::fs::remove_file(&untouched).unwrap(); continue; }
                match songs {
                    Some((_, 0)) => *without.entry("all songs there").or_default() += 1,
                    Some((listed, gone)) => { *without.entry("songs gone").or_default() += 1; stories.push(format!("{place}: {gone} of {listed} songs gone")); }
                    None => { *without.entry("no library").or_default() += 1; stories.push(format!("{place}: no library that reads")); }
                }
            }
            std::fs::remove_file(&untouched).unwrap();
        }
        eprintln!("{fs}, round {round}: a sync of {took} ms, {caught} moments caught, so far {all:?}, {without:?}");
    }
    eprintln!("{fs}: ALL {all:?}, {without:?}\n{fs}: BY STAGE {by_stage:?}\n{fs}: BEFORE ANY REPAIR A READER FINDS {as_pulled:?}\n{fs}: STORIES {stories:#?}");
}

#[test]
fn hfs_without_a_journal() { pull("HFS+"); }

#[test]
fn hfs_with_a_journal() { pull("Journaled HFS+"); }

#[test]
fn exfat() { pull("ExFAT"); }

#[test]
fn fat32() { pull("MS-DOS FAT32"); }
