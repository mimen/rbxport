//! Whether a file on the stick really is on the stick, asked once per folder.
//!
//! `checked_under` resolves the whole path of the file and of the stick for
//! every file, several times in one sync. On a stick macOS mounts through
//! `FSKit` each of those is slow, and a set of 500 songs has 1,700 files.
//! While a sync inspects the stick, each folder and file is looked at once to
//! see that it is no link. Below a folder that is none, a path cannot lead
//! off the stick, so only a link has its path resolved. `recheck`, just
//! before the stick is changed, forgets all of it.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

/// What was found below one folder: the stick, or the staging folder on it.
#[derive(Default)]
struct Found {
    /// Folders and files that are no link, nor below one that leads away.
    inside: HashSet<PathBuf>,
    /// The folder's own path, resolved.
    real: Option<PathBuf>,
}

thread_local! {
    /// What was found, by the folder asked about. `None` outside an inspection.
    static INSIDE: RefCell<Option<HashMap<PathBuf, Found>>> = const { RefCell::new(None) };
}

/// Begins remembering, or stops.
pub(crate) fn remember(on: bool) {
    INSIDE.set(on.then(Default::default));
}

/// Forgets what was found, if anything is remembered at all.
pub(crate) fn recheck() {
    INSIDE.with_borrow_mut(|inside| if let Some(inside) = inside { inside.clear(); });
}

/// `true` when `path`, below `root`, is known to be on the stick or is not
/// there. `false` says nothing: the caller resolves the path itself.
pub(crate) fn known(root: &Path, path: &Path) -> bool {
    INSIDE.with_borrow_mut(|inside| {
        let Some(inside) = inside else { return false };
        if !inside.contains_key(root) {
            inside.insert(root.to_owned(), Found::default());
        }
        inside.get_mut(root).is_some_and(|found| found.holds(root, path))
    })
}

impl Found {
    fn holds(&mut self, root: &Path, path: &Path) -> bool {
        if self.inside.contains(path) {
            return true;
        }
        let folder = match path.symlink_metadata() {
            Ok(meta) if meta.file_type().is_symlink() => return false,
            // Like `exists`: what cannot be seen is not there.
            Err(_) => return true,
            Ok(_) => path.parent(),
        };
        if !folder.is_some_and(|folder| self.leads_inside(root, folder)) {
            return false;
        }
        self.inside.insert(path.to_owned());
        true
    }

    fn leads_inside(&mut self, root: &Path, folder: &Path) -> bool {
        if folder == root || self.inside.contains(folder) {
            return true;
        }
        let Some(above) = folder.parent().filter(|above| above.starts_with(root)) else { return false };
        if !self.leads_inside(root, above) {
            return false;
        }
        let leads = match folder.symlink_metadata() {
            // A link to another folder of the stick is as good as a folder.
            Ok(meta) if meta.file_type().is_symlink() => folder.canonicalize().is_ok_and(|folder| self.real(root).is_some_and(|root| folder.starts_with(root))),
            found => found.is_ok(),
        };
        if leads {
            self.inside.insert(folder.to_owned());
        }
        leads
    }

    fn real(&mut self, root: &Path) -> Option<&Path> {
        if self.real.is_none() {
            self.real = root.canonicalize().ok();
        }
        self.real.as_deref()
    }
}

/// The stick's own path, resolved once in an inspection.
pub(crate) fn real(stick: &Path) -> std::io::Result<PathBuf> {
    let known = INSIDE.with_borrow_mut(|inside| {
        inside.as_mut()?.entry(stick.to_owned()).or_default().real(stick).map(Path::to_owned)
    });
    known.map_or_else(|| stick.canonicalize(), Ok)
}

/// `true` when `source`, a path from the library, is certainly not the file
/// `on_stick`: that one is on the stick being inspected, and `source` is not.
/// `false` says nothing, and outside an inspection it always is.
pub(crate) fn apart(source: &Path, on_stick: &Path) -> bool {
    let stick = INSIDE.with_borrow(|inside| {
        let plain = |root: &Path| on_stick.strip_prefix(root).is_ok_and(|below| below.components().all(|part| matches!(part, Component::Normal(_))));
        inside.as_ref()?.keys().filter(|root| plain(root)).max_by_key(|root| root.as_os_str().len()).cloned()
    });
    let Some(stick) = stick else { return false };
    let (Ok(source), Ok(real)) = (source.canonicalize(), real(&stick)) else { return false };
    !source.starts_with(real) && known(&stick, on_stick)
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
        // Further down, and through a link from one folder of the stick to another.
        std::fs::create_dir_all(stick.path().join("a/deep/er")).unwrap();
        std::fs::write(stick.path().join("a/deep/er/song"), b"x").unwrap();
        std::fs::create_dir_all(elsewhere.path().join("deep")).unwrap();
        std::fs::write(elsewhere.path().join("deep/song"), b"x").unwrap();
        symlink(stick.path().join("a/deep"), stick.path().join("same")).unwrap();
        for on in [false, true] {
            super::remember(on);
            assert!(checked_under(stick.path(), "same/er/song").is_ok(), "remembering: {on}");
            assert!(checked_under(stick.path(), "folder/deep/song").is_err(), "remembering: {on}");
        }
        // A folder that became a link is seen once the sync looks again.
        std::fs::rename(stick.path().join("a"), stick.path().join("b")).unwrap();
        symlink(elsewhere.path(), stick.path().join("a")).unwrap();
        super::recheck();
        assert!(checked_under(stick.path(), "a/song").is_err());
        super::remember(false);
    }

    #[test]
    fn only_a_song_that_is_not_on_the_stick_is_apart_from_one_that_is() {
        let (stick, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for at in [stick.path().join("a"), elsewhere.path().to_owned()] {
            std::fs::create_dir_all(&at).unwrap();
            std::fs::write(at.join("song"), b"x").unwrap();
        }
        // The library's own path to a song on the stick, by way of a link.
        symlink(stick.path(), elsewhere.path().join("stick")).unwrap();
        symlink(elsewhere.path().join("song"), stick.path().join("a/link")).unwrap();
        let (song, there) = (stick.path().join("a/song"), elsewhere.path().join("song"));
        assert!(!super::apart(&there, &song), "nothing is known outside an inspection");
        super::remember(true);
        assert!(super::known(stick.path(), &song));
        assert!(super::apart(&there, &song) && !crate::same_file(&there, &song));
        assert!(!super::apart(&song, &song) && crate::same_file(&song, &song));
        let through = elsewhere.path().join("stick/a/song");
        assert!(!super::apart(&through, &song) && crate::same_file(&through, &song));
        // A link on the stick to the library's own song.
        let link = stick.path().join("a/link");
        assert!(!super::apart(&there, &link) && crate::same_file(&there, &link));
        super::remember(false);
    }
}
