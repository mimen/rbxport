//! What a publication puts on the stick, in the order it does.
//!
//! An `fsync` hands a change to the drive, which may still keep a later one
//! first. Only a barrier (`F_FULLFSYNC`, or `fsync` elsewhere) says that all
//! before it is there. The pull model (`fork_keep/pulls.rs`) takes every
//! `fsync` for both, so where the code relies on a barrier is checked here.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Did {
    /// A file or folder was handed to the drive, by its number.
    Flush(u64),
    Barrier,
    /// A name on the stick or in the journal was given to a file.
    Rename(PathBuf),
    /// Recovery made a note, or removed a file or a note.
    Make(PathBuf),
    Remove(PathBuf),
    /// The stage, with all these files and folders in it, is about to become the journal.
    Journal(BTreeSet<u64>),
    /// The journal is about to stop being one.
    Retire,
    /// The previous files are about to be deleted.
    Delete,
}

thread_local! {
    static LOG: RefCell<Option<Vec<Did>>> = const { RefCell::new(None) };
}

pub(crate) fn note(did: impl FnOnce() -> Did) {
    LOG.with_borrow_mut(|log| if let Some(log) = log { log.push(did()); });
}

/// Runs `work`, and gives what was done in it.
pub(crate) fn during<T>(work: impl FnOnce() -> T) -> (T, Vec<Did>) {
    LOG.set(Some(Vec::new()));
    let done = work();
    (done, LOG.take().unwrap_or_default())
}

/// Whether all that went before `at` is on the stick by then: a barrier is the last thing that happened.
pub(crate) fn settled(log: &[Did], at: usize) -> bool {
    log[..at].last() == Some(&Did::Barrier)
}

/// The number of a file, which it keeps under another name.
pub(crate) fn number(meta: std::io::Result<std::fs::Metadata>) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        meta.map_or(0, |meta| meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

/// Everything below `folder`, and the folder itself.
pub(crate) fn all_in(folder: &Path) -> BTreeSet<u64> {
    let (mut found, mut folders) = (BTreeSet::from([number(folder.metadata())]), vec![folder.to_owned()]);
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            found.insert(number(entry.metadata()));
            if entry.path().is_dir() { folders.push(entry.path()); }
        }
    }
    found
}

