//! A drive that drops out during a sync and is back a moment later. Nothing
//! about its files has changed then, so only the record can tell the next sync
//! that the stick does not have them yet.
#![cfg(unix)]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use fork_common::{analysis, audio, heard, recording};
use rbl_export::cache::PreparationCache;
use rbl_export::{CompatibilityFormat, ExportOptions, ExportReport, Manifest, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Which of a song's files are on the drive.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Drive { Song, AnalysisAndCover, Cover }

#[derive(Clone, Copy, Debug)]
struct Case {
    drive: Drive,
    /// The song is on the stick already and is another recording now.
    replaced: bool,
    /// An AIFF for a stick that takes only WAV.
    converts: bool,
}

struct Desk {
    dir: tempfile::TempDir,
    case: Case,
    /// The one on the drive, and one that stays.
    songs: [SourceTrack; 2],
}

/// The recording, the beat and the cover of a song on the stick.
type Plays = (Option<u32>, Option<u32>, Option<String>);

fn all_of(id: u32) -> Plays {
    (Some(id), Some(id), Some(format!("cover {id}")))
}

impl Desk {
    fn new(case: Case) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["stick", "drive", "library", "other"] { std::fs::create_dir_all(dir.path().join(folder)).unwrap(); }
        let song = |id: u64, sound: &str, analysis: &str, cover: &str| {
            let sound = dir.path().join(sound);
            SourceTrack {
                id, source_path: sound.join(if case.converts { "a.aiff" } else { "a.wav" }), title: format!("Song {id}"), artist: format!("Artist {id}"),
                analysis_source: Some(dir.path().join(analysis).join("ANLZ0000.DAT")), artwork: Some(dir.path().join(cover).join("artwork.jpg")),
                sample_rate: if case.converts { 96_000 } else { 44_100 }, duration_sec: 1, ..Default::default()
            }
        };
        let first = match case.drive {
            Drive::Song => song(1, "drive", "library", "library"),
            Drive::AnalysisAndCover => song(1, "library", "drive", "drive"),
            Drive::Cover => song(1, "library", "library", "drive"),
        };
        let songs = [first, song(2, "other", "other", "other")];
        let desk = Self { dir, case, songs };
        desk.records(0, 1);
        desk.records(1, 9);
        desk
    }

    /// Song `at` becomes recording `id`, with the analysis and the cover made for it.
    fn records(&self, at: usize, id: u32) {
        let song = &self.songs[at];
        std::fs::write(&song.source_path, audio(self.case.converts, id, 1500 + id as usize)).unwrap();
        for (ext, bytes) in analysis(id) { std::fs::write(song.analysis_source.as_ref().unwrap().with_extension(ext), bytes).unwrap(); }
        for size in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] { std::fs::write(song.artwork.as_ref().unwrap().with_file_name(size), format!("cover {id} {size}")).unwrap(); }
    }

    fn drive(&self, here: bool) {
        let (home, away) = (self.dir.path().join("drive"), self.dir.path().join("unplugged"));
        let (from, to) = if here { (away, home) } else { (home, away) };
        if from.exists() { std::fs::rename(from, to).unwrap(); }
    }

    fn stick(&self) -> PathBuf {
        self.dir.path().join("stick")
    }

    /// Syncs, and calls `look` wherever the exporter asks whether to go on.
    fn sync(&self, songs: &[SourceTrack], look: &dyn Fn()) -> rbl_export::Result<ExportReport> {
        self.sync_as(songs, false, look)
    }

    fn sync_as(&self, songs: &[SourceTrack], verify_all: bool, look: &dyn Fn()) -> rbl_export::Result<ExportReport> {
        let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..songs.len()).collect(), ..Default::default() };
        let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
        let cache = PreparationCache::new(self.dir.path().join("cache"));
        let options = ExportOptions { sync: Some(&source), cache: Some(&cache), compatibility: self.case.converts.then_some(CompatibilityFormat::Wav), verify_all, ..Default::default() };
        rbl_export::export_cancellable(&self.stick(), songs, &[list], &[], &options, &mut |_| {}, &|| { look(); false })
    }

    /// The first sync, and then the change that the next one has to bring.
    fn begin(&self) {
        self.sync(if self.case.replaced { &self.songs } else { &self.songs[1..] }, &|| {}).unwrap();
        self.records(0, 2);
    }

    fn plays(&self, id: u64) -> Plays {
        let Some(song) = Manifest::load(&self.stick()).and_then(|record| record.tracks.into_iter().find(|song| song.library_id == id)) else { return (None, None, None) };
        let file = |path: &str| std::fs::read(self.stick().join(path.trim_start_matches('/'))).ok();
        let cover = file(&song.artwork).map(|bytes| String::from_utf8_lossy(&bytes).rsplit_once(' ').unwrap().0.to_owned());
        (file(&song.audio).map(|sound| recording(&sound).unwrap()), file(&format!("{}/ANLZ0000.EXT", song.anlz_dir)).and_then(|bytes| heard(&bytes).unwrap().1), cover)
    }
}

