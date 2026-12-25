//! New folders on FAT, where each one notes which folder it is in.
//!
//! That note is its `..`. macOS writes it when it makes the folder, and
//! leaves it as it is when the folder moves to another. So a folder made in
//! the stage still led there once it was in the library, and a Mac's own check
//! called the stick damaged. Here a new folder is made in the folder it is
//! for, under a name of its own ([`HERE`]). From there it moves to the stage,
//! and comes back whole with its files, or it only takes its real name.
//!
//! Until that is on the drive a pull can leave such a name behind. It is
//! an empty folder, or one place with the name in the stage or beside it, or
//! a scrap. [`clear`] puts that right before the stage or the journal goes.
//! It looks where that has folders, so those are on the drive first ([`lead`]).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::{barrier_in, finish_partings, free_name, inside, list, part_from, refused, rename};
use crate::durable::Publication;
use crate::fork_fast::left;

/// A folder that waits for its real name, in the folder it is for. A number follows.
const HERE: &str = ".rbxport-new-";

/// Whether a folder on this stick notes the one it is in, and keeps that when it moves.
pub(super) fn needed(root: &Path) -> bool {
    #[cfg(test)]
    if tests::FAT.get() { return true; }
    cfg!(target_os = "macos") && crate::file_system::of(root) == crate::file_system::FileSystem::Fat
}

/// Whether `name` is one that is given here, and nothing like it.
pub fn is_unnamed_folder(name: &OsStr) -> bool {
    name.to_str().and_then(|name| name.strip_prefix(HERE)).is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Makes the folders `missing` in `root`, the ones above before those in them. Each that has its place in a folder
/// the stick has gets its real name last, with the others already in it. The drive has them all before the first gets it.
pub(super) fn make(root: &Path, journal: &Path, missing: &BTreeSet<&Path>) -> std::io::Result<()> {
    let mut tops: Vec<(PathBuf, &Path)> = Vec::new();
    let made: std::io::Result<()> = (|| {
        lead(root, journal, [])?;
        let mut made = Vec::new();
        for dir in missing.iter().copied() {
            let within = tops.iter().find_map(|(folder, top)| Some(folder.join(dir.strip_prefix(top).ok()?)));
            let folder = if let Some(within) = within { within } else {
                let folder = free_name(&root.join(dir.parent().unwrap_or(Path::new(""))), HERE)?;
                tops.push((folder.clone(), dir));
                folder
            };
            std::fs::create_dir(&folder)?;
            made.push(folder);
        }
        for folder in &made { left(Some(folder))?; }
        for above in tops.iter().filter_map(|(folder, _)| folder.parent()).collect::<BTreeSet<_>>() { left(Some(above))?; }
        barrier_in(journal)?;
        for (folder, dir) in &tops {
            rename(folder, &root.join(dir))?;
            left(folder.parent())?;
        }
        Ok(())
    })();
    // Without a pull nothing looks for them later.
    if made.is_err() { for (folder, _) in &tops { take_off(folder); } }
    made
}

/// Has the `folders` in `stage`, with all above them and `stage` itself, on the drive.
fn lead<'a>(root: &Path, stage: &Path, folders: impl IntoIterator<Item = &'a Path>) -> std::io::Result<()> {
    let mut all: BTreeSet<PathBuf> = [root, stage].map(Path::to_owned).into();
    for folder in folders {
        let folder = stage.join(folder);
        std::fs::create_dir_all(&folder)?;
        all.extend(folder.ancestors().take_while(|above| *above != stage).map(Path::to_owned));
    }
    all.iter().try_for_each(|folder| left(Some(folder)))
}

/// Makes the folders in `stage` that `folders` will arrive in or with: of each the highest one the stick does not have.
/// What is made in that afterwards is in its place already.
///
/// One after another, so that in each folder of the library only one name is ever waiting. Many at once could make its
/// list longer, and a pull can keep the end of a list without its middle: a name past the gap is back once that fills.
fn stage(root: &Path, stage: &Path, folders: impl IntoIterator<Item = PathBuf>) -> std::io::Result<()> {
    let new = |folder: PathBuf| folder.ancestors().take_while(|dir| !dir.as_os_str().is_empty() && !root.join(dir).is_dir()).last().map(Path::to_owned);
    let new: BTreeSet<PathBuf> = folders.into_iter().filter_map(new).filter(|new| !stage.join(new).is_dir()).collect();
    if new.is_empty() { return Ok(()); }
    let above: BTreeSet<&Path> = new.iter().filter_map(|new| new.parent()).collect();
    lead(root, stage, above.iter().copied())?;
    for new in &new {
        // FAT takes some names for one, and nothing brought these into one spelling.
        if stage.join(new).is_dir() { continue; }
        let here = free_name(&root.join(new.parent().unwrap_or(Path::new(""))), HERE)?;
        std::fs::create_dir(&here)?;
        // Whole before it moves. Else a pull could leave both its names as scraps, which nothing tells for one place.
        if let Err(error) = left(Some(&here)).and_then(|()| rename(&here, &stage.join(new))) {
            take_off(&here);
            return Err(error);
        }
    }
    // Their names in the library are gone before anything else is staged.
    above.iter().try_for_each(|above| left(Some(&root.join(above))))
}

