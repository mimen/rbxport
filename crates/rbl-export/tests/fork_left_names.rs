//! A name a song leaves goes to no other song in the same sync, so a stick
//! pulled part-way never plays one song under another's title. The new song
//! gets a numbered name, and the one that moves needs no copy from upstream.
//! The same goes for the number of a cover. These stand in for eight upstream
//! tests that expect the name or number to be used again in the same sync and
//! that `scripts/fork/check.sh` skips. They assert the rest of what those did:
//!
//! - `ordinary_single_move.rs`, all four: `ordinary_move_before_source_replacement_standard`
//!   and `_hidden`, `ordinary_source_replacement_before_move_standard` and `_hidden`
//! - `overlap_staging_accounting.rs`:
//!   `ordinary_overlapping_relocations_are_included_in_temporary_staging_space` and
//!   `converted_relocations_reserve_the_device_image_not_the_source_size`
//! - `safety.rs`: `relocating_audio_can_replace_its_old_path_in_either_publication_order`
//! - `sync.rs`: `a_new_cover_takes_the_id_a_removed_cover_left`
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use rbl_export::device_library::{read, Format};
use rbl_export::{CompatibilityFormat, ExportOptions, ExportReport, ExportRoot, Manifest, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const BIG: usize = 4 * 1024 * 1024;

fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let (mut files, mut folders) = (BTreeMap::new(), vec![root.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap().flatten().filter(|entry| !common::is_os_metadata(&entry.file_name())) {
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
            } else {
                files.insert(entry.path().strip_prefix(root).unwrap().to_owned(), std::fs::read(entry.path()).unwrap());
            }
        }
    }
    files
}

/// Song `id`, `size` bytes of its own number, whose file is called `file`.
fn song(sources: &Path, id: u64, artist: &str, file: &str, size: usize) -> SourceTrack {
    let folder = sources.join(format!("source-{id}"));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(file), vec![id as u8; size]).unwrap();
    SourceTrack {
        id, source_path: folder.join(file), title: format!("Song {id}"), artist: artist.into(), album: "Album".into(),
        analysis: vec![("DAT".into(), rbl_anlz::AnlzBuilder::new().path("/generated.mp3").finish())], ..Default::default()
    }
}

fn library() -> SyncSource {
    SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 }
}

fn all(tracks: &[SourceTrack]) -> [SourcePlaylist; 1] {
    [SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() }]
}

fn sync(root: &Path, tracks: &[SourceTrack], options: &ExportOptions<'_>) -> ExportReport {
    rbl_export::export_with_options(root, tracks, &all(tracks), &[], options, &mut |_| {}).unwrap()
}

/// Both libraries list exactly these songs, at these names, and the files are theirs.
fn lists(root: &Path, want: &[(u64, String, Vec<u8>)]) {
    for format in [Format::DeviceLibrary, Format::OneLibrary] {
        let library = read(root, format).unwrap();
        assert_eq!(library.tracks.len(), want.len(), "{format:?}");
        for (id, path, bytes) in want {
            let row = library.tracks.iter().find(|track| track.master_content_id == *id).unwrap();
            assert_eq!((row.master_db_id, &row.path), (123, path), "{format:?}");
            assert!(&std::fs::read(root.join(path.trim_start_matches('/'))).unwrap() == bytes, "{format:?}: {path} plays song {id}");
        }
    }
}

