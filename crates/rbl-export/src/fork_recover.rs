//! Recovery at the start of a sync.

use std::path::Path;

use rbl_core::durable::{back_without, VolumeIdentity};

/// As [`crate::recover_bound`], for a sync that is about to begin.
///
/// Recovery ends in an error when the previous library came back without a
/// file that a pull had taken off the stick, and asks for another sync. The
/// stick is sound again by then, and this is that other sync: it writes the
/// file if it needs it, and checks the finished stick as every sync does.
/// So it goes on, and any other error still stops it.
///
/// # Errors
/// As [`crate::recover_bound`], but for that one.
pub fn before_sync(destination: &Path, bound: Option<&VolumeIdentity>) -> std::io::Result<()> {
    match crate::recover_checked(destination, bound) {
        Err(error) if back_without(&error).is_some() && !crate::recovery_pending(destination) => {
            // Not a warning in the report: once the sync is done, nothing is missing.
            tracing::warn!(device = %destination.display(), %error, "an interrupted sync was taken back; this one goes on");
            Ok(())
        }
        other => other,
    }
}
