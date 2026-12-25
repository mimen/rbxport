//! Closing a folder on a stick that is gone.
//!
//! `std` panics when it can't close a folder it has read, and on a stick that is just being pulled it can't. A walk
//! that has the folders above open as well then panics again while the first panic unwinds, and that ends the app.
//! `std::fs::remove_dir_all` does the same, and a `DirEntry` that is kept keeps its folder open too.
//!
//! `std` calls `closedir`, and a program may bring its own. This one closes the folder as macOS does, and says nothing
//! when only the disk is gone. That hides no loss: closing a folder writes nothing, its handle is free either way, and
//! what could not be read was an error of the read.
#![allow(unsafe_code, reason = "`std` has no setting for this, and a C function has a C interface")]

use std::ffi::{c_char, c_int, c_void};
use std::sync::OnceLock;

type Close = unsafe extern "C" fn(*mut c_void) -> c_int;

unsafe extern "C" {
    fn dlsym(from: *mut c_void, name: *const c_char) -> *mut c_void;
    fn __error() -> *mut c_int;
}

/// `EIO`, `ENXIO` and `ENODEV`.
const GONE: [c_int; 3] = [5, 6, 19];
const ENOSYS: c_int = 78;

/// macOS's own `closedir`.
fn system() -> Option<Close> {
    static SYSTEM: OnceLock<Option<Close>> = OnceLock::new();
    // `RTLD_NEXT`, which is what this program would have without the one below.
    let next = std::ptr::without_provenance_mut(usize::MAX);
    // SAFETY: the name ends in a zero, and what it finds has the type of `closedir`, or is null, which is `None`.
    *SYSTEM.get_or_init(|| unsafe { std::mem::transmute::<*mut c_void, Option<Close>>(dlsym(next, c"closedir".as_ptr())) })
}

#[no_mangle]
extern "C" fn closedir(folder: *mut c_void) -> c_int {
    let code = match system() {
        // SAFETY: the handle goes on as it came, and is not used again.
        Some(close) if unsafe { close(folder) } == 0 => 0,
        // SAFETY: always the place of this thread's `errno`.
        Some(_) => unsafe { *__error() },
        None => ENOSYS,
    };
    #[cfg(debug_assertions)]
    let code = FAILS.try_with(std::cell::Cell::get).ok().flatten().unwrap_or(code);
    if code == 0 || GONE.contains(&code) { return 0; }
    // SAFETY: as above.
    unsafe { *__error() = code };
    -1
}

#[cfg(debug_assertions)]
thread_local!(static FAILS: std::cell::Cell<Option<c_int>> = const { std::cell::Cell::new(None) });

/// For tests: each folder that `work` closes on this thread is closed, and then says that it failed with `code`.
/// A released build does not have this.
#[cfg(debug_assertions)]
pub fn failing<T>(code: i32, work: impl FnOnce() -> T) -> T {
    let before = FAILS.replace(Some(code));
    let done = work();
    FAILS.set(before);
    done
}
