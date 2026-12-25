//! After a pull, one more sync gives the stick the sync that was pulled would
//! have given, also when recovery has to say that a file was lost.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

#[allow(dead_code)]
mod fork_common;

use fork_common::{analysis, audio, changes, copy_tree, legacy, on_disk, one_library, pull_back, recording, tree, write_in_log, Row, JOURNAL};
use rbl_export::{ExportOptions, ExportReport, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Gives a song a cover, in the sizes a library keeps.
fn paint(folder: &Path, look: &str) {
    for size in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] { std::fs::write(folder.join(size), format!("{look} {size}")).unwrap(); }
}

fn song(library: &Path, id: u32, artist: &str) -> SourceTrack {
    let folder = library.join(id.to_string());
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("song.wav"), audio(false, id, 1500 + id as usize)).unwrap();
    paint(&folder, &format!("cover {id}"));
    for (ext, bytes) in analysis(id) { std::fs::write(folder.join(format!("ANLZ0000.{ext}")), bytes).unwrap(); }
    SourceTrack {
        artwork: Some(folder.join("artwork.jpg")), id: u64::from(id), source_path: folder.join("song.wav"), title: format!("Song {id}"), artist: artist.into(), album: "Album".into(),
        analysis_source: Some(folder.join("ANLZ0000.DAT")), sample_rate: 44_100, duration_sec: 1, ..Default::default()
    }
}

fn sync(stick: &Path, tracks: &[SourceTrack], look: &mut dyn FnMut(&str)) -> rbl_export::Result<ExportReport> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    // It leaves a WAV as it is.
    let options = ExportOptions { sync: Some(&source), compatibility: Some(rbl_export::CompatibilityFormat::Wav), ..Default::default() };
    rbl_export::export_with_options(stick, tracks, &[list], &[], &options, &mut |p| look(p.stage))
}

/// The songs, cues and covers on a stick: all but the libraries and rbxport's own files, whose ids and times differ from sync to sync.
fn media(stick: &Path) -> BTreeMap<String, Vec<u8>> {
    tree(stick).into_iter().filter(|(path, _)| !path.starts_with(".rbxport-") && !path.contains("/rekordbox/") && !path.contains("/rbxport/")).collect()
}

struct Case {
    dir: tempfile::TempDir,
    before: Vec<SourceTrack>,
    after: Vec<SourceTrack>,
}

impl Case {
    /// Three songs, of which one goes, one gets another artist and with it a new name, and one gets another cover. A new one comes.
    /// `done` is the stick with every change made and none verified, `twin` the one whose sync was not pulled.
    fn new() -> Self {
        Self::with(false, |_| {})
    }

