//! Keeping a stick's previous file while its name goes on answering.
//!
//! Upstream set a file aside with one rename and put the new one in place
//! with a second. A stick pulled between the two had no file there: no
//! library at all, when it was `export.pdb`. The previous file is copied
//! aside instead, and the new image then replaces it in one rename.

use std::collections::BTreeSet;
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};

use crate::durable::{at, flush, nfc_path, plain_sync, rename, same_file_contents, sync_dir, unsupported};
use crate::fork_fast::{is_catalog_or_record, is_manifest, left};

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
        Err(e) if no_room(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Files on their way out of the journal, by the path they go to. Each has a
/// second copy elsewhere in the journal until it has arrived.
pub(crate) const OUTGOING: &str = ".outgoing";

/// Where a file on its way to `path` waits. A pull can leave a scrap there,
/// which nothing can be written over, and then it is the next folder.
fn outgoing(journal: &Path, path: &Path) -> PathBuf {
    let mut out = journal.join(OUTGOING).join(path);
    let mut number = 2;
    while refused(&out) {
        out = journal.join(format!("{OUTGOING}-{number}")).join(path);
        number += 1;
    }
    out
}

/// Puts what `fill` writes at `path`, by way of the journal. A stick pulled
/// here can keep the file under both names or neither, which [`settle_outgoing`]
/// undoes, and no unfinished file is ever left beside the library.
fn put_with(root: &Path, journal: &Path, path: &Path, fill: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>) -> std::io::Result<()> {
    let (out, target) = (outgoing(journal, path), root.join(path));
    let (from, to) = (out.parent().unwrap_or(journal), target.parent().unwrap_or(root));
    std::fs::create_dir_all(from)?;
    let mut file = std::fs::File::create(&out)?;
    if let Err(error) = fill(&mut file) {
        drop(file);
        let _ = std::fs::remove_file(&out);
        return Err(error);
    }
    flush(&file)?;
    drop(file);
    if let Some(folder) = path.parent() { make_folders(root, journal, folder)?; }
    rename(&out, &target)?;
    left(Some(from))?;
    sync_dir(to)
}

/// Puts the finished record in place. Its sealed copy stays in the journal.
pub(crate) fn put(root: &Path, journal: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    put_with(root, journal, path, |file| file.write_all(bytes))
}

/// Puts a copy of `from`, which is in the journal and stays there, at `path`.
/// `false` when the stick has no room for one.
pub(crate) fn put_copy(root: &Path, journal: &Path, from: &Path, path: &Path) -> std::io::Result<bool> {
    let done = put_with(root, journal, path, |file| {
        let mut source = std::fs::File::open(from)?;
        std::io::copy(&mut source, file)?;
        file.set_modified(source.metadata()?.modified()?)
    });
    match done {
        Ok(()) => Ok(true),
        Err(e) if no_room(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

fn no_room(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::FileTooLarge)
}

/// Removes both names of each file a pull left on its way out of the journal.
/// Neither can be kept: they share one place, and the journal has another copy.
pub(crate) fn settle_outgoing<'a>(root: &Path, journal: &Path, paths: impl Iterator<Item = &'a Path>) -> std::io::Result<()> {
    if !journal.join(OUTGOING).try_exists()? { return Ok(()); }
    for path in paths {
        let (out, target) = (outgoing(journal, path), root.join(path));
        if doubled(&out, &target)? {
            std::fs::remove_file(&target)?;
            std::fs::remove_file(&out)?;
            left(target.parent())?;
        }
    }
    Ok(())
}

/// Puts a sealed record back that a pull took off the stick. It is written
/// after every other step, so [`lost`] would not look at it.
pub(crate) fn settle_record<'a>(root: &Path, journal: &Path, paths: impl Iterator<Item = &'a Path> + Clone) -> std::io::Result<()> {
    settle_outgoing(root, journal, paths.clone())?;
    for path in paths.filter(|path| is_manifest(path)) {
        let sealed = journal.join(".sealed").join(path);
        if readable(&sealed)? && !root.join(path).try_exists()? {
            put(root, journal, path, &std::fs::read(&sealed)?)?;
        }
    }
    Ok(())
}

fn digest(path: &Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3));
    Ok(format!("{}:{hash:016x}", bytes.len()))
}