fn said(report: &rbl_export::Result<ExportReport>) -> String {
    match report {
        Ok(report) => format!("up to date {}, warnings {:?}, skipped {:?}, failed {:?}", report.up_to_date, report.warnings.iter().map(|w| w.reason.as_str()).collect::<Vec<_>>(), report.skipped, report.failed),
        Err(error) => format!("stopped, {error}"),
    }
}

fn drops_out(case: Case) {
    let moments = Cell::new(0);
    let desk = Desk::new(case);
    desk.begin();
    desk.sync(&desk.songs, &|| moments.set(moments.get() + 1)).unwrap();
    assert_eq!((desk.plays(1), desk.plays(2)), (all_of(2), all_of(9)));
    let moments = moments.get();

    let wrong = at_each(moments, &[1, 4, usize::MAX], |gone, back| goes_wrong(case, gone, back));
    assert!(wrong.is_empty(), "{case:?}: {} wrong\n{}", wrong.len(), wrong.join("\n"));
}

/// Tries a drive that is gone at each of `moments`, and back so many later.
fn at_each(moments: usize, back: &[usize], goes_wrong: impl Fn(usize, usize) -> Option<String> + Sync) -> Vec<String> {
    let cases: Vec<_> = (1..=moments).flat_map(|gone| back.iter().map(move |after| (gone, gone.saturating_add(*after)))).collect();
    let (next, wrong) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    // A sync mostly waits for the disk.
    std::thread::scope(|threads| for _ in 0..8 {
        threads.spawn(|| while let Some(&(gone, back)) = cases.get(next.fetch_add(1, Ordering::Relaxed)) {
            if let Some(fault) = goes_wrong(gone, back) { wrong.lock().unwrap().push(format!("gone at {gone} of {moments}, back at {back}: {fault}")); }
        });
    });
    let mut wrong = wrong.into_inner().unwrap();
    wrong.sort();
    eprintln!("{} of {} wrong", wrong.len(), cases.len());
    wrong
}