    /// As [`Self::new`], with something done to the stick between its two syncs. The song that gets a new name is one
    /// that has to be `converted`, or not.
    fn with(converted: bool, between: impl FnOnce(&Path)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (library, stick) = (dir.path().join("library"), dir.path().join("stick"));
        std::fs::create_dir_all(&stick).unwrap();
        let mut before = [song(&library, 1, "Ann"), song(&library, 2, "Ann"), song(&library, 3, "Ann")];
        if converted {
            before[0].source_path.set_extension("aiff");
            std::fs::write(&before[0].source_path, audio(true, 1, 96_000)).unwrap();
        }
        sync(&stick, &before, &mut |_| {}).unwrap();
        assert!(tree(&stick).keys().all(|path| ["Contents/", "PIONEER/", ".rbxport-"].iter().any(|start| path.starts_with(start))), "nothing else is on the stick: {:?}", tree(&stick).keys());
        between(&stick);
        paint(&library.join("2"), "another cover 2");
        let after = vec![SourceTrack { artist: "Zoe".into(), ..before[0].clone() }, before[1].clone(), song(&library, 4, "Bob")];
        copy_tree(&stick, &dir.path().join("before"));
        let done = dir.path().join("done");
        sync(&stick, &after, &mut |stage| if stage == "finalizing" { copy_tree(&stick, &done) }).unwrap();
        assert!(media(&stick).values().any(|bytes| bytes.starts_with(b"another cover 2")) && !media(&stick).values().any(|bytes| bytes.starts_with(b"cover 2")), "the cover changed");
        assert_eq!(renamed(&stick).is_some_and(|path| path.to_string_lossy().to_lowercase().contains("-rbx-cdj-")), converted);
        std::fs::rename(&stick, dir.path().join("twin")).unwrap();
        Self { dir, before: before.to_vec(), after }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// The stick on its way back, with the previous file of the song that got a new name taken off it by the pull.
    fn without_the_renamed_song(&self, name: &str) -> PathBuf {
        let stick = self.at(name);
        copy_tree(&self.at("done"), &stick);
        std::fs::write(stick.join(JOURNAL).join(".rollback"), b"1").unwrap();
        let old = changes(&stick).into_iter().map(|change| change.path).find(|path| path.contains("Ann") && !self.at("twin").join(path).exists() && media(&self.at("before"))[&on_disk(path)] == audio(false, 1, 1501)).unwrap();
        std::fs::remove_file(stick.join(JOURNAL).join(".previous").join(&old)).unwrap();
        stick
    }
}

#[test]
fn one_more_sync_after_a_pull_at_any_step_gives_the_same_stick() {
    let case = Case::new();
    let twin = media(&case.at("twin"));
    for at in 0..=changes(&case.at("done")).len() {
        for half in [false, true] {
            let stick = case.at(&format!("pulled {at} {half}"));
            copy_tree(&case.at("done"), &stick);
            pull_back(&stick, at, half);
            let report = sync(&stick, &case.after, &mut |_| {}).unwrap_or_else(|error| panic!("pulled after change {at}, half {half}: {error}"));
            assert!(report.verified);
            assert_eq!(media(&stick).keys().collect::<Vec<_>>(), twin.keys().collect::<Vec<_>>(), "pulled after change {at}, half {half}");
            assert!(media(&stick) == twin, "pulled after change {at}, half {half}: other bytes");
        }
    }
}

#[test]
fn a_song_that_recovery_lost_is_written_again_by_the_same_sync() {
    let case = Case::new();
    let stick = case.without_the_renamed_song("lost");
    let error = { let other = case.without_the_renamed_song("lost too"); rbl_export::recover(&other).unwrap_err() };
    assert!(error.to_string().starts_with("The previous library is back, without Contents/"), "{error}");
    let report = sync(&stick, &case.after, &mut |_| {}).unwrap();
    assert!(report.verified);
    assert!(media(&stick) == media(&case.at("twin")), "one sync, and the stick is the twin");
}

#[test]
fn a_lost_song_whose_file_is_away_is_named_in_the_report() {
    let case = Case::new();
    let stick = case.without_the_renamed_song("lost");
    std::fs::rename(&case.after[0].source_path, case.at("away.wav")).unwrap();
    match sync(&stick, &case.after, &mut |_| {}) {
        Ok(report) => {
            let told = format!("{:?} {:?} {:?}", report.skipped, report.failed, report.warnings);
            assert!(told.contains("Song 1"), "{told}");
        }
        Err(error) => assert!(error.to_string().contains("Song 1"), "{error}"),
    }
    std::fs::rename(case.at("away.wav"), &case.after[0].source_path).unwrap();
    sync(&stick, &case.after, &mut |_| {}).unwrap();
    assert!(media(&stick) == media(&case.at("twin")), "and it comes back with its file");
}

/// The journal as an older version wrote it, which says nothing of the files it replaces.
fn as_before(journal: &Path) {
    let record = journal.join("publication.json");
    let mut entries: Vec<serde_json::Map<String, serde_json::Value>> = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    for entry in &mut entries { entry.retain(|field, _| ["path", "present", "had_target", "exact"].contains(&field.as_str())); }
    let time = record.metadata().unwrap().modified().unwrap();
    std::fs::write(&record, serde_json::to_vec(&entries).unwrap()).unwrap();
    std::fs::File::options().write(true).open(&record).unwrap().set_modified(time).unwrap();
}

/// A journal of an older version doesn't say what it replaces. When a pull took a cover's previous file and its image, the one
/// in its place may be either, and so may none of them be there: the sync writes what the library has.
#[test]
fn a_cover_that_an_older_journal_lost_is_written_by_the_same_sync() {
    let case = Case::new();
    let twin = media(&case.at("twin"));
    let steps = changes(&case.at("done"));
    let covers: Vec<usize> = (0..steps.len()).filter(|at| steps[*at].path.contains("/Artwork/") && case.at("done").join(JOURNAL).join(".previous").join(&steps[*at].path).exists()).collect();
    assert!(covers.len() > 1, "{steps:?}");
    // Two of the sizes of one cover.
    for at in covers.into_iter().take(2) { for done in [at + 1, steps.len()] { for there in ["old", "new", "none"] { for tried in [false, true] {
        let said = format!("{} lost after change {done}, {there} in its place, tried by the older version: {tried}", steps[at].path);
        let stick = case.at(&said.replace('/', " "));
        copy_tree(&case.at("done"), &stick);
        pull_back(&stick, done, false);
        let journal = stick.join(JOURNAL);
        as_before(&journal);
        let (target, previous) = (stick.join(&steps[at].path), journal.join(".previous").join(&steps[at].path));
        match there { "old" => std::fs::rename(&previous, &target).unwrap(), "new" => std::fs::remove_file(&previous).unwrap(), _ => { std::fs::remove_file(&previous).unwrap(); std::fs::remove_file(&target).unwrap(); } }
        if tried { std::fs::write(journal.join(".incomplete"), &steps[at].path).unwrap(); }
        let report = sync(&stick, &case.after, &mut |_| {}).unwrap_or_else(|error| panic!("{said}: {error}"));
        assert!(report.verified && media(&stick) == twin, "{said}: not the twin");
        plays(&stick, &case.after);
        std::fs::remove_dir_all(&stick).unwrap();
    } } } }
}

const LIBRARIES: [&str; 2] = ["PIONEER/rekordbox/exportLibrary.db", "PIONEER/rekordbox/export.pdb"];
const RECORD: &str = "PIONEER/rbxport/manifest.json";

/// All that is on a stick, with the time of each file and folder.
fn everything(stick: &Path) -> BTreeMap<PathBuf, (std::time::SystemTime, Option<Vec<u8>>)> {
    let (mut all, mut folders) = (BTreeMap::new(), vec![stick.to_owned()]);
    while let Some(folder) = folders.pop() {
        all.insert(folder.clone(), (folder.metadata().unwrap().modified().unwrap(), None));
        for entry in std::fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().path()) {
            if entry.is_dir() { folders.push(entry); } else { all.insert(entry.clone(), (entry.metadata().unwrap().modified().unwrap(), Some(std::fs::read(&entry).unwrap()))); }
        }
    }
    all
}