/// Adds to the publication record what each staged library reads as.
pub(crate) fn with_digests(stage: &Path, record: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut entries: Vec<serde_json::Value> = serde_json::from_slice(record)?;
    for entry in &mut entries {
        let Some(path) = entry["path"].as_str().map(PathBuf::from) else { continue };
        if is_catalog_or_record(&path) && stage.join(&path).is_file() {
            entry["digest"] = digest(&stage.join(&path))?.into();
        }
    }
    Ok(serde_json::to_vec(&entries)?)
}

/// What the libraries of a publication read as, by path.
///
/// macOS 15 can give the files of a sync a later time some seconds after it.
/// By time alone they then look like another program's.
pub(crate) struct Digests(std::collections::BTreeMap<PathBuf, String>);

impl Digests {
    pub(crate) fn of(journal: &Path) -> std::io::Result<Self> {
        let entries: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(journal.join("publication.json"))?)?;
        Ok(Self(entries.iter().filter_map(|entry| Some((entry["path"].as_str()?.into(), entry["digest"].as_str()?.to_owned()))).collect()))
    }

    /// Whether the file at `path`, though its time is late, is this
    /// publication's own, or one that finishing it leaves as it is.
    pub(crate) fn ours(&self, root: &Path, journal: &Path, path: &Path, present: bool) -> std::io::Result<bool> {
        if !present || journal.join(path).try_exists()? { return Ok(false); }
        if !is_catalog_or_record(path) { return Ok(true); }
        Ok(self.0.get(path).is_some_and(|known| digest(&root.join(path)).is_ok_and(|now| now == *known)))
    }
}

/// Whether `path` is there to be read. A scrap is not.
pub(crate) fn readable(path: &Path) -> std::io::Result<bool> {
    match path.try_exists() {
        Err(error) if error.kind() == ErrorKind::InvalidInput => Ok(false),
        other => other,
    }
}

/// The file whose lock guards the stick, or a second one when a pull left the first as a scrap.
pub(crate) fn lock_file(root: &Path) -> PathBuf {
    let file = root.join(".rbxport-write.lock");
    if refused(&file) { root.join(".rbxport-write-2.lock") } else { file }
}

/// Gives a file the time it is now, on the stick for certain.
pub(crate) fn touch(path: &Path) -> std::io::Result<()> {
    let file = std::fs::File::options().write(true).open(path)?;
    file.set_modified(std::time::SystemTime::now())?;
    flush(&file)
}

/// A song under its old and its new name at once gets its old name back, as
/// a new copy: removing either name would free the place both point at.
/// Without room for a copy both names go, and the song counts as lost.
pub(crate) fn settle_moves(root: &Path, journal: &Path, moves: &std::collections::BTreeMap<PathBuf, PathBuf>) -> std::io::Result<()> {
    for (to, from) in moves {
        let (old, new, out) = (root.join(from), root.join(to), outgoing(journal, from));
        let (old_there, new_there) = (old.try_exists()?, new.try_exists()?);
        if old_there && doubled(&out, &old)? {
            // Stopped below, at the last step. The copy is not whole on its own any more either way.
            let spare = out.with_extension("spare");
            if copy(&old, &spare)? { swap(&[&old, &out], &spare, &old)?; }
        } else if !old_there && !new_there && readable(&out)? {
            swap(&[], &out, &old)?;
        } else if old_there && new_there && doubled(&old, &new)? {
            let copied = copy(&old, &out)?;
            if copied { swap(&[&old, &new], &out, &old)?; } else { undouble(root, &old, &new)?; }
        }
    }
    Ok(())
}

/// Removes `names`, then gives the file at `from` the name `to`.
fn swap(names: &[&Path], from: &Path, to: &Path) -> std::io::Result<()> {
    for name in names {
        std::fs::remove_file(name)?;
        left(name.parent())?;
    }
    rename(from, to)?;
    left(from.parent())?;
    sync_dir(to.parent().unwrap_or(Path::new(".")))
}

