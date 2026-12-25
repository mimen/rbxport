//! What is free on a stick, and what a publication still writes there once its
//! stage is whole.
//!
//! A second copy of what a sync renames or replaces is made only of what fits
//! beside that. The rest goes without one: refusing a sync for it could refuse
//! the one that makes room.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::fork_fast::is_manifest;

/// One name a publication changes: whether its stage holds a file for it, and whether the stick does.
/// With neither it takes its file from another name.
#[derive(Clone, Copy, Debug)]
pub struct Change<'a> {
    pub path: &'a Path,
    pub staged: bool,
    pub there: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Room {
    pub free: u64,
    /// What the stick gives out at a time.
    pub unit: u64,
}

impl Room {
    pub fn on(root: &Path) -> std::io::Result<Self> {
        let stick = fs2::statvfs(root)?;
        Ok(Self { free: stick.available_space(), unit: stick.allocation_granularity().max(4096) })
    }

    fn whole(self, bytes: u64) -> u64 {
        bytes.div_ceil(self.unit).saturating_mul(self.unit)
    }

    /// What a file takes, with the companion that macOS can put beside it.
    #[must_use]
    pub fn file(self, bytes: u64) -> u64 {
        self.whole(bytes).saturating_add(self.unit)
    }

    /// The same for a folder.
    #[must_use]
    pub fn folder(self) -> u64 {
        self.unit.saturating_mul(2)
    }

    /// Takes `size` of it, if there is as much.
    pub fn take(&mut self, size: u64) -> bool {
        let left = self.free.checked_sub(size);
        self.free = left.unwrap_or(self.free);
        left.is_some()
    }
}

/// What the finished record takes. It is written twice, and only once the libraries have switched: a sync that
/// has no room for it then is undone.
pub(crate) fn record(room: Room, root: &Path, stage: &Path) -> u64 {
    let size = |path: PathBuf| path.metadata().map_or(0, |meta| meta.len());
    ["PIONEER", ".PIONEER"].map(|library| Path::new(library).join("rbxport/manifest.json")).iter().map(|path| {
        // The staged one does not have the times of the files yet, which are up to as much again.
        let finished = size(stage.join(path)).saturating_mul(2).max(size(root.join(path)));
        if finished == 0 { 0 } else { room.file(finished).saturating_mul(2) }
    }).sum()
}

