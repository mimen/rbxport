//! What a client's page loads from its host, kept near.
//!
//! The page talks to a port on this Mac (`forward.rs`). Requests go on from
//! here over connections that stay open, so none waits for a new one, and
//! the browser's CORS question before each is answered here. A song's bytes
//! are kept as they pass, and the start of each song the page says it is
//! showing (`POST /near/warm`) is fetched before anyone presses play.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use futures_util::StreamExt as _;
use parking_lot::Mutex;

use super::fetch;

/// Songs are fetched and kept in pieces of this size. One holds the sound a player starts with (`START` in `sound.ts`),
/// and no more than it must: on a slow line a screen of songs has to come in within two seconds.
const PIECE: u64 = 48 * 1024;
/// Warmed songs at once: enough that a slow line is never idle between two questions, few enough that the first ones
/// finish soon and little is in the way of what is wanted at once.
const WARMING: usize = 6;
/// Songs remembered, the least recently used forgotten first.
const SONGS: usize = 200;
/// Preview bytes kept at once; leaves plenty of headroom under the client's 20 GB limit.
const CACHE_BYTES: u64 = 1024 * 1024 * 1024;
/// Pieces of one song kept in memory when this Mac's disk takes no more, enough for any one chunk from the host.
const UNWRITTEN: usize = 32;
/// The most songs that wait to be warmed: a tall screen, and the rows the page keeps ready below it.
const WARM_LIMIT: usize = 96;
const ANSWER: Duration = Duration::from_secs(10);
/// Before a question that failed is asked again, and before a player hears that it is refused.
const REFUSAL: Duration = Duration::from_millis(300);
/// How the path of a song's samples begins.
const SOUND: &str = "sound/";
pub const REVISION: &str = "x-rbxport-revision";

static CLIENT: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| {
    reqwest::Client::builder().no_proxy().connect_timeout(Duration::from_secs(3)).tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(15)).pool_idle_timeout(Duration::from_secs(300)).build().ok()
});

/// Told whenever a piece of any song has arrived.
static ARRIVED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// One song as the host last described it, and the pieces of it held here.
struct Song {
    size: u64,
    kind: Option<HeaderValue>,
    /// The host's revision, sent back so a replaced song is never continued with another's bytes.
    revision: String,
    file: Mutex<std::fs::File>,
    held: Mutex<Vec<bool>>,
    /// The latest pieces the disk had no room for.
    unwritten: Mutex<Vec<(u64, Bytes)>>,
    bytes: AtomicU64,
    /// When the host was last asked whether this is still the song.
    checked: Mutex<Option<Instant>>,
    replaced: AtomicBool,
}

impl Song {
    fn piece(&self, index: u64) -> Option<Bytes> {
        if !*self.held.lock().get(usize::try_from(index).ok()?)? {
            return self.unwritten.lock().iter().find(|(at, _)| *at == index).map(|(_, bytes)| bytes.clone());
        }
        let mut bytes = vec![0; usize::try_from(PIECE.min(self.size - index * PIECE)).ok()?];
        let mut file = self.file.lock();
        file.seek(SeekFrom::Start(index * PIECE)).ok()?;
        file.read_exact(&mut bytes).ok()?;
        Some(bytes.into())
    }

    fn has(&self, index: u64) -> bool {
        usize::try_from(index).is_ok_and(|index| self.held.lock().get(index) == Some(&true)) || self.unwritten.lock().iter().any(|(at, _)| *at == index)
    }

    fn keep(&self, index: u64, bytes: &[u8]) {
        {
            let mut file = self.file.lock();
            if file.seek(SeekFrom::Start(index * PIECE)).and_then(|_| file.write_all(bytes)).is_err() {
                let mut unwritten = self.unwritten.lock();
                if unwritten.len() == UNWRITTEN {
                    unwritten.remove(0);
                }
                unwritten.push((index, Bytes::copy_from_slice(bytes)));
                return;
            }
        }
        let mut held = self.held.lock();
        if let Some(held) = usize::try_from(index).ok().and_then(|index| held.get_mut(index)) {
            if !*held {
                *held = true;
                self.bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            }
        }
    }
}

type Songs = Mutex<(HashMap<String, Arc<Song>>, Vec<String>)>;

/// Plays remembered, the oldest forgotten first. One page plays one song at a time.
const PLAYS: usize = 64;

/// How long the host usually takes to begin an answer, in microseconds: the
/// median, more or less. It goes a tenth up for an answer that took longer
/// and a tenth down for one that did not.
struct Usual(AtomicU64);

impl Usual {
    fn saw(&self, took: Duration) {
        let usual = self.0.load(Ordering::Relaxed);
        let next = if took.as_micros() > u128::from(usual) { usual + usual / 10 } else { usual - usual / 10 };
        self.0.store(next.clamp(10_000, 2_000_000), Ordering::Relaxed);
    }

    /// When a question has taken long enough to be asked again.
    fn late(&self) -> Duration {
        Duration::from_micros(self.0.load(Ordering::Relaxed) * 3 / 2)
    }
}

/// How often one question is asked at most while no answer to it has begun.
const ASKS: usize = 5;
/// The same for a call that changes nothing. The page makes several in a row before it shows a list, and one held up by
/// Wi-Fi holds up all after it.
const CALLS: usize = 3;
/// How often it is asked right away when a player has little in hand, as after
/// a press on play or a jump. Home Wi-Fi holds up one question in four for over a tenth of a
/// second, and all three of them one time in fifty.
const AT_ONCE: usize = 3;
/// How long covers and waveforms wait for rows at most, should a list never end.
const ADORNS: Duration = Duration::from_secs(2);

/// The road to one host.
pub struct Near {
    base: String,
    songs: Songs,
    /// The name the page gave each play (`remoteAudioUrl`), and the revision it began with.
    plays: Mutex<Vec<(String, String)>>,
    warm: Arc<tokio::sync::Semaphore>,
    /// The songs the page showed last, at most `WARM_LIMIT`, the latest at the end.
    shown: Mutex<Vec<String>>,
    /// Those of them that wait to be warmed: the latest report first, and each from the top of the screen.
    waiting: Mutex<VecDeque<(String, Warm)>>,
    /// The rows of lists that are on their way to the page.
    lists: tokio::sync::watch::Sender<usize>,
    usual: Usual,
    /// The same for calls: the host works on some of them before it answers.
    usual_call: Usual,
    /// How long the rows of a list usually take to come whole.
    usual_rows: Usual,
}

/// Why a song could not be read from the host.
enum Lost {
    /// The host's own answer, such as a refused token, to pass on.
    Said(Box<Response>),
    /// Another recording has taken its place.
    Replaced,
    Gone,
}

fn unreachable() -> Response {
    StatusCode::BAD_GATEWAY.into_response()
}

/// Files this process may have open, sockets counted too. An app starts with 256, and each song kept is one.
#[cfg(target_os = "macos")]
const FILES: libc::rlim_t = 4096;

/// Raises the limit to `FILES`, never above what macOS allows. If it stays, songs and connections share what there is.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn more_files() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: both calls get a live struct, and change nothing but this process's own limit.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) == 0 && limit.rlim_cur < FILES {
            limit.rlim_cur = FILES.min(limit.rlim_max);
            if libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) != 0 {
                tracing::warn!(error = %std::io::Error::last_os_error(), "the limit of open files stays as it is");
            }
        }
    }
}

