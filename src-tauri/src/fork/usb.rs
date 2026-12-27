//! A USB stick on a client, filled from the host's library.
//!
//! The stick is here and the library is there. The client sends the host
//! the few small files on the stick that upstream's selection builders read.
//! The host lays them out in a temporary directory, runs those builders with
//! it as the stick, and answers with the selection and the host files it
//! names. The client runs upstream's exporter against its own stick, and
//! `fetch.rs` brings it each file it turns out to need.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine as _;
use rbl_export::incremental::FileRevision;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Emitter as _, Manager as _, Runtime};
use tower::ServiceExt as _;
use tower_http::services::ServeFile;

use crate::commands::{
    reserve_export, set_export_failure, set_export_stage, write_export_registered, ExportReservation, ExportSelection,
};
use crate::device_settings::StickDefaultsDto;
use crate::dto::{DeviceSyncStateDto, ExportProgressDto, ExportReportDto, SyncDeviceReportDto, SyncProgressDto};
use crate::error::{AppError, AppResult, ErrorKind};
use crate::state::AppState;

use super::fetch::{self, Host, HostFile};
use super::server::{query_value, refuse, Ctx};

const ROOTS: [&str; 2] = ["PIONEER", ".PIONEER"];
/// Read whole: the manifest and rekordbox's sync record.
const RECORDS: [&str; 3] = ["rbxport/manifest.json", "rekordbox/playlists3.sync", "rekordbox/playlists3Plus.sync"];
/// Any of these makes its root the stick's export root (`export_root_name`).
const MARKERS: [&str; 3] = ["rekordbox/export.pdb", "rekordbox/exportLibrary.db", "DEVSETTING.DAT"];
/// What stands for a root's markers on the host. An empty `export.pdb` would
/// fail `device_sync_state`'s parse; an empty `DEVSETTING.DAT` is read by none
/// of the code the host runs.
const MARKER: &str = "DEVSETTING.DAT";

/// One stick file as sent to the host, its path relative to the stick root.
#[derive(Debug, Serialize, Deserialize)]
struct StickFile {
    path: String,
    base64: String,
}

/// Behind the name of a file that comes packed. A host from before this
/// refuses the name, so it can never take one for a stick's record.
const PACKED: &str = ".gz";

fn pack(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Write as _;
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    out.write_all(bytes)?;
    out.finish()
}

/// The content of a packed file or answer, up to what the server takes unpacked.
pub(super) fn unpacked(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let limit = super::server::STICK_FILES_LIMIT as u64;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes).take(limit + 1).read_to_end(&mut out)?;
    if out.len() as u64 > limit { Err(std::io::Error::other("too large")) } else { Ok(out) }
}

fn allowed_stick_file(path: &str) -> bool {
    ROOTS.iter().any(|root| {
        path.strip_prefix(root)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|rest| rest == MARKER || RECORDS.contains(&rest))
    })
}

/// Reads something of a stick that need not be there. What is there and cannot
/// be read is tried again, and is then an error. Taken for missing, it would
/// have the host choose as for an empty stick, and drop what this one holds.
fn on_stick<T>(path: &Path, read: impl Fn(&Path) -> std::io::Result<T>) -> AppResult<Option<T>> {
    let mut waits = [100, 400, 1000].into_iter();
    loop {
        match read(path) {
            Ok(found) => return Ok(Some(found)),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
            Err(e) => match waits.next() {
                Some(ms) => std::thread::sleep(Duration::from_millis(ms)),
                None => {
                    return Err(AppError::new(ErrorKind::Internal, "A file on the USB could not be read, so RBXport stopped there. Sync again. If this comes back, format the USB, which erases everything on it, and sync again.")
                        .with_detail(format!("({}: {e})", path.display())));
                }
            },
        }
    }
}

/// What the host needs from the stick at `stick`, packed if it says that it takes that.
fn snapshot(stick: &Path, packs: bool) -> AppResult<Vec<StickFile>> {
    let mut files = Vec::new();
    for root in ROOTS {
        for record in RECORDS {
            if let Some(bytes) = on_stick(&stick.join(root).join(record), |path| std::fs::read(path))? {
                let (name, bytes) = match packs.then(|| pack(&bytes)) {
                    Some(Ok(packed)) => (format!("{root}/{record}{PACKED}"), packed),
                    _ => (format!("{root}/{record}"), bytes),
                };
                files.push(StickFile { path: name, base64: base64::engine::general_purpose::STANDARD.encode(bytes) });
            }
        }
        for marker in MARKERS {
            if on_stick(&stick.join(root).join(marker), |path| std::fs::metadata(path))?.is_some() {
                files.push(StickFile { path: format!("{root}/{MARKER}"), base64: String::new() });
                break;
            }
        }
    }
    Ok(files)
}

/// The client's stick files laid out as a stick, for upstream's builders.
fn unpack(files: &[StickFile]) -> AppResult<tempfile::TempDir> {
    let dir = tempfile::tempdir().map_err(|e| AppError::internal(e.to_string()))?;
    for file in files {
        let (name, packed) = file.path.strip_suffix(PACKED).map_or((&*file.path, false), |name| (name, true));
        if !allowed_stick_file(name) {
            return Err(AppError::new(ErrorKind::Malformed, format!("{} is not a stick file the host reads.", file.path)));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&file.base64)
            .map_err(|e| AppError::new(ErrorKind::Malformed, e.to_string()))?;
        let bytes = if packed { unpacked(&bytes).map_err(|e| AppError::new(ErrorKind::Malformed, format!("{}: {e}", file.path)))? } else { bytes };
        let path = dir.path().join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| AppError::internal(e.to_string()))?;
        }
        std::fs::write(&path, bytes).map_err(|e| AppError::internal(e.to_string()))?;
    }
    Ok(dir)
}

/// `ExportSelection` over the wire: upstream's `SyncSource` has no serde and
/// `SourcePlaylist` only serializes.
#[derive(Serialize, Deserialize)]
struct Selection {
    tracks: Vec<rbl_export::SourceTrack>,
    playlists: Vec<Playlist>,
    my_tags: Vec<rbl_export::SourceMyTag>,
    db_id: u64,
    /// `(id, parent, attribute)` per node.
    tree: Vec<(u64, u64, u8)>,
    automatic: bool,
    cloud_db_id: u32,
    keep_unlisted: bool,
    invalid_playlist_timestamps: std::collections::BTreeSet<u64>,
    histories: Vec<u64>,
    color_names: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Playlist {
    device_id: u32,
    device_only: bool,
    id: u64,
    history_id: u64,
    name: String,
    parent_id: u64,
    folder: bool,
    track_indices: Vec<usize>,
    entries_changed_ms: Option<u64>,
}

impl From<ExportSelection> for Selection {
    fn from(s: ExportSelection) -> Self {
        Self {
            tracks: s.tracks,
            playlists: s
                .playlists
                .into_iter()
                .map(|p| Playlist {
                    device_id: p.device_id,
                    device_only: p.device_only,
                    id: p.id,
                    history_id: p.history_id,
                    name: p.name,
                    parent_id: p.parent_id,
                    folder: p.folder,
                    track_indices: p.track_indices,
                    entries_changed_ms: p.entries_changed_ms,
                })
                .collect(),
            my_tags: s.my_tags,
            db_id: s.sync.db_id,
            tree: s.sync.tree.into_iter().map(|n| (n.id, n.parent, n.attribute)).collect(),
            automatic: s.sync.automatic,
            cloud_db_id: s.sync.cloud_db_id,
            keep_unlisted: s.keep_unlisted,
            invalid_playlist_timestamps: s.invalid_playlist_timestamps,
            histories: s.histories,
            color_names: s.color_names,
        }
    }
}

impl From<Selection> for ExportSelection {
    fn from(s: Selection) -> Self {
        Self {
            tracks: s.tracks,
            playlists: s
                .playlists
                .into_iter()
                .map(|p| rbl_export::SourcePlaylist {
                    device_id: p.device_id,
                    device_only: p.device_only,
                    id: p.id,
                    history_id: p.history_id,
                    name: p.name,
                    parent_id: p.parent_id,
                    folder: p.folder,
                    track_indices: p.track_indices,
                    entries_changed_ms: p.entries_changed_ms,
                })
                .collect(),
            my_tags: s.my_tags,
            sync: rbl_export::SyncSource {
                db_id: s.db_id,
                tree: s.tree.into_iter().map(|(id, parent, attribute)| rbl_export::SyncNode { id, parent, attribute }).collect(),
                automatic: s.automatic,
                cloud_db_id: s.cloud_db_id,
            },
            keep_unlisted: s.keep_unlisted,
            invalid_playlist_timestamps: s.invalid_playlist_timestamps,
            histories: s.histories,
            color_names: s.color_names,
        }
    }
}

/// Which upstream builder the host runs.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Op {
    Sync { playlists: Vec<String>, automatic: bool },
    Playlist { playlist: String },
    Tracks { tracks: Vec<String> },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SelectionRequest {
    op: Op,
    delete_unlisted_music: bool,
    stick: Vec<StickFile>,
    /// Look into every song, for a client that may have to convert some.
    #[serde(default)]
    probe: bool,
    /// The library as it was when the stick's playlists were reviewed, if they were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    library_context: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    selection: Selection,
    files: Vec<HostFile>,
}

/// What the exporter opens for a track (`input_paths` in rbl-export's
/// incremental.rs).
fn input_paths(track: &rbl_export::SourceTrack) -> Vec<PathBuf> {
    let mut paths = vec![track.source_path.clone()];
    if let Some(base) = &track.analysis_source {
        paths.extend([base.clone(), base.with_extension("EXT"), base.with_extension("2EX")]);
    }
    if let Some(image) = &track.artwork {
        paths.extend([image.clone(), image.with_file_name("artwork_s.jpg"), image.with_file_name("artwork_m.jpg")]);
    }
    paths
}

pub(super) fn modified_ns(meta: &std::fs::Metadata) -> i64 {
    let time = filetime::FileTime::from_last_modification_time(meta);
    time.unix_seconds().saturating_mul(1_000_000_000).saturating_add(i64::from(time.nanoseconds()))
}

/// The host files a client may fetch, for as long as the host runs.
static SERVED: LazyLock<parking_lot::Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

pub(crate) fn serve(path: PathBuf) {
    SERVED.lock().insert(path);
}

/// `probe` looks into every song. An M4A is always looked into: only that
/// tells AAC from ALAC, which the exporter asks of each one.
fn host_files(tracks: &[rbl_export::SourceTrack], probe: bool) -> Vec<HostFile> {
    let songs: HashSet<&Path> = tracks.iter().map(|track| track.source_path.as_path())
        .filter(|path| probe || path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("m4a"))).collect();
    let mut seen = HashSet::new();
    let files: Vec<HostFile> = tracks
        .iter()
        .flat_map(input_paths)
        .filter(|path| seen.insert(path.clone()))
        .filter_map(|path| {
            let meta = std::fs::metadata(&path).ok().filter(std::fs::Metadata::is_file)?;
            let revision = rbl_export::incremental::revision_fresh(&path).ok().flatten();
            let probe = songs.contains(path.as_path()).then(|| crate::commands::EXPORT_CACHE.properties(&path).ok()).flatten();
            Some(HostFile { size: meta.len(), modified_ns: modified_ns(&meta), revision, probe, path })
        })
        .collect();
    for file in &files {
        serve(file.path.clone());
    }
    files
}

