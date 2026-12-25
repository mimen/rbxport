//! What a player finds on a stick at each step of a switch-over, and what the
//! next sync makes of one that was pulled there. Each case here went wrong once.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use fork_common::{analysis, audio, changes, copy_tree, every_moment, pull_back, recording, tree, write_in_log};
use rbl_export::cache::PreparationCache;
use rbl_export::{ExportOptions, ExportReport, Manifest, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::path::{Path, PathBuf};

struct Desk {
    dir: tempfile::TempDir,
    cache: PreparationCache,
}

impl Desk {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("stick")).unwrap();
        let cache = PreparationCache::new(dir.path().join("cache"));
        Self { dir, cache }
    }

    fn stick(&self) -> PathBuf {
        self.dir.path().join("stick")
    }

    /// A picture of the library's, in its three sizes.
    fn cover(&self, name: &str) -> PathBuf {
        let folder = self.dir.path().join(format!("covers/{name}"));
        std::fs::create_dir_all(&folder).unwrap();
        for size in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] {
            std::fs::write(folder.join(size), format!("{name} {size}")).unwrap();
        }
        folder.join("artwork.jpg")
    }

    /// Song `id`, playing recording `id`, whose file is called `file`.
    fn song(&self, id: u32, artist: &str, file: &str) -> SourceTrack {
        let folder = self.dir.path().join(format!("library/{id}"));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(file), audio(false, id, 1500 + id as usize)).unwrap();
        for (ext, bytes) in analysis(id) {
            std::fs::write(folder.join(format!("ANLZ0000.{ext}")), bytes).unwrap();
        }
        SourceTrack {
            id: u64::from(id), source_path: folder.join(file), title: format!("Song {id}"), artist: artist.into(), album: "Album".into(),
            analysis_source: Some(folder.join("ANLZ0000.DAT")), sample_rate: 44_100, duration_sec: 1, ..Default::default()
        }
    }

    fn sync_to(&self, stick: &Path, tracks: &[SourceTrack], look: &mut dyn FnMut(&str), cancelled: &dyn Fn() -> bool) -> rbl_export::Result<ExportReport> {
        let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
        let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
        let options = ExportOptions { sync: Some(&source), cache: Some(&self.cache), ..Default::default() };
        rbl_export::export_cancellable(stick, tracks, &[list], &[], &options, &mut |p| look(p.stage), cancelled)
    }

    /// Syncs, and looks at every step of each switch-over on the way.
    fn watched(&self, tracks: &[SourceTrack]) -> Result<ExportReport, String> {
        let stick = self.stick();
        let (mut before, mut seen) = (tree(&stick), Ok(()));
        let report = self.sync_to(&stick, tracks, &mut |stage| {
            if stage == "publishing" {
                before = tree(&stick);
                before.retain(|path, _| !path.starts_with(".rbxport-"));
            } else if stage == "finalizing" && seen.is_ok() && stick.join(fork_common::JOURNAL).exists() {
                seen = every_moment(&before, &stick);
            }
        }, &|| false).map_err(|e| e.to_string())?;
        seen.map(|()| report)
    }

    /// Song by song, the recording its file on the stick plays.
    fn plays(&self) -> Vec<(u64, String, u32)> {
        let mut songs: Vec<_> = Manifest::load(&self.stick()).unwrap().tracks.into_iter().map(|t| {
            let sound = std::fs::read(self.stick().join(t.audio.trim_start_matches('/'))).unwrap();
            (t.library_id, t.audio, recording(&sound).unwrap())
        }).collect();
        songs.sort();
        songs
    }
}

/// The name a song leaves goes to another song in the same sync.
#[test]
fn an_old_library_never_plays_the_song_that_took_a_name() {
    for renamed in [true, false] {
        let desk = Desk::new();
        let mut first = desk.song(1, "Ann", "same.wav");
        desk.watched(&[first.clone()]).unwrap();
        let second = desk.song(2, "Ann", "same.wav");
        first.artist = "Zoe".into();
        // Renamed, or deleted from the library.
        let now = if renamed { vec![first, second] } else { vec![second] };
        desk.watched(&now).unwrap_or_else(|e| panic!("renamed: {renamed}, {e}"));
        for (id, _, plays) in desk.plays() {
            assert_eq!(u64::from(plays), id);
        }
        let again = desk.watched(&now).unwrap();
        assert!(again.up_to_date);
    }
}

/// The number a cover leaves goes to another cover in the same sync.
#[test]
fn an_old_library_never_shows_the_cover_that_took_a_number() {
    for (what, shared) in [("the song with the cover is deleted", false), ("one of two songs with the cover gets another", true)] {
        let desk = Desk::new();
        let (mut first, mut second) = (desk.song(1, "Ann", "a.wav"), desk.song(2, "Ann", "b.wav"));
        first.artwork = Some(desk.cover("sunrise"));
        second.artwork = Some(desk.cover(if shared { "sunrise" } else { "sunset" }));
        if shared {
            desk.watched(&[first.clone(), second.clone()]).unwrap();
            first.artwork = Some(desk.cover("sunset"));
            desk.watched(&[first, second]).unwrap_or_else(|e| panic!("{what}: {e}"));
        } else {
            desk.watched(&[first]).unwrap();
            desk.watched(&[second]).unwrap_or_else(|e| panic!("{what}: {e}"));
        }
    }
}