/// What is wrong with a sync whose drive is gone from one moment to the other, or with the two after it.
fn goes_wrong(case: Case, gone: usize, back: usize) -> Option<String> {
    let desk = Desk::new(case);
    desk.begin();
    let before = desk.plays(1);
    let now = Cell::new(0);
    let first = desk.sync(&desk.songs, &|| {
        now.set(now.get() + 1);
        if now.get() == gone { desk.drive(false); }
        if now.get() == back { desk.drive(true); }
    });
    desk.drive(true);
    let then = desk.plays(1);
    let next = desk.sync(&desk.songs, &|| {});
    let now = desk.plays(1);
    let last = desk.sync(&desk.songs, &|| {});
    let named = |report: &rbl_export::Result<ExportReport>| report.as_ref().map_or(true, |r| !(r.warnings.is_empty() && r.skipped.is_empty() && r.failed.is_empty()));
    let mut faults = Vec::new();
    // A cover that is away from before the sync's first look, at the fourth moment, until its end is
    // not named: a library can have many songs that lost theirs.
    let never_there = case.drive == Drive::Cover && gone < 4 && back == usize::MAX;
    if then != all_of(2) && !named(&first) && !never_there { faults.push("nobody was told"); }
    // The whole song as it was, or the new one, but never a new recording with old cues.
    if then.0 == Some(2) && then.1 == Some(1) || then.0 == Some(1) && then.1 == Some(2) { faults.push("the cues of another recording"); }
    if case.replaced && then.0.is_none() { faults.push("it took the song off the stick"); }
    if first.is_err() && then != before { faults.push("it stopped and still changed the stick"); }
    if now != all_of(2) { faults.push("the next sync does not bring it"); }
    if next.is_err() || named(&next) { faults.push("the next sync complains"); }
    if !last.as_ref().is_ok_and(|report| report.up_to_date) { faults.push("it never comes to rest"); }
    if desk.plays(2) != all_of(9) { faults.push("the other song suffered"); }
    (!faults.is_empty()).then(|| format!("{}. The sync: {}, plays {then:?}. The next one: {}, plays {now:?}. The one after it: {}", faults.join(", "), said(&first), said(&next), said(&last)))
}

#[test]
fn a_replaced_song_arrives_with_the_next_sync() {
    drops_out(Case { drive: Drive::Song, replaced: true, converts: false });
}

#[test]
fn a_new_song_arrives_with_the_next_sync() {
    drops_out(Case { drive: Drive::Song, replaced: false, converts: false });
}

#[test]
fn a_replaced_song_that_is_converted_arrives_with_the_next_sync() {
    drops_out(Case { drive: Drive::Song, replaced: true, converts: true });
}

#[test]
fn a_new_song_that_is_converted_arrives_with_the_next_sync() {
    drops_out(Case { drive: Drive::Song, replaced: false, converts: true });
}

#[test]
fn the_analysis_and_cover_of_a_replaced_song_arrive_with_the_next_sync() {
    drops_out(Case { drive: Drive::AnalysisAndCover, replaced: true, converts: false });
}

#[test]
fn the_analysis_and_cover_of_a_new_song_arrive_with_the_next_sync() {
    drops_out(Case { drive: Drive::AnalysisAndCover, replaced: false, converts: false });
}

#[test]
fn the_cover_of_a_replaced_song_arrives_with_the_next_sync() {
    drops_out(Case { drive: Drive::Cover, replaced: true, converts: false });
}

#[test]
fn the_cover_of_a_new_song_arrives_with_the_next_sync() {
    drops_out(Case { drive: Drive::Cover, replaced: false, converts: false });
}

/// A file that nobody can play, or that stays closed to us, is no work for every sync after.
#[test]
fn a_song_that_cannot_be_read_is_tried_again_when_that_changes() {
    for (replaced, closed) in [(false, false), (true, false), (false, true), (true, true)] {
        let desk = Desk::new(Case { drive: Drive::Song, replaced, converts: true });
        desk.begin();
        let file = desk.songs[0].source_path.clone();
        let mode = |mode| std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        if closed { mode(0o000) } else { std::fs::write(&file, vec![7; 4096]).unwrap(); }
        if closed && std::fs::File::open(&file).is_ok() { continue; } // This is root, who opens everything.
        let story = |report: &rbl_export::Result<ExportReport>| format!("replaced {replaced}, closed {closed}: {}, plays {:?}", said(report), desk.plays(1));
        let before = desk.plays(1);
        let first = desk.sync(&desk.songs, &|| {});
        assert!(first.as_ref().is_ok_and(|r| !r.up_to_date && r.failed.len() + r.warnings.len() == 1), "{}", story(&first));
        assert_eq!(desk.plays(1), before, "{}", story(&first));
        let next = desk.sync(&desk.songs, &|| {});
        assert!(next.as_ref().is_ok_and(|r| r.up_to_date), "{}", story(&next));
        // Its analysis and cover have been there all along.
        if closed { mode(0o644) } else { std::fs::write(&file, audio(true, 2, 1502)).unwrap(); }
        let last = desk.sync(&desk.songs, &|| {});
        assert!(last.as_ref().is_ok_and(|r| r.failed.is_empty() && r.warnings.is_empty()), "{}", story(&last));
        assert_eq!(desk.plays(1), all_of(2), "{}", story(&last));
        assert_eq!(desk.plays(2), all_of(9));
    }
}

