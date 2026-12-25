//! Keeping a stick's previous file while its name goes on answering, and
//! putting right what a pulled stick kept of a change.
//!
//! Upstream set a file aside with one rename and put the new one in place
//! with a second. A stick pulled between the two had no file there: no
//! library at all, when it was `export.pdb`. The previous file is copied
//! aside instead, and the new image then replaces it in one rename.
//!
//! A rename across folders changes both, and a stick can keep either change
//! alone. A file under neither name is lost, and named. A file under both has
//! one place for two names, and removing one frees the place. On FAT32 the
//! other can then never be removed, and once a new song has that place, the
//! next repair of the stick can cut the song down. So recovery takes both
//! names aside before it writes anything ([`settle`]), and removes neither.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{ErrorKind, Read, Seek as _, SeekFrom, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use crate::durable::{at, flush, in_stored_form, nfc_path, plain_sync, rename, same_file_contents, sync_dir, Publication};
use crate::fork_fast::{is_catalog_or_record, is_folder, is_manifest, left, make_dir_all};

/// Copies `from` to `to` whole, with its time, under another name first, so a
/// `to` that exists is complete. `false` when the stick has no room, and the
/// caller moves the file as before.
pub(crate) fn copy(from: &Path, to: &Path) -> std::io::Result<bool> {
    copy_with(from, to, |_| ())
}

/// As [`copy`], and shows `saw` the bytes on their way.
fn copy_with(from: &Path, to: &Path, saw: impl FnMut(&[u8])) -> std::io::Result<bool> {
    let folder = to.parent().unwrap_or(Path::new("."));
    make_dir_all(folder)?;
    let part = unfinished(to)?;
    if !fill_with(&part, from, saw)? { return Ok(false); }
    std::fs::rename(&part, to)?;
    left(Some(folder))?;
    Ok(true)
}

/// Copies the libraries a publication replaces into its stage, before anything on the stick changes.
///
/// Without room for a copy a file moves aside instead, and for a moment its
/// name is gone. A player that gets the stick then has no library at all, so
/// for want of these few megabytes the sync does not start.
pub(crate) fn keep_libraries<'a>(root: &Path, stage: &Path, replaced: impl Iterator<Item = &'a Path>) -> std::io::Result<()> {
    let mut note = String::from(KEPT);
    for path in replaced.filter(|path| is_catalog_or_record(path) && !is_manifest(path)) {
        let (mut length, mut hash) = (0, NO_BYTES);
        let kept = copy_with(&root.join(path), &stage.join(".previous").join(path), |bytes| {
            length += bytes.len();
            hash = hashed(hash, bytes);
        });
        if !kept.map_err(at("keep the previous", path))? {
            return Err(std::io::Error::new(ErrorKind::StorageFull, format!(
                "The stick has no room to keep {} until the new one is in place. Its songs and libraries are as they were. Free some space on it and sync again", path.display()
            )));
        }
        note += &format!("-{}{}", short(&path.to_string_lossy()), short(&told(length, hash)));
    }
    if note == KEPT { return Ok(()); }
    // What the copies read as is told by the name of an empty file, which is there whole or not at all. A name holds
    // 255 characters. This has 17 for each file, and a library's folder has twelve files (`catalogs::FILES`).
    plain_sync(&std::fs::File::create(stage.join(note))?)?;
    left(Some(stage))
}

/// Eight characters for `text`, for a name that has to hold many of them.
fn short(text: &str) -> String {
    named_after(Path::new(text)).split_off(8)
}

/// Drops a copy of an old library that is not what was copied. Not every drive
/// writes in the order it is asked to, and such a copy must never be put back.
fn drop_torn(journal: &Path, path: &Path) -> std::io::Result<()> {
    let (copy, name) = (journal.join(".previous").join(path), short(&path.to_string_lossy()));
    let noted = std::fs::read_dir(journal)?.flatten().find_map(|entry| {
        entry.file_name().to_str()?.strip_prefix(KEPT)?.split('-').find_map(|one| one.strip_prefix(&*name).map(str::to_owned))
    });
    let Some(noted) = noted else { return Ok(()) };
    if !readable(&copy)? || noted == short(&digest(&copy)?) { return Ok(()); }
    // The old library may still be in use, and is then copied again. Else it is lost.
    if !readable(&journal.join(path))? { note_lost(journal, path)?; }
    remove(&copy)?;
    left(copy.parent())
}

/// The name [`copy`] gives a file until it is whole. Always the same for one
/// file, so that recovery finds it.
fn unfinished(to: &Path) -> std::io::Result<PathBuf> {
    let name = named_after(Path::new(to.file_name().unwrap_or_default()));
    usable(|number| to.with_file_name(format!(".part-{name}-{number}")))
}

/// Writes the bytes and time of `from` to `to`. `false` when they do not fit, and then nothing is left of it.
fn fill(to: &Path, from: &Path) -> std::io::Result<bool> {
    fill_with(to, from, |_| ())
}

/// As [`fill`], and shows `saw` the bytes on their way.
fn fill_with(to: &Path, from: &Path, mut saw: impl FnMut(&[u8])) -> std::io::Result<bool> {
    let mut source = std::fs::File::open(from)?;
    let time = source.metadata()?.modified()?;
    let mut file = std::fs::File::create(to)?;
    let filled = (|| {
        let mut buf = vec![0_u8; 256 * 1024];
        loop {
            let n = source.read(&mut buf)?;
            if n == 0 { break; }
            file.write_all(&buf[..n])?;
            saw(&buf[..n]);
        }
        file.set_modified(time)?;
        // Plain fsync (not F_FULLFSYNC). The caller has a drive barrier follow before the source goes.
        plain_sync(&file)
    })();
    drop(file);
    match filled {
        Ok(()) => Ok(true),
        Err(error) => {
            let _ = remove(to);
            if no_room(&error) { Ok(false) } else { Err(error) }
        }
    }
}

/// Has all of a file on the stick for certain, not only handed to the drive.
fn settle_file(path: &Path) -> std::io::Result<()> {
    flush(&std::fs::File::options().write(true).open(path)?)
}

fn no_room(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::FileTooLarge)
}

/// A drive barrier for all that was flushed before. The file at `path` is
/// asked for it, since not every stick flushes a folder.
pub(crate) fn barrier_at(path: &Path) -> std::io::Result<()> {
    std::fs::File::options().write(true).open(path).and_then(|file| flush(&file)).map_err(at("flush", path))
}

fn remove(path: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    crate::fork_fast::order::note(|| crate::fork_fast::order::Did::Remove(path.to_owned()));
    let folder = path.symlink_metadata().is_ok_and(|meta| meta.is_dir());
    in_stored_form(path, |path| if folder { std::fs::remove_dir(path) } else { std::fs::remove_file(path) }).map_err(at("remove", path))
}

/// The previous library is back on the stick, but for files that a pull had
/// taken off it. The stick is sound again: a sync writes what it needs of them.
///
/// Where only covers are named, the new library can be there too: see [`is_cover`].
#[derive(Debug)]
pub struct BackWithout {
    pub lost: Vec<PathBuf>,
}

impl std::fmt::Display for BackWithout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lost: Vec<_> = self.lost.iter().map(|path| path.display().to_string()).collect();
        if self.lost.iter().all(|path| is_cover(path)) { return write!(f, "An interrupted sync may have left an older cover, or none, at {}. Sync again to write it", lost.join(", ")); }
        write!(f, "The previous library is back, without {}. Sync again to write what is missing", lost.join(", "))
    }
}

impl std::error::Error for BackWithout {}

/// What the previous library came back without, when that is all that `error` says.
#[must_use]
pub fn back_without(error: &std::io::Error) -> Option<&[PathBuf]> {
    error.get_ref()?.downcast_ref::<BackWithout>().map(|back| &*back.lost)
}

/// Beside the library, what [`BackWithout`] has to say, until it was said.
const UNSAID: &str = ".rbxport-lost-";

/// Writes down what the previous library is back without, before the journal goes that shows it.
/// A stick pulled right then would have a gap that nobody was told of.
pub(crate) fn before_saying(root: &Path, lost: &[PathBuf]) -> std::io::Result<()> {
    if lost.is_empty() { return Ok(()); }
    write_note(root, UNSAID, &serde_json::to_vec(lost)?).map(drop)
}

/// The error that names `lost` and all that was not said before, or `Ok` when there is nothing to say.
pub(crate) fn say(root: &Path, mut lost: Vec<PathBuf>) -> std::io::Result<()> {
    let mut notes = Vec::new();
    for entry in std::fs::read_dir(root)?.collect::<std::io::Result<Vec<_>>>()? {
        if !entry.file_name().to_string_lossy().starts_with(UNSAID) || refused(&entry.path()) { continue; }
        // One that does not read was pulled while it was written, and the journal was still there to tell.
        lost.extend(serde_json::from_slice::<Vec<PathBuf>>(&std::fs::read(entry.path())?).unwrap_or_default());
        notes.push(entry.path());
    }
    // All of it is known here and gets said, also when the stick goes right now. A note that stays says it twice.
    for note in notes { let _ = remove(&note).and_then(|()| sync_dir(root)); }
    lost.sort();
    lost.dedup();
    if lost.is_empty() { Ok(()) } else { Err(std::io::Error::other(BackWithout { lost })) }
}

// ---- What recovery keeps in the journal ----

/// Files on their way out of the journal. Each has a second copy elsewhere in it until it has arrived.
const OUTGOING: &str = ".outgoing-";
/// The previous files that had to be parted from another name, and the notes that they are whole.
const SPARE: &str = ".spare-";
const WHOLE: &str = ".whole-";
/// Notes of previous files the stick lost.
const LOST: &str = ".lost-";
/// What the copies of the old libraries read as.
const KEPT: &str = ".kept";
/// Which two names are being parted, and where both end up.
const PARTING: &str = ".parting-";
const TWICE: &str = ".twice-";
/// When the publication last did something, once another program was seen to have written since.
const SEEN: &str = ".seen-";
/// What another program wrote and keeps.
const THEIRS: &str = ".theirs-";
/// All is in place, and only the previous files are still to be moved away.
pub(crate) const SETTLED: &str = ".settled";
const ROLLBACK: &str = ".rollback";
/// The old libraries have their names, again or still.
const AGAIN: &str = ".again";
/// Folders on their way to their place, and the empty file that is asked for the drive barrier before they go.
const MADE: &str = ".folder-";
const BARRIER: &str = ".barrier-";

fn named_after(path: &Path) -> String {
    format!("{:016x}", hashed(NO_BYTES, path.to_string_lossy().as_bytes()))
}

const NO_BYTES: u64 = 0xcbf2_9ce4_8422_2325;

/// The hash of what gave `hash` and then `bytes`.
fn hashed(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3))
}

/// The first of these names that can be written to. A pull can leave a scrap
/// under one, which nothing can be written over.
fn usable(name: impl Fn(u32) -> PathBuf) -> std::io::Result<PathBuf> {
    (1..100).map(name).find(|name| !refused(name)).ok_or_else(|| std::io::Error::other("The stick refuses every name it is given"))
}

/// Where something for the file `path` lies in the journal: beside the rest, so no folder is made for it.
fn aside(journal: &Path, kind: &str, path: &Path) -> std::io::Result<PathBuf> {
    let (name, extension) = (named_after(path), path.extension().unwrap_or_default().to_string_lossy());
    usable(|number| journal.join(format!("{kind}{name}-{number}.{extension}")))
}

/// Leaves an empty file in the journal. That is only a name: a pull leaves all of it or nothing.
pub(crate) fn note(journal: &Path, name: &str) -> std::io::Result<()> {
    let note = journal.join(name);
    if note.try_exists()? { return Ok(()); }
    #[cfg(test)]
    crate::fork_fast::order::note(|| crate::fork_fast::order::Did::Make(note.clone()));
    std::fs::File::create(note)?;
    sync_dir(journal)
}

/// Says that the publication goes back. Never written again: a mark replaced on a stick can be pulled away, halfway back.
pub(crate) fn mark_rollback(journal: &Path) -> std::io::Result<()> {
    let mark = journal.join(ROLLBACK);
    if mark.symlink_metadata().is_err_and(|error| error.kind() == ErrorKind::NotFound) { crate::durable::write(&mark, b"1") } else { Ok(()) }
}

/// Writes `bytes` to a new file in the journal, whole before anything after it begins.
fn write_note(journal: &Path, kind: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let note = free_name(journal, kind)?;
    let mut file = std::fs::File::create(&note)?;
    file.write_all(bytes)?;
    plain_sync(&file)?;
    left(Some(journal))?;
    // The barrier is last, so it is for the note's name as well. A file is asked for it: not every stick flushes a folder.
    flush(&file)?;
    Ok(note)
}

/// Notes that a pull lost the previous file of `path`, before the new one takes its name.
pub(crate) fn note_lost(journal: &Path, path: &Path) -> std::io::Result<()> {
    note(journal, &format!("{LOST}{}", named_after(path)))
}

fn was_lost(journal: &Path, path: &Path) -> std::io::Result<bool> {
    journal.join(format!("{LOST}{}", named_after(path))).try_exists()
}

/// A file went from the journal, or from the library, to what is kept beside
/// it. The old name goes first: the journal is deleted, and a file still named
/// there as well would lose its place.
pub(crate) fn moved_away(from: &Path, to: &Path) -> std::io::Result<()> {
    left(from.parent())?;
    left(to.parent())
}

/// Notes which files stay as another program wrote them, whether the rest goes `back`, and which set its libraries list.
/// The record itself is never written again: one replaced on a stick can be pulled away.
pub(crate) fn note_theirs(journal: &Path, paths: &[PathBuf], back: bool, lists: Option<Lists>) -> std::io::Result<()> {
    write_note(journal, THEIRS, &serde_json::to_vec(&(paths, back, lists))?).map(drop)
}

/// A path that names the same file on a stick gives the same text, however it is spelled. Journals of older versions
/// have accents apart from their letters, and a folder keeps the capitals it was made with.
fn unspelled(path: &Path) -> String {
    nfc_path(path).to_string_lossy().to_lowercase().to_uppercase()
}

/// The notes of a journal, read once.
pub(crate) struct Notes {
    names: BTreeSet<OsString>,
    /// As [`unspelled`].
    theirs: BTreeSet<String>,
    pub back: bool,
    /// What the libraries list that stay as another program wrote them, if any do.
    lists: Option<Lists>,
}

impl Notes {
    pub(crate) fn of(journal: &Path) -> std::io::Result<Self> {
        let mut notes = Self { names: BTreeSet::new(), theirs: BTreeSet::new(), back: false, lists: None };
        for entry in std::fs::read_dir(journal)? {
            let name = entry?.file_name();
            if name.to_string_lossy().starts_with(THEIRS) && !refused(&journal.join(&name)) {
                // One that does not read was pulled while it was written, before anything was done by it.
                if let Ok((paths, back, lists)) = serde_json::from_slice::<(Vec<PathBuf>, bool, Option<Lists>)>(&std::fs::read(journal.join(&name))?) {
                    notes.theirs.extend(paths.iter().map(|path| unspelled(path)));
                    notes.back |= back;
                    notes.lists = match (notes.lists, lists) { (Some(one), Some(other)) if one != other => Some(Lists::Either), (one, other) => one.or(other) };
                }
            }
            notes.names.insert(name);
        }
        notes.back |= notes.has(ROLLBACK);
        Ok(notes)
    }

    fn has(&self, name: &str) -> bool {
        self.names.contains(std::ffi::OsStr::new(name))
    }

    /// Whether the publication still has something to do about `path`.
    pub(crate) fn due(&self, path: &Path) -> bool {
        !self.has(SETTLED) && (self.theirs.is_empty() || !self.theirs.contains(&unspelled(path)))
    }

    /// Where the previous file of `path` is, or would be.
    pub(crate) fn previous(&self, journal: &Path, path: &Path) -> std::io::Result<PathBuf> {
        if self.has(&format!("{WHOLE}{}", named_after(path))) { aside(journal, SPARE, path) } else { Ok(journal.join(".previous").join(path)) }
    }

    /// Whether recovery is settling what another program changed.
    pub(crate) fn settling(&self) -> bool {
        self.names.iter().any(|name| name.to_string_lossy().starts_with(THEIRS))
    }

    pub(crate) fn lost(&self, path: &Path) -> bool {
        self.has(&format!("{LOST}{}", named_after(path)))
    }

    /// Whether a song only one set has stays on the stick, though the publication goes on without it, or `back`.
    /// A library that stays as another program wrote it may list it. The same goes for its cues and its cover.
    pub(crate) fn stays(&self, path: &Path, back: bool) -> bool {
        !crate::fork_keep::broken("songs-never-stay") && self.lists.is_some_and(|lists| lists != if back { Lists::Old } else { Lists::New }) && !is_catalog_or_record(path)
    }

    /// Whether a renamed song that can only have one name keeps its new one, though the rest goes back.
    pub(crate) fn keeps_new_name(&self) -> bool {
        self.lists == Some(Lists::New)
    }
}

fn is_spare(journal: &Path, path: &Path) -> std::io::Result<bool> {
    journal.join(format!("{WHOLE}{}", named_after(path))).try_exists()
}

/// As [`Notes::previous`], for the notes as they are now.
pub(crate) fn previous(journal: &Path, path: &Path) -> std::io::Result<PathBuf> {
    if is_spare(journal, path)? { aside(journal, SPARE, path) } else { Ok(journal.join(".previous").join(path)) }
}

// ---- Two names for one file ----

/// Whether two names stand for one place on the stick, where one may also be a copy of the other.
///
/// macOS numbers the files of a stick by where they begin, so such names have
/// one number, and a copy has another: `getFileID` in Apple's FATVolume.m and
/// `msdosfs_defileid` before it, and exFAT the same as measured on macOS 26.
/// Other systems make numbers up. There a copy is taken for a second name.
fn doubled(one: &Path, other: &Path) -> std::io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt as _;
        let (Ok(a), Ok(b)) = (one.symlink_metadata(), other.symlink_metadata()) else { return Ok(false) };
        Ok(a.is_file() && b.is_file() && a.len() > 0 && (a.dev(), a.ino()) == (b.dev(), b.ino()))
    }
    #[cfg(not(target_os = "macos"))]
    twins(one, other)
}

/// As [`doubled`], where the file only ever moved from one name to the other.
/// The same bytes and time then say it on every system.
fn twins(one: &Path, other: &Path) -> std::io::Result<bool> {
    // macOS 15 can have moved the time under one of the two names.
    #[cfg(target_os = "macos")]
    if doubled(one, other)? { return Ok(true); }
    let (Ok(a), Ok(b)) = (one.symlink_metadata(), other.symlink_metadata()) else { return Ok(false) };
    Ok(a.is_file() && b.is_file() && a.len() > 0 && a.modified()? == b.modified()? && same_file_contents(one, other)?)
}

/// Whether a renamed song is the same under its old and its new name, both of which are there. Then either can go.
fn same_song(old: &Path, new: &Path) -> std::io::Result<bool> {
    let (Ok(a), Ok(b)) = (old.symlink_metadata(), new.symlink_metadata()) else { return Ok(false) };
    Ok(a.is_file() && b.is_file() && a.len() > 0 && same_file_contents(old, new)?)
}

/// Refuses to touch anything while a renamed song is under both names with different bytes: one of
/// them is someone else's file. `what` is how upstream names it. The message says which, as far as
/// its time tells, for the wrong one of the two would be played as the song from then on.
pub(crate) fn refuse_changed_songs(root: &Path, journal: &Path, moves: &BTreeMap<PathBuf, PathBuf>, what: &str) -> std::io::Result<()> {
    for (to, from) in moves {
        let (old, new) = (root.join(from), root.join(to));
        let (Ok(a), Ok(b)) = (old.symlink_metadata(), new.symlink_metadata()) else { continue };
        // One that a repair cut to nothing is no file: see `drop_emptied`.
        if [&a, &b].iter().any(|meta| meta.is_file() && meta.len() == 0) || same_song(&old, &new)? { continue; }
        // With two seconds' grace for FAT, as in `published_at`.
        let since = journal.join("publication.json").metadata()?.modified()? + Duration::from_secs(2);
        let (from, to) = (from.display(), to.display());
        let advice = match (a.modified()? > since, b.modified()? > since) {
            (true, false) => format!("{from} was written by another program while a sync was unfinished, and the song itself is {to}. Move {from} off the stick, then sync again"),
            (false, true) => format!("{to} was changed by another program while a sync was unfinished, and the song itself is {from}. Move {to} off the stick, then sync again"),
            _ => format!("{from} and {to} should be one song and are two different files. Keep the right one and move the other off the stick, then sync again"),
        };
        return Err(std::io::Error::other(format!("{what}. {advice}. Nothing was changed")));
    }
    Ok(())
}

