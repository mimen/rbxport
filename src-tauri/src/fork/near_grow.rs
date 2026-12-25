//! What a client's page loads from its host, kept near.
//!
//! The page talks to a port on this Mac (`forward.rs`). Requests go on from
//! here over connections that stay open, so none waits for a new one, and
//! the browser's CORS question before each is answered here. A song's bytes
//! are kept as they pass, and the start of each song the page says it is
//! showing (`POST /near/warm`) is fetched before anyone presses play.

use std::collections::HashMap;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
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
/// Pieces in one answer that has to come from the host. WebKit ends a jump in a WAV after about 450 KB, and in
/// an MP3 once an answer is complete. What is on its way when a player goes elsewhere is no more than this.
const ANSWER_PIECES: u64 = 8;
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
    /// Where the last answer from the host ended, and how many pieces it had.
    went: Mutex<(u64, u64)>,
}

impl Song {
    /// Where a question for all up to piece `last` ends: nowhere, if that is the song's own.
    fn until(&self, last: u64) -> Option<u64> {
        (last < self.size.saturating_sub(1) / PIECE).then(|| (last + 1) * PIECE - 1)
    }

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
            kind: response.headers().get(header::CONTENT_TYPE).cloned().map(playable),
            revision: text(REVISION).unwrap_or_default(),
            file: Mutex::new(tempfile::tempfile().map_err(|_| Lost::Gone)?),
            held: Mutex::new(vec![false; usize::try_from(size.div_ceil(PIECE)).map_err(|_| Lost::Gone)?]),
            unwritten: Mutex::default(),
            bytes: AtomicU64::new(0),
            checked: Mutex::new(None),
            replaced: AtomicBool::new(false),
            went: Mutex::default(),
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
    async fn open(&self, key: &str, track: &str, token: &str) -> Result<Arc<Song>, Lost> {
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
        let question = || client.get(format!("{}/audio/{track}", self.base)).query(&[("token", token)]).header("range", format!("bytes=-{}", 2 * PIECE));
        let response = tokio::time::timeout(ANSWER, self.soonest(question)).await.ok()?.ok().filter(|response| response.status() == StatusCode::PARTIAL_CONTENT)?;
        let text = |name: &str| response.headers().get(name).and_then(|value| value.to_str().ok()).map(str::to_owned);
        let from = text("content-range")?.strip_prefix("bytes ")?.split('-').next()?.parse().ok()?;
        Some((text(REVISION).unwrap_or_default(), from, response.bytes().await.ok()?))
    }

    /// Piece `index`, which a player asks for with all up to `last`. One question
    /// brings them, and what is still to come of its answer is returned. The
    /// host says in that answer whether this is still the song. Until then
    /// nothing is taken that another download brings, which may be of the old one.
    async fn reach(&self, song: &Arc<Song>, track: &str, token: &str, index: u64, last: u64) -> Result<(Bytes, Coming), Lost> {
        let (_, mut response) = self.ask(track, token, Some(song), index * PIECE, song.until(last), true).await?;
        let mut pieces = Pieces { song: Arc::clone(song), index, waiting: Vec::new() };
        loop {
            if let Some(piece) = song.piece(index) {
                return Ok((piece, Coming { response, pieces }));
            }
            let Ok(Ok(Some(chunk))) = tokio::time::timeout(ANSWER, response.chunk()).await else { return Err(Lost::Gone) };
            pieces.take(&chunk);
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

/// The rest of an answer, and the piece it is at.
struct Coming {
    response: reqwest::Response,
    pieces: Pieces,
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
        let song = match near.known(&key) {
            Some(song) => song,
            None => match near.open(&key, &track, &token).await {
                Ok(song) => song,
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
        // One that has to come from the host is half a megabyte long.
        let gap = (from / PIECE..=to / PIECE).find(|index| !song.has(*index));
        let to = match gap {
            Some(gap) if !whole && held.is_some() => gap * PIECE - 1,
            Some(gap) if !whole => {
                // Twice as long each time the player reads straight on.
                let mut went = song.went.lock();
                let pieces = if went.0 == from { went.1 * 2 } else { ANSWER_PIECES };
                let to = to.min((gap + pieces) * PIECE - 1);
                *went = (to + 1, pieces);
                to
            }
            _ => to,
        };
        let mut failures = 0;
        let (first, coming) = match held {
            Some(piece) => (piece, None),
            None => match loop {
                match near.reach(&song, &track, &token, from / PIECE, to / PIECE).await {
                    // Outlasts a line that breaks for a moment, as `play` does.
                    Err(Lost::Gone) if failures < 3 => failures += 1,
                    came => break came,
                }
                tokio::time::sleep(REFUSAL).await;
            } {
                Ok((piece, coming)) => (piece, Some(coming)),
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
async fn play(near: Arc<Near>, song: Arc<Song>, track: String, token: String, key: String, from: u64, to: u64, first: Bytes, coming: Option<Coming>, send: tokio::sync::mpsc::Sender<std::io::Result<Bytes>>) {
    let cut = |index: u64, piece: &Bytes| {
        let start = index * PIECE;
        let a = usize::try_from(from.saturating_sub(start)).unwrap_or(0).min(piece.len());
        let b = usize::try_from((to + 1).saturating_sub(start)).unwrap_or(0).min(piece.len());
        piece.slice(a..b.max(a))
    };
    let (mut index, last) = (from / PIECE, to / PIECE);
    let mut piece = Some(first);
    let (mut coming, mut pieces) = match coming {
        Some(Coming { response, pieces }) => (Some(response), pieces),
        None => (None, Pieces { song: Arc::clone(&song), index, waiting: Vec::new() }),
    };
    let mut failures = 0;
    near.check(&song, &track, &token, &key);
    while index <= last {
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
            match near.ask(&track, &token, Some(&song), index * PIECE, song.until(last), true).await {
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
            chunk = tokio::time::timeout(ANSWER, response.chunk()) => match chunk {
                Ok(Ok(Some(chunk))) => { failures = 0; pieces.take(&chunk); }
                _ => { coming = None; failures += 1; if failures > 3 { let _ = send.send(Err(std::io::ErrorKind::ConnectionReset.into())).await; return; } }
            },
        }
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
            let Ok(song) = near.hold(&key, &track, &token, 0, 0, false).await else { return };
            if near.warm_gen.load(Ordering::Relaxed) != generation {
                return;
            }
            let Some(head) = song.piece(0) else { return };
            let (sound, last) = (sound_at(&head) / PIECE, song.size.saturating_sub(1) / PIECE);
            // Sound begins after the tag, which holds the cover and can be long.
            if (1..=last).contains(&sound) {
                let _ = near.hold(&key, &track, &token, sound, sound, false).await;
            }
            let end = end_needed(&head);
            if end > 0 {
                let _ = near.hold(&key, &track, &token, (last + 1).saturating_sub(end), last, false).await;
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