impl Near {
    pub fn new(target: &str) -> Arc<Self> {
        #[cfg(target_os = "macos")]
        more_files();
        Arc::new(Self {
            base: format!("http://{target}"),
            songs: Songs::default(),
            plays: Mutex::default(),
            warm: Arc::new(tokio::sync::Semaphore::new(WARMING)),
            shown: Mutex::default(),
            waiting: Mutex::default(),
            lists: tokio::sync::watch::Sender::new(0),
            usual: Usual(AtomicU64::new(80_000)),
            usual_call: Usual(AtomicU64::new(80_000)),
            usual_rows: Usual(AtomicU64::new(200_000)),
        })
    }

    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/audio/{track}", get(audio))
            .route("/sound/{track}", get(audio))
            .route("/near/warm", post(warm))
            .fallback(any(pass))
            .layer(axum::middleware::from_fn(cors))
            .with_state(self)
    }

    fn known(&self, key: &str) -> Option<Arc<Song>> {
        let mut songs = self.songs.lock();
        let song = songs.0.get(key).cloned()?;
        songs.1.retain(|k| k != key);
        songs.1.push(key.to_owned());
        Some(song)
    }

    fn remember(&self, key: &str, song: Arc<Song>) {
        let mut songs = self.songs.lock();
        songs.0.insert(key.to_owned(), song);
        songs.1.retain(|k| k != key);
        songs.1.push(key.to_owned());
        Self::evict(&mut songs);
    }

    fn evict(songs: &mut (HashMap<String, Arc<Song>>, Vec<String>)) {
        let mut total: u64 = songs.0.values().map(|song| song.bytes.load(Ordering::Relaxed)).sum();
        while songs.1.len() > SONGS || (total > CACHE_BYTES && songs.1.len() > 1) {
            let oldest = songs.1.remove(0);
            if let Some(removed) = songs.0.remove(&oldest) {
                total = total.saturating_sub(removed.bytes.load(Ordering::Relaxed));
            }
        }
    }

    /// Whether this play may have bytes of `song`: a player asks for a song
    /// in parts, and would join two recordings where the first one ended.
    fn may_have(&self, play: Option<&str>, song: &Song) -> bool {
        let Some(play) = play else { return true };
        let mut plays = self.plays.lock();
        if let Some((_, revision)) = plays.iter().find(|(name, _)| name == play) {
            return *revision == song.revision;
        }
        if plays.len() == PLAYS {
            plays.remove(0);
        }
        plays.push((play.to_owned(), song.revision.clone()));
        true
    }

    fn forget(&self, key: &str) {
        let mut songs = self.songs.lock();
        songs.0.remove(key);
        songs.1.retain(|k| k != key);
    }

    /// Asks a question that someone waits for. Wi-Fi holds up one in twenty for
    /// half a second, and seldom the next. So one that is late is asked again
    /// beside the first, over another connection, and the answer that begins
    /// first is taken. The others are broken off.
    async fn soonest(usual: &Usual, at_once: usize, asks: usize, question: impl Fn() -> reqwest::RequestBuilder) -> reqwest::Result<reqwest::Response> {
        Self::first(usual, at_once, asks, || question().send()).await
    }

    /// The same for any way to ask, such as one that waits for the whole answer.
    async fn first<T, F: Future<Output = reqwest::Result<T>>>(usual: &Usual, at_once: usize, asks: usize, question: impl Fn() -> F) -> reqwest::Result<T> {
        let since = Instant::now();
        let mut asked: futures_util::stream::FuturesUnordered<_> = (0..at_once).map(|_| question()).collect();
        let mut times = at_once;
        loop {
            tokio::select! {
                Some(answer) = asked.next() => {
                    if answer.is_ok() {
                        usual.saw(since.elapsed());
                    }
                    if answer.is_ok() || asked.is_empty() {
                        return answer;
                    }
                }
                () = tokio::time::sleep(usual.late()), if times < asks => {
                    times += 1;
                    asked.push(question());
                }
            }
        }
    }

    /// Asks the host for `from..=to` of a track, and says what song it is.
    async fn ask(&self, track: &str, token: &str, song: Option<&Song>, from: u64, to: Option<u64>, awaited: bool) -> Result<(Option<Song>, reqwest::Response), Lost> {
        let client = CLIENT.as_ref().ok_or(Lost::Gone)?;
        let mut query = vec![("token", token)];
        if let Some(song) = song {
            query.push(("rev", &song.revision));
        }
        let range = format!("bytes={from}-{}", to.map_or(String::new(), |to| to.to_string()));
        let question = || client.get(format!("{}/{track}", self.base)).query(&query).header("range", &range);
        // A player that has the piece before has a third of a second in hand, and a question that is late is asked again
        // well within that. Three at once would take a slow line from the songs that are fetched ahead.
        let plays_on = song.is_some_and(|song| from >= PIECE && song.has(from / PIECE - 1));
        let sent = async { if awaited { Self::soonest(&self.usual, if plays_on { 1 } else { AT_ONCE }, ASKS, question).await } else { question().send().await } };
        let response = tokio::time::timeout(ANSWER, sent).await.map_err(|_| Lost::Gone)?.map_err(|_| Lost::Gone)?;
        match response.status() {
            StatusCode::PRECONDITION_FAILED | StatusCode::RANGE_NOT_SATISFIABLE => return Err(Lost::Replaced),
            StatusCode::PARTIAL_CONTENT => {}
            _ => return Err(Lost::Said(Box::new(relay(response)))),
        }
        if song.is_some() {
            return Ok((None, response));
        }
        let text = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
        let size: u64 = text("content-range").and_then(|range| range.rsplit('/').next()?.parse().ok()).ok_or(Lost::Gone)?;
        let song = Song {
            size,
            kind: response.headers().get(header::CONTENT_TYPE).cloned().map(playable),
            revision: text(REVISION).unwrap_or_default(),
            file: Mutex::new(tempfile::tempfile().map_err(|_| Lost::Gone)?),
            held: Mutex::new(vec![false; usize::try_from(size.div_ceil(PIECE)).map_err(|_| Lost::Gone)?]),
            unwritten: Mutex::default(),
            bytes: AtomicU64::new(0),
            checked: Mutex::new(None),
            replaced: AtomicBool::new(false),
        };
        Ok((Some(song), response))
    }

    /// Asks, without holding up the player, whether this is still the song: one
    /// held whole would otherwise play on after another took its place.
    fn check(self: &Arc<Self>, song: &Arc<Song>, track: &str, token: &str, key: &str) {
        let mut checked = song.checked.lock();
        if checked.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
            return;
        }
        *checked = Some(Instant::now());
        let (near, song, track, token, key) = (Arc::clone(self), Arc::clone(song), track.to_owned(), token.to_owned(), key.to_owned());
        tauri::async_runtime::spawn(async move {
            if matches!(near.ask(&track, &token, Some(&song), 0, Some(0), false).await, Err(Lost::Replaced)) {
                song.replaced.store(true, Ordering::Relaxed);
                near.forget(&key);
            }
        });
    }

    /// Meets a song that someone waits for and nobody warmed. Its end is asked
    /// for together with its start, so a format whose player needs both waits once.
    /// Samples have nothing at either end that a player needs, so of those the place it asks for comes first.
    async fn open(&self, key: &str, track: &str, token: &str, from: u64) -> Result<Arc<Song>, Lost> {
        if track.starts_with(SOUND) {
            return self.hold(key, track, token, from / PIECE, from / PIECE, true).await;
        }
        let (start, end) = (self.hold(key, track, token, 0, 0, true), self.end(track, token));
        tokio::pin!(start, end);
        let mut came = None;
        let song = loop {
            tokio::select! {
                song = &mut start => break song?,
                got = &mut end, if came.is_none() => came = Some(got),
            }
        };
        if song.piece(0).is_some_and(|head| end_needed(&head) > 0) {
            let end = match came { Some(end) => end, None => end.await };
            if let Some((_, from, bytes)) = end.filter(|(revision, ..)| *revision == song.revision) {
                let first = from.div_ceil(PIECE);
                if let Some(whole) = usize::try_from(first * PIECE - from).ok().and_then(|before| bytes.get(before..)) {
                    Pieces { song: Arc::clone(&song), index: first, waiting: Vec::new() }.take(whole);
                }
            }
        }
        Ok(song)
    }

    /// The last bytes of a track, where they begin, and which recording they are of.
    async fn end(&self, track: &str, token: &str) -> Option<(String, u64, Bytes)> {
        let client = CLIENT.as_ref()?;
        let question = || client.get(format!("{}/{track}", self.base)).query(&[("token", token)]).header("range", format!("bytes=-{}", 2 * PIECE));
        let response = tokio::time::timeout(ANSWER, Self::soonest(&self.usual, 1, ASKS, question)).await.ok()?.ok().filter(|response| response.status() == StatusCode::PARTIAL_CONTENT)?;
        let text = |name: &str| response.headers().get(name).and_then(|value| value.to_str().ok()).map(str::to_owned);
        let from = text("content-range")?.strip_prefix("bytes ")?.split('-').next()?.parse().ok()?;
        Some((text(REVISION).unwrap_or_default(), from, response.bytes().await.ok()?))
    }

    /// What `question` ends with, or nothing once the song has the piece at `index`. One that is fetched ahead can be about
    /// to arrive, and on a slow line a new question for it would wait behind all the others.
    async fn unless_it_arrives<T>(&self, key: &str, index: u64, question: impl Future<Output = T>) -> Option<T> {
        tokio::pin!(question);
        loop {
            let arrived = ARRIVED.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            if self.known(key).is_some_and(|song| song.has(index)) {
                return None;
            }
            tokio::select! {
                ended = &mut question => return Some(ended),
                () = arrived => {}
            }
        }
    }

    /// Fetches pieces `first..=last` unless they are held.
    async fn hold(&self, key: &str, track: &str, token: &str, first: u64, last: u64, awaited: bool) -> Result<Arc<Song>, Lost> {
        let known = self.known(key);
        if let Some(song) = &known {
            let last = last.min(song.size.saturating_sub(1) / PIECE);
            if (first..=last).all(|index| song.piece(index).is_some()) {
                return Ok(Arc::clone(song));
            }
        }
        let (new, mut response) = self.ask(track, token, known.as_deref(), first * PIECE, Some((last + 1) * PIECE - 1), awaited).await?;
        let song = match (new, known) {
            (Some(new), _) => {
                let new = Arc::new(new);
                self.remember(key, Arc::clone(&new));
                new
            }
            (None, Some(known)) => known,
            (None, None) => return Err(Lost::Gone),
        };
        let mut pieces = Pieces { song: Arc::clone(&song), index: first, waiting: Vec::new() };
        while let Ok(Some(chunk)) = response.chunk().await {
            pieces.take(&chunk);
        }
        Self::evict(&mut self.songs.lock());
        Ok(song)
    }
}

/// Bytes arriving from the start of a piece, kept as pieces fill.
struct Pieces {
    song: Arc<Song>,
    index: u64,
    waiting: Vec<u8>,
}

impl Pieces {
    fn take(&mut self, bytes: &[u8]) {
        self.waiting.extend_from_slice(bytes);
        loop {
            let left = self.song.size.saturating_sub(self.index * PIECE);
            let whole = usize::try_from(PIECE.min(left)).unwrap_or(0);
            if whole == 0 || self.waiting.len() < whole {
                return;
            }
            self.song.keep(self.index, &self.waiting[..whole]);
            ARRIVED.notify_waiters();
            self.waiting.drain(..whole);
            self.index += 1;
        }
    }
}

/// A song's address ends in its number, so WebKit goes by the type. It does
/// not know `audio/m4a`, which is what `ServeFile` calls an M4A.
pub fn playable(kind: HeaderValue) -> HeaderValue {
    if kind == "audio/m4a" { HeaderValue::from_static("audio/mp4") } else { kind }
}

/// `bytes=from-to` or `bytes=from-`, the only forms a media element sends.
pub fn range(headers: &HeaderMap, size: u64) -> Option<(u64, u64)> {
    let (from, to) = headers.get(header::RANGE)?.to_str().ok()?.strip_prefix("bytes=")?.split_once('-')?;
    let from: u64 = from.parse().ok()?;
    let to = if to.is_empty() { size.checked_sub(1)? } else { to.parse::<u64>().ok()?.min(size.checked_sub(1)?) };
    (from <= to).then_some((from, to))
}

/// Where the bytes a player asks for begin.
fn begins(headers: &HeaderMap) -> u64 {
    headers.get(header::RANGE).and_then(|range| range.to_str().ok()?.strip_prefix("bytes=")?.split('-').next()?.parse().ok()).unwrap_or(0)
}

fn token_of(request: &axum::http::Uri) -> String {
    super::server::query_value(request, "token").unwrap_or_default()
}

/// A track of the page's own token: another token never reaches what this one was given.
fn key(track: &str, token: &str) -> String {
    format!("{track} {token}")
}

