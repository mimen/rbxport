//! Throwaway: flushes to measure on journaled HFS+, and a copy of the image after each change.
#![allow(missing_docs, unsafe_code, clippy::all, clippy::pedantic)]
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

pub static CHANGES: AtomicU64 = AtomicU64::new(0);
pub static FLUSHES: AtomicU64 = AtomicU64::new(0);
pub static MICROS: AtomicU64 = AtomicU64::new(0);

/// Changes, flushes and what the flushes took since the last call.
pub fn take() -> (u64, u64, u64) {
    (CHANGES.swap(0, SeqCst), FLUSHES.swap(0, SeqCst), MICROS.swap(0, SeqCst))
}

fn home(root: &Path) {
    let since = std::time::Instant::now();
    if std::env::var("RBX_TRY_HOW").as_deref() == Ok("volume") {
        #[cfg(target_os = "macos")]
        {
            extern "C" { fn sync_volume_np(path: *const std::ffi::c_char, flags: std::ffi::c_int) -> std::ffi::c_int; }
            let path = std::ffi::CString::new(root.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { sync_volume_np(path.as_ptr(), 2) }, 0);
        }
    } else {
        crate::durable::sync_dir(root).unwrap();
    }
    FLUSHES.fetch_add(1, SeqCst);
    MICROS.fetch_add(since.elapsed().as_micros() as u64, SeqCst);
}

/// After one change of the switch-over: a flush after every `RBX_TRY_EVERY`, then a copy of `RBX_TRY_IMAGE` into `RBX_TRY_TO`.
pub fn changed(root: &Path) {
    let n = CHANGES.fetch_add(1, SeqCst) + 1;
    if let Some(every) = std::env::var("RBX_TRY_EVERY").ok().and_then(|v| v.parse::<u64>().ok()) {
        if every > 0 && n % every == 0 { home(root); }
    }
    if let (Ok(image), Ok(to)) = (std::env::var("RBX_TRY_IMAGE"), std::env::var("RBX_TRY_TO")) {
        std::fs::copy(image, Path::new(&to).join(format!("change{n:05}.dmg"))).unwrap();
    }
}