/// Before the new image takes a name over, the previous file must not share
/// its place with the one there: the image would free it. A copy looks the
/// same as a second name, so both are taken for one. The image is in the
/// journal, so a stick pulled in here goes forward.
pub(crate) fn part_previous(root: &Path, journal: &Path, steps: &[Step<'_>]) -> std::io::Result<()> {
    for step in steps.iter().filter(|step| step.present && step.from.is_none() && step.had_target == Some(true)) {
        let (target, previous) = (root.join(step.path), journal.join(".previous").join(step.path));
        if journal.join(step.path).try_exists()? && doubled(&target, &previous)? {
            let (bytes, time) = (std::fs::read(&target)?, target.metadata()?.modified()?);
            std::fs::remove_file(&target).map_err(at("replace", step.path))?;
            std::fs::remove_file(&previous)?;
            left(target.parent())?;
            crate::fork_fast::write_plain(&previous, &bytes)?;
            std::fs::File::options().write(true).open(&previous)?.set_modified(time)?;
        }
    }
    Ok(())
}

/// A name in `root` nothing has yet. The finished journal is renamed to it,
/// not moved into a folder made for it: see [`new_folder`].
pub(crate) fn free_name(root: &Path, prefix: &str) -> PathBuf {
    let mut number = u64::from(std::process::id());
    loop {
        let name = root.join(format!("{prefix}{number}"));
        if name.symlink_metadata().is_err_and(|error| error.kind() == ErrorKind::NotFound) {
            return name;
        }
        number += 1;
    }
}

/// Where a folder with a scrap in it ends up. Nothing here removes one.
const DAMAGED: &str = ".rbxport-damaged-";

/// Deletes a finished journal or an old stage, as far as the stick allows.
///
/// A file the stick was pulled while making can be a scrap: a name whose place
/// on the stick was never taken. macOS 15 will not delete one, and once
/// another file has that place, deleting the scrap would free it under that
/// file. So what holds a scrap is put aside for good, with nothing else in it,
/// for a disk repair to clear.
pub(crate) fn discard(root: &Path, folder: &Path) {
    if crate::durable::remove_tree(folder).is_err() && clear(folder, &refused) {
        let _ = std::fs::rename(folder, free_name(root, DAMAGED));
    }
}

/// Whether `path` is a scrap: the name is there, and macOS answers EINVAL to all about it.
pub(crate) fn refused(path: &Path) -> bool {
    path.symlink_metadata().is_err_and(|error| error.kind() == ErrorKind::InvalidInput)
}

/// Removes all it can below `folder`, and says whether it met a scrap.
fn clear(folder: &Path, is_scrap: &dyn Fn(&Path) -> bool) -> bool {
    let mut scrap = false;
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if is_scrap(&path) {
            scrap = true;
        } else if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            scrap |= clear(&path, is_scrap);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    let _ = std::fs::remove_dir(folder);
    scrap
}

/// The highest folder above `path` that the stick does not have yet, when all
/// that is staged in it is new. It can then move into place whole. A folder
/// made on the stick is written in two parts, its name first, and one pulled
/// in between could not be read, nor could anything be put in it later. On a
/// blank stick that is `PIONEER` with the libraries in it, once the songs are there.
pub(crate) fn new_folder(root: &Path, journal: &Path, path: &Path, arrivals: &Arrivals<'_>) -> std::io::Result<Option<PathBuf>> {
    let mut missing = Vec::new();
    for folder in path.ancestors().skip(1).filter(|folder| !folder.as_os_str().is_empty()) {
        if root.join(folder).try_exists()? {
            break;
        }
        missing.push(folder);
    }
    for folder in missing.into_iter().rev() {
        if all_new(journal, folder, &arrivals.new)? && (!arrivals.has_library(folder) || arrivals.only_left(journal, folder)?) {
            return Ok(Some(folder.to_path_buf()));
        }
    }
    Ok(None)
}

/// What a publication brings, and which of it the stick did not have.
pub(crate) struct Arrivals<'a> {
    all: Vec<&'a Path>,
    new: BTreeSet<&'a Path>,
}

