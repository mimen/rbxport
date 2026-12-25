//! The record of a stick while a sync still has it at hand.
//!
//! After the switch the finished stick is checked. For that upstream loads the
//! record from the stick, only to learn which files a player's own library
//! has. The sync has just written those bytes, and what the stick makes of
//! them can't matter: they are what the files must agree with, and the
//! finished record takes their place a moment later.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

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

/// The record of `destination` as it was written. `None` when it can't be read.
pub(crate) fn bytes(destination: &Path) -> Option<Vec<u8>> {
    HELD.with_borrow(|held| held.as_ref().filter(|(of, _)| of == destination).map(|(_, bytes)| bytes.clone()))
        .or_else(|| std::fs::read(crate::Manifest::path(destination)).ok())
}
