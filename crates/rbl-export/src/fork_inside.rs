//! Whether a file on the stick really is on the stick, asked once per folder.
//!
//! `checked_under` resolves the whole path of the file and of the stick for
//! every file, several times in one sync. On a stick macOS mounts through
//! `FSKit` each of those is slow, and a set of 500 songs has 1,700 files.
//! While a sync inspects the stick, a folder is resolved once, and a file in
//! it is only looked at to see that it is no link. `recheck`, just before the
//! stick is changed, forgets all of it.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

thread_local! {
    /// The stick, and the folders and files found to be on it. `None` outside an inspection.
    static INSIDE: RefCell<Option<(PathBuf, HashSet<PathBuf>)>> = const { RefCell::new(None) };
}

/// Begins remembering, or stops.
pub(crate) fn remember(on: bool) {
    INSIDE.set(on.then(Default::default));
}

/// Forgets what was found, if anything is remembered at all.
pub(crate) fn recheck() {
    INSIDE.with_borrow_mut(|inside| if let Some(inside) = inside { *inside = Default::default(); });
}

/// `true` when `path`, below `root`, is known to be on the stick or is not
/// there. `false` says nothing: the caller resolves the path itself.
pub(crate) fn known(root: &Path, path: &Path) -> bool {
    INSIDE.with_borrow_mut(|inside| {
        let Some((stick, found)) = inside else { return false };
        if stick != root {
            *stick = root.to_owned();
            found.clear();
        }
        if found.contains(path) {
            return true;
        }
        match path.symlink_metadata() {
            Ok(meta) if meta.file_type().is_symlink() => return false,
            // Like `exists`: what cannot be seen is not there.
            Err(_) => return true,
            Ok(_) => {}
        }
        let Some(folder) = path.parent().filter(|folder| folder.starts_with(root)) else { return false };
        if !found.contains(folder) {
            let resolved = folder.canonicalize().and_then(|folder| Ok(folder.starts_with(root.canonicalize()?)));
            if !resolved.unwrap_or(false) {
                return false;
            }
            found.insert(folder.to_owned());
        }
        found.insert(path.to_owned());
        true
    })
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::checked_under;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_link_off_the_stick_is_refused_with_and_without_remembering() {
        let (stick, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(elsewhere.path().join("song"), b"x").unwrap();
        std::fs::create_dir(stick.path().join("a")).unwrap();
        std::fs::write(stick.path().join("a/song"), b"x").unwrap();
        symlink(elsewhere.path(), stick.path().join("folder")).unwrap();
        symlink(elsewhere.path().join("song"), stick.path().join("a/link")).unwrap();
        symlink(stick.path().join("a/song"), stick.path().join("a/here")).unwrap();
        for on in [false, true] {
            super::remember(on);
            for _ in 0..2 {
                for good in ["a/song", "a/none", "none/none", "a/here"] {
                    assert!(checked_under(stick.path(), good).is_ok(), "{good}, remembering: {on}");
                }
                for bad in ["folder/song", "a/link", "folder", "../x", ""] {
                    assert!(checked_under(stick.path(), bad).is_err(), "{bad}, remembering: {on}");
                }
            }
        }
        // A folder that became a link is seen once the sync looks again.
        std::fs::rename(stick.path().join("a"), stick.path().join("b")).unwrap();
        symlink(elsewhere.path(), stick.path().join("a")).unwrap();
        super::recheck();
        assert!(checked_under(stick.path(), "a/song").is_err());
        super::remember(false);
    }
}
