//! Brings the host's files to a client, as the exporter comes to need them.
//!
//! Every file a selection names is registered with the exporter
//! (`rbl_export::fork_sources`) under the host's own path and revision. One
//! that is not cached yet stands as a placeholder of the right size and time
//! that cannot be opened. The exporter fetches what it is about to read, so a
//! song the stick already holds is never sent, and a few threads fetch ahead
//! of it what the stick is known to lack.
//!
//! A download survives a dropped connection, a host that sleeps, and this app
//! being killed: its bytes so far stay beside the cached copy under a name
//! that includes the host's revision, and the next try asks for the rest.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use parking_lot::{Condvar, Mutex};
use rbl_audio::compatibility::AudioProperties;
use rbl_export::incremental::FileRevision;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{AppError, AppResult, ErrorKind};

use super::server::VERSION_HEADER;

const CONNECT: Duration = Duration::from_secs(3);
/// A host that sends nothing for this long mid-file is asked again.
const SILENT: Duration = Duration::from_secs(8);
/// How long a sync waits for a host that went away before it gives up.
const PATIENCE: Duration = Duration::from_secs(75);
/// How often a sync tells the host that it goes on. Between two songs it may ask for nothing
/// for a long time, and the host would sleep or restart into an update.
const WORD: Duration = Duration::from_secs(60);
/// `SILENT`, `PATIENCE` and `WORD`, which tests shorten.
#[derive(Clone, Copy)]
pub struct Waits { pub silent: Duration, pub patience: Duration, pub word: Duration }
impl Default for Waits {
    fn default() -> Self { Self { silent: SILENT, patience: PATIENCE, word: WORD } }
}

/// Downloads at once for one stick, the exporter's own included.
const AHEAD: usize = 4;
/// What the cache may hold. The least recently used songs go first.
const CACHE_LIMIT: u64 = 20 * 1_000_000_000;
/// Kept free on this Mac beside it: the exporter builds the stick's libraries here.
const SPARE: u64 = 1_000_000_000;
/// A copy smaller than this is not worth fetching again to make room.
const SMALL: u64 = 256 * 1024;

/// The copies of every host's files.
pub fn cache() -> PathBuf {
    rbl_backup::state_dir().join("cache/fork-remote")
}

/// A host file the selection names, as it is on the host.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostFile {
    pub path: PathBuf,
    pub size: u64,
    pub modified_ns: i64,
    /// Tells apart two files of one size and time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<FileRevision>,
    /// What the host found looking into the song, when the client would have to fetch it to look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<AudioProperties>,
}

impl HostFile {
    pub fn revision(&self) -> FileRevision {
        self.revision.clone().unwrap_or_else(|| FileRevision {
            size: self.size,
            modified: u128::try_from(self.modified_ns).unwrap_or(0),
            changed: None,
            identity: None,
        })
    }
}

/// Where `HEAD /usb/file?hash=1` says what the file's bytes hash to.
pub const HASH: &str = "x-rbxport-hash";

/// A revision as `/usb/file?rev=` and the partial file's name carry it.
pub fn tag(revision: &FileRevision) -> String {
    let id = revision.identity.map_or(0, |(_, inode)| inode);
    format!("{:x}-{:x}-{:x}-{id:x}", revision.size, revision.modified, revision.changed.unwrap_or(0))
}

/// Why a sync cannot go on, in words for the screen.
#[derive(Debug, Clone)]
pub enum Stop {
    /// The user's Cancel, or the exporter ending.
    Cancelled,
    /// This file changed on the host after the selection was built. Worth another selection.
    Changed(PathBuf),
    Failed(AppError),
}

impl Stop {
    pub fn into_error(self) -> AppError {
        match self {
            Self::Cancelled => AppError::new(ErrorKind::Cancelled, "Export cancelled."),
            Self::Changed(path) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                // Named by rekordbox, for nobody to read.
                let what = if name.starts_with("ANLZ") || name.starts_with("artwork") { "a song's analysis or cover".to_owned() } else { format!("“{name}”") };
                AppError::new(ErrorKind::Conflict, format!("Files kept changing on the library's Mac while the stick was being filled, {what} last. Nothing more was written to the stick. Sync again once it is finished."))
            }
            Self::Failed(error) => error,
        }
    }
}

/// The library host as a client reaches it from Rust.
#[derive(Clone)]
pub struct Host {
    pub base: String,
    pub name: String,
    pub token: String,
    pub version: String,
    pub waits: Waits,
}

static CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder().no_proxy().connect_timeout(CONNECT).tcp_keepalive(Duration::from_secs(15)).build().map_err(|e| e.to_string())
});

fn client() -> AppResult<&'static reqwest::Client> {
    CLIENT.as_ref().map_err(|e| AppError::internal(e.clone()))
}

/// Ends the wait it is given as soon as `cancelled` says so.
async fn unless_cancelled<T>(cancelled: &(dyn Fn() -> bool + Sync), wait: impl Future<Output = T>) -> Result<T, Stop> {
    tokio::pin!(wait);
    loop {
        tokio::select! {
            done = &mut wait => return Ok(done),
            () = tokio::time::sleep(Duration::from_millis(100)) => if cancelled() { return Err(Stop::Cancelled) },
        }
    }
}

impl Host {
    pub fn short(&self) -> &str {
        self.name.split('.').next().unwrap_or(&self.name)
    }

    fn request(&self, method: reqwest::Method, path: &str) -> AppResult<reqwest::RequestBuilder> {
        Ok(client()?
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .header(VERSION_HEADER, &self.version)
            .header(super::compat::HEADER, super::compat::COMPAT.to_string()))
    }

    pub fn gone(&self) -> AppError {
        AppError::new(ErrorKind::NotFound, format!("The library's Mac ({}) stopped answering. Check that it is awake and rbxport is open there, then sync again.", self.short()))
    }

    fn withholds(&self, title: &str) -> AppError {
        AppError::new(ErrorKind::NotFound, format!("The library's Mac ({}) answers, but “{title}” does not arrive. Check the disk it is on there, then sync again.", self.short()))
    }

    /// Whether a whole answer comes from the host, for a request it is taking
    /// long over or broke off. Headers alone may come through a bad network.
    async fn alive(&self) -> bool {
        self.answers("/version").await
    }

    async fn answers(&self, path: &str) -> bool {
        let Ok(request) = self.request(reqwest::Method::GET, path) else { return false };
        match request.timeout(CONNECT).send().await {
            Ok(response) => response.bytes().await.is_ok(),
            Err(_) => false,
        }
    }

    /// Whether the host says that it takes a stick's files packed (`gzip` in
    /// its `/version`). One from before that does not, nor does one that is away.
    pub fn takes_packed(&self, cancel: &AtomicBool) -> Result<bool, Stop> {
        let asked = async {
            let response = self.request(reqwest::Method::GET, "/version").ok()?.timeout(CONNECT).send().await.ok()?;
            serde_json::from_slice::<Value>(&response.bytes().await.ok()?).ok()
        };
        let said = tauri::async_runtime::block_on(unless_cancelled(&|| cancel.load(Ordering::Relaxed), asked))?;
        Ok(said.is_some_and(|said| said["gzip"] == true))
    }

