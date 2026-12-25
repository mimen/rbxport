//! Recovery at the start of a sync.

use std::path::Path;

use rbl_core::durable::{back_without, VolumeIdentity};

use crate::manifest::ManifestTrack;
use crate::snapshot::{Library, Snapshot, Track};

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

/// The record `old` of a song whose copy is on the stick under its new name already, with that name in it. `wanted` is
/// the name the song gets now; the copy of a converted one keeps its own in the same folder. `None` when it isn't there.
///
/// Recovery leaves the songs of both sets when rekordbox changed a library after the pull and may list either. The
/// record then has the old name, so upstream takes the file under the new one for somebody else's and gives the song a
/// number. That is another name than in rekordbox's library, which counts as a change made on the stick and refuses
/// this sync and every later one. A file is the song's copy when it is as long and as old as the record says, or reads
/// the same.
pub(crate) fn under_new_name(destination: &Path, old: Option<&ManifestTrack>, wanted: &str, taken: &dyn Fn(&str) -> bool, cancelled: &dyn Fn() -> bool) -> Option<ManifestTrack> {
    let old = old.filter(|old| !old.in_place && old.preserved != Some(true) && old.audio_hash != 0)?;
    let recorded = old.copy_stamp?;
    let same = |audio: &String| {
        let Ok(file) = crate::checked_under(destination, audio) else { return false };
        let Ok(Some(now)) = crate::copy_stamp(&file) else { return false };
        crate::same_copy(Some(recorded), Some(now)) || now.0 == recorded.0 && crate::file_hash_cancellable(&file, cancelled).is_ok_and(|hash| hash == old.audio_hash)
    };
    let beside = wanted.rsplit_once('/')?.0;
    let name = if old.conversion.is_empty() { wanted.to_owned() } else { format!("{beside}/{}", old.audio.rsplit_once('/')?.1) };
    let audio = Some(name).filter(|audio| crate::path_key(audio) != crate::path_key(&old.audio) && !taken(audio) && same(audio))?;
    Some(ManifestTrack { audio, ..old.clone() })
}

/// The stick's libraries `before` a sync, where a song that only names another file than `after` names the same one.
///
/// Recovery can leave a library that lists a song under its new name beside a record with the old one. When rekordbox
/// has written to that file since, it isn't ours ([`under_new_name`]), and the song gets a number. That is no change made
/// on the stick, which would refuse every sync from then on. The other file stays on the stick.
pub(crate) fn but_for_names<'a>(before: &'a Snapshot, after: &Snapshot) -> std::borrow::Cow<'a, Snapshot> {
    let renamed = |now: &Option<Library>, next: &Option<Library>| -> Vec<(usize, Track)> {
        let (Some(now), Some(next)) = (now, next) else { return Vec::new() };
        let next: std::collections::BTreeMap<u32, &Track> = next.tracks.iter().map(|track| (track.id, track)).collect();
        now.tracks.iter().enumerate().filter_map(|(at, now)| {
            let next = *next.get(&now.id)?;
            (now != next && Track { path: next.path.clone(), analysis: next.analysis.clone(), ..now.clone() } == *next).then(|| (at, next.clone()))
        }).collect()
    };
    let (legacy, one) = (renamed(&before.legacy, &after.legacy), renamed(&before.one, &after.one));
    if legacy.is_empty() && one.is_empty() { return std::borrow::Cow::Borrowed(before); }
    let mut before = before.clone();
    for (library, renamed) in [(&mut before.legacy, legacy), (&mut before.one, one)] {
        for (at, track) in renamed { if let Some(library) = library { library.tracks[at] = track; } }
    }
    std::borrow::Cow::Owned(before)
}
