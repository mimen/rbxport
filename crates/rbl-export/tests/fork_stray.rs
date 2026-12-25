//! A file that no sync of ours put there lies under the name one of our files is about to get: a piece of a copy that
//! failed, or what a repair or another program left.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_export::{export_with_options, ExportOptions, ExportReport, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn library(folder: &Path) -> Vec<SourceTrack> {
    (1..=3_u32).map(|id| {
        let home = folder.join(id.to_string());
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("a.mp3"), vec![id as u8; 300_000 + id as usize * 1000]).unwrap();
        for name in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] { std::fs::write(home.join(name), format!("cover {id} {name} {}", "x".repeat(4000))).unwrap(); }
        let beats: Vec<_> = (0..40).map(|n| rbl_anlz::Beat { beat_number: n % 4 + 1, tempo_x100: 12_000 + id as u16, time_ms: u32::from(n) * 500 + id }).collect();
        let analysis = |ext: &str| (ext.to_owned(), rbl_anlz::AnlzBuilder::new().path(&format!("/{id}.mp3")).beat_grid(&beats).finish());
        SourceTrack {
            id: u64::from(id), source_path: home.join("a.mp3"), title: format!("Song {id}"), artist: format!("Artist {id}"), sample_rate: 44_100, duration_sec: 10,
            analysis: vec![analysis("DAT"), analysis("EXT")], artwork: Some(home.join("artwork.jpg")), ..Default::default()
        }
    }).collect()
}

fn sync(stick: &Path, tracks: &[SourceTrack]) -> rbl_export::Result<ExportReport> {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    export_with_options(stick, tracks, &[list], &[], &options, &mut |_| {})
}

/// Where a song's files are, by what each is, as both libraries say.
fn files(stick: &Path) -> BTreeMap<String, BTreeMap<&'static str, String>> {
    let snapshot = rbl_export::snapshot::Snapshot::read(stick).unwrap();
    let (legacy, one) = (snapshot.legacy.unwrap(), snapshot.one.unwrap());
    assert_eq!(legacy, one, "the two libraries differ");
    let db = rbl_onelibrary::ExportLibrary::open_read_only(&stick.join("PIONEER/rekordbox/exportLibrary.db")).unwrap();
    let mut rows = db.connection().prepare("select c.title, c.path, c.analysisDataFilePath, i.path from content c join image i on i.image_id = c.image_id").unwrap();
    rows.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))).unwrap().map(Result::unwrap).map(|(title, audio, dat, cover)| {
        let of = BTreeMap::from([("audio", audio), ("EXT", dat.replace(".DAT", ".EXT")), ("DAT", dat), ("big cover", cover.replace(".jpg", "_m.jpg")), ("cover", cover)]);
        (title, of)
    }).collect()
}

/// What a player would get wrong, song by song, against the same library on a stick that had nothing.
fn wrong(stick: &Path, twin: &Path) -> Vec<String> {
    let (is, should) = (files(stick), files(twin));
    let mut wrong = Vec::new();
    if is.keys().ne(should.keys()) { wrong.push(format!("lists {:?}", is.keys())); }
    for (title, files) in &is {
        for (what, path) in files {
            let (Some(there), whole) = (std::fs::read(stick.join(&path[1..])).ok(), std::fs::read(twin.join(&should[title][what][1..])).unwrap()) else { wrong.push(format!("{title}: no {what} {path}")); continue };
            // An analysis names its song's path, which may be another one here.
            let right = if matches!(*what, "DAT" | "EXT") {
                rbl_anlz::parse(&there).is_ok_and(|there| there.path().as_ref() == Some(&files["audio"]) && there.with_path("/x") == rbl_anlz::parse(&whole).unwrap().with_path("/x"))
            } else { there == whole };
            if !right { wrong.push(format!("{title}: {what} {path} has {} bytes, not the {} it should have", there.len(), whole.len())); }
        }
    }
    wrong
}

fn harmed(whole: &[u8], how: &str) -> Vec<u8> {
    match how { "cut off" => whole[..whole.len() / 2].to_vec(), "empty" => Vec::new(), "as long, but zeros" => vec![0; whole.len()], _ => whole.iter().map(|byte| byte ^ 0x55).collect() }
}

fn put(stick: &Path, path: &str, bytes: &[u8]) {
    let at = stick.join(&path[1..]);
    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
    std::fs::write(at, bytes).unwrap();
}

/// `before` songs are on the stick already. The file of the third song that `what` names is there too, and not whole.
#[test]
fn a_piece_under_a_final_name_is_never_taken_for_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let tracks = library(&dir.path().join("library"));
    let mut faults = Vec::new();
    for before in [0, 2, 3] {
        let start = dir.path().join(format!("start {before}"));
        let twin = dir.path().join(format!("twin {before}"));
        for stick in [&start, &twin] {
            std::fs::create_dir_all(stick).unwrap();
            if before > 0 { sync(stick, &tracks[..before]).unwrap(); }
        }
        sync(&twin, &tracks).unwrap();
        assert_eq!(wrong(&twin, &twin), Vec::<String>::new());
        let places = files(&twin)["Song 3"].clone();
        for (what, path) in &places {
            for how in ["cut off", "empty", "as long, but zeros", "as long, but others"] {
                let stick = dir.path().join(format!("{before} {what} {how}"));
                copy_tree(&start, &stick);
                put(&stick, path, &harmed(&std::fs::read(twin.join(&path[1..])).unwrap(), how));
                let said = |report: rbl_export::Result<ExportReport>| match report { Ok(r) => format!("verified {}, up to date {}, skipped {:?}, failed {:?}, {} warnings", r.verified, r.up_to_date, r.skipped, r.failed, r.warnings.len()), Err(why) => format!("stopped: {why}") };
                let first = said(sync(&stick, &tracks));
                let is = wrong(&stick, &twin);
                let second = said(sync(&stick, &tracks));
                let then = wrong(&stick, &twin);
                let here = files(&stick)["Song 3"][what].clone();
                let line = format!("{} on it, {what} of song 3 {how}: {first} => {is:?}{}; the sync after it: {second} => {then:?}", if before == 3 { "all, with that file harmed after the sync,".into() } else { format!("{before} songs") }, if here == *path { String::new() } else { format!(", now under {here}") });
                eprintln!("STRAY {line}");
                if before < 3 && (!is.is_empty() || !then.is_empty()) { faults.push(line); }
                std::fs::remove_dir_all(&stick).unwrap();
            }
        }
    }
    assert!(faults.is_empty(), "{faults:#?}");
}

fn copy_tree(from: &Path, to: &PathBuf) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let at = to.join(entry.file_name());
        if entry.path().is_dir() { copy_tree(&entry.path(), &at); continue; }
        std::fs::copy(entry.path(), &at).unwrap();
        let times = entry.metadata().unwrap();
        std::fs::File::options().write(true).open(&at).unwrap().set_modified(times.modified().unwrap()).unwrap();
    }
}
