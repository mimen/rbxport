//! A song whose analysis files cannot be read. Its cue points travel inside
//! them, but the library has them too.
#![cfg(unix)]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rbl_anlz::cues::ExportCue;
use rbl_anlz::{Anlz, AnlzBuilder, Beat};
use rbl_export::{export_full, verify, ExportReport, Manifest, SourcePlaylist, SourceTrack, SyncSource};

/// Hot cues A and D, and a memory cue. Only an EXT has room for D.
fn cues() -> Vec<ExportCue> {
    vec![
        ExportCue { kind: 1, time_ms: 1000, color_code: 46, comment: "Drop".into(), ..Default::default() },
        ExportCue { kind: 5, time_ms: 2000, ..Default::default() },
        ExportCue { time_ms: 3000, ..Default::default() },
    ]
}

fn grid() -> Vec<Beat> {
    vec![Beat { beat_number: 1, tempo_x100: 12800, time_ms: 0 }, Beat { beat_number: 2, tempo_x100: 12800, time_ms: 469 }]
}

/// Two songs in a library, each with its analysis files and cues.
struct Library { dir: tempfile::TempDir, songs: Vec<SourceTrack> }

impl Library {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let songs = (1..=2_u64).map(|id| {
            let source_path = dir.path().join(format!("song {id}.mp3"));
            std::fs::write(&source_path, vec![id as u8; 4096]).unwrap();
            let base = dir.path().join(format!("anlz/{id}/ANLZ0000.DAT"));
            std::fs::create_dir_all(base.parent().unwrap()).unwrap();
            std::fs::write(&base, AnlzBuilder::new().path("/song.mp3").vbr_table_zero().beat_grid(&grid()).waveform_preview(b"PWAV", &[9; 400]).finish()).unwrap();
            std::fs::write(base.with_extension("EXT"), AnlzBuilder::new().path("/song.mp3").waveform_scroll(b"PWV3", 1, &[7; 300]).finish()).unwrap();
            SourceTrack { id, source_path, title: format!("Song {id}"), bpm_x100: 12800, analysis_source: Some(base), cues: Some(cues()), ..Default::default() }
        }).collect();
        Self { dir, songs }
    }

    fn file(&self, extension: &str) -> PathBuf {
        self.dir.path().join(format!("anlz/1/ANLZ0000.{extension}"))
    }

    fn sync(&self, stick: &Path) -> rbl_export::Result<ExportReport> {
        let playlists = [SourcePlaylist { id: 10, name: "Set".into(), track_indices: vec![0, 1], ..Default::default() }];
        let tree = vec![rbl_export::SyncNode { id: 10, parent: 0, attribute: 0 }];
        export_full(stick, &self.songs, &playlists, &[], None, Some(&SyncSource { db_id: 123, tree, automatic: false, cloud_db_id: 0 }), &mut |_| {})
    }

    /// What a deck does not find of song 1's cues, and whether its grid and waveform are there.
    fn on_stick(&self, stick: &Path) -> (Vec<&'static str>, bool, bool) {
        let record = Manifest::load(stick).unwrap();
        let song = record.tracks.iter().find(|song| song.library_id == 1).expect("the song is on the stick");
        assert!(stick.join(song.audio.trim_start_matches('/')).is_file(), "and its sound");
        let bytes = std::fs::read(rbl_export::export_root(stick).join("rekordbox/export.pdb")).unwrap();
        let pdb = rbl_pdb::Pdb::parse(&bytes).unwrap();
        let rows = pdb.track_rows(pdb.table(rbl_pdb::PageType::Tracks).unwrap());
        let path = rows.into_iter().find(|track| track.id == song.export_id).unwrap().analyze_path;
        let read = |extension: &str| (!path.is_empty()).then(|| Anlz::read(&stick.join(path.trim_start_matches('/')).with_extension(extension)).ok()).flatten();
        let (dat, ext) = (read("DAT"), read("EXT"));
        let wanted = self.songs[0].cues.clone().unwrap();
        let has = |file: &Option<Anlz>, extended| file.as_ref().is_some_and(|file| {
            file.sections.iter().filter(|s| s.is_cue_list()).cloned().collect::<Vec<_>>() == rbl_anlz::cues::sections(&wanted, extended)
        });
        let mut lost = Vec::new();
        if !has(&dat, false) { lost.push("the cues in the DAT"); }
        if !has(&ext, true) { lost.push("the cues in the EXT"); }
        let grid = dat.as_ref().and_then(Anlz::beat_grid).is_some_and(|beats| beats == grid());
        let preview = dat.as_ref().is_some_and(|dat| dat.waveform(b"PWAV").is_some());
        (lost, grid && preview, ext.is_some_and(|ext| ext.waveform(b"PWV3").is_some()))
    }
}

/// Every file on the stick with its bytes and its time.
fn files(stick: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let (mut files, mut folders) = (BTreeMap::new(), vec![stick.to_owned()]);
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() { folders.push(path); continue; }
            files.insert(path.clone(), (std::fs::read(&path).unwrap(), path.metadata().unwrap().modified().unwrap()));
        }
    }
    files
}

fn harm(path: &Path, how: &str) {
    match how {
        "gone" => std::fs::remove_file(path).unwrap(),
        "locked" => std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap(),
        _ => std::fs::write(path, b"not an analysis file").unwrap(),
    }
}

