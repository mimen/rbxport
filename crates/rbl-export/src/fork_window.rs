//! Reading a song a few bytes at a time without asking the disk each time.
//!
//! The scan for an MP3's seek table reads four bytes per frame, and four per
//! byte until it finds the first one. On a stick each of those is a call to
//! its driver. Here a stretch of the file is read at once and answers them.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const STRETCH: usize = 256 * 1024;
/// How far back a stretch begins. The scan looks two frames ahead, at most 2,882 bytes, and returns.
const BACK: u64 = 4096;

struct Window<R> {
    file: R,
    at: u64,
    start: u64,
    bytes: Vec<u8>,
}

impl<R: Read + Seek> Window<R> {
    fn new(file: R) -> Self {
        Self { file, at: 0, start: 0, bytes: Vec::new() }
    }

    /// Holds the stretch that begins at `start`, in as few reads as the disk gives it in.
    fn fill(&mut self, start: u64) -> std::io::Result<()> {
        self.bytes.clear();
        self.start = start;
        self.file.seek(SeekFrom::Start(start))?;
        let (mut bytes, mut held) = (vec![0; STRETCH], 0);
        while held < STRETCH {
            match self.file.read(&mut bytes[held..]) {
                Ok(0) => break,
                Ok(more) => held += more,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        bytes.truncate(held);
        self.bytes = bytes;
        Ok(())
    }

    /// What is held from `at` on.
    fn held(&self) -> &[u8] {
        let from = self.at.checked_sub(self.start).and_then(|from| usize::try_from(from).ok());
        from.and_then(|from| self.bytes.get(from..)).unwrap_or_default()
    }
}

impl<R: Read + Seek> Read for Window<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.held().is_empty() && !out.is_empty() {
            self.fill(self.at.saturating_sub(BACK))?;
        }
        let read = self.held().read(out)?;
        self.at += read as u64;
        Ok(read)
    }
}

impl<R: Read + Seek> Seek for Window<R> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.at = match to {
            SeekFrom::Start(at) => at,
            SeekFrom::Current(by) => self.at.checked_add_signed(by).ok_or(std::io::ErrorKind::InvalidInput)?,
            end @ SeekFrom::End(_) => self.file.seek(end)?,
        };
        Ok(self.at)
    }
}

/// [`rbl_anlz::pvbr::from_path`], read in stretches.
pub(crate) fn seek_table(song: &Path) -> Option<rbl_anlz::Section> {
    if !song.extension().is_some_and(|kind| kind.eq_ignore_ascii_case("mp3")) {
        return None;
    }
    rbl_anlz::pvbr::from_reader(&mut Window::new(std::fs::File::open(song).ok()?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Cursor;

    /// Counts the reads that reach the disk.
    struct Counted<'a>(Cursor<Vec<u8>>, &'a Cell<usize>);
    impl Read for Counted<'_> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            self.1.set(self.1.get() + 1);
            self.0.read(out)
        }
    }
    impl Seek for Counted<'_> {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> { self.0.seek(to) }
    }

    /// `frames` of MPEG 1 Layer III at 44.1 kHz whose bitrate goes up and down, after `lead` bytes of something else.
    fn song(lead: usize, frames: usize) -> Vec<u8> {
        let mut bytes = vec![0x55; lead];
        for frame in 0..frames {
            let (code, kbps) = [(9_u8, 128_usize), (11, 192), (14, 320)][frame % 3];
            let start = bytes.len();
            bytes.resize(start + 144 * kbps * 1000 / 44_100, 0);
            bytes[start..start + 4].copy_from_slice(&[0xff, 0xfb, code << 4, 0]);
        }
        bytes
    }

    #[test]
    fn a_seek_table_is_the_same_in_far_fewer_reads() {
        // The first frame before, on and after the end of a stretch, and a song without any.
        for (lead, frames) in [(0, 2_000), (STRETCH - 5_000, 500), (STRETCH - 2_000, 500), (STRETCH, 500), (STRETCH + 77, 500), (40_000, 0), (10, 2)] {
            let bytes = song(lead, frames);
            let (plain, window) = (Cell::new(0), Cell::new(0));
            let want = rbl_anlz::pvbr::from_reader(&mut Counted(Cursor::new(bytes.clone()), &plain));
            let got = rbl_anlz::pvbr::from_reader(&mut Window::new(Counted(Cursor::new(bytes.clone()), &window)));
            assert_eq!(want.is_some(), frames >= 500, "{lead}, {frames}");
            assert_eq!(got.map(|table| table.payload), want.map(|table| table.payload), "{lead}, {frames}");
            // Two for each stretch, the tail's and the start's among them, and two for each of the last places the scan
            // tries, whose four bytes would end after the song does.
            assert!(window.get() <= 2 * (bytes.len() / STRETCH + 3 + 3), "{} reads for {} bytes, {} without", window.get(), bytes.len(), plain.get());
        }
    }

    #[test]
    fn only_an_mp3_has_one() {
        let folder = tempfile::tempdir().unwrap();
        let bytes = song(0, 600);
        for (name, has) in [("a.mp3", true), ("a.MP3", true), ("a.wav", false), ("a", false)] {
            std::fs::write(folder.path().join(name), &bytes).unwrap();
            assert_eq!(seek_table(&folder.path().join(name)).is_some(), has, "{name}");
        }
        assert!(seek_table(&folder.path().join("none.mp3")).is_none());
    }
}