/// Takes two names for one place off the library and out of the way, both into
/// the journal. Neither is ever removed ([`discard`]): that would free the place
/// under the other. A file is cut down to the piece of the stick that both names
/// begin with, so it hardly takes room. That is only done while their numbers
/// show that they are one ([`one_place`]), and else both stay whole.
///
/// A pull can leave some of this undone. So the names are noted first, and
/// [`finish_partings`] comes before recovery writes anything.
fn part(root: &Path, journal: &Path, names: [&Path; 2]) -> std::io::Result<()> {
    part_all(root, journal, &names)
}

fn part_all(root: &Path, journal: &Path, names: &[&Path]) -> std::io::Result<()> {
    let paths: Vec<&Path> = names.iter().map(|name| name.strip_prefix(root).unwrap_or(name)).collect();
    let note = write_note(journal, PARTING, &serde_json::to_vec(&paths)?)?;
    finish_parting(root, journal, &note)
}

fn finish_parting(root: &Path, journal: &Path, note: &Path) -> std::io::Result<()> {
    // A note that does not read was pulled while it was written, before either name went.
    let paths: Vec<PathBuf> = serde_json::from_slice(&std::fs::read(note)?).unwrap_or_default();
    let names: Vec<PathBuf> = paths.iter().filter(|path| path.components().all(|part| matches!(part, Component::Normal(_)))).map(|path| root.join(path)).collect();
    // Files of one folder can be alike and still be two, such as covers.
    let folder = names.iter().any(|name| name.is_dir());
    for name in names.iter().filter(|name| name.symlink_metadata().is_ok()) {
        if names.iter().chain(&set_aside(journal)?).any(|other| one_place(name, other) || !folder && alike(name, other)) {
            // A pull can leave this name as well as the new one. Then it goes aside once more.
            rename(name, &free_name(journal, TWICE)?)?;
            left(Some(journal))?;
        } else {
            // What a doubled folder holds has one name in it, and so has a file that a repair parted.
            remove(name)?;
        }
        left(name.parent())?;
    }
    let aside = set_aside(journal)?;
    for name in aside.iter().filter(|name| aside.iter().any(|other| one_place(name, other))) {
        if name.symlink_metadata()?.is_dir() || name.metadata()?.len() < 2 { continue; }
        let file = std::fs::File::options().write(true).open(name)?;
        file.set_len(1)?;
        plain_sync(&file)?;
    }
    // Without the note nobody would know of a name that is still there.
    barrier_at(note)?;
    remove(note)?;
    left(Some(journal))
}

/// The names in the journal of what had two.
fn set_aside(journal: &Path) -> std::io::Result<Vec<PathBuf>> {
    let names = std::fs::read_dir(journal)?.map(|entry| entry.map(|entry| entry.file_name())).collect::<std::io::Result<Vec<_>>>()?;
    Ok(names.into_iter().filter(|name| name.to_string_lossy().starts_with(TWICE)).map(|name| journal.join(name)).collect())
}

/// What tells a place on the stick from any other. `None` for a scrap, and for a file without bytes, which has no place.
/// Elsewhere than on macOS nothing tells: see [`doubled`].
fn place(path: &Path) -> Option<(u64, u64)> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt as _;
        path.symlink_metadata().ok().filter(|meta| meta.is_dir() || meta.is_file() && meta.len() > 0).map(|meta| (meta.dev(), meta.ino()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        None
    }
}

/// Whether two names stand for one place. In a folder that has two names itself each file is seen twice, and has one.
fn one_place(one: &Path, other: &Path) -> bool {
    place(one).is_some_and(|here| place(other) == Some(here))
        && !(one.file_name() == other.file_name() && one.parent().and_then(place) == other.parent().and_then(place))
}

/// Whether two names of a file that only ever moved have a number each. Then a Mac numbers this stick by something
/// else than the place, and nothing shows whether they have one or two.
fn alike(one: &Path, other: &Path) -> bool {
    cfg!(target_os = "macos") && place(one) != place(other) && twins(one, other).unwrap_or(false)
}

fn finish_partings(root: &Path, journal: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(journal)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(PARTING) && !refused(&entry.path()) { finish_parting(root, journal, &entry.path())?; }
    }
    Ok(())
}

/// Parts the two `names` of the only copy of `path`, which is then in the journal for [`previous`].
/// `false` when the stick has no room for that, and nothing was done.
fn keep_spare(root: &Path, journal: &Path, path: &Path, names: [&Path; 2]) -> std::io::Result<bool> {
    if !is_spare(journal, path)? {
        let spare = aside(journal, SPARE, path)?;
        if !fill(&spare, names[0])? { return Ok(false); }
        left(Some(journal))?;
        barrier_at(&spare)?;
        note(journal, &format!("{WHOLE}{}", named_after(path)))?;
    }
    part(root, journal, names)?;
    Ok(true)
}

/// Parts whatever a pull left under two names, for a publication that goes on or `back`.
/// Without this a later step would free a place that something else has by then.
///
/// Also gives back what stays for another program's library ([`Notes::stays`]). `false` when a renamed
/// song should have both its names, and the stick has no room for that.
pub(crate) fn settle(root: &Path, journal: &Path, steps: &[Step<'_>], moves: &BTreeMap<PathBuf, PathBuf>, back: bool) -> std::io::Result<bool> {
    let notes = Notes::of(journal)?;
    let before = if back { BTreeSet::new() } else { before_theirs(journal)? };
    for step in steps.iter().filter(|step| step.from.is_none()) {
        let (target, image, kept) = (root.join(step.path), journal.join(step.path), journal.join(".previous").join(step.path));
        if step.present && step.had_target != Some(false) {
            // The copy of the previous file was not done, and that file is still in place.
            let copying = unfinished(&kept)?;
            if twins(&kept, &copying)? {
                part(root, journal, [&kept, &copying])?;
            } else if copying.try_exists()? {
                remove(&copying)?;
                left(copying.parent())?;
            }
        }
        settle_outgoing(root, journal, step.path)?;
        // Publishing a new one under two names would free its place. Nothing sends the set back for that when the previous one is
        // gone, or when another program changed a later file.
        if !back && step.present && cfg!(target_os = "macos") && (!step.replaced(journal)? || before.contains(step.path)) && doubled(&target, &image)? { take_back(root, journal, step.path)?; }
        // The previous file was lost on its way out. The new one is still here, so the way forward does not miss it.
        if !back && step.present && step.had_target == Some(true) && readable(&image)? && !target.try_exists()? && !readable(&previous(journal, step.path)?)? { note_lost(journal, step.path)?; }
        // Where the previous one is gone it can only be named then, and the place of the new one must not go with the journal.
        // Only a Mac shows for certain that the two are one.
        if back && step.present && (step.replaced(journal)? && twins(&target, &image)? || cfg!(target_os = "macos") && doubled(&target, &image)?) { part(root, journal, [&target, &image])?; }
        // What is removed is only moved, and what is replaced was copied.
        if !(if step.present { doubled(&target, &kept)? } else { twins(&target, &kept)? }) {
            let old = previous(journal, step.path)?;
            if !back && !step.present && notes.stays(step.path, back) && !target.try_exists()? && readable(&old)? { rename_back(root, journal, &old, step.path)?; }
            continue;
        }
        if !back && !step.present && !notes.stays(step.path, back) {
            part(root, journal, [&target, &kept])?;
        } else if back || !step.present {
            separate(root, journal, step.path, [&target, &kept])?;
        } else if readable(&image)? && !keep_spare(root, journal, step.path, [&target, &kept])? {
            // The new file is here, so only a way back would miss it.
            note_lost(journal, step.path)?;
            part(root, journal, [&target, &kept])?;
        }
    }
    let mut fits = true;
    for (to, from) in moves {
        settle_outgoing(root, journal, from)?;
        let (old, new) = (root.join(from), root.join(to));
        let both = notes.stays(if back { to } else { from }, back);
        // Its copy for the new name was on the way, and is made again below.
        if both && old.try_exists()? {
            let out = aside(journal, OUTGOING, to)?;
            if twins(&new, &out)? { part(root, journal, [&new, &out])?; }
        }
        if if both { doubled(&old, &new)? } else { same_song(&old, &new)? } {
            separate(root, journal, from, [&new, &old])?;
        } else if is_spare(journal, from)? && !old.try_exists()? && !new.try_exists()? {
            put_copy(root, journal, &previous(journal, from)?, from)?;
        }
        if both {
            fits &= match (old.try_exists()?, new.try_exists()?) {
                (true, false) => put_copy(root, journal, &old, to)?,
                (false, true) => put_copy(root, journal, &new, from)?,
                _ => true,
            };
        }
    }
    Ok(fits)
}

/// The name that a renamed song goes back without, for want of room for both. Another program's library may list it.
pub(crate) fn one_name<'a>(root: &Path, notes: &Notes, to: &'a Path, from: &'a Path) -> std::io::Result<Option<&'a Path>> {
    if !notes.stays(to, true) { return Ok(None); }
    Ok(match (root.join(to).try_exists()?, root.join(from).try_exists()?) { (true, false) => Some(from), (false, true) => Some(to), _ => None })
}

/// Parts the two `names` of the only copy of `path`, and puts it at `path` with a place of its own.
fn separate(root: &Path, journal: &Path, path: &Path, names: [&Path; 2]) -> std::io::Result<()> {
    if keep_spare(root, journal, path, names)? && put_copy(root, journal, &previous(journal, path)?, path)? { return Ok(()); }
    // No room for a second copy until the first is gone. A stick pulled before the file is back has lost it, and recovery says so.
    let (bytes, time) = (std::fs::read(names[0])?, names[0].metadata()?.modified()?);
    part(root, journal, names)?;
    put_with(root, journal, path, |out| {
        let mut file = std::fs::File::create(out)?;
        file.write_all(&bytes)?;
        file.set_modified(time)?;
        Ok(true)
    }).map(drop)
}

/// Takes a new file that has its name already back into the journal, with a place of its own, when a pull left it there too.
/// It is in no file until it is written again. A stick pulled in that moment has lost it, and recovery says so.
fn take_back(root: &Path, journal: &Path, path: &Path) -> std::io::Result<()> {
    let (target, image) = (root.join(path), journal.join(path));
    let (bytes, time) = (std::fs::read(&image)?, image.metadata()?.modified()?);
    part(root, journal, [&target, &image])?;
    let out = aside(journal, OUTGOING, path)?;
    let mut file = std::fs::File::create(&out)?;
    file.write_all(&bytes)?;
    file.set_modified(time)?;
    drop(file);
    settle_file(&out)?;
    rename(&out, &image).map_err(at("put back", path))?;
    left(Some(journal))?;
    left(image.parent())
}

/// Gives a file that stays for another program a place of its own, when a pull left it in the journal as well: the log
/// of a library that program wrote since. Else what the journal keeps of it would share its place.
pub(crate) fn set_apart(root: &Path, journal: &Path, path: &Path) -> std::io::Result<()> {
    let (target, kept) = (root.join(path), journal.join(".previous").join(path));
    if doubled(&target, &kept)? { separate(root, journal, path, [&target, &kept]) } else { Ok(()) }
}

/// Now that the set of an older version's journal goes on: which libraries are only late ([`Digests::ours`]). They stay as they are,
/// with the previous ones under `keep`. None when a file of the set is gone. Then this ends in an error, and the next recovery goes
/// back with all of them.
pub(crate) fn keep_late(root: &Path, journal: &Path, keep: &Path, mut digests: Digests, steps: &[Step<'_>], since: SystemTime) -> std::io::Result<Vec<PathBuf>> {
    let mut late = Vec::new();
    if !digests.older { return Ok(late); }
    digests.back = false;
    for step in steps.iter().filter(|step| step.present && step.from.is_none()) {
        let target = root.join(step.path);
        if !readable(&target)? {
            if !readable(&journal.join(step.path))? { return Ok(Vec::new()); }
        } else if digests.theirs(root, journal, step.path, true, target.metadata()?.modified()? > since)? {
            late.push(step.path.to_owned());
        }
    }
    if late.is_empty() { return Ok(late); }
    for path in &late { set_apart(root, journal, path)?; }
    // Before the first of the previous ones leaves the journal. Pulled in between, the next recovery would miss it and stop for good.
    note_theirs(journal, &late, false, None)?;
    for path in &late {
        let (old, to) = (previous(journal, path)?, keep.join("previous").join(path));
        if !readable(&old)? { continue; }
        if let Some(folder) = to.parent() { std::fs::create_dir_all(folder)?; }
        rename(&old, &to).map_err(at("keep", path))?;
        moved_away(&old, &to)?;
    }
    Ok(late)
}

/// Parts a file from its name in the journal, where [`put_with`] had it. It is put again from the journal's other copy, if there is one.
fn settle_outgoing(root: &Path, journal: &Path, path: &Path) -> std::io::Result<()> {
    let (out, target) = (aside(journal, OUTGOING, path)?, root.join(path));
    if !twins(&target, &out)? { return Ok(()); }
    if readable(&previous(journal, path)?)? { part(root, journal, [&target, &out]) } else { separate(root, journal, path, [&target, &out]) }
}

// ---- Out of the journal ----

/// Puts what `fill` writes at `path`, by way of the journal, so no unfinished
/// file is ever left beside the library. `false` when it does not fit.
fn put_with(root: &Path, journal: &Path, path: &Path, fill: impl FnOnce(&Path) -> std::io::Result<bool>) -> std::io::Result<bool> {
    let (out, target) = (aside(journal, OUTGOING, path)?, root.join(path));
    if !fill(&out)? { return Ok(false); }
    // The drive may keep the rename first, and the file would then have its name without its bytes.
    settle_file(&out)?;
    if let Some(folder) = path.parent() { make_folders(root, journal, folder)?; }
    rename(&out, &target).map_err(at("put back", path))?;
    left(Some(journal))?;
    sync_dir(target.parent().unwrap_or(root))?;
    Ok(true)
}

/// Puts the finished record in place. Its sealed copy stays in the journal.
pub(crate) fn put(root: &Path, journal: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    put_with(root, journal, path, |out| {
        let mut file = std::fs::File::create(out)?;
        file.write_all(bytes)?;
        Ok(true)
    }).map(drop)
}

/// Puts a copy of `from`, which is in the journal and stays there, at `path`.
fn put_copy(root: &Path, journal: &Path, from: &Path, path: &Path) -> std::io::Result<bool> {
    put_with(root, journal, path, |out| fill(out, from))
}

/// What recovery does before all else: `paths` are the files of the publication.
pub(crate) fn begin<'a>(root: &Path, journal: &Path, paths: impl Iterator<Item = &'a Path>, moves: &BTreeMap<PathBuf, PathBuf>) -> std::io::Result<()> {
    let paths: Vec<&Path> = paths.collect();
    if !crate::fork_keep::broken("repair-ignored") { drop_emptied(root, journal, paths.iter().copied(), moves)?; }
    drop_cut(root, journal, &paths)?;
    finish_partings(root, journal)?;
    part_kept(root, journal)?;
    for path in paths.iter().filter(|path| is_catalog_or_record(path) && !is_manifest(path)) { drop_torn(journal, path)?; }
    part_made(root, journal, &paths, moves)?;
    beside::clear_journal(root, journal, paths.iter().copied().chain(moves.iter().flat_map(|(to, from)| [to.as_path(), from.as_path()])))?;
    part_folders(root, journal, Path::new(""), &Staged::of(journal)?)
}

/// Finishes what a pull left halfway in a `recovered-<ms>`, where settling keeps what it takes off the library. A file
/// can have its name in the journal still, which is deleted in the end, or the one it was written under.
fn part_kept(root: &Path, journal: &Path) -> std::io::Result<()> {
    let mut kept = Vec::new();
    for beside in ["PIONEER", ".PIONEER"].map(|library| root.join(library).join("rbxport")).iter().filter(|beside| beside.is_dir()) {
        for folder in inside(beside, "recovered-")? { list(&folder, &mut kept)?; }
    }
    if kept.is_empty() { return Ok(()); }
    kept.sort_by_key(|name| name.file_name().is_some_and(|name| name.to_string_lossy().starts_with(".tmp")));
    let mut names = kept.clone();
    list(journal, &mut names)?;
    let mut seen: BTreeMap<(u64, u64), PathBuf> = BTreeMap::new();
    for name in names.into_iter().filter(|name| name.is_file()) {
        let Some(place) = place(&name) else { continue };
        match seen.get(&place) {
            Some(first) => separate(root, journal, first.strip_prefix(root).unwrap_or(first), [first, &name])?,
            None if name.starts_with(journal) => {}
            None => { seen.insert(place, name); }
        }
    }
    Ok(())
}

/// Parts an empty folder that a pull left in its place and in the journal, where [`make_folders`] made it.
/// It is made again when something needs it. One that is not empty has something of another program's: [`let_go`].
fn part_made(root: &Path, journal: &Path, paths: &[&Path], moves: &BTreeMap<PathBuf, PathBuf>) -> std::io::Result<()> {
    let made = inside(journal, MADE)?;
    if made.is_empty() { return Ok(()); }
    let named = paths.iter().copied().chain(moves.iter().flat_map(|(to, from)| [to.as_path(), from.as_path()]));
    let mut folders: BTreeSet<PathBuf> = named.flat_map(|path| path.ancestors().skip(1)).filter(|folder| !folder.as_os_str().is_empty()).map(|folder| root.join(folder)).collect();
    // What settling keeps is beside the record.
    if let Some(record) = paths.iter().find(|path| is_manifest(path)).and_then(|path| path.parent()).map(|folder| root.join(folder)).filter(|folder| folder.is_dir()) { folders.extend(inside(&record, "")?); }
    part_from(root, journal, made, &folders.into_iter().collect::<Vec<_>>())
}

/// Parts those of the folders `made` that are one of `folders` too, or lets them go.
fn part_from(root: &Path, journal: &Path, made: Vec<PathBuf>, folders: &[PathBuf]) -> std::io::Result<()> {
    for made in made.into_iter().filter(|made| !refused(made)) {
        let folder = folders.iter().find(|folder| same_folder(folder, &made));
        // By both names: a repair can take either of them away before the parting is finished.
        let mut names = Vec::new();
        for name in folder.into_iter().chain([&made]) { list(name, &mut names)?; }
        // One that waited beside its place has only folders in it that were made with it, or else what is staged.
        let waited = made.file_name().is_some_and(beside::is_unnamed_folder);
        let ours = |name: &PathBuf| macos_own(name) || waited && (name.is_dir() || folder.is_some_and(|folder| folder.starts_with(journal)));
        if !names.iter().all(ours) {
            // Without its name in the library, which a repair can take, nothing tells where it belongs.
            let_go(root, journal, &made, folder.and_then(|folder| folder.strip_prefix(root).ok()).or(made.file_name().map(Path::new)).unwrap_or(Path::new(MADE)))?;
        } else if let Some(folder) = folder {
            names.extend([folder.clone(), made]);
            part_all(root, journal, &names.iter().map(PathBuf::as_path).collect::<Vec<_>>())?;
        }
    }
    Ok(())
}

/// Notes which of `names`, below `base`, are another program's and stay. `false` when none is.
fn note_kept(base: &Path, journal: &Path, names: &[PathBuf], theirs: impl Fn(&Path, &Path) -> bool) -> std::io::Result<bool> {
    let paths = || names.iter().filter_map(|name| Some((name.strip_prefix(base).ok()?, name)));
    let kept: Vec<PathBuf> = paths().filter(|(path, name)| theirs(path, name)).map(|(path, _)| path.to_owned()).collect();
    if !kept.is_empty() {
        // New folders go before the libraries, but for the ones that these and the record are in. So no library had
        // changed when this one was halfway, and nothing tells that any more after this.
        if !paths().any(|(path, _)| is_catalog_or_record(path)) { note(journal, AGAIN)?; }
        note_theirs(journal, &kept, true, None)?;
    }
    Ok(!kept.is_empty())
}

/// Takes the name `from` of a folder with another program's files out of the journal, which is deleted in the end, to
/// where nothing is. The library keeps the folder, as `path`: one of two names can't be removed without the place of
/// both. A later repair takes one of them, and when that is the library's, its files are here.
fn let_go(root: &Path, journal: &Path, from: &Path, path: &Path) -> std::io::Result<()> {
    let to = free_name(root, DAMAGED)?.join(path);
    let above = to.parent().unwrap_or(root);
    std::fs::create_dir_all(above)?;
    for folder in above.ancestors().take_while(|folder| folder.starts_with(root)) { left(Some(folder))?; }
    // The drive could keep the move and not the folder it goes to.
    barrier_in(journal)?;
    rename(from, &to)?;
    left(from.parent())?;
    left(to.parent())
}

/// The folders in `folder` whose names begin with `start`.
fn inside(folder: &Path, start: &str) -> std::io::Result<Vec<PathBuf>> {
    let entries = std::fs::read_dir(folder)?.collect::<std::io::Result<Vec<_>>>()?;
    Ok(entries.into_iter().filter(|entry| entry.file_name().to_string_lossy().starts_with(start) && entry.file_type().is_ok_and(|kind| kind.is_dir())).map(|entry| entry.path()).collect())
}

/// Where v1.14.1 put a finished journal, in a folder made for it. It flushed nothing before that, so a pull can leave the
/// journal under its old name too, and a file of the library in the journal.
const FINISHED: &str = "completed";

/// Gives each file of the library that has a second name in `finished` a place of its own.
fn part_finished(root: &Path, finished: &Path) -> std::io::Result<()> {
    finish_partings(root, finished)?;
    let mut names = Vec::new();
    list(finished, &mut names)?;
    for name in names.iter().filter(|name| name.is_file()) {
        let path = name.strip_prefix(finished).map_err(std::io::Error::other)?;
        let path = path.strip_prefix(".previous").unwrap_or(path);
        if one_place(&root.join(path), name) { separate(root, finished, path, [&root.join(path), name])?; }
    }
    Ok(())
}

/// As [`part_made`], for an old stage, which has what [`Publication::make_folders`] made on the stick as well.
fn part_early(root: &Path, stage: &Path) -> std::io::Result<()> {
    finish_partings(root, stage)?;
    let made = inside(stage, MADE)?;
    if made.is_empty() { return Ok(()); }
    let mut folders: Vec<PathBuf> = inside(root, "")?.into_iter().filter(|folder| folder.file_name().is_some_and(|name| !name.to_string_lossy().starts_with(".rbxport-"))).collect();
    for above in folders.clone() {
        match inside(&above, "") {
            Ok(below) => folders.extend(below),
            // macOS has folders at the top of a stick that nobody else may list, and a scrap can't be.
            Err(error) if matches!(error.kind(), ErrorKind::PermissionDenied | ErrorKind::InvalidInput) => {}
            Err(error) => return Err(error),
        }
    }
    part_from(root, stage, made, &folders)
}

/// Parts a new folder that a pull left on the stick and in the journal at once.
///
/// What is made in it under one name is in it under the other, and goes with
/// the journal. What was staged in it the stick can do without, so that goes
/// from both, and the publication can then only go back.
///
/// Another program can have written in it since, for macOS 15 repairs no stick
/// that was pulled. Then the folder stays, with a note of what is theirs in
/// it, or can't be told, and going back only takes out what was staged.
fn part_folders(root: &Path, journal: &Path, inside: &Path, staged_files: &Staged) -> std::io::Result<()> {
    for entry in std::fs::read_dir(journal.join(inside))? {
        let entry = entry?;
        // The journal's own are hidden, and nothing is published from them.
        if !entry.file_type()?.is_dir() || inside.as_os_str().is_empty() && entry.file_name().as_encoded_bytes().starts_with(b".") { continue; }
        let folder = inside.join(entry.file_name());
        let (published, staged) = (root.join(&folder), journal.join(&folder));
        let doubled = same_folder(&published, &staged);
        let mut names = Vec::new();
        // The folder above it in the journal changed when it left there.
        let time = |path: &Path| path.metadata().and_then(|meta| meta.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
        let last = time(&journal.join("publication.json")).max(time(&journal.join(inside)));
        if !doubled {
            if published.symlink_metadata().is_err_and(|error| error.kind() == ErrorKind::NotFound) {
                // A repair can have taken the library's name of it, and with that what another program put there.
                let _ = list(&staged, &mut names);
                if note_kept(journal, journal, &names, |path, name| staged_files.theirs(path, name, last) == Some(true))? {
                    if let Some(above) = folder.parent() { make_folders(root, journal, above)?; }
                    rename(&staged, &published)?;
                    left(staged.parent())?;
                    left(published.parent())?;
                }
                continue;
            }
            part_folders(root, journal, &folder, staged_files)?;
            continue;
        }
        // By both names: a repair can take either of them away before the parting is finished.
        list(&published, &mut names)?;
        // Before the mark, which says that all is known. The note has it too.
        if note_kept(root, journal, &names, |path, name| staged_files.theirs(path, name, last) != Some(false))? {
            let_go(root, journal, &staged, &folder)?;
            continue;
        }
        mark_rollback(journal)?;
        list(&staged, &mut names)?;
        names.extend([published, staged]);
        part_all(root, journal, &names.iter().map(PathBuf::as_path).collect::<Vec<_>>())?;
    }
    Ok(())
}

/// Whether two names stand for one folder, as [`doubled`] says it of files. Elsewhere than on macOS nothing tells.
fn same_folder(one: &Path, other: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt as _;
        let (Ok(a), Ok(b)) = (one.symlink_metadata(), other.symlink_metadata()) else { return false };
        a.is_dir() && b.is_dir() && (a.dev(), a.ino()) == (b.dev(), b.ino())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (one, other);
        false
    }
}

/// Adds all that is below `folder`, what a folder holds before the folder itself. Nothing can be read below a scrap.
fn list(folder: &Path, names: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && !refused(&entry.path()) { list(&entry.path(), names)?; }
        names.push(entry.path());
    }
    Ok(())
}