    /// Asks again through a dropped connection or a sleeping host until `PATIENCE` runs out.
    pub fn post<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize, cancel: &AtomicBool) -> Result<T, Stop> {
        self.post_within(self.waits.patience, path, body, cancel)
    }

    /// `post`, giving up on a host that went away after `patience`.
    pub fn post_within<T: DeserializeOwned>(&self, patience: Duration, path: &str, body: &impl Serialize, cancel: &AtomicBool) -> Result<T, Stop> {
        let failed = |e: AppError| Stop::Failed(e);
        let cancelled = || cancel.load(Ordering::Relaxed);
        let body = serde_json::to_vec(body).map_err(|e| failed(AppError::internal(e.to_string())))?;
        tauri::async_runtime::block_on(async {
            let answered = std::cell::Cell::new(Instant::now());
            // An app that has just started answers before it has a library.
            let mut loading: Option<Instant> = None;
            loop {
                let asked = self.request(reqwest::Method::POST, path).map_err(failed)?
                    .header("content-type", "application/json").header("accept-encoding", "gzip").body(body.clone());
                let whole = async {
                    let mut response = asked.send().await?;
                    let mut bytes = Vec::new();
                    while let Some(chunk) = response.chunk().await? {
                        bytes.extend_from_slice(&chunk);
                        answered.set(Instant::now());
                    }
                    let packed = response.headers().get("content-encoding").is_some_and(|how| how == "gzip");
                    let bytes = if packed { super::usb::unpacked(&bytes).unwrap_or_default() } else { bytes };
                    Ok::<_, reqwest::Error>((response.status(), bytes))
                };
                tokio::pin!(whole);
                let outcome = loop {
                    tokio::select! {
                        done = &mut whole => break Some(done),
                        () = tokio::time::sleep(Duration::from_millis(100)) => if cancelled() { return Err(Stop::Cancelled) },
                    }
                    if answered.get().elapsed() > self.waits.silent {
                        // A big library may take this long to choose from. A sleeping Mac does not say so.
                        if unless_cancelled(&cancelled, self.alive()).await? { answered.set(Instant::now()) } else { break None }
                    }
                };
                match outcome {
                    Some(Ok((status, bytes))) if status.is_success() => {
                        return serde_json::from_slice(&bytes).map_err(|e| failed(AppError::internal(format!("The library host's answer did not read: {e}"))));
                    }
                    Some(Ok((status, bytes))) => {
                        let since = *loading.get_or_insert_with(Instant::now);
                        if status != StatusCode::SERVICE_UNAVAILABLE || since.elapsed() >= patience {
                            return Err(failed(refusal(&serde_json::from_slice(&bytes).unwrap_or(Value::Null), &self.name)));
                        }
                        answered.set(Instant::now());
                    }
                    Some(Err(_)) | None if answered.get().elapsed() > patience => return Err(failed(self.gone())),
                    Some(Err(_)) | None => {}
                }
                unless_cancelled(&cancelled, tokio::time::sleep(Duration::from_secs(1))).await?;
            }
        })
    }
}

/// The host's refusal or its command's error, as an `AppError`.
pub fn refusal(body: &Value, host: &str) -> AppError {
    let kind = match body.get("kind").and_then(Value::as_str) {
        Some("readOnly") => ErrorKind::ReadOnly,
        Some("notFound") => ErrorKind::NotFound,
        Some("malformed") => ErrorKind::Malformed,
        Some("cancelled") => ErrorKind::Cancelled,
        Some("conflict") => ErrorKind::Conflict,
        _ => ErrorKind::Internal,
    };
    let message = body.get("message").and_then(Value::as_str).map_or_else(|| format!("The library host {host} refused the request."), str::to_owned);
    let error = AppError::new(kind, message);
    match body.get("detail").and_then(Value::as_str) {
        Some(detail) => error.with_detail(detail),
        None => error,
    }
}

/// What a session tells the screen while the exporter waits for a file.
pub struct Waiting<'a> {
    pub title: &'a str,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub started: Instant,
}

/// One stick's sync, as the downloads made for it see it.
pub struct Session {
    pub host: Host,
    /// The user's Cancel, and nothing else.
    pub cancel: Arc<AtomicBool>,
    /// Whether the stick is still the one this began with.
    pub stick: Box<dyn Fn() -> bool + Send + Sync>,
    pub tell: Box<dyn Fn(&Waiting<'_>) + Send + Sync>,
    stop: Mutex<Option<Stop>>,
    /// When a file's bytes last came. That the host answers is not enough: its disk may not.
    heard: Mutex<Instant>,
    started: Instant,
    bytes: AtomicU64,
    expected: AtomicU64,
    /// The exporter is done with sources, so what is still on its way is not needed.
    over: AtomicBool,
}

/// The hosts sticks are being filled from now, one entry for each sync.
static FILLING: Mutex<Vec<String>> = parking_lot::const_mutex(Vec::new());

/// Whether a stick is being filled from the host at `base`.
pub fn filling(base: &str) -> bool {
    FILLING.lock().iter().any(|host| host.trim_end_matches('/') == base)
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut filling = FILLING.lock();
        if let Some(at) = filling.iter().position(|host| *host == self.host.base) {
            filling.swap_remove(at);
        }
    }
}

impl Session {
    pub fn new(host: Host, cancel: Arc<AtomicBool>, stick: Box<dyn Fn() -> bool + Send + Sync>, tell: Box<dyn Fn(&Waiting<'_>) + Send + Sync>) -> Arc<Self> {
        FILLING.lock().push(host.base.clone());
        Arc::new(Self {
            host, cancel, stick, tell,
            stop: Mutex::new(None), heard: Mutex::new(Instant::now()), started: Instant::now(),
            bytes: AtomicU64::new(0), expected: AtomicU64::new(0), over: AtomicBool::new(false),
        })
    }

    /// Cancelled, ended, or the exporter no longer needs anything.
    fn quit(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.over.load(Ordering::Relaxed) || self.stop.lock().is_some()
    }

    /// Waits, and says whether to stop instead of going on.
    fn rest(&self, long: Duration) -> bool {
        let since = Instant::now();
        while since.elapsed() < long && !self.quit() {
            std::thread::sleep(Duration::from_millis(50));
        }
        self.quit()
    }

    fn id(&self) -> usize {
        std::ptr::from_ref(self) as usize
    }

    /// Why this session ended the sync, if it did rather than the user.
    pub fn stopped(&self) -> Option<Stop> {
        self.stop.lock().clone()
    }
}

thread_local! {
    /// The sync this thread exports or fetches for.
    static SESSION: RefCell<Option<Arc<Session>>> = const { RefCell::new(None) };
}

/// Whether a file this thread's export needs cannot come, so the export has
/// to end. It hears of it where it asks about Cancel (`commands.rs`).
pub fn aborted() -> bool {
    SESSION.with_borrow(|session| session.as_ref().is_some_and(|session| session.stop.lock().is_some()))
}

/// Two paths with one of these are one file on most Macs' disks.
pub fn fold(path: &Path) -> String {
    use unicode_normalization::UnicodeNormalization as _;
    path.to_string_lossy().nfc().collect::<String>().to_lowercase()
}

/// The files that exports running now were promised, by `fold`, each at one
/// revision, with how many of them hold it.
static HELD: LazyLock<(Mutex<HashMap<String, (String, usize)>>, Condvar)> = LazyLock::new(Default::default);

/// Keeps every file of one selection as it is for as long as this lives.
#[derive(Debug)]
pub struct Hold(Vec<String>);

/// Takes `files`, each with its `tag`. `None` when another stick's sync holds
/// one of them at another revision: it waited for that to end, and the
/// caller's selection is old by now.
pub fn hold(files: Vec<(PathBuf, String)>, cancel: &AtomicBool) -> Result<Option<Hold>, Stop> {
    // One file under two spellings is held once.
    let files: HashMap<String, String> = files.into_iter().map(|(path, tag)| (fold(&path), tag)).collect();
    let mut held = HELD.0.lock();
    let taken = |held: &HashMap<String, (String, usize)>| files.iter().any(|(path, tag)| held.get(path).is_some_and(|(theirs, _)| theirs != tag));
    if taken(&held) {
        while taken(&held) {
            HELD.1.wait_for(&mut held, Duration::from_millis(100));
            if cancel.load(Ordering::Relaxed) {
                return Err(Stop::Cancelled);
            }
        }
        return Ok(None);
    }
    Ok(Some(Hold(files.into_iter().map(|(path, tag)| {
        held.entry(path.clone()).or_insert((tag, 0)).1 += 1;
        path
    }).collect())))
}

impl Drop for Hold {
    fn drop(&mut self) {
        rbl_export::fork_sources::leave();
        let mut held = HELD.0.lock();
        for path in &self.0 {
            if let Some(entry) = held.get_mut(path) {
                entry.1 -= 1;
                if entry.1 == 0 {
                    held.remove(path);
                }
            }
        }
        if held.is_empty() {
            *TAKEN.lock() = Taken::default();
            FILES.lock().clear();
            UNREADABLE.lock().clear();
            rbl_export::fork_sources::clear();
        }
        HELD.1.notify_all();
    }
}

/// Local path to the host file it stands for.
static FILES: LazyLock<Mutex<HashMap<PathBuf, HostFile>>> = LazyLock::new(Default::default);
/// What the exporters running now have taken from here.
#[derive(Default)]
struct Taken {
    /// What each reads at this moment, by its session.
    now: HashMap<usize, PathBuf>,
    /// In the order they were taken. One needed again comes again.
    all: Vec<PathBuf>,
    /// See `keep`.
    kept: HashSet<PathBuf>,
}
static TAKEN: LazyLock<Mutex<Taken>> = LazyLock::new(Default::default);

/// Takes copies away until `need` bytes and `SPARE` are free on the disk
/// `local` is on: first those no sync running now asked for, the least
/// recently used first, then those an exporter is done with. Says whether that
/// was enough.
fn make_room(local: &Path, need: u64) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Some(disk) = local.ancestors().find(|path| path.exists()) else { return true };
    let wanted = need.saturating_add(SPARE);
    let missing = || fs2::available_space(disk).map_or(0, |free| wanted.saturating_sub(free));
    if missing() == 0 {
        return true;
    }
    let mut unused = copies(&cache());
    // All held from here on, so none is asked for or taken up meanwhile.
    let (held, taken, files) = (HELD.0.lock(), TAKEN.lock(), FILES.lock());
    let device = std::fs::metadata(disk).map_or(0, |meta| meta.dev());
    let coming: HashSet<PathBuf> = files.iter().map(|(local, file)| partial(local, file)).collect();
    unused.retain(|copy| copy.device == device && copy.size > 0 && !held.contains_key(&fold(&copy.path)) && !coming.contains(&copy.path));
    for copy in unused {
        if missing() == 0 {
            return true;
        }
        let _ = std::fs::remove_file(&copy.path);
    }
    for path in &taken.all {
        if missing() == 0 {
            return true;
        }
        let Some(file) = files.get(path).filter(|_| !taken.kept.contains(path) && !taken.now.values().any(|now| now == path)) else { continue };
        if fresh(path, file) && std::fs::metadata(path).is_ok_and(|meta| meta.dev() == device) {
            let _ = placeholder(path, file);
        }
    }
    missing() == 0
}