/// Every change made, but the previous file of `path` never came to the journal, and a new song is gone.
fn without(case: &Case, name: &str, path: &str) -> PathBuf {
    let stick = case.at(name);
    copy_tree(&case.at("done"), &stick);
    std::fs::remove_file(stick.join(JOURNAL).join(".previous").join(path)).unwrap();
    let new = media(&stick).into_keys().find(|path| path.to_lowercase().starts_with("contents/bob/")).unwrap();
    std::fs::remove_file(stick.join(new)).unwrap();
    stick
}

/// Whether the library in place is the old one or the new one, nothing tells. The stick went back around it, no later sync got
/// past "changed on the USB", and the journal was gone.
#[test]
fn a_library_that_an_older_journal_lost_refuses_the_sync_and_nothing_on_the_stick_changes() {
    let case = Case::new();
    for path in [LIBRARIES[0], LIBRARIES[1], RECORD] {
        let stick = without(&case, &path.replace('/', " "), path);
        as_before(&stick.join(JOURNAL));
        let before = everything(&stick);
        for turn in 1..=2 {
            let said = sync(&stick, &case.after, &mut |_| {}).unwrap_err().to_string();
            assert!(said.contains("format the USB, which erases everything on it") && said.contains(path), "{path}, sync {turn}: {said}");
            assert!(everything(&stick) == before, "{path}, sync {turn}: the stick changed");
        }
    }
}

/// A drive that ignores a flush can lose the copy of the previous library. A journal of ours says that the one in place is
/// the new one, so it goes, and the same recovery that says so lets the next sync write it.
#[test]
fn a_library_whose_previous_one_is_lost_is_written_again() {
    for log in [false, true] {
        let case = Case::with(false, |stick| if log { write_in_log(stick, "update content set djPlayCount = 7;") });
        for path in [LIBRARIES[0], LIBRARIES[1], RECORD] {
            let stick = without(&case, &path.replace('/', " "), path);
            let first = sync(&stick, &case.after, &mut |_| {});
            if let Err(error) = &first { assert!(error.to_string().to_lowercase().starts_with("missing publication image contents/bob/"), "{path}, log {log}: {error}"); }
            let report = first.or_else(|_| sync(&stick, &case.after, &mut |_| {})).unwrap_or_else(|error| panic!("{path}, log {log}: {error}"));
            assert!(report.verified && report.failed.is_empty(), "{path}, log {log}: {report:?}");
            // Without its record a sync takes no song off a stick, nor out of its libraries.
            let left = case.before[2..].iter().filter(|_| path == RECORD);
            plays(&stick, &case.after.iter().chain(left).cloned().collect::<Vec<_>>());
            let (now, twin) = (media(&stick), media(&case.at("twin")));
            // Nor does it know the number a cover had, so that can be another one.
            let missing: Vec<_> = twin.iter().filter(|(at, bytes)| if path == RECORD { !now.values().any(|one| one == *bytes) } else { now.get(*at) != Some(bytes) }).map(|(at, _)| at).collect();
            assert!(missing.is_empty() && (path == RECORD || now.len() == twin.len()), "{path}, log {log}: without {missing:?}, with {:?}", now.keys().filter(|at| !twin.contains_key(*at)).collect::<Vec<_>>());
            assert!(!stick.join(JOURNAL).exists());
            sync(&stick, &case.after, &mut |_| {}).unwrap();
        }
    }
}

/// Rekordbox changes a library half a minute after the sync: play counts in the one, the count of changes in the other.
/// A change to a song itself stops the next sync until it is imported, pull or not.
fn rekordbox_writes(stick: &Path, library: &str) {
    let at = stick.join(library);
    if library == LIBRARIES[0] {
        let file = stick.with_extension("db");
        std::fs::copy(&at, &file).unwrap();
        let db = rbl_onelibrary::playlists::open_read_write(&file).unwrap();
        db.execute_batch("update content set djPlayCount = 7; pragma wal_checkpoint(truncate);").unwrap();
        drop(db);
        std::fs::write(&at, std::fs::read(&file).unwrap()).unwrap();
    } else {
        let mut bytes = std::fs::read(&at).unwrap();
        bytes[20] = bytes[20].wrapping_add(1);
        std::fs::write(&at, bytes).unwrap();
    }
    std::fs::File::options().write(true).open(&at).unwrap().set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(30)).unwrap();
}