/// A player that is refused in mid-song asks again at once, 300 times a second.
/// So a refusal takes its time, and the host has others to answer too.
async fn audio(near: State<Arc<Near>>, request: Request) -> Response {
    let response = answer(near, request).await;
    if !response.status().is_success() {
        tokio::time::sleep(REFUSAL).await;
    }
    response
}

async fn answer(State(near): State<Arc<Near>>, request: Request) -> Response {
    // Its path on the host, too: `audio/7` is the file, `sound/7` its samples (`sound.rs`).
    let track = request.uri().path().trim_start_matches('/').to_owned();
    let token = token_of(request.uri());
    let key = key(&track, &token);
    let name = super::server::query_value(request.uri(), "play");
    let begin = begins(request.headers());
    // More than once: a song replaced since it was warmed starts over as the new one, and so does one that arrives meanwhile.
    for _ in 0..4 {
        let song = match near.known(&key) {
            Some(song) => song,
            // Of a file the player needs the end, too, which `open` asks for beside the start.
            None if !track.starts_with(SOUND) => match near.open(&key, &track, &token, begin).await {
                Ok(song) => song,
                Err(Lost::Said(response)) => return *response,
                Err(_) => return unreachable(),
            },
            None => match near.unless_it_arrives(&key, begin / PIECE, near.open(&key, &track, &token, begin)).await {
                None => continue,
                Some(Ok(song)) => song,
                Some(Err(Lost::Said(response))) => return *response,
                Some(Err(_)) => return unreachable(),
            },
        };
        let whole = request.headers().get(header::RANGE).is_none();
        if whole && song.size == 0 {
            let mut response = Response::new(Body::empty());
            response.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
            if let Some(kind) = &song.kind {
                response.headers_mut().insert(header::CONTENT_TYPE, kind.clone());
            }
            return response;
        }
        let Some((from, to)) = (if whole { song.size.checked_sub(1).map(|to| (0, to)) } else { range(request.headers(), song.size) }) else {
            return (StatusCode::RANGE_NOT_SATISFIABLE, [(header::CONTENT_RANGE, format!("bytes */{}", song.size))]).into_response();
        };
        let mut to = to;
        // The first piece decides whether this is still the song that was warmed.
        let (first, coming) = match song.piece(from / PIECE) {
            Some(piece) => {
                // The answer ends where what is held ends, and the player asks for what it needs next. On an
                // answer that stops coming it would first wait 50 ms.
                if let Some(gap) = (from / PIECE..=to / PIECE).find(|index| !song.has(*index)).filter(|_| !whole) {
                    to = gap * PIECE - 1;
                }
                (Some(piece), None)
            }
            // One question for all that is wanted from here on: each takes a trip to the host and back.
            None => {
                let asking = async {
                    let mut failures = 0;
                    loop {
                        let end = (to / PIECE + 1) * PIECE;
                        match near.ask(&track, &token, Some(&song), from / PIECE * PIECE, (end < song.size).then(|| end - 1), true).await {
                            // Outlasts a line that breaks for a moment, as `play` does.
                            Err(Lost::Gone) if failures < 3 => failures += 1,
                            came => break came,
                        }
                        tokio::time::sleep(REFUSAL).await;
                    }
                };
                match near.unless_it_arrives(&key, from / PIECE, asking).await {
                    None => continue,
                    Some(Ok((_, response))) => (None, Some(response)),
                    Some(Err(Lost::Replaced)) => {
                        near.forget(&key);
                        continue;
                    }
                    Some(Err(Lost::Said(response))) => return *response,
                    Some(Err(Lost::Gone)) => return unreachable(),
                }
            }
        };
        if !near.may_have(name.as_deref(), &song) {
            return StatusCode::GONE.into_response();
        }
        let (send, receive) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
        tauri::async_runtime::spawn(play(Arc::clone(&near), Arc::clone(&song), track.clone(), token.clone(), key.clone(), from, to, first, coming, send));
        let body = Body::from_stream(futures_util::stream::unfold(receive, |mut receive| async move { receive.recv().await.map(|item| (item, receive)) }));
        let mut response = Response::new(body);
        *response.status_mut() = if whole { StatusCode::OK } else { StatusCode::PARTIAL_CONTENT };
        let headers = response.headers_mut();
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(to - from + 1));
        if let Some(kind) = &song.kind {
            headers.insert(header::CONTENT_TYPE, kind.clone());
        }
        if !whole {
            if let Ok(value) = HeaderValue::from_str(&format!("bytes {from}-{to}/{}", song.size)) {
                headers.insert(header::CONTENT_RANGE, value);
            }
        }
        return response;
    }
    unreachable()
}

/// Sends `from..=to`: what is held at once, then the rest as the host sends
/// it. It goes no faster than the player takes it, so nothing is fetched that
/// nobody plays.
#[allow(clippy::too_many_arguments)]
async fn play(near: Arc<Near>, song: Arc<Song>, track: String, token: String, key: String, from: u64, to: u64, first: Option<Bytes>, coming: Option<reqwest::Response>, send: tokio::sync::mpsc::Sender<std::io::Result<Bytes>>) {
    let cut = |index: u64, piece: &Bytes| {
        let start = index * PIECE;
        let a = usize::try_from(from.saturating_sub(start)).unwrap_or(0).min(piece.len());
        let b = usize::try_from((to + 1).saturating_sub(start)).unwrap_or(0).min(piece.len());
        piece.slice(a..b.max(a))
    };
    let (mut index, last) = (from / PIECE, to / PIECE);
    let (mut piece, mut coming) = (first, coming);
    let mut pieces = Pieces { song: Arc::clone(&song), index, waiting: Vec::new() };
    let mut failures = 0;
    near.check(&song, &track, &token, &key);
    while index <= last {
        // The same piece can come first with a question that was asked before.
        let arrived = ARRIVED.notified();
        tokio::pin!(arrived);
        arrived.as_mut().enable();
        if song.replaced.load(Ordering::Relaxed) {
            // Breaks the response off, which the player reports.
            let _ = send.send(Err(std::io::ErrorKind::ConnectionReset.into())).await;
            return;
        }
        if let Some(held) = piece.take().or_else(|| song.piece(index)) {
            if send.send(Ok(cut(index, &held))).await.is_err() {
                return;
            }
            index += 1;
            if pieces.index < index && pieces.waiting.is_empty() {
                coming = None;
            }
            continue;
        }
        if coming.is_none() || pieces.index > index {
            // No more than the player asked for, so the connection is free again right after.
            let end = (last + 1) * PIECE;
            match near.ask(&track, &token, Some(&song), index * PIECE, (end < song.size).then(|| end - 1), true).await {
                Ok((_, response)) => {
                    coming = Some(response);
                    pieces = Pieces { song: Arc::clone(&song), index, waiting: Vec::new() };
                }
                Err(why) => {
                    if matches!(why, Lost::Replaced) {
                        near.forget(&key);
                    }
                    failures += 1;
                    if failures > 3 || !matches!(why, Lost::Gone) {
                        // Breaks the response off, which the player reports.
                        let _ = send.send(Err(std::io::ErrorKind::ConnectionReset.into())).await;
                        return;
                    }
                    tokio::time::sleep(REFUSAL).await;
                    continue;
                }
            }
        }
        let Some(response) = coming.as_mut() else { continue };
        tokio::select! {
            () = send.closed() => return,
            () = arrived => {}
            chunk = tokio::time::timeout(ANSWER, response.chunk()) => match chunk {
                Ok(Ok(Some(chunk))) => { failures = 0; pieces.take(&chunk); }
                _ => { coming = None; failures += 1; if failures > 3 { let _ = send.send(Err(std::io::ErrorKind::ConnectionReset.into())).await; return; } }
            },
        }
    }
}

#[derive(Clone, serde::Deserialize)]
struct Warm {
    tracks: Vec<String>,
    token: String,
    /// The page plays samples where the host has them.
    #[serde(default)]
    sound: bool,
}

/// The page shows these tracks too. One screen can come in several requests, so a song that waits for its turn is only
/// dropped once `WARM_LIMIT` others were shown after it.
async fn warm(State(near): State<Arc<Near>>, Json(asked): Json<Warm>) -> StatusCode {
    let tracks: Vec<String> = asked.tracks.into_iter().take(WARM_LIMIT).filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())).collect();
    {
        let mut shown = near.shown.lock();
        shown.retain(|track| !tracks.contains(track));
        shown.extend(tracks.iter().cloned());
        let past = shown.len().saturating_sub(WARM_LIMIT);
        shown.drain(..past);
    }
    let told = Warm { tracks: Vec::new(), ..asked };
    // What just came on screen may be played next. On a slow line it would wait seconds behind what is no longer there.
    let mut waiting = near.waiting.lock();
    waiting.retain(|(track, _)| !tracks.contains(track));
    for track in tracks.into_iter().rev() {
        waiting.push_front((track, told.clone()));
    }
    waiting.truncate(WARM_LIMIT);
    for _ in 0..waiting.len().min(WARMING) {
        // Taken and given back under this lock, so no song is left waiting without anybody at work.
        let Ok(turn) = Arc::clone(&near.warm).try_acquire_owned() else { break };
        tauri::async_runtime::spawn(warm_waiting(Arc::clone(&near), turn));
    }
    drop(waiting);
    StatusCode::NO_CONTENT
}

/// Rows on their way, until their last byte has come or nobody waits for them any more.
struct List(Arc<Near>);

impl List {
    fn asked(near: &Arc<Near>) -> Self {
        near.lists.send_modify(|lists| *lists += 1);
        Self(Arc::clone(near))
    }
}

impl Drop for List {
    fn drop(&mut self) {
        self.0.lists.send_modify(|lists| *lists -= 1);
    }
}

/// Warms one song after another until none waits. A list goes first: on a slow line its rows would stay empty for as long
/// as the songs of the list before it take.
async fn warm_waiting(near: Arc<Near>, turn: tokio::sync::OwnedSemaphorePermit) {
    let mut turn = Some(turn);
    loop {
        // A stick that is being filled needs the line more.
        while fetch::filling(&near.base) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let next = {
            let mut waiting = near.waiting.lock();
            let next = waiting.pop_front();
            if next.is_none() {
                turn.take();
            }
            next
        };
        let Some((track, told)) = next else { return };
        let mut lists = near.lists.subscribe();
        let _ = lists.wait_for(|lists| *lists == 0).await;
        let given_up = tokio::select! {
            () = warm_one(&near, &track, &told.token, told.sound) => false,
            _ = lists.wait_for(|lists| *lists > 0) => true,
        };
        if given_up && near.shown.lock().contains(&track) {
            near.waiting.lock().push_front((track, told));
        }
    }
}

