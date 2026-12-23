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
pub fn register(local: PathBuf, name: PathBuf, revision: FileRevision, fetch: Fetch) {
    let mut sources = SOURCES.write().unwrap_or_else(PoisonError::into_inner);
    sources.named.insert(name.to_string_lossy().into_owned(), local.clone());
    sources.local.insert(local, Source { name, held: Some((revision, fetch)) });
}

/// Says that `local` stands for `name`, which the host does not have.
pub fn missing(local: PathBuf, name: PathBuf) {
    let mut sources = SOURCES.write().unwrap_or_else(PoisonError::into_inner);
    sources.named.insert(name.to_string_lossy().into_owned(), local.clone());
    sources.local.insert(local, Source { name, held: None });
}

pub(crate) fn revision(local: &Path) -> Option<FileRevision> {
    sources().local.get(local)?.held.as_ref().map(|(revision, _)| revision.clone())
}

/// Call before reading a source. Free for a path that is not registered.
pub(crate) fn ready(local: &Path) -> std::io::Result<()> {
    let fetch = sources().local.get(local).and_then(|source| source.held.as_ref()).map(|(_, fetch)| Arc::clone(fetch));
    fetch.map_or(Ok(()), |fetch| fetch(local))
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