/// Removes the names a repair of the stick left without a file.
///
/// macOS repairs a pulled stick when it is plugged in again. Of two names for
/// one place it cuts the second it meets to no bytes, and one whose place is
/// free as well (`remove_or_truncate` in Apple's lib_fsck_msdos/dir.c). Taken
/// for a file, such a name stops recovery, or is published as an empty song.
fn drop_emptied<'a>(root: &Path, journal: &Path, paths: impl Iterator<Item = &'a Path>, moves: &BTreeMap<PathBuf, PathBuf>) -> std::io::Result<()> {
    let record: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(journal.join("publication.json"))?)?;
    let empty: BTreeSet<&str> = record.iter().filter(|entry| entry["empty"] == true).filter_map(|entry| entry["path"].as_str()).collect();
    let mut names = Vec::new();
    for path in paths.filter(|path| !path.to_str().is_some_and(|path| empty.contains(path))) {
        names.extend([root.join(path), journal.join(path), journal.join(".previous").join(path)]);
        if is_manifest(path) { names.push(journal.join(".sealed").join(path)); }
    }
    names.extend(moves.iter().flat_map(|(to, from)| [root.join(to), root.join(from)]));
    for name in names {
        if name.symlink_metadata().is_ok_and(|meta| meta.is_file() && meta.len() == 0) {
            remove(&name)?;
            left(name.parent())?;
        }
    }
    Ok(())
}

/// Whether the library or the cue file at a path was cut, by what it says itself, where a sync had written this many
/// bytes. Only `true` when that is certain: another program may have written a shorter one.
pub type Cut = fn(&Path, u64) -> bool;

static CUT: OnceLock<Cut> = OnceLock::new();

/// Has recovery ask `cut`, since the libraries can't be read here. Without it no file counts as cut.
pub fn cut_is_told_by(cut: Cut) {
    let _ = CUT.set(cut);
}

/// Takes away what is left of a library or a cue file of ours that a repair of the stick cut, as [`drop_emptied`] does
/// where nothing is left. An old one comes back from its copy. A new one can't, so the publication goes back.
///
/// Such a file reads as nothing the journal knows, and would be taken for another program's.
fn drop_cut(root: &Path, journal: &Path, paths: &[&Path]) -> std::io::Result<()> {
    let known = Digests::of(journal)?;
    for path in paths.iter().filter(|path| !path.starts_with("Contents") && !is_manifest(path)) {
        let target = root.join(path);
        if !readable(&target)? || !target.is_file() { continue; }
        let (image, kept, free) = (journal.join(path), Some(previous(journal, path)?).filter(|kept| kept.is_file()), known.free.contains(&unspelled(path)));
        if readable(&image)? {
            // Two names of one place are parted, see [`part`]: removing one would free the other.
            let cut = |whole: &Path| !one_place(&target, whole) && cut_from(&target, whole).unwrap_or(false);
            if kept.as_deref().is_some_and(cut) || (free || kept.is_some()) && cut(&image) {
                remove(&target)?;
                left(target.parent())?;
            }
        } else if (kept.is_some() || free) && known.cut(path, &target)? && !kept.is_some_and(|kept| same_file_contents(&target, &kept).unwrap_or(false)) {
            mark_rollback(journal)?;
        }
    }
    Ok(())
}

/// Whether the file at `there` is the beginning of the one at `whole`, with nothing after it or only zeros.
fn cut_from(there: &Path, whole: &Path) -> std::io::Result<bool> {
    if !ends_early(there, whole.metadata()?.len())? { return Ok(false); }
    let (there, whole) = (std::fs::read(there)?, std::fs::read(whole)?);
    let end = there.iter().rposition(|byte| *byte != 0).map_or(0, |at| at + 1);
    Ok(there != whole && whole.starts_with(&there[..end]))
}

/// Whether the file at `there` is shorter than `size`, or as long and blank at its end.
fn ends_early(there: &Path, size: u64) -> std::io::Result<bool> {
    let (mut file, mut end) = (std::fs::File::open(there)?, [0; 64]);
    let length = file.metadata()?.len();
    if length != size || size < 64 { return Ok(length < size); }
    file.seek(SeekFrom::End(-64))?;
    file.read_exact(&mut end)?;
    Ok(end.iter().all(|byte| *byte == 0))
}

/// Puts a sealed record back that a pull took off the stick. It is written
/// after every other step, so [`lost`] would not look at it.
pub(crate) fn settle_record<'a>(root: &Path, journal: &Path, paths: impl Iterator<Item = &'a Path>) -> std::io::Result<()> {
    for path in paths.filter(|path| is_manifest(path)) {
        let (out, target, sealed) = (aside(journal, OUTGOING, path)?, root.join(path), journal.join(".sealed").join(path));
        if twins(&target, &out)? { part(root, journal, [&target, &out])?; }
        if readable(&sealed)? && !target.try_exists()? {
            put(root, journal, path, &std::fs::read(&sealed)?)?;
        }
    }
    Ok(())
}

/// One step of a rollback, after [`settle`]. `false` when the previous file is not on the stick any more.
pub(crate) fn put_back(root: &Path, journal: &Path, path: &Path, present: bool, had_target: Option<bool>, notes: &Notes) -> std::io::Result<bool> {
    let (old, target) = (previous(journal, path)?, root.join(path));
    if !readable(&old)? {
        // It stays for a library that may list it, and that has to be said when it isn't there: it went aside with its second name, or waits.
        if had_target == Some(false) && notes.stays(path, true) { return Ok(!present || target.try_exists()?); }
        // A sealed record is in place for certain, though a pull can keep its image in the journal as well.
        let arrived = present && target.try_exists()? && (!readable(&journal.join(path))? || is_sealed(root, journal, path)?);
        if arrived && had_target == Some(false) && !journal.join(".rejected").join(path).try_exists()? {
            remove(&target)?;
            sync_dir(target.parent().unwrap_or(root))?;
        }
        if arrived && had_target == Some(true) && !is_back(root, journal, path)? {
            let new = is_new(root, journal, path)?;
            // Beside the old set the new library would be a mix, which every later sync refuses. The next one writes it again.
            if new == Some(true) && is_catalog_or_record(path) {
                remove(&target)?;
                sync_dir(target.parent().unwrap_or(root))?;
            }
            // Cues or a song that nothing tells are named as well. The next sync compares them with the library's.
            if new != Some(false) { return Ok(false); }
        }
        return Ok(had_target != Some(true) || target.try_exists()? && !was_lost(journal, path)?);
    }
    // The new file never left the journal, so the previous one still has its name, unless a pull kept only the new name.
    if present && !is_spare(journal, path)? && readable(&journal.join(path))? && target.try_exists()? && same_file_contents(&target, &old)? { return Ok(true); }
    if present || is_spare(journal, path)? {
        // The library is never without the file, and the journal keeps it until all of the previous set is back.
        if put_copy(root, journal, &old, path)? { return Ok(true); }
        if target.try_exists()? {
            // No room beside the new file, so that goes first.
            remove(&target)?;
            left(target.parent())?;
            if put_copy(root, journal, &old, path)? { return Ok(true); }
        }
    }
    // Songs are long, and a sync can remove hundreds: they only get their names back.
    rename_back(root, journal, &old, path)?;
    Ok(true)
}

/// Whether a rollback of an older version has put the previous file back at `path`. That one took the new file off first.
fn is_back(root: &Path, journal: &Path, path: &Path) -> std::io::Result<bool> {
    let new = journal.join(".rejected").join(path);
    Ok(readable(&new)? && !same_file_contents(&root.join(path), &new)?)
}

/// Whether the file at `path` is the one that was staged, not the one it replaces. `None` when that can't be told: a journal
/// of an older version says nothing of either. Of cues or a song ours says no more than how long they are.
fn is_new(root: &Path, journal: &Path, path: &Path) -> std::io::Result<Option<bool>> {
    if is_sealed(root, journal, path)? { return Ok(Some(true)); }
    let (target, digests) = (root.join(path), Digests::of(journal)?);
    if is_catalog_or_record(path) {
        let Some(known) = digests.libraries.get(path) else { return Ok(None) };
        return Ok(Some(digest(&target)? == *known));
    }
    let Some(size) = digests.staged.0.get(&unspelled(path)).copied().flatten() else { return Ok(None) };
    Ok(Some(target.metadata()?.len() == size))
}

/// Whether the record is in its place as the sync sealed it, after every other step.
fn is_sealed(root: &Path, journal: &Path, path: &Path) -> std::io::Result<bool> {
    let sealed = journal.join(".sealed").join(path);
    Ok(is_manifest(path) && readable(&sealed)? && readable(&root.join(path))? && same_file_contents(&root.join(path), &sealed)?)
}

/// Whether the set can go back though an older version gave up on it. That version left the name of a new file which the
/// pull had lost, in `note`, and put a copy of the previous one in its place, which another program can have written to
/// since. A repair that has begun goes on by itself.
pub(crate) fn old_one_is_here(root: &Path, journal: &Path, note: &Path) -> std::io::Result<bool> {
    let path = PathBuf::from(String::from_utf8_lossy(&std::fs::read(note)?).into_owned());
    Ok(!journal.join(".rejected").try_exists()? && (!root.join(&path).try_exists()? || readable(&previous(journal, &path)?)?))
}

/// Whether `path` is a cover. A sync that follows recovery compares each with the library's and writes those that differ,
/// so recovery can go on without one, and need not know whether the file in its place is the old one or the new one.
/// Of a song, its cues or a library it has to know: the stick would play the wrong one.
pub(crate) fn is_cover(path: &Path) -> bool {
    let mut names = path.iter();
    names.next().is_some_and(|root| root == "PIONEER" || root == ".PIONEER") && names.next().is_some_and(|folder| folder == "Artwork")
}

/// Whether the set can go on though an older version gave up on it, as `note` says. It did for a cover too, when a pull
/// had lost the new one's image and the previous one. Then the note goes.
pub(crate) fn gave_up_on_a_cover(journal: &Path, note: &Path) -> std::io::Result<bool> {
    let path = PathBuf::from(String::from_utf8_lossy(&std::fs::read(note)?).into_owned());
    if !is_cover(&path) || journal.join(".rejected").try_exists()? || previous(journal, &path)?.try_exists()? { return Ok(false); }
    remove(note)?;
    sync_dir(journal)?;
    Ok(true)
}

/// Notes that the old libraries are back, when the step a rollback undid at `path` was the first of theirs. From here on
/// it takes away what only the new ones list.
pub(crate) fn note_again<'a>(journal: &Path, path: &Path, mut paths: impl Iterator<Item = &'a Path>) -> std::io::Result<()> {
    if !is_library(path) || paths.find(|path| is_library(path)) != Some(path) || journal.join(AGAIN).try_exists()? { return Ok(()); }
    // The drive could keep the note and not the library, or a later step and not the note.
    barrier_in(journal)?;
    note(journal, AGAIN)?;
    barrier_in(journal)
}

/// Gives the previous file `old` its name `path` again. That comes first, since a file under both can be parted, and one under neither is lost.
fn rename_back(root: &Path, journal: &Path, old: &Path, path: &Path) -> std::io::Result<()> {
    let target = root.join(path);
    if let Some(folder) = path.parent() { make_folders(root, journal, folder)?; }
    rename(old, &target).map_err(at("put back", path))?;
    sync_dir(target.parent().unwrap_or(root))?;
    left(old.parent())
}

// ---- Whose file it is ----

/// The set that a library lists which another program wrote and keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Lists {
    Old,
    New,
    /// It can't be told, or one library lists each.
    Either,
}