/// Each library lists these songs and no other, and each name it lists plays that very song.
fn plays(stick: &Path, tracks: &[SourceTrack]) {
    let read = |path: &str| std::fs::read(stick.join(path.trim_start_matches('/')));
    let want: std::collections::BTreeSet<String> = tracks.iter().map(|track| track.title.clone()).collect();
    let rows: [Vec<Row>; 2] = [one_library(&read(LIBRARIES[0]).unwrap(), read(&format!("{}-wal", LIBRARIES[0])).ok().as_deref()).unwrap().0, legacy(&read(LIBRARIES[1]).unwrap()).unwrap()];
    for rows in rows {
        assert_eq!((rows.len(), rows.iter().map(|row| row.title.clone()).collect::<std::collections::BTreeSet<_>>()), (want.len(), want.clone()));
        for row in rows { assert_eq!(format!("Song {}", recording(&read(&row.path).unwrap()).unwrap()), row.title, "{}", row.path); }
    }
}

/// All times on the stick are an hour off, as those of a FAT32 stick are in another time zone.
fn an_hour_off(stick: &Path) {
    for path in tree(stick).into_keys() {
        let file = std::fs::File::options().write(true).open(stick.join(path)).unwrap();
        let time = file.metadata().unwrap().modified().unwrap();
        file.set_modified(time - std::time::Duration::from_secs(3600)).unwrap();
    }
}

/// The song with a new name, where a stick has it under that name.
fn renamed(stick: &Path) -> Option<PathBuf> {
    media(stick).into_keys().find(|path| path.to_lowercase().starts_with("contents/zoe/")).map(|path| stick.join(path))
}

/// Rekordbox writes a tag to that song and leaves its time as it was. It returns what the file has now.
fn tagged(stick: &Path) -> Option<Vec<u8>> {
    let song = renamed(stick)?;
    let time = std::fs::metadata(&song).unwrap().modified().unwrap();
    let mut bytes = std::fs::read(&song).unwrap();
    bytes.extend(b"LIST\x04\0\0\0INFO");
    std::fs::write(&song, &bytes).unwrap();
    std::fs::File::options().write(true).open(&song).unwrap().set_modified(time).unwrap();
    Some(bytes)
}

/// Recovery leaves the songs of both sets when it can't tell which of them a library lists that rekordbox changed
/// after the pull. They may take room, and no more than that.
#[test]
fn songs_kept_for_a_library_rekordbox_changed_never_stand_in_the_way_of_a_later_sync() {
    kept_for_a_changed_library(false, &|_| {}, &|_| {});
}

#[test]
fn a_converted_song_kept_for_a_library_rekordbox_changed_never_stands_in_the_way_of_a_later_sync() {
    kept_for_a_changed_library(true, &|_| {}, &|_| {});
}

#[test]
fn songs_kept_for_a_library_rekordbox_changed_are_found_in_another_time_zone() {
    kept_for_a_changed_library(false, &|_| {}, &an_hour_off);
    kept_for_a_changed_library(false, &an_hour_off, &|_| {});
}

/// What a player adds to a library stays, though its clock was never set.
#[test]
fn songs_kept_for_a_library_a_player_without_a_clock_changed_never_stand_in_the_way_of_a_later_sync() {
    let start = std::time::SystemTime::now();
    kept_for_a_changed_library(false, &|stick| for library in LIBRARIES.map(|library| stick.join(library)) {
        // Only what `rekordbox_writes` wrote has a time after this.
        if library.metadata().unwrap().modified().unwrap() < start + std::time::Duration::from_secs(29) { continue; }
        std::fs::File::options().write(true).open(library).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000)).unwrap();
    }, &|_| {});
}

/// A file under the song's new name with another length is not our copy, whatever its time says. The sync leaves it as it
/// is and goes on, also where a library lists it.
#[test]
fn a_song_rekordbox_tagged_under_its_new_name_is_not_taken_for_ours() {
    let case = Case::new();
    let steps = changes(&case.at("done"));
    let first = steps.iter().position(|change| change.path.ends_with("exportLibrary.db")).unwrap();
    let last = steps.iter().position(|change| change.path.ends_with("manifest.json")).unwrap();
    let mut seen = 0;
    for at in first..=last {
        let said = format!("pulled after change {at}");
        let stick = case.at(&said);
        copy_tree(&case.at("done"), &stick);
        pull_back(&stick, at, false);
        LIBRARIES.iter().for_each(|library| rekordbox_writes(&stick, library));
        rbl_export::before_sync(&stick, None).unwrap();
        let Some(theirs) = tagged(&stick) else { continue };
        // A song that is in the record is written again, as on any stick.
        if std::fs::read_to_string(stick.join("PIONEER/rbxport/manifest.json")).unwrap().to_lowercase().contains("contents/zoe/") { continue; }
        seen += 1;
        for turn in 1..=2 {
            let report = sync(&stick, &case.after, &mut |_| {}).unwrap_or_else(|error| panic!("{said}, sync {turn}: {error}"));
            assert!(report.verified && report.failed.is_empty(), "{said}, sync {turn}: {report:?}");
            plays(&stick, &case.after);
            assert!(tree(&stick).into_values().any(|bytes| bytes == theirs), "{said}, sync {turn}: the tagged file is gone");
            assert!(turn == 1 || (report.reused, report.bytes_copied) == (case.after.len(), 0), "{said}: the second sync writes songs again: {report:?}");
        }
    }
    assert!(seen > 1, "{seen} pulls left the song under its new name");
}