/// An older build recorded a song that never came as if it had. Nothing in
/// that record tells, but a full check looks at the songs themselves.
#[test]
fn a_full_check_brings_a_song_that_an_older_build_left_behind() {
    for replaced in [false, true] {
        let desk = Desk::new(Case { drive: Drive::Song, replaced, converts: false });
        desk.begin();
        desk.drive(false);
        desk.sync(&desk.songs, &|| {}).unwrap();
        desk.drive(true);
        let mut record = Manifest::load(&desk.stick()).unwrap();
        let file = &desk.songs[0].source_path;
        record.generation.as_mut().unwrap().inputs.insert(file.to_string_lossy().into_owned(), rbl_export::incremental::revision_fresh(file).unwrap());
        record.save(&desk.stick()).unwrap();
        assert!(desk.sync(&desk.songs, &|| {}).unwrap().up_to_date, "the older build's fault");
        let checked = desk.sync_as(&desk.songs, true, &|| {});
        assert_eq!(desk.plays(1), all_of(2), "replaced {replaced}: {}", said(&checked));
        assert!(desk.sync(&desk.songs, &|| {}).unwrap().up_to_date);
    }
}

/// Nothing about the song has changed, so its copy on the stick is still the right one.
#[test]
fn a_song_that_comes_back_as_it_was_is_not_written_again() {
    for converts in [false, true] {
        let ready = || {
            let desk = Desk::new(Case { drive: Drive::Song, replaced: true, converts });
            desk.sync(&desk.songs, &|| {}).unwrap();
            // Another song gives the sync something to do.
            desk.records(1, 8);
            desk
        };
        let copy = |desk: &Desk| {
            let song = Manifest::load(&desk.stick()).unwrap().tracks.into_iter().find(|song| song.library_id == 1)?;
            let meta = std::fs::metadata(desk.stick().join(song.audio.trim_start_matches('/'))).unwrap();
            Some((song.audio, meta.modified().unwrap(), std::os::unix::fs::MetadataExt::ino(&meta)))
        };
        let moments = Cell::new(0);
        let desk = ready();
        desk.sync(&desk.songs, &|| moments.set(moments.get() + 1)).unwrap();
        let wrong = at_each(moments.get(), &[1, 4, usize::MAX], |gone, back| {
            let desk = ready();
            let before = copy(&desk);
            let now = Cell::new(0);
            let first = desk.sync(&desk.songs, &|| {
                now.set(now.get() + 1);
                if now.get() == gone { desk.drive(false); }
                if now.get() == back { desk.drive(true); }
            });
            desk.drive(true);
            let then = copy(&desk);
            let next = desk.sync(&desk.songs, &|| {});
            let after = copy(&desk);
            let last = desk.sync(&desk.songs, &|| {});
            let right = before.is_some() && then == before && after == before && next.is_ok() && last.as_ref().is_ok_and(|r| r.up_to_date) && desk.plays(1) == all_of(1) && desk.plays(2) == all_of(8);
            (!right).then(|| format!("{before:?}, then {then:?}, then {after:?}. The sync: {}. The next one: {}. The one after it: {}", said(&first), said(&next), said(&last)))
        });
        assert!(wrong.is_empty(), "converts {converts}: {}", wrong.join("\n"));
    }
}
