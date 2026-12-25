//! Try only: whether a library opens beside the log of the one before it.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use rbl_onelibrary::build::{Builder, Track};
use rbl_onelibrary::{playlists, ExportLibrary};

fn library(at: PathBuf, name: &str, songs: i64) -> PathBuf {
    let mut builder = Builder::create(&at).unwrap();
    for id in 1..=songs {
        builder.add_track(&Track { content_id: id, title: format!("{name} {id}"), bpm_x100: 12_800, length: 300, track_no: id, path: format!("/Contents/{name} {id}.mp3"), file_name: format!("{name} {id}.mp3"), file_size: 9_000_000, date_added: "2026-09-07".to_owned(), ..Track::default() }).unwrap();
    }
    builder.finish("RBXPORT", "2026-09-07", 0).unwrap();
    at
}

fn log(of: &Path) -> PathBuf { PathBuf::from(format!("{}-wal", of.display())) }

fn look(at: &Path) -> String {
    let read = |conn: &rusqlite::Connection| -> rusqlite::Result<String> {
        let titles: Vec<String> = conn.prepare("SELECT title FROM content ORDER BY content_id")?.query_map([], |row| row.get(0))?.collect::<Result<_, _>>()?;
        let check: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        Ok(format!("{} songs, first {:?}, check {check}", titles.len(), titles.first()))
    };
    let one = ExportLibrary::open_read_only(at).map_or_else(|error| format!("does not open: {error}"), |library| read(library.connection()).unwrap_or_else(|error| format!("does not read: {error}")));
    let other = playlists::open_read_write(at).map_or_else(|error| format!("does not open: {error}"), |conn| read(&conn).unwrap_or_else(|error| format!("does not read: {error}")));
    format!("to read: {one}; to write: {other}; log after it: {:?}", log(at).metadata().map(|meta| meta.len()).ok())
}

#[test]
fn try_a_new_library_beside_the_old_log() {
    for (name, songs) in [("few", 3), ("many", 3000)] {
        let folder = tempfile::tempdir().unwrap();
        let (old, new) = (library(folder.path().join("old.db"), "old", songs), library(folder.path().join("new.db"), "new", songs + 5));
        let writer = playlists::open_read_write(&old).unwrap();
        let mode: String = writer.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0)).unwrap();
        assert_eq!(mode, "wal");
        writer.execute("UPDATE content SET title = 'theirs' WHERE content_id = 1", []).unwrap();
        for (what, database) in [("the old library with its log", &old), ("the new library with the old log", &new)] {
            let at = folder.path().join(format!("{}.db", what.replace(' ', "-")));
            std::fs::copy(database, &at).unwrap();
            std::fs::copy(log(&old), log(&at)).unwrap();
            eprintln!("PAIR {name}, a log of {} bytes, {what}: {}", log(&at).metadata().unwrap().len(), look(&at));
        }
        eprintln!("PAIR {name}, the new library alone: {}", look(&new));
        drop(writer);
    }
}