/// Another program gives the file of Song 1 another name, on the stick and in both libraries, and does `more` to them.
fn named_otherwise(stick: &Path, more: &str) -> PathBuf {
    let [one, other] = LIBRARIES.map(|library| stick.join(library));
    let mut bytes = std::fs::read(&other).unwrap();
    let old = legacy(&bytes).unwrap().into_iter().find(|row| row.title == "Song 1").unwrap().path;
    let new = format!("{}Q.wav", old.strip_suffix(".wav").unwrap().split_at(old.len() - 5).0);
    assert_eq!((new.len(), new != old, stick.join(&new[1..]).exists()), (old.len(), true, false));
    std::fs::rename(stick.join(&old[1..]), stick.join(&new[1..])).unwrap();
    let places: Vec<usize> = (0..bytes.len() - old.len()).filter(|at| bytes[*at..].starts_with(old.as_bytes())).collect();
    assert!(!places.is_empty());
    for at in places { bytes[at..at + new.len()].copy_from_slice(new.as_bytes()); }
    std::fs::write(&other, bytes).unwrap();
    let file = stick.with_extension("db");
    std::fs::copy(&one, &file).unwrap();
    let db = rbl_onelibrary::playlists::open_read_write(&file).unwrap();
    db.execute_batch(&format!("update content set path = '{new}' where title = 'Song 1'; {more}; pragma wal_checkpoint(truncate);")).unwrap();
    drop(db);
    std::fs::write(&one, std::fs::read(&file).unwrap()).unwrap();
    stick.join(&new[1..])
}

const CUE: &str = "insert into cue(content_id, kind, inUsec, outUsec) select content_id, 2, 700123, -1 from content where title = 'Song 1'";

/// A player stores a hot cue in the analysis files of Song 1.
fn cue_on_a_player(stick: &Path) {
    let row = legacy(&std::fs::read(stick.join(LIBRARIES[1])).unwrap()).unwrap().into_iter().find(|row| row.title == "Song 1").unwrap();
    for ext in ["DAT", "EXT"] {
        let file = stick.join(row.analysis.trim_start_matches('/')).with_extension(ext);
        let mut analysis = rbl_anlz::Anlz::read(&file).unwrap();
        analysis.sections.retain(|section| !section.is_cue_list());
        analysis.sections.extend(rbl_anlz::cues::sections(&[cue()], ext == "EXT"));
        std::fs::write(&file, analysis.to_bytes()).unwrap();
    }
}

/// Whether Song 1 has that cue, in its analysis files or in the library.
fn cue_is_there(stick: &Path, analysis: bool) -> bool {
    if analysis {
        let row = legacy(&std::fs::read(stick.join(LIBRARIES[1])).unwrap()).unwrap().into_iter().find(|row| row.title == "Song 1").unwrap();
        let file = rbl_anlz::Anlz::read(&stick.join(row.analysis.trim_start_matches('/')).with_extension("DAT")).unwrap();
        return file.legacy_cue_entries().iter().any(|cue| (cue.hot_cue, cue.time_ms) == (2, 700));
    }
    let file = stick.with_extension("look.db");
    std::fs::copy(stick.join(LIBRARIES[0]), &file).unwrap();
    let db = rbl_onelibrary::playlists::open_read_write(&file).unwrap();
    db.query_row("select count(*) from cue join content using (content_id) where title = 'Song 1' and kind = 2 and inUsec / 1000 = 700", [], |row| row.get::<_, i64>(0)).unwrap() == 1
}

fn cue() -> rbl_anlz::cues::ExportCue {
    rbl_anlz::cues::ExportCue { kind: 2, time_ms: 700, ..Default::default() }
}

/// The names of files don't count as changed on the stick, pull or not. The song is written once more, and the file with
/// the other name stays.
#[test]
fn a_song_under_another_name_is_written_once_and_the_other_file_stays() {
    let case = Case::new();
    let stick = case.at("twin");
    let other = named_otherwise(&stick, "");
    let theirs = std::fs::read(&other).unwrap();
    for turn in 1..=4 {
        // The third sync has something else to do.
        let tracks = if turn == 3 { &case.after[..2] } else { &case.after[..] };
        let report = sync(&stick, tracks, &mut |_| {}).unwrap_or_else(|error| panic!("sync {turn}: {error}"));
        assert!(report.verified && report.failed.is_empty(), "sync {turn}: {report:?}");
        plays(&stick, tracks);
        assert!(std::fs::read(&other).is_ok_and(|bytes| bytes == theirs), "sync {turn}: the other file");
        assert_eq!(report.bytes_copied > 0, turn == 1 || turn == 4, "sync {turn}: {report:?}");
        assert!(turn == 1 || report.reused >= 2, "sync {turn}: {report:?}");
    }
}

