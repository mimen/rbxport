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
        // `STICKS` is a folder on a disk image, to try another kind of disk.
        let dir = std::env::var_os("STICKS").map_or_else(tempfile::tempdir, tempfile::tempdir_in).unwrap();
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

/// Pairs of names that are one file on some disks and two on others.
const SPELLINGS: [(&str, &str); 12] = [
    ("\u{131}stanbul", "ISTANBUL"), ("\u{131}stanbul", "istanbul"), ("\u{130}stanbul", "istanbul"), ("σας", "σασ"), ("ΣΑΣ", "σασ"), ("straße", "STRASSE"),
    ("ſong", "song"), ("\u{b5}s", "\u{3bc}s"), ("ﬁn", "fin"), ("\u{212a}elvin", "kelvin"), ("Zo\u{eb}", "Zoe\u{308}"), ("Ann", "ANN"),
];

/// Songs whose file or artist gets the other spelling, and second songs that
/// may take the first one. No song is without its own file after any sync.
/// Every pair has an album of its own, so one stick has them all.
#[test]
fn a_name_that_only_changes_its_spelling_keeps_its_song() {
    let pairs: Vec<_> = SPELLINGS.into_iter().chain(SPELLINGS.map(|(one, other)| (other, one))).collect();
    let mut wrong = Vec::new();
    for artist in [false, true] {
        for (taken, stays) in [(false, false), (true, false), (true, true)] {
            let desk = Desk::new();
            let songs = |first: u32, second: bool| -> Vec<SourceTrack> {
                pairs.iter().zip(first..).map(|((one, other), id)| {
                    let name = if second { other } else { one };
                    let mut song = if artist { desk.song(id, name, "same.wav") } else { desk.song(id, "Ann", &format!("{name}.wav")) };
                    song.album = format!("Album {}", id % 100);
                    song
                }).collect()
            };
            let case = format!("artist: {artist}, taken by another song: {taken}, the first keeps its name: {stays}");
            // The steps are read as a Mac's disk names files, and another disk may take fewer names for one.
            let sync = |songs: &[SourceTrack]| if std::env::var_os("STICKS").is_some() { desk.sync_to(&desk.stick(), songs, &mut |_| {}, &|| false).map_err(|e| e.to_string()) } else { desk.watched(songs) }
                .unwrap_or_else(|e| panic!("{case}: {e}"));
            sync(&songs(100, false));
            let mut now = songs(100, !stays);
            if taken { now.extend(songs(200, stays)); }
            sync(&now);
            if !sync(&now).up_to_date { wrong.push(format!("{case}: the sync after it found something to do")); }
            let files = tree(&desk.stick()).keys().filter(|path| path.starts_with("Contents/") && !path.contains("/._")).count();
            if files != now.len() { wrong.push(format!("{case}: {files} files for {} songs", now.len())); }
            for song in Manifest::load(&desk.stick()).unwrap().tracks {
                let plays = std::fs::read(desk.stick().join(song.audio.trim_start_matches('/'))).map_err(|e| e.to_string()).and_then(|sound| recording(&sound));
                if plays != Ok(song.library_id as u32) { wrong.push(format!("{case}: song {} of {:?} at {} plays {plays:?}", song.library_id, pairs[song.library_id as usize % 100], song.audio)); }
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong\n{}", wrong.len(), wrong.join("\n"));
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

/// What happens to a song while the drive it is on is unplugged.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Meanwhile { Nothing, NewCue, NewGrid, Replaced, ReplacedAndAnalysed }

fn cue(time_ms: u32) -> Option<Vec<rbl_anlz::cues::ExportCue>> {
    let plain = r#"{"kind":0,"time_ms":0,"loop_time_ms":null,"color_id":0,"color_code":0,"comment":"","active_loop":false,"loop_numerator":0,"loop_denominator":0}"#;
    Some(vec![rbl_anlz::cues::ExportCue { time_ms, ..serde_json::from_str(plain).unwrap() }])
}

/// One song, whose file goes away and comes back.
struct Trip { desk: Desk, song: SourceTrack, home: PathBuf, away: PathBuf }

impl Trip {
    fn new() -> Self {
        let desk = Desk::new();
        let song = SourceTrack { cues: cue(501), ..desk.song(1, "Ann", "a.wav") };
        let (home, away) = (song.source_path.clone(), song.source_path.with_file_name("away"));
        Self { desk, song, home, away }
    }

    fn leaves(&self) {
        std::fs::rename(&self.home, &self.away).unwrap();
    }

    fn returns(&self) {
        std::fs::rename(&self.away, &self.home).unwrap();
    }

    fn meets(&mut self, what: Meanwhile) {
        if matches!(what, Meanwhile::Replaced | Meanwhile::ReplacedAndAnalysed) {
            std::fs::write(&self.away, audio(false, 2, 1502)).unwrap();
        }
        if matches!(what, Meanwhile::NewGrid | Meanwhile::ReplacedAndAnalysed) {
            for (ext, bytes) in analysis(2) { std::fs::write(self.home.with_file_name(format!("ANLZ0000.{ext}")), bytes).unwrap(); }
        }
        if matches!(what, Meanwhile::NewCue | Meanwhile::ReplacedAndAnalysed) {
            self.song.cues = cue(502);
        }
    }

    fn sync(&self) -> ExportReport {
        self.desk.sync_to(&self.desk.stick(), std::slice::from_ref(&self.song), &mut |_| {}, &|| false).unwrap()
    }

    /// The recording, the beat and the cue on the stick.
    fn heard(&self) -> (u32, Option<u32>, Option<u32>) {
        let track = Manifest::load(&self.desk.stick()).unwrap().tracks[0].clone();
        let file = self.desk.stick().join(track.anlz_dir.trim_start_matches('/')).join("ANLZ0000.EXT");
        let (beat, cue) = std::fs::read(file).ok().map_or((None, None), |bytes| { let heard = fork_common::heard(&bytes).unwrap(); (heard.1, heard.2) });
        (self.desk.plays()[0].2, beat, cue)
    }
}

fn warned(report: &ExportReport) -> Vec<&str> {
    report.warnings.iter().map(|warning| warning.reason.as_str()).collect()
}

/// The stick keeps what it has while the file is away, and has all of the
/// library's as soon as it is back.
#[test]
fn a_song_that_was_away_comes_back_with_what_the_library_made_of_it() {
    let mut wrong = Vec::new();
    for syncs_away in [1, 2] {
        for (what, then, warnings) in [
            (Meanwhile::Nothing, (1, Some(1), Some(501)), vec![]),
            (Meanwhile::NewCue, (1, Some(1), Some(502)), vec![]),
            (Meanwhile::NewGrid, (1, Some(2), Some(501)), vec![]),
            (Meanwhile::Replaced, (2, None, None), vec!["analysis-stale"]),
            (Meanwhile::ReplacedAndAnalysed, (2, Some(2), Some(502)), vec![]),
        ] {
            let mut trip = Trip::new();
            let mut same = |when: &str, is: String, should: String| if is != should { wrong.push(format!("{what:?}, {syncs_away} syncs away, {when}: {is}, and not {should}")); };
            trip.sync();
            trip.leaves();
            for sync in 1..=syncs_away {
                if sync == syncs_away { trip.meets(what); }
                trip.sync();
                same("away", format!("{:?}", trip.heard()), format!("{:?}", (1, Some(1), Some(501))));
                same("a repeated sync while it is away", format!("{}", trip.sync().up_to_date), "true".into());
            }
            trip.returns();
            let back = trip.sync();
            same("back", format!("{:?} {:?}", trip.heard(), warned(&back)), format!("{then:?} {warnings:?}"));
            if what == Meanwhile::Nothing {
                same("copied again", format!("{:?}", (back.bytes_copied, back.tracks_updated, back.analysis_files, back.artwork_files)), "(0, 0, 0, 0)".into());
            }
            same("the sync after it", format!("{} {:?}", trip.sync().up_to_date, trip.heard()), format!("true {then:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A record written before that fix says the stick has the new analysis. No
/// sync can tell that it does not, so the song is still left without one. It
/// gets it with its next cue, or when it is analysed again.
#[test]
fn a_song_an_older_build_left_without_its_analysis_gets_it_with_the_next_cue() {
    let mut trip = Trip::new();
    trip.sync();
    trip.leaves();
    trip.meets(Meanwhile::ReplacedAndAnalysed);
    trip.sync();
    let record = Manifest::path(&trip.desk.stick());
    let mut said: serde_json::Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    for file in ["ANLZ0000.DAT", "ANLZ0000.EXT"].map(|name| trip.home.with_file_name(name)) {
        said["generation"]["inputs"][file.to_str().unwrap()] = serde_json::to_value(rbl_export::incremental::revision(&file).unwrap()).unwrap();
    }
    std::fs::write(&record, serde_json::to_vec_pretty(&said).unwrap()).unwrap();
    trip.returns();
    assert_eq!((warned(&trip.sync()), trip.heard()), (vec!["analysis-stale"], (2, None, None)));
    assert_eq!((trip.sync().up_to_date, trip.heard()), (true, (2, None, None)));
    trip.song.cues = cue(503);
    assert_eq!((warned(&trip.sync()), trip.heard()), (vec![], (2, Some(2), Some(503))));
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