/// Fetches what a player needs of a song before it starts.
async fn warm_one(near: &Near, id: &str, token: &str, sound: bool) {
    let samples = format!("{SOUND}{id}");
    if sound && near.hold(&key(&samples, token), &samples, token, 0, 0, false).await.is_ok() { return }
    let track = &format!("audio/{id}");
    let key = key(track, token);
    let Ok(song) = near.hold(&key, track, token, 0, 0, false).await else { return };
    if !near.shown.lock().iter().any(|shown| shown == id) { return }
    let Some(head) = song.piece(0) else { return };
    let (sound, last) = (sound_at(&head) / PIECE, song.size.saturating_sub(1) / PIECE);
    // Sound begins after the tag, which holds the cover and can be long.
    if (1..=last).contains(&sound) {
        let _ = near.hold(&key, track, token, sound, sound, false).await;
    }
    let end = end_needed(&head);
    if end > 0 {
        let _ = near.hold(&key, track, token, (last + 1).saturating_sub(end), last, false).await;
    }
}

/// Where the sound of an MP3 starts, past its ID3 tag.
fn sound_at(head: &[u8]) -> u64 {
    match head {
        [b'I', b'D', b'3', _, _, _, a, b, c, d, ..] => 10 + [a, b, c, d].iter().fold(0, |size, byte| (size << 7) | u64::from(**byte & 0x7f)),
        _ => 0,
    }
}

/// How many of a song's last pieces a player looks at before it starts: a WAV
/// or AIFF can have more after its sound, and an MP4 its index.
fn end_needed(head: &[u8]) -> u64 {
    match head {
        [b'R', b'I', b'F', b'F', ..] | [b'R', b'F', b'6', b'4', ..] | [b'F', b'O', b'R', b'M', ..] => 1,
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => 2,
        _ => 0,
    }
}

/// The local ports for sound and covers (`forward.rs`), or none where one could not be opened.
#[derive(Clone, Copy, serde::Serialize)]
pub struct Ports {
    pub sound: Option<u16>,
    pub covers: Option<u16>,
}

/// `near`, which also tells the page those ports at `/near/ports`.
pub fn with_ports(near: Router, ports: Ports) -> Router {
    Router::new().route("/near/ports", get(move || async move { Json(ports) })).layer(axum::middleware::from_fn(cors)).merge(near)
}

