//! Fast, pull-safe directory and staging barrier batching for USB exports.
//!
//! 1. `flush_staged` and `seal_stage`: flush every staged file and directory
//!    with `fsync` one after another. `barrier` then issues a single
//!    drive-cache barrier instead of calling `F_FULLFSYNC` on every file.
//! 2. `DirBatch`: during `Publication::finish`, flushes each folder change
//!    with a plain `fsync` before the next, and issues one drive-cache barrier
//!    per run of `New` or `Removed` entries, before any catalog is touched.
//! 3. `write_plain`: atomic write with `fsync` (no `F_FULLFSYNC`), for
//!    journal markers and receipts immediately followed by a full barrier.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::durable::{at, flush, plain_sync, sync_dir, unsupported};
use crate::fork_keep;

#[cfg(test)]
pub(crate) mod order;

/// Whether `path` is the rbxport manifest (never read by a CDJ/player).
pub(crate) fn is_manifest(path: &Path) -> bool {
    path.ends_with("rbxport/manifest.json")
}

/// Whether `path` is a player catalog, its SQLite companion, or the rbxport
/// manifest. Those always flush individually in publication order. A song is
/// none of them, also in an album called `rekordbox`.
pub(crate) fn is_catalog_or_record(path: &Path) -> bool {
    let mut names = path.iter();
    let library = names.next().is_some_and(|root| root == "PIONEER" || root == ".PIONEER") && names.next().is_some_and(|folder| folder == "rekordbox");
    library && names.count() == 1 || is_manifest(path)
}

/// Whether `path` is a folder. A stick can lose track of one for a moment (rbl-export's `fork_stale.rs`), and std then says
/// there is none. That is asked once more, and is an error if it is still so.
pub(crate) fn is_folder(path: &Path) -> io::Result<bool> {
    let lost = |error: &io::Error| error.kind() == io::ErrorKind::StaleNetworkFileHandle;
    match std::fs::metadata(path).or_else(|error| if lost(&error) { std::fs::metadata(path) } else { Err(error) }) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(error) if lost(&error) => Err(at("look at", path)(error)),
        Err(_) => Ok(false),
    }
}

/// As std's, which says "File exists" of a folder that the stick lost track of.
pub(crate) fn make_dir_all(path: &Path) -> io::Result<()> {
    match std::fs::create_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => if is_folder(path)? { Ok(()) } else { Err(error) },
        done => done,
    }
}

/// Atomic file write using `plain_sync` (no `F_FULLFSYNC`), for internal
/// journal files immediately followed by a full drive-cache barrier.
pub(crate) fn write_plain(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    make_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    plain_sync(temp.as_file())?;
    temp.persist(path).map_err(|e| e.error)?;
    #[cfg(unix)]
    if let Err(error) = std::fs::File::open(parent).and_then(|dir| plain_sync(&dir)) {
        if !unsupported(&error) {
            return Err(error);
        }
    }
    Ok(())
}

fn plain_sync_files(stage: &Path, files: &[PathBuf]) -> io::Result<()> {
    for path in files {
        let image = stage.join(path);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&image)
            .and_then(|file| plain_sync(&file))
            .map_err(at("flush", &image))?;
    }
    Ok(())
}

fn plain_sync_dirs(dirs: &[impl AsRef<Path>]) -> io::Result<()> {
    #[cfg(not(unix))]
    {
        let _ = dirs;
        return Ok(());
    }
    #[cfg(unix)]
    {
        for dir in dirs {
            if let Err(error) = std::fs::File::open(dir.as_ref()).and_then(|file| plain_sync(&file)) {
                if !unsupported(&error) {
                    return Err(error);
                }
            }
        }
        Ok(())
    }
}

/// Says in the stage that what it brings must be verified before the previous
/// files go. Written in place and flushed by [`flush_staged`]: until the stage
/// becomes the journal nothing reads it, and a pull leaves a stage to delete.
pub(crate) const VERIFY: &str = ".verification-required";