impl<'a> Arrivals<'a> {
    pub(crate) fn new(entries: impl Iterator<Item = (&'a Path, bool)>) -> Self {
        let (mut all, mut new) = (Vec::new(), BTreeSet::new());
        for (path, is_new) in entries {
            all.push(path);
            if is_new { new.insert(path); }
        }
        Self { all, new }
    }

    pub(crate) fn has_library(&self, folder: &Path) -> bool {
        self.all.iter().any(|path| path.starts_with(folder) && is_catalog_or_record(path))
    }

    /// Whether nothing outside `folder` is still to come: a library may only follow what it lists.
    fn only_left(&self, journal: &Path, folder: &Path) -> std::io::Result<bool> {
        for path in &self.all {
            if !path.starts_with(folder) && !is_manifest(path) && (!self.new.contains(path) || journal.join(path).try_exists()?) { return Ok(false); }
        }
        Ok(true)
    }
}

/// Makes the folder `path` in `root` with those above it. Each is made in the
/// journal and moved into place, so a half-made one is never on the stick.
pub(crate) fn make_folders(root: &Path, journal: &Path, path: &Path) -> std::io::Result<()> {
    let mut missing: Vec<&Path> = path.ancestors().take_while(|dir| !dir.as_os_str().is_empty() && !root.join(dir).is_dir()).collect();
    while let Some(dir) = missing.pop() {
        let made = free_name(journal, ".folder-");
        std::fs::create_dir(&made)?;
        left(Some(&made))?;
        left(Some(journal))?;
        let to = root.join(dir);
        rename(&made, &to)?;
        left(Some(journal))?;
        left(to.parent())?;
    }
    Ok(())
}

fn lost_note(journal: &Path, path: &Path) -> PathBuf {
    let hash = path.to_string_lossy().bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3));
    journal.join(format!(".lost-{hash:016x}"))
}

/// Notes that a pull lost the previous file of `path`, before the new one takes its name.
pub(crate) fn note_lost(journal: &Path, path: &Path) -> std::io::Result<()> {
    crate::fork_fast::write_plain(&lost_note(journal, path), path.to_string_lossy().as_bytes())
}

pub(crate) fn was_lost(journal: &Path, path: &Path) -> std::io::Result<bool> {
    readable(&lost_note(journal, path))
}

/// For a stick with no room for a copy: a file under its name and in the
/// journal at once is read, both names go, and it is written again.
/// `false` when the two are not one file.
pub(crate) fn part_and_put(root: &Path, journal: &Path, old: &Path, path: &Path) -> std::io::Result<bool> {
    let target = root.join(path);
    if !doubled(&target, old)? { return Ok(false); }
    let (bytes, time) = (std::fs::read(old)?, old.metadata()?.modified()?);
    std::fs::remove_file(&target)?;
    std::fs::remove_file(old)?;
    left(target.parent())?;
    put_with(root, journal, path, |file| { file.write_all(&bytes)?; file.set_modified(time) })?;
    Ok(true)
}

