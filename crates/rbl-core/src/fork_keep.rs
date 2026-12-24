//! Keeping a stick's previous file while its name goes on answering.
//!
//! Upstream set a file aside with one rename and put the new one in place
//! with a second. A stick pulled between the two had no file there: no
//! library at all, when it was `export.pdb`. The previous file is copied
//! aside instead, and the new image then replaces it in one rename.

use std::io::{ErrorKind, Read as _, Write as _};
use std::path::Path;

use crate::durable::{plain_sync, unsupported};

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
        Err(e) if matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::FileTooLarge) => Ok(false),
        Err(e) => Err(e),
    }
}
