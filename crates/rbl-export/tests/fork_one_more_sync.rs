//! After a pull, one more sync gives the stick the sync that was pulled would
//! have given, also when recovery has to say that a file was lost.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

#[allow(dead_code)]
mod fork_common;

use fork_common::{analysis, audio, changes, copy_tree, on_disk, pull_back, tree, JOURNAL};
use rbl_export::{ExportOptions, ExportReport, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn song(library: &Path, id: u32, artist: &str) -> SourceTrack {
    let folder = library.join(id.to_string());
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("song.wav"), audio(false, id, 1500 + id as usize)).unwrap();
    for (ext, bytes) in analysis(id) { std::fs::write(folder.join(format!("ANLZ0000.{ext}")), bytes).unwrap(); }
    SourceTrack {
        id: u64::from(id), source_path: folder.join("song.wav"), title: format!("Song {id}"), artist: artist.into(), album: "Album".into(),
        analysis_source: Some(folder.join("ANLZ0000.DAT")), sample_rate: 44_100, duration_sec: 1, ..Default::default()
    }
}

fn sync(stick: &Path, tracks: &[SourceTrack], look: &mut dyn FnMut(&str)) -> rbl_export::Result<ExportReport> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), ..Default::default() };
    rbl_export::export_with_options(stick, tracks, &[list], &[], &options, &mut |p| look(p.stage))
}

/// The songs, cues and covers on a stick: all but the libraries and rbxport's own files, whose ids and times differ from sync to sync.
fn media(stick: &Path) -> BTreeMap<String, Vec<u8>> {
    tree(stick).into_iter().filter(|(path, _)| !path.starts_with(".rbxport-") && !path.contains("/rekordbox/") && !path.contains("/rbxport/")).collect()
}

struct Case {
    dir: tempfile::TempDir,
    after: Vec<SourceTrack>,
}

impl Case {
    /// Three songs, of which one goes, one gets another artist and with it a new name, and one stays. A new one comes.
    /// `done` is the stick with every change made and none verified, `twin` the one whose sync was not pulled.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (library, stick) = (dir.path().join("library"), dir.path().join("stick"));
        std::fs::create_dir_all(&stick).unwrap();
        let before = [song(&library, 1, "Ann"), song(&library, 2, "Ann"), song(&library, 3, "Ann")];
        sync(&stick, &before, &mut |_| {}).unwrap();
        let after = vec![SourceTrack { artist: "Zoe".into(), ..before[0].clone() }, before[1].clone(), song(&library, 4, "Bob")];
        copy_tree(&stick, &dir.path().join("before"));
        let done = dir.path().join("done");
        sync(&stick, &after, &mut |stage| if stage == "finalizing" { copy_tree(&stick, &done) }).unwrap();
        std::fs::rename(&stick, dir.path().join("twin")).unwrap();
        Self { dir, after }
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
