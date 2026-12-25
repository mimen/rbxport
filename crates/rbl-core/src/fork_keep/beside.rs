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
//! A repair by macOS makes a folder without its list a file without bytes, and
//! that goes too.
//!
//! In the switch-over only such a folder moves whole, to the very place it was
//! made for. The journal says which those are ([`HOME`]). In every other case,
//! and after every pull, the folder is made in the library, and only files move to it.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;

use super::{barrier_in, finish_partings, free_name, inside, list, macos_own, part_from, place, refused, rename};
use crate::durable::{plain_sync, Publication};
use crate::fork_fast::{is_folder, left};

/// A folder that waits for its real name, in the folder it is for. A number follows.
const HERE: &str = ".rbxport-new-";
/// In the journal, a list of the new folders in it that were made in the folder of the library they are for.
pub(super) const HOME: &str = ".at-home";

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

/// The folders of `journal` that may move into place whole. `None` on a stick where any may. A journal without the list,
/// or with half of it, has none: files can always move by themselves.
pub(super) fn at_home(root: &Path, journal: &Path) -> std::io::Result<Option<BTreeSet<PathBuf>>> {
    if !needed(root) { return Ok(None); }
    match std::fs::read(journal.join(HOME)) {
        Ok(list) => Ok(Some(serde_json::from_slice(&list).unwrap_or_default())),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::InvalidInput) => Ok(Some(BTreeSet::new())),
        Err(error) => Err(error),
    }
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

/// The highest folder of `folder` that the stick does not have yet. All below it is new too, and arrives with it.
fn highest_new<'a>(root: &Path, folder: &'a Path) -> std::io::Result<Option<&'a Path>> {
    let mut new = None;
    for dir in folder.ancestors().take_while(|dir| !dir.as_os_str().is_empty()) {
        if is_folder(&root.join(dir))? { break; }
        new = Some(dir);
    }
    Ok(new)
}

/// Makes the folder `at` in the stage, which the stick does not have, with those `within` it: in the library first.
fn arrive(root: &Path, at: &Path, to: &Path, within: &[PathBuf]) -> std::io::Result<()> {
    let here = free_name(&root.join(at.parent().unwrap_or(Path::new(""))), HERE)?;
    let made: std::io::Result<()> = (|| {
        std::fs::create_dir(&here)?;
        for folder in within { std::fs::create_dir(here.join(folder))?; }
        // Whole before it moves. Else a pull could leave both its names as scraps, which nothing tells for one place.
        for folder in within { left(Some(&here.join(folder)))?; }
        left(Some(&here))?;
        rename(&here, to)
    })();
    if made.is_err() { take_off(&here); }
    made
}

impl Publication {
    /// Makes the folders in the stage that `folders` will arrive in or with, for files that are staged in them next. Only
    /// on FAT, and only the highest new one of each: what is made in that afterwards is in its place already.
    ///
    /// One after another, so that in each folder of the library only one name is ever waiting. Many at once could make its
    /// list longer, and a pull can keep the end of a list without its middle: a name past the gap is back once that fills.
    pub fn stage_folders(&self, folders: impl IntoIterator<Item = PathBuf>) -> std::io::Result<()> {
        self.stage_folders_unless(folders, &|| false)
    }

    /// [`Self::stage_folders`], which ends in an error when it is `cancelled`. The stage then goes with all that was made.
    pub fn stage_folders_unless(&self, folders: impl IntoIterator<Item = PathBuf>, cancelled: &dyn Fn() -> bool) -> std::io::Result<()> {
        let (root, stage) = (self.stage().parent().unwrap_or(Path::new(".")), self.stage());
        if !needed(root) { return Ok(()); }
        let mut new = BTreeSet::new();
        for folder in folders { new.extend(highest_new(root, &folder)?.filter(|new| !stage.join(new).is_dir()).map(Path::to_owned)); }
        if new.is_empty() { return Ok(()); }
        let above: BTreeSet<&Path> = new.iter().filter_map(|new| new.parent()).collect();
        lead(root, stage, above.iter().copied())?;
        let made = new.iter().try_for_each(|new| {
            if cancelled() { return Err(ErrorKind::Interrupted.into()); }
            // FAT takes some names for one, and nothing brought these into one spelling.
            if stage.join(new).is_dir() { return Ok(()); }
            arrive(root, new, &stage.join(new), &[])?;
            self.made_at_home(new);
            Ok(())
        });
        // Their names in the library are gone before anything else is staged, or the stage is deleted.
        let gone = above.iter().try_for_each(|above| left(Some(&root.join(above))));
        made.and(gone)
    }

