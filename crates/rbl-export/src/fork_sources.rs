//! Sources whose files live on another Mac.
//!
//! A client exports the host's songs from local copies. This registry says,
//! for a local path, which file on the host it stands for: its path there
//! and its revision there. The exporter then compares, records and names a
//! source exactly as it would on the host, so a stick reads the same
//! whichever Mac filled it, and a song it already holds needs no bytes.
//!
//! A registered file need not have arrived. Whatever is about to read a
//! source calls [`ready`], which fetches it. One that is not there yet is a
//! placeholder of the right size and time that nobody may open, so a read
//! that forgot to call fails instead of copying zeros.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, PoisonError, RwLock, RwLockReadGuard};

use rbl_audio::compatibility::AudioProperties;

use crate::incremental::FileRevision;
use crate::{Manifest, SourceTrack};

/// Brings a registered file here, or says why it cannot.
pub type Fetch = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;

#[derive(Clone)]
struct Source {
    name: PathBuf,
    /// `None` for a file the host does not have. A stick's record lists
    /// those too, so they need the host's name as much as the others.
    held: Option<(FileRevision, Fetch)>,
    /// What the host's own look at the song found, so telling a codec needs no bytes.
    probe: Option<AudioProperties>,
}

#[derive(Default)]
struct Registry {
    local: HashMap<PathBuf, Source>,
    /// The host's name for a file, to its local path.
    named: HashMap<String, PathBuf>,
}

static SOURCES: LazyLock<RwLock<Registry>> = LazyLock::new(Default::default);

fn sources() -> RwLockReadGuard<'static, Registry> {
    SOURCES.read().unwrap_or_else(PoisonError::into_inner)
}

/// Says that `local` stands for the file `name` on the host, at `revision`.
pub fn register(local: PathBuf, name: PathBuf, revision: FileRevision, probe: Option<AudioProperties>, fetch: Fetch) {
    let mut sources = SOURCES.write().unwrap_or_else(PoisonError::into_inner);
    sources.named.insert(name.to_string_lossy().into_owned(), local.clone());
    sources.local.insert(local, Source { name, held: Some((revision, fetch)), probe });
}

/// Says that `local` stands for `name`, which the host does not have.
pub fn missing(local: PathBuf, name: PathBuf) {
    let mut sources = SOURCES.write().unwrap_or_else(PoisonError::into_inner);
    sources.named.insert(name.to_string_lossy().into_owned(), local.clone());
    sources.local.insert(local, Source { name, held: None, probe: None });
}

/// Forgets every file. For when no export uses any: a later export of this
/// Mac's own library must not find the host's names.
pub fn clear() {
    *SOURCES.write().unwrap_or_else(PoisonError::into_inner) = Registry::default();
}

pub(crate) fn probe(local: &Path) -> Option<AudioProperties> {
    sources().local.get(local)?.probe.clone()
}

pub(crate) fn revision(local: &Path) -> Option<FileRevision> {
    sources().local.get(local)?.held.as_ref().map(|(revision, _)| revision.clone())
}

/// Call before reading a source. Free for a path that is not registered.
pub(crate) fn ready(local: &Path) -> std::io::Result<()> {
    let fetch = sources().local.get(local).and_then(|source| source.held.as_ref()).map(|(_, fetch)| Arc::clone(fetch));
    fetch.map_or(Ok(()), |fetch| fetch(local))
}

/// Fetches the songs that are another file on the host than the one the stick
/// was filled from. Matching a song with the stick's copy tries whether a
/// changed one opens. A placeholder does not, so the song was taken for lost
/// and the stick kept the old recording. The exporter reads each of these
/// anyway, to see whether its sound changed.
pub(crate) fn fetch_changed(tracks: &[SourceTrack], previous: Option<&Manifest>) -> std::io::Result<()> {
    let Some(inputs) = previous.and_then(|manifest| manifest.generation.as_ref()).map(|generation| &generation.inputs) else { return Ok(()) };
    for track in tracks {
        let source = track.source_path.as_path();
        let Some(now) = revision(source) else { continue };
        if inputs.get(&*source.to_string_lossy()).is_some_and(|then| then.as_ref() != Some(&now)) {
            ready(source)?;
        }
    }
    Ok(())
}

/// What the host calls this file, for anything recorded or hashed.
pub(crate) fn name(local: &Path) -> Cow<'_, Path> {
    sources().local.get(local).map_or(Cow::Borrowed(local), |source| Cow::Owned(source.name.clone()))
}

fn rename(path: &mut PathBuf) {
    if let Cow::Owned(name) = name(path) {
        *path = name;
    }
}

/// `tracks` as the host names them, for the request a stick is compared by.
pub(crate) fn named(tracks: &[SourceTrack]) -> Cow<'_, [SourceTrack]> {
    if sources().local.is_empty() {
        return Cow::Borrowed(tracks);
    }
    Cow::Owned(tracks.iter().cloned().map(|mut track| {
        rename(&mut track.source_path);
        for path in [&mut track.analysis_source, &mut track.artwork].into_iter().flatten() {
            rename(path);
        }
        track
    }).collect())
}

fn translate(manifest: &mut Manifest, map: impl Fn(&str) -> Option<String>) {
    for track in &mut manifest.tracks {
        if let Some(to) = map(&track.source) {
            track.source = to;
        }
    }
    let Some(generation) = &mut manifest.generation else { return };
    generation.inputs = std::mem::take(&mut generation.inputs).into_iter()
        .map(|(path, revision)| (map(&path).unwrap_or(path), revision)).collect();
    // The record vouches for itself with a digest over the names.
    if let Ok(structure) = crate::incremental::manifest_structure(manifest) {
        if let Some(generation) = &mut manifest.generation {
            generation.structure = structure;
        }
    }
}

/// The digest the record will vouch for itself with once [`published`] has named the host's files.
pub(crate) fn structure(manifest: &Manifest) -> Option<String> {
    match published(manifest) {
        Cow::Owned(named) => named.generation.map(|generation| generation.structure),
        Cow::Borrowed(_) => None,
    }
}

/// A record read from a stick, with this Mac's paths for the host's.
pub(crate) fn localize(manifest: &mut Manifest) {
    let named = sources().named.clone();
    if !named.is_empty() {
        translate(manifest, |name| named.get(name).map(|local| local.to_string_lossy().into_owned()));
    }
}

/// A record about to be written, with the host's paths for this Mac's.
pub(crate) fn published(manifest: &Manifest) -> Cow<'_, Manifest> {
    let names: HashMap<String, String> = sources().local.iter()
        .map(|(local, source)| (local.to_string_lossy().into_owned(), source.name.to_string_lossy().into_owned())).collect();
    if names.is_empty() {
        return Cow::Borrowed(manifest);
    }
    let mut manifest = manifest.clone();
    translate(&mut manifest, |local| names.get(local).cloned());
    Cow::Owned(manifest)
}