/// What a publication still writes after it has copied what it replaces: the finished record, the folders and names of
/// what arrives, the names of what leaves, and its notes.
#[must_use]
pub fn to_finish(room: Room, root: &Path, stage: &Path, changes: &[Change<'_>]) -> u64 {
    // An entry holds 13 characters of a name, or 15 on exFAT, and there are three more at most. A companion has as many.
    let entries = |path: &Path| (path.file_name().map_or(0, |name| name.len() as u64) / 13 + 3) * 32 * 2;
    let (mut grown, mut made) = (BTreeMap::<(bool, &Path), u64>::new(), BTreeSet::new());
    for change in changes.iter().filter(|change| !(change.staged && change.there)) {
        let folder = change.path.parent().unwrap_or(Path::new(""));
        *grown.entry((change.there, folder)).or_default() += entries(change.path);
        // Only what moves needs its folders made. A new one comes with the files staged in it.
        if !change.staged && !change.there { made.extend(missing(root, change.path)); }
    }
    let grown = grown.into_iter().map(|((leaves, _), size)| if leaves { size / room.unit * room.unit } else { room.whole(size) });
    // Notes are names of empty files. The last is for what macOS and SQLite put on a stick by themselves.
    record(room, root, stage) + grown.sum::<u64>() + made.len() as u64 * room.folder() + 16 * room.unit + 1024 * 1024
}

/// What the copies take that a publication makes of all it replaces, and the folders for the files it sets aside.
#[must_use]
pub fn to_keep(room: Room, root: &Path, changes: &[Change<'_>]) -> u64 {
    let there = || changes.iter().filter(|change| change.there);
    let folders: BTreeSet<&Path> = there().flat_map(|change| change.path.ancestors().skip(1)).collect();
    // The finished record waits in three folders of its own.
    let sealed = if changes.iter().any(|change| change.staged && is_manifest(change.path)) { 3 } else { 0 };
    let copies = there().filter(|change| change.staged && !is_manifest(change.path)).filter_map(|change| root.join(change.path).metadata().ok());
    copies.map(|meta| room.file(meta.len())).sum::<u64>() + (folders.len() as u64 + sealed) * room.folder()
}

/// The folders above `path` that are not in `root`.
#[must_use]
pub fn missing<'a>(root: &Path, path: &'a Path) -> Vec<&'a Path> {
    path.ancestors().skip(1).filter(|folder| !root.join(folder).is_dir()).collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_finished_record_and_what_arrives_and_leaves_have_their_place() {
        let (stick, stage) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let room = Room { free: 0, unit: 32 * 1024 };
        let rest = |changes: &[(&str, bool, bool)]| {
            let changes: Vec<_> = changes.iter().map(|(path, staged, there)| Change { path: Path::new(path), staged: *staged, there: *there }).collect();
            to_finish(room, stick.path(), stage.path(), &changes) - 16 * room.unit - 1024 * 1024
        };
        assert_eq!(rest(&[("PIONEER/USBANLZ/P1/ANLZ0000.DAT", true, true)]), 0, "a replaced file has its name already");
        assert_eq!(rest(&[("Contents/A/new.mp3", true, false)]), room.unit, "its folder can grow");
        assert_eq!(rest(&[("Contents/A/moved.mp3", false, false)]), room.unit + 2 * room.folder());
        std::fs::create_dir_all(stick.path().join("Contents/A")).unwrap();
        assert_eq!(rest(&[("Contents/A/moved.mp3", false, false)]), room.unit, "its folders are there");
        assert_eq!(rest(&[("Contents/A/gone.mp3", false, true)]), 0, "the folder it goes to was made before");
        let many: Vec<String> = (0..1000).map(|number| format!("Contents/A/a song with a longer name {number}.mp3")).collect();
        let many: Vec<_> = many.iter().map(|path| (path.as_str(), false, true)).collect();
        assert!(rest(&many) >= 1000 * 2 * 4 * 32, "but it grows with so many names");

        let record = "PIONEER/rbxport/manifest.json";
        for (folder, size) in [(&stage, 100_000), (&stick, 150_000)] {
            std::fs::create_dir_all(folder.path().join("PIONEER/rbxport")).unwrap();
            std::fs::write(folder.path().join(record), vec![b' '; size]).unwrap();
        }
        assert_eq!(rest(&[(record, true, true)]), 2 * room.file(200_000));
        std::fs::write(stick.path().join(record), vec![b' '; 300_000]).unwrap();
        assert_eq!(rest(&[(record, true, true)]), 2 * room.file(300_000));
    }

    #[test]
    fn copies_of_what_is_replaced_have_their_place() {
        let stick = tempfile::tempdir().unwrap();
        let room = Room { free: 0, unit: 32 * 1024 };
        for (path, size) in [("PIONEER/rekordbox/export.pdb", 40_000), ("PIONEER/rbxport/manifest.json", 90_000), ("Contents/A/gone.mp3", 900_000)] {
            std::fs::create_dir_all(stick.path().join(path).parent().unwrap()).unwrap();
            std::fs::write(stick.path().join(path), vec![0; size]).unwrap();
        }
        let change = |path, staged, there| Change { path: Path::new(path), staged, there };
        let changes = [change("PIONEER/rekordbox/export.pdb", true, true), change("PIONEER/rbxport/manifest.json", true, true), change("Contents/A/gone.mp3", false, true), change("Contents/B/new.mp3", true, false)];
        // The record and a song that leaves are only set aside: in a folder of the journal, with PIONEER and two in it, and Contents and one in it.
        assert_eq!(to_keep(room, stick.path(), &changes), room.file(40_000) + (6 + 3) * room.folder());
    }

    #[test]
    fn room_is_only_taken_when_there_is_enough() {
        let mut room = Room { free: 10, unit: 1 };
        assert!(!room.take(11) && room.free == 10);
        assert!(room.take(10) && room.free == 0);
    }
}
