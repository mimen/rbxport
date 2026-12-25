//! A stick that goes while its folders are walked: see `rbl_core::fork_close`.
#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used)]

use std::io::{BufRead as _, BufReader, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const WALK: &str = "RBXFORK_WALK";
const STICK: &str = "RBXFORK_STICK";
const PULLS: usize = 5;

/// In every program that syncs, for a linker that leaves out what nothing seems to use.
#[test]
#[cfg(debug_assertions)]
fn a_folder_closes_without_a_panic_when_its_disk_is_gone() {
    let closes = |code| {
        let open = std::fs::read_dir(std::env::temp_dir()).unwrap();
        rbl_core::fork_close::failing(code, || std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(open))).is_ok())
    };
    assert_eq!([5, 6, 19].map(closes), [true; 3], "EIO, ENXIO, ENODEV");
    assert!(!closes(9), "EBADF is a mistake of ours and stays one. If it is quiet, `std` does not close folders through ours at all");
}

fn hdiutil(args: &[&str]) -> bool {
    Command::new("hdiutil").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success()
}

/// By where it is mounted, for its number can be another disk's as soon as it is gone.
struct Stick(PathBuf);

impl Stick {
    fn mount(image: &Path, at: PathBuf) -> Self {
        std::fs::create_dir_all(&at).unwrap();
        assert!(hdiutil(&["attach", "-quiet", "-nobrowse", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]));
        Self(at)
    }

    fn pull(&self) -> bool {
        hdiutil(&["detach", "-quiet", "-force", self.0.to_str().unwrap()])
    }
}

impl Drop for Stick {
    fn drop(&mut self) { self.pull(); }
}

#[test]
#[ignore = "run by a_stick_that_goes_while_folders_are_deleted_ends_nothing"]
fn deletes_until_the_stick_is_gone() {
    let (Ok(walk), Some(root)) = (std::env::var(WALK), std::env::var_os(STICK).map(PathBuf::from)) else { return };
    let device = || root.metadata().ok().map(|meta| meta.dev());
    let (stick, until) = (device(), Instant::now() + Duration::from_secs(15));
    let folder = root.join("FOLDERS");
    eprintln!("walking");
    // The folder it was mounted on stays, so that only its number tells.
    while device() == stick && Instant::now() < until {
        for place in 0..36 { let _ = std::fs::create_dir_all(folder.join(format!("A{}/B{}/C/D", place / 6, place % 6))); }
        let _ = if walk == "remove_tree" { rbl_core::durable::remove_tree(&folder) } else { std::fs::remove_dir_all(&folder) };
    }
    assert!(device() != stick, "the stick was not pulled");
}

/// Before `fork_close` this ended the program with SIGABRT, on every other pull or so.
#[test]
fn a_stick_that_goes_while_folders_are_deleted_ends_nothing() {
    let mut bad = Vec::new();
    for format in ["ExFAT", "MS-DOS FAT32"] {
        let dir = tempfile::tempdir().unwrap();
        let new = dir.path().join("new.dmg");
        assert!(hdiutil(&["create", "-quiet", "-size", "60m", "-fs", format, "-volname", "GONE", "-o", new.to_str().unwrap()]));
        for walk in ["remove_tree", "remove_dir_all"] {
            for pull in 1..=PULLS {
                let image = dir.path().join("stick.dmg");
                std::fs::copy(&new, &image).unwrap();
                let stick = Stick::mount(&image, dir.path().join("stick"));
                let mut walker = Command::new(std::env::current_exe().unwrap())
                    .args(["--ignored", "--exact", "--nocapture", "deletes_until_the_stick_is_gone"])
                    .env(WALK, walk).env(STICK, &stick.0).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
                let mut said = BufReader::new(walker.stderr.take().unwrap());
                assert!(said.by_ref().lines().any(|line| line.unwrap() == "walking"), "{format}, {walk}: it never began");
                std::thread::sleep(Duration::from_millis(20 * pull as u64));
                assert!(stick.pull());
                let until = Instant::now() + Duration::from_secs(20);
                let ended = loop {
                    if let Some(ended) = walker.try_wait().unwrap() { break ended; }
                    if Instant::now() > until { walker.kill().unwrap(); }
                    std::thread::sleep(Duration::from_millis(20));
                };
                let mut errors = String::new();
                said.read_to_string(&mut errors).unwrap();
                let how = match (ended.success(), ended.signal()) {
                    (true, _) => "went on",
                    (_, Some(6)) => "ENDED THE PROGRAM",
                    (_, Some(_)) => "had to be stopped",
                    _ => "panicked",
                };
                eprintln!("{format}, {walk}, pull {pull}: {how}, {} closes panicked", errors.matches("during closedir").count());
                if !ended.success() { bad.push(format!("{format}, {walk}, pull {pull}: {how}")); }
            }
        }
    }
    assert_eq!(bad, Vec::<String>::new());
}