/// Whichever of its analysis files fail, and however, the library's cues are
/// on the stick, and a stick that had the song's grid and waveforms keeps
/// them. What the song lacks is said. The next sync has nothing to write.
/// Once the files are back, one sync brings what was missing.
#[test]
fn a_song_whose_analysis_cannot_be_read_keeps_its_cues() {
    let mut wrong = Vec::new();
    for files_that_fail in [&["DAT"][..], &["EXT"], &["DAT", "EXT"]] {
        for how in ["gone", "locked", "torn"] {
            for before in ["never had it", "had it", "had it with other cues"] {
                let (mut library, stick) = (Library::new(), common::stick());
                let case = format!("{} {how}, the stick {before}", files_that_fail.join(" and "));
                let had = before != "never had it";
                if had { library.sync(stick.path()).unwrap(); }
                if before == "had it with other cues" { for cue in library.songs[0].cues.as_mut().unwrap() { cue.time_ms += 250; } }
                let whole: Vec<_> = files_that_fail.iter().map(|file| std::fs::read(library.file(file)).unwrap()).collect();
                for file in files_that_fail { harm(&library.file(file), how); }
                let mut check = |when: &str, nothing_new: bool, back: bool| {
                    let then = files(stick.path());
                    let report = match library.sync(stick.path()) {
                        Ok(report) => report,
                        Err(error) => return wrong.push(format!("{case}, {when}: refused, {error}")),
                    };
                    let (lost, grid, waveform) = library.on_stick(stick.path());
                    let warned: Vec<_> = report.warnings.iter().map(|w| format!("{}: {} · {}", w.title, w.reason, w.detail.as_deref().unwrap_or_default())).collect();
                    let mut say = |what: &str| wrong.push(format!("{case}, {when}: {what}; said {warned:?}"));
                    if !lost.is_empty() { say(&format!("lost {}", lost.join(" and "))); }
                    if (back || had || files_that_fail == ["EXT"]) && !grid { say("lost the grid"); }
                    if (back || had) && !waveform { say("lost the waveform"); }
                    if nothing_new && (!report.up_to_date || files(stick.path()) != then) { say("wrote, with nothing new"); }
                    if back && !warned.is_empty() { say("still warns"); }
                    // An EXT that is gone looks like one there never was, unless the stick has it.
                    if !back && (how != "gone" || files_that_fail != ["EXT"] || had) && !matches!(&warned[..], [one] if one.starts_with("Song 1: ")) { say("not named"); }
                    if !back && !(grid && waveform) && !warned.is_empty() && !warned[0].contains("its cues are on the USB, its ") { say("does not say what is there and what is not"); }
                    if !verify(stick.path()).unwrap().is_ok() { say("the stick does not verify"); }
                };
                check("first sync", false, false);
                check("second sync", true, false);
                for (file, bytes) in files_that_fail.iter().zip(whole) {
                    let path = library.file(file);
                    if how == "locked" { std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap() } else { std::fs::write(path, bytes).unwrap() }
                }
                check("with the files back", false, true);
                check("and once more", true, true);
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// A song without cues gets no files of ours. One that loses its cues keeps none on the stick.
#[test]
fn a_song_without_cues_goes_without_files_of_ours() {
    let (mut library, stick) = (Library::new(), common::stick());
    library.songs[0].cues = Some(Vec::new());
    for file in ["DAT", "EXT"] { harm(&library.file(file), "gone"); }
    let report = library.sync(stick.path()).unwrap();
    assert_eq!(report.warnings.iter().map(|w| (&*w.reason, w.detail.as_deref())).collect::<Vec<_>>(), [("analysis-unavailable", None)]);
    let record = Manifest::load(stick.path()).unwrap();
    assert!(record.tracks.iter().find(|song| song.library_id == 1).unwrap().anlz_dir.is_empty(), "nothing to write");
    // Then it gets some, and loses them again.
    library.songs[0].cues = Some(cues());
    library.sync(stick.path()).unwrap();
    assert_eq!(library.on_stick(stick.path()), (vec![], false, false));
    library.songs[0].cues = Some(Vec::new());
    library.sync(stick.path()).unwrap();
    assert_eq!(library.on_stick(stick.path()).0, Vec::<&str>::new());
    assert!(verify(stick.path()).unwrap().is_ok());
}

/// Cues set on a song that was never analysed.
#[test]
fn a_song_that_was_never_analysed_keeps_its_cues() {
    let (mut library, stick) = (Library::new(), common::stick());
    library.songs[0].analysis_source = None;
    for round in 0..2 {
        let report = library.sync(stick.path()).unwrap();
        assert_eq!(library.on_stick(stick.path()), (vec![], false, false), "{:?}", report.warnings);
        assert_eq!(report.up_to_date, round == 1);
    }
    library.songs[0].cues = Some(Vec::new());
    library.sync(stick.path()).unwrap();
    let record = Manifest::load(stick.path()).unwrap();
    assert!(record.tracks.iter().find(|song| song.library_id == 1).unwrap().anlz_dir.is_empty(), "no cues, no analysis: nothing to write");
    assert!(verify(stick.path()).unwrap().is_ok());
}
