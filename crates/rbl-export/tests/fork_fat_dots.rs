//! A FAT32 stick passes the Mac's own check after ordinary syncs and a clean eject.
//!
//! Each folder on FAT notes which one it is in, and macOS leaves that note as it is when the folder moves. The check only
//! reads (`-n`), and gets the partition as a plain file, so nothing is attached for it.
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_export::{export_with_options, ExportOptions, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// With a time limit. A disk tool that hangs ends the whole test, and is not asked again.
fn run(program: &str, args: &[&str]) -> (i32, String) {
    let out = Command::new("perl").args(["-e", "alarm 60; exec @ARGV", program]).args(args).stdin(Stdio::null()).output().unwrap();
    let code = out.status.code().unwrap_or(-1);
    if code == -1 { println!("HUNG: {program} {args:?}"); std::process::exit(9); }
    (code, String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

fn song(folder: &Path, i: usize) -> SourceTrack {
    let source_path = folder.join(format!("t{i:03}.mp3"));
    std::fs::write(&source_path, vec![i as u8; 30_000 + i * 700]).unwrap();
    let artwork = folder.join(format!("cover{i:03}/artwork.jpg"));
    std::fs::create_dir_all(artwork.parent().unwrap()).unwrap();
    for name in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] { std::fs::write(artwork.with_file_name(name), vec![i as u8; 4000]).unwrap(); }
    let analysis = |ext: &str| (ext.to_owned(), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish());
    SourceTrack {
        id: i as u64 + 1, source_path, title: format!("T {i:03}"), artist: format!("Artist {i}"), album: format!("Album {}", i % 7),
        analysis: vec![analysis("DAT"), analysis("EXT")], artwork: Some(artwork), ..Default::default()
    }
}

/// Whether `seen` was so at any moment of the sync.
fn sync(stick: &Path, tracks: &[SourceTrack], seen: impl Fn() -> bool + Sync) -> bool {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let looks = scope.spawn(|| {
            let mut met = false;
            while !done.load(Ordering::Relaxed) { met |= seen(); std::thread::sleep(Duration::from_millis(1)); }
            met
        });
        let synced = export_with_options(stick, tracks, &[list], &[], &options, &mut |_| {});
        done.store(true, Ordering::Relaxed);
        assert!(synced.unwrap().verified);
        looks.join().unwrap()
    })
}

fn check(image: &Path, part: &Path) -> (i32, Vec<String>) {
    let (mut from, mut to, mut table) = (std::fs::File::open(image).unwrap(), std::fs::File::create(part).unwrap(), [0; 512]);
    from.read_exact(&mut table).unwrap();
    let sector = |at: usize| u64::from(u32::from_le_bytes(table[at..at + 4].try_into().unwrap())) * 512;
    from.seek(SeekFrom::Start(sector(454))).unwrap();
    std::io::copy(&mut from.take(sector(458)), &mut to).unwrap();
    to.flush().unwrap();
    let (code, said) = run("/sbin/fsck_msdos", &["-n", part.to_str().unwrap()]);
    (code, said.lines().filter(|line| !line.starts_with("**") && !line.starts_with("Correct?") && !line.starts_with("Fix?")).map(str::to_owned).collect())
}

#[test]
fn a_fat32_stick_passes_the_macs_check_after_syncs_and_a_clean_eject() {
    let dir = tempfile::tempdir().unwrap();
    let (image, at, part) = (dir.path().join("stick.dmg"), dir.path().join("mnt"), dir.path().join("part"));
    println!("macOS {}", run("sw_vers", &["-productVersion"]).1.trim());
    let (code, said) = run("hdiutil", &["create", "-quiet", "-size", "80m", "-type", "UDIF", "-layout", "MBRSPUD", "-fs", "MS-DOS FAT32", "-fsargs", "-c 1", "-volname", "DOTS", image.to_str().unwrap()]);
    assert_eq!(code, 0, "{said}");
    std::fs::create_dir_all(&at).unwrap();
    let source: PathBuf = dir.path().join("src");
    std::fs::create_dir_all(&source).unwrap();
    let mut all: Vec<_> = (0..40).map(|i| song(&source, i)).collect();
    // FAT takes both spellings for one folder. The first four are new together, the others meet the folder there.
    for (i, artist) in [(0, "Abba"), (1, "ABBA"), (2, "Bj\u{f6}rk"), (3, "Bjo\u{308}rk"), (30, "aBBa"), (31, "BJO\u{308}RK")] { all[i].artist = artist.into(); }
    // Their folders are new, for the songs and for their cues.
    let renamed = |by: &str, songs: std::ops::Range<usize>| -> Vec<SourceTrack> {
        all.iter().enumerate().map(|(i, track)| if songs.contains(&i) { SourceTrack { artist: format!("{by} {i}"), ..track.clone() } } else { track.clone() }).collect()
    };
    let (once, twice) = (renamed("Another", 5..10), renamed("A third", 5..10));
    let covers = at.join("PIONEER/Artwork/00003");
    let new = check(&image, &part);
    println!("new: {new:?}");
    assert_eq!(new.0, 0, "a new stick that does not pass is not mounted");
    for (what, tracks) in [
        ("a first sync", &all[..30]), ("10 songs more, and a third folder of covers", &all[..]), ("5 songs renamed", &once[..]),
        ("5 songs renamed without room for two of each", &twice[..]), ("nothing new", &twice[..]), ("20 songs fewer", &twice[20..]),
    ] {
        let (code, said) = run("hdiutil", &["attach", "-quiet", "-nobrowse", "-noverify", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]);
        assert_eq!(code, 0, "{said}");
        if what.contains("without room") { std::fs::write(at.join("something else.bin"), vec![1; 30 << 20]).unwrap(); }
        assert_eq!(covers.is_dir(), !what.contains("first") && !what.contains("covers"), "{what}");
        let song = |artist: &str| at.join(format!("Contents/{artist} 5/Album 5/t005.mp3")).is_file();
        // With room a renamed song has its old name too until the libraries have switched.
        // The newest name is looked for first. The other way round, a song renamed between two looks would count twice.
        let two = sync(&at, tracks, || [song("A third"), song("Another"), song("Artist")].iter().filter(|there| **there).count() == 2);
        println!("{what}: two names at once {two}, {} MB free", fs2::available_space(&at).unwrap() >> 20);
        assert_eq!(two, what == "5 songs renamed");
        // No force: as a person ejects it.
        let (code, said) = run("hdiutil", &["detach", at.to_str().unwrap()]);
        if code != 0 { println!("STAYS ATTACHED: {said}"); std::process::exit(9); }
        let (code, said) = check(&image, &part);
        println!("after {what}: exit {code}, {} lines, {:#?}", said.len(), said.iter().take(6).collect::<Vec<_>>());
        assert_eq!(code, 0, "after {what} the stick does not pass, so it is not mounted again");
    }
}