fn one_move(old: &str, new: &str, mode: ExportRoot) {
    let owned = tempfile::tempdir().unwrap();
    let root = owned.path().join("generated-device");
    let library = library();
    let options = ExportOptions { sync: Some(&library), root: Some(mode), ..Default::default() };
    let mut moved = song(owned.path(), 1, old, "song.mp3", 128);
    sync(&root, &[moved.clone()], &options);
    let keep = root.join("unknown/keep.bin");
    std::fs::create_dir_all(keep.parent().unwrap()).unwrap();
    std::fs::write(&keep, b"unmanaged generated payload").unwrap();
    moved.artist = new.into();
    let tracks = [moved, song(owned.path(), 2, old, "song.mp3", 256)];

    assert!(sync(&root, &tracks, &options).verified);
    assert!(rbl_export::verify(&root).unwrap().is_ok());
    assert!(!root.join(".rbxport-publication").exists());
    lists(&root, &[(1, format!("/Contents/{new}/Album/song.mp3"), vec![1; 128]), (2, format!("/Contents/{old}/Album/song-2.mp3"), vec![2; 256])]);
    assert!(!root.join(format!("Contents/{old}/Album/song.mp3")).exists(), "the name it left is free after the sync");
    assert_eq!(std::fs::read(&keep).unwrap(), b"unmanaged generated payload");

    sync(&root, &tracks, &options);
    assert!(rbl_export::verify(&root).unwrap().is_ok());
    assert_eq!(std::fs::read(&keep).unwrap(), b"unmanaged generated payload");
}

#[test]
fn a_song_moves_and_another_wants_its_name() {
    for mode in [ExportRoot::Standard, ExportRoot::Hidden] {
        one_move("Z", "A", mode);
        one_move("A", "Z", mode);
    }
}

/// Upstream asks for `peak_bytes` and `overlap_bytes` to cover the copy of the
/// moved song. That copy is the fork's now (`fork_order::old_names`): it is
/// made only with its size and 64 MB to spare, so the plan does not count it.
#[test]
fn the_moved_song_is_not_planned_or_reported_as_copied() {
    for (old, new) in [("A", "Z"), ("Z", "A")] {
        let owned = tempfile::tempdir().unwrap();
        let root = owned.path().join("stick");
        let library = library();
        let options = ExportOptions { sync: Some(&library), ..Default::default() };
        let mut moved = song(owned.path(), 1, old, "same.mp3", BIG);
        sync(&root, &[moved.clone()], &options);
        moved.artist = new.into();
        let mut tracks = [moved, song(owned.path(), 2, old, "same.mp3", 128)];
        let plan = rbl_export::plan::preview(&root, &tracks, &all(&tracks), &[], &options).unwrap();
        let mut staged = 0;
        let report = rbl_export::export_with_options(&root, &tracks, &all(&tracks), &[], &options, &mut |progress| {
            if progress.stage == "publishing" {
                staged = tree(&root).iter().filter(|(path, _)| path.to_string_lossy().starts_with(".rbxport-staging-")).map(|(_, bytes)| bytes.len() as u64).sum();
            }
        }).unwrap();
        assert_eq!((plan.estimate.copy_bytes, plan.unknown_size, plan.overlap_bytes), (128, false, 0));
        assert_eq!(report.bytes_copied, 128, "only the new song is copied");
        assert!(staged > BIG as u64, "the moved song waits under its new name while the old one stays");
        assert!(plan.peak_bytes + BIG as u64 >= staged);
        assert!(plan.net_additional_bytes < BIG as i64, "the second copy is not permanent audio growth");
        assert!(report.verified);
        lists(&root, &[(1, format!("/Contents/{new}/Album/same.mp3"), vec![1; BIG]), (2, format!("/Contents/{old}/Album/same-2.mp3"), vec![2; 128])]);

        let repeat = sync(&root, &tracks, &options);
        assert!(repeat.up_to_date);
        assert_eq!(repeat.bytes_copied, 0);
        let nothing = rbl_export::plan::preview(&root, &tracks, &all(&tracks), &[], &options).unwrap();
        assert_eq!((nothing.peak_bytes, nothing.overlap_bytes), (0, 0));
        tracks[0].artist = "Disjoint".into();
        let disjoint = rbl_export::plan::preview(&root, &tracks, &all(&tracks), &[], &options).unwrap();
        assert_eq!((disjoint.overlap_bytes, disjoint.estimate.copy_bytes), (0, 0));
        let again = sync(&root, &tracks, &options);
        assert!(again.verified);
        assert_eq!(again.bytes_copied, 0);
        assert!(std::fs::read(root.join("Contents/Disjoint/Album/same.mp3")).unwrap() == vec![1; BIG]);
    }
}

