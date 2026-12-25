//! The cues of a song whose analysis files are gone, locked or damaged, or
//! that was never analysed.
//!
//! On a stick a song's cue points are in its analysis files and nowhere else.
//! Upstream put the library's cues only into the files it could read, so a
//! song could reach the stick without them: every cue without the `DAT`, hot
//! cues D and up without the `EXT`. The report named the song and not its
//! cues, or for an `EXT` that was gone not even the song. And a stick lost
//! its waveforms when an `EXT` was gone, or damaged and a cue had changed.

use std::path::Path;

use crate::incremental::{analysis_paths, SourceAnalysis};
use crate::manifest::ManifestTrack;
use crate::{fork_sources, ExportWarning, Result, SourceTrack};

type Files = Vec<(String, Vec<u8>)>;

/// Whether a file on the stick holds nothing but what [`complete`] put in.
fn is_bare(bytes: &[u8]) -> bool {
    rbl_anlz::parse(bytes).is_ok_and(|file| file.sections.iter().all(|section| match &section.tag.0 {
        b"PPTH" | b"PVBR" => true,
        b"PQTZ" => section.as_beat_grid().is_none_or(|beats| beats.is_empty()),
        _ => section.is_cue_list(),
    }))
}

/// Whether two files are the same but for their cues, which are the library's to change.
pub(crate) fn same_but_cues(one: &[u8], other: &[u8]) -> bool {
    let rest = |bytes: &[u8]| Some(rbl_anlz::parse(bytes).ok()?.sections.into_iter().filter(|section| !section.is_cue_list()).collect::<Vec<_>>());
    one == other || rest(one).is_some_and(|rest_of_one| rest(other) == Some(rest_of_one))
}

/// Takes a file for damaged that is gone from the library while the stick has it.
pub(crate) fn also_gone(read: Result<SourceAnalysis>, song: Option<&ManifestTrack>, destination: &Path) -> Result<SourceAnalysis> {
    let mut analysis = read?;
    let Some(song) = song.filter(|song| !song.anlz_dir.is_empty() && !analysis.files.is_empty()) else { return Ok(analysis) };
    for extension in ["EXT", "2EX"] {
        let known = analysis.files.iter().any(|(read, _)| read == extension) || analysis.malformed_companions.iter().any(|(bad, _)| *bad == extension);
        if known || !song.analysis_extensions.iter().any(|had| had == extension) { continue; }
        let on_stick = destination.join(song.anlz_dir.trim_start_matches('/')).join(format!("ANLZ0000.{extension}"));
        if std::fs::read(on_stick).is_ok_and(|bytes| !is_bare(&bytes)) {
            analysis.malformed_companions.push((extension, format!("Invalid {extension} analysis: the file is gone")));
        }
    }
    Ok(analysis)
}

/// The files that can be read when one of them cannot, and what is wrong
/// with the others. Without its `DAT` a song has no analysis.
fn readable(track: &SourceTrack) -> Option<(Files, String)> {
    let (mut files, mut wrong) = (Files::new(), Vec::new());
    for (extension, path) in analysis_paths(track.analysis_source.as_ref()?) {
        match fork_sources::ready(&path).and_then(|()| std::fs::read(&path)) {
            Ok(bytes) => match rbl_anlz::parse(&bytes) {
                Ok(_) => files.push((extension.to_owned(), bytes)),
                Err(error) => wrong.push(format!("Invalid {extension} analysis: {error}")),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => wrong.push(format!("{}{error}", unread(extension))),
        }
    }
    (!wrong.is_empty() && files.iter().any(|(extension, _)| extension == "DAT")).then(|| (files, wrong.join("; ")))
}

fn unread(extension: &str) -> String {
    format!("{extension} analysis: ")
}

/// Whether a sync that warned so found this file not there, or could not open it. A damaged one was read.
pub(crate) fn was_not_there(warning: &ExportWarning, extension: &str) -> bool {
    let detail = warning.detail.as_deref().unwrap_or_default();
    let named = |extension| detail.split("; ").any(|part| part.starts_with(&unread(extension)));
    if named("EXT") || named("2EX") { return named(extension); }
    extension == "DAT" && warning.reason != "analysis-partial" && !detail.starts_with("Invalid ")
}

/// Gives a song the files its cues need, with nothing else in them, and says
/// what it goes without. `warning` is the report's last, maybe another song's.
pub(crate) fn complete(track: &mut SourceTrack, warning: Option<&mut ExportWarning>) {
    // A song that was never analysed has cues too. One with analysis of its own in hand needs nothing.
    if track.analysis_source.is_none() && !track.analysis.is_empty() || track.device.as_ref().is_some_and(|device| device.preserve) { return; }
    let has_cues = track.cues.as_ref().is_some_and(|cues| !cues.is_empty());
    let mut warning = warning.filter(|warning| warning.track_id == track.id && matches!(&*warning.reason, "analysis-kept" | "analysis-unavailable" | "analysis-partial"));
    if let Some(warning) = warning.as_deref_mut().filter(|warning| warning.reason != "analysis-partial") {
        // Of what the stick kept, a file of ours is no analysis.
        if has_cues { track.analysis.retain(|(_, bytes)| !is_bare(bytes)); }
        if let Some((files, wrong)) = readable(track) {
            warning.detail = Some(wrong);
            if track.analysis.iter().all(|(kept, _)| files.iter().any(|(extension, _)| extension == kept)) {
                track.analysis = files;
                "analysis-partial".clone_into(&mut warning.reason);
            }
        } else if track.analysis.is_empty() {
            "analysis-unavailable".clone_into(&mut warning.reason);
        }
    }
    if !has_cues { return; }
    let mut bare = rbl_anlz::AnlzBuilder::new();
    let ext = bare.path("").finish();
    let dat = bare.vbr_table_zero().beat_grid(&[]).finish();
    let mut lacks = None;
    for (at, extension, bytes, what) in [(0, "DAT", dat, "beat grid and waveforms"), (1, "EXT", ext, "detailed waveforms")] {
        if track.analysis.iter().any(|(there, _)| there == extension) { continue; }
        track.analysis.insert(at, (extension.to_owned(), bytes));
        lacks = lacks.or(Some(what));
    }
    if let (Some(warning), Some(lacks)) = (warning, lacks) {
        let why = warning.detail.take().map_or_else(String::new, |why| format!("{why}; "));
        warning.detail = Some(format!("{why}its cues are on the USB, its {lacks} are not"));
    }
}
