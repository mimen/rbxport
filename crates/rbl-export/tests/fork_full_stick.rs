//! A stick with hardly any room left, on real stick formats. A sync finishes,
//! or stops with a sentence about room and leaves the stick as it was. A
//! pulled stick that then has no room still plays. Freed space is enough for
//! the next sync, whatever happened before.
//!
//! `SEED` runs one library, `ROOMS` sets how many amounts of free space are tried (10).
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use fork_common::{changes, copy_tree, legacy, one_library, pull_back, tree, World};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const KB: u64 = 1024;
const BALLAST: &str = "ballast.bin";

/// With a time limit: a disk tool that hangs would hold up every later test.
fn hdiutil(args: &[&str]) -> bool {
    let mut tool = Command::new("hdiutil").args(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let since = Instant::now();
    loop {
        if let Some(status) = tool.try_wait().unwrap() { return status.success(); }
        if since.elapsed() > Duration::from_secs(60) {
            let _ = tool.kill();
            panic!("hdiutil {args:?} hangs");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One image at a time, whatever the number of threads.
static IMAGE: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Stick(PathBuf, #[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

impl Stick {
    fn new(dir: &Path, format: &str) -> Self {
        let one = IMAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (image, at) = (dir.join("stick.sparseimage"), dir.join("mnt"));
        let size = if format == "ExFAT" { "48m" } else { "72m" };
        let mut create = vec!["create", "-quiet", "-size", size, "-type", "SPARSE", "-layout", "MBRSPUD", "-fs", format, "-volname", "FULL"];
        if format != "ExFAT" {
            create.extend(["-fsargs", "-F 32 -c 1"]);
        }
        create.extend(["-o", image.to_str().unwrap()]);
        assert!(hdiutil(&create));
        std::fs::create_dir_all(&at).unwrap();
        assert!(hdiutil(&["attach", "-quiet", "-nobrowse", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]));
        Self(at, one)
    }

    fn free(&self) -> u64 {
        fs2::available_space(&self.0).unwrap()
    }

    /// Fills the stick until about `room` is left.
    fn fill(&self, room: u64) {
        use std::io::Write as _;
        let mut ballast = std::fs::File::options().create(true).append(true).open(self.0.join(BALLAST)).unwrap();
        while let Some(more) = self.free().checked_sub(room).filter(|more| *more > 0) {
            let block = vec![7_u8; usize::try_from(more.min(1024 * KB)).unwrap()];
            if ballast.write_all(&block).and_then(|()| ballast.sync_all()).is_err() {
                return;
            }
        }
    }

    fn empty(&self) {
        let _ = std::fs::remove_file(self.0.join(BALLAST));
    }

    /// Everything on the stick but the ballast and what a sync leaves for the next.
    fn holds(&self) -> fork_common::Tree {
        let mut files = tree(&self.0);
        files.retain(|path, _| path != BALLAST && !path.starts_with(".rbxport-write") && !path.starts_with(".fseventsd") && !path.starts_with(".Spotlight") && !path.starts_with(".Trashes"));
        files
    }
}

impl Drop for Stick {
    fn drop(&mut self) {
        hdiutil(&["detach", "-quiet", "-force", self.0.to_str().unwrap()]);
    }
}

/// macOS 15 goes on changing a FAT32 stick's file times for about ten seconds
/// after a sync, and one begun meanwhile says to try again.
fn patiently<T>(mut sync: impl FnMut() -> rbl_export::Result<T>) -> rbl_export::Result<T> {
    for _ in 0..3 {
        match sync() {
            Err(error) if error.to_string().contains("changed during sync") => std::thread::sleep(Duration::from_secs(12)),
            done => return done,
        }
    }
    sync()
}

/// Whether a sentence is about room, and says so of the stick.
fn about_room(error: &str) -> bool {
    ["Not enough temporary space", "The stick has no room", "Not enough space", "No space left"].iter().any(|say| error.contains(say))
}

/// Every song either library lists has its file, as a player looks for it.
fn plays(stick: &Path) -> Result<(), String> {
    let read = |path: &str| std::fs::read(stick.join(path.trim_start_matches('/'))).ok();
    let songs = legacy(&read("PIONEER/rekordbox/export.pdb").ok_or("no export.pdb")?)?;
    let (more, _) = one_library(&read("PIONEER/rekordbox/exportLibrary.db").ok_or("no exportLibrary.db")?, read("PIONEER/rekordbox/exportLibrary.db-wal").as_deref())?;
    songs.iter().chain(&more).find(|song| read(&song.path).is_none()).map_or(Ok(()), |song| Err(format!("{} has no file at {}", song.title, song.path)))
}

fn seed() -> u64 {
    std::env::var("SEED").ok().and_then(|n| n.parse().ok()).unwrap_or_else(|| u64::from(std::process::id()) << 20)
}

fn rooms() -> Vec<u64> {
    let all = [0, 32, 96, 160, 224, 288, 352, 416, 512, 640, 768, 1024, 1536, 2560];
    let count = std::env::var("ROOMS").ok().and_then(|n| n.parse().ok()).unwrap_or(10_usize).min(all.len());
    (0..count).map(|at| all[at * all.len() / count] * KB).collect()
}

fn one_life(format: &str, seed: u64) {
    let dir = tempfile::tempdir().unwrap();
    let stick = Stick::new(dir.path(), format);
    let cache = rbl_export::cache::PreparationCache::new(dir.path().join("cache"));
    let mut world = World::new(seed, dir.path());
    let sync = |world: &World| patiently(|| fork_common::sync(&stick.0, &world.tracks(), &world.playlists(), world.compatibility, &cache, &mut |_| {}));
    sync(&world).unwrap();
    world.synced();
    let (mut finished, mut stopped) = (0, 0);
    for room in rooms() {
        for _ in 0..1 + world.rng.below(3) {
            world.edit();
        }
        stick.fill(room);
        let (before, free) = (stick.holds(), stick.free());
        let told = |world: &World, what: String| format!("{format}, seed {seed}, {free} bytes free: {what}\n{}", world.log.join("\n"));
        match sync(&world) {
            Ok(_) => finished += 1,
            Err(error) => {
                stopped += 1;
                assert!(about_room(&error.to_string()), "{}", told(&world, format!("says {error}")));
                let after = stick.holds();
                let differ: Vec<_> = before.keys().chain(after.keys()).filter(|path| before.get(*path) != after.get(*path)).collect();
                assert!(differ.is_empty(), "{}", told(&world, format!("said {error}, and left {differ:?} otherwise than before")));
                assert!(rbl_export::verify(&stick.0).unwrap().is_ok(), "{}", told(&world, "no longer verifies".into()));
                stick.empty();
                sync(&world).unwrap_or_else(|e| panic!("{}", told(&world, format!("freed space was not enough: {e}"))));
            }
        }
        world.synced();
        stick.empty();
        world.check(&stick.0).unwrap_or_else(|e| panic!("{}", told(&world, e)));
        world.log.push(format!("-- synced with {free} bytes free"));
    }
    eprintln!("{format}, seed {seed}: {finished} syncs finished on a full stick, {stopped} stopped");
}

#[test]
fn a_sync_onto_a_full_stick_finishes_or_leaves_it_as_it_was() {
    for format in ["ExFAT", "MS-DOS FAT32"] {
        one_life(format, seed());
    }
}

/// Pulled during the switch-over, then full before anyone could sync again.
#[test]
fn a_pulled_stick_without_room_plays_until_there_is_some() {
    for format in ["ExFAT", "MS-DOS FAT32"] {
        let (dir, seed) = (tempfile::tempdir().unwrap(), seed());
        let cache = rbl_export::cache::PreparationCache::new(dir.path().join("cache"));
        let mut world = World::new(seed, dir.path());
        let (plain, done) = (dir.path().join("plain"), dir.path().join("done"));
        std::fs::create_dir_all(&plain).unwrap();
        let sync = |stick: &Path, world: &World, look: &mut dyn FnMut(&str)| patiently(|| fork_common::sync(stick, &world.tracks(), &world.playlists(), world.compatibility, &cache, look));
        sync(&plain, &world, &mut |_| {}).unwrap();
        world.synced();
        while !done.exists() {
            for _ in 0..4 {
                world.edit();
            }
            sync(&plain, &world, &mut |stage| if stage == "finalizing" && !done.exists() && plain.join(fork_common::JOURNAL).exists() { copy_tree(&plain, &done) }).unwrap();
            world.synced();
        }
        let steps = changes(&done).len();
        let stick = Stick::new(dir.path(), format);
        let (mut finished, mut stopped) = (0, 0);
        for (try_, room) in rooms().into_iter().enumerate() {
            let (at, half) = ((try_ * 7 + world.rng.below(3)) % (steps + 1), try_ % 2 == 1);
            copy_tree(&done, &stick.0);
            pull_back(&stick.0, at, half);
            stick.fill(room);
            let told = |what: String| format!("{format}, seed {seed}, pulled after change {at} of {steps}, half of the next: {half}, {room} bytes free: {what}\n{}", world.log.join("\n"));
            plays(&stick.0).unwrap_or_else(|e| panic!("{}", told(format!("as pulled, {e}"))));
            match sync(&stick.0, &world, &mut |_| {}) {
                Ok(_) => finished += 1,
                Err(error) => {
                    stopped += 1;
                    assert!(about_room(&error.to_string()), "{}", told(format!("the sync says {error}")));
                    plays(&stick.0).unwrap_or_else(|e| panic!("{}", told(format!("after a sync that said {error}, {e}"))));
                }
            }
            // One sync is enough as soon as there is room.
            stick.empty();
            sync(&stick.0, &world, &mut |_| {}).unwrap_or_else(|e| panic!("{}", told(format!("freed space was not enough: {e}"))));
            world.check(&stick.0).unwrap_or_else(|e| panic!("{}", told(e)));
            for entry in std::fs::read_dir(&stick.0).unwrap().flatten().filter(|entry| !entry.file_name().to_string_lossy().starts_with(".fseventsd")) {
                let _ = if entry.path().is_dir() { std::fs::remove_dir_all(entry.path()) } else { std::fs::remove_file(entry.path()) };
            }
        }
        eprintln!("{format}, seed {seed}: {finished} syncs finished on a full stick, {stopped} stopped");
    }
}

/// 4 GiB takes no room at the library's Mac: the file is all hole.
#[test]
fn a_song_over_4_gib_is_refused_on_fat32_and_named_and_the_stick_stays() {
    let dir = tempfile::tempdir().unwrap();
    let stick = Stick::new(dir.path(), "MS-DOS FAT32");
    let cache = rbl_export::cache::PreparationCache::new(dir.path().join("cache"));
    let mut world = World::new(seed(), dir.path());
    let sync = |world: &World, tracks: &[rbl_export::SourceTrack]| patiently(|| fork_common::sync(&stick.0, tracks, &world.playlists(), world.compatibility, &cache, &mut |_| {}));
    sync(&world, &world.tracks()).unwrap();
    world.synced();
    let before = stick.holds();
    let mut tracks = world.tracks();
    let long = dir.path().join("long mix.wav");
    std::fs::File::create(&long).unwrap().set_len(4 * 1024 * 1024 * KB).unwrap();
    tracks[0].source_path = long;
    let error = sync(&world, &tracks).unwrap_err().to_string();
    assert!(error.contains(&tracks[0].title) && error.contains("4 GiB") && error.contains("exFAT"), "{error}");
    assert!(stick.holds() == before, "said {error}, and changed the stick");
    // Without that song the rest goes on.
    world.edit();
    sync(&world, &world.tracks()).unwrap();
    world.synced();
    world.check(&stick.0).unwrap();
}