#[test]
fn a_converted_song_moves_and_another_is_called_what_it_was() {
    for (old, new) in [("A", "Z"), ("Z", "A")] {
        let owned = tempfile::tempdir().unwrap();
        let root = owned.path().join("device");
        // Mono 32-bit at 8 kHz, which grows when it is converted.
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend(32036_u32.to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16_u32.to_le_bytes());
        [1_u16, 1].iter().for_each(|word| wav.extend(word.to_le_bytes()));
        [8000_u32, 32000].iter().for_each(|word| wav.extend(word.to_le_bytes()));
        [4_u16, 32].iter().for_each(|word| wav.extend(word.to_le_bytes()));
        wav.extend(b"data");
        wav.extend(32000_u32.to_le_bytes());
        wav.resize(32044, 0);
        let mut original = SourceTrack { duration_sec: 1, sample_rate: 8000, ..song(owned.path(), 1, old, "song.wav", 0) };
        std::fs::write(&original.source_path, &wav).unwrap();
        let library = library();
        let options = ExportOptions { sync: Some(&library), compatibility: Some(CompatibilityFormat::Aiff), ..Default::default() };
        sync(&root, &[original.clone()], &options);
        let was = Manifest::load(&root).unwrap().tracks[0].audio.clone();
        let copied = std::fs::read(root.join(was.trim_start_matches('/'))).unwrap();
        assert!(copied.len() > wav.len());

        let mut other = SourceTrack { duration_sec: 2, sample_rate: 44_100, ..song(owned.path(), 2, old, was.rsplit('/').next().unwrap(), 0) };
        std::fs::write(&other.source_path, &copied).unwrap();
        other.analysis.clone_from(&original.analysis);
        assert!(!rbl_audio::compatibility::needs_conversion(&other.source_path).unwrap());
        original.artist = new.into();
        let tracks = [original, other];
        let plan = rbl_export::plan::preview(&root, &tracks, &all(&tracks), &[], &options).unwrap();
        assert_eq!(plan.overlap_bytes, 0, "nothing takes the moved song's name");
        let report = sync(&root, &tracks, &options);
        assert!(report.verified);
        assert_eq!(report.bytes_copied, copied.len() as u64, "only the new song is copied");
        for format in [Format::DeviceLibrary, Format::OneLibrary] {
            let library = read(&root, format).unwrap();
            assert_eq!(library.tracks.len(), 2);
            for track in &library.tracks {
                assert_ne!(track.path, was, "{format:?}: nobody has the name it left");
                assert!(std::fs::read(root.join(track.path.trim_start_matches('/'))).unwrap() == copied);
            }
        }
        assert!(sync(&root, &tracks, &options).up_to_date);
    }
}

#[test]
fn stopping_while_the_moved_song_is_copied_leaves_the_stick_as_it_was() {
    for (old, new) in [("Z", "A"), ("A", "Z")] {
        let (sources, usb) = (tempfile::tempdir().unwrap(), common::stick());
        let root = usb.path();
        let library = library();
        let options = ExportOptions { sync: Some(&library), ..Default::default() };
        let mut original = song(sources.path(), 1, old, "same.mp3", 128);
        sync(root, &[original.clone()], &options);
        original.artist = new.into();
        let mut tracks = [original, song(sources.path(), 2, old, "same.mp3", 128)];
        let before = tree(root);
        let cancelled = std::cell::Cell::new(false);
        let stopped = rbl_export::export_cancellable(root, &tracks, &all(&tracks), &[], &options, &mut |event| {
            if event.stage == "copying" && event.title == "same.mp3" { cancelled.set(true); }
        }, &|| cancelled.get());
        assert!(cancelled.get(), "stopped during the copy to the new name");
        assert!(matches!(stopped, Err(rbl_export::ExportError::Cancelled)), "{stopped:?}");
        assert!(tree(root) == before, "the old set is whole");

        let report = sync(root, &tracks, &options);
        assert!(report.verified);
        assert_eq!(report.bytes_copied, 128, "only the new song is copied");
        lists(root, &[(1, format!("/Contents/{new}/Album/same.mp3"), vec![1; 128]), (2, format!("/Contents/{old}/Album/same-2.mp3"), vec![2; 128])]);
        for track in &tracks {
            assert_eq!(std::fs::read(&track.source_path).unwrap(), vec![track.id as u8; 128], "the library's own files stay");
        }
        let before = tree(root);
        let repeat = sync(root, &tracks, &options);
        assert!(repeat.up_to_date);
        assert_eq!(repeat.bytes_copied, 0);
        assert!(tree(root) == before);
        tracks[0].artist = "M".into();
        let disjoint = sync(root, &tracks, &options);
        assert!(disjoint.verified);
        assert_eq!((disjoint.bytes_copied, disjoint.reused), (0, 2), "ordinary moves copy nothing");
        assert_eq!(std::fs::read(root.join("Contents/M/Album/same.mp3")).unwrap(), vec![1; 128]);
    }
}

