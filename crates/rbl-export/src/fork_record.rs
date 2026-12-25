//! Reading the record a sync left on a stick.
//!
//! After the switch the finished stick is checked. For that upstream loads the
//! record from the stick, only to learn which files a player's own library
//! has. The sync has just written those bytes, and what the stick makes of
//! them can't matter: they are what the files must agree with, and the
//! finished record takes their place a moment later. So the check gets the
//! bytes the sync still has ([`holding`]).
//!
//! Any other read goes to the stick. Upstream takes every failure for "no
//! record", which is right for one that is missing, cut short or from another
//! version. A record that only failed to read once is another matter: the
//! stick's songs are then nobody's, so a sync drops those from Export Track
//! and copies the others a second time.

use std::cell::RefCell;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{ExportError, Manifest, Result};

thread_local! {
    static HELD: RefCell<Option<(PathBuf, Vec<u8>)>> = const { RefCell::new(None) };
}

/// Does `work` with `bytes` for the record of `destination`, whatever the stick has there.
pub(crate) fn holding<T>(destination: &Path, bytes: Vec<u8>, work: impl FnOnce() -> T) -> T {
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            HELD.set(None);
        }
    }
    HELD.set(Some((destination.to_owned(), bytes)));
    let _release = Release;
    work()
}

/// The record of `destination` as it was written, or `None` when there is
/// none. The bytes a sync still has come first, and then the stick is not
/// touched. What is there and does not read is tried again, but for a
/// refusal, which no wait changes.
pub(crate) fn read(destination: &Path) -> std::io::Result<Option<Vec<u8>>> {
    if let Some(bytes) = HELD.with_borrow(|held| held.as_ref().filter(|(of, _)| of == destination).map(|(_, bytes)| bytes.clone())) {
        return Ok(Some(bytes));
    }
    let path = Manifest::path(destination);
    let mut waits = [100, 400, 1000].into_iter();
    loop {
        match std::fs::read(&path) {
            Ok(bytes) => return Ok(Some(bytes)),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return Ok(None),
            Err(e) => match waits.next().filter(|_| e.kind() != ErrorKind::PermissionDenied) {
                Some(wait) => std::thread::sleep(Duration::from_millis(wait)),
                None => return Err(e),
            },
        }
    }
}

/// The read failed, whatever a second try made of it. It says nothing of what
/// changed: an interrupted sync may have been finished first. One that never
/// reads again, over a bad block, refuses every sync, and only an empty stick
/// takes one: a disk check mends no block, and to go on without the record
/// drops the songs from Export Track.
#[derive(Debug, thiserror::Error)]
#[error("The USB's record of its last sync could not be read, so RBXport stopped there. {first} format the USB, which erases everything on it, and sync again. ({0})", first = first(.0))]
struct Unread(#[source] std::io::Error);

/// What to do before that. The app says of a failing drive that it needs a
/// check before the next sync, and this must not say otherwise.
fn first(error: &std::io::Error) -> &'static str {
    if crate::is_usb_media_io(error) { "If this comes back after a disk check," } else { "Sync again. If this comes back," }
}

impl Manifest {
    /// [`Manifest::load`] for whoever goes on to write to the stick, or to
    /// choose what is written.
    ///
    /// # Errors
    /// When the record is there and does not read.
    pub fn load_to_write(destination: &Path) -> Result<Option<Self>> {
        match read(destination) {
            Ok(bytes) => Ok(bytes.and_then(|bytes| Self::parse(&bytes))),
            // Its kind and its cause stay, so a failing drive is still told apart.
            Err(e) => Err(ExportError::Io(std::io::Error::new(e.kind(), Unread(e)))),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    /// A stick with a folder in the record's place, which does not read and which nobody refuses.
    fn unreadable() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = Manifest::path(dir.path());
        std::fs::create_dir_all(&path).unwrap();
        (dir, path)
    }

    #[test]
    fn a_read_that_fails_once_is_tried_again() {
        assert!(read(tempfile::tempdir().unwrap().path()).unwrap().is_none(), "there is none");
        let (dir, path) = unreadable();
        let mended = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            let (whole, broken) = (path.with_file_name("whole"), path.with_file_name("broken"));
            std::fs::write(&whole, b"{}").unwrap();
            std::fs::rename(&path, broken).unwrap();
            std::fs::rename(whole, &path).unwrap();
        });
        let found = read(dir.path());
        mended.join().unwrap();
        // Between the two renames there is none, which a read can still meet.
        let found = found.unwrap();
        assert!(found.is_none() || found.as_deref() == Some(b"{}"), "{found:?}");
        assert_eq!(read(dir.path()).unwrap().as_deref(), Some(&b"{}"[..]));
    }

    #[test]
    fn one_that_never_reads_is_an_error_that_keeps_its_cause() {
        let (dir, _) = unreadable();
        let said = Manifest::load_to_write(dir.path()).unwrap_err();
        let ExportError::Io(said) = said else { panic!("{said}") };
        assert_eq!(said.kind(), ErrorKind::IsADirectory);
        assert!(said.to_string().starts_with("The USB's record of its last sync could not be read"), "{said}");
        assert!(!crate::is_usb_media_io(&said));
        let failing = std::io::Error::new(ErrorKind::Other, Unread(std::io::Error::from_raw_os_error(5)));
        assert!(crate::is_usb_media_io(&failing), "a failing drive is still told apart");
    }

    #[test]
    fn the_bytes_a_sync_still_has_come_before_the_stick() {
        let ((dir, _), (other, _)) = (unreadable(), unreadable());
        let since = std::time::Instant::now();
        assert_eq!(holding(dir.path(), b"held".to_vec(), || read(dir.path())).unwrap().as_deref(), Some(&b"held"[..]));
        // Three tries at the stick take a second and a half.
        assert!(since.elapsed() < Duration::from_secs(1), "the stick was not asked");
        assert!(holding(dir.path(), b"held".to_vec(), || read(other.path())).is_err(), "another stick's record is its own");
        assert!(read(dir.path()).is_err(), "and nothing is held after that");
    }
}
