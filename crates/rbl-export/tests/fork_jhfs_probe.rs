//! Try: what a player that knows no journal finds on a journaled HFS+ stick at any moment of a sync, for several ways to flush.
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

/// What the library on it lists and a player does not find. `None` when there is no library that reads.
fn missing(image: &Path) -> Option<Vec<String>> {
    let raw = Raw::open(image)?;
    let pdb = rbl_pdb::Pdb::parse(&raw.read("PIONEER/rekordbox/export.pdb")?).ok()?;
    let rows = pdb.table(rbl_pdb::PageType::Tracks).map(|table| pdb.track_rows(table)).unwrap_or_default();
    let covers: BTreeMap<u32, String> = pdb.table(rbl_pdb::PageType::Artwork).map(|table| pdb.named_rows(table).into_iter().map(|row| (row.id, row.name)).collect()).unwrap_or_default();
    if rows.is_empty() { return None; }
    let listed = rows.iter().flat_map(|row| [Some(row.file_path.clone()), Some(row.analyze_path.clone()), covers.get(&row.artwork_id).cloned()]).flatten().filter(|path| !path.is_empty());
    Some(listed.filter(|path| !matches!(raw.walk(path), Some(Entry::File(_, size)) if size > 0)).collect())
}

fn library(source: &Path) -> (Vec<SourceTrack>, Vec<SourceTrack>) {
    std::fs::create_dir_all(source).unwrap();
    let mut tracks: Vec<SourceTrack> = (0..160).map(|i| song(source, i, 60_000 + i * 100)).collect();
    let before = tracks[..120].to_vec();
    for i in 40..60 { tracks[i].artist = format!("Someone {i}"); }
    for i in 60..70 { let again = source.join("again"); std::fs::create_dir_all(&again).unwrap(); tracks[i] = song(&again, i, 90_000 + i * 100); }
    (before, tracks[40..].to_vec())
}

fn image(dir: &Path) -> PathBuf {
    let image = dir.join("stick.dmg");
    let (code, said) = run("hdiutil", &["create", "-quiet", "-size", "120m", "-type", "UDIF", "-layout", "MBRSPUD", "-fs", "Journaled HFS+", "-volname", "PULL", image.to_str().unwrap()]);
    assert_eq!(code, 0, "{said}");
    image
}

/// One way to flush: after how many changes of the switch-over, and by which call.
fn way(name: &str, every: u64, how: &str, rounds: usize) {
    std::env::set_var("RBX_TRY_EVERY", every.to_string());
    std::env::set_var("RBX_TRY_HOW", how);
    let (mut boundary, mut random) = (BTreeMap::<&str, [usize; 3]>::new(), BTreeMap::<&str, [usize; 3]>::new());
    let mut counts = Vec::new();
    let mut story = Vec::new();
    for round in 0..rounds {
        let dir = tempfile::tempdir().unwrap();
        let image = image(dir.path());
        let (before, after) = library(&dir.path().join("src"));
        rbl_core::fork_try::take();
        { let stick = Mounted::new(&image, dir.path().join("mnt")); sync(&stick.0, &before, &mut |_| {}); }
        let first = rbl_core::fork_try::take();
        assert_eq!(missing(&image), Some(Vec::new()), "after a detach the reader finds all of it");
        let to = dir.path().join("moments");
        std::fs::create_dir(&to).unwrap();
        // Odd rounds copy the image after each change, even ones every few milliseconds.
        if round % 2 == 1 { std::env::set_var("RBX_TRY_IMAGE", &image); std::env::set_var("RBX_TRY_TO", &to); }
        let stick = Mounted::new(&image, dir.path().join("mnt"));
        let (stop, now) = (AtomicBool::new(false), Mutex::new("start"));
        let since = std::time::Instant::now();
        let taken = std::thread::scope(|scope| {
            let taker = scope.spawn(|| {
                let mut taken = Vec::new();
                while round % 2 == 0 && !stop.load(Ordering::Relaxed) {
                    let (at, stage) = (to.join(format!("moment{:05}.dmg", taken.len())), *now.lock().unwrap());
                    std::fs::copy(&image, &at).unwrap();
                    taken.push((at, stage));
                    std::thread::sleep(Duration::from_millis(3));
                }
                taken
            });
            sync(&stick.0, &after, &mut |stage| *now.lock().unwrap() = stage);
            stop.store(true, Ordering::Relaxed);
            taker.join().unwrap()
        });
        let took = since.elapsed().as_millis();
        let second = rbl_core::fork_try::take();
        std::env::remove_var("RBX_TRY_IMAGE");
        drop(stick);
        let moments: Vec<(PathBuf, &str)> = if round % 2 == 0 { taken } else {
            let mut all: Vec<_> = std::fs::read_dir(&to).unwrap().map(|e| e.unwrap().path()).collect();
            all.sort();
            all.into_iter().map(|path| (path, "after a change")).collect()
        };
        for (at, stage) in &moments {
            let found = missing(at);
            let counts = if round % 2 == 0 { &mut random } else { &mut boundary }.entry(stage).or_default();
            counts[match &found { Some(gone) if gone.is_empty() => 0, Some(_) => 1, None => 2 }] += 1;
            if let Some(gone) = found.filter(|gone| !gone.is_empty()) { if story.len() < 4 { story.push(format!("{}, {stage}: {} gone, such as {}", at.file_name().unwrap().to_string_lossy(), gone.len(), gone[0])); } }
        }
        counts.push((first, second, took));
    }
    eprintln!("{name}\n  [all found, some gone, no library]\n  after each change {boundary:?}\n  every 3 ms {random:?}\n  (changes, flushes, microseconds) of the first sync, of the edit, and the edit's ms: {counts:?}\n  {story:?}");
}

#[test]
fn a_player_without_a_journal() {
    way("as now", 0, "full", 8);
    way("F_FULLFSYNC after each change", 1, "full", 8);
    way("F_FULLFSYNC after 8 changes", 8, "full", 8);
    way("F_FULLFSYNC after 32 changes", 32, "full", 8);
    way("sync_volume_np WAIT after each change", 1, "volume", 8);
}