/// The number is free one sync later, so numbers do not grow without end.
#[test]
fn a_new_cover_takes_a_removed_covers_number_one_sync_later() {
    let (sources, usb) = (tempfile::tempdir().unwrap(), common::stick());
    let root = usb.path();
    let library = library();
    let options = ExportOptions { sync: Some(&library), ..Default::default() };
    let covered = |id: u64| {
        let mut track = song(sources.path(), id, "A", &format!("{id}.mp3"), 128);
        let image = track.source_path.with_file_name("artwork.jpg");
        std::fs::write(&image, vec![id as u8; 512]).unwrap();
        track.artwork = Some(image);
        track
    };
    let mut tracks = vec![covered(1), covered(2), covered(3)];
    sync(root, &tracks, &options);
    let number = |number: u32| ["", "_m"].iter().flat_map(|size| ["a", "b"].map(|letter| root.join(format!("PIONEER/Artwork/00001/{letter}{number}{size}.jpg")))).collect::<Vec<_>>();
    let shows = |of: u32, song: u8| number(of).iter().all(|file| std::fs::read(file).is_ok_and(|bytes| bytes == vec![song; 512]));
    assert!(shows(1, 1) && shows(2, 2) && shows(3, 3));

    tracks.remove(1);
    tracks.insert(0, covered(9));
    let second = sync(root, &tracks, &options);
    assert_eq!(second.artwork_files, 4, "only the new cover is written");
    assert!(shows(1, 1) && shows(3, 3) && shows(4, 9), "the new cover waits with the number the old library shows for another song");
    assert!(number(2).iter().all(|file| !file.exists()), "the removed cover is off the stick");

    tracks.push(covered(10));
    let third = sync(root, &tracks, &options);
    assert_eq!(third.artwork_files, 4, "only the new cover is written");
    assert!(shows(1, 1) && shows(2, 10) && shows(3, 3) && shows(4, 9), "the freed number is used again");
    assert!(number(5).iter().all(|file| !file.exists()));
    assert!(rbl_export::verify(root).unwrap().is_ok());
}

/// So is a name, whether its song moved away or was removed.
#[test]
fn a_new_song_takes_a_left_name_one_sync_later() {
    for removed in [true, false] {
        let (sources, usb) = (tempfile::tempdir().unwrap(), common::stick());
        let root = usb.path();
        let library = library();
        let options = ExportOptions { sync: Some(&library), ..Default::default() };
        let mut tracks = vec![song(sources.path(), 1, "A", "same.mp3", 128)];
        sync(root, &tracks, &options);
        if removed { tracks.clear(); } else { tracks[0].artist = "Z".into(); }
        tracks.push(song(sources.path(), 2, "A", "same.mp3", 128));
        sync(root, &tracks, &options);
        tracks.push(song(sources.path(), 3, "A", "same.mp3", 128));
        assert_eq!(sync(root, &tracks, &options).bytes_copied, 128, "only the new song is copied");
        let mut want = vec![(2, "/Contents/A/Album/same-2.mp3".to_owned(), vec![2; 128]), (3, "/Contents/A/Album/same.mp3".to_owned(), vec![3; 128])];
        if !removed { want.push((1, "/Contents/Z/Album/same.mp3".to_owned(), vec![1; 128])); }
        lists(root, &want);
    }
}
