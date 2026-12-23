//! Keeping a stick's previous file while its name goes on answering.
//!
//! Upstream set a file aside with one rename and put the new one in place
//! with a second. A stick pulled between the two had no file there: no
//! library at all, when it was `export.pdb`. The previous file is copied
//! aside instead, and the new image then replaces it in one rename.

use std::io::ErrorKind;
use std::path::Path;

use crate::durable::{create_dir_all, sync_dir};

/// Copies `from` to `to` whole, with its time, under a temporary name first,
/// so a `to` that exists is complete. `false` when the stick has no room, and
/// the caller moves the file as before.
pub(crate) fn copy(from: &Path, to: &Path) -> std::io::Result<bool> {
    let parent = to.parent().unwrap_or(Path::new("."));
    create_dir_all(parent)?;
    let kept = (|| {
        let mut source = std::fs::File::open(from)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        std::io::copy(&mut source, &mut temp)?;
        temp.as_file().set_modified(source.metadata()?.modified()?)?;
        // Not a full drive flush: the new image, already flushed, is what
        // recovery rolls forward to. This copy only serves a rollback.
        #[cfg(unix)]
        rustix::fs::fsync(temp.as_file())?;
        temp.persist(to).map_err(|e| e.error)?;
        sync_dir(parent)
    })();
    match kept {
        Ok(()) => Ok(true),
        Err(e) if matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::FileTooLarge) => Ok(false),
        Err(e) => Err(e),
    }
}