fn all_new(journal: &Path, folder: &Path, arrivals: &BTreeSet<&Path>) -> std::io::Result<bool> {
    let mut inside = vec![folder.to_path_buf()];
    while let Some(dir) = inside.pop() {
        for entry in std::fs::read_dir(journal.join(&dir))? {
            let entry = entry?;
            let path = nfc_path(&dir.join(entry.file_name()));
            if entry.file_type()?.is_dir() {
                inside.push(path);
            } else if !arrivals.contains(path.as_path()) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Whether two names stand for one file: a rename the stick kept only the
/// first half of, the new name written and the old one not yet removed. Both
/// then have the same place on the stick, so also the same bytes and time.
fn doubled(one: &Path, other: &Path) -> std::io::Result<bool> {
    let (Ok(a), Ok(b)) = (one.symlink_metadata(), other.symlink_metadata()) else { return Ok(false) };
    Ok(a.is_file() && b.is_file() && a.modified()? == b.modified()? && same_file_contents(one, other)?)
}

/// Removes both names of a doubled file, one right after the other. Removing
/// one frees what the other still points at, so nothing may be written in
/// between, and neither can be kept.
pub(crate) fn undouble(root: &Path, one: &Path, other: &Path) -> std::io::Result<()> {
    if !doubled(one, other)? {
        return Ok(());
    }
    for path in [other, one] {
        // The two may share their folder as well, and then both are gone at once.
        match std::fs::remove_file(path) {
            Err(error) if path.try_exists().unwrap_or(false) => return Err(error),
            _ => {}
        }
    }
    let mut folder = other.parent();
    while let Some(empty) = folder.filter(|folder| *folder != root && folder.starts_with(root)) {
        if std::fs::remove_dir(empty).is_err() {
            break;
        }
        folder = empty.parent();
    }
    Ok(())
}

/// A file the new set does not have, seen under its name and in the journal
/// at once, was on its way out: it goes.
pub(crate) fn finish_removals(root: &Path, journal: &Path, steps: &[Step<'_>]) -> std::io::Result<()> {
    for step in steps.iter().filter(|step| !step.present && step.from.is_none()) {
        undouble(root, &journal.join(".previous").join(step.path), &root.join(step.path))?;
    }
    Ok(())
}

/// One file of a publication, in its order.
pub(crate) struct Step<'a> {
    pub path: &'a Path,
    pub present: bool,
    pub had_target: Option<bool>,
    /// The name its bytes come from, for a song that only moves.
    pub from: Option<&'a Path>,
}

impl Step<'_> {
    /// Flushed by itself, after everything before it (`finish`).
    fn alone(&self) -> bool {
        self.from.is_some() || is_catalog_or_record(self.path)
    }

    fn begun(&self, root: &Path, journal: &Path) -> std::io::Result<bool> {
        if let Some(from) = self.from {
            return Ok(!root.join(from).try_exists()?);
        }
        if self.present {
            return Ok(!journal.join(self.path).try_exists()?);
        }
        Ok(!root.join(self.path).try_exists()? && (self.had_target == Some(true) || journal.join(".previous").join(self.path).try_exists()?))
    }

    /// The new image has left the journal, and its name is missing or still has the previous file.
    fn halfway(&self, root: &Path, journal: &Path) -> std::io::Result<bool> {
        if let Some(from) = self.from {
            return Ok(!root.join(self.path).try_exists()? && !root.join(from).try_exists()?);
        }
        if !self.present || !self.begun(root, journal)? {
            return Ok(false);
        }
        let (target, previous) = (root.join(self.path), journal.join(".previous").join(self.path));
        if !target.try_exists()? {
            // A journal from before `had_target` stops here, as upstream has it.
            return Ok(self.had_target == Some(false) || self.had_target == Some(true) && previous.try_exists()?);
        }
        Ok(self.had_target == Some(true) && previous.try_exists()? && same_file_contents(&target, &previous)?)
    }
}

/// Whether a stick was pulled halfway through putting a file in place. A
/// rename changes two folders, and a stick can keep the change to one.
/// Upstream marked such a journal, and refused every later sync of that stick.
///
/// A file under both names is halfway too, wherever it stands.
///
/// Else only what was on its way at the end can be halfway: a step after a flush
/// says that everything before the flush is on the stick. Without that rule a
/// file published with the bytes it had before looks halfway for good.
pub(crate) fn lost(root: &Path, journal: &Path, steps: &[Step<'_>]) -> std::io::Result<bool> {
    for step in steps.iter().filter(|step| step.present && step.from.is_none()) {
        let replaced = step.had_target == Some(false) || journal.join(".previous").join(step.path).try_exists()?;
        if replaced && doubled(&journal.join(step.path), &root.join(step.path))? {
            return Ok(true);
        }
    }
    let mut last = None;
    for (at, step) in steps.iter().enumerate().rev() {
        if step.begun(root, journal)? {
            last = Some(at);
            break;
        }
    }
    let Some(last) = last else { return Ok(false) };
    if steps[last].alone() {
        return steps[last].halfway(root, journal);
    }
    for step in steps[..=last].iter().rev().take_while(|step| !step.alone()) {
        if step.halfway(root, journal)? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[allow(clippy::unwrap_used)]
mod pulls;
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[allow(clippy::unwrap_used)]
mod stick;

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::durable::Publication;
    use std::path::{Path, PathBuf};

    const SONG: &str = "Contents/a/new.mp3";
    const CUES: &str = "PIONEER/USBANLZ/P1/ANLZ0000.DAT";
    const SAME: &str = "PIONEER/Artwork/00001/a1.jpg";
    const LIBRARY: &str = "PIONEER/rekordbox/export.pdb";
    const RECORD: &str = "PIONEER/rbxport/manifest.json";
    const GONE: &str = "Contents/a/old.mp3";

    fn put(root: &Path, path: &str, bytes: &[u8]) {
        std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        std::fs::write(root.join(path), bytes).unwrap();
    }

    fn read(root: &Path, path: &str) -> Option<Vec<u8>> {
        std::fs::read(root.join(path)).ok()
    }

    /// A stick on which `done` steps of a publication were taken and none
    /// verified, and `undo` then takes back half of the last.
    fn pulled(done: usize, undo: impl FnOnce(&Path, &Path)) -> tempfile::TempDir {
        const STEPS: [(&str, Option<&[u8]>); 6] = [(SONG, Some(b"song")), (CUES, Some(b"new cues")), (SAME, Some(b"cover")), (LIBRARY, Some(b"new library")), (RECORD, Some(b"new record")), (GONE, None)];
        let root = tempfile::tempdir().unwrap();
        for (path, bytes) in [(CUES, &b"old cues"[..]), (SAME, b"cover"), (LIBRARY, b"old library"), (RECORD, b"old record"), (GONE, b"old song")] {
            put(root.path(), path, bytes);
        }
        let publication = Publication::new(root.path(), ".journal").unwrap();
        for (path, bytes) in STEPS {
            if let Some(bytes) = bytes { put(publication.stage(), path, bytes); }
        }
        publication.commit_retained(&STEPS.map(|(path, _)| PathBuf::from(path))).unwrap();
        drop(publication);
        let journal = root.path().join(".journal");
        for (path, bytes) in STEPS.iter().skip(done).rev() {
            let (target, previous) = (root.path().join(path), journal.join(".previous").join(path));
            if bytes.is_some() {
                std::fs::create_dir_all(journal.join(path).parent().unwrap()).unwrap();
                std::fs::rename(&target, journal.join(path)).unwrap();
            }
            if previous.exists() { std::fs::rename(&previous, &target).unwrap(); }
        }
        undo(root.path(), &journal);
        root
    }

    #[test]
    fn half_a_rename_brings_the_old_set_back_and_the_stick_syncs_again() {
        let no = |path: &'static str| move |root: &Path, _: &Path| std::fs::remove_file(root.join(path)).unwrap();
        let old = |path: &'static str| move |root: &Path, journal: &Path| { std::fs::copy(journal.join(".previous").join(path), root.join(path)).unwrap(); };
        // The other half: the new name is written and the old one still there.
        let both = |path: &'static str| move |root: &Path, journal: &Path| {
            std::fs::create_dir_all(journal.join(path).parent().unwrap()).unwrap();
            std::fs::hard_link(root.join(path), journal.join(path)).unwrap();
        };
        let cases: [(usize, Box<dyn Fn(&Path, &Path)>); 9] = [(1, Box::new(both(SONG))), (3, Box::new(both(CUES))), (4, Box::new(both(LIBRARY))), (1, Box::new(no(SONG))), (3, Box::new(no(SONG))), (3, Box::new(old(CUES))), (4, Box::new(old(LIBRARY))), (5, Box::new(no(RECORD))), (5, Box::new(old(RECORD)))];
        for (case, (done, undo)) in cases.into_iter().enumerate() {
            let root = pulled(done, undo);
            Publication::recover(root.path(), ".journal").unwrap();
            for (path, want) in [(SONG, None), (CUES, Some(&b"old cues"[..])), (LIBRARY, Some(b"old library")), (RECORD, Some(b"old record")), (GONE, Some(b"old song"))] {
                assert_eq!(read(root.path(), path).as_deref(), want, "case {case}: {path}");
            }
            assert!(!root.path().join(".journal").exists(), "nothing is left to stop the next sync");
            let next = Publication::new(root.path(), ".journal").unwrap();
            put(next.stage(), SONG, b"song");
            next.commit(&[PathBuf::from(SONG)]).unwrap();
            assert_eq!(read(root.path(), SONG).as_deref(), Some(&b"song"[..]));
        }
    }

    #[test]
    fn a_publication_with_nothing_halfway_goes_on() {
        // A cover published with the bytes it had looks the same before and after.
        for done in [1, 2, 4, 5, 6] {
            let root = pulled(done, |_, _| {});
            Publication::recover(root.path(), ".journal").unwrap();
            for (path, want) in [(SONG, Some(&b"song"[..])), (CUES, Some(b"new cues")), (LIBRARY, Some(b"new library")), (RECORD, Some(b"new record")), (GONE, None)] {
                assert_eq!(read(root.path(), path).as_deref(), want, "after {done}: {path}");
            }
            assert!(Publication::validation_pending(root.path(), ".journal"));
        }
    }

    #[test]
    fn a_file_not_replaced_yet_is_never_taken_for_a_doubled_one() {
        // Its new image has the very bytes and time of the file it is about to replace.
        let root = pulled(1, |root, journal| {
            std::fs::remove_file(journal.join(CUES)).unwrap();
            std::fs::hard_link(root.join(CUES), journal.join(CUES)).unwrap();
        });
        Publication::rollback_pending(root.path(), ".journal").unwrap();
        assert_eq!(read(root.path(), CUES).as_deref(), Some(&b"old cues"[..]));
    }

    #[test]
    fn a_song_on_its_way_out_under_both_names_goes() {
        let root = pulled(6, |root, journal| std::fs::hard_link(journal.join(".previous").join(GONE), root.join(GONE)).unwrap());
        Publication::recover(root.path(), ".journal").unwrap();
        assert_eq!((read(root.path(), LIBRARY).as_deref(), read(root.path(), GONE)), (Some(&b"new library"[..]), None));
    }

    #[test]
    fn a_song_half_removed_after_the_switch_does_not_undo_it() {
        let root = pulled(6, |_, journal| std::fs::remove_file(journal.join(".previous").join(GONE)).unwrap());
        Publication::recover(root.path(), ".journal").unwrap();
        assert_eq!(read(root.path(), LIBRARY).as_deref(), Some(&b"new library"[..]));
    }

    #[test]
    fn a_first_sync_makes_no_folder_on_the_stick() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("PIONEER")).unwrap();
        let publication = Publication::new(root.path(), ".journal").unwrap();
        let paths = [CUES, LIBRARY, RECORD];
        for path in paths { put(publication.stage(), path, path.as_bytes()); }
        use std::os::unix::fs::MetadataExt as _;
        let node = |root: &Path, path: &str| std::fs::metadata(root.join(path).parent().unwrap()).unwrap().ino();
        let staged = paths.map(|path| node(publication.stage(), path));
        publication.commit_retained(&paths.map(PathBuf::from)).unwrap();
        assert_eq!(paths.map(|path| node(root.path(), path)), staged);
        publication.finalize().unwrap();
        drop(publication);
        let left: Vec<_> = std::fs::read_dir(root.path()).unwrap().flatten().map(|entry| entry.file_name()).filter(|name| name.to_string_lossy().contains("rbxport-")).collect();
        assert!(left.iter().all(|name| name == ".rbxport-write.lock"), "{left:?}");
    }

    #[test]
    fn a_folder_with_a_scrap_keeps_only_the_scrap() {
        let root = tempfile::tempdir().unwrap();
        for path in ["old/.previous/a/one", "old/.previous/two", "old/.sealed/scrap", "old/three"] { put(root.path(), path, b"x"); }
        let scrap = root.path().join("old/.sealed/scrap");
        assert!(super::clear(&root.path().join("old"), &|path| path == scrap));
        let left = |folder: &str| std::fs::read_dir(root.path().join(folder)).unwrap().count();
        assert!(scrap.exists());
        assert_eq!((left("old"), left("old/.sealed")), (1, 1));
        assert!(!super::clear(&root.path().join("old"), &|_| false));
        assert!(!root.path().join("old").exists());
        // What was put aside is not a leftover to a later publication.
        put(root.path(), ".rbxport-damaged-7/.sealed/scrap", b"x");
        drop(Publication::new(root.path(), ".journal").unwrap());
        assert!(root.path().join(".rbxport-damaged-7/.sealed/scrap").exists());
    }

    /// `work` in a thread of its own; `None` when it is still at it after some seconds.
    fn ends<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let (sent, got) = std::sync::mpsc::channel();
        std::thread::spawn(move || sent.send(work()));
        got.recv_timeout(std::time::Duration::from_secs(5)).ok()
    }

    #[test]
    fn a_stick_that_no_longer_answers_ends_every_search_for_a_name() {
        // A file where a folder should be refuses every name in it, as a stick that is gone does with EIO or ENXIO.
        let root = tempfile::tempdir().unwrap();
        put(root.path(), "gone", b"x");
        let (stick, gone) = (root.path().to_owned(), root.path().join("gone"));
        assert_eq!(ends(move || super::make_folders(&stick, &gone, Path::new("new")).is_err()), Some(true), "a free name in the journal");
        // Nor when every name is refused as a scrap is, which a name with a NUL in it stands for.
        let (stick, refuses) = (root.path().to_owned(), root.path().join("\0"));
        assert_eq!(ends(move || super::put(&stick, &refuses, Path::new(RECORD), b"x").is_err()), Some(true), "a way out of the journal");
    }

    #[test]
    fn cues_another_program_changed_since_stay() {
        // The stick was pulled with the new cues in place and the old libraries. rekordbox then changed both.
        for libraries_too in [false, true] {
            let root = pulled(3, |_, _| {});
            let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
            for path in [CUES, LIBRARY].into_iter().take(1 + usize::from(libraries_too)) {
                put(root.path(), path, b"theirs");
                std::fs::File::options().write(true).open(root.path().join(path)).unwrap().set_modified(later).unwrap();
            }
            let keep = root.path().join("kept");
            if let Err(error) = Publication::recover(root.path(), ".journal") {
                assert!(crate::durable::is_device_changed(&error), "{error}");
                Publication::set_aside(root.path(), ".journal", &keep).unwrap();
            }
            assert_eq!(read(root.path(), CUES).as_deref(), Some(&b"theirs"[..]), "libraries too: {libraries_too}");
        }
    }

    #[test]
    fn times_the_driver_moved_after_the_sync_are_not_another_program() {
        let root = pulled(3, |_, _| {});
        let soon = std::time::SystemTime::now() + std::time::Duration::from_secs(12);
        for path in [SONG, CUES, SAME] { std::fs::File::options().write(true).open(root.path().join(path)).unwrap().set_modified(soon).unwrap(); }
        Publication::recover(root.path(), ".journal").unwrap();
        assert_eq!(read(root.path(), LIBRARY).as_deref(), Some(&b"new library"[..]));
    }

    #[test]
    fn a_song_that_left_goes_back_without_being_copied() {
        use std::os::unix::fs::MetadataExt as _;
        let root = pulled(6, |_, _| {});
        let song = std::fs::metadata(root.path().join(".journal/.previous").join(GONE)).unwrap().ino();
        Publication::rollback_pending(root.path(), ".journal").unwrap();
        assert_eq!(read(root.path(), GONE).as_deref(), Some(&b"old song"[..]));
        assert_eq!(std::fs::metadata(root.path().join(GONE)).unwrap().ino(), song, "songs are long, and a sync may remove hundreds");
    }

    #[test]
    fn a_new_folder_arrives_whole_and_an_old_one_is_filled() {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), "Contents/Old/one.mp3", b"1");
        let publication = Publication::new(root.path(), ".journal").unwrap();
        let paths = ["Contents/Né/Album/a.mp3", "Contents/Né/Album/b.mp3", "Contents/Né/c.mp3", "Contents/Old/two.mp3"];
        for path in paths { put(publication.stage(), path, path.as_bytes()); }
        let folder = std::fs::metadata(publication.stage().join("Contents/Né/Album")).unwrap();
        publication.commit(&paths.map(PathBuf::from)).unwrap();
        for path in paths { assert_eq!(read(root.path(), path).as_deref(), Some(path.as_bytes()), "{path}"); }
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(std::fs::metadata(root.path().join("Contents/Né/Album")).unwrap().ino(), folder.ino(), "the staged folder itself");
        assert_eq!(read(root.path(), "Contents/Old/one.mp3").as_deref(), Some(&b"1"[..]));
    }
}