/// Local paths of files the host has and could not read.
static UNREADABLE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

/// Whether the host itself could not read this file.
pub fn unreadable(local: &Path) -> bool {
    UNREADABLE.lock().contains(local)
}

/// Local paths being downloaded now, so two sticks fetch each file once.
static BUSY: LazyLock<(Mutex<HashSet<PathBuf>>, Condvar)> = LazyLock::new(Default::default);

struct Claim(PathBuf);
impl Claim {
    fn take(local: &Path, cancelled: &dyn Fn() -> bool) -> Result<Self, Stop> {
        let mut busy = BUSY.0.lock();
        while busy.contains(local) {
            BUSY.1.wait_for(&mut busy, Duration::from_millis(100));
            if cancelled() {
                return Err(Stop::Cancelled);
            }
        }
        busy.insert(local.to_path_buf());
        Ok(Self(local.to_path_buf()))
    }
}
impl Drop for Claim {
    fn drop(&mut self) {
        BUSY.0.lock().remove(&self.0);
        BUSY.1.notify_all();
    }
}

const MARK: &std::ffi::CStr = c"com.mimen.rbxport.revision";

/// On a whole copy, the host revision it was fetched at and the hash of the
/// bytes that came. On a half, how many came and their hash. It is kept on the
/// file itself, so the two can never come apart.
///
/// Nothing is flushed for it. After a power cut a copy can have its name, its
/// size and its mark, and a block of nothing inside. The hash finds that, and
/// the copy comes again.
#[allow(unsafe_code)]
fn mark(path: &Path, tag: &str) -> std::io::Result<()> {
    let path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))?;
    // SAFETY: both strings are NUL-terminated and the value is a live slice of the length given.
    let done = unsafe { libc::setxattr(path.as_ptr(), MARK.as_ptr(), tag.as_ptr().cast(), tag.len(), 0, 0) };
    if done == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[allow(unsafe_code)]
fn marked(path: &Path) -> Option<String> {
    let path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str())).ok()?;
    let mut value = [0_u8; 256];
    // SAFETY: the buffer is as long as the length given.
    let length = unsafe { libc::getxattr(path.as_ptr(), MARK.as_ptr(), value.as_mut_ptr().cast(), value.len(), 0, 0) };
    String::from_utf8(value.get(..usize::try_from(length).ok()?)?.to_vec()).ok()
}

/// The cached copy claims to be the host's file at that revision, and is readable.
/// Up to version 1.14.1 the host's size and date were all a copy had to say so.
pub fn fresh(local: &Path, file: &HostFile) -> bool {
    std::fs::metadata(local).is_ok_and(|meta| meta.is_file() && meta.len() == file.size && meta.permissions().mode() & 0o400 != 0
        && marked(local).map_or_else(|| super::usb::modified_ns(&meta) == file.modified_ns, |mark| mark.split_once(' ').is_some_and(|(revision, _)| revision == tag(&file.revision()))))
}

/// Copies this run of the app has fetched or read through, with their marks.
static SOUND: LazyLock<Mutex<HashMap<PathBuf, String>>> = LazyLock::new(Default::default);

fn known_sound(local: &Path) -> bool {
    marked(local).is_some_and(|mark| SOUND.lock().get(local) == Some(&mark))
}

/// Whether a fresh copy still has the bytes that came. It is read once for each
/// run of the app, right before the exporter reads it too.
fn sound(local: &Path, quit: impl Fn() -> bool) -> Result<bool, Stop> {
    use std::io::Read as _;
    if known_sound(local) {
        return Ok(true);
    }
    let Some(mark) = marked(local) else { return Ok(false) };
    let Ok(mut copy) = std::fs::File::open(local) else { return Ok(false) };
    let (mut hash, mut some) = (blake3::Hasher::new(), vec![0; 1024 * 1024]);
    loop {
        if quit() {
            return Err(Stop::Cancelled);
        }
        match copy.read(&mut some) {
            Ok(0) => break,
            Ok(n) => { hash.update(&some[..n]); }
            Err(_) => return Ok(false),
        }
    }
    let same = mark.split_once(' ').is_some_and(|(_, theirs)| theirs == hash.finalize().to_hex().as_str());
    if same {
        SOUND.lock().insert(local.to_path_buf(), mark);
    }
    Ok(same)
}

/// What has come of a file so far.
#[derive(Default)]
struct Half {
    have: u64,
    hash: blake3::Hasher,
    /// It is as long as the file, and has no mark. The host can say whether it is the file.
    unproven: bool,
}

/// How much may come before a half is marked again. As much may have to come twice.
const VOUCH: u64 = 256 * 1024;

impl Half {
    /// What `part` holds of a file of `size`, as far as its mark vouches for it.
    fn found(part: &Path, size: u64) -> Self {
        let sound = || {
            let mark = marked(part);
            let (have, theirs) = match &mark {
                Some(mark) => mark.split_once(' ').and_then(|(have, hash)| Some((have.parse().ok()?, Some(hash))))?,
                None => (size, None),
            };
            let mut half = Self { have, hash: blake3::Hasher::new(), unproven: theirs.is_none() };
            let read = std::io::copy(&mut std::io::Read::take(std::fs::File::open(part).ok()?, have), &mut half.hash).ok()?;
            (read == have && theirs.is_none_or(|theirs| half.hash.finalize().to_hex().as_str() == theirs)).then_some(half)
        };
        sound().unwrap_or_default()
    }

    /// Without the mark, all of it comes again, which is no error.
    fn vouch(&self, part: &Path) {
        let _ = mark(part, &format!("{} {}", self.have, self.hash.finalize().to_hex()));
    }
}