/// Flushes every staged file and directory with a blocking `fsync`, one after
/// another. The drive-cache barrier for all of them is [`barrier`].
///
/// Kept single-threaded to avoid macOS FSKit lock contention on FAT32/exFAT.
/// Any real I/O error on a file fails immediately, naming that file, as the
/// serial path does. Directory `ENOTSUP` is skipped, as in `sync_dirs`.
pub(crate) fn flush_staged(stage: &Path, images: &[PathBuf], directories: &[PathBuf]) -> io::Result<()> {
    plain_sync_files(stage, images)?;
    if stage.join(VERIFY).try_exists()? {
        plain_sync_files(stage, &[VERIFY.into()])?;
    }
    let directories: Vec<PathBuf> = directories.iter().map(|dir| stage.join(dir)).collect();
    plain_sync_dirs(&directories)
}

/// Writes the record of what the stage brings, and flushes it like the rest.
pub(crate) fn seal_stage(stage: &Path, record: &[u8]) -> io::Result<()> {
    let path = stage.join("publication.json");
    let mut file = std::fs::File::create(&path)?;
    file.write_all(record)?;
    plain_sync(&file).map_err(at("flush", &path))?;
    plain_sync_dirs(&[stage])
}

/// Copies the files a publication replaces into its stage, before anything on
/// the stick changes. The [`barrier`] that follows is then for them too, and no
/// file is replaced while its copy may not be whole.
///
/// Without room a library stops the sync here (`fork_keep::keep_libraries`).
/// Cues and covers are left for their turn: refusing them could refuse the
/// sync that makes room.
pub(crate) fn keep_replaced<'a>(root: &Path, stage: &Path, replaced: impl Iterator<Item = &'a Path>) -> io::Result<()> {
    let (libraries, others): (Vec<_>, Vec<_>) = replaced.partition(|path| is_catalog_or_record(path));
    fork_keep::keep_libraries(root, stage, libraries.into_iter())?;
    if !fits(root, &others) { return Ok(()); }
    for path in others {
        if !fork_keep::copy(&root.join(path), &stage.join(".previous").join(path)).map_err(at("keep the previous", path))? { break; }
    }
    Ok(())
}

/// Whether the stick has room for a copy of all `paths`, and to spare for what
/// the publication still makes: its folders, and the finished record twice.
fn fits(root: &Path, paths: &[&Path]) -> bool {
    const SPARE: u64 = 64 * 1024 * 1024;
    if paths.is_empty() { return true; }
    let Ok(stick) = fs2::statvfs(root) else { return false };
    let unit = stick.allocation_granularity().max(4096);
    let size = paths.iter().filter_map(|path| root.join(path).metadata().ok()).map(|meta| meta.len().div_ceil(unit).saturating_mul(unit)).fold(SPARE, u64::saturating_add);
    stick.available_space() >= size
}

/// Copies a file that is replaced next, with a drive barrier after it. Only
/// one [`keep_replaced`] left for its turn comes here, or a journal from before that.
pub(crate) fn copy_now(from: &Path, to: &Path) -> io::Result<bool> {
    if !fork_keep::copy(from, to)? { return Ok(false); }
    fork_keep::barrier_at(to)?;
    Ok(true)
}

/// Puts the whole stage on the stick for certain, the kept files too. It
/// comes after the last `fsync` of anything in it, and right before the stage
/// gets the journal's name: a journal is never there without what it names.
pub(crate) fn barrier(stage: &Path) -> io::Result<()> {
    let path = stage.join("publication.json");
    std::fs::OpenOptions::new().write(true).open(&path).and_then(|file| flush(&file)).map_err(at("flush", &path))
}