/// What the libraries among `theirs` list. `None` without one.
///
/// The files of a publication change one after another. So the new library had
/// its name for certain once a later file has begun to change, and the old one
/// while an earlier file has not, or was lost on its way there. Between the two
/// is half of a rename: then the name can have stood for either when the other
/// program read it. The same goes for a new library while a rollback puts the
/// old one back, until it has noted that it did.
pub(crate) fn lists(root: &Path, journal: &Path, steps: &[Step<'_>], theirs: &[PathBuf]) -> std::io::Result<Option<Lists>> {
    let (notes, staged) = (Notes::of(journal)?, Staged::of(journal)?);
    let begun: Vec<bool> = steps.iter().map(|step| Ok(step.present && step.begun(root, journal)?)).collect::<std::io::Result<_>>()?;
    // An older version flushed nothing between the steps, so there one with two names says nothing of those that follow.
    let twice = |step: &Step<'_>| Ok::<_, std::io::Error>(cfg!(target_os = "macos") && staged.0.get(&unspelled(step.path)).is_some_and(Option::is_none) && doubled(&root.join(step.path), &journal.join(step.path))?);
    let waits: Vec<bool> = steps.iter().zip(&begun).map(|(step, begun)| Ok(step.present && !begun && !twice(step)?)).collect::<std::io::Result<_>>()?;
    let mut lost = Vec::new();
    for (step, begun) in steps.iter().zip(&begun) { lost.push(*begun && !readable(&root.join(step.path))?); }
    let mut found = None;
    for at in (0..steps.len()).filter(|at| is_library(steps[*at].path) && theirs.iter().any(|path| path == steps[*at].path)) {
        let old = waits[..at].contains(&true) || !begun[at] && lost[..at].contains(&true);
        let this = if notes.has(AGAIN) { Lists::Old } else if notes.back && begun[at] { Lists::Either } else if begun[at + 1..].contains(&true) { Lists::New } else if old { Lists::Old } else { Lists::Either };
        found = Some(if found.is_some_and(|found| found != this) { Lists::Either } else { this });
    }
    Ok(found)
}

/// A database of the libraries, and not its `-wal` or `-shm`.
fn is_library(path: &Path) -> bool {
    is_catalog_or_record(path) && !is_manifest(path) && !path.to_string_lossy().contains(".db-")
}

fn digest(path: &Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    Ok(told(bytes.len(), hashed(NO_BYTES, &bytes)))
}

fn told(length: usize, hash: u64) -> String {
    format!("{length}:{hash:016x}")
}

/// The digests of files in the stage, each taken from the bytes that were to be written.
///
/// Read back from the stick, a file that went wrong on its way there would
/// give the digest of the wrong bytes, and recovery would take it for ours.
///
/// Then the places of the new folders in the stage that were made where they belong (`beside.rs`).
#[derive(Default)]
pub(crate) struct Written(Mutex<BTreeMap<PathBuf, String>>, Mutex<BTreeSet<(u64, u64)>>);

impl Publication {
    /// Writes a file to the stage, to be published as `path`. Like all that is
    /// staged, the commit flushes it.
    pub fn stage_record(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        let staged = self.stage().join(path);
        if let Some(folder) = staged.parent() { self.stage_folder(folder)?; }
        std::fs::write(&staged, bytes)?;
        self.written.0.lock().unwrap_or_else(PoisonError::into_inner).insert(path.to_owned(), told(bytes.len(), hashed(NO_BYTES, bytes)));
        Ok(())
    }
}

/// Adds to the publication record what each staged library reads as, how long each staged file is ([`Staged`]), and
/// which files have no bytes: see [`drop_emptied`].
pub(crate) fn with_digests(stage: &Path, record: &[u8], sizes: &BTreeMap<PathBuf, u64>, written: &Written) -> std::io::Result<Vec<u8>> {
    let written = written.0.lock().unwrap_or_else(PoisonError::into_inner);
    let mut entries: Vec<serde_json::Value> = serde_json::from_slice(record)?;
    for entry in &mut entries {
        let Some(path) = entry["path"].as_str().map(PathBuf::from) else { continue };
        if is_catalog_or_record(&path) && stage.join(&path).is_file() {
            entry["digest"] = written.get(&path).map_or_else(|| digest(&stage.join(&path)), |known| Ok(known.clone()))?.into();
        }
        let Some(size) = sizes.get(&path) else { continue };
        if *size == 0 { entry["empty"] = true.into(); }
        if entry["present"] == true { entry["size"] = (*size).into(); }
    }
    Ok(serde_json::to_vec(&entries)?)
}

/// What the libraries of a publication read as, by path.
///
/// macOS 15 gives the files of a sync a later time for some ten seconds after
/// it. By time alone they then look like another program's.
pub(crate) struct Digests {
    libraries: BTreeMap<PathBuf, String>,
    staged: Staged,
    /// The names, [`unspelled`], that had no file before.
    free: BTreeSet<String>,
    /// When the publication last did something.
    last: SystemTime,
    /// Whether an older version wrote the journal: one of ours says how long each new file is.
    older: bool,
    /// Whether the set of such a journal goes back. Only then a library or a record that is late counts as ours: see [`Digests::ours`].
    back: bool,
}

/// How long after the publication's last change macOS may still give its files a later time, and to spare.
const RESTLESS: Duration = Duration::from_secs(30);

impl Digests {
    pub(crate) fn of(journal: &Path) -> std::io::Result<Self> {
        let entries: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(journal.join("publication.json"))?)?;
        let libraries = entries.iter().filter_map(|entry| Some((entry["path"].as_str()?.into(), entry["digest"].as_str()?.to_owned()))).collect();
        let seen = std::fs::read_dir(journal)?.flatten().find_map(|entry| {
            let noted = SystemTime::UNIX_EPOCH + Duration::from_secs(entry.file_name().to_str()?.strip_prefix(SEEN)?.parse().ok()?);
            Some(entry.metadata().and_then(|meta| meta.modified()).map_or(noted, |there| in_this_zone(noted, there)))
        });
        let free = entries.iter().filter(|entry| entry["had_target"] == false).filter_map(|entry| Some(unspelled(entry["path"].as_str()?.as_ref()))).collect();
        let older = entries.iter().all(|entry| entry["size"].is_null());
        Ok(Self { libraries, staged: Staged::of(journal)?, free, last: seen.unwrap_or_else(|| last_change(journal)), older, back: older && Notes::of(journal)?.back })
    }

    /// Judges a journal of an older version as if its set went back, until it is certain that it goes on. One of ours needs no guess.
    pub(crate) fn as_if_back(mut self) -> Self {
        self.back = self.older;
        self
    }

    /// Keeps that time before recovery changes anything, for its own steps look like the publication's.
    pub(crate) fn note(&self, journal: &Path) -> std::io::Result<()> {
        let name = format!("{SEEN}{}", self.last.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs());
        match note(journal, &name) {
            // It does without on a stick that has no room even for this.
            Err(error) if error.kind() == ErrorKind::StorageFull => return Ok(()),
            other => other?,
        }
        // Its own time says later which zone the name is from. Without that, a stick that stays in one zone lacks nothing.
        let _ = std::fs::File::open(journal.join(name)).and_then(|file| file.set_modified(self.last));
        Ok(())
    }

    /// Whether another program wrote the file at `path`, which has a time `late` enough for it.
    /// Where the journal can tell, the time says nothing: a player's clock is often wrong.
    pub(crate) fn theirs(&self, root: &Path, journal: &Path, path: &Path, present: bool, late: bool) -> std::io::Result<bool> {
        let (target, image, kept) = (root.join(path), journal.join(path), previous(journal, path)?);
        if !is_manifest(path) && readable(&target)? {
            let (waits, kept, free) = (present && readable(&image)?, readable(&kept)?.then_some(kept), self.free.contains(&unspelled(path)));
            // Nothing has been put under this name yet, or ever is.
            if free && (waits || !present) { return Ok(!waits || !twins(&target, &image)?); }
            // The new one can have its name and still be in the journal, when a pull kept half of that rename.
            if let (true, Some(kept)) = (waits, &kept) { return Ok(!same_file_contents(&target, kept)? && !same_file_contents(&target, &image)?); }
            // It is in place, and recovery would put the previous one over it, or take it away.
            if present && !waits && (free || kept.is_some()) && self.changed(path, &target)? { return Ok(!self.cut(path, &target)? && kept.is_none_or(|kept| !same_file_contents(&target, &kept).unwrap_or(false))); }
        }
        // It has its name and is still in the journal, or is the record as the sync sealed it. Going on, both stay as they are.
        if self.back && late && present && (is_sealed(root, journal, path)? || readable(&target)? && readable(&image)? && same_file_contents(&target, &image)?) { return Ok(false); }
        Ok(late && !self.ours(root, journal, path, present)?)
    }

    /// Whether what was staged for `path`, and is at `target` now, was cut: see [`drop_cut`]. A repair leaves a file its
    /// time, so a late one is another program's, whatever is wrong with it.
    fn cut(&self, path: &Path, target: &Path) -> std::io::Result<bool> {
        let (Some(size), Some(cut)) = (self.staged.0.get(&unspelled(path)).copied().flatten(), CUT.get()) else { return Ok(false) };
        if path.starts_with("Contents") || target.metadata()?.modified()? > self.last + RESTLESS || !ends_early(target, size)? { return Ok(false); }
        Ok(self.libraries.get(path).is_none_or(|known| digest(target).is_ok_and(|now| now != *known)) && cut(target, size))
    }

    /// Whether `target` is certainly not what was staged for `path`: a library that reads otherwise, or cues of another length.
    fn changed(&self, path: &Path, target: &Path) -> std::io::Result<bool> {
        if let Some(known) = self.libraries.get(path) { return Ok(digest(target)? != *known); }
        // A repair of the stick can cut a song of ours.
        let size = if path.starts_with("Contents") { None } else { self.staged.0.get(&unspelled(path)).copied().flatten() };
        Ok(size.is_some_and(|size| target.metadata().is_ok_and(|meta| meta.len() != size)))
    }

    /// Whether the file at `path`, though its time is late, is this
    /// publication's own, or one that finishing it leaves as it is. A library
    /// is known by what it reads as, which would take too long for all the
    /// others: those are another program's when they are not as long as they
    /// were, or later than macOS makes them.
    fn ours(&self, root: &Path, journal: &Path, path: &Path, present: bool) -> std::io::Result<bool> {
        if !present || journal.join(path).try_exists()? { return Ok(false); }
        let target = root.join(path);
        if is_catalog_or_record(path) {
            if let Some(known) = self.libraries.get(path) { return Ok(digest(&target).is_ok_and(|now| now == *known)); }
            // An older journal can't say what a library reads as. macOS 15 makes all files of a sync a little late, and then the new
            // library stayed when the rest went back. Going on it stays as it is, so there it counts as theirs, as upstream has it.
            let told = self.back && (self.free.contains(&unspelled(path)) || readable(&previous(journal, path)?)?);
            return Ok(told && target.metadata()?.modified()? <= self.last + RESTLESS && !self.opened(root, path)?);
        }
        Ok(!self.staged.theirs(path, &target, self.last).unwrap_or(target.metadata()?.modified()? > self.last + RESTLESS))
    }

    /// Whether another program has opened the library at `path`: there is a log beside it, and neither set had one. A sync leaves none.
    fn opened(&self, root: &Path, path: &Path) -> std::io::Result<bool> {
        for end in ["-wal", "-shm"] {
            let log = PathBuf::from(format!("{}{end}", path.display()));
            if self.free.contains(&unspelled(&log)) && readable(&root.join(log))? { return Ok(true); }
        }
        Ok(false)
    }
}

impl Digests {
    /// Whether the library at `path` is only late, as macOS 15 makes the new one, where an older journal lost the previous one.
    /// The log beside it is the previous one's then: with that, the new library doesn't open.
    pub(crate) fn only_late(&self, root: &Path, journal: &Path, path: &Path) -> bool {
        let gone = |file: &Path| readable(file).is_ok_and(|there| !there);
        self.older && gone(&journal.join(path)) && previous(journal, path).is_ok_and(|old| gone(&old))
            && root.join(path).metadata().and_then(|meta| meta.modified()).is_ok_and(|time| time <= self.last + RESTLESS)
    }
}

/// What `noted` is where the note about it has the time `there`, which was the same. FAT says no time zone, so the times on a stick
/// move by whole quarters of an hour with the zone of the Mac that reads them. Any other time is that of the note itself.
fn in_this_zone(noted: SystemTime, there: SystemTime) -> SystemTime {
    let (by, later) = there.duration_since(noted).map_or_else(|error| (error.duration(), false), |by| (by, true));
    let quarters = (by.as_secs() + 450) / 900 * 900;
    if quarters > 26 * 3600 || by.as_secs().abs_diff(quarters) > 2 { return noted; }
    if later { noted + Duration::from_secs(quarters) } else { noted - Duration::from_secs(quarters) }
}

/// Each step of a publication changes a folder of the journal.
fn last_change(journal: &Path) -> SystemTime {
    let time = |path: &Path| path.metadata().and_then(|meta| meta.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
    let (mut last, mut folders) = (time(&journal.join("publication.json")), vec![journal.to_owned()]);
    while let Some(folder) = folders.pop() {
        last = last.max(time(&folder));
        folders.extend(std::fs::read_dir(&folder).into_iter().flatten().flatten().filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir())).map(|entry| entry.path()));
    }
    last
}

/// As `try_exists`: `Some` for what is there, and whether it is a file. Notes how long the first file seen for `path`
/// is, or that one of them has no bytes.
pub(crate) fn look(at: &Path, path: &Path, sizes: &mut BTreeMap<PathBuf, u64>) -> std::io::Result<Option<bool>> {
    match at.metadata() {
        Ok(meta) => {
            if meta.is_file() {
                let size = sizes.entry(path.to_owned()).or_insert(meta.len());
                *size = (*size).min(if meta.len() == 0 { 0 } else { u64::MAX });
            }
            Ok(Some(meta.is_file()))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The files of a publication, by [`unspelled`] path, and how long each is that was staged. A journal of an older
/// version has no lengths.
struct Staged(BTreeMap<String, Option<u64>>);

impl Staged {
    fn of(journal: &Path) -> std::io::Result<Self> {
        let entries: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(journal.join("publication.json"))?)?;
        Ok(Self(entries.iter().filter_map(|entry| Some((unspelled(entry["path"].as_str()?.as_ref()), entry["size"].as_u64()))).collect()))
    }

    /// Whether another program wrote what is at `there`, the file `path` of the library: the publication has no such
    /// name, or not of that length, or it was written after `last`, when the publication last did something with it.
    /// `None` when that can't be told. What macOS leaves in any folder is nobody's.
    fn theirs(&self, path: &Path, there: &Path, last: SystemTime) -> Option<bool> {
        let Some(meta) = there.symlink_metadata().ok().filter(|meta| meta.is_file() && !macos_own(there)) else { return Some(false) };
        let Some(size) = self.0.get(&unspelled(path)) else { return Some(true) };
        size.map(|size| size != meta.len() || !meta.modified().is_ok_and(|time| time <= last + RESTLESS))
    }
}

/// Finder leaves these in every folder it shows.
fn macos_own(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == ".DS_Store" || name.as_encoded_bytes().starts_with(b"._"))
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

// ---- A journal under two names ----

/// How the other names of a journal begin, see [`one_journal`].
fn also(journal: &Path) -> String {
    format!("{}-also-", journal.file_name().unwrap_or_default().to_string_lossy())
}

/// The other names of a journal.
fn others(journal: &Path) -> std::io::Result<Vec<PathBuf>> {
    let start = also(journal);
    let mut found = Vec::new();
    for entry in std::fs::read_dir(journal.parent().unwrap_or(Path::new(".")))? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(&start) && !refused(&entry.path()) { found.push(entry.path()); }
    }
    Ok(found)
}

/// Whether the journal `name` waits for recovery in `root`, under whatever name.
#[must_use]
pub fn recovery_pending(root: &Path, name: &str) -> bool {
    let journal = root.join(name);
    journal.exists() || others(&journal).is_ok_and(|others| !others.is_empty())
}

/// As [`recovery_pending`], or a recovery has still to say what it lost.
pub(crate) fn pending(journal: &Path) -> std::io::Result<bool> {
    if journal.try_exists()? { return Ok(true); }
    let Some(root) = journal.parent().filter(|root| root.is_dir()) else { return Ok(false) };
    let unsaid = std::fs::read_dir(root)?.flatten().any(|entry| entry.file_name().to_string_lossy().starts_with(UNSAID) && !refused(&entry.path()));
    Ok(unsaid || !others(journal)?.is_empty())
}

/// Sees to it that the journal is found again, before recovery changes anything in it.
///
/// A pull can leave it under the name of its stage as well, or under that of a finished one. When a Mac
/// repairs the stick only one of the two names stays, and a stage or a finished journal is deleted. So the
/// other name becomes one that is known for a journal's, and `journal` gets its name back when that is lost.
pub(crate) fn one_journal(root: &Path, journal: &Path) -> std::io::Result<()> {
    let start = also(journal);
    if !journal.try_exists()? {
        let Some(other) = others(journal)?.pop() else { return Ok(()) };
        rename(&other, journal)?;
        return sync_dir(root);
    }
    for entry in std::fs::read_dir(root)?.collect::<std::io::Result<Vec<_>>>()? {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(".rbxport-") || name.to_string_lossy().starts_with(&start) { continue; }
        for other in [entry.path(), entry.path().join(FINISHED)] {
            if other == journal || !same_folder(&other, journal) { continue; }
            rename(&other, &free_name(root, &start)?)?;
            left(other.parent())?;
            sync_dir(root)?;
        }
    }
    Ok(())
}

/// Lets go of a finished journal's other names as well, and gives the names that they are deleted by.
pub(crate) fn retire_others(root: &Path, journal: &Path, retired: &str) -> std::io::Result<Vec<PathBuf>> {
    others(journal)?.into_iter().map(|other| {
        let name = free_name(root, retired)?;
        std::fs::rename(other, &name)?;
        Ok(name)
    }).collect()
}

// ---- Names and folders ----

/// A name in `root` nothing has yet. The finished journal is renamed to it,
/// not moved into a folder made for it: see [`new_folder`]. A stick that no
/// longer answers ends the search.
pub(crate) fn free_name(root: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    let first = u64::from(std::process::id());
    for number in first..first + 10_000 {
        let name = root.join(format!("{prefix}{number}"));
        match name.symlink_metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(name),
            Err(error) if error.kind() != ErrorKind::InvalidInput => return Err(error),
            _ => {}
        }
    }
    Err(std::io::Error::other(format!("The stick has no name left for {prefix}")))
}

/// Where a folder ends up that holds a scrap, or two names for one place. Nothing here removes one.
const DAMAGED: &str = ".rbxport-damaged-";

/// Deletes a finished journal or an old stage, as far as the stick allows.
///
/// A file the stick was pulled while making can be a scrap: a name whose place
/// on the stick was never taken. macOS 15 will not delete one, and once
/// another file has that place, deleting the scrap would free it under that
/// file. So what holds a scrap is put aside for good, with nothing else in it,
/// for a disk repair to clear. The same goes for two names of one place, see [`part`],
/// also when the library has one of them ([`part_early`]).
pub(crate) fn discard(root: &Path, folder: &Path) {
    let finished = folder.join(FINISHED);
    if finished.is_dir() {
        // Where that fails, the library may have the other name of a file in it, and all of it stays.
        if part_finished(root, &finished).is_err() { return; }
        discard(root, &finished);
    }
    // A finished journal has none. Where that fails, the stage may have the other name of one, and stays.
    let staged = folder.file_name().is_some_and(|name| name.to_string_lossy().starts_with(".rbxport-staging-"));
    if staged && beside::clear_stage(root, folder).is_err() { return; }
    // Where that fails, what it is about stays as it is.
    let unsure = if part_early(root, folder).is_ok() { Vec::new() } else { inside(folder, MADE).unwrap_or_default() };
    let (mut seen, mut twice) = (BTreeSet::new(), BTreeSet::new());
    find_twice(folder, &mut seen, &mut twice);
    let aside = set_aside(folder).unwrap_or_default();
    twice.extend(aside.iter().filter(|name| aside.iter().any(|other| alike(name, other))).chain(&unsure).filter_map(|name| place(name)));
    // A pull can leave the folder itself under the name it had before.
    let itself = std::fs::read_dir(root).into_iter().flatten().flatten().any(|entry| entry.file_name().to_string_lossy().starts_with(".rbxport-") && one_place(folder, &entry.path()));
    if twice.is_empty() && !itself && crate::durable::remove_tree(folder).is_ok() { return; }
    if clear(folder, &|path| refused(path) || place(path).is_some_and(|place| twice.contains(&place))) || itself {
        if let Ok(name) = free_name(root, DAMAGED) { let _ = std::fs::rename(folder, name); }
    } else {
        let _ = std::fs::remove_dir(folder);
    }
}

/// Adds the places below `folder` that have more than one name there to `twice`.
fn find_twice(folder: &Path, seen: &mut BTreeSet<(u64, u64)>, twice: &mut BTreeSet<(u64, u64)>) {
    for path in std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()) {
        let Some(place) = place(&path) else { continue };
        if !seen.insert(place) { twice.insert(place); } else if path.is_dir() { find_twice(&path, seen, twice); }
    }
}

/// Whether `path` is a scrap: the name is there, and macOS answers EINVAL to all about it.
pub(crate) fn refused(path: &Path) -> bool {
    path.symlink_metadata().is_err_and(|error| error.kind() == ErrorKind::InvalidInput)
}

/// Removes all it can below `folder`, and says whether it met anything that `stays`.
fn clear(folder: &Path, stays: &dyn Fn(&Path) -> bool) -> bool {
    let mut met = false;
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if stays(&path) || entry.file_type().is_ok_and(|kind| kind.is_dir()) && clear(&path, stays) {
            met = true;
        } else {
            let _ = if path.is_dir() { std::fs::remove_dir(&path) } else { std::fs::remove_file(&path) };
        }
    }
    met
}

/// The highest folder above `path` that the stick does not have yet, when all
/// that is staged in it is new. It can then move into place whole. A folder
/// made on the stick is written in two parts, its name first, and one pulled
/// in between could not be read, nor could anything be put in it later. On a
/// blank stick that is `PIONEER` with the libraries in it, once the songs are there.
///
/// On FAT a folder notes the one it is in, so there it also has to be made for this very place (`beside.rs`).
pub(crate) fn new_folder(root: &Path, journal: &Path, path: &Path, arrivals: &Arrivals<'_>) -> std::io::Result<Option<PathBuf>> {
    let mut missing = Vec::new();
    for folder in path.ancestors().skip(1).filter(|folder| !folder.as_os_str().is_empty()) {
        if root.join(folder).try_exists()? {
            break;
        }
        missing.push(folder);
    }
    if let Some(home) = &arrivals.home { missing = missing.pop().filter(|highest| home.contains(*highest)).into_iter().collect(); }
    for folder in missing.into_iter().rev() {
        let library = arrivals.has_library(folder);
        if all_new(journal, folder, &arrivals.new, !library)? && (!library || arrivals.only_left(journal, folder)?) {
            return Ok(Some(folder.to_path_buf()));
        }
    }
    Ok(None)
}

/// What a publication brings, and which of it the stick did not have.
pub(crate) struct Arrivals<'a> {
    all: Vec<&'a Path>,
    /// Asked about for every new folder, of which a first sync has thousands.
    libraries: Vec<&'a Path>,
    new: BTreeSet<&'a Path>,
    home: Option<BTreeSet<PathBuf>>,
}