/// The host allows any page with the token, so a question before each request learns nothing.
async fn cors(request: Request, next: axum::middleware::Next) -> Response {
    let asked = request.method() == Method::OPTIONS;
    let mut response = if asked { StatusCode::NO_CONTENT.into_response() } else { next.run(request).await };
    let headers = response.headers_mut();
    for (name, value) in [
        (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, POST, HEAD, OPTIONS"),
        (header::ACCESS_CONTROL_ALLOW_HEADERS, "authorization, content-type, range, x-rbxport-version, x-rbxport-compat, x-rbxport-once"),
        // `sound.ts` reads a song's length there.
        (header::ACCESS_CONTROL_EXPOSE_HEADERS, "content-range"),
        (header::ACCESS_CONTROL_MAX_AGE, "600"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// Headers about one connection, never passed to the next.
fn for_one_hop(name: &header::HeaderName) -> bool {
    [header::HOST, header::CONNECTION, header::TRANSFER_ENCODING, header::CONTENT_LENGTH, header::UPGRADE].contains(name) || name.as_str() == "keep-alive"
}

fn relay(from: reqwest::Response) -> Response {
    let (status, mut headers) = (from.status(), from.headers().clone());
    let length = headers.get(header::CONTENT_LENGTH).cloned();
    for name in headers.keys().filter(|name| for_one_hop(name)).cloned().collect::<Vec<_>>() {
        headers.remove(name);
    }
    if let Some(length) = length {
        headers.insert(header::CONTENT_LENGTH, length);
    }
    let mut response = Response::new(Body::from_stream(from.bytes_stream()));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

async fn pass(State(near): State<Arc<Near>>, request: Request) -> Response {
    let Some(client) = CLIENT.as_ref() else { return unreachable() };
    let (parts, body) = request.into_parts();
    let Ok(body) = axum::body::to_bytes(body, 256 * 1024 * 1024).await else { return StatusCode::PAYLOAD_TOO_LARGE.into_response() };
    let mut headers = parts.headers;
    for name in headers.keys().filter(|name| for_one_hop(name)).cloned().collect::<Vec<_>>() {
        headers.remove(name);
    }
    let path = parts.uri.path_and_query().map_or("/", axum::http::uri::PathAndQuery::as_str);
    let edit = headers.get(super::once::HEADER).and_then(|name| name.to_str().ok()).map(str::to_owned);
    // The page names every call that may change something, so any other can be asked again.
    let changes_nothing = edit.is_none() && ["/invoke/", "/rows/", "/version"].iter().any(|start| path.starts_with(start));
    // The host keeps a list for each time it is told to open one. Under one name it opens one.
    if changes_nothing && path == "/invoke/open_view" {
        if let Ok(name) = HeaderValue::from_str(&format!("list.{}", uuid::Uuid::new_v4().simple())) {
            headers.insert(super::once::HEADER, name);
        }
    }
    let question = || client.request(parts.method.clone(), format!("{}{path}", near.base)).headers(headers.clone()).body(body.clone());
    let list = ["/rows/", "/invoke/open_view", "/invoke/fetch_rows"].iter().any(|start| path.starts_with(start)).then(|| List::asked(&near));
    // What only adorns a row comes after the rows.
    if path.starts_with("/artwork/") || path == "/invoke/track_waveform" {
        let _ = tokio::time::timeout(ADORNS, near.lists.subscribe().wait_for(|lists| *lists == 0)).await;
    }
    // A line that loses packets holds up an answer in the middle, and then the whole list stays empty. Its rows are few
    // bytes, so the first ones of a list are asked for twice, and the answer that is whole first is taken.
    if path.starts_with("/rows/") {
        let begins = !path.contains("from=") || path.contains("from=0&");
        let whole = || async { let answer = question().send().await?; Ok((answer.status(), answer.headers().clone(), answer.bytes().await?)) };
        return match Near::first(&near.usual_rows, if begins { 2 } else { 1 }, CALLS, whole).await {
            Ok((status, headers, bytes)) => answered(status, headers, bytes),
            Err(_) => unreachable(),
        };
    }
    let sent = if changes_nothing { Near::soonest(&near.usual_call, 1, CALLS, question).await } else { question().send().await };
    match (sent, edit) {
        (Ok(response), None) => relay(response).map(|body| Body::from_stream(body.into_data_stream().inspect(move |_| { let _ = &list; }))),
        (Err(_), None) => unreachable(),
        // It never left this Mac.
        (Err(e), Some(_)) if e.is_connect() => unreachable(),
        (sent, Some(edit)) => match whole(sent).await {
            Some(answer) => answer,
            None => what_became_of(client, &near.base, &edit, headers).await,
        },
    }
}

/// An answer that arrived to its end, or nothing.
async fn whole(sent: reqwest::Result<reqwest::Response>) -> Option<Response> {
    let response = sent.ok()?;
    let (status, headers) = (response.status(), response.headers().clone());
    let bytes = response.bytes().await.ok()?;
    Some(answered(status, headers, bytes))
}

fn answered(status: StatusCode, mut headers: HeaderMap, bytes: Bytes) -> Response {
    for name in headers.keys().filter(|name| for_one_hop(name)).cloned().collect::<Vec<_>>() {
        headers.remove(name);
    }
    let mut response = bytes.into_response();
    *response.status_mut() = status;
    response.headers_mut().extend(headers);
    response
}

/// How long an edit's lost answer is asked for while the host is away.
const ASKING: Duration = Duration::from_secs(20);

/// The answer to an edit that was sent and whose connection then broke, asked
/// for again (`once.rs`). When the host cannot say, neither can this.
async fn what_became_of(client: &reqwest::Client, base: &str, edit: &str, mut headers: HeaderMap) -> Response {
    headers.remove(super::once::HEADER);
    headers.remove(header::CONTENT_TYPE);
    let since = Instant::now();
    let said = loop {
        let sent = client.get(format!("{base}/answer/{edit}")).headers(headers.clone()).send().await;
        if let Some(said) = whole(sent).await {
            break Some(said);
        }
        if since.elapsed() > ASKING {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    let mut never = false;
    if let Some(said) = said {
        // What a command answers. Anything else is about the question.
        if said.status().is_success() || said.status() == StatusCode::UNPROCESSABLE_ENTITY {
            return said;
        }
        let body = axum::body::to_bytes(said.into_body(), 64 * 1024).await.unwrap_or_default();
        never = serde_json::from_slice::<serde_json::Value>(&body).is_ok_and(|body| body["kind"] == "neverArrived");
    }
    super::server::refuse(StatusCode::BAD_GATEWAY, "remote", if never {
        "The connection to the library's Mac broke before this reached it. Nothing was changed. Try again."
    } else {
        "The connection to the library's Mac broke before it answered. The change may have been made, so look before you make it again."
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use axum::extract::Path;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;
    use tower_http::services::ServeFile;
    use tower::ServiceExt as _;

    /// A host with one song, counting the bytes it is asked for.
    async fn host(song: PathBuf, revision: Arc<Mutex<String>>) -> (String, Arc<AtomicU64>) {
        let asked = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&asked);
        let app = Router::new().route("/audio/{track}", get(move |request: Request| {
            let (song, revision, count) = (song.clone(), revision.lock().clone(), Arc::clone(&count));
            async move {
                if super::super::server::query_value(request.uri(), "token").as_deref() != Some("t") {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                if super::super::server::query_value(request.uri(), "rev").is_some_and(|rev| rev != revision) {
                    return StatusCode::PRECONDITION_FAILED.into_response();
                }
                count.fetch_add(1, Ordering::SeqCst);
                let mut response = ServeFile::new(song).oneshot(request).await.unwrap().map(Body::new);
                response.headers_mut().insert(REVISION, HeaderValue::from_str(&revision).unwrap());
                response
            }
        })).route("/invoke/echo", post(|body: String| async move { body }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move { axum::serve(listener, app).await });
        (target, asked)
    }

    async fn near(target: &str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = Near::new(target).router();
        tokio::spawn(async move { axum::serve(listener, router).await });
        base
    }

    async fn read(base: &str, range: Option<&str>) -> (StatusCode, Vec<u8>) {
        let mut request = reqwest::Client::new().get(format!("{base}/audio/7?token=t"));
        if let Some(range) = range {
            request = request.header("range", range);
        }
        let response = request.send().await.unwrap();
        (response.status(), response.bytes().await.unwrap().to_vec())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_warm_song_starts_without_the_host_and_reads_whole() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("a.mp3");
        let bytes: Vec<u8> = (0..1_000_000_u32).map(|n| (n / 3) as u8).collect();
        std::fs::write(&song, &bytes).unwrap();
        let (target, asked) = host(song, Arc::new(Mutex::new("one".into()))).await;
        let base = near(&target).await;
        let warmed = reqwest::Client::new().post(format!("{base}/near/warm")).header("content-type", "application/json")
            .body(r#"{"tracks":["7","../x"],"token":"t"}"#).send().await.unwrap();
        assert_eq!(warmed.status(), StatusCode::NO_CONTENT);
        while asked.load(Ordering::SeqCst) == 0 { tokio::time::sleep(Duration::from_millis(10)).await }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (status, head) = read(&base, Some("bytes=0-1")).await;
        assert_eq!((status, head.as_slice()), (StatusCode::PARTIAL_CONTENT, &bytes[..2]));
        assert!(asked.load(Ordering::SeqCst) <= 2, "at most asked whether it is still the song");
        assert_eq!(read(&base, None).await, (StatusCode::OK, bytes.clone()));
        for (from, to) in [(0, 999_999), (49_151, 49_152), (400_001, 700_002), (999_999, 999_999)] {
            assert_eq!(read(&base, Some(&format!("bytes={from}-{to}"))).await.1, bytes[from..=to], "{from}-{to}");
        }
        assert_eq!(read(&base, Some("bytes=999000-")).await.1, bytes[999_000..]);
        assert_eq!(read(&base, Some("bytes=1000000-")).await.0, StatusCode::RANGE_NOT_SATISFIABLE);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_song_is_never_joined_to_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("a.mp3");
        std::fs::write(&song, vec![1_u8; 300_000]).unwrap();
        let revision = Arc::new(Mutex::new("one".to_owned()));
        let (target, _) = host(song.clone(), Arc::clone(&revision)).await;
        let base = near(&target).await;
        assert_eq!(read(&base, Some("bytes=0-9")).await.1, [1; 10]);
        std::fs::write(&song, vec![2_u8; 300_000]).unwrap();
        *revision.lock() = "two".into();
        assert_eq!(read(&base, Some("bytes=200000-200009")).await.1, [2; 10]);
        assert_eq!(read(&base, None).await.1, vec![2_u8; 300_000]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_m4a_from_an_older_host_plays() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("a.m4a");
        std::fs::write(&song, vec![1_u8; 300_000]).unwrap();
        let (target, _) = host(song, Arc::new(Mutex::new("one".to_owned()))).await;
        let kind = |url: String| async move { reqwest::Client::new().get(url).header("range", "bytes=0-1").send().await.unwrap().headers()["content-type"].to_str().unwrap().to_owned() };
        assert_eq!(kind(format!("http://{target}/audio/7?token=t")).await, "audio/m4a", "what such a host says");
        assert_eq!(kind(format!("{}/audio/7?token=t", near(&target).await)).await, "audio/mp4");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_song_held_whole_is_still_asked_about() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("a.mp3");
        std::fs::write(&song, vec![1_u8; 100_000]).unwrap();
        let revision = Arc::new(Mutex::new("one".to_owned()));
        let (target, _) = host(song.clone(), Arc::clone(&revision)).await;
        let base = near(&target).await;
        assert_eq!(read(&base, None).await.1, vec![1_u8; 100_000]);
        std::fs::write(&song, vec![2_u8; 100_000]).unwrap();
        *revision.lock() = "two".into();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        // The first play may begin from what is held. The one after is the new song.
        let _ = reqwest::Client::new().get(format!("{base}/audio/7?token=t")).send().await.unwrap().bytes().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(read(&base, None).await.1, vec![2_u8; 100_000]);
    }

    async fn warmed(base: &str) {
        let warmed = reqwest::Client::new().post(format!("{base}/near/warm")).header("content-type", "application/json").body(r#"{"tracks":["7"],"token":"t"}"#).send().await.unwrap();
        assert_eq!(warmed.status(), StatusCode::NO_CONTENT);
    }

    /// Each question to the host takes a trip there and back, and a jump is only heard once its answer flows.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_jump_asks_the_host_once() {
        const TRIP: Duration = Duration::from_millis(200);
        let bytes: Arc<Vec<u8>> = Arc::new((0..2_000_000_u32).map(|n| (n / 3) as u8).collect());
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let (song, seen) = (Arc::clone(&bytes), Arc::clone(&asked));
        let app = Router::new().route("/audio/{track}", get(move |headers: HeaderMap| {
            let (song, seen) = (Arc::clone(&song), Arc::clone(&seen));
            async move {
                let (from, to) = range(&headers, song.len() as u64).unwrap();
                // Whether it is still the same song is asked beside the player, who doesn't wait for that.
                if (from, to) != (0, 0) { seen.lock().push(headers["range"].to_str().unwrap().to_owned()) }
                tokio::time::sleep(TRIP).await;
                (StatusCode::PARTIAL_CONTENT, [("content-range", format!("bytes {from}-{to}/{}", song.len())), (REVISION.into(), "one".into())], song[from as usize..=to as usize].to_vec())
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = near(&listener.local_addr().unwrap().to_string()).await;
        tokio::spawn(async move { axum::serve(listener, app).await });
        read(&base, Some("bytes=0-1")).await;
        asked.lock().clear();

        let began = Instant::now();
        let (status, got) = read(&base, Some("bytes=1000000-1399999")).await;
        let took = began.elapsed();
        assert_eq!((status, got.as_slice()), (StatusCode::PARTIAL_CONTENT, &bytes[1_000_000..1_400_000]));
        // A question that is slow to be answered is asked once more, beside the first (`soonest`).
        let mut asked = asked.lock().clone();
        asked.dedup();
        assert_eq!(asked, ["bytes=983040-1425407"]);
        assert!(took < TRIP * 2, "{took:?} for one trip of {TRIP:?}");
    }

    /// A host with samples of a million bytes, or one from before it had any, and what it was asked for.
    async fn sounding(has: bool) -> (String, Arc<Mutex<Vec<String>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&asked);
        let app = Router::new().fallback(move |request: Request| {
            let log = Arc::clone(&log);
            async move {
                let path = request.uri().path().to_owned();
                let Some((from, to)) = range(request.headers(), 1_000_000) else { return StatusCode::RANGE_NOT_SATISFIABLE.into_response() };
                if (from, to) != (0, 0) { log.lock().push(format!("{path} {from}-{to}")) }
                if path.starts_with("/sound/") && !has { return StatusCode::NOT_FOUND.into_response() }
                let kind = if path.starts_with("/sound/") { "audio/x-rbxport-sound" } else { "audio/mpeg" };
                let bytes: Vec<u8> = (from..=to).map(|at| (at % 251) as u8).collect();
                (StatusCode::PARTIAL_CONTENT, [("content-range", format!("bytes {from}-{to}/1000000")), ("content-type", kind.into()), (REVISION, "one".into())], bytes).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move { axum::serve(listener, app).await });
        (target, asked)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_jump_in_a_song_nobody_opened_asks_for_that_place_first() {
        let (target, asked) = sounding(true).await;
        let base = near(&target).await;
        let answer = reqwest::Client::new().get(format!("{base}/sound/7?token=t")).header("range", "bytes=600000-").send().await.unwrap();
        assert_eq!(answer.headers()["content-type"], "audio/x-rbxport-sound");
        assert_eq!(answer.headers()["access-control-expose-headers"], "content-range", "the page reads the song's length there");
        let bytes = answer.bytes().await.unwrap();
        assert!(!bytes.is_empty() && bytes.iter().zip(600_000_u64..).all(|(byte, at)| u64::from(*byte) == at % 251));
        assert_eq!(asked.lock()[0], "/sound/7 589824-638975");
        assert!(!asked.lock().iter().any(|line| line.contains("/audio/")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_warmed_is_what_the_host_can_play() {
        for (has, wanted) in [(true, "/sound/7 0-49151"), (false, "/audio/7 0-49151")] {
            let (target, asked) = sounding(has).await;
            let base = near(&target).await;
            reqwest::Client::new().post(format!("{base}/near/warm")).header("content-type", "application/json").body(r#"{"tracks":["7"],"token":"t","sound":true}"#).send().await.unwrap();
            let since = Instant::now();
            while !asked.lock().iter().any(|line| line == wanted) && since.elapsed() < Duration::from_secs(5) { tokio::time::sleep(Duration::from_millis(10)).await }
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(asked.lock().last().unwrap(), wanted);
            assert_eq!(asked.lock().iter().any(|line| line.contains("/audio/")), !has);
        }
    }

    /// The page reports the rows on screen as they appear, so one screen can come in several requests.
    #[tokio::test(flavor = "multi_thread")]
    async fn songs_still_on_screen_are_warmed_from_the_top_and_those_scrolled_past_are_not() {
        let asked = Arc::new(Mutex::new(Vec::<u32>::new()));
        let seen = Arc::clone(&asked);
        let app = Router::new().route("/audio/{track}", get(move |Path(track): Path<u32>| {
            let seen = Arc::clone(&seen);
            async move {
                seen.lock().push(track);
                tokio::time::sleep(Duration::from_millis(50)).await;
                (StatusCode::PARTIAL_CONTENT, [("content-range", "bytes 0-9/10"), (REVISION, "one")], vec![0_u8; 10])
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = near(&listener.local_addr().unwrap().to_string()).await;
        tokio::spawn(async move { axum::serve(listener, app).await });
        let show = |tracks: std::ops::Range<u32>| {
            let body = serde_json::json!({ "tracks": tracks.map(|track| track.to_string()).collect::<Vec<_>>(), "token": "t" }).to_string();
            reqwest::Client::new().post(format!("{base}/near/warm")).header("content-type", "application/json").body(body).send()
        };
        let warmed = |tracks: std::ops::Range<u32>| tracks.filter(|track| asked.lock().contains(track)).count();
        // A Mac that runs a hundred tests beside this one takes its time.
        let all = async |tracks: std::ops::Range<u32>| {
            let since = Instant::now();
            while warmed(tracks.clone()) < tracks.len() && since.elapsed() < Duration::from_secs(20) { tokio::time::sleep(Duration::from_millis(10)).await }
        };

        show(0..15).await.unwrap();
        show(15..20).await.unwrap();
        all(0..20).await;
        assert_eq!(warmed(0..20), 20, "one screen in two requests");

        show(300..360).await.unwrap();
        all(300..360).await;
        let order: Vec<usize> = asked.lock().iter().filter(|track| **track >= 300).map(|track| *track as usize - 300).collect();
        let late: Vec<_> = order.iter().enumerate().filter(|(at, row)| *at >= **row + WARMING).collect();
        assert!(order.len() == 60 && late.is_empty(), "the top of the screen comes first, late (place, row): {late:?}");

        show(100..196).await.unwrap();
        show(200..296).await.unwrap();
        all(200..296).await;
        assert_eq!(warmed(200..296), 96, "the screen it stopped at");
        assert!(warmed(100..196) <= 2 * WARMING, "{} songs scrolled past", warmed(100..196));
    }

    /// WebKit starts a WAV, AIFF or MP4 only once it has seen the end of the file.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_screen_shown_last_is_warmed_before_what_still_waits_of_the_one_before() {
        let asked = Arc::new(Mutex::new(Vec::<u32>::new()));
        let seen = Arc::clone(&asked);
        let app = Router::new().route("/audio/{track}", get(move |Path(track): Path<u32>| {
            let seen = Arc::clone(&seen);
            async move {
                seen.lock().push(track);
                tokio::time::sleep(Duration::from_millis(100)).await;
                (StatusCode::PARTIAL_CONTENT, [("content-range", "bytes 0-9/10"), (REVISION, "one")], vec![0_u8; 10])
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = near(&listener.local_addr().unwrap().to_string()).await;
        tokio::spawn(async move { axum::serve(listener, app).await });
        for screen in [100..140, 0..20_u32] {
            let body = serde_json::json!({ "tracks": screen.map(|track| track.to_string()).collect::<Vec<_>>(), "token": "t" }).to_string();
            reqwest::Client::new().post(format!("{base}/near/warm")).header("content-type", "application/json").body(body).send().await.unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let since = Instant::now();
        while asked.lock().len() < 60 && since.elapsed() < Duration::from_secs(5) { tokio::time::sleep(Duration::from_millis(10)).await }
        let asked = asked.lock().clone();
        assert_eq!(asked.len(), 60, "each once");
        // The last of the new ones are asked for side by side with the next of the old ones.
        assert!((0..20).all(|track| asked[WARMING..20 + 2 * WARMING].contains(&track)), "{asked:?}");
    }

    /// On a slow line the songs of one screen come in one after another, and the next to be played is often on its way.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_press_on_play_takes_the_song_that_is_about_to_arrive() {
        const SLOW: Duration = Duration::from_millis(2400);
        // The host is slow to answer at all, or to send what it began.
        for begins_at_once in [false, true] {
            let app = Router::new().route("/sound/{track}", get(move || async move {
                if !begins_at_once { tokio::time::sleep(SLOW).await }
                let late = futures_util::stream::once(async move {
                    if begins_at_once { tokio::time::sleep(SLOW).await }
                    Ok::<_, std::io::Error>(Bytes::from(vec![7_u8; 49_152]))
                });
                (StatusCode::PARTIAL_CONTENT, [("content-range", "bytes 0-49151/1000000"), ("content-type", super::super::sound::KIND), (REVISION, "one")], Body::from_stream(late))
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = near(&listener.local_addr().unwrap().to_string()).await;
            tokio::spawn(async move { axum::serve(listener, app).await });
            let client = reqwest::Client::new();
            client.post(format!("{base}/near/warm")).header("content-type", "application/json").body(r#"{"tracks":["7"],"token":"t","sound":true}"#).send().await.unwrap();
            tokio::time::sleep(SLOW * 2 / 3).await;
            let pressed = Instant::now();
            let answer = client.get(format!("{base}/sound/7?token=t")).header("range", "bytes=0-9").send().await.unwrap();
            assert_eq!(answer.bytes().await.unwrap(), vec![7_u8; 10]);
            assert!(pressed.elapsed() < SLOW * 2 / 3, "{:?} after the press, begins at once: {begins_at_once}", pressed.elapsed());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_list_whose_answer_stops_in_the_middle_comes_with_the_next_one() {
        const STUCK: Duration = Duration::from_secs(4);
        let asked = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&asked);
        let app = Router::new().route("/rows/{view}", get(move || {
            let first = count.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                Body::from_stream(futures_util::stream::iter([false, first]).then(|stuck| async move {
                    if stuck { tokio::time::sleep(STUCK).await }
                    Ok::<_, std::io::Error>(Bytes::from_static(b"rows"))
                }))
            }
        })).route("/invoke/fetch_rows", post(|| tokio::time::sleep(STUCK)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = near(&listener.local_addr().unwrap().to_string()).await;
        tokio::spawn(async move { axum::serve(listener, app).await });
        // The page asks for single pages of rows at the same moment.
        let beside = tokio::spawn(reqwest::Client::new().post(format!("{base}/invoke/fetch_rows")).body("{}").send());
        tokio::time::sleep(Duration::from_millis(20)).await;
        let began = Instant::now();
        assert_eq!(reqwest::get(format!("{base}/rows/3?from=0&len=9")).await.unwrap().text().await.unwrap(), "rowsrows");
        assert!(began.elapsed() < STUCK / 2, "{:?}", began.elapsed());
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        reqwest::get(format!("{base}/rows/3?from=2048&len=9")).await.unwrap().text().await.unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), 3, "the rest of a long list once");
        beside.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_song_is_warmed_while_a_list_is_on_its_way_and_all_are_after_it() {
        let asked = Arc::new(Mutex::new(Vec::<(Instant, u32)>::new()));
        let seen = Arc::clone(&asked);
        let app = Router::new().route("/audio/{track}", get(move |Path(track): Path<u32>| {
            let seen = Arc::clone(&seen);
            async move {
                seen.lock().push((Instant::now(), track));
                tokio::time::sleep(Duration::from_millis(60)).await;
                (StatusCode::PARTIAL_CONTENT, [("content-range", "bytes 0-9/10"), (REVISION, "one")], vec![0_u8; 10])
            }
        })).route("/artwork/{track}", get(|| async { "cover" })).route("/rows/{view}", get(|| async {
            // It is answered at once, and its last rows come late.
            Body::from_stream(futures_util::stream::iter([0, 1500]).then(|wait| async move {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                Ok::<_, std::io::Error>(Bytes::from_static(b"rows"))
            }))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = near(&listener.local_addr().unwrap().to_string()).await;
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = reqwest::Client::new();
        let body = serde_json::json!({ "tracks": (0..40).map(|track| track.to_string()).collect::<Vec<_>>(), "token": "t" }).to_string();
        client.post(format!("{base}/near/warm")).header("content-type", "application/json").body(body).send().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let from = Instant::now();
        let later = client.get(format!("{base}/artwork/7"));
        let cover = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(later.send().await.unwrap().text().await.unwrap(), "cover");
            Instant::now()
        });
        assert_eq!(client.get(format!("{base}/rows/3")).send().await.unwrap().text().await.unwrap(), "rowsrows");
        let to = Instant::now();
        let covered = cover.await.unwrap() - from;
        assert!(covered >= Duration::from_millis(1500), "a cover after {covered:?}, before the last rows");
        let during = asked.lock().iter().filter(|(at, _)| *at > from + Duration::from_millis(500) && *at < from + Duration::from_millis(1400)).count();
        assert_eq!(during, 0, "songs asked for before the last rows");
        let all = || (0..40).all(|track| asked.lock().iter().any(|(_, asked)| *asked == track));
        while !all() && to.elapsed() < Duration::from_secs(20) { tokio::time::sleep(Duration::from_millis(10)).await }
        assert!(all(), "{:?}", asked.lock().len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_warm_song_has_what_a_player_needs_to_start() {
        for (head, end) in [(&b"RIFF____WAVE"[..], 1), (b"FORM____AIFF", 1), (b"____ftypM4A ", 2), (b"ID3\x04\0\0\0\0\0\0", 0), (b"fLaC", 0)] {
            let dir = tempfile::tempdir().unwrap();
            let song = dir.path().join("a.wav");
            let mut bytes: Vec<u8> = (0..1_000_000_u32).map(|n| (n / 3) as u8).collect();
            bytes[..head.len()].copy_from_slice(head);
            std::fs::write(&song, &bytes).unwrap();
            let (target, asked) = host(song, Arc::new(Mutex::new("one".into()))).await;
            let base = near(&target).await;
            warmed(&base).await;
            tokio::time::sleep(Duration::from_millis(400)).await;
            let before = asked.load(Ordering::SeqCst);
            assert_eq!(before, 1 + u64::from(end > 0), "{head:?}");
            if end > 0 {
                let from = (20 - end + 1) * 49_152;
                assert_eq!(read(&base, Some(&format!("bytes={from}-"))).await.1, bytes[from..], "{head:?}");
                assert!(asked.load(Ordering::SeqCst) <= before + 1, "at most asked whether it is still the song");
            }
        }
    }

    /// WebKit gives an open answer 50 ms to go on before it asks for the end of the song.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_ends_where_the_song_would_have_to_come_from_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("a.wav");
        let bytes: Vec<u8> = b"RIFF".iter().copied().chain((4..1_000_000_u32).map(|n| (n / 3) as u8)).collect();
        std::fs::write(&song, &bytes).unwrap();
        let (target, _) = host(song, Arc::new(Mutex::new("one".into()))).await;
        let base = near(&target).await;
        warmed(&base).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let response = reqwest::Client::new().get(format!("{base}/audio/7?token=t")).header("range", "bytes=0-999999").send().await.unwrap();
        assert_eq!((response.status(), response.headers()["content-range"].to_str().unwrap()), (StatusCode::PARTIAL_CONTENT, "bytes 0-49151/1000000"));
        assert_eq!(response.bytes().await.unwrap(), bytes[..49_152]);
        // From there on it goes in one answer.
        assert_eq!(read(&base, Some("bytes=49152-999999")).await.1, bytes[49_152..]);
        assert_eq!(read(&base, Some("bytes=0-999999")).await.1, bytes);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_song_is_warmed_while_a_stick_is_filled() {
        use super::super::fetch::{Host, Session, Waits};
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("a.mp3");
        std::fs::write(&song, vec![1_u8; 100_000]).unwrap();
        let (target, asked) = host(song, Arc::new(Mutex::new("one".into()))).await;
        let base = near(&target).await;
        let host = Host { base: format!("http://{target}"), name: "m5.example.ts.net".into(), token: "t".into(), version: "v".into(), waits: Waits::default() };
        let sync = Session::new(host, Arc::default(), Box::new(|| true), Box::new(|_| {}));
        warmed(&base).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert_eq!(read(&near(&target).await, Some("bytes=0-9")).await.1, [1; 10], "what is played comes all the same");
        let played = asked.load(Ordering::SeqCst);
        drop(sync);
        let since = Instant::now();
        while asked.load(Ordering::SeqCst) == played && since.elapsed() < Duration::from_secs(5) { tokio::time::sleep(Duration::from_millis(50)).await }
        assert!(asked.load(Ordering::SeqCst) > played, "and the song is warmed after it");
    }

    /// A host that takes as long for its n-th question, and for its range, as `takes` says, and the ranges it was asked for.
    async fn moody(song: PathBuf, revision: impl Fn(usize) -> &'static str + Send + Sync + 'static, takes: impl Fn(usize, &str) -> Duration + Send + Sync + 'static) -> (String, Arc<Mutex<Vec<String>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (log, how) = (Arc::clone(&asked), Arc::new((revision, takes)));
        let app = Router::new().route("/audio/{track}", get(move |request: Request| {
            let (song, how) = (song.clone(), Arc::clone(&how));
            let range = request.headers()["range"].to_str().unwrap()["bytes=".len()..].to_owned();
            let n = { let mut log = log.lock(); log.push(range.clone()); log.len() - 1 };
            async move {
                tokio::time::sleep(how.1(n, &range)).await;
                let revision = how.0(n);
                if super::super::server::query_value(request.uri(), "rev").is_some_and(|rev| rev != revision) {
                    return StatusCode::PRECONDITION_FAILED.into_response();
                }
                let mut response = ServeFile::new(song.with_extension(revision)).oneshot(request).await.unwrap().map(Body::new);
                response.headers_mut().insert(REVISION, HeaderValue::from_str(revision).unwrap());
                response
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move { axum::serve(listener, app).await });
        (target, asked)
    }

    /// A WAV of a million bytes, as recording `revision`.
    fn wav(dir: &std::path::Path, revision: &str, fill: u8) -> (PathBuf, Vec<u8>) {
        let bytes: Vec<u8> = b"RIFF".iter().copied().chain((4..1_000_000).map(|_| fill)).collect();
        std::fs::write(dir.join("a").with_extension(revision), &bytes).unwrap();
        (dir.join("a"), bytes)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_song_nobody_warmed_has_its_start_and_end_asked_for_together() {
        let dir = tempfile::tempdir().unwrap();
        let (song, bytes) = wav(dir.path(), "one", 1);
        let (target, asked) = moody(song, |_| "one", |_, _| Duration::from_millis(90)).await;
        let base = near(&target).await;
        assert_eq!(read(&base, Some("bytes=0-1")).await.1, bytes[..2]);
        // They go out together, so either may arrive first.
        assert!(asked.lock()[..=AT_ONCE].contains(&"0-49151".into()) && asked.lock()[..=AT_ONCE].contains(&"-98304".into()), "{asked:?}");
        assert_eq!(read(&base, Some("bytes=983040-999999")).await.1, bytes[983_040..]);
        assert!(!asked.lock().iter().any(|range| range.starts_with("983040")), "the end is here already: {asked:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_end_of_another_recording_is_not_put_to_the_start_of_this_one() {
        let dir = tempfile::tempdir().unwrap();
        let ((song, _), (_, new)) = (wav(dir.path(), "one", 1), wav(dir.path(), "two", 2));
        // The song is replaced between the first question and the second.
        let (target, asked) = moody(song, |n| if n == 0 { "one" } else { "two" }, |_, _| Duration::ZERO).await;
        let base = near(&target).await;
        let _ = read(&base, Some("bytes=0-1")).await;
        let (status, end) = read(&base, Some("bytes=983040-999999")).await;
        assert!(status == StatusCode::PARTIAL_CONTENT && end == new[983_040..], "{status} {asked:?}");
        assert_eq!(read(&base, None).await.1, new, "all of it is the new one");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_the_network_holds_up_is_asked_again() {
        let dir = tempfile::tempdir().unwrap();
        let (song, bytes) = wav(dir.path(), "one", 1);
        // The first questions get stuck, as on Wi-Fi: those for the start, and the one for the end.
        let (target, asked) = moody(song, |_| "one", |n, _| Duration::from_millis(if n <= AT_ONCE { 2_000 } else { 5 })).await;
        let base = near(&target).await;
        let since = Instant::now();
        assert_eq!(read(&base, Some("bytes=0-1")).await.1, bytes[..2]);
        assert!(since.elapsed() < Duration::from_millis(1_500), "{:?} {asked:?}", since.elapsed());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_network_that_is_always_slow_is_not_asked_again() {
        let dir = tempfile::tempdir().unwrap();
        let (song, _) = wav(dir.path(), "one", 1);
        let (target, asked) = moody(song, |_| "one", |_, _| Duration::from_millis(250)).await;
        let near = Near::new(&target);
        // Until it is known how slow, some are.
        for _ in 0..15 { let _ = near.ask("7", "t", None, 0, Some(0), true).await; }
        let before = asked.lock().len();
        for _ in 0..5 { let _ = near.ask("7", "t", None, 0, Some(0), true).await; }
        // One may be late on a busy Mac.
        assert!(asked.lock().len() <= before + 5 * AT_ONCE + 1, "{} for 5", asked.lock().len() - before);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_player_with_nothing_in_hand_is_asked_for_three_times_at_once_and_one_that_plays_on_once() {
        let dir = tempfile::tempdir().unwrap();
        let (song, bytes) = wav(dir.path(), "one", 1);
        let (target, asked) = moody(song, |_| "one", |_, _| Duration::from_millis(30)).await;
        let base = near(&target).await;
        assert_eq!(read(&base, Some("bytes=0-1")).await.1, bytes[..2]);
        let times = |range: &str| asked.lock().iter().filter(|line| *line == range).count();
        // A jump, and what comes right after it.
        assert_eq!(read(&base, Some("bytes=147456-196607")).await.1, bytes[147_456..196_608]);
        assert_eq!(times("147456-196607"), 3, "{asked:?}");
        assert_eq!(read(&base, Some("bytes=196608-540671")).await.1, bytes[196_608..540_672]);
        assert_eq!(times("196608-540671"), 1, "{asked:?}");
        assert_eq!(read(&base, Some("bytes=540672-589823")).await.1, bytes[540_672..589_824]);
        assert_eq!(times("540672-589823"), 1, "{asked:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_player_is_not_refused_while_the_line_breaks_for_a_moment() {
        let dir = tempfile::tempdir().unwrap();
        let (song, bytes) = wav(dir.path(), "one", 1);
        let (host, _) = moody(song, |_| "one", |_, _| Duration::ZERO).await;
        // The line to the host. While it is broken, every connection on it is closed.
        let (breaks, broken) = tokio::sync::watch::channel(false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = near(&listener.local_addr().unwrap().to_string()).await;
        tokio::spawn(async move {
            while let Ok((mut here, _)) = listener.accept().await {
                let (host, mut broken) = (host.clone(), broken.clone());
                tokio::spawn(async move {
                    let mut there = tokio::net::TcpStream::connect(host).await.unwrap();
                    tokio::select! {
                        biased;
                        _ = broken.wait_for(|broken| *broken) => {}
                        _ = tokio::io::copy_bidirectional(&mut here, &mut there) => {}
                    }
                });
            }
        });
        // What is held has played, and the player asks for what comes next.
        assert_eq!(read(&base, Some("bytes=0-1")).await.1, bytes[..2]);
        breaks.send(true).unwrap();
        let next = tokio::spawn(async move { read(&base, Some("bytes=49152-98303")).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        breaks.send(false).unwrap();
        let (status, got) = next.await.unwrap();
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(got, bytes[49_152..98_304]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_player_that_asks_again_at_once_does_not_flood_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let (song, bytes) = wav(dir.path(), "one", 1);
        // The host gives a warm song's start, and then only refuses, as one that loads its library again.
        let refused = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&refused);
        let app = Router::new().route("/audio/{track}", get(move |request: Request| {
            let (song, count) = (song.with_extension("one"), Arc::clone(&count));
            async move {
                if !matches!(request.headers()["range"].to_str().unwrap(), "bytes=0-49151" | "bytes=0-") {
                    count.fetch_add(1, Ordering::Relaxed);
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                ServeFile::new(song).oneshot(request).await.unwrap().map(Body::new)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = near(&listener.local_addr().unwrap().to_string()).await;
        tokio::spawn(async move { axum::serve(listener, app).await });
        assert_eq!(read(&base, Some("bytes=0-1")).await.1, bytes[..2]);
        refused.store(0, Ordering::Relaxed);
        // As WebKit does in mid-song.
        let since = Instant::now();
        while since.elapsed() < Duration::from_millis(1_500) {
            assert_eq!(read(&base, Some("bytes=400000-999999")).await.0, StatusCode::SERVICE_UNAVAILABLE);
        }
        let refused = refused.load(Ordering::Relaxed);
        assert!(refused <= 18, "asked {refused} times in a second and a half");
    }

    /// Plays of track 7, each with the name the page gives it.
    async fn play(base: &str, play: &str, range: &str) -> (StatusCode, Vec<u8>) {
        let response = reqwest::Client::new().get(format!("{base}/audio/7?token=t&play={play}")).header("range", range).send().await.unwrap();
        (response.status(), response.bytes().await.unwrap_or_default().to_vec())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_play_never_goes_on_with_another_recording() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("a.mp3");
        std::fs::write(&song, vec![1_u8; 300_000]).unwrap();
        let revision = Arc::new(Mutex::new("one".to_owned()));
        let (target, _) = host(song.clone(), Arc::clone(&revision)).await;
        let base = near(&target).await;
        assert_eq!(play(&base, "a", "bytes=0-9").await.1, [1; 10]);
        std::fs::write(&song, vec![2_u8; 300_000]).unwrap();
        *revision.lock() = "two".into();
        // The player asks for a song in parts, and takes them for one song.
        let (status, bytes) = play(&base, "a", "bytes=200000-200009").await;
        assert!(!status.is_success() && !bytes.contains(&2), "{status} {bytes:?}");
        assert_eq!(play(&base, "b", "bytes=200000-200009").await.1, [2; 10], "pressed again");
        assert!(!play(&base, "a", "bytes=0-9").await.0.is_success(), "the first play stays over");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_disk_here_does_not_stop_the_play() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp3");
        std::fs::write(&path, vec![1_u8; 300_000]).unwrap();
        let (target, asked) = host(path.clone(), Arc::new(Mutex::new("one".into()))).await;
        let near = Near::new(&target);
        // Its start is held, and nothing more can be written.
        let mut held = vec![false; 7];
        held[0] = true;
        near.remember(&key("audio/7", "t"), Arc::new(Song {
            size: 300_000, kind: None, revision: "one".into(), file: Mutex::new(std::fs::File::open(&path).unwrap()),
            held: Mutex::new(held), unwritten: Mutex::default(), bytes: AtomicU64::new(PIECE), checked: Mutex::new(None), replaced: AtomicBool::new(false),
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = near.router();
        tokio::spawn(async move { axum::serve(listener, router).await });
        let whole = reqwest::Client::new().get(format!("{base}/audio/7?token=t")).send().await.unwrap().bytes();
        let ended = tokio::time::timeout(Duration::from_secs(5), whole).await;
        assert!(ended.is_ok(), "still asking, {} times so far", asked.load(Ordering::SeqCst));
        assert_eq!(ended.unwrap().unwrap(), vec![1_u8; 300_000]);
        assert!(asked.load(Ordering::SeqCst) <= 4, "the rest in one go, and whether it is still the song");
    }

    /// A host that makes each edit and then breaks the connection instead of answering.
    fn dropping(answer: &'static str) -> (String, Arc<AtomicU64>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target = listener.local_addr().unwrap().to_string();
        let made = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&made);
        std::thread::spawn(move || for socket in listener.incoming() {
            let mut socket = socket.unwrap();
            let mut head = [0_u8; 4096];
            let read = socket.read(&mut head).unwrap_or(0);
            if head[..read].starts_with(b"POST /invoke/") {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 20\r\n\r\n{\"id\"");
            } else {
                let _ = socket.write_all(answer.as_bytes());
            }
        });
        (target, made)
    }

    async fn edit(target: &str) -> (StatusCode, String) {
        let base = near(target).await;
        let response = reqwest::Client::new().post(format!("{base}/invoke/create_playlist")).header("x-rbxport-once", "run.1").body("{}").send().await.unwrap();
        (response.status(), response.text().await.unwrap_or_default())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_whose_answer_was_lost_is_not_called_failed_nor_made_twice() {
        let (target, made) = dropping("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 8\r\nconnection: close\r\n\r\n{\"id\":7}");
        assert_eq!(edit(&target).await, (StatusCode::OK, r#"{"id":7}"#.into()));
        assert_eq!(made.load(Ordering::SeqCst), 1);
        let (target, _) = dropping("HTTP/1.1 404 Not Found\r\ncontent-length: 23\r\nconnection: close\r\n\r\n{\"kind\":\"neverArrived\"}");
        let (status, said) = edit(&target).await;
        assert!(status == StatusCode::BAD_GATEWAY && said.contains("Nothing was changed"), "{status} {said}");
        // A host from before this, or one that restarted, cannot tell.
        let (target, _) = dropping("HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        let (status, said) = edit(&target).await;
        assert!(status == StatusCode::BAD_GATEWAY && said.contains("may have been made"), "{status} {said}");
    }

    /// A host whose first answer to each path takes `SLOW`, and what it was asked, with the name each question came under.
    async fn holding_up_the_first() -> (String, Arc<Mutex<Vec<(String, String)>>>) {
        let asked: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let log = Arc::clone(&asked);
        let app = Router::new().fallback(move |request: Request| {
            let log = Arc::clone(&log);
            async move {
                let path = request.uri().path().to_owned();
                let name = request.headers().get(super::super::once::HEADER).map_or(String::new(), |name| name.to_str().unwrap().to_owned());
                let first = !log.lock().iter().any(|(seen, _)| *seen == path);
                log.lock().push((path.clone(), name));
                if first { tokio::time::sleep(SLOW).await }
                axum::body::to_bytes(request.into_body(), 1000).await.unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move { axum::serve(listener, app).await });
        (target, asked)
    }
    const SLOW: Duration = Duration::from_millis(1500);

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_that_changes_nothing_is_asked_again_when_its_answer_is_late_and_no_other_is() {
        let (target, asked) = holding_up_the_first().await;
        let base = near(&target).await;
        let client = reqwest::Client::new();
        let names = |path: &str| asked.lock().iter().filter(|(seen, _)| seen == path).map(|(_, name)| name.clone()).collect::<Vec<_>>();
        let call = |path: &str| client.post(format!("{base}{path}")).body("which").send();

        let began = Instant::now();
        assert_eq!(call("/invoke/track_details").await.unwrap().text().await.unwrap(), "which");
        assert_eq!(client.get(format!("{base}/rows/3?from=0")).send().await.unwrap().status(), StatusCode::OK);
        // Asked twice, a list would be opened twice, so the host has to know both for one.
        assert_eq!(call("/invoke/open_view").await.unwrap().text().await.unwrap(), "which");
        assert!(began.elapsed() < SLOW, "{:?} for three calls", began.elapsed());
        assert!(names("/invoke/track_details").iter().all(String::is_empty));
        let opened = names("/invoke/open_view");
        assert!(opened.len() > 1 && !opened[0].is_empty() && opened.iter().all(|name| *name == opened[0]), "{opened:?}");
        call("/invoke/open_view").await.unwrap();
        assert_ne!(names("/invoke/open_view").last(), opened.first(), "another list");

        // An edit goes once. So does a cover: many load together, and a slow line has no room for them twice.
        let edit = client.post(format!("{base}/invoke/create_playlist")).header(super::super::once::HEADER, "run.1").body("{}").send();
        let cover = client.get(format!("{base}/artwork/7")).send();
        let (edit, cover) = tokio::join!(edit, cover);
        assert_eq!((edit.unwrap().status(), cover.unwrap().status()), (StatusCode::OK, StatusCode::OK));
        assert_eq!((names("/invoke/create_playlist"), names("/artwork/7").len()), (vec!["run.1".to_owned()], 1));
    }

    /// Counts in a process of its own, for every test here shares one.
    #[test]
    fn songs_kept_leave_room_for_connections() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fork::near::tests::keeping_songs_with_the_files_launchd_gives", "--ignored", "--nocapture"]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}\n{}", String::from_utf8_lossy(&out.stderr));
    }

    /// Each song kept has an open file. A window that shows many songs keeps `SONGS` of them, and an app starts with 256
    /// files. Once those are used up no connection opens, the page takes the host for gone, and starts over in mid-song.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "lowers the limit of its whole process, so the test above runs it alone"]
    #[allow(unsafe_code)]
    async fn keeping_songs_with_the_files_launchd_gives() {
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: both calls get a live struct of their own.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit), 0);
            limit.rlim_cur = 256;
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit), 0);
        }
        let (target, _) = sounding(true).await;
        let base = near(&target).await;
        let client = reqwest::Client::new();
        for song in 0..SONGS + 20 {
            let answer = client.get(format!("{base}/sound/{song}?token=t")).header("range", "bytes=0-9").send().await.unwrap();
            assert_eq!(answer.status(), StatusCode::PARTIAL_CONTENT, "song {song}");
        }
        // What a page opens beside them: its connections, and as many to the host.
        let mut lines = Vec::new();
        for _ in 0..60 {
            lines.push(tokio::net::TcpStream::connect(&target).await.unwrap());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn everything_else_passes_through_and_a_wrong_token_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("a.mp3");
        std::fs::write(&song, b"abc").unwrap();
        let (target, _) = host(song, Arc::new(Mutex::new("one".into()))).await;
        let base = near(&target).await;
        let client = reqwest::Client::new();
        let echoed = client.post(format!("{base}/invoke/echo")).body("hello").send().await.unwrap();
        assert_eq!(echoed.headers()["access-control-allow-origin"], "*");
        assert_eq!(echoed.text().await.unwrap(), "hello");
        assert_eq!(client.request(reqwest::Method::OPTIONS, format!("{base}/invoke/echo")).send().await.unwrap().status(), StatusCode::NO_CONTENT);
        assert_eq!(read(&base, None).await.1, b"abc");
        assert_eq!(client.get(format!("{base}/audio/7?token=wrong")).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn sound_starts_after_the_tag() {
        assert_eq!(sound_at(b"ID3\x04\0\0\0\x02\x01\x00rest"), 10 + (2 << 14) + (1 << 7));
        assert_eq!(sound_at(b"RIFF"), 0);
    }
}