impl Publication {
    /// Makes the new folders among `folders` in the stage, for files that are staged in them next. Only on FAT, and only
    /// the highest new one of each. The rest is made with the files.
    pub fn stage_folders(&self, folders: impl IntoIterator<Item = PathBuf>) -> std::io::Result<()> {
        let root = self.stage().parent().unwrap_or(Path::new("."));
        if needed(root) { stage(root, self.stage(), folders) } else { Ok(()) }
    }
}

/// [`Publication::stage_folders`] for one `folder` in the stage `at`, with those above and below it.
pub fn stage_folder(at: &Path, folder: &Path) -> std::io::Result<()> {
    if let (Some(root), Ok(path)) = (at.parent(), folder.strip_prefix(at)) {
        if !folder.is_dir() && needed(root) { stage(root, at, [path.to_owned()])?; }
    }
    std::fs::create_dir_all(folder)
}

/// Removes a folder that never got its real name, with the empty ones in it. One with a file in it stays.
fn take_off(folder: &Path) {
    let mut names = Vec::new();
    let _ = list(folder, &mut names);
    for name in names.iter().filter(|name| name.is_dir()) { let _ = std::fs::remove_dir(name); }
    let _ = std::fs::remove_dir(folder);
}

/// Lets go of what a pull left of these folders in those of the library that `places` names, with `journal` still there
/// for the other name of one.
fn clear(root: &Path, journal: &Path, places: BTreeSet<PathBuf>) -> std::io::Result<()> {
    for place in places {
        let (here, staged) = (root.join(&place), journal.join(&place));
        if !here.is_dir() { continue; }
        let (waiting, mut others): (Vec<_>, Vec<_>) = inside(&here, "")?.into_iter().partition(|folder| folder.file_name().is_some_and(is_unnamed_folder));
        if waiting.is_empty() { continue; }
        if staged.is_dir() { others.extend(inside(&staged, "")?); }
        part_from(root, journal, waiting.clone(), &others)?;
        for folder in waiting.iter().filter(|folder| folder.is_dir()) { take_off(folder); }
        left(Some(&here))?;
    }
    Ok(())
}

/// For a publication that brings `paths`. Only one that goes on or back makes such folders, and not to stage in them.
pub(super) fn clear_journal<'a>(root: &Path, journal: &Path, paths: impl Iterator<Item = &'a Path>) -> std::io::Result<()> {
    if !needed(root) { return Ok(()); }
    clear(root, journal, paths.flat_map(|path| path.ancestors().skip(1)).map(Path::to_owned).collect())
}

/// For an old `stage`: in the folders of the library that it brings something for, and in those that a sync makes others
/// in before it stages anything.
pub(super) fn clear_stage(root: &Path, stage: &Path) -> std::io::Result<()> {
    if !needed(root) { return Ok(()); }
    // One can have its other name aside in the stage by now.
    finish_partings(root, stage)?;
    let mut places: BTreeSet<PathBuf> = ["", "Contents", "PIONEER", ".PIONEER"].map(PathBuf::from).into();
    let mut left = vec![stage.to_owned()];
    while let Some(folder) = left.pop() {
        for below in inside(&folder, "")?.into_iter().filter(|below| !refused(below)) {
            places.extend(below.strip_prefix(stage).ok().map(Path::to_owned));
            left.push(below);
        }
    }
    clear(root, stage, places)
}

#[cfg(test)]
pub(super) mod tests {
    thread_local! {
        /// Has this thread treat every folder as one on FAT.
        pub static FAT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Until this goes out of scope, [`FAT`] is `fat`.
    pub struct Until(bool);
    pub fn on_fat(fat: bool) -> Until { Until(FAT.replace(fat)) }
    impl Drop for Until {
        fn drop(&mut self) { FAT.set(self.0); }
    }
}
