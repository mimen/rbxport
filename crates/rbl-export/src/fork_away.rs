//! Songs whose file is away for a sync, on a drive that is not plugged in for one.
//!
//! The stick keeps its own copy of such a song, with the analysis and the
//! cover it has, whatever the library made for it since. Upstream recorded the
//! library's new files as if the stick had them. With the file back, a song
//! that had been replaced and analysed again was then taken for one that still
//! has its old analysis, and got none.

use std::collections::{BTreeMap, BTreeSet};

use crate::incremental::{asset_paths, FileRevision};
use crate::{ExportWarning, Manifest, SourceTrack};

type Inputs = BTreeMap<String, Option<FileRevision>>;

/// The files in `now` that a sync can bring to the stick. `warnings` are those
/// of the sync that kept the songs which are away. A song without a file that
/// it did not keep, one that is only streamed, does get its analysis.
pub(crate) fn deliverable(now: &Inputs, tracks: &[SourceTrack], warnings: &[ExportWarning]) -> Inputs {
    let kept: BTreeSet<u64> = warnings.iter().filter(|warning| warning.reason == "source-unavailable").map(|warning| warning.track_id).collect();
    let (away, here): (Vec<_>, Vec<_>) = tracks.iter().partition(|track| {
        kept.contains(&track.id) && now.get(&*track.source_path.to_string_lossy()) == Some(&None)
    });
    let mut inputs = now.clone();
    if !away.is_empty() {
        let files = |tracks: Vec<&SourceTrack>| -> BTreeSet<String> {
            tracks.into_iter().flat_map(asset_paths).map(|path| path.to_string_lossy().into_owned()).collect()
        };
        let here = files(here);
        files(away).iter().filter(|path| !here.contains(*path)).for_each(|path| { inputs.remove(path); });
    }
    inputs
}

/// What the record says of the library's files after a sync with `warnings`:
/// of a song that is away, still what the stick had them from before.
pub(crate) fn delivered(now: &Inputs, tracks: &[SourceTrack], warnings: &[ExportWarning], previous: Option<&Manifest>) -> Inputs {
    let mut inputs = deliverable(now, tracks, warnings);
    if let Some(then) = previous.and_then(|manifest| manifest.generation.as_ref()).map(|generation| &generation.inputs) {
        for path in now.keys() {
            if let Some(revision) = then.get(path).filter(|_| !inputs.contains_key(path)) {
                inputs.insert(path.clone(), revision.clone());
            }
        }
    }
    inputs
}
