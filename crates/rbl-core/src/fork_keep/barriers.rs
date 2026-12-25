//! Where recovery relies on a drive barrier and not only on an `fsync`: see
//! `fork_fast/order.rs`, which notes what is done.

use super::*;
use crate::fork_fast::order::{during, number, settled, Did};

/// A stick with `song` under two names, one in the library and one in the journal.
fn doubled_song() -> (tempfile::TempDir, [PathBuf; 3]) {
    let root = tempfile::tempdir().unwrap();
    let (journal, song) = (root.path().join(".journal"), root.path().join("Contents/song.mp3"));
    let kept = journal.join(".previous/Contents/song.mp3");
    for folder in [&song, &kept] { std::fs::create_dir_all(folder.parent().unwrap()).unwrap(); }
    std::fs::write(&song, b"song").unwrap();
    std::fs::hard_link(&song, &kept).unwrap();
    (root, [journal, song, kept])
}

fn first(log: &[Did], what: impl Fn(&Did) -> bool) -> usize {
    log.iter().position(what).unwrap_or_else(|| panic!("it was never done: {log:?}"))
}

fn is_note(path: &Path, kind: &str) -> bool {
    path.file_name().is_some_and(|name| name.to_string_lossy().starts_with(kind))
}

#[test]
fn a_note_is_there_under_its_name_before_anything_is_done_by_it() {
    let (root, [journal, song, kept]) = doubled_song();
    let ((), log) = during(|| part(root.path(), &journal, [&song, &kept]).unwrap());
    let gone = first(&log, |did| *did == Did::Remove(song.clone()));
    assert!(settled(&log, gone), "the first name goes ahead of the barrier: {:?}", &log[..=gone]);
    assert!(log[..gone].contains(&Did::Flush(number(journal.metadata()))), "the note's own name is part of it");
    assert!(!song.exists() && !kept.exists());
}

#[test]
fn a_note_stays_until_both_names_are_gone_for_certain() {
    let (root, [journal, song, kept]) = doubled_song();
    let ((), log) = during(|| part(root.path(), &journal, [&song, &kept]).unwrap());
    let last = first(&log, |did| *did == Did::Remove(kept.clone()));
    let note = first(&log, |did| matches!(did, Did::Remove(path) if is_note(path, PARTING)));
    assert!(last < note && settled(&log, note), "the note goes ahead of the barrier: {:?}", &log[..=note]);
}

#[test]
fn a_spare_copy_is_called_whole_once_it_is() {
    let (root, [journal, song, kept]) = doubled_song();
    let path = Path::new("Contents/song.mp3");
    let (done, log) = during(|| keep_spare(root.path(), &journal, path, [&song, &kept]).unwrap());
    assert!(done);
    let whole = first(&log, |did| matches!(did, Did::Make(path) if is_note(path, WHOLE)));
    let spare = previous(&journal, path).unwrap();
    assert!(is_note(&spare, SPARE) && log[..whole].contains(&Did::Flush(number(spare.metadata()))));
    assert!(settled(&log, whole), "it is called whole ahead of the barrier: {:?}", &log[..=whole]);
    assert_eq!(std::fs::read(spare).unwrap(), b"song");
}