#[cfg(unix)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::durable::Publication;

    const RECORD: &str = "PIONEER/rbxport/manifest.json";
    const FILES: [(&str, bool, bool); 9] = [
        // Path, on the stick before, on it after. In the order of `fork_order.rs`.
        ("Contents/New/song.mp3", false, true),
        ("PIONEER/USBANLZ/P1/ANLZ0000.DAT", true, true),
        ("PIONEER/USBANLZ/P1/ANLZ0000.EXT", true, true),
        ("PIONEER/rekordbox/exportLibrary.db-wal", true, false),
        ("PIONEER/rekordbox/exportLibrary.db", true, true),
        ("PIONEER/rekordbox/export.pdb", true, true),
        (RECORD, true, true),
        ("Contents/Old/gone.mp3", true, false),
        ("Contents/Old/gone too.mp3", true, false),
    ];

    /// The library right before the record.
    const LAST: &str = "PIONEER/rekordbox/export.pdb";

    fn put(root: &Path, path: &str, text: &str) {
        std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        std::fs::write(root.join(path), text).unwrap();
    }

    #[test]
    fn every_step_that_relies_on_a_barrier_comes_right_after_one() {
        let root = tempfile::tempdir().unwrap();
        let folder = |path: &str| number(root.path().join(path).parent().unwrap().metadata());
        for (path, before, _) in FILES { if before { put(root.path(), path, &format!("old {path}")); } }
        let publication = Publication::new(root.path(), ".journal").unwrap();
        for (path, _, after) in FILES { if after { put(publication.stage(), path, &format!("new {path}")); } }
        let previous = root.path().join(".journal/.previous");
        let mut copies = BTreeSet::new();
        let ((), log) = during(|| {
            publication.commit_retained_staged_checked(&FILES.map(|(path, ..)| PathBuf::from(path)), &BTreeSet::new(), || std::io::Result::Ok(())).unwrap();
            // The record goes aside in one rename. No player reads it.
            for (path, ..) in FILES.into_iter().filter(|(path, before, after)| *before && *after && *path != RECORD) { copies.insert(number(previous.join(path).metadata())); }
            publication.seal(Path::new(RECORD), b"sealed").unwrap();
            publication.finalize().unwrap();
        });

        let find = |what: &dyn Fn(&Did) -> bool| log.iter().position(what).unwrap();
        let journal = find(&|did| matches!(did, Did::Journal(_)));
        let Did::Journal(staged) = &log[journal] else { unreachable!() };
        let flushed: BTreeSet<u64> = log[..journal].iter().filter_map(|did| if let Did::Flush(number) = did { Some(*number) } else { None }).collect();
        assert!(staged.is_subset(&flushed), "something in the stage was never flushed");
        assert!(copies.len() == 4 && copies.is_subset(staged), "a file is replaced whose copy was not in the stage");
        assert!(settled(&log, journal), "the journal gets its name before all in it is on the stick: {:?}", &log[..journal]);
        assert_eq!(log[journal + 1], Did::Barrier, "and its name is there before anything it names changes");

        // Each library and the record waits for all before it, and so does the first file that goes.
        for (path, _, after) in FILES.into_iter().filter(|(path, ..)| path.contains("rekordbox/") || *path == RECORD || *path == "Contents/Old/gone.mp3") {
            let to = if after { root.path().join(path) } else { previous.join(path) };
            let at = find(&|did| *did == Did::Rename(to.clone()));
            assert!(settled(&log, at), "{path} goes ahead of a barrier: {:?}", &log[..=at]);
        }
        // The old record goes aside without a barrier after the last library, so the drive may keep that first. It is
        // no worse than the library alone being late: the old record is whole in the journal, no player reads it, and
        // recovery finds the library's image still to be put in place. What must wait for the library is the new
        // record. The barrier between the old one's way out and the new one covers both: the library's bytes are
        // there since the stage's barrier, and its new name was handed to the drive before the old record moved.
        let at = |path: &Path| find(&|did| *did == Did::Rename(path.to_owned()));
        let (library, aside, new) = (at(&root.path().join(LAST)), at(&previous.join(RECORD)), at(&root.path().join(RECORD)));
        assert!(library < aside && aside < new);
        assert!(!log[library..aside].contains(&Did::Barrier), "one barrier for both: {:?}", &log[library..=new]);
        assert!(log[library..aside].contains(&Did::Flush(folder(LAST))), "the library's name is with the drive before the old record moves");
        assert!(settled(&log, new), "and there for certain before the new record");
        let sealed = log.iter().rposition(|did| *did == Did::Rename(root.path().join(RECORD))).unwrap();
        assert!(settled(&log, sealed), "the sealed record goes in place after its copy in the journal");
        let retire = find(&|did| *did == Did::Retire);
        assert!(settled(&log, retire), "the journal is needed until the record is in place");
        assert!(settled(&log, find(&|did| *did == Did::Delete)), "the previous files are needed until the journal is none");
    }

    #[test]
    fn a_rollback_puts_no_file_in_place_that_may_not_be_whole() {
        let root = tempfile::tempdir().unwrap();
        for (path, before, _) in FILES { if before { put(root.path(), path, &format!("old {path}")); } }
        let publication = Publication::new(root.path(), ".journal").unwrap();
        for (path, _, after) in FILES { if after { put(publication.stage(), path, &format!("new {path}")); } }
        publication.commit_retained(&FILES.map(|(path, ..)| PathBuf::from(path))).unwrap();
        LOG.set(Some(Vec::new()));
        publication.rollback().unwrap();
        let log = LOG.take().unwrap();
        for (path, ..) in FILES.into_iter().filter(|(_, before, after)| *before && *after) {
            let at = log.iter().position(|did| *did == Did::Rename(root.path().join(path))).unwrap();
            assert!(settled(&log, at), "{path} goes back ahead of a barrier: {:?}", &log[..=at]);
        }
        let retire = log.iter().position(|did| *did == Did::Retire).unwrap();
        assert!(log[..retire].iter().rposition(|did| *did == Did::Barrier) > log[..retire].iter().rposition(|did| matches!(did, Did::Rename(_))), "the journal is needed until all is back");
    }
}