/// What a person changed besides stops the sync, as it did.
#[test]
fn a_song_under_another_name_and_changed_on_the_stick_still_stops_the_sync() {
    let case = Case::new();
    let changed = [
        ("title", "update content set title = 'Song 1 (VIP)' where title = 'Song 1'"),
        ("rating", "update content set rating = 3 where title = 'Song 1'"),
        ("comment", "update content set djComment = 'peak time' where title = 'Song 1'"),
        ("cue in the library", CUE),
        ("cue in the analysis", ""),
    ];
    for (what, sql) in changed {
        let stick = case.at(what);
        copy_tree(&case.at("twin"), &stick);
        named_otherwise(&stick, sql);
        if sql.is_empty() { cue_on_a_player(&stick); }
        let mut tracks = case.after.clone();
        if sql == CUE {
            // A sync that isn't told which cues a song has leaves the library's rows as they are.
            let other = case.at("untold");
            copy_tree(&stick, &other);
            assert!(sync(&other, &tracks, &mut |_| {}).unwrap_or_else(|error| panic!("{what}, untold: {error}")).verified);
            assert!(cue_is_there(&other, false), "{what}: a sync that knew nothing of it took it away");
            // This one is told that there are none.
            tracks[0].cues = Some(Vec::new());
        }
        let before = tree(&stick);
        let error = sync(&stick, &tracks, &mut |_| {}).map(|_| format!("it went through; the cue is there: {}", cue_is_there(&stick, sql.is_empty()))).expect_err(what).to_string();
        assert!(error.contains("changed on the USB. Import its changes"), "{what}: {error}");
        assert!(tree(&stick) == before, "{what}: nothing was written");
        if what.starts_with("cue") {
            // Importing takes the cue over, and then it is only the name.
            tracks[0].cues = Some(vec![cue()]);
            assert!(sync(&stick, &tracks, &mut |_| {}).unwrap_or_else(|error| panic!("{what}, imported: {error}")).verified);
            assert!(cue_is_there(&stick, true) && cue_is_there(&stick, false), "{what}: imported, and gone");
            plays(&stick, &tracks);
        }
    }
}

/// A sync copies the old libraries before anything changes, and [`pull_back`] takes the copies of those that wait back.
fn libraries_kept(stick: &Path) {
    let journal = stick.join(JOURNAL);
    for change in changes(stick).iter().filter(|change| change.present && change.path.starts_with("PIONEER/rekordbox/") && journal.join(&change.path).exists()) {
        let (target, kept) = (stick.join(&change.path), journal.join(".previous").join(&change.path));
        if !target.exists() || kept.exists() { continue; }
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::copy(&target, &kept).unwrap();
        std::fs::File::options().write(true).open(&kept).unwrap().set_modified(target.metadata().unwrap().modified().unwrap()).unwrap();
    }
}

/// `pulled` happens to the stick before recovery, `back` after it.
fn kept_for_a_changed_library(converted: bool, pulled: &dyn Fn(&Path), back: &dyn Fn(&Path)) {
    let case = Case::with(converted, |_| {});
    let steps = changes(&case.at("done"));
    let first = steps.iter().position(|change| change.path.ends_with("exportLibrary.db")).unwrap();
    let last = steps.iter().position(|change| change.path.ends_with("manifest.json")).unwrap();
    let twin = media(&case.at("twin"));
    let mut most = 0;
    for at in first..=last + 1 {
        for (name, libraries) in [("one", &LIBRARIES[..1]), ("the other", &LIBRARIES[1..]), ("both", &LIBRARIES[..])] {
            let said = format!("pulled after change {at}, {name} rewritten");
            let stick = case.at(&said);
            copy_tree(&case.at("done"), &stick);
            pull_back(&stick, at, false);
            libraries_kept(&stick);
            for library in libraries { rekordbox_writes(&stick, library); }
            pulled(&stick);
            let theirs: Vec<_> = libraries.iter().map(|library| std::fs::read(stick.join(library)).unwrap()).collect();
            rbl_export::before_sync(&stick, None).unwrap_or_else(|error| panic!("{said}, recovery: {error}"));
            for (library, theirs) in libraries.iter().zip(&theirs) { assert!(std::fs::read(stick.join(library)).unwrap() == *theirs, "{said}: {library} is gone"); }
            back(&stick);
            // Then the old set again, whose names what stayed may have taken, and the new one once more.
            for (tracks, set) in [(&case.after, "new"), (&case.before, "old"), (&case.after, "new")] {
                let report = sync(&stick, tracks, &mut |_| {}).unwrap_or_else(|error| panic!("{said}, {set} set: {error}"));
                assert!(report.verified && report.failed.is_empty(), "{said}, {set} set: {report:?}");
                plays(&stick, tracks);
                if set == "new" {
                    let more: Vec<_> = media(&stick).into_keys().filter(|path| !twin.contains_key(path)).collect();
                    eprintln!("{said}: left over {more:?}");
                    most = most.max(more.len());
                }
            }
        }
    }
    eprintln!("at most {most} files left over");
}