/// Puts each change of a folder on the stick before the next begins, and one
/// drive-cache barrier after a run of them.
///
/// Only the barrier may wait. With several changes under way a pulled stick
/// can keep the later ones without the earlier: a folder's list then has a
/// gap, and what stands after it comes back once the gap is filled.
#[derive(Default)]
pub(crate) struct DirBatch {
    pending: Option<PathBuf>,
}

impl DirBatch {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Creates `path` and any missing folder above it, each written before it is used.
    pub(crate) fn create_dir_all(&mut self, path: &Path) -> io::Result<()> {
        let mut missing: Vec<&Path> = path.ancestors().take_while(|dir| !dir.as_os_str().is_empty() && !dir.exists()).collect();
        while let Some(dir) = missing.pop() {
            match std::fs::create_dir(dir) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
                _ => {}
            }
            let parent = dir.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            plain_sync_dirs(&[dir, parent])?;
            self.pending = Some(parent.to_path_buf());
        }
        Ok(())
    }

    /// A file or folder went from the folder `from` to the folder `to`. The old
    /// name goes first: a file under neither name is staged again by the next
    /// sync, while two names for one file share its place on the stick.
    pub(crate) fn moved(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        plain_sync_dirs(&[from, to])?;
        self.pending = Some(to.to_path_buf());
        Ok(())
    }

    /// The barrier, if anything changed since the last.
    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.pending.take().map_or(Ok(()), |dir| sync_dir(&dir))
    }
}

/// The old name of a file that was just renamed out of `folder` is off the stick.
pub(crate) fn left(folder: Option<&Path>) -> io::Result<()> {
    folder.map_or(Ok(()), |folder| plain_sync_dirs(&[folder]))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn catalogs_and_manifest_are_never_batched() {
        assert!(is_catalog_or_record(Path::new("PIONEER/rekordbox/export.pdb")));
        assert!(is_catalog_or_record(Path::new("PIONEER/rekordbox/exportLibrary.db-wal")));
        assert!(is_catalog_or_record(Path::new(".PIONEER/rbxport/manifest.json")));
        assert!(!is_catalog_or_record(Path::new("Contents/Artist/Album/song.mp3")));
        assert!(!is_catalog_or_record(Path::new("Contents/Artist/rekordbox/song.mp3")));
        assert!(!is_catalog_or_record(Path::new("Contents/rekordbox/song.mp3")));
        assert!(!is_catalog_or_record(Path::new("PIONEER/USBANLZ/P001/00000001/ANLZ0000.DAT")));
        assert!(!is_catalog_or_record(Path::new("PIONEER/Artwork/00001/a1.jpg")));
    }

    #[test]
    fn dir_batch_creates_and_flushes_nested_directories() {
        let root = tempfile::tempdir().unwrap();
        let mut batch = DirBatch::new();
        let leaf = root.path().join("a/b/c");
        batch.create_dir_all(&leaf).unwrap();
        assert!(leaf.is_dir());
        assert!(batch.pending.is_some());
        batch.flush().unwrap();
        batch.create_dir_all(&leaf).unwrap();
        assert!(batch.pending.is_none(), "nothing to make, nothing to flush");
    }

    #[test]
    fn flush_staged_syncs_files_and_dirs_and_reports_a_missing_file() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("a/b")).unwrap();
        let mut files = Vec::new();
        for i in 0..20 {
            let rel = PathBuf::from(format!("a/b/f{i:02}"));
            std::fs::write(root.path().join(&rel), b"data").unwrap();
            files.push(rel);
        }
        flush_staged(
            root.path(),
            &files,
            &[PathBuf::from("a/b"), PathBuf::from("a"), PathBuf::new()],
        )
        .unwrap();
        seal_stage(root.path(), b"[]").unwrap();
        barrier(root.path()).unwrap();
        assert_eq!(std::fs::read(root.path().join("publication.json")).unwrap(), b"[]");
        let err = flush_staged(root.path(), &[PathBuf::from("missing")], &[PathBuf::new()]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("missing"), "{err}");
    }
}