    /// [`Self::stage_folders`] for one `folder` in the stage, with those above and below it.
    pub fn stage_folder(&self, folder: &Path) -> std::io::Result<()> {
        if !folder.is_dir() { self.stage_folders(folder.strip_prefix(self.stage()).ok().map(Path::to_owned))?; }
        std::fs::create_dir_all(folder)
    }

    fn made_at_home(&self, new: &Path) {
        self.written.1.lock().unwrap_or_else(PoisonError::into_inner).extend(place(&self.stage().join(new)));
    }

    /// Does the same for new folders that were made in the stage itself, once all is staged in them. An export has none.
    /// A backup that is put back can, and so can the settings of a blank stick. Then notes which can move whole.
    pub(crate) fn bring_home(&self, paths: &[PathBuf]) -> std::io::Result<()> {
        let (root, stage) = (self.stage().parent().unwrap_or(Path::new(".")), self.stage());
        if !needed(root) { return Ok(()); }
        let folders: BTreeSet<&Path> = paths.iter().filter_map(|path| path.parent()).collect();
        let mut new = BTreeSet::new();
        for folder in folders { new.extend(highest_new(root, folder)?.filter(|new| stage.join(new).is_dir())); }
        for new in &new {
            let staged = stage.join(new);
            // Nothing takes a folder out of a stage again, so no other can have the place of one that is noted.
            let known = place(&staged).is_some_and(|place| self.written.1.lock().unwrap_or_else(PoisonError::into_inner).contains(&place));
            if known { continue; }
            // Folders before what is in them.
            let (mut folders, mut files, mut at) = (vec![PathBuf::new()], Vec::new(), 0);
            while at < folders.len() {
                for entry in std::fs::read_dir(staged.join(&folders[at]))? {
                    let entry = entry?;
                    let path = folders[at].join(entry.file_name());
                    if entry.file_type()?.is_dir() { folders.push(path) } else { files.push(path) }
                }
                at += 1;
            }
            let above = new.parent().unwrap_or(Path::new(""));
            lead(root, stage, [above])?;
            let home = free_name(&stage.join(above), HERE)?;
            arrive(root, new, &home, &folders[1..])?;
            left(Some(&root.join(above)))?;
            for file in &files {
                match rename(&staged.join(file), &home.join(file)) {
                    // macOS moves its own beside a file along with that.
                    Err(error) if error.kind() == ErrorKind::NotFound && macos_own(file) => {}
                    done => done?,
                }
            }
            crate::durable::remove_tree(&staged)?;
            rename(&home, &staged)?;
            self.made_at_home(new);
        }
        if new.is_empty() { return Ok(()); }
        // The stage is flushed after this, with its list of names, and then becomes the journal.
        let mut list = std::fs::File::create(stage.join(HOME))?;
        list.write_all(&serde_json::to_vec(&new)?)?;
        plain_sync(&list)
    }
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
        for cut in std::fs::read_dir(&here)?.collect::<std::io::Result<Vec<_>>>()? {
            // What a repair makes of one that was half made. Only by this very name: an empty file of any other can be somebody's.
            if is_unnamed_folder(&cut.file_name()) && cut.metadata().is_ok_and(|meta| meta.is_file() && meta.len() == 0) {
                std::fs::remove_file(cut.path())?;
                left(Some(&here))?;
            }
        }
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
///
/// Nothing in it moves whole any more either. A repair of the pulled stick has made each folder note where it is in the
/// journal, and nothing here tells whether there was one.
pub(super) fn clear_journal<'a>(root: &Path, journal: &Path, paths: impl Iterator<Item = &'a Path>) -> std::io::Result<()> {
    if !needed(root) { return Ok(()); }
    // Settling makes a folder beside the record for what it keeps, also for a publication that brings no record.
    let keeps = ["PIONEER/rbxport", ".PIONEER/rbxport"].map(PathBuf::from);
    clear(root, journal, paths.flat_map(|path| path.ancestors().skip(1)).map(Path::to_owned).chain(keeps).collect())?;
    match std::fs::remove_file(journal.join(HOME)) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        done => done.and_then(|()| left(Some(journal))),
    }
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
