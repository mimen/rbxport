//! The order a publication changes a stick in, so that one pulled part-way
//! still plays. Upstream publishes in path order, where `Contents/` comes
//! before `PIONEER/`: the songs a sync removes were gone while the stick's
//! libraries still listed them.
//!
//! New files go first, which no library names yet. Then changed files, then
//! the libraries, and what only the previous libraries named goes last. A
//! rollback walks the same list backwards.

use std::path::{Path, PathBuf};

/// The player libraries, in the order they switch over. Each one's `-wal` and
/// `-shm` leave just before it: `SQLite` would replay an old log into a new
/// database found beside it (upstream #1399).
const LIBRARIES: [&str; 4] = ["exportLibrary.db", "exportSyncCore.db", "exportExt.pdb", "export.pdb"];

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    /// Nothing on the stick has this name yet.
    New,
    /// Replaces a file both generations name, such as analysis with new cues.
    Changed,
    /// Takes its audio from another name, which the previous libraries use.
    Moved,
    /// A library by its place in `LIBRARIES`, its companions first.
    Library(usize, bool),
    Record,
    Removed,
}

fn step(path: &Path, staged: bool, moved: bool, on_stick: bool) -> Step {
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let library = path.parent().and_then(Path::file_name).is_some_and(|dir| dir == "rekordbox")
        .then(|| LIBRARIES.iter().position(|library| name.starts_with(library)))
        .flatten();
    match library {
        Some(at) => Step::Library(at, name == LIBRARIES[at]),
        None if path.ends_with("rbxport/manifest.json") => Step::Record,
        None if moved => Step::Moved,
        None if !staged => Step::Removed,
        None if on_stick => Step::Changed,
        None => Step::New,
    }
}

/// Sorts `files` into publication order. `stage` holds the new images, and
/// `moved` the destinations that take their audio from another name.
pub(crate) fn sort(files: &mut Vec<PathBuf>, destination: &Path, stage: &Path, moved: &std::collections::BTreeSet<PathBuf>) {
    files.sort_by_cached_key(|path| {
        (step(path, stage.join(path).exists(), moved.contains(path), destination.join(path).exists()), path.clone())
    });
    files.dedup();
}

/// The old names of songs that only change their name. Removing them in this
/// publication makes upstream copy each song to its new name instead of
/// renaming it, so the old libraries can still play it until they are
/// replaced. None when the stick has no room for both.
pub(crate) fn old_names(destination: &Path, moves: &[(PathBuf, PathBuf)]) -> Vec<PathBuf> {
    const SPARE: u64 = 64 * 1024 * 1024;
    let size: u64 = moves.iter().filter_map(|(from, _)| std::fs::metadata(destination.join(from)).ok()).map(|meta| meta.len()).sum();
    if fs2::available_space(destination).is_ok_and(|free| free < size.saturating_mul(2).saturating_add(SPARE)) {
        return Vec::new();
    }
    // One file under two spellings has only one name to keep.
    moves.iter().filter(|(from, to)| crate::path_key(&from.to_string_lossy()) != crate::path_key(&to.to_string_lossy()))
        .map(|(from, _)| from.clone()).collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn songs_arrive_before_the_libraries_and_leave_after_them() {
        let (stick, stage) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let put = |root: &Path, path: &str| {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), b"x").unwrap();
        };
        let old = ["Contents/a/gone.mp3", "PIONEER/USBANLZ/P1/ANLZ0000.DAT", "PIONEER/rekordbox/export.pdb", "PIONEER/rekordbox/exportLibrary.db", "PIONEER/rekordbox/exportLibrary.db-wal"];
        let new = ["Contents/z/new.mp3", "PIONEER/USBANLZ/P1/ANLZ0000.DAT", "PIONEER/rbxport/manifest.json", "PIONEER/rekordbox/export.pdb", "PIONEER/rekordbox/exportExt.pdb", "PIONEER/rekordbox/exportLibrary.db"];
        old.iter().for_each(|path| put(stick.path(), path));
        new.iter().for_each(|path| put(stage.path(), path));
        let moved = [PathBuf::from("Contents/b/renamed.mp3")].into();
        let mut files: Vec<PathBuf> = old.iter().chain(&new).chain(&["Contents/b/renamed.mp3", "PIONEER/rekordbox/exportLibrary.db-shm"]).map(PathBuf::from).collect();
        sort(&mut files, stick.path(), stage.path(), &moved);
        let files: Vec<_> = files.iter().map(|path| path.to_str().unwrap()).collect();
        assert_eq!(files, [
            "Contents/z/new.mp3",
            "PIONEER/USBANLZ/P1/ANLZ0000.DAT",
            "Contents/b/renamed.mp3",
            "PIONEER/rekordbox/exportLibrary.db-shm",
            "PIONEER/rekordbox/exportLibrary.db-wal",
            "PIONEER/rekordbox/exportLibrary.db",
            "PIONEER/rekordbox/exportExt.pdb",
            "PIONEER/rekordbox/export.pdb",
            "PIONEER/rbxport/manifest.json",
            "Contents/a/gone.mp3",
        ]);
    }
}
