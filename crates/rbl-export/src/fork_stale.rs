//! A stick on which a file is lost track of for a moment.
//!
//! A first sync to a small FAT32 stick on macOS 26 stopped in the check after
//! the switch with "Stale NFS file handle" (ESTALE), and the next one was
//! fine. The file was there; one call for it was not answered. Upstream takes
//! that for a stick that did not come out right and puts the old library
//! back, and says neither which file it was nor what it was doing.
//!
//! Only that check asks again. It writes nothing, so a second look can do no
//! harm. Every other step stops at the first such answer.

use std::io::{Error, ErrorKind};
use std::path::Path;
use std::time::Duration;

use crate::verification::{self, VerifyReport};
use crate::{ExportError, ExportProgress, Result};

fn is_stale(error: &ExportError) -> bool {
    matches!(error, ExportError::Io(error) if error.kind() == ErrorKind::StaleNetworkFileHandle)
}

/// Names the file in an error that says no more than that it was lost track of.
pub(crate) fn at(path: &Path) -> impl FnOnce(Error) -> Error + '_ {
    move |error| match error.kind() {
        ErrorKind::StaleNetworkFileHandle if error.raw_os_error().is_some() => Error::new(error.kind(), format!("{}: {error}", path.display())),
        _ => error,
    }
}

#[derive(Debug, thiserror::Error)]
#[error("RBXport lost track of a file while it {step}. {error}")]
struct Lost {
    step: &'static str,
    error: Error,
}

/// Says in such an error what the sync was doing, unless it says so already.
pub(crate) fn during(step: &'static str) -> impl FnOnce(ExportError) -> ExportError {
    move |error| match error {
        ExportError::Io(error) if error.kind() == ErrorKind::StaleNetworkFileHandle && !error.get_ref().is_some_and(|said| said.is::<Lost>()) => {
            ExportError::Io(Error::new(error.kind(), Lost { step, error }))
        }
        error => error,
    }
}

/// How many milliseconds to wait before looking again, for all looks of one check together.
pub(crate) type Waits = std::array::IntoIter<u64, 3>;

pub(crate) fn waits() -> Waits {
    [100, 400, 1000].into_iter()
}

/// Does `look`, which only reads, and does it again after a moment when the
/// stick lost track of a file meanwhile. Whatever else is wrong is wrong at once.
pub(crate) fn looking<T>(waits: &mut Waits, mut look: impl FnMut() -> Result<T>) -> Result<T> {
    loop {
        match look() {
            Err(error) if is_stale(&error) => {
                let Some(wait) = waits.next() else { return Err(during("checked the new library")(error)) };
                tracing::warn!(%error, wait, "the USB lost track of a file; looking again");
                std::thread::sleep(Duration::from_millis(wait));
            }
            done => return done,
        }
    }
}

/// [`verification::verify_databases`] of the library just published.
pub(crate) fn verify_databases(waits: &mut Waits, destination: &Path, root_name: &str) -> Result<VerifyReport> {
    let there = || -> Result<bool> {
        for library in ["export.pdb", "exportLibrary.db"] {
            let path = destination.join(root_name).join("rekordbox").join(library);
            if !path.try_exists().map_err(at(&path))? { return Ok(false); }
        }
        Ok(true)
    };
    looking(waits, || {
        let check = verification::verify_databases(destination)?;
        // It takes a library that it could not ask for for one that is missing.
        if check.parsed || !there()? { return Ok(check); }
        verification::verify_databases(destination)
    })
}

/// Runs a sync, and says of a file that the stick lost track of what the sync was doing then.
pub(crate) fn told<T>(progress: &mut dyn FnMut(&ExportProgress), sync: impl FnOnce(&mut dyn FnMut(&ExportProgress)) -> Result<T>) -> Result<T> {
    let mut stage = "";
    let done = sync(&mut |now| {
        stage = now.stage;
        progress(now);
    });
    done.map_err(during(match stage {
        "recovering" => "finished the last sync",
        "copying" | "converting" => "copied files",
        "database" => "wrote the libraries",
        "verifying" => "checked what it had prepared",
        "publishing" => "switched to the new library",
        "finalizing" => "cleared up after the switch",
        _ => "read what the USB holds",
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn lost() -> ExportError {
        // ESTALE
        let error = Error::from_raw_os_error(if cfg!(target_os = "macos") { 70 } else { 116 });
        ExportError::Io(at(Path::new("/stick/a"))(error))
    }

    #[test]
    #[cfg(unix)]
    fn only_a_file_that_was_lost_track_of_is_asked_for_again() {
        let mut looks = 0;
        assert_eq!(looking(&mut waits(), || { looks += 1; if looks < 3 { Err(lost()) } else { Ok(7) } }).unwrap(), 7);
        assert_eq!(looks, 3);

        let others: [fn() -> ExportError; 3] = [|| ExportError::Conflict("The two databases disagree".into()), || Error::from_raw_os_error(5).into(), || Error::from(ErrorKind::NotFound).into()];
        for other in others {
            let mut looks = 0;
            let said = looking(&mut waits(), || -> Result<()> { looks += 1; Err(other()) }).unwrap_err();
            assert_eq!((looks, said.to_string()), (1, other().to_string()), "wrong at once, and in its own words");
        }
    }

    /// Several looks share the waits, so a stick that is gone holds a sync up for a second and a half and no longer.
    #[test]
    #[cfg(unix)]
    fn one_that_stays_lost_is_named_once_with_the_step() {
        let (mut waits, mut looks) = (waits(), 0);
        assert_eq!(looking(&mut waits, || { looks += 1; if looks == 1 { Err(lost()) } else { Ok(()) } }).unwrap(), ());
        let said = looking(&mut waits, || -> Result<()> { looks += 1; Err(lost()) }).unwrap_err();
        assert_eq!(looks, 2 + 3);
        let said = during("cleared up after the switch")(said).to_string();
        assert!(said.starts_with("RBXport lost track of a file while it checked the new library. /stick/a: Stale NFS file handle"), "{said}");
        assert_eq!(said.matches("lost track").count(), 1, "{said}");
    }
}