fn stamp(path: &Path, file: &HostFile) -> std::io::Result<()> {
    let (seconds, nanos) = (file.modified_ns.div_euclid(1_000_000_000), file.modified_ns.rem_euclid(1_000_000_000));
    filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(seconds, u32::try_from(nanos).unwrap_or(0)))
}

/// Something for the exporter to see until the file is here: its size and
/// time are the host's, and nobody can open it. It appears whole, and one
/// that is already right stays, since another stick's sync may be looking.
fn placeholder(local: &Path, file: &HostFile) -> std::io::Result<()> {
    if std::fs::metadata(local).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o777 == 0
        && meta.len() == file.size && super::usb::modified_ns(&meta) == file.modified_ns) {
        return Ok(());
    }
    if let Some(dir) = local.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let made = partial(local, file).with_extension("hold");
    // One left by a sync that was killed cannot be opened.
    let _ = std::fs::remove_file(&made);
    std::fs::File::create(&made)?.set_len(file.size)?;
    stamp(&made, file)?;
    std::fs::set_permissions(&made, std::fs::Permissions::from_mode(0o000))?;
    std::fs::rename(&made, local)
}

/// Registers `files` with the exporter, each at `local(path)` and as of `revision(file)`.
pub fn register(files: &[HostFile], cancel: &AtomicBool, local: impl Fn(&Path) -> PathBuf, revision: impl Fn(&HostFile) -> FileRevision) -> Result<(), Stop> {
    if let Some(file) = files.first() {
        make_room(&local(&file.path), 0);
    }
    let fetch: rbl_export::fork_sources::Fetch = Arc::new(|path| {
        SESSION.with_borrow(Clone::clone).map_or(Ok(()), |session| {
            get(&session, path, true).map_err(|stop| std::io::Error::new(std::io::ErrorKind::Interrupted, stop.into_error().message))
        })
    });
    for file in files {
        if cancel.load(Ordering::Relaxed) {
            return Err(Stop::Cancelled);
        }
        let path = local(&file.path);
        let _claim = Claim::take(&path, &|| cancel.load(Ordering::Relaxed))?;
        if !fresh(&path, file) {
            placeholder(&path, file).map_err(|e| Stop::Failed(AppError::internal(format!("Could not prepare this Mac's copy of {}: {e}", file.path.display()))))?;
        }
        FILES.lock().insert(path.clone(), file.clone());
        UNREADABLE.lock().remove(&path);
        rbl_export::fork_sources::register(path, file.path.clone(), revision(file), file.probe.clone(), Arc::clone(&fetch));
    }
    Ok(())
}

/// Keeps these songs here, once they have come, until the sync is over. The exporter asks for
/// them all, and only then opens each to see whether it is there, without asking again.
pub fn keep(songs: &[PathBuf]) {
    TAKEN.lock().kept.extend(songs.iter().cloned());
}

/// Makes `local` the host's file, downloading what is missing of it.
/// `needed` is the exporter's own wait: it shows on the screen, and a file
/// that cannot come ends the sync. One fetched ahead just is not here yet.
fn get(session: &Session, local: &Path, needed: bool) -> Result<(), Stop> {
    let Some(file) = FILES.lock().get(local).cloned() else { return Ok(()) };
    if needed {
        // Said before looking, so it is not taken away between the look and the read.
        let mut taken = TAKEN.lock();
        taken.now.insert(session.id(), local.to_path_buf());
        if file.size >= SMALL && !taken.all.iter().any(|path| path == local) {
            taken.all.push(local.to_path_buf());
        }
    }
    if fresh(local, &file) && known_sound(local) {
        return Ok(());
    }
    // Before the first byte is written, the exporter reads every song's analysis and takes note of what it cannot read.
    // Once the sync is to end, by Cancel or because the host went away, it still comes by with each that is left, and
    // each would wait until it first looks. That was minutes with a few hundred songs.
    if session.quit() {
        return Err(Stop::Cancelled);
    }
    let since = Instant::now();
    let _claim = Claim::take(local, &|| session.quit())?;
    if fresh(local, &file) {
        if marked(local).is_none() {
            // `download` asks the host about it, and marks it.
            let part = partial(local, &file);
            let _ = std::fs::remove_file(&part);
            let _ = std::fs::hard_link(local, part);
        } else if sound(local, || session.quit())? {
            return Ok(());
        } else {
            tracing::warn!(path = %local.display(), "a copy of the host's file was damaged here, and is fetched again");
        }
        // Nobody may read it meanwhile.
        placeholder(local, &file).map_err(|e| Stop::Failed(AppError::internal(e.to_string())))?;
    }
    let outcome = tauri::async_runtime::block_on(download(session, &file, local, needed, since));
    if let Err(stop @ (Stop::Changed(_) | Stop::Failed(_))) = &outcome {
        if needed {
            session.stop.lock().get_or_insert_with(|| stop.clone());
        }
    }
    outcome
}

fn partial(local: &Path, file: &HostFile) -> PathBuf {
    let name = blake3::hash(local.as_os_str().as_encoded_bytes()).to_hex();
    let tagged = tag(&file.revision());
    local.with_file_name(format!(".{}.{tagged}.part", &name.as_str()[..16]))
}

/// What one try at a file came to.
enum Try {
    Done,
    /// The connection failed; whatever arrived is kept.
    Dropped,
    /// The host answered, and then sent nothing.
    Silent,
    /// The host is there and has the file, and could not read it, or no further than it got.
    Unreadable,
}

/// How often in a row the host may fail to read a file before it counts as unreadable.
const READS: usize = 3;

async fn download(session: &Session, file: &HostFile, local: &Path, shown: bool, since: Instant) -> Result<(), Stop> {
    let full = AtomicBool::new(false);
    let here = |e: &std::io::Error| Stop::Failed(if e.raw_os_error() == Some(libc::ENOSPC) {
        full.store(true, Ordering::Relaxed);
        AppError::new(ErrorKind::Internal, format!("This Mac's own disk is too full to hold the songs coming from {}. Free some space and sync again.", session.host.short()))
    } else {
        AppError::internal(format!("Could not keep a file from the library's Mac: {e}"))
    });
    let part = partial(local, file);
    let title = file.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let mut said = Instant::now();
    let mut say = |title: &str, now: bool| {
        if shown && (now || said.elapsed() > Duration::from_millis(250)) {
            said = Instant::now();
            (session.tell)(&Waiting {
                title,
                bytes_done: session.bytes.load(Ordering::Relaxed),
                bytes_total: session.expected.load(Ordering::Relaxed).max(session.bytes.load(Ordering::Relaxed)),
                started: session.started,
            });
        }
    };
    let (mut unread, mut filled) = (0, 0);
    let mut silent;
    let mut half = Half::found(&part, file.size);
    make_room(local, file.size);
    loop {
        if !(session.stick)() {
            return Err(Stop::Failed(AppError::new(ErrorKind::NotFound, "The USB was disconnected during the sync.")));
        }
        let tried = attempt(session, file, &part, &mut half, &here, &mut || say(&title, false)).await;
        // Something else took the last of the disk meanwhile.
        if tried.is_err() && full.swap(false, Ordering::Relaxed) && filled < READS {
            filled += 1;
            make_room(local, file.size);
            continue;
        }
        match tried? {
            Try::Done => break,
            Try::Unreadable => {
                silent = false;
                unread += 1;
                if unread == READS {
                    // The placeholder stays: a file that is there and cannot be opened is what the
                    // exporter would meet on the host, and it says so instead of leaving the song out.
                    let _ = std::fs::remove_file(&part);
                    FILES.lock().remove(local);
                    UNREADABLE.lock().insert(local.to_path_buf());
                    return Ok(());
                }
            }
            Try::Dropped => (silent, unread) = (false, 0),
            Try::Silent => (silent, unread) = (true, 0),
        }
        // From when this file was first wanted: the exporter may have asked for nothing for minutes.
        if (*session.heard.lock()).max(since).elapsed() > session.host.waits.patience {
            return Err(Stop::Failed(if silent { session.host.withholds(&title) } else { session.host.gone() }));
        }
        say(&format!("Waiting for {} to answer", session.host.short()), true);
        unless_cancelled(&|| session.quit(), tokio::time::sleep(Duration::from_millis(500))).await?;
    }
    stamp(&part, file).map_err(|e| here(&e))?;
    let vouched = format!("{} {}", tag(&file.revision()), half.hash.finalize().to_hex());
    mark(&part, &vouched).map_err(|e| here(&e))?;
    std::fs::rename(&part, local).map_err(|e| here(&e))?;
    SOUND.lock().insert(local.to_path_buf(), vouched);
    Ok(())
}

