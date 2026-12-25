//! What a client's page loads from its host, kept near.
//!
//! The page talks to a port on this Mac (`forward.rs`). Requests go on from
//! here over connections that stay open, so none waits for a new one, and
//! the browser's CORS question before each is answered here. A song's bytes
//! are kept as they pass, and the start of each song the page says it is
//! showing (`POST /near/warm`) is fetched before anyone presses play.

use std::collections::HashMap;
use std::future::Future;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use futures_util::StreamExt as _;
use parking_lot::Mutex;

use super::fetch;

/// Songs are fetched and kept in pieces of this size.
const PIECE: u64 = 64 * 1024;
/// Warmed songs at once, few enough that the first ones finish soon on a slow line.
const WARMING: usize = 6;
/// Songs remembered, the least recently used forgotten first.
const SONGS: usize = 200;
/// Preview bytes kept at once; leaves plenty of headroom under the client's 20 GB limit.
const CACHE_BYTES: u64 = 1024 * 1024 * 1024;
/// Pieces of one song kept in memory when this Mac's disk takes no more, enough for any one chunk from the host.
const UNWRITTEN: usize = 32;
/// Songs warmed from one screen view.
const WARM_LIMIT: usize = 32;
const ANSWER: Duration = Duration::from_secs(10);
/// Before a question that failed is asked again, and before a player hears that it is refused.
const REFUSAL: Duration = Duration::from_millis(300);
/// Pieces in one answer to the player that has to come from the host. WebKit ends a jump in an MP3 only when an
/// answer is complete, and one in a WAV after about 450 KB.
const ANSWER_PIECES: u64 = 8;
/// How long the host's answer is kept for the player's next question, which comes within milliseconds.
const PARKED: Duration = Duration::from_secs(1);
/// Pieces an answer may lag behind what is needed. Further back, a new question is sooner there.
const BEHIND: u64 = 4;
pub const REVISION: &str = "x-rbxport-revision";

static CLIENT: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| {
    reqwest::Client::builder().no_proxy().connect_timeout(Duration::from_secs(3)).tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(15)).pool_idle_timeout(Duration::from_secs(300)).build().ok()
});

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
    /// Another piece is here.
    arrived: tokio::sync::Notify,
    /// Answers of the host that go on past what a player was given, kept for its next question.
    parked: Mutex<Vec<(u64, Line)>>,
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
const ASKS: usize = 3;

