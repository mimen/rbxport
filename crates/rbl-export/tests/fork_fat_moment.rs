//! Try only: how long the folders of 31 new artists, the cues and the covers take, on the slow stick of `speed-c18`.
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_core::durable::Publication;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn run(program: &str, args: &[&str]) -> (i32, String) {
    let out = Command::new("perl").args(["-e", "alarm 90; exec @ARGV", program]).args(args).stdin(Stdio::null()).output().unwrap();
    let code = out.status.code().unwrap_or(-1);
    if code == -1 { println!("HUNG: {program} {args:?}"); std::process::exit(9); }
    (code, String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

#[test]
fn the_folders() {
    let Some(stick) = std::env::var_os("TIME_STICK").map(PathBuf::from) else { return };
    let arm = PathBuf::from(std::env::var_os("SLOWSTICK_ARM").unwrap());
    let publication = Publication::new(&stick, ".rbxport-publication").unwrap();
    publication.make_folders(&["Contents", "PIONEER/rekordbox"].map(Path::new)).unwrap();
    let folders: Vec<PathBuf> = (0..31).map(|i| PathBuf::from(format!("Contents/Artist {i}/Album"))).chain((0..31).map(|i| PathBuf::from(format!("PIONEER/USBANLZ/P{i:03}/0000{i:04}")))).chain(["PIONEER/Artwork".into()]).collect();
    std::fs::write(&arm, b"1").unwrap();
    let start = Instant::now();
    publication.stage_folders(folders).unwrap();
    println!("TIME 33 new folders {:.1} ms", start.elapsed().as_secs_f64() * 1000.0);
    std::fs::remove_file(&arm).unwrap();
}

#[test]
fn the_moment_of_33_new_folders_on_the_slow_stick() {
    if std::env::var_os("TIME_STICK").is_some() { return; }
    let dir = tempfile::tempdir().unwrap();
    let slow = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".cache/rbxport-burn/speed-c18/slowstick.dylib");
    assert!(slow.is_file());
    for turn in 0..3 {
        let (image, at) = (dir.path().join(format!("{turn}.dmg")), dir.path().join("mnt"));
        let (code, said) = run("hdiutil", &["create", "-quiet", "-size", "300m", "-type", "UDIF", "-layout", "MBRSPUD", "-fs", "MS-DOS FAT32", "-volname", "TIME", image.to_str().unwrap()]);
        assert_eq!(code, 0, "{said}");
        std::fs::create_dir_all(&at).unwrap();
        let (code, said) = run("hdiutil", &["attach", "-quiet", "-nobrowse", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]);
        assert_eq!(code, 0, "{said}");
        std::thread::sleep(Duration::from_secs(if turn == 0 { 0 } else { 50 }));
        let out = Command::new(std::env::current_exe().unwrap()).args(["--exact", "the_folders", "--nocapture"]).env("TIME_STICK", &at)
            .env("SLOWSTICK_ARM", dir.path().join("arm")).env("DYLD_INSERT_LIBRARIES", &slow).output().unwrap();
        for line in (String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)).lines().filter(|line| ["TIME", "SLOWSTICK", "panicked"].iter().any(|word| line.contains(word))) { println!("{turn}{}: {line}", if turn == 0 { " (just plugged in)" } else { "" }); }
        let (code, said) = run("hdiutil", &["detach", at.to_str().unwrap()]);
        if code != 0 { println!("STAYS ATTACHED: {said}"); std::process::exit(9); }
        std::fs::remove_file(&image).unwrap();
    }
}