fn build(state: &AppState, request: &SelectionRequest) -> AppResult<Answer> {
    let library = crate::commands::bound_export_library(state, request.library_context.as_deref())?;
    let share = state.share_root();
    let stick = unpack(&request.stick)?;
    let stick = stick.path();
    let delete = request.delete_unlisted_music;
    let volume = rbl_core::durable::VolumeIdentity::capture(stick).map_err(|e| AppError::new(ErrorKind::NotFound, e.to_string()))?;
    let selection = match &request.op {
        Op::Sync { playlists, automatic } => {
            let chosen = ExportSelection::from_playlists(state, &library, &share, playlists, *automatic)?;
            chosen.for_stick_inspected(state, &library, &share, stick, delete, Some(&volume))?.into_owned()
        }
        Op::Playlist { playlist } => crate::commands::playlist_export_selection(state, &library, &share, stick, &volume, playlist, delete, true)?,
        Op::Tracks { tracks } => crate::commands::track_export_selection(state, &library, &share, stick, &volume, tracks)?,
    };
    let files = host_files(&selection.tracks, request.probe);
    Ok(Answer { selection: selection.into(), files })
}

fn answer<T: Serialize>(result: AppResult<T>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, Json(error)).into_response(),
    }
}

/// Host: `POST /usb/selection`.
pub async fn selection<R: Runtime>(State(ctx): State<Ctx<R>>, body: Bytes) -> Response {
    let request: SelectionRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, "badRequest", e.to_string()),
    };
    let state = Arc::clone(ctx.app.state::<Arc<AppState>>().inner());
    if let Err(error) = state.library() {
        // Worth asking again, which a client does.
        return (StatusCode::SERVICE_UNAVAILABLE, Json(error)).into_response();
    }
    answer(crate::commands::blocking("remote usb selection", move || build(&state, &request)).await)
}

#[derive(Deserialize)]
struct SyncStateRequest {
    stick: Vec<StickFile>,
}

/// Host: `POST /usb/sync-state`, upstream's `device_sync_state` on the stick files.
pub async fn sync_state<R: Runtime>(State(ctx): State<Ctx<R>>, body: Bytes) -> Response {
    let request: SyncStateRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, "badRequest", e.to_string()),
    };
    let stick = match unpack(&request.stick) {
        Ok(stick) => stick,
        Err(error) => return answer::<()>(Err(error)),
    };
    let path = stick.path().to_string_lossy().into_owned();
    let result = crate::commands::device_sync_state(ctx.app.state::<Arc<AppState>>(), path).await;
    drop(stick);
    answer(result)
}

/// What the bytes of `path` hash to. It is read in parts, so that a drive too
/// slow for the client's patience is not read on when the client has left.
async fn hash_of(path: PathBuf) -> std::io::Result<String> {
    use std::io::Read as _;
    const PART: u64 = 8 * 1024 * 1024;
    let (mut file, mut hash) = (None, blake3::Hasher::new());
    loop {
        let (path, opened) = (path.clone(), file.take());
        let (read, now, so_far) = tokio::task::spawn_blocking(move || {
            let mut part = opened.map_or_else(|| std::fs::File::open(path), Ok)?.take(PART);
            hash.update_reader(&mut part)?;
            std::io::Result::Ok((PART - part.limit(), part.into_inner(), hash))
        }).await.map_err(std::io::Error::other)??;
        if read < PART {
            return Ok(so_far.finalize().to_hex().to_string());
        }
        (file, hash) = (Some(now), so_far);
    }
}

/// Host: `GET /usb/file?path=&rev=`, only what a selection listed, and only
/// while it is still the file that was listed. `HEAD` with `&hash=1` says what
/// its bytes hash to, for a client whose own copy has nothing to vouch for it.
pub async fn file(request: Request) -> Response {
    let path = query_value(request.uri(), "path").map(PathBuf::from);
    let Some(path) = path.filter(|path| SERVED.lock().contains(path)) else {
        return refuse(StatusCode::NOT_FOUND, "notFound", "The host does not serve that file.");
    };
    let listed = query_value(request.uri(), "rev");
    // Asked once its bytes are read.
    let still_listed = |path: &Path| listed.as_ref().is_none_or(|listed| rbl_export::incremental::revision_fresh(path).ok().flatten().is_some_and(|now| fetch::tag(&now) == *listed));
    if let Some(listed) = &listed {
        let now = rbl_export::incremental::revision_fresh(&path).ok().flatten();
        if now.is_some_and(|now| fetch::tag(&now) != *listed) {
            return refuse(StatusCode::PRECONDITION_FAILED, "changed", "The file changed on the host.");
        }
    }
    // `ServeFile` answers 404 for a file it may not read, and a client takes a 404 for a song that is gone.
    if let Err(e) = tokio::fs::File::open(&path).await {
        return if e.kind() == std::io::ErrorKind::NotFound {
            refuse(StatusCode::NOT_FOUND, "notFound", "The file is no longer on the host.")
        } else {
            refuse(StatusCode::INTERNAL_SERVER_ERROR, "io", e.to_string())
        };
    }
    // Small files (ANLZ, artwork): read whole and re-verify revision after reading so
    // the client skips a separate HEAD round-trip per file on high-RTT links.
    let full_get = request.method() == axum::http::Method::GET
        && request.headers().get(axum::http::header::RANGE).is_none_or(|v| v.as_bytes() == b"bytes=0-");
    if full_get && std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= 256 * 1024) {
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return refuse(StatusCode::NOT_FOUND, "notFound", "The file is no longer on the host.");
            }
            Err(e) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, "io", e.to_string()),
        };
        if !still_listed(&path) {
            return refuse(StatusCode::PRECONDITION_FAILED, "changed", "The file changed on the host.");
        }
        return (StatusCode::OK, [("x-rbxport-rev-verified", "1")], bytes).into_response();
    }
    if request.method() == axum::http::Method::HEAD && query_value(request.uri(), "hash").is_some() {
        return match hash_of(path.clone()).await {
            Ok(hash) if still_listed(&path) => (StatusCode::OK, [(fetch::HASH, hash)]).into_response(),
            Ok(_) => refuse(StatusCode::PRECONDITION_FAILED, "changed", "The file changed on the host."),
            Err(e) => refuse(StatusCode::INTERNAL_SERVER_ERROR, "io", e.to_string()),
        };
    }
    match ServeFile::new(path).oneshot(request).await {
        Ok(response) => response.map(Body::new),
        Err(never) => match never {},
    }
}

#[derive(Deserialize)]
struct HostAddress {
    url: String,
    token: String,
}

