//! Songs whose names come out as one on a stick: by capitals, by how an accent
//! is written, and once the characters FAT refuses are gone. One of the two is
//! then replaced, renamed, removed and put back, with a sync after each. The
//! random libraries have such names too, but not each with each of these, and
//! only in a plain folder. Here every song is compared with its own file, on
//! each format a stick can have.
#![cfg(unix)]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use fork_common::{legacy, Client, World};
use std::path::Path;

/// Each with another name of the same kind, for the second song to be renamed to.
const ALIKE: [[&str; 3]; 3] = [["One", "ONE", "oNe"], ["Zoë", "Zoe\u{308}", "ZOË"], ["What?", "What*", "What|"]];

/// For each of [`ALIKE`] two songs whose files have such names, and two whose artists do. The rest of their names is one.
fn library(dir: &Path) -> World {
    let mut world = World::new(1, dir);
    world.songs.clear();
    world.lists.clear();
    for [one, two, _] in ALIKE {
        for (file, artist) in [(one, "Ann"), (two, "Ann"), ("same", one), ("same", two)] {
            world.add();
            let at = world.songs.len() - 1;
            std::fs::remove_file(world.songs[at].source()).unwrap();
            let song = &mut world.songs[at];
            (song.file, song.artist, song.album, song.called, song.aiff) = (format!("{file}.wav"), artist.into(), "Album".into(), String::new(), false);
            world.write_audio(at);
        }
    }
    world
}

/// Another recording of the same length, in a file with the same date.
fn replace(world: &mut World, at: usize) {
    let (file, was) = (world.songs[at].source(), world.songs[at].recording);
    let (bytes, time) = (std::fs::read(&file).unwrap(), file.metadata().unwrap().modified().unwrap());
    world.next += 1 + (world.next + 1 + was) % 2;
    world.songs[at].recording = world.next;
    world.songs[at].stale = true;
    world.write_audio(at);
    std::fs::File::options().write(true).open(&file).unwrap().set_modified(time).unwrap();
    let now = std::fs::read(&file).unwrap();
    assert!(now.len() == bytes.len() && now != bytes);
}

/// macOS 15 goes on giving the files on a FAT32 stick later times for some seconds after a sync.
fn settle(stick: &Path) {
    let (mut last, mut still) = (fork_common::times(stick), 0);
    while still < 8 {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let now = fork_common::times(stick);
        still = if now == last { still + 1 } else { 0 };
        last = now;
    }
}

/// The library syncs to `stick`, from its own Mac or from another one, after each change to one song of each two.
fn story(stick: &Path, remote: bool, restless: bool) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let mut world = library(&home);
    let (client, cache) = (Client::new(&home.join("borrowed")), rbl_export::cache::PreparationCache::new(home.join("cache")));
    let firsts: Vec<usize> = (0..world.songs.len()).step_by(2).collect();
    for step in ["the first sync", "one replaced", "the other renamed", "one removed", "it is back", "the two swap names"] {
        for &at in &firsts {
            match step {
                "one replaced" => replace(&mut world, at),
                "the other renamed" => {
                    let song = &world.songs[at + 1];
                    let (old, new) = (song.source(), ALIKE[at / 4][2]);
                    if at % 4 == 0 { world.songs[at + 1].file = format!("{new}.wav"); } else { world.songs[at + 1].artist = new.into(); }
                    std::fs::rename(old, world.songs[at + 1].source()).unwrap();
                }
                "one removed" | "it is back" => world.songs[at].selected ^= true,
                "the two swap names" => {
                    let [one, two] = [at, at + 1].map(|at| world.songs[at].clone());
                    for (at, old, other) in [(at, &one, &two), (at + 1, &two, &one)] {
                        (world.songs[at].file, world.songs[at].artist) = (other.file.clone(), other.artist.clone());
                        std::fs::rename(old.source(), world.songs[at].source()).unwrap();
                    }
                }
                _ => {}
            }
        }
        if restless { settle(stick); }
        let tracks = if remote { client.tracks(&world.tracks()) } else { world.tracks() };
        let report = fork_common::sync(stick, &tracks, &world.playlists(), None, &cache, &mut |_| {});
        rbl_export::fork_sources::clear();
        let report = report.unwrap_or_else(|error| panic!("{step}, remote {remote}: {error}"));
        assert!(report.verified && report.failed.is_empty(), "{step}, remote {remote}: {report:?}");
        world.synced();
        world.check(stick).unwrap_or_else(|why| panic!("{step}, remote {remote}: {why}"));
        for row in legacy(&std::fs::read(stick.join("PIONEER/rekordbox/export.pdb")).unwrap()).unwrap() {
            let song = world.songs.iter().find(|song| song.id == fork_common::number_of(&row.title)).unwrap();
            assert!(std::fs::read(stick.join(&row.path[1..])).unwrap() == std::fs::read(song.source()).unwrap(), "{step}, remote {remote}: {} at {} is not {}", row.title, row.path, song.source().display());
        }
    }
}

/// Which files are another Mac's is known to the whole process, so one test at a time.
static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn songs_with_names_alike_each_keep_their_own_sound() {
    let _one = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for remote in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        story(dir.path(), remote, false);
    }
}

/// The formats a stick can have. One image at a time.
#[cfg(target_os = "macos")]
#[test]
fn songs_with_names_alike_each_keep_their_own_sound_on_any_stick() {
    struct Mounted<'a>(&'a Path);
    impl Drop for Mounted<'_> {
        fn drop(&mut self) { hdiutil(&["detach", "-quiet", "-force", self.0.to_str().unwrap()]); }
    }
    fn hdiutil(args: &[&str]) -> bool {
        std::process::Command::new("hdiutil").args(args).status().unwrap().success()
    }
    let _one = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for format in ["MS-DOS FAT32", "ExFAT", "HFS+", "Journaled HFS+"] {
        for remote in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (image, at) = (dir.path().join("stick.sparseimage"), dir.path().join("stick"));
            std::fs::create_dir_all(&at).unwrap();
            assert!(hdiutil(&["create", "-quiet", "-size", "200m", "-type", "SPARSE", "-fs", format, "-volname", "ALIKE", "-layout", "MBRSPUD", image.to_str().unwrap()]), "{format}");
            assert!(hdiutil(&["attach", "-quiet", "-nobrowse", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]), "{format}");
            let _stick = Mounted(&at);
            eprintln!("{format}, remote {remote}");
            story(&at, remote, format == "MS-DOS FAT32");
        }
    }
}