/// `SQLite` replays the log it finds beside a database, also one that another program has changed without it since.
#[test]
fn an_old_log_never_comes_back_beside_a_database_rekordbox_changed() {
    let logs = ["-wal", "-shm"].map(|end| format!("{}{end}", LIBRARIES[0]));
    let case = Case::with(false, |stick| {
        write_in_log(stick, "update content set djPlayCount = 3");
        std::fs::write(stick.join(&logs[1]), b"old").unwrap();
    });
    let record = changes(&case.at("done")).iter().position(|change| change.path.ends_with("manifest.json")).unwrap();
    let stick = case.at("pulled");
    copy_tree(&case.at("done"), &stick);
    pull_back(&stick, record + 1, false);
    // The record left the journal, and its name still has the old one. So all goes back but for what rekordbox changed.
    let kept = stick.join(JOURNAL).join(".previous");
    std::fs::copy(kept.join("PIONEER/rbxport/manifest.json"), stick.join("PIONEER/rbxport/manifest.json")).unwrap();
    rekordbox_writes(&stick, LIBRARIES[0]);
    let theirs = std::fs::read(stick.join(LIBRARIES[0])).unwrap();
    let played = |log: Option<&[u8]>| -> Result<Vec<i64>, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("exportLibrary.db");
        std::fs::write(&file, &theirs)?;
        if let Some(log) = log { std::fs::write(file.with_extension("db-wal"), log)?; }
        let db = rbl_onelibrary::ExportLibrary::open_read_only(&file)?;
        let counts = db.connection().prepare("select djPlayCount from content")?.query_map([], |row| row.get(0))?.collect::<Result<_, _>>()?;
        Ok(counts)
    };
    assert_eq!(played(None).unwrap(), [7; 3]);
    let old = std::fs::read(kept.join(&logs[0])).unwrap();
    assert!(played(Some(&old)).map_or(true, |counts| counts != [7; 3]), "the old log is one that would do harm");
    rbl_export::recover(&stick).unwrap();
    assert!(std::fs::read(stick.join(LIBRARIES[0])).unwrap() == theirs);
    assert_eq!(logs.map(|log| stick.join(log).exists()), [false, false]);
    assert!(sync(&stick, &case.after, &mut |_| {}).unwrap().verified);
    plays(&stick, &case.after);
}

/// A sync that replaced both libraries and the analysis files of Song 2, which gets two cues. The libraries have pages to
/// lose, for the comments are long.
struct Replaced {
    /// The stick before that sync, and after it, when nothing is verified yet.
    was: PathBuf,
    done: PathBuf,
    tracks: Vec<SourceTrack>,
}

impl Replaced {
    fn new(case: &Case) -> Self {
        let (stick, was, done, tracks) = (case.at("replaced"), case.at("before it was replaced"), case.at("replaced, not verified"), Self::set(case, "b", 2));
        copy_tree(&case.at("twin"), &stick);
        sync(&stick, &Self::set(case, "a", 0), &mut |_| {}).unwrap();
        copy_tree(&stick, &was);
        sync(&stick, &tracks, &mut |stage| if stage == "finalizing" { copy_tree(&stick, &done) }).unwrap();
        Self { was, done, tracks }
    }

    fn set(case: &Case, comment: &str, cues: u8) -> Vec<SourceTrack> {
        let mut tracks = case.after.clone();
        for track in &mut tracks { track.comment = comment.repeat(1500); }
        tracks[1].cues = Some((1..=cues).map(|kind| rbl_anlz::cues::ExportCue { kind, time_ms: 100 * u32::from(kind), ..Default::default() }).collect());
        tracks
    }

    /// The analysis file of Song 2 with this name.
    fn cues(&self, name: &str) -> String {
        changes(&self.done).into_iter().map(|change| change.path).find(|path| path.ends_with(name)).unwrap()
    }
}