fn host_at(address: &HostAddress, version: String) -> AppResult<Host> {
    let url = tauri::Url::parse(&address.url).map_err(|e| AppError::new(ErrorKind::Malformed, e.to_string()))?;
    let name = url.host_str().unwrap_or_default().to_owned();
    if url.scheme() != "http" || !super::forward::tailnet_name(&name) {
        return Err(AppError::new(ErrorKind::Malformed, format!("{} is not a Tailscale address.", address.url)));
    }
    let base = format!("http://{name}:{}", url.port().unwrap_or(80));
    Ok(Host { base, name, token: address.token.clone(), version, waits: fetch::Waits::default() })
}

/// Where a host file is kept on this machine: its host path under `cache`,
/// so the analysis and artwork siblings the exporter derives still line up.
/// Only plain components are kept, so no host path reaches outside `cache`.
fn cache_path(cache: &Path, host_path: &Path) -> PathBuf {
    if host_path.as_os_str().is_empty() {
        return PathBuf::new();
    }
    host_path.components().fold(cache.to_path_buf(), |path, part| match part {
        Component::Normal(part) => path.join(part),
        _ => path,
    })
}

/// Where each file of one selection is kept here. The host's disk may tell
/// `One.mp3` from `one.mp3`, and this Mac's may not. Two such songs are kept
/// apart from each other.
struct Places<'a> {
    cache: &'a Path,
    apart: HashSet<PathBuf>,
}

impl<'a> Places<'a> {
    fn new(cache: &'a Path, files: &[HostFile]) -> Self {
        let mut apart = HashSet::new();
        let mut first: HashMap<String, &HostFile> = HashMap::new();
        for file in files {
            let other = *first.entry(fetch::fold(&file.path)).or_insert(file);
            // One file under two spellings has one revision.
            if fetch::tag(&other.revision()) != fetch::tag(&file.revision()) {
                apart.extend([Self::group(&other.path), Self::group(&file.path)]);
            }
        }
        Self { cache, apart }
    }

    /// What the exporter finds beside a file stays beside it: an analysis file's `.EXT` and `.2EX`, a cover's sizes.
    fn group(host_path: &Path) -> PathBuf {
        let cover = host_path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("artwork"));
        if cover { host_path.with_file_name("") } else { host_path.with_extension("") }
    }

    fn of(&self, host_path: &Path) -> PathBuf {
        let group = Self::group(host_path);
        match host_path.file_name().filter(|_| self.apart.contains(&group)) {
            Some(name) => self.cache.join(".apart").join(&blake3::hash(group.as_os_str().as_encoded_bytes()).to_hex().as_str()[..16]).join(name),
            None => cache_path(self.cache, host_path),
        }
    }
}

/// Points a track at this Mac's copies.
fn localize(track: &mut rbl_export::SourceTrack, places: &Places<'_>) {
    track.source_path = places.of(&track.source_path);
    track.analysis_source = track.analysis_source.as_deref().map(|p| places.of(p));
    track.artwork = track.artwork.as_deref().map(|p| places.of(p));
}

/// The local files worth fetching before the exporter asks, in its order:
/// all of a track the stick does not hold as it is now. Of one it does hold,
/// the exporter asks for what it finds it needs.
fn ahead(stick: &Path, tracks: &[rbl_export::SourceTrack], revisions: &HashMap<PathBuf, FileRevision>) -> Vec<PathBuf> {
    let record = rbl_export::Manifest::load(stick);
    if record.is_none() && rbl_export::export_root(stick).join("rekordbox/export.pdb").exists() {
        // rekordbox filled it. Which of its songs can stay, the exporter finds out.
        return Vec::new();
    }
    let held: HashMap<u64, &rbl_export::ManifestTrack> = record.iter().flat_map(|m| &m.tracks).filter(|t| t.library_id != 0).map(|t| (t.library_id, t)).collect();
    let inputs = record.as_ref().and_then(|m| m.generation.as_ref()).map(|g| &g.inputs);
    let holds = |track: &rbl_export::SourceTrack| {
        let Some(old) = held.get(&track.id) else { return false };
        let source = track.source_path.to_string_lossy();
        inputs.and_then(|inputs| inputs.get(&*source)).is_some_and(|then| then.as_ref() == revisions.get(&track.source_path))
            && old.copy_stamp.is_some_and(|(size, _)| std::fs::metadata(stick.join(old.audio.trim_start_matches('/'))).is_ok_and(|meta| meta.len() == size))
    };
    let mut seen = HashSet::new();
    tracks.iter().filter(|track| !holds(track)).flat_map(input_paths)
        .filter(|path| revisions.contains_key(path) && seen.insert(path.clone())).collect()
}

/// The songs the stick holds as they were before they changed on the host.
/// The exporter asks for these before any other (`fetch_changed` in
/// rbl-export's fork_sources.rs), so they come first.
fn replaced(stick: &Path, tracks: &[rbl_export::SourceTrack], revisions: &HashMap<PathBuf, FileRevision>) -> Vec<PathBuf> {
    let record = rbl_export::Manifest::load(stick);
    let Some(then) = record.as_ref().and_then(|m| m.generation.as_ref()).map(|g| &g.inputs) else { return Vec::new() };
    tracks.iter().map(|track| &track.source_path)
        .filter(|path| revisions.get(*path).is_some_and(|now| then.get(&*path.to_string_lossy()).is_some_and(|then| then.as_ref() != Some(now))))
        .cloned().collect()
}

/// The host's files that it has and could not read the last time. The stick's
/// record lists the revision they had, so the exporter would find nothing to
/// do, for good. It is told that they have changed since.
fn unread(stick: &Path, tracks: &[rbl_export::SourceTrack], files: &[HostFile], places: &Places<'_>) -> HashSet<PathBuf> {
    let Some(record) = rbl_export::Manifest::load(stick) else { return HashSet::new() };
    let Some(generation) = &record.generation else { return HashSet::new() };
    // What cannot be read here is a placeholder, which nobody may open.
    let warned = |song: bool| -> HashSet<u64> {
        generation.warnings.iter().filter(|w| if song { w.reason == "source-unavailable" } else { w.detail.as_deref().is_some_and(|d| d.contains("Permission denied")) })
            .map(|w| w.track_id).collect()
    };
    let (songs, analyses) = (warned(true), warned(false));
    let held: HashSet<u64> = record.tracks.iter().map(|track| track.library_id).collect();
    let wanted: HashSet<&Path> = tracks.iter().flat_map(|track| [
        (songs.contains(&track.id) || !held.contains(&track.id)).then_some(track.source_path.as_path()),
        track.analysis_source.as_deref().filter(|_| analyses.contains(&track.id)),
    ]).flatten().collect();
    // The record names the host's files, or this Mac's while another stick is being filled.
    let then = |file: &HostFile| [file.path.clone(), places.of(&file.path)].iter().find_map(|path| generation.inputs.get(&*path.to_string_lossy()));
    files.iter().filter(|file| wanted.contains(&*file.path) && then(file).is_some_and(|then| then.as_ref() == Some(&file.revision())))
        .map(|file| file.path.clone()).collect()
}

/// A song the exporter kept as it was on the stick, though the host has a
/// newer one and never said that it cannot read it. `fetch_changed` in rbl-export leaves none.
/// Should one slip by, the sync has failed, whatever else was written.
fn kept_old<'a>(warnings: &'a [rbl_export::ExportWarning], tracks: &[rbl_export::SourceTrack], has: impl Fn(&Path) -> bool) -> Option<&'a str> {
    warnings.iter().filter(|w| w.reason == "source-unavailable")
        .find(|w| tracks.iter().any(|track| track.id == w.track_id && has(&track.source_path)))
        .map(|w| w.title.as_str())
}

/// What the person looked at before asking for this. Nothing else is written.
#[derive(Default)]
struct Reviewed {
    volume_id: Option<String>,
    catalog_revision: Option<String>,
}

/// `reserve_export` for the very stick, and the playlists on it, that were looked at.
fn reserve_reviewed<R: Runtime>(app: &AppHandle<R>, stick: &Path, reviewed: Reviewed) -> AppResult<ExportReservation<R>> {
    let mut reservation = reserve_export(app, stick, None)?;
    if reviewed.volume_id.is_some_and(|id| id != rbl_devices::volume_id(stick)) {
        return Err(AppError::new(ErrorKind::NotFound, "The selected USB device changed. Select it again."));
    }
    reservation.catalog_revision = reviewed.catalog_revision;
    reservation.check_catalog(stick)?;
    Ok(reservation)
}

/// How often one file may change under a sync, which starts over each time.
const CHANGES: usize = 3;
/// How many files may, one after another: someone is working on the library.
const CHANGED: usize = 30;

/// One sync, export or track export to `stick`: the host builds the
/// selection, and upstream's exporter writes it here, fetching as it goes.
fn write_from_host<R: Runtime>(
    app: &AppHandle<R>,
    host: &Host,
    stick: &Path,
    op: &Op,
    delete_unlisted_music: bool,
    reservation: &ExportReservation<R>,
    library_context: Option<&str>,
    converts: bool,
    write: impl Fn(&ExportSelection) -> AppResult<ExportReportDto>,
) -> AppResult<ExportReportDto> {
    // What was reviewed is not there any more once a first try has written.
    let may = || reservation.catalog_revision.is_none() && !reservation.cancel.load(Ordering::Relaxed);
    starting_again(may, || write_in_tries(app, host, stick, op, delete_unlisted_music, reservation, library_context, converts, &write))
        .map_err(|error| pulled(stick, reservation.volume.as_ref(), error))
}

