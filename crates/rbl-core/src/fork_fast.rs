//! Fast, pull-safe directory and staging barrier batching for USB exports.
//!
//! 1. `flush_staged`: flushes every staged file and directory with `fsync`
//!    (in parallel when there are many entries) and issues a single
//!    drive-cache barrier at the end instead of calling `F_FULLFSYNC` on
//!    every file.
//! 2. `DirBatch`: during `Publication::finish`, batches directory creation
//!    and `sync_dirs` across contiguous `New` entries (invisible until the
//!    libraries switch) and contiguous `Removed` entries (after the libraries
//!    have already switched), flushing with one `sync_dirs` barrier before
//!    any changed, moved, or catalog file is touched.
//! 3. `write_plain`: atomic write with `fsync` (no `F_FULLFSYNC`), for
//!    journal markers and receipts immediately followed by a full barrier.

use std::collections::{BTreeSet, HashSet};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::durable::{at, flush, plain_sync, sync_dir, unsupported};

const PARALLEL_SYNC_MIN: usize = 8;
const SYNC_WORKERS: usize = 8;

/// Whether `path` is a player catalog, its SQLite companion, or the rbxport
/// manifest. Those always flush individually in publication order.
pub(crate) fn is_catalog_or_record(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|dir| dir == "rekordbox")
        || path.ends_with("rbxport/manifest.json")
}

/// Atomic file write using `plain_sync` (no `F_FULLFSYNC`), for internal
/// journal files immediately followed by a full drive-cache barrier.
pub(crate) fn write_plain(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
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
    let sync_one = |path: &PathBuf| -> io::Result<()> {
        let image = stage.join(path);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&image)
            .and_then(|file| plain_sync(&file))
            .map_err(at("flush", &image))
    };
    if files.len() < PARALLEL_SYNC_MIN {
        for path in files {
            sync_one(path)?;
        }
        return Ok(());
    }
    let chunk_size = files.len().div_ceil(SYNC_WORKERS);
    std::thread::scope(|scope| {
        let handles: Vec<_> = files
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || -> io::Result<()> {
                    for path in chunk {
                        sync_one(path)?;
                    }
                    Ok(())
                })
            })
            .collect();
        let mut first_err: Option<io::Error> = None;
        for handle in handles {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                Err(_) => {
                    if first_err.is_none() {
                        first_err = Some(io::Error::other("staged sync worker panicked"));
                    }
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    })
}

fn plain_sync_dirs(dirs: &[PathBuf]) -> io::Result<()> {
    #[cfg(not(unix))]
    {
        let _ = dirs;
        return Ok(());
    }
    #[cfg(unix)]
    {
        let sync_one = |dir: &PathBuf| -> io::Result<()> {
            if let Err(error) = std::fs::File::open(dir).and_then(|file| plain_sync(&file)) {
                if !unsupported(&error) {
                    return Err(error);
                }
            }
            Ok(())
        };
        if dirs.len() < PARALLEL_SYNC_MIN {
            for dir in dirs {
                sync_one(dir)?;
            }
            return Ok(());
        }
        let chunk_size = dirs.len().div_ceil(SYNC_WORKERS);
        std::thread::scope(|scope| {
            let handles: Vec<_> = dirs
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || -> io::Result<()> {
                        for dir in chunk {
                            sync_one(dir)?;
                        }
                        Ok(())
                    })
                })
                .collect();
            let mut first_err: Option<io::Error> = None;
            for handle in handles {
                match handle.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                    Err(_) => {
                        if first_err.is_none() {
                            first_err = Some(io::Error::other("directory sync worker panicked"));
                        }
                    }
                }
            }
            first_err.map_or(Ok(()), Err)
        })
    }
}

/// Flushes every staged file and directory with a blocking `fsync` (in
/// parallel when many entries are staged), then issues a single drive-cache
/// barrier (`F_FULLFSYNC` via `durable::flush`) on the last staged file
/// (or the stage directory when no files are staged).
///
/// Any real I/O error on a file fails immediately, naming that file, as the
/// serial path does. Directory `ENOTSUP` is skipped, as in `sync_dirs`.
pub(crate) fn flush_staged(stage: &Path, images: &[PathBuf], directories: &[PathBuf]) -> io::Result<()> {
    let dir_paths: Vec<PathBuf> = directories.iter().map(|d| stage.join(d)).collect();
    let Some((last_image, earlier_images)) = images.split_last() else {
        if let Some((last_dir, rest_dirs)) = dir_paths.split_last() {
            plain_sync_dirs(rest_dirs)?;
            sync_dir(last_dir)?;
        }
        return Ok(());
    };
    plain_sync_files(stage, earlier_images)?;
    plain_sync_dirs(&dir_paths)?;
    let last = stage.join(last_image);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&last)
        .and_then(|file| flush(&file))
        .map_err(at("flush", &last))?;
    sync_dir(stage)
}

/// Accumulates parent directories modified by a contiguous batch of `New` or
/// `Removed` renames so they can be flushed together with one `F_FULLFSYNC`
/// barrier before the next catalog or replacement step.
#[derive(Default)]
pub(crate) struct DirBatch {
    dirs: BTreeSet<PathBuf>,
    known: HashSet<PathBuf>,
}

impl DirBatch {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Creates `path` and any missing ancestors without issuing an immediate
    /// `F_FULLFSYNC`, recording each modified parent for the next [`Self::flush`].
    pub(crate) fn create_dir_all(&mut self, path: &Path) -> io::Result<()> {
        if self.known.contains(path) {
            return Ok(());
        }
        let mut missing = Vec::new();
        let mut cur = path;
        while !self.known.contains(cur) && !cur.exists() {
            missing.push(cur.to_path_buf());
            let Some(parent) = cur.parent().filter(|p| !p.as_os_str().is_empty()) else {
                break;
            };
            cur = parent;
        }
        if !missing.is_empty() {
            std::fs::create_dir_all(path)?;
            for dir in missing.iter().rev() {
                if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
                    self.dirs.insert(parent.to_path_buf());
                } else {
                    self.dirs.insert(PathBuf::from("."));
                }
                self.known.insert(dir.clone());
            }
        } else {
            self.known.insert(path.to_path_buf());
        }
        Ok(())
    }

    pub(crate) fn mark(&mut self, dir: &Path) {
        self.dirs.insert(dir.to_path_buf());
    }

    /// Flushes every directory recorded in the batch (`plain_sync` in parallel
    /// + one `sync_dir` drive-cache barrier).
    pub(crate) fn flush(&mut self) -> io::Result<()> {
        if self.dirs.is_empty() {
            return Ok(());
        }
        let paths: Vec<PathBuf> = std::mem::take(&mut self.dirs).into_iter().collect();
        let Some((last, rest)) = paths.split_last() else {
            return Ok(());
        };
        plain_sync_dirs(rest)?;
        sync_dir(last)
    }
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
        assert!(!batch.dirs.is_empty());
        batch.flush().unwrap();
        assert!(batch.dirs.is_empty());
        batch.create_dir_all(&leaf).unwrap();
        assert!(batch.dirs.is_empty());
    }

    #[test]
    fn flush_staged_syncs_files_and_dirs_in_parallel_and_reports_missing_file() {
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
        let err = flush_staged(root.path(), &[PathBuf::from("missing")], &[PathBuf::new()]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("missing"), "{err}");
    }
}
