//! Songs a sync could not bring because their file was not there: on a drive
//! that is not plugged in, or one that dropped out while the sync ran.
//!
//! The stick keeps its own copy of such a song, or goes without it. Upstream
//! recorded the library's files as they were when the sync began, as if the
//! stick had them all. A song whose drive dropped out for a moment then never
//! arrived, since every later sync found nothing to do. And one that had been
//! replaced and analysed again while its drive was away was taken for a song
//! with its old analysis, and got none.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rbl_audio::AudioError;

use crate::incremental::{analysis_paths, asset_paths, FileRevision, Generation};
use crate::manifest::ManifestTrack;
use crate::prepared_audio::{AudioPreparation, ReadyAudio};
use crate::{fork_sources, ExportError, ExportReport, ExportWarning, Manifest, Result, SourceTrack};

type Inputs = BTreeMap<String, Option<FileRevision>>;

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The analysis and cover files that only songs the stick keeps as it had them use.
fn waiting(tracks: &[SourceTrack], warnings: &[ExportWarning]) -> BTreeSet<String> {
    let kept: BTreeSet<u64> = warnings.iter().filter(|warning| matches!(&*warning.reason, "source-unavailable" | "update-failed")).map(|warning| warning.track_id).collect();
    if kept.is_empty() { return BTreeSet::new(); }
    let files = |keeps: bool| -> BTreeSet<String> {
        tracks.iter().filter(|track| kept.contains(&track.id) == keeps).flat_map(asset_paths).map(|path| text(&path)).collect()
    };
    &files(true) - &files(false)
}

/// The library's files as they are `now`, for a look at whether a sync has
/// anything to bring since `last`. The analysis and cover of a song that the
/// stick keeps wait for the song. A file that was not there for the last sync
/// is still not there while it does not open.
pub(crate) fn deliverable(now: &Inputs, tracks: &[SourceTrack], last: &Generation) -> Inputs {
    let mut inputs = now.clone();
    for path in waiting(tracks, &last.warnings) { inputs.remove(&path); }
    for (path, revision) in &mut inputs {
        if revision.is_some() && last.inputs.get(path) == Some(&None) && !opens(Path::new(path)) { *revision = None; }
    }
    inputs
}

fn opens(path: &Path) -> bool {
    fork_sources::revision(path).is_some() || std::fs::File::open(path).is_ok()
}

/// Whether a song was left out for what is in its file. That stays so until
/// the file changes; any other reason can be gone by the next sync.
fn is_broken(reason: &str) -> bool {
    [AudioError::Unsupported(String::new()), AudioError::NoTrack].iter().any(|error| reason.contains(&error.to_string()))
}

/// What the record says of the library's files, which were as `now` when the
/// sync began: a file that could not be read when its turn came was not there.
/// Of a song the stick keeps, its analysis and cover are still those from before.
pub(crate) fn delivered(now: &Inputs, tracks: &[SourceTrack], report: &ExportReport, recorded: &[ManifestTrack], previous: Option<&Manifest>) -> Inputs {
    let mut inputs = now.clone();
    let then = previous.and_then(|manifest| manifest.generation.as_ref()).map(|generation| &generation.inputs);
    for path in waiting(tracks, &report.warnings) {
        match then.and_then(|then| then.get(&path)) {
            Some(revision) => inputs.insert(path, revision.clone()),
            None => inputs.remove(&path),
        };
    }
    let recorded: BTreeMap<u64, &ManifestTrack> = recorded.iter().map(|song| (song.library_id, song)).collect();
    let mut warnings: BTreeMap<u64, Vec<&ExportWarning>> = BTreeMap::new();
    for warning in &report.warnings { warnings.entry(warning.track_id).or_default().push(warning); }
    let mut was_not_there = |path: &Path| if let Some(revision) = inputs.get_mut(&text(path)) { *revision = None; };
    for track in tracks {
        let Some(song) = recorded.get(&track.id) else {
            let mut reasons = report.failed.iter().filter_map(|line| line.strip_prefix(&*track.title)?.strip_prefix(": "));
            if report.skipped.contains(&track.title) || reasons.any(|reason| !is_broken(reason)) { was_not_there(&track.source_path); }
            continue;
        };
        let mut kept = false;
        for warning in warnings.get(&track.id).into_iter().flatten() {
            let detail = warning.detail.as_deref();
            match &*warning.reason {
                "source-unavailable" | "update-failed" => {
                    kept = true;
                    if !detail.is_some_and(is_broken) { was_not_there(&track.source_path); }
                }
                // With a detail that is not about the drive, a file is there and damaged.
                "analysis-kept" | "analysis-unavailable" if !detail.is_some_and(|detail| detail.starts_with("Invalid ")) => {
                    if let Some(base) = &track.analysis_source { was_not_there(&analysis_paths(base)[0].1); }
                }
                _ => {}
            }
        }
        if let Some(image) = track.artwork.as_ref().filter(|_| !kept && song.artwork.is_empty()) { was_not_there(image); }
    }
    inputs
}

/// Names a song whose cover was there when the sync began and is not now.
pub(crate) fn no_cover(report: &mut ExportReport, track: &SourceTrack, began: &Inputs) {
    if track.artwork.as_ref().is_some_and(|image| began.get(&text(image)).is_some_and(Option::is_some)) {
        report.skipped.push(format!("{} (cover)", track.title));
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the file was there when the sync began, and is not now")]
struct DroppedOut;

/// Stops a sync that has changed nothing yet when a song is gone that was
/// there a moment ago, and the stick has a copy of it. Upstream went on, and
/// took that copy off the stick.
pub(crate) fn none_dropped_out(tracks: &[SourceTrack], plan: &[Result<AudioPreparation<ReadyAudio>>]) -> Result<()> {
    let gone = tracks.iter().zip(plan).find(|(track, audio)| {
        matches!(audio, Ok(AudioPreparation::Missing)) && track.fallback.as_ref().is_some_and(|copy| copy.source_path.is_file())
    });
    gone.map_or(Ok(()), |(track, _)| Err(ExportError::unreadable_source(track, std::io::Error::new(std::io::ErrorKind::NotFound, DroppedOut))))
}

/// Runs a sync, and from the start again when [`none_dropped_out`] stopped it.
/// It then finds the song away, and keeps the stick's copy, or there again.
pub(crate) fn again(mut sync: impl FnMut() -> Result<ExportReport>) -> Result<ExportReport> {
    let mut more = 0..2;
    loop {
        match sync() {
            Err(error) if error.source_io().and_then(std::io::Error::get_ref).is_some_and(|cause| cause.is::<DroppedOut>()) && more.next().is_some() => {
                tracing::warn!(%error, "a song's drive dropped out; this sync starts again");
            }
            done => return done,
        }
    }
}