/// How many milliseconds to wait before a sync starts again, one for each time.
const AGAIN: [u64; 2] = [300, 1500];

/// Does a sync, and all of it again when the stick lost track of a file meanwhile (rbl-export's `fork_stale.rs`).
///
/// macOS 26 runs FAT32 and exFAT outside its kernel, and under load one call for a file that is there may not be
/// answered. The next press of Sync has always finished what such a sync left, so this presses it. `may` says whether
/// that is still wanted.
fn starting_again<T>(may: impl Fn() -> bool, mut sync: impl FnMut() -> AppResult<T>) -> AppResult<T> {
    for wait in AGAIN {
        match sync() {
            Err(error) if error.full_message().contains("Stale NFS file handle (os error 70)") && may() => {
                tracing::warn!(detail = %error.full_message(), wait, "the USB lost track of a file; the sync starts again");
                std::thread::sleep(Duration::from_millis(wait));
            }
            done => return done,
        }
    }
    sync()
}

#[allow(clippy::too_many_arguments)]
fn write_in_tries<R: Runtime>(
    app: &AppHandle<R>,
    host: &Host,
    stick: &Path,
    op: &Op,
    delete_unlisted_music: bool,
    reservation: &ExportReservation<R>,
    library_context: Option<&str>,
    converts: bool,
    write: impl Fn(&ExportSelection) -> AppResult<ExportReportDto>,
) -> AppResult<ExportReportDto> {
    // The exporter's own begins later, and a Mac that sleeps while songs are still coming stops the sync.
    let _awake = rbl_devices::awake::KeepAwake::new(&format!("RBXport is filling {}", stick.display()));
    let cache = fetch::cache().join(&host.name);
    let mut changed: HashMap<PathBuf, usize> = HashMap::new();
    let packs = host.takes_packed(&reservation.cancel).map_err(fetch::Stop::into_error)?;
    let result = loop {
        reservation.check(stick)?;
        // Playlists that were reviewed are written over as they are, as upstream does.
        if reservation.catalog_revision.is_none() {
            rbl_export::before_sync(stick, None).map_err(|e| AppError::internal(e.to_string()))?;
        }
        let request = SelectionRequest { op: op.clone(), delete_unlisted_music, stick: snapshot(stick, packs)?, probe: converts, library_context: library_context.map(str::to_owned) };
        // One that was pulled meanwhile looked empty.
        reservation.check(stick)?;
        let answer: Answer = host.post("/usb/selection", &request, &reservation.cancel).map_err(fetch::Stop::into_error)?;
        let places = Places::new(&cache, &answer.files);
        let mut selection = answer.selection;
        let unread = unread(stick, &selection.tracks, &answer.files, &places);
        let revision = |file: &HostFile| {
            let mut revision = file.revision();
            if unread.contains(&file.path) {
                revision.changed = Some(revision.changed.unwrap_or(0) + 1);
            }
            revision
        };
        let revisions: HashMap<PathBuf, FileRevision> = answer.files.iter().map(|f| (places.of(&f.path), revision(f))).collect();
        let named: HashSet<PathBuf> = selection.tracks.iter().flat_map(input_paths).map(|name| places.of(&name)).filter(|path| !path.as_os_str().is_empty()).collect();
        let wanted = named.into_iter().map(|path| { let tag = revisions.get(&path).map_or_else(String::new, fetch::tag); (path, tag) }).collect();
        // Kept until the stick is written.
        let Some(held) = fetch::hold(wanted, &reservation.cancel).map_err(fetch::Stop::into_error)? else { continue };
        fetch::register(&answer.files, &reservation.cancel, |path| places.of(path), revision).map_err(fetch::Stop::into_error)?;
        for track in &mut selection.tracks {
            // A copy of something the host no longer has must not stand in for it.
            for name in input_paths(track) {
                let path = places.of(&name);
                if !path.as_os_str().is_empty() && !revisions.contains_key(&path) {
                    let _ = std::fs::remove_file(&path);
                    rbl_export::fork_sources::missing(path, name);
                }
            }
            localize(track, &places);
        }
        let selection: ExportSelection = selection.into();
        let replaced = replaced(stick, &selection.tracks, &revisions);
        let mut ahead = ahead(stick, &selection.tracks, &revisions);
        ahead.sort_by_key(|path| !replaced.contains(path));
        let volume = reservation.volume.as_ref().map(|_| rbl_core::durable::VolumeIdentity::capture(stick)).transpose().map_err(|e| AppError::new(ErrorKind::NotFound, e.to_string()))?;
        let (watched, path, handle) = (stick.to_path_buf(), stick.to_string_lossy().into_owned(), app.clone());
        let session = fetch::Session::new(
            host.clone(),
            Arc::clone(&reservation.cancel),
            Box::new(move || volume.as_ref().is_none_or(|volume| volume.check(&watched).is_ok())),
            Box::new(move |now| {
                let ms = u64::try_from(now.started.elapsed().as_millis()).unwrap_or(u64::MAX).max(1);
                // No job id: the front end orders only events that carry one, so
                // the export's own still land.
                let _ = handle.emit("export:progress", ExportProgressDto {
                    path: path.clone(),
                    state: "copying",
                    unit: "bytes",
                    bytes_done: now.bytes_done,
                    bytes_total: now.bytes_total,
                    bytes_per_second: now.bytes_done.saturating_mul(1000) / ms,
                    elapsed_ms: ms,
                    can_cancel: true,
                    title: now.title.to_owned(),
                    ..Default::default()
                });
            }),
        );
        fetch::keep(&replaced);
        let written = fetch::exporting(&session, ahead, || {
            let report = write(&selection)?;
            match kept_old(&report.warnings, &selection.tracks, |path| revisions.contains_key(path) && !fetch::unreadable(path)) {
                Some(title) => Err(AppError::new(ErrorKind::Conflict, format!("“{title}” has changed on the library's Mac, and the stick still has the old one. Sync again."))),
                None => Ok(report),
            }
        });
        drop(held);
        match session.stopped() {
            // A stick that was written is written, and Cancel is the user's word.
            Some(stop) if written.is_err() && !reservation.cancel.load(Ordering::Relaxed) => {
                let again = if let fetch::Stop::Changed(path) = &stop {
                    let times = changed.entry(path.clone()).or_default();
                    *times += 1;
                    *times < CHANGES && changed.len() < CHANGED
                } else { false };
                if !again {
                    break Err(stop.into_error());
                }
            }
            _ => break written,
        }
    };
    // On its own time: the stick is done, and Cancel wants an answer.
    std::thread::spawn(fetch::prune);
    result
}

/// How long after its first failed read or write a pulled stick may still be mounted.
const GOING: Duration = Duration::from_secs(2);

/// A stick that went away between two steps fails the next one with the system's words for a missing file, and while
/// macOS lets go of it, with those for a failing drive. A drive that only fails is still there after [`GOING`].
pub(crate) fn pulled(stick: &Path, volume: Option<&rbl_core::durable::VolumeIdentity>, error: AppError) -> AppError {
    if matches!(error.kind, ErrorKind::Cancelled) || error.message.starts_with("The USB was disconnected") {
        return error;
    }
    let said = error.full_message();
    // EIO, ENXIO and ENODEV, or the exporter's own word for them.
    let going = ["(os error 5)", "(os error 6)", "(os error 19)", "the device went away"].iter().any(|words| said.contains(words));
    let until = Instant::now() + if going { GOING } else { Duration::ZERO };
    while !gone(stick, volume) {
        if Instant::now() >= until { return error; }
        std::thread::sleep(Duration::from_millis(50));
    }
    AppError::new(ErrorKind::NotFound, "The USB was disconnected during the sync. Plug it back in and sync again; the sync picks up from there.").with_detail(said)
}

/// Whether the stick is not at its path any more. The folder it was mounted at can stay for a moment.
fn gone(stick: &Path, volume: Option<&rbl_core::durable::VolumeIdentity>) -> bool {
    let there = volume.map_or_else(|| std::fs::metadata(stick).map(drop), |volume| volume.check(stick));
    // Another folder than the stick's has no code of the system's. One that can't be read may be a drive that fails.
    there.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error().is_none_or(|code| [6, 19].contains(&code)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncArgs {
    playlists: Vec<String>,
    destinations: Vec<String>,
    defaults: Option<StickDefaultsDto>,
    automatic: Option<bool>,
    eject_after_sync: Option<bool>,
    delete_unlisted_music: Option<bool>,
    compatibility_format: Option<rbl_export::CompatibilityFormat>,
    verify_all: Option<bool>,
    xdj_r1_support: Option<bool>,
    expected_volume_ids: Option<HashMap<String, String>>,
    migration: Option<crate::commands::SyncMigrationBinding>,
}

/// Export Playlist's arguments, or Export Track's.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportArgs {
    playlist: Option<String>,
    tracks: Option<Vec<String>>,
    destination: String,
    defaults: Option<StickDefaultsDto>,
    delete_unlisted_music: Option<bool>,
    compatibility_format: Option<rbl_export::CompatibilityFormat>,
    xdj_r1_support: Option<bool>,
    binding: Option<Binding>,
}

/// Upstream's `DirectExportBinding`, whose fields are its own.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Binding {
    volume_id: String,
    library_context: String,
    catalog_revision: String,
}