/// A repair of the stick can cut a file down, or leave it blank at the end. That is no change another program made, so
/// a sync that was pulled ends with the whole file, of the old set or the new one.
#[test]
fn a_library_or_cues_that_a_repair_cut_never_stay() {
    let case = Case::new();
    let replaced = Replaced::new(&case);
    let (done, steps) = (&replaced.done, changes(&replaced.done));
    let cues = ["ANLZ0000.DAT", "ANLZ0000.EXT"].map(|name| replaced.cues(name));
    let files = [LIBRARIES[0], LIBRARIES[1], cues[0].as_str(), cues[1].as_str()];
    let read = |stick: &Path| files.map(|file| std::fs::read(stick.join(file)).unwrap_or_default());
    let sets = [read(&replaced.was), read(done)];
    for (file, (old, new)) in files.iter().zip(sets[0].iter().zip(&sets[1])) { assert!(old != new && !old.is_empty(), "{file} is replaced"); }
    assert!(sets.iter().flatten().all(|bytes| bytes[bytes.len().saturating_sub(512)..].iter().any(|byte| *byte != 0)), "no file of ours is blank at the end");
    let first = steps.iter().position(|change| change.path.ends_with("exportLibrary.db")).unwrap();
    let mut wrong = Vec::new();
    for (at, marked, file) in [first, steps.len()].into_iter().flat_map(|at| [false, true].into_iter().flat_map(move |marked| files.map(|file| (at, marked, file)))) {
        for how in ["to nothing", "to one cluster", "to half", "blank at the end"] {
            let said = format!("pulled after change {at} of {}, marked {marked}, {file} {how}", steps.len());
            let stick = case.at("cut");
            if stick.exists() { std::fs::remove_dir_all(&stick).unwrap(); }
            copy_tree(done, &stick);
            pull_back(&stick, at, false);
            libraries_kept(&stick);
            if marked { std::fs::write(stick.join(JOURNAL).join(".rollback"), b"1").unwrap(); }
            let place = stick.join(file);
            let (mut bytes, time) = (std::fs::read(&place).unwrap(), place.metadata().unwrap().modified().unwrap());
            let length = bytes.len();
            match how {
                "to nothing" => bytes.clear(),
                "to one cluster" => bytes.truncate(4096),
                "to half" => bytes.truncate(length / 2),
                // An EXT ends in a waveform, and a song that ends in silence has a blank one: only more than that is seen.
                _ => bytes[if file.ends_with(".EXT") { length.min(1024) / 2 } else { length - length / 4 }..].fill(0),
            }
            if bytes == std::fs::read(&place).unwrap() { continue; }
            std::fs::write(&place, bytes).unwrap();
            std::fs::File::options().write(true).open(&place).unwrap().set_modified(time).unwrap();
            // An error may ask for one more sync, and that one has to go through.
            let mut errors = Vec::new();
            for _ in 0..2 { match rbl_export::before_sync(&stick, None) { Ok(()) => break, Err(error) => errors.push(error.to_string()) } }
            let now = read(&stick);
            if errors.len() > 1 { wrong.push(format!("{said}: {errors:?}")); continue; }
            if !errors.is_empty() { eprintln!("{said}, refused once: {errors:?}"); }
            if !sets.contains(&now) { wrong.push(format!("{said}: {:?} {errors:?}", files.iter().zip(&now).enumerate().map(|(at, (file, bytes))| format!("{file} {}", if *bytes == sets[0][at] { "old" } else if *bytes == sets[1][at] { "new" } else { "IS NEITHER" })).collect::<Vec<_>>())); continue; }
            match sync(&stick, &replaced.tracks, &mut |_| {}) {
                Ok(report) if report.verified && media(&stick) == media(done) => {}
                other => wrong.push(format!("{said}, the next sync: {other:?}")),
            }
        }
    }
    assert!(wrong.is_empty(), "{} are wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// `bytes` of an export.pdb without the rows of one table: well-formed, and a page or more shorter.
fn with_a_table_empty(bytes: &[u8]) -> Vec<u8> {
    (0..20).filter_map(|table| rbl_pdb::build::replace_table(bytes, table, &[])).min_by_key(Vec::len).unwrap()
}

/// `bytes` of an exportLibrary.db without its playlists and comments, packed.
fn without_playlists(bytes: &[u8]) -> Vec<u8> {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("library.db");
    std::fs::write(&file, bytes).unwrap();
    let db = rbl_onelibrary::playlists::open_read_write(&file).unwrap();
    db.execute_batch("delete from playlist_content; delete from playlist; update content set djComment = ''; vacuum;").unwrap();
    drop(db);
    std::fs::read(&file).unwrap()
}

/// Another program can make a library or a cue file shorter, or leave a page of it blank. That is a change made on the
/// stick, whatever its clock says, and never passes for a file that was cut.
#[test]
fn a_library_or_cues_that_another_program_made_shorter_stay() {
    let case = Case::new();
    let (replaced, fewer) = (Replaced::new(&case), case.at("one cue less"));
    let (done, steps, cues) = (&replaced.done, changes(&replaced.done), replaced.cues("ANLZ0000.DAT"));
    copy_tree(&replaced.was, &fewer);
    sync(&fewer, &Replaced::set(&case, "b", 1), &mut |_| {}).unwrap();
    let first = steps.iter().position(|change| change.path.ends_with("exportLibrary.db")).unwrap();
    let mut wrong = Vec::new();
    for (at, marked, clock) in [first, steps.len()].into_iter().flat_map(|at| [false, true].into_iter().flat_map(move |marked| ["right", "wrong"].map(|clock| (at, marked, clock)))) {
        for (what, file) in [("a shorter library", LIBRARIES[0]), ("a shorter export.pdb", LIBRARIES[1]), ("an export.pdb with a blank page", LIBRARIES[1]), ("a cue less", cues.as_str())] {
            let said = format!("pulled after change {at} of {}, marked {marked}, {what}, a {clock} clock", steps.len());
            let stick = case.at("shorter");
            if stick.exists() { std::fs::remove_dir_all(&stick).unwrap(); }
            copy_tree(done, &stick);
            pull_back(&stick, at, false);
            libraries_kept(&stick);
            if marked { std::fs::write(stick.join(JOURNAL).join(".rollback"), b"1").unwrap(); }
            let place = stick.join(file);
            let ours = std::fs::read(&place).unwrap();
            let theirs = match what {
                "a shorter library" => without_playlists(&ours),
                "a shorter export.pdb" => with_a_table_empty(&ours),
                "an export.pdb with a blank page" => { let mut bytes = with_a_table_empty(&ours); bytes.resize(ours.len(), 0); bytes }
                _ => std::fs::read(fewer.join(file)).unwrap(),
            };
            assert_eq!(theirs.len() < ours.len(), !what.contains("blank"), "{said}: {} and {} bytes", theirs.len(), ours.len());
            std::fs::write(&place, &theirs).unwrap();
            let time = if clock == "right" { std::time::SystemTime::now() + std::time::Duration::from_secs(60) } else { std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000) };
            std::fs::File::options().write(true).open(&place).unwrap().set_modified(time).unwrap();
            let result = rbl_export::before_sync(&stick, None).map_err(|error| error.to_string());
            if std::fs::read(&place).ok().as_ref() != Some(&theirs) { wrong.push(format!("{said}: it is gone, {result:?}")); }
        }
    }
    assert!(wrong.is_empty(), "{} are wrong:\n{}", wrong.len(), wrong.join("\n"));
}
