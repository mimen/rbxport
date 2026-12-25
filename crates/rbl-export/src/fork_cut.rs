//! Whether a library or a cue file was cut, by what it says itself.
//!
//! A repair of a pulled stick can cut a file short, or a drive can leave it blank from some point on. Recovery then puts
//! the old one back. But another program may have written a shorter one, and that is a change made on the stick. So this
//! says yes only where something is missing that the file itself says it has. All else stays as it is.

use std::path::Path;

/// `size` is how long the file was when a sync wrote it.
pub(crate) fn cut(path: &Path, size: u64) -> bool {
    let Ok(bytes) = std::fs::read(path) else { return false };
    match path.extension().and_then(|kind| kind.to_str()) {
        // Each page is encrypted, and ends in a check sum.
        Some("db") => blank_from(&bytes, 64) || (bytes.len() as u64) < size && misses_pages(path, &bytes),
        Some("pdb") => pdb(&bytes).unwrap_or(false),
        _ => analysis(&bytes),
    }
}

/// Whether the last `count` bytes are zero.
fn blank_from(bytes: &[u8], count: usize) -> bool {
    bytes.len() >= count && bytes[bytes.len() - count..].iter().all(|byte| *byte == 0)
}

/// Whether the database has fewer pages than it says. It is asked about a copy: opened on the stick, it could leave a
/// log there. One that has a log on the stick may have the rest in that.
fn misses_pages(path: &Path, bytes: &[u8]) -> bool {
    let beside = |end: &str| { let mut name = path.as_os_str().to_owned(); name.push(end); Path::new(&name).symlink_metadata().is_ok() };
    if ["-wal", "-shm", "-journal"].into_iter().any(beside) { return false; }
    let Ok(folder) = tempfile::tempdir() else { return false };
    let copy = folder.path().join("library.db");
    if std::fs::write(&copy, bytes).is_err() { return false; }
    matches!(rbl_onelibrary::ExportLibrary::open_read_only(&copy), Err(rbl_onelibrary::Error::Sqlite(rusqlite::Error::SqliteFailure(error, _))) if error.code == rusqlite::ErrorCode::DatabaseCorrupt)
}

/// Whether a page is missing or blank that one of the tables leads to. `None` where that can't be followed.
fn pdb(bytes: &[u8]) -> Option<bool> {
    let library = rbl_pdb::Pdb::parse(bytes).ok()?;
    let size = library.page_size as usize;
    for table in &library.tables {
        let (mut at, mut left) = (table.first_page, bytes.len() / size);
        loop {
            let start = (at as usize).checked_mul(size)?;
            let Some(page) = bytes.get(start..start.checked_add(size)?) else { return Some(true) };
            if blank_from(page, size) { return Some(true); }
            let word = |at: usize| page.get(at..at + 4).and_then(|word| word.try_into().ok()).map(u32::from_le_bytes);
            if word(4)? != at { return None; }
            // How many rows the page has an index for, how many of those are there, and whether it has rows at all. The
            // index is at the end, and only a single row that was deleted leaves it blank.
            let (count, is_index) = (word(0x18)?, page[0x1b] & 0x40 != 0);
            let (rows, there) = (count & 0x1fff, (count >> 13) & 0x7ff);
            if !is_index && (rows > 1 || there > 0) && blank_from(page, 36) { return Some(true); }
            let next = word(0x0c)?;
            if at == table.last_page || next == at || next == 0 { break; }
            at = next;
            left = left.checked_sub(1)?;
        }
    }
    Some(false)
}

/// Whether an analysis file is shorter than it says, or blank where its next section should begin.
fn analysis(bytes: &[u8]) -> bool {
    match rbl_anlz::parse(bytes) {
        Err(rbl_anlz::AnlzError::BadFileLength { declared, actual }) => actual < declared,
        Err(_) => blank_from(bytes, bytes.len().min(512)),
        Ok(_) => false,
    }
}