#[derive(Deserialize)]
struct SyncStateArgs {
    path: String,
}

#[derive(Deserialize)]
struct Call<A> {
    host: HostAddress,
    args: A,
}

/// Why a sync that wrote is not clean enough to eject, as `sync_one_device` says it.
fn not_ejectable(report: &ExportReportDto) -> Option<String> {
    let mut causes = Vec::new();
    if !report.skipped.is_empty() {
        causes.push(format!("{} missing or unreadable", report.skipped.len()));
    }
    if !report.failed.is_empty() {
        causes.push(format!("{} could not be written", report.failed.len()));
    }
    if !report.verified {
        causes.push("the written library did not read back correctly".to_owned());
    }
    if !report.warnings.is_empty() {
        causes.push(format!("{} updates need attention", report.warnings.len()));
    }
    (!causes.is_empty()).then(|| format!("The sync was incomplete or could not be verified ({}). Review it before ejecting.", causes.join(", ")))
}

/// Ejects the stick that was written, after the backup of its library if one is wanted, as `sync_one_device` does.
fn eject_written<R: Runtime>(app: &AppHandle<R>, stick: &Path, reservation: &mut ExportReservation<R>) -> AppResult<()> {
    reservation.check(stick)?;
    let volume = reservation.volume.as_ref().ok_or_else(|| AppError::internal("The export has finished."))?;
    let mount_id = crate::device_settings::device_backups::before_eject(&app.state::<Arc<AppState>>(), stick, None, volume)?;
    // Its open folder would keep the volume from going.
    drop(reservation.volume.take());
    rbl_devices::eject::eject_checked(stick, Some(&mount_id)).map_err(|e| AppError::new(ErrorKind::NotFound, e.to_string()))
}

/// Upstream's `sync_one_device` with the selection from the host.
fn sync_one<R: Runtime>(app: &AppHandle<R>, host: &Host, args: &SyncArgs, destination: String, reservation: &mut ExportReservation<R>) -> SyncDeviceReportDto {
    let progress = |state: &'static str| {
        let _ = app.emit("sync:progress", SyncProgressDto { path: destination.clone(), state });
    };
    progress("writing");
    let stick = Path::new(&destination);
    let eject = args.eject_after_sync.unwrap_or(false);
    let op = Op::Sync { playlists: args.playlists.clone(), automatic: args.automatic.unwrap_or(false) };
    let written = write_from_host(app, host, stick, &op, args.delete_unlisted_music.unwrap_or(false), reservation, args.migration.as_ref().map(|m| m.library_context.as_str()), args.compatibility_format.is_some(), |selection| {
        write_export_registered(app, stick, selection, args.defaults.as_ref(), args.compatibility_format, reservation)
    });
    match written {
        Ok(report) => {
            let mut result = SyncDeviceReportDto { path: destination.clone(), report: None, error: None, ejected: false, eject_error: None };
            if eject {
                result.eject_error = not_ejectable(&report);
                if result.eject_error.is_none() {
                    progress("ejecting");
                    set_export_stage(app, stick, "ejecting");
                    match eject_written(app, stick, reservation) {
                        Ok(()) => result.ejected = true,
                        Err(e) => result.eject_error = Some(e.to_string()),
                    }
                }
            }
            result.report = Some(report);
            progress("done");
            if eject {
                set_export_stage(app, stick, "done");
            }
            result
        }
        Err(e) => {
            progress("failed");
            tracing::warn!(destination, error = %e, detail = e.detail.as_deref().unwrap_or(""), "remote sync to one device failed");
            let message = e.full_message();
            set_export_failure(app, stick, message.clone());
            SyncDeviceReportDto { path: destination, report: None, error: Some(message), ejected: false, eject_error: None }
        }
    }
}