/// `Ann` and `ANN` are one folder on a stick, under the spelling that came
/// first. Both songs are there under the name the libraries have.
#[test]
fn songs_of_an_artist_in_two_spellings_open_by_their_names() {
    let desk = Desk::new();
    let songs = [desk.song(1, "Ann", "a.wav"), desk.song(2, "ANN", "b.wav"), desk.song(3, "ANN", "a.wav")];
    desk.watched(&songs).unwrap();
    let plays = desk.plays();
    assert_eq!(plays.iter().map(|song| song.2).collect::<Vec<_>>(), [1, 2, 3]);
    assert!(plays[1].1.starts_with("/Contents/ANN/"), "{plays:?}");
    assert!(rbl_export::verify(&desk.stick()).unwrap().is_ok());
}

/// Upstream's #626, for a cover two songs share: it is not written again.
#[test]
fn a_cover_keeps_its_number_when_one_of_its_songs_goes() {
    let desk = Desk::new();
    let (mut first, mut second) = (desk.song(1, "Ann", "a.wav"), desk.song(2, "Ann", "b.wav"));
    (first.artwork, second.artwork) = (Some(desk.cover("sunrise")), Some(desk.cover("sunrise")));
    desk.watched(&[first, second.clone()]).unwrap();
    let number = || Manifest::load(&desk.stick()).unwrap().tracks[0].artwork.clone();
    let was = number();
    let report = desk.watched(&[second]).unwrap();
    assert_eq!((number(), report.artwork_files), (was, 0));
}

/// The pull came after the libraries, so the new set stays, without its
/// receipts. The next sync gives a song another name.
#[test]
fn a_set_finished_after_a_pull_leaves_no_analysis_behind() {
    let desk = Desk::new();
    let stick = desk.stick();
    let mut song = desk.song(1, "Ann", "a.wav");
    desk.watched(&[song.clone()]).unwrap();
    song.artist = "Zoe".into();
    let done = desk.dir.path().join("done");
    desk.sync_to(&stick, &[song.clone()], &mut |stage| if stage == "finalizing" { copy_tree(&stick, &done) }, &|| false).unwrap();
    song.artist = "Bea".into();
    for at in 0..=changes(&done).len() {
        let pulled = desk.dir.path().join(format!("pulled{at}"));
        copy_tree(&done, &pulled);
        pull_back(&pulled, at, false);
        desk.sync_to(&pulled, &[song.clone()], &mut |_| {}, &|| false).unwrap();
        let mine = Manifest::load(&pulled).unwrap().tracks[0].anlz_dir.clone();
        let left: Vec<_> = tree(&pulled).into_keys().filter(|path| path.contains("/USBANLZ/") && !path.starts_with(mine.trim_start_matches('/'))).collect();
        assert!(left.is_empty(), "pulled after change {at}: {left:?} is left over");
    }
}

/// The library's two entries for one file, one of them pointed at it only now.
#[test]
fn a_song_pointed_at_another_songs_file_gets_a_new_name() {
    let desk = Desk::new();
    let (mut first, second) = (desk.song(1, "Ann", "same.wav"), desk.song(2, "Zoe", "same.wav"));
    desk.watched(&[first.clone(), second.clone()]).unwrap();
    first.source_path = second.source_path.clone();
    desk.watched(&[first, second]).unwrap();
    assert_eq!(desk.plays().iter().map(|song| song.2).collect::<Vec<_>>(), [2, 2]);
}

/// A slow stick, with changes in the database's log, pulled once the journal is there.
#[test]
fn folding_the_log_in_is_not_taken_for_another_writer() {
    let desk = Desk::new();
    let stick = desk.stick();
    let mut tracks = [desk.song(1, "Ann", "a.wav"), desk.song(2, "Ann", "b.wav")];
    desk.watched(&tracks).unwrap();
    write_in_log(&stick, "update content set djPlayCount = 3 where title = 'Song 2'");
    tracks[0].artist = "Zoe".into();
    let (done, slow) = (desk.dir.path().join("done"), std::cell::Cell::new(true));
    desk.sync_to(&stick, &tracks, &mut |stage| if stage == "finalizing" { copy_tree(&stick, &done) }, &|| {
        // The last check of the libraries takes a slow stick more than two seconds.
        let ready = || std::fs::read_dir(&stick).unwrap().flatten().any(|entry| entry.file_name().to_string_lossy().starts_with(".rbxport-staging-") && entry.path().join("publication.json").exists());
        if slow.get() && ready() {
            slow.set(false);
            std::thread::sleep(std::time::Duration::from_millis(2300));
        }
        false
    }).unwrap();
    assert!(!slow.get(), "the sync was slowed down");
    for at in 0..=changes(&done).len() {
        let pulled = desk.dir.path().join(format!("pulled{at}"));
        copy_tree(&done, &pulled);
        pull_back(&pulled, at, false);
        rbl_export::recover(&pulled).unwrap_or_else(|e| panic!("pulled after change {at}: {e}"));
        desk.sync_to(&pulled, &tracks, &mut |_| {}, &|| false).unwrap_or_else(|e| panic!("pulled after change {at}: {e}"));
    }
}
