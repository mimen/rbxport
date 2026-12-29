//! What an export asks macOS right before it begins.
//!
//! It wants to know which folder a stick's library goes in, and listed every
//! disk for that. macOS then works out how much room each could make, which
//! has taken up to ten seconds, on every sync, and a Cancel meanwhile was
//! heard once the answer was there. The stick alone is asked at once.

use std::path::Path;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::Duration;

use rbl_core::file_system::{self, FileSystem};
use rbl_devices::Device;
use rbl_export::ExportRoot;

/// The folder `stick` wants for its library when it has none yet: the hidden
/// one on HFS+, else none in particular. `None` as soon as `cancelled` says so.
pub fn library_root(stick: &Path, list: impl FnOnce() -> Vec<Device> + Send + 'static, cancelled: &dyn Fn() -> bool) -> Option<Option<ExportRoot>> {
    if cfg!(target_os = "macos") && is_surely_usual(&file_system::of(stick)) {
        return Some(None);
    }
    let disks = answer(list, cancelled)?;
    Some(disks.into_iter().find(|device| device.mount_point == stick).and_then(|device| ExportRoot::for_file_system(&device.file_system)))
}

/// Whether no list of disks could ask for the hidden folder. It has a disk's name for this from
/// the same place, `f_fstypename`, and only makes `FAT32` or the like of `msdos`.
fn is_surely_usual(file_system: &FileSystem) -> bool {
    match file_system {
        FileSystem::Fat => true,
        FileSystem::Other(name) => ExportRoot::for_file_system(name).is_none(),
        FileSystem::Unknown => false,
    }
}

/// What `ask` says, or `None` as soon as `cancelled` does. `ask` then ends on
/// its own time, so it must only read.
fn answer<T: Send + 'static>(ask: impl FnOnce() -> T + Send + 'static, cancelled: &dyn Fn() -> bool) -> Option<T> {
    let (say, said) = channel();
    let asking = std::thread::spawn(move || {
        let _ = say.send(ask());
    });
    loop {
        if cancelled() {
            return None;
        }
        match said.recv_timeout(Duration::from_millis(50)) {
            Ok(answer) => return Some(answer),
            Err(RecvTimeoutError::Timeout) => {}
            // It ended without an answer, so it panicked, as it would have here.
            Err(RecvTimeoutError::Disconnected) => match asking.join() {
                Ok(()) => return None,
                Err(panic) => std::panic::resume_unwind(panic),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;

    fn disk(at: &Path, file_system: &str) -> Vec<Device> {
        vec![Device { name: "A".into(), mount_point: at.into(), total_bytes: 1, free_bytes: 1, file_system: file_system.into(), removable: true, volume_id: String::new() }]
    }

    #[test]
    fn only_hfs_needs_the_list_of_disks() {
        for name in ["msdos", "exfat", "apfs", "ntfs", "FAT32"] {
            assert!(is_surely_usual(&FileSystem::from_name(name)), "{name}");
            // Which is what the list would have led to.
            assert!(ExportRoot::for_file_system(name).is_none(), "{name}");
        }
        for name in ["hfs", "HFS+", "hfsplus", ""] {
            assert!(!is_surely_usual(&FileSystem::from_name(name)), "{name:?}");
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_folder_on_this_macs_disk_is_told_without_it() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(library_root(dir.path(), || panic!("it was asked"), &|| false), Some(None));
        // Nothing is there to be asked, as when a stick has just gone.
        let gone = Path::new("");
        assert_eq!(library_root(gone, || disk(Path::new(""), "hfs"), &|| false), Some(Some(ExportRoot::Hidden)));
        assert_eq!(library_root(gone, || disk(Path::new("/Volumes/B"), "hfs"), &|| false), Some(None));
        assert_eq!(library_root(gone, || disk(gone, "hfs"), &|| true), None);
    }

    #[test]
    fn an_answer_comes_through_and_cancel_does_not_wait_for_one() {
        assert_eq!(answer(|| 7, &|| false), Some(7));
        let cancel = Arc::new(AtomicBool::new(false));
        let press = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            press.store(true, Ordering::Relaxed);
        });
        let clock = Instant::now();
        assert_eq!(answer(|| std::thread::sleep(Duration::from_secs(5)), &|| cancel.load(Ordering::Relaxed)), None);
        assert!(clock.elapsed() < Duration::from_secs(1), "{:?}", clock.elapsed());
    }

    #[test]
    fn a_panic_is_not_swallowed() {
        let ended = std::panic::catch_unwind(|| answer(|| -> u8 { panic!("the disk went") }, &|| false));
        assert!(ended.is_err());
    }
}