/// Upstream's `sync_devices`, each stick's selection from the host.
fn sync_devices<R: Runtime>(app: &AppHandle<R>, host: &Host, args: &SyncArgs) -> AppResult<Vec<SyncDeviceReportDto>> {
    let mut unique: Vec<&str> = Vec::new();
    for destination in &args.destinations {
        if unique.iter().any(|prior| rbl_core::durable::same_root(Path::new(prior), Path::new(destination)).unwrap_or(false)) {
            return Err(AppError::internal("The same USB device was selected more than once. Select it once and retry."));
        }
        unique.push(destination);
    }
    let _quiet = super::look::quiet();
    let reservations: Vec<_> = args
        .destinations
        .iter()
        .map(|path| {
            let reviewed = Reviewed {
                // One that is not among those looked at is no better than another.
                volume_id: args.expected_volume_ids.as_ref().map(|ids| ids.get(path).cloned().unwrap_or_default()),
                catalog_revision: args.migration.as_ref().and_then(|m| m.catalog_revisions.get(path)).cloned(),
            };
            reserve_reviewed(app, Path::new(path), reviewed).map(|mut ticket| {
                ticket.verify_all = args.verify_all.unwrap_or(false);
                ticket.xdj_r1_support = args.xdj_r1_support.unwrap_or(false);
                ticket.preserve_automatic_sync = args.automatic.is_none();
                ticket
            })
        })
        .collect();
    Ok(std::thread::scope(|scope| {
        let workers: Vec<_> = args
            .destinations
            .iter()
            .cloned()
            .zip(reservations)
            .map(|(destination, reservation)| {
                scope.spawn(move || match reservation {
                    Err(error) => {
                        for state in ["writing", "failed"] {
                            let _ = app.emit("sync:progress", SyncProgressDto { path: destination.clone(), state });
                        }
                        SyncDeviceReportDto { path: destination, report: None, error: Some(error.full_message()), ejected: false, eject_error: None }
                    }
                    Ok(mut reservation) => sync_one(app, host, args, destination, &mut reservation),
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| {
                worker.join().unwrap_or_else(|_| SyncDeviceReportDto {
                    path: "Unknown device".to_owned(),
                    report: None,
                    error: Some("The sync worker stopped unexpectedly.".to_owned()),
                    ejected: false,
                    eject_error: None,
                })
            })
            .collect()
    }))
}

/// Upstream's `export_playlist` and `export_tracks_to_device` with the selection from the host.
fn export_one<R: Runtime>(app: &AppHandle<R>, host: &Host, a: ExportArgs) -> AppResult<ExportReportDto> {
    let stick = Path::new(&a.destination);
    let (reviewed, library_context) = a.binding.map_or_else(Default::default, |b| {
        (Reviewed { volume_id: Some(b.volume_id), catalog_revision: Some(b.catalog_revision) }, Some(b.library_context))
    });
    let _quiet = super::look::quiet();
    let mut reservation = reserve_reviewed(app, stick, reviewed)?;
    reservation.xdj_r1_support = a.xdj_r1_support.unwrap_or(false);
    let op = match (a.playlist, a.tracks) {
        (Some(playlist), _) => Op::Playlist { playlist },
        (None, tracks) => Op::Tracks { tracks: tracks.unwrap_or_default() },
    };
    write_from_host(app, host, stick, &op, a.delete_unlisted_music.unwrap_or(false), &reservation, library_context.as_deref(), a.compatibility_format.is_some(), |selection| {
        write_export_registered(app, stick, selection, a.defaults.as_ref(), a.compatibility_format, &reservation)
    })
}

fn parse_call<A: DeserializeOwned, R: Runtime>(app: &AppHandle<R>, body: &[u8]) -> AppResult<(Host, A)> {
    let call: Call<A> = serde_json::from_slice(body).map_err(|e| AppError::new(ErrorKind::Malformed, e.to_string()))?;
    Ok((host_at(&call.host, app.package_info().version.to_string())?, call.args))
}

fn to_value(value: impl Serialize) -> AppResult<Value> {
    serde_json::to_value(value).map_err(|e| AppError::internal(e.to_string()))
}

async fn run<R: Runtime>(app: &AppHandle<R>, command: &str, body: &[u8]) -> AppResult<Value> {
    let app = app.clone();
    match command {
        "sync_devices" => {
            let (host, args) = parse_call::<SyncArgs, R>(&app, body)?;
            to_value(crate::commands::blocking("sync_devices", move || sync_devices(&app, &host, &args)).await?)
        }
        "export_playlist" | "export_tracks_to_device" => {
            let (host, args) = parse_call::<ExportArgs, R>(&app, body)?;
            let worker = app.clone();
            let report = crate::commands::blocking("remote usb export", move || export_one(&worker, &host, args)).await?;
            let _ = app.emit("export:done", &report);
            to_value(report)
        }
        "device_sync_state" => {
            let (host, args) = parse_call::<SyncStateArgs, R>(&app, body)?;
            state_of_stick(host, args.path).await
        }
        _ => Err(AppError::new(ErrorKind::NotFound, format!("No remote USB command {command}."))),
    }
}

/// Upstream's `device_sync_state`: what the stick holds is read here, and what
/// of it is the library's is asked of the host. Upstream's own would ask the
/// library on this Mac, which may have none.
async fn state_of_stick(host: Host, path: String) -> AppResult<Value> {
    crate::commands::blocking("remote usb sync state", move || {
        let stick = Path::new(&path);
        let (mut state, files) = {
            let _lease = rbl_core::durable::read_lease(stick).map_err(|e| AppError::internal(e.to_string()))?;
            if rbl_export::recovery_pending(stick) {
                return Err(AppError::internal("This USB needs recovery. Sync it before browsing or ejecting it."));
            }
            if !stick.is_dir() {
                return Err(AppError::new(ErrorKind::NotFound, "That device is no longer connected."));
            }
            let libraries = crate::usb_import::library_trees(stick)?;
            let catalog = rbl_export::catalogs::inspect(stick);
            let state = to_value(DeviceSyncStateDto {
                selected: Vec::new(),
                on_device: crate::commands::playlists_on_device(stick),
                libraries,
                catalog_state: catalog.state,
                catalog_differences: catalog.differences,
                automatic: false,
            })?;
            (state, super::look::files(stick))
        };
        super::look::at(files);
        let go = std::sync::atomic::AtomicBool::new(false);
        let packs = host.takes_packed(&go).map_err(fetch::Stop::into_error)?;
        // The screen waits for this one, so a host that is away is said at once.
        let theirs: Value = host.post_within(Duration::ZERO, "/usb/sync-state", &serde_json::json!({ "stick": snapshot(stick, packs)? }), &go).map_err(fetch::Stop::into_error)?;
        for key in ["selected", "automatic"] {
            if let (Some(ours), Some(value)) = (state.get_mut(key), theirs.get(key)) {
                ours.clone_from(value);
            }
        }
        Ok(state)
    })
    .await
}

/// Client: `rbxfork://localhost/usb/<command>`, body `{ host, args }`, args
/// as the front end sends them to upstream's command of that name.
pub async fn handle<R: Runtime>(app: &AppHandle<R>, request: &tauri::http::Request<Vec<u8>>) -> tauri::http::Response<Vec<u8>> {
    let command = request.uri().path().trim_start_matches("/usb/");
    match run(app, command, request.body()).await {
        Ok(value) => super::json(StatusCode::OK, &value),
        Err(error) => super::json(StatusCode::UNPROCESSABLE_ENTITY, &error),
    }
}

#[cfg(all(test, target_os = "macos"))]
#[path = "usb_faults.rs"]
mod faults;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_host_takes_only_the_stick_files_it_reads() {
        for path in ["PIONEER/rbxport/manifest.json", ".PIONEER/rekordbox/playlists3.sync", "PIONEER/DEVSETTING.DAT"] {
            assert!(unpack(&[StickFile { path: path.into(), base64: String::new() }]).is_ok(), "{path}");
        }
        for path in [
            "../PIONEER/rbxport/manifest.json",
            "PIONEER/../../etc/passwd",
            "/PIONEER/rbxport/manifest.json",
            "PIONEER/rekordbox/export.pdb",
            "PIONEERX/rbxport/manifest.json",
            "PIONEER/rbxport/manifest.json/../../../x",
            "",
        ] {
            assert!(unpack(&[StickFile { path: path.into(), base64: String::new() }]).is_err(), "{path}");
        }
    }

    #[test]
    fn a_hidden_root_stick_resolves_to_the_same_root_on_the_host() {
        let stick = tempfile::tempdir().unwrap();
        let root = stick.path().join(".PIONEER");
        std::fs::create_dir_all(root.join("rekordbox")).unwrap();
        std::fs::create_dir_all(root.join("rbxport")).unwrap();
        std::fs::write(root.join("rekordbox/export.pdb"), b"not empty").unwrap();
        std::fs::write(root.join("rbxport/manifest.json"), b"{\"m\":1}").unwrap();
        std::fs::write(stick.path().join("unrelated.mp3"), b"audio").unwrap();

        for file in snapshot(stick.path(), true).unwrap().iter().filter(|file| file.path != ".PIONEER/DEVSETTING.DAT") {
            assert!(!allowed_stick_file(&file.path), "an older host refuses {}", file.path);
        }
        let packed = unpack(&snapshot(stick.path(), true).unwrap()).unwrap();
        assert_eq!(std::fs::read(rbl_export::Manifest::path(packed.path())).unwrap(), b"{\"m\":1}");
        let host = unpack(&snapshot(stick.path(), false).unwrap()).unwrap();
        assert!(rbl_export::export_root(host.path()).ends_with(".PIONEER"));
        assert_eq!(std::fs::read(rbl_export::Manifest::path(host.path())).unwrap(), b"{\"m\":1}");
        assert!(!host.path().join("unrelated.mp3").exists());
        assert!(!host.path().join(".PIONEER/rekordbox/export.pdb").exists(), "a marker, not the database");
    }

    #[test]
    fn a_cached_file_sits_under_its_host_path_and_never_outside_the_cache() {
        let cache = Path::new("/cache/host.ts.net");
        let audio = Path::new("/Users/dj/Music/a.mp3");
        assert_eq!(cache_path(cache, audio), Path::new("/cache/host.ts.net/Users/dj/Music/a.mp3"));
        let analysis = Path::new("/Users/dj/Library/Pioneer/rekordbox/share/PIONEER/USBANLZ/ab/cd/ANLZ0000.DAT");
        assert_eq!(cache_path(cache, &analysis.with_extension("EXT")), cache_path(cache, analysis).with_extension("EXT"));
        let artwork = Path::new("/Users/dj/share/PIONEER/Artwork/00/a1/artwork.jpg");
        assert_eq!(cache_path(cache, &artwork.with_file_name("artwork_s.jpg")), cache_path(cache, artwork).with_file_name("artwork_s.jpg"));
        for sneaky in ["/../../etc/passwd", "../x", "/a/../../../../b"] {
            assert!(cache_path(cache, Path::new(sneaky)).starts_with(cache), "{sneaky}");
            assert!(!cache_path(cache, Path::new(sneaky)).components().any(|c| c == Component::ParentDir), "{sneaky}");
        }
        assert_eq!(cache_path(cache, Path::new("")), PathBuf::new(), "no audio stays no audio");
    }

    #[test]
    fn two_songs_whose_names_differ_only_by_capitals_stay_two_songs_here() {
        // Two files on a host's case-sensitive disk, one on most Macs' own.
        let cache = tempfile::tempdir().unwrap();
        let file = |path: &str, inode| HostFile {
            path: path.into(), size: 3, modified_ns: 5, probe: None,
            revision: Some(FileRevision { size: 3, modified: 5, changed: None, identity: Some((1, inode)) }),
        };
        let files = [file("/Volumes/X/Set/One.mp3", 1), file("/Volumes/X/set/one.mp3", 2), file("/Volumes/X/Set/Two.mp3", 3), file("/Volumes/x/set/two.mp3", 3)];
        let places = Places::new(cache.path(), &files);
        for file in &files[..2] {
            let place = places.of(&file.path);
            std::fs::create_dir_all(place.parent().unwrap()).unwrap();
            std::fs::write(&place, file.path.to_str().unwrap()).unwrap();
            assert!(place.starts_with(cache.path()) && place.extension().is_some_and(|ext| ext == "mp3"));
        }
        for file in &files[..2] {
            assert_eq!(std::fs::read_to_string(places.of(&file.path)).unwrap(), file.path.to_str().unwrap(), "its own bytes");
        }
        assert_eq!(places.of(&files[2].path), cache_path(cache.path(), &files[2].path), "one file under two spellings stays where it is");
        // Another stick's sync names one of them alone.
        let go = std::sync::atomic::AtomicBool::new(true);
        let _first = fetch::hold(vec![(cache_path(cache.path(), &files[0].path), "1".into())], &go).unwrap().unwrap();
        assert!(matches!(fetch::hold(vec![(cache_path(cache.path(), &files[1].path), "2".into())], &go), Err(fetch::Stop::Cancelled)), "they take turns");
    }

    #[test]
    fn a_song_kept_as_it_was_is_no_success_unless_the_host_cannot_read_it() {
        let track = |id, path: &str| rbl_export::SourceTrack { id, title: format!("Song {id}"), source_path: path.into(), ..Default::default() };
        let tracks = [track(1, "/a.mp3"), track(2, "/b.mp3")];
        let warned = |reason: &str| [rbl_export::ExportWarning { track_id: 2, title: "Song 2".into(), reason: reason.into(), detail: None }];
        assert_eq!(kept_old(&warned("source-unavailable"), &tracks, |path| path == Path::new("/b.mp3")), Some("Song 2"));
        assert_eq!(kept_old(&warned("source-unavailable"), &tracks, |path| path == Path::new("/a.mp3")), None, "gone there or unreadable, and named in the report");
        // A damaged song that came and could not be converted. The report names it, there and here.
        assert_eq!(kept_old(&warned("update-failed"), &tracks, |_| true), None);
    }

    #[test]
    fn what_a_stick_has_and_cannot_give_is_not_what_it_lacks() {
        use std::os::unix::fs::PermissionsExt as _;
        let lock = |path: &Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        for root in ROOTS {
            let stick = tempfile::tempdir().unwrap();
            assert!(snapshot(stick.path(), false).unwrap().is_empty(), "an empty stick has nothing to read");
            for folder in ["rbxport", "rekordbox"] { std::fs::create_dir_all(stick.path().join(root).join(folder)).unwrap() }
            for name in RECORDS.iter().chain(&MARKERS) { std::fs::write(stick.path().join(root).join(name), b"{}").unwrap() }
            assert_eq!(snapshot(stick.path(), false).unwrap().len(), RECORDS.len() + 1);
            for name in RECORDS {
                let path = stick.path().join(root).join(name);
                lock(&path, 0o000);
                let said = snapshot(stick.path(), false).unwrap_err();
                assert!(said.message.contains("could not be read") && said.detail.unwrap().contains(name), "{root}/{name}");
                lock(&path, 0o644);
            }
            // The databases, which say where the stick's library is, in a folder that does not open.
            for name in RECORDS { std::fs::remove_file(stick.path().join(root).join(name)).unwrap() }
            lock(&stick.path().join(root).join("rekordbox"), 0o000);
            let said = snapshot(stick.path(), false);
            // One bad read is tried again.
            let folder = stick.path().join(root).join("rekordbox");
            std::thread::spawn({ let folder = folder.clone(); move || { std::thread::sleep(std::time::Duration::from_millis(300)); lock(&folder, 0o755) } });
            let again = snapshot(stick.path(), false);
            assert!(said.is_err(), "{root}: a library that cannot be seen is no empty stick");
            assert_eq!(again.unwrap().len(), 1, "{root}");
        }
    }

    #[test]
    fn the_wire_selection_is_the_selection() {
        let selection = ExportSelection {
            tracks: vec![rbl_export::SourceTrack { id: 7, title: "T".into(), source_path: "/a.mp3".into(), ..Default::default() }],
            playlists: vec![rbl_export::SourcePlaylist { id: 3, name: "P".into(), parent_id: 2, track_indices: vec![0], entries_changed_ms: Some(9), ..Default::default() }],
            my_tags: vec![rbl_export::SourceMyTag { id: 1, seq: 1, name: "Tag".into(), attribute: 0, parent: 0 }],
            sync: rbl_export::SyncSource { db_id: 42, tree: vec![rbl_export::SyncNode { id: 3, parent: 2, attribute: 0 }], automatic: true, cloud_db_id: 5 },
            keep_unlisted: true,
            invalid_playlist_timestamps: [4].into(),
            histories: vec![8],
            color_names: vec!["Pink".into()],
        };
        let wire = serde_json::to_vec(&Selection::from(selection.clone())).unwrap();
        let back: ExportSelection = serde_json::from_slice::<Selection>(&wire).unwrap().into();
        assert_eq!(back.sync, selection.sync);
        assert_eq!(back.my_tags, selection.my_tags);
        assert!(back.keep_unlisted);
        assert_eq!((back.invalid_playlist_timestamps, back.histories, back.color_names), (selection.invalid_playlist_timestamps, selection.histories, selection.color_names));
        assert_eq!((back.playlists[0].id, back.playlists[0].parent_id, &back.playlists[0].track_indices), (3, 2, &vec![0]));
        assert_eq!((back.tracks[0].id, back.tracks[0].source_path.as_path()), (7, Path::new("/a.mp3")));
    }

    /// A whole remote sync in one process: a generated library served by the
    /// real server, and this client writing real mounted disk images.
    #[cfg(target_os = "macos")]
    pub mod whole {
        use super::*;
        use rbl_db::fixture::{self, Shape};
        use std::collections::BTreeMap;
        use std::process::Command;
        use std::sync::atomic::AtomicU64;

        #[derive(Default)]
        struct Sent { audio: AtomicU64, files: AtomicU64, bytes: AtomicU64 }
        impl Sent {
            fn take(&self) -> (u64, u64, u64) {
                (self.audio.swap(0, Ordering::SeqCst), self.files.swap(0, Ordering::SeqCst), self.bytes.swap(0, Ordering::SeqCst))
            }
        }

        pub struct Stick { _dir: tempfile::TempDir, image: PathBuf, pub mount: PathBuf, fsck: &'static str }
        impl Stick {
            pub fn new(format: &str) -> Self {
                let dir = tempfile::tempdir().unwrap();
                let (image, mount) = (dir.path().join("stick.dmg"), dir.path().join("mnt"));
                std::fs::create_dir_all(&mount).unwrap();
                let hdiutil = |args: &[&std::ffi::OsStr]| assert!(Command::new("hdiutil").args(args).status().unwrap().success());
                hdiutil(&["create".as_ref(), "-quiet".as_ref(), "-size".as_ref(), "120m".as_ref(), "-fs".as_ref(), format.as_ref(), "-volname".as_ref(), "FORKTEST".as_ref(), "-o".as_ref(), image.as_ref()]);
                let stick = Self { _dir: dir, image, mount, fsck: if format == "ExFAT" { "/sbin/fsck_exfat" } else { "/sbin/fsck_msdos" } };
                stick.plug_in();
                stick
            }

            pub fn plug_in(&self) {
                assert!(Command::new("hdiutil").args(["attach", "-quiet", "-nobrowse", "-mountpoint"]).arg(&self.mount).arg(&self.image).status().unwrap().success());
            }

            /// After a pull: macOS mounts the stick only once a check finds nothing, and what it finds is repaired first.
            pub fn plug_in_again(&self) {
                let attached = Command::new("hdiutil").args(["attach", "-nobrowse", "-nomount"]).arg(&self.image).output().unwrap();
                assert!(attached.status.success());
                let volume = String::from_utf8(attached.stdout).unwrap().lines().last().unwrap().split_whitespace().next().unwrap().to_owned();
                let check = |how: &str| {
                    let mut check = Command::new(self.fsck).args([how, &volume]).stdout(std::process::Stdio::null()).spawn().unwrap();
                    for _ in 0..600 {
                        if let Some(done) = check.try_wait().unwrap() { return done.success(); }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    let _ = (check.kill(), check.wait());
                    false
                };
                let sound = check("-n") || { check("-y"); check("-n") };
                assert!(Command::new("hdiutil").args(["detach", "-quiet", &volume]).status().unwrap().success());
                assert!(sound, "the check still finds something, so the stick is not mounted");
                self.plug_in();
            }

            fn contents(&self) -> BTreeMap<String, String> { contents(&self.mount) }
        }

        /// Every file on a stick but the ones that hold a random id or this run's times.
        pub fn contents(stick: &Path) -> BTreeMap<String, String> {
            fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
                for entry in std::fs::read_dir(dir).unwrap().flatten() {
                    let (path, name) = (entry.path(), entry.file_name().to_string_lossy().into_owned());
                    if name.starts_with('.') || ["exportLibrary.db", "export.pdb", "manifest.json"].contains(&&*name) || name.starts_with("playlists3") {
                        continue;
                    }
                    if path.is_dir() { walk(root, &path, out) } else {
                        out.insert(path.strip_prefix(root).unwrap().to_string_lossy().into_owned(), blake3::hash(&std::fs::read(&path).unwrap()).to_string());
                    }
                }
            }
            let mut out = BTreeMap::new();
            walk(stick, stick, &mut out);
            out
        }

        impl Drop for Stick {
            fn drop(&mut self) { pull(&self.mount); }
        }

        /// Takes a stick away as a hand does, whatever is using it. The folder it was mounted at stays.
        pub fn pull(mount: &Path) -> bool {
            Command::new("hdiutil").args(["detach", "-quiet", "-force"]).arg(mount).status().unwrap().success()
        }

        pub fn wav(path: &Path, seed: u8) { wav_of(path, seed, 352_800) }

        pub fn wav_of(path: &Path, seed: u8, length: u32) {
            let data: Vec<u8> = (0..length).map(|n| (n as u8).wrapping_mul(seed) ^ (n >> 9) as u8).collect();
            let mut out = b"RIFF".to_vec();
            out.extend((36 + data.len() as u32).to_le_bytes());
            out.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
            out.extend(44_100_u32.to_le_bytes());
            out.extend(176_400_u32.to_le_bytes());
            out.extend(b"\x04\0\x10\0data");
            out.extend((data.len() as u32).to_le_bytes());
            out.extend(data);
            std::fs::write(path, out).unwrap();
        }

        pub fn load(state: &AppState, location: &rbl_db::LibraryLocation) {
            let db = rbl_db::Library::open(location.clone(), rbl_db::OpenMode::ReadOnly).unwrap();
            let (library, _) = rbl_index::load(&db).unwrap();
            state.set_library_from_db(library, false, 0, &db).unwrap();
        }

        pub const N: usize = 5;

        /// Syncs the fixture's playlist to `stick` from `host`.
        pub fn fill<R: Runtime>(app: &AppHandle<R>, host: &Host, stick: &Path) -> AppResult<ExportReportDto> {
            let reservation = reserve_export(app, stick, None)?;
            let op = Op::Sync { playlists: vec![fixture::playlist_id(0)], automatic: false };
            write_from_host(app, host, stick, &op, false, &reservation, None, false, |selection| write_export_registered(app, stick, selection, None, None, &reservation))
        }

        /// `N` songs with a grid and a cover each in one playlist, and the app that will serve them once `load` has run.
        pub fn library(dir: &Path) -> (rbl_db::LibraryLocation, Arc<AppState>, tauri::App<tauri::test::MockRuntime>) { library_of(dir, N, 352_800) }

        /// The same with `n` songs of `length` bytes each.
        pub fn library_of(dir: &Path, n: usize, length: u32) -> (rbl_db::LibraryLocation, Arc<AppState>, tauri::App<tauri::test::MockRuntime>) {
            let location = fixture::build(dir, Shape { tracks: n, playlists: 1, tracks_per_playlist: n, history_sessions: 0, start_usn: 1000 }).unwrap();
            for i in 0..n {
                let path = dir.join(format!("music/Träck {i}.wav"));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                wav_of(&path, (3 + 2 * i % 251) as u8, length);
                fixture::point_at_audio(&location, i, path.to_str().unwrap(), 2).unwrap();
                let rel = format!("/PIONEER/USBANLZ/{i:03}/0000{i:04}/ANLZ0000.DAT");
                let dat = location.share_root.join(rel.trim_start_matches('/'));
                std::fs::create_dir_all(dat.parent().unwrap()).unwrap();
                let beats: Vec<_> = (0..4_u32).map(|n| rbl_anlz::Beat { beat_number: n as u16 + 1, tempo_x100: 12000, time_ms: n * 500 }).collect();
                let mut analysis = rbl_anlz::AnlzBuilder::new();
                analysis.path("/x.wav").beat_grid(&beats).waveform_preview(b"PWAV", &[12; 1200]);
                std::fs::write(&dat, analysis.finish()).unwrap();
                std::fs::write(dat.with_extension("EXT"), rbl_anlz::AnlzBuilder::new().path("/x.wav").finish()).unwrap();
                fixture::set_analysis_path(&location, i, &rel).unwrap();
                let cover = format!("/PIONEER/Artwork/{i:03}/0000{i:04}/artwork.jpg");
                let image = location.share_root.join(cover.trim_start_matches('/'));
                std::fs::create_dir_all(image.parent().unwrap()).unwrap();
                for name in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] {
                    std::fs::write(image.with_file_name(name), format!("cover {i} {name}").repeat(500)).unwrap();
                }
                fixture::set_image_path(&location, i, &cover).unwrap();
            }
            let host_app = tauri::test::mock_app();
            let state = Arc::new(AppState::with_backups(dir.join("backups")));
            host_app.manage(Arc::clone(&state));
            (location, state, host_app)
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_stick_filled_here_is_the_stick_the_host_would_fill() {
            let dir = tempfile::tempdir().unwrap();
            let (location, state, host_app) = library(dir.path());
            load(&state, &location);
            let sent = Arc::new(Sent::default());
            let (_stop, stop) = tokio::sync::watch::channel(());
            let ctx = Ctx { app: host_app.handle().clone(), token: "t".into(), version: "v".into(), stop };
            let count = Arc::clone(&sent);
            let router = super::super::super::server::router(ctx).layer(axum::middleware::from_fn(move |request: Request, next: axum::middleware::Next| {
                let count = Arc::clone(&count);
                async move {
                    let (get, uri) = (request.method() == axum::http::Method::GET, request.uri().to_string());
                    let response = next.run(request).await;
                    if get && uri.starts_with("/usb/file") {
                        count.files.fetch_add(1, Ordering::SeqCst);
                        count.audio.fetch_add(u64::from(uri.contains(".wav")), Ordering::SeqCst);
                        let length = response.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(0);
                        count.bytes.fetch_add(length, Ordering::SeqCst);
                    }
                    response
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await });
            let client = tauri::test::mock_app();
            let name = format!("whole-{}.ts.net", uuid::Uuid::new_v4());
            let cache = rbl_backup::state_dir().join("cache/fork-remote").join(&name);

            for (cued, format) in [(2, "MS-DOS FAT32"), (1, "ExFAT")] {
                let (stick, twin) = (Stick::new(format), Stick::new(format));
                let remote = || {
                    let (app, mount) = (client.handle().clone(), stick.mount.clone());
                    let host = Host { base: base.clone(), name: name.clone(), token: "t".into(), version: "v".into(), waits: fetch::Waits::default() };
                    tokio::task::spawn_blocking(move || fill(&app, &host, &mount))
                };
                let local = || {
                    let (app, state, mount) = (host_app.handle().clone(), Arc::clone(&state), twin.mount.clone());
                    tokio::task::spawn_blocking(move || {
                        let library = state.library().unwrap();
                        let chosen = ExportSelection::from_playlists(&state, &library, &state.share_root(), &[fixture::playlist_id(0)], false).unwrap();
                        let reservation = reserve_export(&app, &mount, None).unwrap();
                        write_export_registered(&app, &mount, &chosen, None, None, &reservation)
                    })
                };
                let _ = std::fs::remove_dir_all(&cache);
                sent.take();
                let report = remote().await.unwrap().unwrap();
                assert!(report.verified && report.skipped.is_empty() && report.failed.is_empty(), "{format}: {report:?}");
                assert_eq!(sent.take().0, N as u64, "{format}: each song once");
                local().await.unwrap().unwrap();
                assert_eq!(stick.contents(), twin.contents(), "{format}: first sync");
                assert!(stick.contents().keys().filter(|path| path.contains("Artwork")).count() >= N, "{format}: the covers are there");
                let record = std::fs::read_to_string(rbl_export::Manifest::path(&stick.mount)).unwrap();
                assert!(!record.contains("fork-remote"), "{format}: the record names the host's files");

                assert!(remote().await.unwrap().unwrap().up_to_date, "{format}: nothing changed");
                let _ = std::fs::remove_dir_all(&cache);
                sent.take();
                assert!(remote().await.unwrap().unwrap().up_to_date, "{format}: nothing changed, from a Mac that never saw it");
                assert_eq!(sent.take(), (0, 0, 0), "{format}");

                fixture::add_raw_cue(&location, cued, 777).unwrap();
                load(&state, &location);
                let _ = std::fs::remove_dir_all(&cache);
                sent.take();
                let report = remote().await.unwrap().unwrap();
                let (audio, files, bytes) = sent.take();
                assert_eq!((audio, report.bytes_copied), (0, 0), "{format}: a cue needs no song");
                assert!(files <= 6 && bytes < 100_000, "{format}: {files} files, {bytes} bytes");
                local().await.unwrap().unwrap();
                assert_eq!(stick.contents(), twin.contents(), "{format}: after a cue");

                // Another recording with the same size and date.
                let song = dir.path().join("music/Träck 4.wav");
                let time = filetime::FileTime::from_last_modification_time(&std::fs::metadata(&song).unwrap());
                wav(&song, 101 + format.len() as u8);
                filetime::set_file_mtime(&song, time).unwrap();
                sent.take();
                let report = remote().await.unwrap().unwrap();
                assert_eq!(sent.take().0, 1, "{format}: the replaced song only");
                let want = blake3::hash(&std::fs::read(&song).unwrap()).to_string();
                let there = stick.contents();
                let songs: Vec<_> = there.iter().filter(|(path, _)| path.ends_with(".wav")).collect();
                assert!(there.values().any(|hash| *hash == want), "{format}: the new recording ({want}) is on the stick, which has {songs:#?}, {report:?}");
                load(&state, &location);
                local().await.unwrap().unwrap();

                // A song that is there and that the host cannot read: said, and nothing lost.
                let (locked, open) = (std::os::unix::fs::PermissionsExt::from_mode(0o000), std::fs::metadata(&song).unwrap().permissions());
                std::fs::set_permissions(&song, locked).unwrap();
                let before = stick.contents();
                let said = |outcome: AppResult<ExportReportDto>| match outcome {
                    Ok(report) => format!("skipped {:?} failed {:?}", report.skipped, report.failed.len()),
                    Err(error) => format!("refused {:?}", error.kind),
                };
                let (here, there) = (said(remote().await.unwrap()), said(local().await.unwrap()));
                std::fs::set_permissions(&song, open).unwrap();
                assert_eq!(here, there, "{format}: a song nobody can read, as the host says it");
                assert_eq!(stick.contents(), before, "{format}: the stick keeps its copy");
                remote().await.unwrap().unwrap();
            }
            let _ = std::fs::remove_dir_all(&cache);
        }
    }
}