/// The road to one host.
pub struct Near {
    base: String,
    songs: Songs,
    /// The name the page gave each play (`remoteAudioUrl`), and the revision it began with.
    plays: Mutex<Vec<(String, String)>>,
    warm: tokio::sync::Semaphore,
    warm_gen: AtomicU64,
    usual: Usual,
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

impl Near {
    pub fn new(target: &str) -> Arc<Self> {
        Arc::new(Self {
            base: format!("http://{target}"),
            songs: Songs::default(),
            plays: Mutex::default(),
            warm: tokio::sync::Semaphore::new(WARMING),
            warm_gen: AtomicU64::new(0),
            usual: Usual(AtomicU64::new(80_000)),
        })
    }

    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/audio/{track}", get(audio))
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
    async fn soonest(&self, question: impl Fn() -> reqwest::RequestBuilder) -> reqwest::Result<reqwest::Response> {
        let since = Instant::now();
        let mut asked = futures_util::stream::FuturesUnordered::new();
        asked.push(question().send());
        let mut times = 1;
        loop {
            tokio::select! {
                Some(answer) = asked.next() => {
                    if answer.is_ok() {
                        self.usual.saw(since.elapsed());
                    }
                    if answer.is_ok() || asked.is_empty() {
                        return answer;
                    }
                }
                () = tokio::time::sleep(self.usual.late()), if times < ASKS => {
                    times += 1;
                    asked.push(question().send());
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
        let question = || client.get(format!("{}/audio/{track}", self.base)).query(&query).header("range", &range);
        let sent = async { if awaited { self.soonest(question).await } else { question().send().await } };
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
            kind: response.headers().get(header::CONTENT_TYPE).cloned(),
            revision: text(REVISION).unwrap_or_default(),
            file: Mutex::new(tempfile::tempfile().map_err(|_| Lost::Gone)?),
            held: Mutex::new(vec![false; usize::try_from(size.div_ceil(PIECE)).map_err(|_| Lost::Gone)?]),
            unwritten: Mutex::default(),
            bytes: AtomicU64::new(0),
            checked: Mutex::new(None),
            replaced: AtomicBool::new(false),
            arrived: tokio::sync::Notify::new(),
            parked: Mutex::default(),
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
    /// for together with its start, so a format whose player needs both waits
    /// once. What is still to come after the first piece is returned.
    async fn open(&self, key: &str, track: &str, token: &str) -> Result<(Arc<Song>, Line), Lost> {
        let start = async {
            let (song, response) = self.ask(track, token, None, 0, None, true).await?;
            let song = Arc::new(song.ok_or(Lost::Gone)?);
            self.remember(key, Arc::clone(&song));
            let pieces = Pieces { song: Arc::clone(&song), index: 0, waiting: Vec::new() };
            let mut line = Line::Open { end: song.size.saturating_sub(1) / PIECE, response, pieces };
            while !song.has(0) {
                if line.next(&song).await.is_err() {
                    line = Line::Idle;
                    break;
                }
            }
            Ok::<_, Lost>((song, line))
        };
        let end = self.end(track, token);
        tokio::pin!(start, end);
        let mut came = None;
        let (song, line) = loop {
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
        Ok((song, line))
    }

    /// The last bytes of a track, where they begin, and which recording they are of.
    async fn end(&self, track: &str, token: &str) -> Option<(String, u64, Bytes)> {
        let client = CLIENT.as_ref()?;
        let question = || client.get(format!("{}/audio/{track}", self.base)).query(&[("token", token)]).header("range", format!("bytes=-{}", 2 * PIECE));
        let response = tokio::time::timeout(ANSWER, self.soonest(question)).await.ok()?.ok().filter(|response| response.status() == StatusCode::PARTIAL_CONTENT)?;
        let text = |name: &str| response.headers().get(name).and_then(|value| value.to_str().ok()).map(str::to_owned);
        let from = text("content-range")?.strip_prefix("bytes ")?.split('-').next()?.parse().ok()?;
        Some((text(REVISION).unwrap_or_default(), from, response.bytes().await.ok()?))
    }

    /// Fetches pieces `first..=last` unless they are held.
    async fn hold(&self, key: &str, track: &str, token: &str, first: u64, last: u64) -> Result<Arc<Song>, Lost> {
        let known = self.known(key);
        if let Some(song) = &known {
            let last = last.min(song.size.saturating_sub(1) / PIECE);
            if (first..=last).all(|index| song.piece(index).is_some()) {
                return Ok(Arc::clone(song));
            }
        }
        let (new, mut response) = self.ask(track, token, known.as_deref(), first * PIECE, Some((last + 1) * PIECE - 1), false).await?;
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

/// One question to the host for a song from a piece on, up to piece `end`, and its answer as it comes.
enum Line {
    Idle,
    Asked { at: u64, end: u64, answer: Pin<Box<dyn Future<Output = Result<reqwest::Response, Lost>> + Send>> },
    Open { end: u64, response: reqwest::Response, pieces: Pieces },
}

impl Line {
    /// Whether piece `index` comes on this line, and soon.
    fn brings(&self, index: u64) -> bool {
        let (at, end) = match self {
            Self::Idle => return false,
            Self::Asked { at, end, .. } => (*at, *end),
            Self::Open { end, pieces, .. } => (pieces.index, *end),
        };
        (at..=end).contains(&index) && index - at <= BEHIND
    }

    /// Waits for whatever comes next, and says whether it was a part of the song.
    async fn next(&mut self, song: &Arc<Song>) -> Result<bool, Lost> {
        match self {
            Self::Idle => Err(Lost::Gone),
            Self::Asked { at, end, answer } => {
                let (index, end, response) = (*at, *end, answer.as_mut().await?);
                *self = Self::Open { end, response, pieces: Pieces { song: Arc::clone(song), index, waiting: Vec::new() } };
                Ok(false)
            }
            Self::Open { response, pieces, .. } => match tokio::time::timeout(ANSWER, response.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    pieces.take(&chunk);
                    Ok(true)
                }
                _ => Err(Lost::Gone),
            },
        }
    }
}

/// Reads a song for one player, piece after piece: what is held from here, and
/// the rest from the host with one question for all of it.
struct Reader {
    near: Arc<Near>,
    song: Arc<Song>,
    track: String,
    token: String,
    /// The last piece the player asked for.
    end: u64,
    line: Line,
    failures: u32,
}

impl Reader {
    /// Piece `index`, from whichever download has it first.
    async fn piece(&mut self, index: u64) -> Result<Bytes, Lost> {
        let song = Arc::clone(&self.song);
        loop {
            // Listens before it looks, so nothing that comes in between is missed.
            let arrived = song.arrived.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            if let Some(piece) = song.piece(index) {
                return Ok(piece);
            }
            if !self.line.brings(index) {
                let mut parked = song.parked.lock();
                let kept = parked.iter().position(|(_, line)| line.brings(index)).map(|at| parked.remove(at).1);
                self.line = kept.unwrap_or_else(|| self.question(index));
            }
            let asked = matches!(self.line, Line::Asked { .. });
            let came = tokio::select! {
                biased;
                came = self.line.next(&song) => came,
                () = arrived => continue,
            };
            match came {
                Ok(true) => self.failures = 0,
                Ok(false) => {}
                // Outlasts a line that breaks for a moment.
                Err(Lost::Gone) if self.failures < 3 => {
                    self.failures += 1;
                    self.line = Line::Idle;
                    if asked {
                        tokio::time::sleep(REFUSAL).await;
                    }
                }
                Err(why) => return Err(why),
            }
        }
    }

    fn question(&self, index: u64) -> Line {
        let (near, song, track, token) = (Arc::clone(&self.near), Arc::clone(&self.song), self.track.clone(), self.token.clone());
        let to = (self.end < song.size.saturating_sub(1) / PIECE).then(|| (self.end + 1) * PIECE - 1);
        let answer = Box::pin(async move { near.ask(&track, &token, Some(&song), index * PIECE, to, true).await.map(|(_, response)| response) });
        Line::Asked { at: index, end: self.end, answer }
    }

    /// Keeps the host's answer for the question that goes on at piece `next`,
    /// for as long as the result is held.
    fn park(&mut self, next: u64) -> Option<Parked> {
        static LAST: AtomicU64 = AtomicU64::new(0);
        self.line.brings(next).then(|| {
            let id = LAST.fetch_add(1, Ordering::Relaxed);
            self.song.parked.lock().push((id, std::mem::replace(&mut self.line, Line::Idle)));
            Parked { song: Arc::clone(&self.song), id }
        })
    }
}

struct Parked {
    song: Arc<Song>,
    id: u64,
}

impl Drop for Parked {
    fn drop(&mut self) {
        self.song.parked.lock().retain(|(id, _)| *id != self.id);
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
            self.song.arrived.notify_waiters();
            self.waiting.drain(..whole);
            self.index += 1;
        }
    }
}

/// `bytes=from-to` or `bytes=from-`, the only forms a media element sends.
fn range(headers: &HeaderMap, size: u64) -> Option<(u64, u64)> {
    let (from, to) = headers.get(header::RANGE)?.to_str().ok()?.strip_prefix("bytes=")?.split_once('-')?;
    let from: u64 = from.parse().ok()?;
    let to = if to.is_empty() { size.checked_sub(1)? } else { to.parse::<u64>().ok()?.min(size.checked_sub(1)?) };
    (from <= to).then_some((from, to))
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
async fn audio(near: State<Arc<Near>>, track: Path<String>, request: Request) -> Response {
    let response = answer(near, track, request).await;
    if !response.status().is_success() {
        tokio::time::sleep(REFUSAL).await;
    }
    response
}

async fn answer(State(near): State<Arc<Near>>, Path(track): Path<String>, request: Request) -> Response {
    let token = token_of(request.uri());
    let key = key(&track, &token);
    let name = super::server::query_value(request.uri(), "play");
    // Twice, because a song replaced since it was warmed starts over as the new one.
    for _ in 0..2 {
        let (song, line) = match near.known(&key) {
            Some(song) => (song, Line::Idle),
            None => match near.open(&key, &track, &token).await {
                Ok(met) => met,
                Err(Lost::Said(response)) => return *response,
                Err(_) => return unreachable(),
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
        // The first piece decides whether this is still the song that was warmed.
        let held = song.piece(from / PIECE);
        // An answer that asks nothing of the host ends where what is held ends, and the player asks for what
        // it needs next. On an answer that stops coming it would first wait 50 ms.
        let gap = (from / PIECE..=to / PIECE).find(|index| !song.has(*index));
        let mut reader = Reader { near: Arc::clone(&near), song: Arc::clone(&song), track: track.clone(), token: token.clone(), end: to / PIECE, line, failures: 0 };
        let to = match gap {
            Some(gap) if !whole && held.is_some() => gap * PIECE - 1,
            Some(gap) if !whole => to.min((gap + ANSWER_PIECES) * PIECE - 1),
            _ => to,
        };
        let first = match held {
            Some(piece) => piece,
            None => match reader.piece(from / PIECE).await {
                Ok(piece) => piece,
                Err(Lost::Replaced) => {
                    near.forget(&key);
                    continue;
                }
                Err(Lost::Said(response)) => return *response,
                Err(Lost::Gone) => return unreachable(),
            },
        };
        if !near.may_have(name.as_deref(), &song) {
            return StatusCode::GONE.into_response();
        }
        let (send, receive) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
        tauri::async_runtime::spawn(play(reader, key.clone(), from, to, first, send));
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
async fn play(mut reader: Reader, key: String, from: u64, to: u64, first: Bytes, send: tokio::sync::mpsc::Sender<std::io::Result<Bytes>>) {
    let cut = |index: u64, piece: &Bytes| {
        let start = index * PIECE;
        let a = usize::try_from(from.saturating_sub(start)).unwrap_or(0).min(piece.len());
        let b = usize::try_from((to + 1).saturating_sub(start)).unwrap_or(0).min(piece.len());
        piece.slice(a..b.max(a))
    };
    let (mut first, mut parked) = (Some(first), None);
    reader.near.check(&reader.song, &reader.track, &reader.token, &key);
    for index in from / PIECE..=to / PIECE {
        let piece = match first.take() {
            Some(piece) => Ok(piece),
            None => tokio::select! {
                () = send.closed() => return,
                piece = reader.piece(index) => piece,
            },
        };
        if matches!(piece, Err(Lost::Replaced)) {
            reader.near.forget(&key);
        }
        let Some(piece) = piece.ok().filter(|_| !reader.song.replaced.load(Ordering::Relaxed)) else {
            // Breaks the response off, which the player reports.
            let _ = send.send(Err(std::io::ErrorKind::ConnectionReset.into())).await;
            return;
        };
        // Before the last piece goes out: the player asks for what follows as soon as it has it.
        if index == to / PIECE {
            parked = reader.park(index + 1);
        }
        if send.send(Ok(cut(index, &piece))).await.is_err() {
            return;
        }
    }
    drop(send);
    if parked.is_some() {
        tokio::time::sleep(PARKED).await;
    }
}

#[derive(serde::Deserialize)]
struct Warm {
    tracks: Vec<String>,
    token: String,
}

/// The page shows these tracks. Replaces the request before it.
async fn warm(State(near): State<Arc<Near>>, Json(asked): Json<Warm>) -> StatusCode {
    let generation = near.warm_gen.fetch_add(1, Ordering::Relaxed) + 1;
    for track in asked.tracks.into_iter().take(WARM_LIMIT).filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())) {
        let (near, token) = (Arc::clone(&near), asked.token.clone());
        tauri::async_runtime::spawn(async move {
            // A stick that is being filled needs the line more.
            while fetch::filling(&near.base) {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let Ok(_turn) = near.warm.acquire().await else { return };
            if near.warm_gen.load(Ordering::Relaxed) != generation {
                return;
            }
            let key = key(&track, &token);
            let Ok(song) = near.hold(&key, &track, &token, 0, 0).await else { return };
            if near.warm_gen.load(Ordering::Relaxed) != generation {
                return;
            }
            let Some(head) = song.piece(0) else { return };
            let (sound, last) = (sound_at(&head) / PIECE, song.size.saturating_sub(1) / PIECE);
            // Sound begins after the tag, which holds the cover and can be long.
            if (1..=last).contains(&sound) {
                let _ = near.hold(&key, &track, &token, sound, sound).await;
            }
            let end = end_needed(&head);
            if end > 0 {
                let _ = near.hold(&key, &track, &token, (last + 1).saturating_sub(end), last).await;
            }
        });
    }
    StatusCode::NO_CONTENT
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

/// The host allows any page with the token, so a question before each request learns nothing.
async fn cors(request: Request, next: axum::middleware::Next) -> Response {
    let asked = request.method() == Method::OPTIONS;
    let mut response = if asked { StatusCode::NO_CONTENT.into_response() } else { next.run(request).await };
    let headers = response.headers_mut();
    for (name, value) in [
        (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, POST, HEAD, OPTIONS"),
        (header::ACCESS_CONTROL_ALLOW_HEADERS, "authorization, content-type, range, x-rbxport-version, x-rbxport-compat, x-rbxport-once"),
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
    let sent = client.request(parts.method, format!("{}{path}", near.base)).headers(headers.clone()).body(body).send().await;
    match (sent, edit) {
        (Ok(response), None) => relay(response),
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
    let (status, mut headers) = (response.status(), response.headers().clone());
    let bytes = response.bytes().await.ok()?;
    for name in headers.keys().filter(|name| for_one_hop(name)).cloned().collect::<Vec<_>>() {
        headers.remove(name);
    }
    let mut response = bytes.into_response();
    *response.status_mut() = status;
    response.headers_mut().extend(headers);
    Some(response)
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
        for (from, to) in [(0, 999_999), (65_535, 65_536), (400_001, 700_002), (999_999, 999_999)] {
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

    /// WebKit starts a WAV, AIFF or MP4 only once it has seen the end of the file.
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
                let from = (15 - end + 1) * 65_536;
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
        assert_eq!((response.status(), response.headers()["content-range"].to_str().unwrap()), (StatusCode::PARTIAL_CONTENT, "bytes 0-65535/1000000"));
        assert_eq!(response.bytes().await.unwrap(), bytes[..65_536]);
        // Going on from there, as a player does, it reads whole.
        let mut got = bytes[..65_536].to_vec();
        while got.len() < bytes.len() { got.extend(read(&base, Some(&format!("bytes={}-999999", got.len()))).await.1) }
        assert_eq!(got, bytes);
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
        assert!(asked.lock()[..2].contains(&"0-".into()) && asked.lock()[..2].contains(&"-131072".into()), "{asked:?}");
        assert_eq!(read(&base, Some("bytes=983040-999999")).await.1, bytes[983_040..]);
        assert!(!asked.lock().iter().any(|range| range.starts_with("983040")), "the end is here already: {asked:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_rest_of_a_song_nobody_warmed_comes_with_its_start() {
        let dir = tempfile::tempdir().unwrap();
        let (song, bytes) = wav(dir.path(), "one", 1);
        let (target, asked) = moody(song, |_| "one", |_, _| Duration::from_millis(20)).await;
        let base = near(&target).await;
        // As WebKit asks.
        assert_eq!(read(&base, Some("bytes=0-1")).await.1, bytes[..2]);
        assert_eq!(read(&base, Some("bytes=0-999999")).await.1, bytes[..65_536]);
        assert_eq!(read(&base, Some("bytes=65536-999999")).await.1, bytes[65_536..589_824]);
        let mut asked: Vec<_> = asked.lock().iter().filter(|range| *range != "0-0").cloned().collect();
        asked.sort();
        asked.dedup();
        assert_eq!(asked, ["-131072", "0-"]);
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
        // The first two questions get stuck, as on Wi-Fi.
        let (target, asked) = moody(song, |_| "one", |n, _| Duration::from_millis(if n < 2 { 2_000 } else { 5 })).await;
        let base = near(&target).await;
        let since = Instant::now();
        assert_eq!(read(&base, Some("bytes=0-1")).await.1, bytes[..2]);
        assert!(since.elapsed() < Duration::from_millis(1_500), "{:?} {asked:?}", since.elapsed());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_network_that_is_always_slow_is_not_asked_twice() {
        let dir = tempfile::tempdir().unwrap();
        let (song, _) = wav(dir.path(), "one", 1);
        let (target, asked) = moody(song, |_| "one", |_, _| Duration::from_millis(250)).await;
        let near = Near::new(&target);
        // Until it is known how slow, some are.
        for _ in 0..15 { let _ = near.ask("7", "t", None, 0, Some(0), true).await; }
        let before = asked.lock().len();
        for _ in 0..5 { let _ = near.ask("7", "t", None, 0, Some(0), true).await; }
        // One may be late on a busy Mac.
        assert!(asked.lock().len() <= before + 6, "{} for 5", asked.lock().len() - before);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_jump_takes_one_question() {
        let dir = tempfile::tempdir().unwrap();
        let (song, bytes) = wav(dir.path(), "one", 1);
        let (target, asked) = moody(song, |_| "one", |_, _| Duration::from_millis(20)).await;
        let base = near(&target).await;
        assert_eq!(read(&base, Some("bytes=0-1")).await.1, bytes[..2]);
        asked.lock().clear();
        // The answer is half a megabyte long. For more, the player asks again, and the host is not asked.
        assert_eq!(read(&base, Some("bytes=400000-999999")).await.1, bytes[400_000..917_504]);
        assert_eq!(read(&base, Some("bytes=917504-999999")).await.1, bytes[917_504..]);
        // A busy Mac may be late to answer, and is asked the same again.
        let mut asked: Vec<_> = asked.lock().iter().filter(|range| *range != "0-0").cloned().collect();
        asked.dedup();
        assert_eq!(asked, ["393216-"], "from the piece it falls in");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_jump_takes_what_another_answer_brings_first() {
        let dir = tempfile::tempdir().unwrap();
        let (song, bytes) = wav(dir.path(), "one", 1);
        // The next part of the song is on its way for the play. The question of the jump hangs.
        let (target, asked) = moody(song, |_| "one", |_, range| Duration::from_millis(if range.starts_with("65536-") { 300 } else if range.starts_with("458752-") { 5_000 } else { 0 })).await;
        let near = Near::new(&target);
        near.open(&key("7", "t"), "7", "t").await.ok().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = near.router();
        tokio::spawn(async move { axum::serve(listener, router).await });
        let first = tokio::spawn({ let base = base.clone(); async move { read(&base, Some("bytes=65536-999999")).await } });
        while !asked.lock().iter().any(|range| range.starts_with("65536-")) { tokio::time::sleep(Duration::from_millis(5)).await }
        let since = Instant::now();
        let jumped = reqwest::Client::new().get(format!("{base}/audio/7?token=t")).header("range", "bytes=500000-999999").send().await.unwrap().chunk().await.unwrap().unwrap();
        assert!(!jumped.is_empty() && since.elapsed() < Duration::from_secs(3), "{:?}", since.elapsed());
        let _ = (first.await, bytes);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn players_that_jump_about_get_the_songs_own_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let bytes: Arc<Vec<u8>> = Arc::new((0..3_000_000_u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect());
        std::fs::write(dir.path().join("a.one"), &*bytes).unwrap();
        let (target, _) = moody(dir.path().join("a"), |_| "one", |n, _| Duration::from_millis(n as u64 * 37 % 60)).await;
        let base = near(&target).await;
        let players = (1..=4_u64).map(|player| {
            let (base, bytes) = (base.clone(), Arc::clone(&bytes));
            tokio::spawn(async move {
                let (client, mut seed) = (reqwest::Client::new(), player);
                let mut below = |most: usize| { seed = seed * 48_271 % 2_147_483_647; seed as usize % most };
                // All four play the same songs at about the same time.
                for track in 0..25 {
                    let mut at = below(bytes.len());
                    for _ in 0..=below(5) {
                        let part = async {
                            let mut response = client.get(format!("{base}/audio/{track}?token=t")).header("range", format!("bytes={at}-")).send().await.unwrap();
                            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
                            // Now and then a player leaves in the middle of an answer.
                            if below(4) == 0 { let _ = response.chunk().await; return None }
                            Some(response.bytes().await.unwrap())
                        };
                        let Some(got) = tokio::time::timeout(Duration::from_secs(5), part).await.expect("an answer in five seconds") else { break };
                        assert!(!got.is_empty() && got == bytes[at..at + got.len()], "track {track} from {at}, {} bytes", got.len());
                        at += got.len();
                        if at == bytes.len() { break }
                    }
                }
            })
        });
        for player in players.collect::<Vec<_>>() { player.await.unwrap() }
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
        let next = tokio::spawn(async move { read(&base, Some("bytes=65536-131071")).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        breaks.send(false).unwrap();
        let (status, got) = next.await.unwrap();
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(got, bytes[65_536..131_072]);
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
                if !matches!(request.headers()["range"].to_str().unwrap(), "bytes=0-65535" | "bytes=0-") {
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
        assert!(refused <= 8, "asked {refused} times in a second and a half");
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
        // What was under way when it was replaced is the first recording, for as long as that is kept.
        tokio::time::sleep(PARKED + Duration::from_millis(100)).await;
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
        let mut held = vec![false; 5];
        held[0] = true;
        near.remember(&key("7", "t"), Arc::new(Song {
            size: 300_000, kind: None, revision: "one".into(), file: Mutex::new(std::fs::File::open(&path).unwrap()),
            held: Mutex::new(held), unwritten: Mutex::default(), bytes: AtomicU64::new(PIECE), checked: Mutex::new(None), replaced: AtomicBool::new(false), arrived: tokio::sync::Notify::new(), parked: Mutex::default(),
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = near.router();
        tokio::spawn(async move { axum::serve(listener, router).await });
        let whole = reqwest::Client::new().get(format!("{base}/audio/7?token=t")).send().await.unwrap().bytes();
        let ended = tokio::time::timeout(Duration::from_secs(5), whole).await;
        assert!(ended.is_ok(), "still asking, {} times so far", asked.load(Ordering::SeqCst));
        assert_eq!(ended.unwrap().unwrap(), vec![1_u8; 300_000]);
        assert!(asked.load(Ordering::SeqCst) <= 2, "the rest in one go");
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