impl<'a> Arrivals<'a> {
    pub(crate) fn new(root: &Path, journal: &Path, entries: impl Iterator<Item = (&'a Path, bool)>) -> std::io::Result<Self> {
        let (mut all, mut new) = (Vec::new(), BTreeSet::new());
        for (path, is_new) in entries {
            all.push(path);
            if is_new { new.insert(path); }
        }
        Ok(Self { libraries: all.iter().copied().filter(|path| is_catalog_or_record(path)).collect(), all, new, home: beside::at_home(root, journal)? })
    }

    pub(crate) fn has_library(&self, folder: &Path) -> bool {
        self.libraries.iter().any(|path| path.starts_with(folder))
    }

    /// Whether nothing outside `folder` is still to come: a library may only follow what it lists.
    fn only_left(&self, journal: &Path, folder: &Path) -> std::io::Result<bool> {
        for path in &self.all {
            if !path.starts_with(folder) && !is_manifest(path) && (!self.new.contains(path) || journal.join(path).try_exists()?) { return Ok(false); }
        }
        Ok(true)
    }
}

/// Makes the folder `path` in `root` with those above it.
pub(crate) fn make_folders(root: &Path, journal: &Path, path: &Path) -> std::io::Result<()> {
    make_all(root, journal, &[path])
}

/// Makes folders in `root` with those above them. Each is made in the journal
/// and moved into place, so a half-made one is never on the stick. The drive
/// has them all before the first one moves: it could keep a move and not the
/// folder, and nothing can use such a folder again.
fn make_all(root: &Path, journal: &Path, paths: &[&Path]) -> std::io::Result<()> {
    let mut missing = BTreeSet::new();
    for path in paths {
        for dir in path.ancestors().take_while(|dir| !dir.as_os_str().is_empty()) {
            if is_folder(&root.join(dir))? { break; }
            missing.insert(dir);
        }
    }
    if missing.is_empty() { return Ok(()); }
    if beside::needed(root) { return beside::make(root, journal, &missing); }
    let mut made = Vec::new();
    for dir in missing {
        let folder = free_name(journal, MADE)?;
        std::fs::create_dir(&folder)?;
        left(Some(&folder))?;
        made.push((folder, root.join(dir)));
    }
    left(Some(journal))?;
    barrier_in(journal)?;
    for (folder, to) in made {
        rename(&folder, &to)?;
        left(Some(journal))?;
        left(to.parent())?;
    }
    Ok(())
}

/// As [`barrier_at`], of a file that is made for it: an old stage may have none. It goes again, for an export
/// publishes all it finds in its stage.
fn barrier_in(journal: &Path) -> std::io::Result<()> {
    let file = usable(|number| journal.join(format!("{BARRIER}{number}")))?;
    flush(&std::fs::File::create(&file)?)?;
    std::fs::remove_file(&file).map_err(at("remove", &file))
}

impl Publication {
    /// Makes folders the library has before anything is published, by way of the stage.
    pub fn make_folders(&self, folders: &[&Path]) -> std::io::Result<()> {
        make_all(self.stage().parent().unwrap_or(Path::new(".")), self.stage(), folders)
    }
}

/// Makes the folder for what settling moves off the library. On a stick whose first
/// sync was pulled the record's folder above it is new too, and a half-made one
/// there could never hold a record: see [`make_folders`].
pub(crate) fn make_keep(root: &Path, journal: &Path, keep: &Path) -> std::io::Result<()> {
    keep.strip_prefix(root).map_or_else(|_| std::fs::create_dir_all(keep), |inside| make_folders(root, journal, inside))
}

/// Whether each file staged in `folder` is one the stick did not have. A `._`
/// file is macOS's own and goes where its file goes, so with `companions` it
/// does not count. Beside a library it does: a publication brings none there.
fn all_new(journal: &Path, folder: &Path, arrivals: &BTreeSet<&Path>, companions: bool) -> std::io::Result<bool> {
    let mut inside = vec![folder.to_path_buf()];
    while let Some(dir) = inside.pop() {
        for entry in std::fs::read_dir(journal.join(&dir))? {
            let entry = entry?;
            let path = nfc_path(&dir.join(entry.file_name()));
            if entry.file_type()?.is_dir() {
                inside.push(path);
            } else if !arrivals.contains(path.as_path()) && !(companions && entry.file_name().as_encoded_bytes().starts_with(b"._")) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

// ---- How far a publication came ----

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

    /// Whether the new file may take the name: the previous one is kept, or there is none.
    fn replaced(&self, journal: &Path) -> std::io::Result<bool> {
        Ok(self.had_target == Some(false) || readable(&previous(journal, self.path)?)? || was_lost(journal, self.path)?)
    }

    /// The new image has left the journal, and its name is missing or still has the previous file.
    fn halfway(&self, root: &Path, journal: &Path) -> std::io::Result<bool> {
        if let Some(from) = self.from {
            return Ok(!root.join(self.path).try_exists()? && !root.join(from).try_exists()?);
        }
        if !self.present || !self.begun(root, journal)? {
            return Ok(false);
        }
        let (target, previous) = (root.join(self.path), previous(journal, self.path)?);
        if !target.try_exists()? {
            // A journal from before `had_target` stops here, as upstream has it.
            return Ok(self.had_target.is_some() && self.replaced(journal)?);
        }
        Ok(self.had_target == Some(true) && previous.try_exists()? && same_file_contents(&target, &previous)?)
    }
}

/// The files that came before one which another program changed once it was published. That one
/// is no step any more, but still says that all before it is on the stick, as a flush does.
fn before_theirs(journal: &Path) -> std::io::Result<BTreeSet<PathBuf>> {
    let theirs = Notes::of(journal)?.theirs;
    if theirs.is_empty() { return Ok(BTreeSet::new()); }
    let record: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(journal.join("publication.json"))?)?;
    let files: Vec<(PathBuf, bool)> = record.iter().filter_map(|entry| Some((entry["path"].as_str()?.into(), entry["present"] == true))).collect();
    let published = |(path, present): &(PathBuf, bool)| *present && theirs.contains(&unspelled(path)) && is_catalog_or_record(path) && !journal.join(path).exists();
    Ok(files.iter().rposition(published).map(|at| files[..at].iter().map(|(path, _)| path.clone()).collect()).unwrap_or_default())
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
///
/// A publication that was marked to go back can't go on either.
pub(crate) fn lost(root: &Path, journal: &Path, steps: &[Step<'_>]) -> std::io::Result<bool> {
    if Notes::of(journal)?.back { return Ok(true); }
    let before = before_theirs(journal)?;
    let steps: Vec<&Step<'_>> = steps.iter().filter(|step| !before.contains(step.path)).collect();
    for step in steps.iter().filter(|step| step.present && step.from.is_none()) {
        let (image, target) = (journal.join(step.path), root.join(step.path));
        // Another program can have put the same song under a name that was free. It stays, for there the way forward ends.
        if step.replaced(journal)? && twins(&image, &target)? || step.had_target == Some(false) && same_song(&image, &target)? {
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

/// Stops recovery before it touches anything, when a set could only come back with the wrong library, log or record in it.
/// Only for a journal of an older version, of which a pull can keep a new name and neither the copy of the previous file
/// nor the end of the old name. Then the previous one is gone, or nothing tells whether it is the one in place.
///
/// Such a mix is refused by every later sync, and the journal, the only thing that a later version could repair it with,
/// was deleted. The older version stopped at nearly all of these sticks too.
///
/// A late time says that the file is another program's, or the new one just after a sync ([`RESTLESS`]). It stays then,
/// and the rest is finished around it, unless the rest goes `back`.
pub(crate) fn refuse_untold(root: &Path, journal: &Path, steps: &[Step<'_>], since: SystemTime, back: bool) -> std::io::Result<()> {
    // As `set_aside` does, before it knows the way.
    let digests = Digests::of(journal)?.as_if_back();
    if !digests.older { return Ok(()); }
    let time = |step: &Step<'_>| Ok::<_, std::io::Error>(root.join(step.path).metadata()?.modified()?);
    let theirs = |step: &Step<'_>| {
        let late = readable(&root.join(step.path))? && time(step)? > since;
        digests.theirs(root, journal, step.path, step.present, late)
    };
    // Before 1.3.0 a journal had its names from a listing. Going on, upstream stops there at such a file itself, and leaves a note of it.
    let entries: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(journal.join("publication.json"))?)?;
    let listed = entries.iter().all(|entry| entry["exact"] != true);
    let mut goes_back = None;
    for step in steps.iter().filter(|step| step.present && step.had_target == Some(true) && is_catalog_or_record(step.path)) {
        let (target, image) = (root.join(step.path), journal.join(step.path));
        if was_lost(journal, step.path)? || !readable(&target)? || readable(&previous(journal, step.path)?)? || is_back(root, journal, step.path)? { continue; }
        let waits = readable(&image)?;
        // It was not switched yet.
        if waits && !twins(&target, &image)? { continue; }
        let late = !waits && theirs(step)?;
        if late && time(step)? > digests.last + RESTLESS { continue; }
        if waits || late || listed {
            if goes_back.is_none() {
                // The last file that another program changed says which set it saw, as in `set_aside`.
                let mut seen = None;
                for step in steps.iter().filter(|step| step.present) { if theirs(step)? { seen = Some(step); } }
                let old = seen.is_some_and(|step| journal.join(step.path).exists());
                goes_back = Some(back || old || journal.join(".incomplete").exists() || lost(root, journal, steps)?);
            }
            if goes_back == Some(false) { continue; }
        }
        return Err(std::io::Error::other(format!("An older version's sync of this USB was interrupted, and this version can't repair it. RBXport changed nothing, and it may still play on your decks. To sync again, format the USB, which erases everything on it. ({} may be the old one or the new one)", step.path.display())));
    }
    Ok(())
}

mod beside;
pub use beside::is_unnamed_folder;

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[allow(clippy::unwrap_used)]
mod pulls;
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[allow(clippy::unwrap_used)]
mod stick;

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::panic)]
mod barriers;
#[cfg(all(test, target_os = "macos"))]
#[allow(clippy::unwrap_used, clippy::panic)]
mod image;

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{back_without, before_saying, drop_torn, say, KEPT};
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
            if *path == LIBRARY {
                // Its copy is made before the first step.
                let time = previous.metadata().unwrap().modified().unwrap();
                std::fs::copy(&previous, &target).unwrap();
                std::fs::File::options().write(true).open(&target).unwrap().set_modified(time).unwrap();
            } else if previous.exists() { std::fs::rename(&previous, &target).unwrap(); }
        }
        undo(root.path(), &journal);
        root
    }

    /// Another program's song can have the name and the length of one that was staged: a WAV of as many seconds.
    #[test]
    fn a_file_is_only_ours_with_the_length_and_the_time_it_was_staged_with() {
        let root = pulled(3, |_, _| {});
        let staged = super::Staged::of(&root.path().join(".journal")).unwrap();
        let last = std::time::SystemTime::now();
        let theirs = |bytes: &[u8], after: u64| {
            put(root.path(), SONG, bytes);
            std::fs::File::options().write(true).open(root.path().join(SONG)).unwrap().set_modified(last + std::time::Duration::from_secs(after)).unwrap();
            staged.theirs(Path::new(SONG), &root.path().join(SONG), last)
        };
        assert_eq!([theirs(b"song", 0), theirs(b"song", 20), theirs(b"gnos", 60), theirs(b"longer", 0)], [false, false, true, true].map(Some));
        assert_eq!(staged.theirs(Path::new("Contents/a/other.mp3"), &root.path().join(SONG), last), Some(true), "not a name of ours");
        assert_eq!(staged.theirs(Path::new(&SONG.to_uppercase()), &root.path().join(SONG), last), Some(true), "too long in capitals too");
        put(root.path(), SONG, b"song");
        assert_eq!(staged.theirs(Path::new(&SONG.to_uppercase()), &root.path().join(SONG), last), Some(false), "ours in capitals");
        assert_eq!(super::Staged([(super::unspelled(Path::new(SONG)), None)].into()).theirs(Path::new(SONG), &root.path().join(SONG), last), None, "a journal that does not say how long");
    }

    /// What is noted as another program's stays, also when the journal spells it another way.
    #[test]
    fn a_note_is_about_a_file_however_its_name_is_spelled() {
        let journal = tempfile::tempdir().unwrap();
        super::note_theirs(journal.path(), &["Contents/K\u{f6}ln/\u{39d}\u{3af}\u{3ba}\u{3bf}\u{3c2}.mp3".into()], true, None).unwrap();
        let notes = super::Notes::of(journal.path()).unwrap();
        let due = |path: &str| notes.due(Path::new(path));
        assert_eq!([due("Contents/Ko\u{308}ln/\u{39d}\u{3b9}\u{301}\u{3ba}\u{3bf}\u{3c2}.mp3"), due("CONTENTS/K\u{d6}LN/\u{39d}\u{3af}\u{3ba}\u{3bf}\u{3c3}.mp3"), due("Contents/K\u{f6}ln/other.mp3")], [false, false, true]);
    }

    /// An older version reads a journal that says more than it knows, and this one a journal that says less.
    #[test]
    fn a_journal_with_other_fields_is_recovered() {
        for more in [false, true] {
            let root = pulled(3, |_, journal| {
                let record = journal.join("publication.json");
                let mut entries: Vec<serde_json::Map<String, serde_json::Value>> = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
                assert!(entries.iter().any(|entry| entry.contains_key("size")));
                for entry in &mut entries { if more { entry.insert("later".into(), 1.into()); } else { entry.remove("size"); } }
                let time = record.metadata().unwrap().modified().unwrap();
                std::fs::write(&record, serde_json::to_vec(&entries).unwrap()).unwrap();
                std::fs::File::options().write(true).open(&record).unwrap().set_modified(time).unwrap();
            });
            Publication::rollback_pending(root.path(), ".journal").unwrap();
            assert_eq!([LIBRARY, CUES, SONG].map(|path| read(root.path(), path)), [Some(b"old library".to_vec()), Some(b"old cues".to_vec()), None], "more: {more}");
        }
    }

    /// The journal as an older version wrote it, which says nothing of the files it replaces.
    fn as_before(journal: &Path) {
        let record = journal.join("publication.json");
        let mut entries: Vec<serde_json::Map<String, serde_json::Value>> = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        for entry in &mut entries { entry.retain(|field, _| ["path", "present", "had_target", "exact"].contains(&field.as_str())); }
        let time = record.metadata().unwrap().modified().unwrap();
        std::fs::write(&record, serde_json::to_vec(&entries).unwrap()).unwrap();
        std::fs::File::options().write(true).open(&record).unwrap().set_modified(time).unwrap();
    }

    /// The cover in its place may be the old one or the new one, or there is none. Nobody has to know: the next sync writes it.
    #[test]
    fn a_cover_that_an_older_journal_lost_is_named_and_the_rest_goes_on() {
        for done in 3..=6 { for there in [Some(&b"older cover"[..]), Some(b"cover"), None] { for tried in [false, true] {
            let root = pulled(done, |root, journal| {
                as_before(journal);
                std::fs::remove_file(journal.join(".previous").join(SAME)).unwrap();
                let time = root.join(SAME).metadata().unwrap().modified().unwrap();
                std::fs::remove_file(root.join(SAME)).unwrap();
                if let Some(bytes) = there { put(root, SAME, bytes); std::fs::File::options().write(true).open(root.join(SAME)).unwrap().set_modified(time).unwrap(); }
                if tried { std::fs::write(journal.join(".incomplete"), SAME).unwrap(); }
            });
            let case = format!("after {done}, {there:?} in its place, tried by the older version: {tried}");
            let said = Publication::recover(root.path(), ".journal").and_then(|()| Publication::finalize_pending(root.path(), ".journal")).unwrap_err();
            assert_eq!(back_without(&said).unwrap(), [PathBuf::from(SAME)], "{case}: {said}");
            assert!(said.to_string().contains("older cover, or none, at PIONEER/Artwork/"), "{said}");
            let new = read(root.path(), LIBRARY).as_deref() == Some(b"new library");
            // The older version's note is about a file that is gone: then recovery goes back, as it did.
            assert_eq!(new, there.is_some() || !tried, "{case}");
            for (path, old, now) in [(SONG, None, Some(&b"song"[..])), (CUES, Some(&b"old cues"[..]), Some(b"new cues")), (RECORD, Some(b"old record"), Some(b"new record")), (GONE, Some(b"old song"), None)] {
                assert_eq!(read(root.path(), path).as_deref(), if new { now } else { old }, "{case}: {path}");
            }
            assert_eq!(read(root.path(), SAME).as_deref(), there, "{case}");
            assert!(!root.path().join(".journal").exists());
            Publication::recover(root.path(), ".journal").unwrap();
        } } }
    }

    /// The same where another program wrote to a library after the pull, which another part of recovery settles.
    #[test]
    fn a_cover_that_an_older_journal_lost_is_named_beside_a_library_another_program_changed() {
        let root = pulled(6, |root, journal| {
            as_before(journal);
            std::fs::remove_file(journal.join(".previous").join(SAME)).unwrap();
            put(root, LIBRARY, b"their library");
            std::fs::File::options().write(true).open(root.join(LIBRARY)).unwrap().set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(600)).unwrap();
        });
        let said = Publication::recover(root.path(), ".journal").unwrap_err();
        assert!(crate::durable::is_device_changed(&said), "{said}");
        let said = Publication::set_aside(root.path(), ".journal", &root.path().join("kept")).unwrap_err();
        assert_eq!(back_without(&said).unwrap(), [PathBuf::from(SAME)], "{said}");
        for (path, want) in [(SONG, Some(&b"song"[..])), (CUES, Some(b"new cues")), (LIBRARY, Some(b"their library")), (RECORD, Some(b"new record"))] {
            assert_eq!(read(root.path(), path).as_deref(), want, "{path}");
        }
        assert!(!root.path().join(".journal").exists());
        Publication::recover(root.path(), ".journal").unwrap();
    }

    /// The stick would play the wrong one, and no later sync has to notice.
    #[test]
    fn cues_that_an_older_journal_lost_still_refuse_and_the_library_is_not_touched() {
        let root = pulled(6, |_, journal| { as_before(journal); std::fs::remove_file(journal.join(".previous").join(CUES)).unwrap(); });
        let now = [SONG, CUES, SAME, LIBRARY, RECORD, GONE].map(|path| read(root.path(), path));
        for text in ["Missing publication image", "Publication image was lost for", "Publication image was lost for"] {
            let said = Publication::recover(root.path(), ".journal").unwrap_err().to_string();
            assert!(said.starts_with(text) && said.contains(CUES), "{said}");
            assert_eq!([SONG, CUES, SAME, LIBRARY, RECORD, GONE].map(|path| read(root.path(), path)), now);
        }
    }