async fn attempt(session: &Session, file: &HostFile, part: &Path, half: &mut Half, here: &(impl Fn(&std::io::Error) -> Stop + Sync), moved: &mut (impl FnMut() + Send)) -> Result<Try, Stop> {
    // What a full disk did not take was counted all the same.
    if std::fs::metadata(part).map_or(0, |meta| meta.len()) < half.have || half.have > file.size {
        *half = Half::found(part, file.size);
    }
    if half.have > file.size {
        *half = Half::default();
    }
    let revision = tag(&file.revision());
    let ask = |method| session.host.request(method, "/usb/file").map(|r| r.query(&[("path", &*file.path.to_string_lossy()), ("rev", revision.as_str())])).map_err(Stop::Failed);
    let changed = || Stop::Changed(file.path.clone());
    // Any answer that is not the file.
    let other = |status: StatusCode| match status {
        // 404: gone since it was listed, or listed by an app that has restarted since. A new selection tells.
        StatusCode::NOT_FOUND | StatusCode::PRECONDITION_FAILED | StatusCode::RANGE_NOT_SATISFIABLE => Err(changed()),
        status if status.is_server_error() => Ok(Some(Try::Unreadable)),
        _ => Ok(None),
    };
    if half.unproven {
        match unless_cancelled(&|| session.quit(), tokio::time::timeout(session.host.waits.silent, ask(reqwest::Method::HEAD)?.query(&[("hash", "1")]).send())).await? {
            Ok(Ok(answer)) if answer.status().is_success() && answer.headers().get(HASH).is_some_and(|theirs| theirs.as_bytes() == half.hash.finalize().to_hex().as_bytes()) => return Ok(Try::Done),
            Ok(Err(_)) => return Ok(Try::Dropped),
            // Other bytes, or a host that cannot say: an older one, or one that takes too long. The file comes again.
            _ => *half = Half::default(),
        }
    }
    let mut verified_on_get = false;
    if half.have < file.size || file.size == 0 {
        let asked = ask(reqwest::Method::GET)?.header("range", format!("bytes={}-", half.have));
        let asked = if file.size == 0 { ask(reqwest::Method::GET)? } else { asked };
        let Ok(Ok(mut response)) = unless_cancelled(&|| session.quit(), tokio::time::timeout(session.host.waits.silent, asked.send())).await? else { return Ok(Try::Dropped) };
        match response.status() {
            StatusCode::OK => {
                *half = Half::default();
                verified_on_get = response.headers().get("x-rbxport-rev-verified").is_some();
            }
            StatusCode::PARTIAL_CONTENT => {}
            status => {
                if let Some(outcome) = other(status)? {
                    return Ok(outcome);
                }
                let body = response.bytes().await.unwrap_or_default();
                return Err(Stop::Failed(refusal(&serde_json::from_slice(&body).unwrap_or(Value::Null), &session.host.name)));
            }
        }
        let mut arriving = false;
        let mut file_out = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(part).map_err(|e| here(&e))?;
        // Past what is vouched for, a half may hold anything.
        file_out.set_len(half.have).and_then(|()| std::io::Seek::seek(&mut file_out, std::io::SeekFrom::End(0))).map_err(|e| here(&e))?;
        let mut out = std::io::BufWriter::with_capacity(256 * 1024, file_out);
        let (mut checked, mut vouched) = (Instant::now(), half.have);
        let ended = async {
            loop {
                let chunk = match unless_cancelled(&|| session.quit(), tokio::time::timeout(session.host.waits.silent, response.chunk())).await? {
                    Ok(Ok(Some(chunk))) => chunk,
                    Ok(Ok(None)) => return Ok(Try::Done),
                    Ok(Err(_)) | Err(_) if arriving => return Ok(Try::Dropped),
                    // It broke off where it did the last time. With the network shown to be fine, that is
                    // the host unable to read on. Otherwise it is the network.
                    Ok(Err(_)) => return Ok(if unless_cancelled(&|| session.quit(), session.host.alive()).await? { Try::Unreadable } else { Try::Dropped }),
                    Err(_) => return Ok(Try::Silent),
                };
                arriving = true;
                out.write_all(&chunk).map_err(|e| here(&e))?;
                half.hash.update(&chunk);
                half.have += chunk.len() as u64;
                if half.have - vouched >= VOUCH {
                    vouched = half.have;
                    out.flush().map_err(|e| here(&e))?;
                    half.vouch(part);
                }
                session.bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                *session.heard.lock() = Instant::now();
                moved();
                if checked.elapsed() > Duration::from_secs(1) {
                    checked = Instant::now();
                    if !(session.stick)() {
                        return Err(Stop::Failed(AppError::new(ErrorKind::NotFound, "The USB was disconnected during the sync.")));
                    }
                }
            }
        }.await;
        // However it ended, the next try goes on from here.
        out.flush().map_err(|e| here(&e))?;
        half.vouch(part);
        match ended? {
            Try::Done => {}
            broken => return Ok(broken),
        }
        if half.have != file.size {
            return if half.have > file.size { Err(changed()) } else { Ok(Try::Dropped) };
        }
        if verified_on_get {
            return Ok(Try::Done);
        }
    }
    // An edit in place while the bytes were on their way.
    let Ok(Ok(still)) = unless_cancelled(&|| session.quit(), tokio::time::timeout(session.host.waits.silent, ask(reqwest::Method::HEAD)?.send())).await? else { return Ok(Try::Dropped) };
    if still.status().is_success() {
        return Ok(Try::Done);
    }
    match other(still.status()) {
        Ok(Some(outcome)) => Ok(outcome),
        Ok(None) => Err(Stop::Failed(refusal(&Value::Null, &session.host.name))),
        Err(stop) => {
            let _ = std::fs::remove_file(part);
            Err(stop)
        }
    }
}

