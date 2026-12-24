//! Keeping a stick's previous file while its name goes on answering.
//!
//! Upstream set a file aside with one rename and put the new one in place
//! with a second. A stick pulled between the two had no file there: no
//! library at all, when it was `export.pdb`. The previous file is copied
//! aside instead, and the new image then replaces it in one rename.

use std::io::{ErrorKind, Read as _, Write as _};
use std::path::Path;

use crate::durable::{plain_sync, same_file_contents, unsupported};

/// Copies `from` to `to` whole, with its time, under a temporary name first,
/// so a `to` that exists is complete. `false` when the stick has no room, and
/// the caller moves the file as before.
pub(crate) fn copy(from: &Path, to: &Path) -> std::io::Result<bool> {
    let parent = to.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let kept = (|| {
        let mut source = std::fs::File::open(from)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        let mut buf = vec![0_u8; 256 * 1024];
        loop {
            let n = source.read(&mut buf)?;
            if n == 0 {
                break;
            }
            temp.as_file_mut().write_all(&buf[..n])?;
        }
        temp.as_file().set_modified(source.metadata()?.modified()?)?;
        // Plain fsync (not F_FULLFSYNC): `target` stays intact until the
        // following rename, whose `sync_dir` issues the drive-cache barrier.
        plain_sync(temp.as_file())?;
        temp.persist(to).map_err(|e| e.error)?;
        #[cfg(unix)]
        if let Err(error) = std::fs::File::open(parent).and_then(|dir| plain_sync(&dir)) {
            if !unsupported(&error) {
                return Err(error);
            }
        }
        Ok(())
    })();
    match kept {
        Ok(()) => Ok(true),
        Err(e) if matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::FileTooLarge) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether a stick was pulled halfway through putting `path` in place. A
/// rename changes two folders, and a stick can keep the change to one: the
/// new image has left the journal and its name is still missing, or still has
/// the previous file. Upstream marked such a journal, and refused every later
/// sync of that stick.
///
/// Once the receipt is sealed, everything before it was flushed.
pub(crate) fn lost(root: &Path, journal: &Path, path: &Path, had_target: Option<bool>) -> std::io::Result<bool> {
    if journal.join(path).try_exists()? || journal.join(".sealed").try_exists()? {
        return Ok(false);
    }
    let (target, previous) = (root.join(path), journal.join(".previous").join(path));
    if !target.try_exists()? {
        return Ok(had_target == Some(false));
    }
    Ok(had_target == Some(true) && previous.try_exists()? && same_file_contents(&target, &previous)?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::durable::Publication;
    use std::path::{Path, PathBuf};

    const SONG: &str = "Contents/a/new.mp3";
    const CUES: &str = "PIONEER/USBANLZ/P1/ANLZ0000.DAT";
    const LIBRARY: &str = "PIONEER/rekordbox/export.pdb";

    fn put(root: &Path, path: &str, bytes: &[u8]) {
        std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        std::fs::write(root.join(path), bytes).unwrap();
    }

    /// A stick pulled with all three published and none verified, on which
    /// `undo` then takes back half of a rename.
    fn pulled(undo: impl FnOnce(&Path, &Path)) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), CUES, b"old cues");
        put(root.path(), LIBRARY, b"old library");
        let publication = Publication::new(root.path(), ".journal").unwrap();
        for (path, bytes) in [(SONG, &b"song"[..]), (CUES, b"new cues"), (LIBRARY, b"new library")] {
            put(publication.stage(), path, bytes);
        }
        publication.commit_retained(&[SONG, CUES, LIBRARY].map(PathBuf::from)).unwrap();
        drop(publication);
        undo(root.path(), &root.path().join(".journal"));
        root
    }

    #[test]
    fn half_a_rename_brings_the_old_set_back_and_the_stick_syncs_again() {
        let lost_song = |root: &Path, _: &Path| std::fs::remove_file(root.join(SONG)).unwrap();
        let old_cues = |root: &Path, journal: &Path| { std::fs::copy(journal.join(".previous").join(CUES), root.join(CUES)).unwrap(); };
        for undo in [&lost_song as &dyn Fn(&Path, &Path), &old_cues] {
            let root = pulled(undo);
            Publication::recover(root.path(), ".journal").unwrap();
            let read = |path: &str| std::fs::read(root.path().join(path)).ok();
            assert_eq!((read(CUES).as_deref(), read(LIBRARY).as_deref(), read(SONG)), (Some(&b"old cues"[..]), Some(&b"old library"[..]), None));
            assert!(!root.path().join(".journal").exists(), "nothing is left to stop the next sync");
            let next = Publication::new(root.path(), ".journal").unwrap();
            put(next.stage(), SONG, b"song");
            next.commit(&[PathBuf::from(SONG)]).unwrap();
            assert_eq!(read(SONG).as_deref(), Some(&b"song"[..]));
        }
    }

    #[test]
    fn a_whole_publication_is_not_taken_back() {
        let root = pulled(|_, _| {});
        Publication::recover(root.path(), ".journal").unwrap();
        assert_eq!(std::fs::read(root.path().join(LIBRARY)).unwrap(), b"new library");
        assert!(Publication::validation_pending(root.path(), ".journal"));
    }
}