    /// All that is on the stick, with its times.
    fn everything(root: &Path) -> std::collections::BTreeMap<PathBuf, (std::time::SystemTime, Option<Vec<u8>>)> {
        let (mut all, mut folders) = (std::collections::BTreeMap::new(), vec![root.to_owned()]);
        while let Some(folder) = folders.pop() {
            all.insert(folder.clone(), (folder.metadata().unwrap().modified().unwrap(), None));
            for entry in std::fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().path()) {
                if entry.is_dir() { folders.push(entry); } else { all.insert(entry.clone(), (entry.metadata().unwrap().modified().unwrap(), Some(std::fs::read(&entry).unwrap()))); }
            }
        }
        all
    }

    /// Recovers three times in each way there is, and says what it says each time. Nothing on the stick may change.
    fn refused_and_untouched(root: &Path, case: &str) -> String {
        std::fs::File::create(super::lock_file(root)).unwrap(); // Every sync leaves it on the stick.
        let (now, mut said) = (everything(root), Vec::new());
        for _ in 0..3 {
            said.push(Publication::recover(root, ".journal").unwrap_err().to_string());
            said.push(Publication::set_aside(root, ".journal", &root.join("PIONEER/rbxport/recovered-1")).unwrap_err().to_string());
            said.push(Publication::rollback_pending(root, ".journal").unwrap_err().to_string());
            assert!(everything(root) == now, "{case}: the stick changed");
        }
        assert!(said.iter().all(|one| *one == said[0]), "{case}: {said:?}");
        said.remove(0)
    }

    /// Whether the one in place is the previous one, only its copy could tell. When a song was gone as well, the set went back
    /// around it, to a mix that no later sync could write to, and the journal was deleted.
    #[test]
    fn a_library_or_a_record_that_an_older_journal_lost_refuses_before_anything_is_touched() {
        for path in [LIBRARY, RECORD] { for gone in [None, Some(SONG), Some(CUES)] { for tried in [None, Some(SONG), Some(path)] {
            let root = pulled(6, |root, journal| {
                as_before(journal);
                std::fs::remove_file(journal.join(".previous").join(path)).unwrap();
                if let Some(gone) = gone { std::fs::remove_file(root.join(gone)).unwrap(); }
                if let Some(tried) = tried { std::fs::write(journal.join(".incomplete"), tried).unwrap(); }
            });
            let case = format!("{path}, without {gone:?}, given up on for {tried:?}");
            let said = refused_and_untouched(root.path(), &case);
            assert!(said.contains(path) && said.contains("format the USB, which erases everything on it"), "{case}: {said}");
        } } }
    }

    /// The new one is in place and still in the journal, with one place for both names, and the previous one never came to the
    /// journal. All of the new set may be here, but a file under two names sends the set back.
    #[cfg(unix)]
    #[test]
    fn a_library_or_a_record_with_two_names_and_no_previous_one_refuses_before_anything_is_touched() {
        for path in [LIBRARY, RECORD] {
            let root = pulled(6, |root, journal| {
                as_before(journal);
                std::fs::remove_file(journal.join(".previous").join(path)).unwrap();
                for path in [SONG, path] {
                    std::fs::create_dir_all(journal.join(path).parent().unwrap()).unwrap();
                    std::fs::hard_link(root.join(path), journal.join(path)).unwrap();
                }
            });
            assert!(refused_and_untouched(root.path(), path).contains(path));
        }
    }

    /// The log belongs to a library: with the wrong one beside it, that library doesn't open.
    #[test]
    fn a_log_that_an_older_journal_lost_refuses_before_anything_is_touched() {
        const LOG: &str = "PIONEER/rekordbox/exportLibrary.db-wal";
        let root = tempfile::tempdir().unwrap();
        for path in [CUES, LOG, LIBRARY] { put(root.path(), path, b"old"); }
        let publication = Publication::new(root.path(), ".journal").unwrap();
        for path in [CUES, LOG, LIBRARY] { put(publication.stage(), path, b"new one"); }
        publication.commit_retained(&[CUES, LOG, LIBRARY].map(PathBuf::from)).unwrap();
        drop(publication);
        let journal = root.path().join(".journal");
        as_before(&journal);
        std::fs::remove_file(journal.join(".previous").join(LOG)).unwrap();
        std::fs::remove_file(root.path().join(CUES)).unwrap();
        assert!(refused_and_untouched(root.path(), LOG).contains(LOG));
    }

    /// macOS 15 gives the files of a sync a later time for some ten seconds. They count as another program's then and stay, which
    /// is right when all of the new set is there. Going back, the new library would stay among the old.
    #[test]
    fn a_late_library_that_an_older_journal_lost_stays_with_the_new_set_and_refuses_to_go_back() {
        let soon = |root: &Path| for path in [SONG, CUES, SAME, LIBRARY, RECORD] {
            let time = std::time::SystemTime::now() + std::time::Duration::from_secs(12);
            if root.join(path).exists() { std::fs::File::options().write(true).open(root.join(path)).unwrap().set_modified(time).unwrap(); }
        };
        for path in [LIBRARY, RECORD] {
            let root = pulled(6, |root, journal| { as_before(journal); std::fs::remove_file(journal.join(".previous").join(path)).unwrap(); soon(root); });
            assert!(crate::durable::is_device_changed(&Publication::recover(root.path(), ".journal").unwrap_err()));
            Publication::set_aside(root.path(), ".journal", &root.path().join("PIONEER/rbxport/recovered-1")).unwrap();
            for (path, want) in [(SONG, Some(&b"song"[..])), (CUES, Some(b"new cues")), (LIBRARY, Some(b"new library")), (RECORD, Some(b"new record")), (GONE, None)] {
                assert_eq!(read(root.path(), path).as_deref(), want, "{path}");
            }
            for tried in [false, true] {
                let root = pulled(6, |root, journal| {
                    as_before(journal);
                    std::fs::remove_file(journal.join(".previous").join(path)).unwrap();
                    std::fs::remove_file(root.join(SONG)).unwrap();
                    soon(root);
                    std::fs::write(journal.join(if tried { ".incomplete" } else { ".rollback" }), SONG).unwrap();
                });
                assert!(refused_and_untouched(root.path(), path).contains(path));
            }
        }
    }

    /// A drive that ignores a flush can lose the copy of the previous file and keep the new one. Our journals say which one is
    /// in place. When a song was gone as well, the new library stayed beside the old set, and nothing said so.
    #[test]
    fn a_new_file_whose_previous_one_is_lost_is_named_and_no_library_stays_in_the_old_set() {
        #[derive(Clone, Copy, Debug)]
        enum How { Switched, Sealed, Twice }
        for path in [CUES, LIBRARY, RECORD] { for how in [How::Switched, How::Sealed, How::Twice] {
            if matches!(how, How::Sealed) && path != RECORD || matches!(how, How::Twice) && !cfg!(target_os = "macos") { continue; }
            let root = pulled(6, |root, journal| {
                std::fs::remove_file(journal.join(".previous").join(path)).unwrap();
                match how {
                    How::Switched => {}
                    How::Sealed => for at in [root, &journal.join(".sealed")] { put(at, path, b"new record, sealed"); },
                    How::Twice => {
                        std::fs::create_dir_all(journal.join(path).parent().unwrap()).unwrap();
                        std::fs::hard_link(root.join(path), journal.join(path)).unwrap();
                    }
                }
                std::fs::remove_file(root.join(SONG)).unwrap();
                std::fs::write(journal.join(".rollback"), b"1").unwrap();
            });
            let case = format!("{path}, {how:?}");
            let said = Publication::recover(root.path(), ".journal").unwrap_err();
            assert_eq!(back_without(&said).unwrap(), [PathBuf::from(path)], "{case}: {said}");
            for (other, want) in [(SONG, None), (CUES, Some(&b"old cues"[..])), (LIBRARY, Some(b"old library")), (RECORD, Some(b"old record")), (GONE, Some(b"old song"))] {
                if other != path { assert_eq!(read(root.path(), other).as_deref(), want, "{case}: {other}"); }
            }
            if path != CUES || matches!(how, How::Twice) { assert_eq!(read(root.path(), path), None, "{case}"); }
            assert!(!root.path().join(".journal").exists(), "{case}");
            Publication::recover(root.path(), ".journal").unwrap();
        } }
    }

    /// Of the cues in place nothing says whether they are the old ones, so they are named, and the next sync looks at them.
    #[test]
    fn cues_that_an_older_journal_lost_are_named_when_the_set_goes_back() {
        for there in [&b"new cues"[..], b"old cues"] {
            let root = pulled(6, |root, journal| {
                as_before(journal);
                std::fs::remove_file(journal.join(".previous").join(CUES)).unwrap();
                put(root, CUES, there);
                std::fs::write(journal.join(".rollback"), b"1").unwrap();
            });
            let said = Publication::recover(root.path(), ".journal").unwrap_err();
            assert_eq!(back_without(&said).unwrap(), [PathBuf::from(CUES)], "{said}");
            for (path, want) in [(SONG, None), (CUES, Some(there)), (LIBRARY, Some(b"old library")), (RECORD, Some(b"old record")), (GONE, Some(b"old song"))] {
                assert_eq!(read(root.path(), path).as_deref(), want, "{path}");
            }
            Publication::recover(root.path(), ".journal").unwrap();
        }
    }

    /// The first sync of a stick goes back to nothing at all.
    #[test]
    fn a_sealed_record_with_its_image_still_in_the_journal_goes_when_there_was_none() {
        let root = tempfile::tempdir().unwrap();
        let publication = Publication::new(root.path(), ".journal").unwrap();
        for path in [SONG, RECORD] { put(publication.stage(), path, b"new"); }
        publication.commit_retained(&[SONG, RECORD].map(PathBuf::from)).unwrap();
        drop(publication);
        let journal = root.path().join(".journal");
        put(&journal, RECORD, b"new");
        for at in [root.path(), &journal.join(".sealed")] { put(at, RECORD, b"new, sealed"); }
        Publication::rollback_pending(root.path(), ".journal").unwrap();
        assert_eq!([SONG, RECORD].map(|path| read(root.path(), path)), [None, None]);
    }

    /// Both names of a doubled new song go aside. When the library that another program wrote stays, it may list the song, and
    /// nothing said that it was gone. The same goes for one that waits in the journal, which goes with it.
    #[cfg(unix)]
    #[test]
    fn a_new_song_that_goes_aside_is_named_when_a_library_that_stays_may_list_it() {
        for (there, waits, lost) in [(true, true, true), (true, false, false), (false, true, true), (false, false, true)] {
            let root = pulled(6, |root, journal| {
                as_before(journal);
                if waits {
                    std::fs::create_dir_all(journal.join(SONG).parent().unwrap()).unwrap();
                    std::fs::hard_link(root.join(SONG), journal.join(SONG)).unwrap();
                }
                if !there { std::fs::remove_file(root.join(SONG)).unwrap(); }
                put(root, LIBRARY, b"their new library");
                super::note_theirs(journal, &[LIBRARY.into()], true, Some(super::Lists::New)).unwrap();
            });
            let said = Publication::recover(root.path(), ".journal");
            let (case, named) = (format!("there: {there}, waits: {waits}"), said.as_ref().err().and_then(back_without));
            assert_eq!(named, lost.then(|| [PathBuf::from(SONG)]).as_ref().map(|one| &one[..]), "{case}: {said:?}");
            assert_eq!((read(root.path(), SONG).is_some(), read(root.path(), LIBRARY).unwrap()), (there && !waits, b"their new library".to_vec()), "{case}");
            assert!(!root.path().join(".journal").exists(), "{case}");
        }
    }

    /// Going on, the new file took its name from the journal a second time. On FAT that frees the place of the file it replaces,
    /// which is its own. Here the two names have one inode, and the file has to come out with another.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_new_file_with_two_names_and_no_previous_one_gets_a_place_of_its_own_on_the_way_forward() {
        use std::os::unix::fs::MetadataExt;
        for older in [true, false] { for path in [SAME, CUES, LIBRARY] {
            let root = pulled(6, |root, journal| {
                // One of ours only gets there on a drive that ignores a flush.
                if older { as_before(journal); }
                std::fs::remove_file(journal.join(".previous").join(path)).unwrap();
                std::fs::create_dir_all(journal.join(path).parent().unwrap()).unwrap();
                std::fs::hard_link(root.join(path), journal.join(path)).unwrap();
            });
            let place = |root: &Path| root.join(path).metadata().unwrap().ino();
            let (now, before) = (read(root.path(), path), place(root.path()));
            Publication::recover(root.path(), ".journal").unwrap();
            assert_ne!(place(root.path()), before, "{path}, older: {older}");
            assert_eq!(read(root.path(), path), now, "{path}, older: {older}");
            for (path, want) in [(SONG, Some(&b"song"[..])), (CUES, Some(b"new cues")), (SAME, Some(b"cover")), (LIBRARY, Some(b"new library")), (RECORD, Some(b"new record")), (GONE, None)] {
                assert_eq!(read(root.path(), path).as_deref(), want, "{path}");
            }
        } }
    }

    /// The same where another program changed the library since. That keeps recovery on its way forward, also past a cover with
    /// two names whose previous one is there.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_new_file_with_two_names_gets_a_place_of_its_own_before_a_library_another_program_changed() {
        use std::os::unix::fs::MetadataExt;
        let root = pulled(6, |root, journal| {
            as_before(journal);
            for path in [SONG, SAME] {
                std::fs::create_dir_all(journal.join(path).parent().unwrap()).unwrap();
                std::fs::hard_link(root.join(path), journal.join(path)).unwrap();
            }
        });
        let places = || [SONG, SAME].map(|path| root.path().join(path).metadata().unwrap().ino());
        let before = places();
        put(root.path(), LIBRARY, b"their new library");
        std::fs::File::open(root.path().join(LIBRARY)).unwrap().set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(600)).unwrap();
        assert!(crate::durable::is_device_changed(&Publication::recover(root.path(), ".journal").unwrap_err()));
        Publication::set_aside(root.path(), ".journal", &root.path().join("kept")).unwrap();
        assert!(places().iter().zip(before).all(|(now, before)| *now != before));
        for (path, want) in [(SONG, &b"song"[..]), (SAME, b"cover"), (CUES, b"new cues"), (LIBRARY, b"their new library"), (RECORD, b"new record")] { assert_eq!(read(root.path(), path).as_deref(), Some(want), "{path}"); }
    }

    /// v1.14.1 put a finished journal in a folder made for it, and a pull can leave a file of the library under its old name there
    /// as well. The next sync deleted that name, and so the place of the library's file counted as free.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_file_that_is_still_in_the_finished_journal_of_an_older_version_keeps_a_place_of_its_own() {
        use std::os::unix::fs::MetadataExt;
        for path in [SONG, SAME, LIBRARY] {
            let root = tempfile::tempdir().unwrap();
            let finished = root.path().join(".rbxport-retired-old/completed");
            for path in [SONG, SAME, LIBRARY] { put(root.path(), path, b"new"); }
            put(&finished, "publication.json", b"[]");
            put(&finished, &format!(".previous/{path}"), b"old");
            std::fs::create_dir_all(finished.join(path).parent().unwrap()).unwrap();
            std::fs::hard_link(root.path().join(path), finished.join(path)).unwrap();
            let place = || root.path().join(path).metadata().unwrap().ino();
            let before = place();
            drop(Publication::new(root.path(), ".journal").unwrap());
            assert_ne!(place(), before, "{path}");
            assert_eq!([SONG, SAME, LIBRARY].map(|path| read(root.path(), path)), [(); 3].map(|()| Some(b"new".to_vec())), "{path}");
            assert!(!root.path().join(".rbxport-retired-old").exists(), "{path}");
        }
    }

    /// A file that waits in the journal says that a later library was not switched yet. One with two names only looks as if it
    /// waits. v1.14.1 flushed nothing in between, so there recovery took the new library for the old one, and the songs it lists went.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_file_with_two_names_does_not_say_what_a_library_lists_in_an_older_journal() {
        for (older, waits, want) in [(false, true, super::Lists::Old), (true, true, super::Lists::Old), (true, false, super::Lists::Either)] {
            let root = tempfile::tempdir().unwrap();
            for path in [CUES, RECORD, LIBRARY] { put(root.path(), path, b"old"); }
            let publication = Publication::new(root.path(), ".journal").unwrap();
            for path in [SONG, CUES, RECORD, LIBRARY] { put(publication.stage(), path, b"new one"); }
            publication.commit_retained(&[SONG, CUES, RECORD, LIBRARY].map(PathBuf::from)).unwrap();
            drop(publication);
            let journal = root.path().join(".journal");
            if older { as_before(&journal); }
            std::fs::create_dir_all(journal.join(SONG).parent().unwrap()).unwrap();
            std::fs::hard_link(root.path().join(SONG), journal.join(SONG)).unwrap();
            if waits { std::fs::remove_file(root.path().join(SONG)).unwrap(); }
            let paths = [SONG, CUES, RECORD, LIBRARY].map(PathBuf::from);
            let steps: Vec<super::Step<'_>> = paths.iter().map(|path| super::Step { path, present: true, had_target: Some(path != Path::new(SONG)), from: None }).collect();
            assert_eq!(super::lists(root.path(), &journal, &steps, &[LIBRARY.into()]).unwrap(), Some(want), "older: {older}, waits: {waits}");
        }
    }

    /// A pull can keep the new name of a file and not that the old one is gone from the journal. By that name the previous file
    /// looked like the one in place, and the sealed record stayed among the old set.
    #[test]
    fn a_record_that_is_in_place_and_still_in_the_journal_goes_back_too() {
        let root = pulled(6, |root, journal| {
            for (at, bytes) in [(journal, &b"new record"[..]), (&journal.join(".sealed"), b"new record, sealed"), (root, b"new record, sealed")] { put(at, RECORD, bytes); }
            std::fs::write(journal.join(".rollback"), b"1").unwrap();
        });
        Publication::recover(root.path(), ".journal").unwrap();
        for (path, want) in [(SONG, None), (CUES, Some(&b"old cues"[..])), (LIBRARY, Some(b"old library")), (RECORD, Some(b"old record")), (GONE, Some(b"old song"))] {
            assert_eq!(read(root.path(), path).as_deref(), want, "{path}");
        }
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
            std::fs::write(journal.join(CUES), b"old cues").unwrap();
            let time = root.join(CUES).metadata().unwrap().modified().unwrap();
            std::fs::File::options().write(true).open(journal.join(CUES)).unwrap().set_modified(time).unwrap();
        });
        Publication::rollback_pending(root.path(), ".journal").unwrap();
        assert_eq!(read(root.path(), CUES).as_deref(), Some(&b"old cues"[..]));
    }

    /// Should a Mac number the files of a stick by something else than their place, nothing shows that two names have one.
    #[test]
    #[cfg(target_os = "macos")]
    fn two_names_with_a_number_each_both_stay_whole_and_the_next_sync_goes_through() {
        let root = pulled(1, |root, journal| {
            let (song, image) = (root.join(SONG), journal.join(SONG));
            std::fs::create_dir_all(image.parent().unwrap()).unwrap();
            std::fs::copy(&song, &image).unwrap();
            std::fs::File::options().write(true).open(image).unwrap().set_modified(song.metadata().unwrap().modified().unwrap()).unwrap();
        });
        Publication::recover(root.path(), ".journal").unwrap();
        assert_eq!([SONG, LIBRARY].map(|path| read(root.path(), path)), [None, Some(b"old library".to_vec())]);
        let publication = Publication::new(root.path(), ".journal").unwrap();
        put(publication.stage(), SONG, b"song");
        publication.commit(&[SONG.into()]).unwrap();
        assert_eq!(read(root.path(), SONG).as_deref(), Some(&b"song"[..]));
        let folders: Vec<PathBuf> = std::fs::read_dir(root.path()).unwrap().map(|entry| entry.unwrap().path()).filter(|path| path.file_name().unwrap().to_string_lossy().starts_with(".rbxport-damaged-")).collect();
        let aside: Vec<Vec<u8>> = folders.iter().flat_map(|folder| std::fs::read_dir(folder).unwrap()).map(|entry| std::fs::read(entry.unwrap().path()).unwrap()).collect();
        assert_eq!(aside, [b"song", b"song"]);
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
        assert_eq!(left("old"), 0);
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
    fn a_library_changed_by_a_player_with_a_wrong_clock_stays() {
        let root = pulled(3, |_, _| {});
        put(root.path(), LIBRARY, b"theirs");
        std::fs::File::options().write(true).open(root.path().join(LIBRARY)).unwrap().set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000)).unwrap();
        let error = Publication::recover(root.path(), ".journal").unwrap_err();
        assert!(crate::durable::is_device_changed(&error), "{error}");
        Publication::set_aside(root.path(), ".journal", &root.path().join("kept")).unwrap();
        assert_eq!([LIBRARY, CUES, SONG].map(|path| read(root.path(), path)), [Some(b"theirs".to_vec()), Some(b"old cues".to_vec()), Some(b"song".to_vec())]);
        assert_eq!(read(root.path(), &format!("kept/previous/{LIBRARY}")).as_deref(), Some(&b"old library"[..]));
    }

    fn years_ago(path: &Path) {
        std::fs::File::options().write(true).open(path).unwrap().set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000)).unwrap();
    }

    /// Recovers as the exporter does, and says whether it saw another program's file.
    fn recovered(root: &Path) -> bool {
        let Err(error) = Publication::recover(root, ".journal") else { return false };
        assert!(crate::durable::is_device_changed(&error), "{error}");
        Publication::set_aside(root, ".journal", &root.join("kept")).unwrap();
        true
    }

    /// The new library was in place when the stick was pulled. A player added to it, and then recovery has to go back.
    #[test]
    fn a_new_library_changed_by_a_player_with_a_wrong_clock_stays() {
        for path in [LIBRARY, CUES] {
            for marked in [false, true] {
                let root = pulled(5, |root, journal| {
                    // The record's name went back to the old one, which is half of its rename.
                    std::fs::copy(journal.join(".previous").join(RECORD), root.join(RECORD)).unwrap();
                    if marked { super::mark_rollback(journal).unwrap(); }
                });
                put(root.path(), path, b"written on a player");
                years_ago(&root.path().join(path));
                let seen = recovered(root.path());
                assert_eq!(read(root.path(), path).as_deref(), Some(&b"written on a player"[..]), "{path}, marked {marked}, seen {seen}");
                assert!(!root.path().join(".journal").exists());
            }
        }
    }

    /// Nothing was published yet under the name another program took, whatever time its file has.
    #[test]
    fn a_file_with_an_early_time_under_a_name_that_was_free_does_not_stop_recovery_for_good() {
        for bytes in [&b"another song"[..], b"song"] {
            let root = pulled(0, |_, _| {});
            put(root.path(), SONG, bytes);
            years_ago(&root.path().join(SONG));
            recovered(root.path());
            assert_eq!([SONG, LIBRARY, RECORD, GONE].map(|path| read(root.path(), path)), [bytes, b"old library", b"old record", b"old song"].map(|bytes| Some(bytes.to_vec())));
            assert!(!root.path().join(".journal").exists());
        }
    }

    /// Every sync names the log of the database, to take away the one there is. A player can leave one where there was none.
    #[test]
    fn a_log_with_an_early_time_does_not_stop_recovery_for_good() {
        const DATABASE: &str = "PIONEER/rekordbox/exportLibrary.db";
        for (database, done) in [(false, true), (true, true), (false, false), (true, false)] {
            let root = tempfile::tempdir().unwrap();
            for path in [DATABASE, RECORD] { put(root.path(), path, b"old"); }
            let publication = Publication::new(root.path(), ".journal").unwrap();
            for path in [DATABASE, RECORD] { put(publication.stage(), path, b"new"); }
            let log = format!("{DATABASE}-wal");
            publication.commit_retained(&[log.as_str(), DATABASE, RECORD].map(PathBuf::from)).unwrap();
            drop(publication);
            let journal = root.path().join(".journal");
            if !done {
                for path in [RECORD, DATABASE] {
                    std::fs::create_dir_all(journal.join(path).parent().unwrap()).unwrap();
                    std::fs::rename(root.path().join(path), journal.join(path)).unwrap();
                    std::fs::copy(journal.join(".previous").join(path), root.path().join(path)).unwrap();
                }
                // A library is copied before the journal is there, the record only as it goes.
                std::fs::remove_file(journal.join(".previous").join(RECORD)).unwrap();
            }
            put(root.path(), &log, b"written on a player");
            years_ago(&root.path().join(&log));
            if database {
                put(root.path(), DATABASE, b"changed on a player");
                years_ago(&root.path().join(DATABASE));
            }
            let said = format!("the database too: {database}, published: {done}");
            assert!(recovered(root.path()), "{said}");
            assert!(!journal.exists(), "{said}");
            // A log belongs to the database it was written beside.
            assert_eq!(read(root.path(), &log).is_some(), database, "{said}");
            if database { assert_eq!(read(root.path(), DATABASE).as_deref(), Some(&b"changed on a player"[..]), "{said}"); }
        }
    }

    #[test]
    fn what_is_lost_is_said_also_when_its_note_cannot_go() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        before_saying(root.path(), &[GONE.into()]).unwrap();
        let mode = |mode| std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        mode(0o500);
        let error = say(root.path(), Vec::new()).unwrap_err();
        mode(0o700);
        assert_eq!(back_without(&error), Some(&[PathBuf::from(GONE)][..]), "{error}");
    }

    /// Has the copy of the old library hold only half of it, as a drive can leave it that writes in its own order.
    fn tear(journal: &Path) {
        let copy = journal.join(".previous").join(LIBRARY);
        let time = copy.metadata().unwrap().modified().unwrap();
        std::fs::write(&copy, b"old l\0\0\0\0\0\0").unwrap();
        std::fs::File::options().write(true).open(&copy).unwrap().set_modified(time).unwrap();
    }

    #[test]
    fn a_torn_copy_of_the_old_library_is_made_again_from_the_one_in_use() {
        let root = pulled(2, |_, journal| tear(journal));
        Publication::recover(root.path(), ".journal").unwrap();
        assert_eq!(read(root.path(), LIBRARY).as_deref(), Some(&b"new library"[..]));
        Publication::rollback_pending(root.path(), ".journal").unwrap();
        assert_eq!([LIBRARY, CUES, GONE].map(|path| read(root.path(), path)), [Some(b"old library".to_vec()), Some(b"old cues".to_vec()), Some(b"old song".to_vec())]);
    }

    #[test]
    fn a_torn_copy_of_the_old_library_is_never_put_back() {
        let root = pulled(6, |_, journal| tear(journal));
        let error = Publication::rollback_pending(root.path(), ".journal").unwrap_err();
        assert!(error.to_string().starts_with(&format!("The previous library is back, without {LIBRARY}.")), "{error}");
        // The new library goes as well: every later sync would take it for a change made on the stick. The next one writes it.
        assert_eq!([LIBRARY, CUES, GONE, SONG].map(|path| read(root.path(), path)), [None, Some(b"old cues".to_vec()), Some(b"old song".to_vec()), None]);
        assert!(!root.path().join(".journal").exists(), "nothing is left to stop the next sync");
        // Nor does it stop a publication that goes on.
        let root = pulled(6, |_, journal| tear(journal));
        Publication::recover(root.path(), ".journal").unwrap();
        Publication::finalize_pending(root.path(), ".journal").unwrap();
        assert_eq!(read(root.path(), LIBRARY).as_deref(), Some(&b"new library"[..]));
    }

    /// Replaces each of `files` in one publication that is not verified yet.
    fn replaced(files: &[PathBuf]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for file in files { put(root.path(), file.to_str().unwrap(), b"old library"); }
        let publication = Publication::new(root.path(), ".journal").unwrap();
        for file in files { put(publication.stage(), file.to_str().unwrap(), b"new library"); }
        publication.commit_retained(files).unwrap();
        root
    }

    /// Putting a backup back (`device_backup::restore`) replaces the logs of both databases with the rest.
    #[test]
    fn a_torn_copy_is_found_among_all_the_files_a_library_can_have() {
        for library in ["PIONEER", ".PIONEER"] {
            let files = ["export.pdb", "exportExt.pdb", "playlists3.sync", "playlists3Plus.sync", "exportLibrary.db", "exportLibrary.db-wal", "exportLibrary.db-shm", "exportLibrary.db-journal", "exportSyncCore.db", "exportSyncCore.db-wal", "exportSyncCore.db-shm", "exportSyncCore.db-journal"]
                .map(|file| PathBuf::from(format!("{library}/rekordbox/{file}")));
            let root = replaced(&files);
            let journal = root.path().join(".journal");
            let copy = |file: &PathBuf| journal.join(".previous").join(file);
            for (at, torn) in files.iter().enumerate() {
                std::fs::write(copy(torn), b"old l\0\0\0\0\0\0").unwrap();
                for file in &files { drop_torn(&journal, file).unwrap(); }
                let kept: Vec<_> = files.iter().filter(|file| copy(file).exists()).collect();
                assert_eq!(kept, files[at + 1..].iter().collect::<Vec<_>>(), "{} was torn", torn.display());
            }
        }
    }

    #[test]
    fn songs_of_an_album_called_rekordbox_are_no_libraries() {
        let mut files: Vec<_> = (0..20).map(|song| PathBuf::from(format!("Contents/a/rekordbox/{song}.mp3"))).collect();
        files.push(LIBRARY.into());
        let root = replaced(&files);
        let notes: Vec<_> = std::fs::read_dir(root.path().join(".journal")).unwrap().flatten().map(|entry| entry.file_name().into_string().unwrap()).filter(|name| name.starts_with(KEPT)).collect();
        assert_eq!(notes.iter().map(|name| name.matches('-').count()).collect::<Vec<_>>(), [1], "only the library is noted: {notes:?}");
    }

    const RENAMED: &str = "Contents/b/renamed.mp3";

    /// A stick after a sync that renamed `GONE` to `RENAMED`, not verified yet. Both names are then
    /// there, with these bytes, each written before that sync or, when `true`, an hour after it.
    fn renamed(old: (&[u8], bool), new: (&[u8], bool)) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for path in [CUES, LIBRARY, RECORD] { put(root.path(), path, b"old"); }
        put(root.path(), GONE, b"song");
        let publication = Publication::new(root.path(), ".journal").unwrap();
        for path in [CUES, LIBRARY, RECORD] { put(publication.stage(), path, b"new"); }
        publication.stage_move(Path::new(GONE), Path::new(RENAMED)).unwrap();
        publication.commit_retained(&[CUES, RENAMED, LIBRARY, RECORD].map(PathBuf::from)).unwrap();
        drop(publication);
        let hour = std::time::Duration::from_secs(3600);
        for (path, (bytes, later)) in [(GONE, old), (RENAMED, new)] {
            put(root.path(), path, bytes);
            let time = if later { std::time::SystemTime::now() + hour } else { std::time::SystemTime::now() - hour };
            std::fs::File::options().write(true).open(root.path().join(path)).unwrap().set_modified(time).unwrap();
        }
        root
    }

    fn all(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        let (mut found, mut folders) = (std::collections::BTreeMap::new(), vec![root.to_owned()]);
        while let Some(folder) = folders.pop() {
            for path in std::fs::read_dir(folder).unwrap().flatten().map(|entry| entry.path()) {
                if path.is_dir() { folders.push(path) } else { found.insert(path.strip_prefix(root).unwrap().to_owned(), std::fs::read(&path).unwrap()); }
            }
        }
        found
    }

    /// As upstream has it, whose own test of this runs on Linux only (rbl-export, `retained_single_move_recovery.rs`).
    #[test]
    fn a_renamed_song_someone_else_changed_stops_a_rollback_before_anything_is_touched() {
        let root = renamed((b"song", false), (b"theirs", true));
        let before = all(root.path());
        for _ in 0..2 {
            let error = Publication::rollback_pending(root.path(), ".journal").unwrap_err();
            assert!(error.to_string().starts_with("Relocated audio changed during rollback"), "{error}");
            assert_eq!([GONE, RENAMED].map(|path| read(root.path(), path)), [Some(b"song".to_vec()), Some(b"theirs".to_vec())]);
            let mut after = all(root.path());
            assert_eq!(after.remove(Path::new(".journal/.rollback")), Some(b"1".to_vec()));
            assert_eq!(after, before);
        }
    }

    #[test]
    fn it_stops_the_way_forward_and_the_settling_as_early() {
        // The stick was pulled before the new cues were in place.
        let root = renamed((b"song", false), (b"theirs", true));
        let journal = root.path().join(".journal");
        std::fs::rename(root.path().join(CUES), journal.join(CUES)).unwrap();
        std::fs::rename(journal.join(".previous").join(CUES), root.path().join(CUES)).unwrap();
        let before = all(root.path());
        Publication::recover(root.path(), ".journal").unwrap_err();
        assert_eq!(all(root.path()), before);
        Publication::set_aside(root.path(), ".journal", &root.path().join("kept")).unwrap_err();
        assert_eq!(all(root.path()), before);
        assert!(!root.path().join("kept").exists());
    }

    #[test]
    fn doing_what_the_message_says_lets_the_next_sync_go_through() {
        let goes_on = |root: &Path, back: bool| {
            let recovered = if back { Publication::rollback_pending(root, ".journal") } else { Publication::recover(root, ".journal").and_then(|()| Publication::finalize_pending(root, ".journal")) };
            recovered.unwrap();
            assert!(!root.join(".journal").exists());
            let next = Publication::new(root, ".journal").unwrap();
            put(next.stage(), SONG, b"next");
            next.commit(&[PathBuf::from(SONG)]).unwrap();
            assert_eq!(read(root, SONG).as_deref(), Some(&b"next"[..]));
        };
        for back in [false, true] {
            // (what stands under the old name, under the new one, what the message has moved off the stick)
            for (old, new, off) in [((&b"song"[..], false), (&b"theirs"[..], true), vec![RENAMED]), ((b"theirs", true), (b"song", false), vec![GONE]), ((b"song", false), (b"theirs", false), vec![RENAMED, GONE])] {
                for &moved in &off {
                    let root = renamed(old, new);
                    let error = if back { Publication::rollback_pending(root.path(), ".journal") } else { Publication::recover(root.path(), ".journal") }.unwrap_err().to_string();
                    assert!(error.contains(GONE) && error.contains(RENAMED) && error.contains("then sync again"), "{error}");
                    assert_eq!(error.contains(&format!("Move {moved} off the stick")), off.len() == 1, "{error}");
                    std::fs::remove_file(root.path().join(moved)).unwrap();
                    let left = if moved == GONE { new.0 } else { old.0 };
                    goes_on(root.path(), back);
                    // The one that is left is the song: under its old name when all goes back, else under the name it has.
                    let library: &[u8] = if back { b"old" } else { b"new" };
                    assert_eq!(read(root.path(), LIBRARY).as_deref(), Some(library));
                    assert_eq!(read(root.path(), if back { GONE } else { RENAMED }).as_deref(), Some(left), "back {back}, moved {moved}");
                }
            }
        }
    }

    #[test]
    fn a_renamed_song_under_both_names_goes_back_whatever_their_times_say() {
        let root = renamed((b"song", false), (b"song", true));
        Publication::rollback_pending(root.path(), ".journal").unwrap();
        assert_eq!([GONE, RENAMED, LIBRARY, CUES].map(|path| read(root.path(), path)), [Some(b"song".to_vec()), None, Some(b"old".to_vec()), Some(b"old".to_vec())]);
    }

    /// Another program changes `paths` an hour after the sync, and the next sync settles that.
    fn settle_theirs(root: &Path, paths: &[&str]) -> std::io::Result<()> {
        for path in paths {
            put(root, path, b"theirs");
            let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
            std::fs::File::options().write(true).open(root.join(path)).unwrap().set_modified(later).unwrap();
        }
        let error = Publication::recover(root, ".journal").unwrap_err();
        assert!(crate::durable::is_device_changed(&error), "{error}");
        Publication::set_aside(root, ".journal", &root.join("kept")).map(|_| ())
    }

    /// The record never left the journal.
    fn no_record_yet(root: &Path, journal: &Path) {
        std::fs::rename(root.join(RECORD), journal.join(RECORD)).unwrap();
        std::fs::rename(journal.join(".previous").join(RECORD), root.join(RECORD)).unwrap();
    }

    /// The record has left the journal, and its name still has the old one.
    fn half_a_record(root: &Path, journal: &Path) {
        std::fs::copy(journal.join(".previous").join(RECORD), root.join(RECORD)).unwrap();
    }

    #[test]
    fn no_song_goes_that_another_programs_library_may_list() {
        type Undo = fn(&Path, &Path);
        let (new, old) = (Some(&b"song"[..]), Some(&b"old song"[..]));
        let cases: [(usize, Undo, [Option<&[u8]>; 4]); 5] = [
            // The library's own rename was the last thing done. Rekordbox can have read either.
            (4, |_, _| {}, [new, old, Some(b"new cues"), Some(b"new record")]),
            // It read the new one for certain, and the record can only go back.
            (5, half_a_record, [new, old, Some(b"old cues"), Some(b"old record")]),
            // As the first, with a song already on its way out.
            (6, no_record_yet, [new, old, Some(b"new cues"), Some(b"new record")]),
            // It read the new one for certain, and all goes on.
            (6, |_, _| {}, [new, None, Some(b"new cues"), Some(b"new record")]),
            // It read the old one for certain.
            (2, |_, _| {}, [None, old, Some(b"old cues"), Some(b"old record")]),
        ];
        for (case, (done, undo, want)) in cases.into_iter().enumerate() {
            let root = pulled(done, undo);
            settle_theirs(root.path(), &[LIBRARY]).unwrap();
            assert_eq!([SONG, GONE, CUES, RECORD].map(|path| read(root.path(), path)), want.map(|bytes| bytes.map(<[u8]>::to_vec)), "case {case}");
            assert_eq!((read(root.path(), LIBRARY), root.path().join(".journal").exists()), (Some(b"theirs".to_vec()), false), "case {case}");
        }
    }

    #[test]
    fn an_old_log_never_comes_back_beside_a_database_another_program_wrote() {
        const DATABASE: &str = "PIONEER/rekordbox/exportLibrary.db";
        const LOG: &str = "PIONEER/rekordbox/exportLibrary.db-wal";
        let root = tempfile::tempdir().unwrap();
        for path in [LOG, DATABASE, RECORD] { put(root.path(), path, b"old"); }
        let publication = Publication::new(root.path(), ".journal").unwrap();
        for path in [DATABASE, RECORD] { put(publication.stage(), path, b"new"); }
        publication.commit_retained(&[LOG, DATABASE, RECORD].map(PathBuf::from)).unwrap();
        drop(publication);
        // The record is only half in place, so all goes back but for the database.
        half_a_record(root.path(), &root.path().join(".journal"));
        settle_theirs(root.path(), &[DATABASE]).unwrap();
        assert_eq!([DATABASE, LOG, RECORD].map(|path| read(root.path(), path)), [Some(b"theirs".to_vec()), None, Some(b"old".to_vec())]);
        assert_eq!(read(&root.path().join("kept/previous"), LOG), Some(b"old".to_vec()));

        // Nor does a new one get there, when a backup that is put back brings one.
        let root = tempfile::tempdir().unwrap();
        put(root.path(), DATABASE, b"old");
        let publication = Publication::new(root.path(), ".journal").unwrap();
        for path in [DATABASE, LOG] { put(publication.stage(), path, b"new"); }
        publication.commit_retained(&[DATABASE, LOG].map(PathBuf::from)).unwrap();
        drop(publication);
        std::fs::rename(root.path().join(LOG), root.path().join(".journal").join(LOG)).unwrap();
        settle_theirs(root.path(), &[DATABASE]).unwrap();
        assert_eq!([DATABASE, LOG].map(|path| read(root.path(), path)), [Some(b"theirs".to_vec()), None]);
    }

    #[test]
    fn a_renamed_song_keeps_both_names_for_another_programs_library() {
        use std::os::unix::fs::MetadataExt as _;
        for (undo, want) in [(no_record_yet as fn(&Path, &Path), "new"), (half_a_record, "old")] {
            for name in [GONE, RENAMED] {
                let root = renamed((b"song", false), (b"song", false));
                std::fs::remove_file(root.path().join(name)).unwrap();
                undo(root.path(), &root.path().join(".journal"));
                settle_theirs(root.path(), &[LIBRARY]).unwrap();
                assert_eq!([GONE, RENAMED, RECORD, CUES].map(|path| read(root.path(), path)), [&b"song"[..], b"song", want.as_bytes(), want.as_bytes()].map(|bytes| Some(bytes.to_vec())), "{want}, without {name}");
                assert_ne!(root.path().join(GONE).metadata().unwrap().ino(), root.path().join(RENAMED).metadata().unwrap().ino(), "each has a place of its own");
                assert!(!root.path().join(".journal").exists());
            }
        }
    }

    /// Where a pull lost the new file, the released version puts a copy of the previous one back, and never goes on.
    #[test]
    fn a_journal_an_older_version_gave_up_on_goes_back() {
        for (done, path) in [(1, SONG), (2, CUES), (4, LIBRARY), (5, RECORD)] {
            let root = pulled(done, |root, journal| {
                std::fs::remove_file(root.join(path)).unwrap();
                let previous = journal.join(".previous").join(path);
                if previous.exists() { std::fs::copy(previous, root.join(path)).unwrap(); }
                put(journal, ".incomplete", path.as_bytes());
            });
            Publication::recover(root.path(), ".journal").unwrap_or_else(|error| panic!("{path}: {error}"));
            assert_eq!([SONG, CUES, LIBRARY, RECORD, GONE].map(|path| read(root.path(), path)), [None, Some(&b"old cues"[..]), Some(b"old library"), Some(b"old record"), Some(b"old song")].map(|bytes| bytes.map(<[u8]>::to_vec)), "{path}");
            assert!(!root.path().join(".journal").exists(), "{path}");
        }
        // Another program can have written to that copy since.
        let root = pulled(4, |root, journal| {
            std::fs::write(root.join(LIBRARY), b"their library").unwrap();
            std::fs::File::options().write(true).open(root.join(LIBRARY)).unwrap().set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60)).unwrap();
            put(journal, ".incomplete", LIBRARY.as_bytes());
        });
        assert!(crate::durable::is_device_changed(&Publication::recover(root.path(), ".journal").unwrap_err()));
        Publication::set_aside(root.path(), ".journal", &root.path().join("PIONEER/rbxport/recovered-1")).unwrap();
        assert_eq!([SONG, LIBRARY, RECORD, GONE].map(|path| read(root.path(), path)), [&b"song"[..], b"their library", b"old record", b"old song"].map(|bytes| Some(bytes.to_vec())), "it can list the songs of either set");
        assert!(!root.path().join(".journal").exists());
    }

    #[test]
    fn songs_stay_when_another_program_changed_the_library_that_lists_them() {
        // The new library was in place when the stick was pulled, and rekordbox changed it since. A cover was
        // published with the bytes it had, which alone would look like half a rename.
        let root = pulled(4, |_, _| {});
        settle_theirs(root.path(), &[LIBRARY]).unwrap();
        assert_eq!([LIBRARY, SONG, CUES, RECORD].map(|path| read(root.path(), path)), [Some(b"theirs".to_vec()), Some(b"song".to_vec()), Some(b"new cues".to_vec()), Some(b"new record".to_vec())]);
    }

    /// Recovery was going back when it was pulled itself, before or after the old library was in place again.
    #[test]
    fn a_library_another_program_wrote_between_two_pulls_is_not_lost() {
        let left = [4, 3].map(|done| {
            let root = pulled(done, |_, journal| super::mark_rollback(journal).unwrap());
            put(root.path(), LIBRARY, b"theirs");
            let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
            std::fs::File::options().write(true).open(root.path().join(LIBRARY)).unwrap().set_modified(later).unwrap();
            if Publication::recover(root.path(), ".journal").is_err() { Publication::set_aside(root.path(), ".journal", &root.path().join("kept")).unwrap(); }
            assert!(!root.path().join(".journal").exists());
            // It can list the old songs and the new.
            [LIBRARY, SONG, GONE].map(|path| read(root.path(), path).map(|bytes| String::from_utf8(bytes).unwrap()))
        });
        let all = ["theirs", "song", "old song"].map(|text| Some(text.to_owned()));
        assert_eq!(left, [all.clone(), all]);
    }

    #[test]
    fn a_new_library_still_in_the_journal_too_is_not_another_program() {
        // The stick kept half of the rename that put it in place, and rekordbox then changed some cues.
        let root = pulled(4, |root, journal| {
            std::fs::create_dir_all(journal.join(LIBRARY).parent().unwrap()).unwrap();
            std::fs::hard_link(root.join(LIBRARY), journal.join(LIBRARY)).unwrap();
        });
        settle_theirs(root.path(), &[CUES]).unwrap();
        assert_eq!([LIBRARY, CUES, SONG].map(|path| read(root.path(), path)), [Some(b"old library".to_vec()), Some(b"theirs".to_vec()), None]);
    }

    #[test]
    fn a_record_lost_on_its_way_out_does_not_stop_the_settling() {
        // The pull took the old record as it was set aside, and rekordbox then changed the library.
        let root = pulled(4, |root, _| std::fs::remove_file(root.join(RECORD)).unwrap());
        settle_theirs(root.path(), &[LIBRARY]).unwrap();
        assert_eq!([LIBRARY, RECORD, CUES, GONE].map(|path| read(root.path(), path)), [Some(b"theirs".to_vec()), Some(b"new record".to_vec()), Some(b"new cues".to_vec()), Some(b"old song".to_vec())]);
    }

    fn written_ago(path: &Path, seconds: u64) {
        std::fs::File::open(path).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(seconds)).unwrap();
    }

    /// All that is on the stick was written an hour earlier.
    fn an_hour_ago(root: &Path) {
        let mut names = Vec::new();
        super::list(root, &mut names).unwrap();
        for name in names {
            let time = name.metadata().unwrap().modified().unwrap();
            std::fs::File::open(name).unwrap().set_modified(time - std::time::Duration::from_secs(3600)).unwrap();
        }
    }

    /// What recovery does to the journal must not make a file look older than the publication's last step.
    #[test]
    fn cues_another_program_wrote_over_stay_when_recovery_was_there_before() {
        for back in [false, true] {
            let root = pulled(4, |_, journal| if back { super::mark_rollback(journal).unwrap() });
            let journal = root.path().join(".journal");
            an_hour_ago(root.path());
            // Recovery is pulled when it has written down the time.
            super::Digests::of(&journal).unwrap().note(&journal).unwrap();
            // As long as ours.
            put(root.path(), CUES, b"new cuez");
            written_ago(&root.path().join(CUES), 600);
            let error = Publication::recover(root.path(), ".journal").unwrap_err();
            assert!(crate::durable::is_device_changed(&error), "back {back}: {error}");
            Publication::set_aside(root.path(), ".journal", &root.path().join("kept")).unwrap();
            assert_eq!(read(root.path(), CUES).as_deref(), Some(&b"new cuez"[..]), "back {back}");
            assert_eq!(read(root.path(), LIBRARY), Some(if back { b"old library".to_vec() } else { b"new library".to_vec() }), "back {back}");
        }
        // Recovery writes the time down itself. This one waits to be verified, with the journal still there.
        let root = pulled(4, |_, _| {});
        an_hour_ago(root.path());
        Publication::recover(root.path(), ".journal").unwrap();
        put(root.path(), CUES, b"new cuez");
        written_ago(&root.path().join(CUES), 600);
        assert!(crate::durable::is_device_changed(&Publication::recover(root.path(), ".journal").unwrap_err()));
    }

    /// FAT has no time zones: a Mac in another one reads other times off the whole stick, but the time that recovery had written
    /// down stayed. A library of another program then looked only late and was lost, or the sync's own cues looked like theirs.
    #[test]
    fn a_library_another_program_wrote_over_stays_in_another_time_zone() {
        for noted in [false, true] { for quarters in [-32, -4, -3, 1, 4, 36] {
            let root = pulled(6, |_, journal| { as_before(journal); super::mark_rollback(journal).unwrap() });
            let (journal, case) = (root.path().join(".journal"), format!("noted: {noted}, {quarters} quarters of an hour"));
            an_hour_ago(root.path());
            if noted { super::Digests::of(&journal).unwrap().note(&journal).unwrap(); }
            put(root.path(), LIBRARY, b"their new library");
            written_ago(&root.path().join(LIBRARY), 600);
            let mut names = vec![root.path().to_owned()];
            super::list(root.path(), &mut names).unwrap();
            for name in names {
                let (time, by) = (name.metadata().unwrap().modified().unwrap(), std::time::Duration::from_secs(900 * u64::from(i32::unsigned_abs(quarters))));
                std::fs::File::open(name).unwrap().set_modified(if quarters < 0 { time - by } else { time + by }).unwrap();
            }
            let said = Publication::recover(root.path(), ".journal").unwrap_err();
            assert!(crate::durable::is_device_changed(&said) && said.to_string().contains(LIBRARY), "{case}: {said}");
            Publication::set_aside(root.path(), ".journal", &root.path().join("kept")).unwrap();
            assert_eq!([LIBRARY, CUES, RECORD].map(|path| read(root.path(), path).unwrap()), [&b"their new library"[..], b"old cues", b"old record"], "{case}");
        } }
    }

    #[test]
    fn cues_another_program_changed_since_stay_though_recovery_changed_the_journal_first() {
        // The new song was also pulled halfway, so the way is back, and recovery begins with an old parting.
        let root = pulled(3, |root, journal| {
            std::fs::remove_file(root.join(SONG)).unwrap();
            put(journal, ".parting-1", b"[]");
        });
        // The sync was an hour ago, and theirs ten minutes.
        an_hour_ago(root.path());
        put(root.path(), CUES, b"theirs");
        written_ago(&root.path().join(CUES), 600);
        let error = Publication::recover(root.path(), ".journal").unwrap_err();
        assert!(crate::durable::is_device_changed(&error), "{error}");
        Publication::set_aside(root.path(), ".journal", &root.path().join("kept")).unwrap();
        assert_eq!((read(root.path(), CUES).as_deref(), read(root.path(), LIBRARY).as_deref()), (Some(&b"theirs"[..]), Some(&b"old library"[..])));
    }

    #[test]
    fn times_the_driver_moved_after_the_sync_are_not_another_program() {
        let root = pulled(4, |_, _| {});
        let soon = std::time::SystemTime::now() + std::time::Duration::from_secs(12);
        for path in [SONG, CUES, SAME, LIBRARY] { std::fs::File::options().write(true).open(root.path().join(path)).unwrap().set_modified(soon).unwrap(); }
        Publication::recover(root.path(), ".journal").unwrap();
        assert_eq!(read(root.path(), LIBRARY).as_deref(), Some(&b"new library"[..]));
    }

    /// The new library has a late time, and so it stayed as another program's: among the old set, or with the old one's log beside
    /// it, which then doesn't open ("database disk image is malformed").
    #[test]
    fn a_library_with_a_late_time_goes_with_its_set_in_an_older_journal() {
        const DATABASE: &str = "PIONEER/rekordbox/exportLibrary.db";
        const LOG: &str = "PIONEER/rekordbox/exportLibrary.db-wal";
        const NEW: &str = "PIONEER/rekordbox/exportExt.pdb";
        for back in [false, true] { for late in [12, 600] { for lost in [false, true] {
            if back && lost { continue; } // Refused.
            let root = tempfile::tempdir().unwrap();
            for path in [CUES, DATABASE, LOG, RECORD] { put(root.path(), path, b"old"); }
            let publication = Publication::new(root.path(), ".journal").unwrap();
            for path in [CUES, NEW, DATABASE, RECORD] { put(publication.stage(), path, b"new one"); }
            publication.commit_retained(&[CUES, NEW, DATABASE, LOG, RECORD].map(PathBuf::from)).unwrap();
            drop(publication);
            let journal = root.path().join(".journal");
            as_before(&journal);
            // The pull came before the log left.
            std::fs::rename(journal.join(".previous").join(LOG), root.path().join(LOG)).unwrap();
            if back { std::fs::write(journal.join(".rollback"), b"1").unwrap(); }
            if lost { std::fs::remove_file(journal.join(".previous").join(DATABASE)).unwrap(); }
            for path in [CUES, NEW, DATABASE, RECORD] {
                let time = std::time::SystemTime::now() + std::time::Duration::from_secs(late);
                std::fs::File::options().write(true).open(root.path().join(path)).unwrap().set_modified(time).unwrap();
            }
            let said = Publication::recover(root.path(), ".journal");
            let now = || [CUES, NEW, DATABASE, LOG, RECORD].map(|path| read(root.path(), path).map(|bytes| bytes == b"old"));
            if late == 12 {
                if back { said.unwrap(); } else {
                    assert!(crate::durable::is_device_changed(&said.unwrap_err()));
                    Publication::set_aside(root.path(), ".journal", &root.path().join("PIONEER/rbxport/recovered-1")).unwrap();
                }
                let _ = Publication::finalize_pending(root.path(), ".journal");
                assert_eq!(now(), if back { [Some(true), None, Some(true), Some(true), Some(true)] } else { [Some(false), Some(false), Some(false), None, Some(false)] }, "back: {back}, lost: {lost}");
            } else {
                assert!(crate::durable::is_device_changed(&said.unwrap_err()), "that late it is another program's");
            }
        } } }
    }

    /// Whether the set goes back is only known once another program's library is settled. One that is only late must not stay then.
    /// But when a log is beside it that no sync made, another program has opened it. A sealed record can still have its first image in
    /// the journal, and that stops nothing.
    #[test]
    fn a_late_library_stays_when_the_set_goes_on_and_not_when_it_goes_back() {
        const DATABASE: &str = "PIONEER/rekordbox/exportLibrary.db";
        const LOG: &str = "PIONEER/rekordbox/exportLibrary.db-wal";
        for (lost, opened) in [(None, false), (Some(RECORD), false), (Some(CUES), false), (None, true), (Some(RECORD), true)] {
            let root = tempfile::tempdir().unwrap();
            for path in [CUES, DATABASE, RECORD] { put(root.path(), path, b"old"); }
            let publication = Publication::new(root.path(), ".journal").unwrap();
            for path in [SONG, CUES, DATABASE, RECORD] { put(publication.stage(), path, b"new one"); }
            publication.commit_retained(&[SONG, CUES, DATABASE, LOG, RECORD].map(PathBuf::from)).unwrap();
            drop(publication);
            as_before(&root.path().join(".journal"));
            if let Some(lost) = lost { std::fs::remove_file(root.path().join(lost)).unwrap(); }
            if opened { put(root.path(), LOG, b"their log"); }
            if lost.is_none() {
                for at in [RECORD, &format!(".journal/.sealed/{RECORD}")] { put(root.path(), at, b"new one"); }
                put(root.path(), &format!(".journal/{RECORD}"), b"not sealed");
                std::fs::File::options().write(true).open(root.path().join(RECORD)).unwrap().set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(12)).unwrap();
            }
            for path in [DATABASE, LOG] { if let Ok(file) = std::fs::File::options().write(true).open(root.path().join(path)) { file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(12)).unwrap(); } }
            let case = format!("lost: {lost:?}, opened: {opened}");
            assert!(crate::durable::is_device_changed(&Publication::recover(root.path(), ".journal").unwrap_err()), "{case}");
            let keep = root.path().join("PIONEER/rbxport/recovered-1");
            if lost == Some(CUES) {
                // Going on is found out to be impossible at the cues, and the next sync goes back.
                Publication::set_aside(root.path(), ".journal", &keep).unwrap_err();
                Publication::recover(root.path(), ".journal").unwrap();
            } else {
                let mut stay = Publication::set_aside(root.path(), ".journal", &keep).unwrap().unwrap();
                stay.sort();
                assert_eq!(stay, match (opened, lost) { (true, Some(_)) => vec![DATABASE, LOG], (true, None) => vec![RECORD, DATABASE, LOG], (false, Some(_)) => vec![], (false, None) => vec![RECORD, DATABASE] }.iter().map(PathBuf::from).collect::<Vec<_>>(), "{case}");
            }
            let lost = lost.is_some();
            let (rest, database) = (if lost { b"old".to_vec() } else { b"new one".to_vec() }, if lost && !opened { b"old".to_vec() } else { b"new one".to_vec() });
            assert_eq!([CUES, RECORD, DATABASE].map(|path| read(root.path(), path)), [Some(rest.clone()), Some(rest), Some(database)], "{case}");
            if !lost { assert_eq!(read(&keep.join("previous"), DATABASE).as_deref(), Some(&b"old"[..]), "{case}"); }
            assert!(!root.path().join(".journal").exists(), "{case}");
        }
    }

    /// A rollback of an older version takes the new file off first, to `.rejected`, and then gives the previous one its name. From
    /// there on it is the one in place, though the journal has no copy of it any more.
    #[test]
    fn what_a_rollback_of_an_older_version_put_back_already_is_not_named_as_lost() {
        for older in [true, false] { for path in [LIBRARY, RECORD, CUES] {
            let root = pulled(6, |root, journal| {
                if older { as_before(journal); }
                put(journal, ".rollback", b"1");
                std::fs::create_dir_all(journal.join(".rejected").join(path).parent().unwrap()).unwrap();
                std::fs::rename(root.join(path), journal.join(".rejected").join(path)).unwrap();
                std::fs::rename(journal.join(".previous").join(path), root.join(path)).unwrap();
            });
            Publication::recover(root.path(), ".journal").unwrap();
            for (path, want) in [(SONG, None), (CUES, Some(&b"old cues"[..])), (LIBRARY, Some(b"old library")), (RECORD, Some(b"old record")), (GONE, Some(b"old song"))] {
                assert_eq!(read(root.path(), path).as_deref(), want, "{path}, older: {older}");
            }
        } }
    }

    /// There the new file can still be in its place as well, when the pull lost the previous one.
    #[test]
    fn a_library_that_a_rollback_of_an_older_version_lost_is_refused() {
        for path in [LIBRARY, RECORD] {
            let root = pulled(6, |root, journal| {
                as_before(journal);
                put(journal, ".rollback", b"1");
                std::fs::create_dir_all(journal.join(".rejected").join(path).parent().unwrap()).unwrap();
                std::fs::hard_link(root.join(path), journal.join(".rejected").join(path)).unwrap();
                std::fs::remove_file(journal.join(".previous").join(path)).unwrap();
            });
            assert!(refused_and_untouched(root.path(), path).contains(path));
        }
    }

    /// In a journal from before 1.3.0 upstream stops at such a library itself, when all the rest is there. Not when the set goes back.
    #[test]
    fn a_library_that_the_oldest_journals_lost_refuses_before_anything_goes_back() {
        let root = pulled(5, |root, journal| {
            as_before(journal);
            let record = std::fs::read_to_string(journal.join("publication.json")).unwrap().replace("\"exact\":true", "\"exact\":false");
            assert!(!record.contains("\"exact\":true"));
            std::fs::write(journal.join("publication.json"), record).unwrap();
            std::fs::remove_file(journal.join(".previous").join(LIBRARY)).unwrap();
            std::fs::remove_file(root.join(RECORD)).unwrap();
        });
        assert!(refused_and_untouched(root.path(), "a journal from before 1.3.0").contains(LIBRARY));
    }

    /// The record has its name and is still in the journal, or it is sealed. By its late time it counted as another program's, and stayed
    /// when the rest went back. What reads as the journal's file is that file.
    #[cfg(unix)]
    #[test]
    fn a_late_record_goes_with_its_set_in_an_older_journal() {
        for (free, sealed) in [(false, false), (true, false), (false, true), (true, true)] {
            let root = tempfile::tempdir().unwrap();
            if !free { for path in [LIBRARY, RECORD] { put(root.path(), path, b"old"); } }
            let publication = Publication::new(root.path(), ".journal").unwrap();
            for path in [SONG, LIBRARY, RECORD] { put(publication.stage(), path, b"new one"); }
            publication.commit_retained(&[SONG, LIBRARY, RECORD].map(PathBuf::from)).unwrap();
            drop(publication);
            let journal = root.path().join(".journal");
            as_before(&journal);
            if sealed { for at in [RECORD, &format!(".journal/.sealed/{RECORD}")] { put(root.path(), at, b"new one, sealed"); } }
            let twice = if sealed { SONG } else { RECORD };
            std::fs::create_dir_all(journal.join(twice).parent().unwrap()).unwrap();
            std::fs::hard_link(root.path().join(twice), journal.join(twice)).unwrap();
            for path in [LIBRARY, RECORD] { std::fs::File::options().write(true).open(root.path().join(path)).unwrap().set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(12)).unwrap(); }
            assert!(crate::durable::is_device_changed(&Publication::recover(root.path(), ".journal").unwrap_err()));
            Publication::set_aside(root.path(), ".journal", &root.path().join("PIONEER/rbxport/recovered-1")).unwrap();
            let old = (!free).then(|| b"old".to_vec());
            assert_eq!([SONG, LIBRARY, RECORD].map(|path| read(root.path(), path)), [None, old.clone(), old], "free: {free}, sealed: {sealed}");
        }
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
    fn a_name_a_repair_cut_to_nothing_counts_as_gone() {
        // macOS repairs a pulled stick when it is plugged in: of two names for one file, one keeps it and the other has no bytes.
        // First a song on its way out, then new cues that had just taken the name of the old ones.
        for emptied_on_the_stick in [true, false] {
            let root = pulled(6, |root, journal| {
                let (name, kept) = (root.join(GONE), journal.join(".previous").join(GONE));
                if !emptied_on_the_stick { std::fs::rename(&kept, &name).unwrap(); }
                std::fs::write(if emptied_on_the_stick { name } else { kept }, b"").unwrap();
            });
            Publication::recover(root.path(), ".journal").unwrap();
            assert_eq!((read(root.path(), LIBRARY).as_deref(), read(root.path(), GONE)), (Some(&b"new library"[..]), None), "{emptied_on_the_stick}");

            let root = pulled(2, |root, journal| {
                if emptied_on_the_stick { std::fs::rename(root.join(CUES), journal.join(CUES)).unwrap(); }
                std::fs::write(if emptied_on_the_stick { root.join(CUES) } else { journal.join(CUES) }, b"").unwrap();
            });
            Publication::recover(root.path(), ".journal").unwrap();
            for (path, want) in [(CUES, &b"new cues"[..]), (LIBRARY, b"new library")] { assert_eq!(read(root.path(), path).as_deref(), Some(want), "{path}, {emptied_on_the_stick}"); }
        }
    }

    #[test]
    fn a_doubled_file_is_known_by_its_bytes_where_file_numbers_say_nothing() {
        let twin = |from: &Path, to: &Path| {
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(from, to).unwrap();
            std::fs::File::options().write(true).open(to).unwrap().set_modified(from.metadata().unwrap().modified().unwrap()).unwrap();
        };
        let root = pulled(1, |root, journal| twin(&root.join(SONG), &journal.join(SONG)));
        Publication::recover(root.path(), ".journal").unwrap();
        assert_eq!((read(root.path(), SONG), read(root.path(), LIBRARY).as_deref()), (None, Some(&b"old library"[..])));
        let root = pulled(6, |root, journal| twin(&journal.join(".previous").join(GONE), &root.join(GONE)));
        Publication::recover(root.path(), ".journal").unwrap();
        assert_eq!((read(root.path(), GONE), read(root.path(), LIBRARY).as_deref()), (None, Some(&b"new library"[..])));
    }

    #[test]
    fn a_file_that_was_empty_all_along_stays() {
        const LOG: &str = "PIONEER/rekordbox/exportLibrary.db-wal";
        for back in [false, true] {
            let root = tempfile::tempdir().unwrap();
            put(root.path(), LOG, b"");
            let publication = Publication::new(root.path(), ".journal").unwrap();
            put(publication.stage(), SONG, b"");
            publication.commit_retained(&[SONG, LOG].map(PathBuf::from)).unwrap();
            drop(publication);
            if back { Publication::rollback_pending(root.path(), ".journal") } else { Publication::recover(root.path(), ".journal") }.unwrap();
            let empty = Some(Vec::new());
            assert_eq!((read(root.path(), SONG), read(root.path(), LOG)), if back { (None, empty) } else { (empty, None) });
        }
    }

    /// On FAT32 and exFAT macOS puts a `._` file beside each file and folder an app writes.
    #[test]
    fn the_companions_macos_writes_do_not_split_a_new_folder() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("Contents")).unwrap();
        let publication = Publication::new(root.path(), ".journal").unwrap();
        let songs = ["Contents/New/Album/a.mp3", "Contents/New/Album/b.mp3"];
        let companions = ["Contents/._New", "Contents/New/._Album", "Contents/New/Album/._a.mp3", "Contents/New/Album/._b.mp3"];
        for path in songs.iter().chain(&companions) { put(publication.stage(), path, path.as_bytes()); }
        use std::os::unix::fs::MetadataExt as _;
        let node = |root: &Path| std::fs::metadata(root.join("Contents/New")).unwrap().ino();
        let staged = node(publication.stage());
        // The exporter lists all it finds in the stage, companions too.
        let mut paths: Vec<PathBuf> = songs.iter().chain(&companions).map(PathBuf::from).collect();
        paths.sort();
        publication.commit(&paths).unwrap();
        for path in songs { assert_eq!(read(root.path(), path).as_deref(), Some(path.as_bytes()), "{path}"); }
        assert_eq!(node(root.path()), staged, "the staged folder itself");
        assert!(!root.path().join(".journal").exists());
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

    #[test]
    fn a_record_that_went_wrong_in_the_stage_is_not_taken_for_ours() {
        for wrong in [false, true] {
            let root = tempfile::tempdir().unwrap();
            for path in [LIBRARY, RECORD] { put(root.path(), path, b"old"); }
            let publication = Publication::new(root.path(), ".journal").unwrap();
            put(publication.stage(), LIBRARY, b"new library");
            publication.stage_record(Path::new(RECORD), b"new record").unwrap();
            let names = format!(r#"[{{"path":"{LIBRARY}"}},{{"path":"{RECORD}"}}]"#);
            let noted = |written: &super::Written| super::with_digests(publication.stage(), names.as_bytes(), &std::collections::BTreeMap::new(), written).unwrap();
            assert_eq!(noted(&publication.written), noted(&super::Written::default()), "the journal says what it said before");
            if wrong { put(publication.stage(), RECORD, b"nEw record"); }
            publication.commit_retained(&[LIBRARY, RECORD].map(PathBuf::from)).unwrap();
            drop(publication);
            // As macOS 15 leaves it. By its time alone it is another program's.
            let later = std::time::SystemTime::now() + std::time::Duration::from_secs(10);
            std::fs::File::options().write(true).open(root.path().join(RECORD)).unwrap().set_modified(later).unwrap();
            let recovered = Publication::recover(root.path(), ".journal");
            assert_eq!(recovered.as_ref().is_err_and(crate::durable::is_device_changed), wrong, "{recovered:?}");
            assert_eq!(recovered.is_ok(), !wrong);
        }
    }
}

/// Test only: whether this run leaves that part out, to see that the pull model notices.
pub(crate) fn broken(part: &str) -> bool {
    std::env::var("BREAK").is_ok_and(|named| named == part)
}
