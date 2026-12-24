//! A song whose file is another recording by now goes to a new name, so a
//! stick pulled part-way still plays the old one from the old libraries.
//! These stand in for two tests of upstream's `sync.rs` that expect the old
//! name and that `scripts/fork/check.sh` skips: `a_changed_source_is_copied_again`
//! and `a_rewrite_of_the_same_length_is_still_noticed`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use rbl_export::device_library::{read, Format};
use rbl_export::{export, verify, Manifest, SourceTrack};
use std::path::Path;

fn track(dir: &Path, id: u64) -> SourceTrack {
    let source_path = dir.join(format!("source-{id}.mp3"));
    std::fs::write(&source_path, vec![u8::try_from(id).unwrap(); 2048]).unwrap();
    SourceTrack {
        id,
        source_path,
        title: format!("Song {id}"),
        artist: "Artist".into(),
        album: "Single".into(),
        analysis: vec![("DAT".into(), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish())],
        ..SourceTrack::default()
    }
}

fn names(stick: &Path) -> Vec<String> {
    Manifest::load(stick).unwrap().tracks.into_iter().map(|track| track.audio).collect()
}

#[test]
fn another_recording_gets_another_name_and_the_old_file_goes() {
    // Another length, and the same length.
    for (byte, length) in [(9_u8, 8192_usize), (7, 2048)] {
        let (source, stick) = (tempfile::tempdir().unwrap(), common::stick());
        let tracks = [track(source.path(), 1), track(source.path(), 2)];
        export(stick.path(), &tracks, &[]).unwrap();
        let first = names(stick.path());

        std::fs::write(&tracks[0].source_path, vec![byte; length]).unwrap();
        let second = export(stick.path(), &tracks, &[]).unwrap();
        assert_eq!((second.reused, second.bytes_copied, second.tracks), (1, length as u64, 2), "only the changed song is copied");
        let now = names(stick.path());
        assert_ne!(now[0], first[0]);
        assert_eq!(now[1], first[1], "the other song stays where it is");
        let on_stick = |name: &str| stick.path().join(name.trim_start_matches('/'));
        assert_eq!(std::fs::read(on_stick(&now[0])).unwrap(), vec![byte; length]);
        assert!(!on_stick(&first[0]).exists(), "the old recording is off the stick");
        for format in [Format::DeviceLibrary, Format::OneLibrary] {
            let mut paths: Vec<_> = read(stick.path(), format).unwrap().tracks.into_iter().map(|track| track.path).collect();
            paths.sort();
            let mut want = now.clone();
            want.sort();
            assert_eq!(paths, want, "{format:?} names the new file");
        }
        assert!(verify(stick.path()).unwrap().is_ok());
        assert_eq!(export(stick.path(), &tracks, &[]).unwrap().bytes_copied, 0, "and then it is settled");
    }
}

#[test]
fn a_song_replaced_again_and_again_leaves_no_files_behind() {
    let (source, stick) = (tempfile::tempdir().unwrap(), common::stick());
    let tracks = [track(source.path(), 1)];
    export(stick.path(), &tracks, &[]).unwrap();
    for byte in 10..15_u8 {
        std::fs::write(&tracks[0].source_path, vec![byte; 1000 + usize::from(byte)]).unwrap();
        export(stick.path(), &tracks, &[]).unwrap();
        let [name] = &names(stick.path())[..] else { panic!("one song") };
        let file = stick.path().join(name.trim_start_matches('/'));
        assert_eq!(std::fs::read(&file).unwrap()[0], byte);
        let songs = std::fs::read_dir(file.parent().unwrap()).unwrap().flatten().filter(|entry| !common::is_os_metadata(&entry.file_name())).count();
        assert_eq!(songs, 1, "after recording {byte}");
    }
}