/// Runs `export` with its sources fetched on demand, and `ahead` before that.
pub fn exporting<T>(session: &Arc<Session>, ahead: Vec<PathBuf>, export: impl FnOnce() -> T) -> T {
    let expected: u64 = {
        let files = FILES.lock();
        ahead.iter().filter_map(|path| files.get(path).filter(|file| !fresh(path, file))).map(|file| file.size).sum()
    };
    session.expected.store(expected, Ordering::Relaxed);
    let queue = Mutex::new(ahead.into_iter());
    std::thread::scope(|scope| {
        for _ in 0..AHEAD - 1 {
            scope.spawn(|| loop {
                let next = queue.lock().next();
                let Some(path) = next else { return };
                // On a full disk nothing comes ahead until the exporter is done with something.
                let size = FILES.lock().get(&path).map_or(0, |file| file.size);
                while !make_room(&path, size) {
                    if session.rest(Duration::from_secs(2)) { return }
                }
                if session.over.load(Ordering::Relaxed) || get(session, &path, false).is_err() {
                    return;
                }
            });
        }
        scope.spawn(|| while !session.rest(session.host.waits.word) {
            // An older host does not know the address, and goes to sleep as before.
            let _ = tauri::async_runtime::block_on(unless_cancelled(&|| session.quit(), session.host.answers("/usb/awake")));
        });
        SESSION.set(Some(Arc::clone(session)));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(export));
        SESSION.set(None);
        TAKEN.lock().now.remove(&session.id());
        session.over.store(true, Ordering::Relaxed);
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// Takes the least recently used copies out of the cache until it fits, unless
/// another stick's sync is using it: the last one to end does it.
pub fn prune() {
    prune_within(CACHE_LIMIT);
}

fn prune_within(limit: u64) {
    // Reading the folders takes longest, and keeps nobody waiting.
    let copies = copies(&cache());
    // Held from here on, so none begins meanwhile.
    let held = HELD.0.lock();
    if held.is_empty() {
        prune_to(copies, limit);
    }
}

/// `copies` with the least recently used first.
fn prune_to(copies: Vec<Copy>, limit: u64) {
    let mut total: u64 = copies.iter().map(|copy| copy.size).sum();
    for copy in copies {
        if total <= limit {
            break;
        }
        if std::fs::remove_file(&copy.path).is_ok() {
            total = total.saturating_sub(copy.size);
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Copy {
    used: i64,
    /// What it takes up. A placeholder takes nothing.
    size: u64,
    path: PathBuf,
    device: u64,
}

/// What `cache` holds, the least recently used first.
fn copies(cache: &Path) -> Vec<Copy> {
    use std::os::unix::fs::MetadataExt as _;
    let mut held = Vec::new();
    let mut folders = vec![cache.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                folders.push(entry.path());
            } else {
                held.push(Copy { used: meta.atime().max(meta.ctime()), size: meta.blocks() * 512, path: entry.path(), device: meta.dev() });
            }
        }
    }
    held.sort();
    held
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub mod tests {
    use super::*;
    use std::io::Read as _;

    /// A host that serves one file and can be told to misbehave.
    struct Fake {
        base: String,
        asked: Arc<Mutex<Vec<String>>>,
    }

    /// `answer` gets the request head and the socket, once per connection.
    fn fake(answer: impl Fn(&str, &mut std::net::TcpStream, usize) + Send + Sync + 'static) -> Fake {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (log, answer) = (Arc::clone(&asked), Arc::new(answer));
        std::thread::spawn(move || for (n, socket) in listener.incoming().enumerate() {
            let (mut socket, log, answer) = (socket.unwrap(), Arc::clone(&log), Arc::clone(&answer));
            std::thread::spawn(move || {
                let mut head = [0_u8; 4096];
                let read = socket.read(&mut head).unwrap_or(0);
                let head = String::from_utf8_lossy(&head[..read]).into_owned();
                log.lock().push(head.clone());
                answer(&head, &mut socket, n);
            });
        });
        Fake { base, asked }
    }

    fn respond(socket: &mut std::net::TcpStream, status: &str, length: usize, body: &[u8]) {
        let _ = socket.write_all(format!("HTTP/1.1 {status}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n").as_bytes());
        let _ = socket.write_all(body);
    }

    fn from(head: &str) -> usize {
        head.lines().find_map(|l| l.strip_prefix("range: bytes=")).and_then(|r| r.trim_end_matches('-').parse().ok()).unwrap_or(0)
    }

    fn session(base: &str) -> Arc<Session> {
        let host = Host { base: base.into(), name: "m5.example.ts.net".into(), token: "t".into(), version: "v".into(), waits: Waits::default() };
        Session::new(host, Arc::default(), Box::new(|| true), Box::new(|_| {}))
    }

    fn song(dir: &Path, size: usize) -> (PathBuf, HostFile) {
        let local = dir.join("Music/a.mp3");
        let revision = FileRevision { size: size as u64, modified: 1_700_000_000_000_000_005, changed: Some(7), identity: Some((1, 2)) };
        let file = HostFile { path: "/host/Music/a.mp3".into(), size: size as u64, modified_ns: 1_700_000_000_000_000_005, revision: Some(revision), probe: None };
        // Never let go, so no other test's end clears what this one registered.
        std::mem::forget(hold(vec![(local.clone(), tag(&file.revision()))], &AtomicBool::new(false)).unwrap());
        register(&[file.clone()], &AtomicBool::new(false), |_| local.clone(), HostFile::revision).unwrap();
        (local, file)
    }

    #[test]
    fn a_song_stands_in_unreadable_until_it_is_fetched() {
        let bytes: Vec<u8> = (0..200_000_u32).map(|n| n as u8).collect();
        let sent = bytes.clone();
        let host = fake(move |head, socket, _| if head.starts_with("HEAD") { respond(socket, "200 OK", sent.len(), b"") } else { respond(socket, "206 Partial Content", sent.len(), &sent) });
        let dir = tempfile::tempdir().unwrap();
        let (local, file) = song(dir.path(), bytes.len());
        assert_eq!(std::fs::metadata(&local).unwrap().len(), file.size, "the exporter sees its size");
        assert!(std::fs::read(&local).is_err(), "and cannot copy zeros");
        let session = session(&host.base);
        get(&session, &local, true).unwrap();
        assert_eq!(std::fs::read(&local).unwrap(), bytes);
        assert!(fresh(&local, &file));
        get(&session, &local, true).unwrap();
        assert_eq!(host.asked.lock().iter().filter(|head| head.starts_with("GET")).count(), 1, "not fetched again");
        let replaced = HostFile { revision: Some(FileRevision { changed: Some(8), ..file.revision() }), ..file.clone() };
        assert!(!fresh(&local, &replaced), "same size and date, changed since");
        assert_eq!(std::fs::read_dir(local.parent().unwrap()).unwrap().count(), 1, "nothing partial left");
    }

    #[test]
    fn a_dropped_connection_goes_on_where_it_stopped() {
        let bytes: Vec<u8> = (0..500_000_u32).map(|n| (n / 7) as u8).collect();
        let sent = bytes.clone();
        let host = fake(move |head, socket, n| {
            let at = from(head);
            if head.starts_with("HEAD") { return respond(socket, "200 OK", sent.len(), b"") }
            // The first two connections break part-way.
            let end = if n < 2 { (at + 150_000).min(sent.len()) } else { sent.len() };
            respond(socket, "206 Partial Content", sent.len() - at, &sent[at..end]);
        });
        let dir = tempfile::tempdir().unwrap();
        let (local, _) = song(dir.path(), bytes.len());
        get(&session(&host.base), &local, true).unwrap();
        assert_eq!(std::fs::read(&local).unwrap(), bytes);
        let starts: Vec<usize> = host.asked.lock().iter().filter(|h| h.starts_with("GET")).map(|h| from(h)).collect();
        assert_eq!(starts, [0, 150_000, 300_000]);
    }

    #[test]
    fn cancel_works_while_the_host_is_silent() {
        let host = fake(|_, socket, _| {
            respond(socket, "206 Partial Content", 1_000_000, &[7; 1000]);
            std::thread::sleep(Duration::from_secs(20));
        });
        let dir = tempfile::tempdir().unwrap();
        let (local, _) = song(dir.path(), 1_000_000);
        let session = session(&host.base);
        let cancel = Arc::clone(&session.cancel);
        let clock = Instant::now();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            cancel.store(true, Ordering::Relaxed);
        });
        assert!(matches!(get(&session, &local, true), Err(Stop::Cancelled)));
        assert!(clock.elapsed() < Duration::from_secs(2), "{:?}", clock.elapsed());
        assert!(session.stopped().is_none(), "the user's own cancel");
    }

    #[test]
    fn once_the_sync_is_to_end_no_file_is_waited_for() {
        for by_cancel in [true, false] {
            let host = fake(|_, _, _| std::thread::sleep(Duration::from_secs(20)));
            let dir = tempfile::tempdir().unwrap();
            let (_, file) = song(dir.path(), 10);
            let files: Vec<HostFile> = (0..40).map(|n| HostFile { path: format!("/host/{n}.EXT").into(), ..file.clone() }).collect();
            let here = |path: &Path| dir.path().join(path.strip_prefix("/host").unwrap());
            register(&files, &AtomicBool::new(false), here, HostFile::revision).unwrap();
            let session = session(&host.base);
            if by_cancel {
                session.cancel.store(true, Ordering::Relaxed);
            } else {
                *session.stop.lock() = Some(Stop::Failed(session.host.gone()));
            }
            let clock = Instant::now();
            for file in &files {
                assert!(matches!(get(&session, &here(&file.path), true), Err(Stop::Cancelled)));
            }
            assert!(clock.elapsed() < Duration::from_secs(1), "{by_cancel}: {:?}", clock.elapsed());
            assert!(host.asked.lock().is_empty(), "and the host is not asked");
            assert_eq!(session.stopped().is_some(), !by_cancel, "what ended it stays what ended it");
        }
    }

    #[test]
    fn a_song_edited_meanwhile_ends_the_try_and_is_never_kept() {
        for on_get in [true, false] {
            let host = fake(move |head, socket, _| if head.starts_with("HEAD") || on_get {
                respond(socket, "412 Precondition Failed", 0, b"");
            } else {
                respond(socket, "206 Partial Content", 10, &[1; 10]);
            });
            let dir = tempfile::tempdir().unwrap();
            let (local, _) = song(dir.path(), 10);
            let session = session(&host.base);
            assert!(matches!(get(&session, &local, true), Err(Stop::Changed(_))));
            assert!(matches!(session.stopped(), Some(Stop::Changed(path)) if path.ends_with("a.mp3")));
            assert!(std::fs::read(&local).is_err());
        }
    }

    #[test]
    fn a_song_the_host_no_longer_serves_needs_another_selection() {
        // Deleted since it was listed, or listed to an app that has restarted: only the host knows which.
        for on_get in [true, false] {
            let host = fake(move |head, socket, _| if on_get || head.starts_with("HEAD") {
                respond(socket, "404 Not Found", 0, b"");
            } else {
                respond(socket, "206 Partial Content", 10, &[1; 10]);
            });
            let dir = tempfile::tempdir().unwrap();
            let (local, _) = song(dir.path(), 10);
            assert!(matches!(get(&session(&host.base), &local, true), Err(Stop::Changed(_))), "not that the song is gone");
            assert!(local.exists());
        }
    }

    #[test]
    fn a_song_the_host_cannot_read_is_there_and_unreadable_here_too() {
        for on_get in [true, false] {
            let host = fake(move |head, socket, _| if on_get || head.starts_with("HEAD") {
                respond(socket, "500 Internal Server Error", 0, b"");
            } else {
                respond(socket, "206 Partial Content", 10, &[1; 10]);
            });
            let dir = tempfile::tempdir().unwrap();
            let (local, _) = song(dir.path(), 10);
            get(&session(&host.base), &local, true).unwrap();
            assert_eq!(std::fs::metadata(&local).unwrap().len(), 10, "not missing");
            assert_eq!(std::fs::File::open(&local).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn a_long_quiet_time_before_a_song_is_not_a_silent_host() {
        let host = fake(|head, socket, n| {
            if n == 0 { return; }
            if head.starts_with("HEAD") { respond(socket, "200 OK", 10, b"") } else { respond(socket, "206 Partial Content", 10, &[1; 10]) }
        });
        let dir = tempfile::tempdir().unwrap();
        let (local, _) = song(dir.path(), 10);
        let session = session(&host.base);
        *session.heard.lock() = Instant::now().checked_sub(PATIENCE * 2).unwrap();
        get(&session, &local, true).unwrap();
        assert_eq!(std::fs::read(&local).unwrap(), [1; 10]);
    }

    #[test]
    fn a_song_fetched_ahead_that_cannot_come_does_not_end_the_sync() {
        let host = fake(|_, socket, _| respond(socket, "412 Precondition Failed", 0, b""));
        let dir = tempfile::tempdir().unwrap();
        let (local, _) = song(dir.path(), 10);
        let session = session(&host.base);
        assert!(get(&session, &local, false).is_err() && session.stopped().is_none());
        assert!(get(&session, &local, true).is_err() && session.stopped().is_some());
        assert!(!session.cancel.load(Ordering::Relaxed), "Cancel is the user's alone");
    }

    #[test]
    fn two_sticks_share_a_song_only_at_one_revision() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        let go = AtomicBool::new(false);
        let first = hold(vec![(a.clone(), "1".into())], &go).unwrap().unwrap();
        let second = hold(vec![(a.clone(), "1".into()), (b, "1".into())], &go).unwrap().unwrap();
        assert!(matches!(hold(vec![(a.clone(), "2".into())], &AtomicBool::new(true)), Err(Stop::Cancelled)));
        let waiting = std::thread::spawn({ let a = a.clone(); move || hold(vec![(a, "2".into())], &AtomicBool::new(false)).unwrap().is_none() });
        drop(first);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waiting.is_finished(), "the other stick still reads it");
        drop(second);
        assert!(waiting.join().unwrap(), "and then the selection is asked for again");
        assert!(hold(vec![(a, "2".into())], &go).unwrap().is_some());
    }

    #[test]
    fn a_placeholder_that_is_right_is_left_alone() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (local, file) = song(dir.path(), 10);
        let node = std::fs::metadata(&local).unwrap().ino();
        register(&[file.clone()], &AtomicBool::new(false), |_| local.clone(), HostFile::revision).unwrap();
        assert_eq!(std::fs::metadata(&local).unwrap().ino(), node);
        register(&[HostFile { size: 11, revision: None, ..file }], &AtomicBool::new(false), |_| local.clone(), HostFile::revision).unwrap();
        assert_eq!(std::fs::metadata(&local).unwrap().len(), 11);
    }

    fn quick() -> Waits { Waits { silent: Duration::from_millis(200), patience: Duration::from_secs(1), word: Duration::from_millis(200) } }

    /// As after this app, or this Mac, has stopped and started again.
    pub fn restarted() { SOUND.lock().clear(); }

    /// The copies under `cache` that were read through or fetched since the last `restarted`.
    pub fn looked_at(cache: &Path) -> Vec<PathBuf> {
        SOUND.lock().keys().filter_map(|path| path.strip_prefix(cache).ok().map(Path::to_path_buf)).collect()
    }

    /// Leaves `path` as version 1.14.1 did: the host's size and date, and no mark.
    #[allow(unsafe_code)]
    pub fn unmark(path: &Path) {
        let path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: both strings end in a nul and outlive the call.
        assert_eq!(unsafe { libc::removexattr(path.as_ptr(), MARK.as_ptr(), 0) }, 0);
    }

    /// Loses a block of `path` at `at`, as a power cut can: same size, same date, same marks.
    pub fn spoil(path: &Path, at: u64) {
        use std::io::Seek as _;
        let time = filetime::FileTime::from_last_modification_time(&std::fs::metadata(path).unwrap());
        let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.seek(std::io::SeekFrom::Start(at)).unwrap();
        file.write_all(&[0; 4096]).unwrap();
        filetime::set_file_mtime(path, time).unwrap();
    }

    /// Whether `work` ends in time. It goes on by itself if it does not.
    fn ends<T: Send + 'static>(limit: Duration, work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let (say, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || say.send(work()));
        said.recv_timeout(limit).ok()
    }

    #[test]
    fn a_host_that_answers_and_then_sends_nothing_is_not_waited_for_forever() {
        let host = fake(|_, socket, _| {
            respond(socket, "206 Partial Content", 1000, &[]);
            std::thread::sleep(Duration::from_secs(30));
        });
        let dir = tempfile::tempdir().unwrap();
        let (local, _) = song(dir.path(), 1000);
        let mut session = session(&host.base);
        Arc::get_mut(&mut session).unwrap().host.waits = quick();
        let stop = ends(Duration::from_secs(10), move || get(&session, &local, true)).expect("it hangs").unwrap_err();
        let said = stop.into_error().message;
        assert!(said.contains("a.mp3") && said.contains("m5"), "{said}");
    }

    #[test]
    fn cancel_works_while_another_stick_downloads_the_same_song() {
        let dir = tempfile::tempdir().unwrap();
        let (local, file) = song(dir.path(), 10);
        let _theirs = Claim::take(&local, &|| false).unwrap();
        let mine = local.clone();
        let stop = ends(Duration::from_secs(2), move || register(&[file], &AtomicBool::new(true), |_| mine.clone(), HostFile::revision)).expect("it hangs");
        assert!(matches!(stop, Err(Stop::Cancelled)));
    }

    #[test]
    fn the_host_hears_that_it_is_still_needed_while_a_song_is_written() {
        let host = fake(|_, socket, _| respond(socket, "204 No Content", 0, b""));
        let mut session = session(&host.base);
        Arc::get_mut(&mut session).unwrap().host.waits = quick();
        exporting(&session, vec![], || std::thread::sleep(Duration::from_millis(700)));
        let heard = host.asked.lock().iter().filter(|head| head.starts_with("GET /usb/awake")).count();
        assert!(heard >= 2, "{heard}");
    }

    #[test]
    fn tidying_the_cache_takes_nothing_from_a_sync_that_begins_meanwhile() {
        let host = fake(|head, socket, _| if head.starts_with("HEAD") { respond(socket, "200 OK", 10, b"") } else { respond(socket, "206 Partial Content", 10, &[1; 10]) });
        let ours = cache().join(format!("tidy-{}.ts.net", uuid::Uuid::new_v4()));
        let (local, _) = song(&ours, 10);
        let over = Arc::new(AtomicBool::new(false));
        // As after one sync, again and again, and as if nothing may be kept.
        let tidying = std::thread::spawn({ let over = Arc::clone(&over); move || while !over.load(Ordering::Relaxed) { prune_within(0) } });
        for _ in 0..20 {
            get(&session(&host.base), &local, true).unwrap();
            assert_eq!(std::fs::read(&local).unwrap(), [1; 10]);
            std::thread::sleep(Duration::from_millis(10));
        }
        over.store(true, Ordering::Relaxed);
        tidying.join().unwrap();
        let _ = std::fs::remove_dir_all(ours);
    }

    #[test]
    fn cancel_works_while_a_large_selection_is_prepared() {
        let dir = tempfile::tempdir().unwrap();
        let (_, file) = song(dir.path(), 10);
        let files: Vec<HostFile> = (0..500).map(|n| HostFile { path: format!("/host/{n}.mp3").into(), ..file.clone() }).collect();
        let stop = register(&files, &AtomicBool::new(true), |path| dir.path().join(path.strip_prefix("/host").unwrap()), HostFile::revision);
        let made = std::fs::read_dir(dir.path()).unwrap().count();
        assert!(matches!(stop, Err(Stop::Cancelled)) && made < 10, "{made} files prepared after Cancel");
    }

    #[test]
    fn a_long_answer_that_is_still_coming_is_not_a_silent_host() {
        let host = fake(|head, socket, _| {
            // The line is full of the answer, and nothing else gets through.
            if head.starts_with("GET /version") { return std::thread::sleep(Duration::from_secs(20)) }
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 30\r\nconnection: close\r\n\r\n");
            for n in 0..30 {
                std::thread::sleep(Duration::from_millis(100));
                let _ = socket.write_all(if n == 29 { b"7" } else { b" " });
            }
        });
        let mut host = session(&host.base).host.clone();
        host.waits = quick();
        let came = ends(Duration::from_secs(15), move || host.post::<u32>("/x", &(), &AtomicBool::new(false))).expect("it hangs");
        assert!(matches!(came, Ok(7)), "{:?}", came.map_err(|stop| stop.into_error().message));
    }

    #[test]
    fn a_half_song_damaged_since_is_not_gone_on_with() {
        let bytes: Vec<u8> = (0..900_000_u32).map(|n| (n / 7) as u8).collect();
        let (sent, broken) = (bytes.clone(), Arc::new(AtomicBool::new(true)));
        let breaks = Arc::clone(&broken);
        let host = fake(move |head, socket, _| {
            if head.starts_with("HEAD") { return respond(socket, "200 OK", sent.len(), b"") }
            let at = from(head);
            let end = if breaks.load(Ordering::SeqCst) { 600_000.max(at) } else { sent.len() };
            respond(socket, "206 Partial Content", sent.len() - at, &sent[at..end]);
        });
        for damaged in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (local, file) = song(dir.path(), bytes.len());
            broken.store(true, Ordering::SeqCst);
            let mut once = session(&host.base);
            Arc::get_mut(&mut once).unwrap().host.waits = quick();
            get(&once, &local, true).unwrap_err();
            let part = partial(&local, &file);
            assert_eq!(std::fs::metadata(&part).unwrap().len(), 600_000);
            // The Mac loses power, and a block of what was here never reached the disk.
            restarted();
            if damaged { spoil(&part, 300_000) }
            broken.store(false, Ordering::SeqCst);
            host.asked.lock().clear();
            FILES.lock().insert(local.clone(), file.clone());
            get(&session(&host.base), &local, true).unwrap();
            assert!(std::fs::read(&local).unwrap() == bytes, "damaged {damaged}: the song is whole");
            let first = host.asked.lock().iter().find(|head| head.starts_with("GET /usb/file")).map(|head| from(head)).unwrap();
            assert_eq!(first, if damaged { 0 } else { 600_000 }, "a sound half is gone on with");
        }
    }

    #[test]
    fn a_placeholder_leaves_the_copy_it_replaces_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let (local, file) = song(dir.path(), 5);
        let (part, held) = (partial(&local, &file), partial(&local, &file).with_extension("hold"));
        for full in [false, true] {
            let _ = std::fs::remove_file(&local);
            std::fs::write(&local, b"music").unwrap();
            let _ = std::fs::remove_file(&part);
            std::fs::hard_link(&local, &part).unwrap();
            // One from a sync that was killed is in the way.
            std::fs::write(&held, b"").unwrap();
            std::fs::set_permissions(&held, std::fs::Permissions::from_mode(0o000)).unwrap();
            let folder = local.parent().unwrap();
            // As on a full disk, nothing new can be made.
            if full { std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o555)).unwrap() }
            let made = placeholder(&local, &file);
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(made.is_err(), full, "{made:?}");
            assert_eq!(std::fs::read(&part).unwrap(), b"music");
            assert_eq!(std::fs::read(&local).ok(), full.then(|| b"music".to_vec()));
        }
    }

    #[test]
    fn a_library_still_loading_is_asked_again() {
        let host = fake(|_, socket, n| if n < 2 {
            let body = br#"{"kind":"notFound","message":"The library has not finished loading yet."}"#;
            respond(socket, "503 Service Unavailable", body.len(), body);
        } else { respond(socket, "200 OK", 1, b"7") });
        let host = session(&host.base).host.clone();
        assert_eq!(host.post::<u32>("/x", &(), &AtomicBool::new(false)).unwrap(), 7);
        let host = fake(|_, socket, _| respond(socket, "503 Service Unavailable", 25, br#"{"message":"Not yet, m5"}"#));
        let host = session(&host.base).host.clone();
        let stop = host.post_within::<u32>(Duration::ZERO, "/x", &(), &AtomicBool::new(false)).unwrap_err();
        assert_eq!(stop.into_error().message, "Not yet, m5", "what it said, not that it is away");
    }

    #[test]
    fn a_pulled_stick_ends_the_wait() {
        let host = fake(|_, _, _| {});
        let dir = tempfile::tempdir().unwrap();
        let (local, _) = song(dir.path(), 10);
        let host = Host { base: host.base, name: "m5.example.ts.net".into(), token: "t".into(), version: "v".into(), waits: Waits::default() };
        let session = Session::new(host, Arc::default(), Box::new(|| false), Box::new(|_| {}));
        let stop = get(&session, &local, true).unwrap_err();
        assert!(stop.into_error().message.contains("disconnected"));
    }

    #[test]
    fn the_cache_lets_the_oldest_go_first() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["old", "newer", "newest"] {
            std::fs::write(dir.path().join(name), vec![1; 100_000]).unwrap();
            std::thread::sleep(Duration::from_millis(1100));
        }
        prune_to(copies(dir.path()), 250_000);
        let left: HashSet<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left.len(), 2);
        assert!(!left.contains(std::ffi::OsStr::new("old")), "{left:?}");
    }
}
