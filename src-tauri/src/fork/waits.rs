//! Questions to macOS that a Cancel does not wait for.
//!
//! Listing the disks asks macOS how much room each could make, and that has
//! taken up to five seconds. An export asks right before it begins, and a
//! Cancel meanwhile was heard once the answer was there.

use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::Duration;

/// What `ask` says, or `None` as soon as `cancelled` does. `ask` then ends on
/// its own time, so it must only read.
pub fn answer<T: Send + 'static>(ask: impl FnOnce() -> T + Send + 'static, cancelled: &dyn Fn() -> bool) -> Option<T> {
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
