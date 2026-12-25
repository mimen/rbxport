//! The HTTP side of server mode: a client app's `invoke`, its event
//! subscriptions, and the artwork and audio its `<img>` and `<audio>` load.
//!
//! A command is not re-implemented here. The request becomes the same
//! `InvokeRequest` the webview's IPC would have sent, delivered to the main
//! webview, so it runs through upstream's `generate_handler!` with the
//! argument parsing, state and ACL it always has.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::uri::Authority;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tauri::ipc::{CallbackFn, InvokeBody, InvokeResponse, InvokeResponseBody};
use tauri::webview::InvokeRequest;
use tauri::{AppHandle, Listener, Manager, Runtime};
use tower::ServiceExt as _;
use tower_http::compression::predicate::{NotForContentType, Predicate as _, SizeAbove};
use tower_http::compression::CompressionLayer;
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeFile;

use crate::state::AppState;

use super::{compat, once};

/// The header a client names its build in; the WebSocket, which cannot set
/// headers, sends it as `?v=`.
pub const VERSION_HEADER: &str = "x-rbxport-version";

/// A stick's manifest names every track on it, so it can outgrow axum's 2 MB default.
pub(super) const STICK_FILES_LIMIT: usize = 256 * 1024 * 1024;

pub struct Ctx<R: Runtime> {
    pub app: AppHandle<R>,
    pub token: Arc<str>,
    pub version: Arc<str>,
    /// Changes when the server stops, so open `WebSocket`s close with it.
    pub stop: tokio::sync::watch::Receiver<()>,
}

// By hand: a derive would ask for `R: Clone`, which no runtime is.
impl<R: Runtime> Clone for Ctx<R> {
    fn clone(&self) -> Self {
        Self { app: self.app.clone(), token: Arc::clone(&self.token), version: Arc::clone(&self.version), stop: self.stop.clone() }
    }
}

pub fn router<R: Runtime>(ctx: Ctx<R>) -> Router {
    let versioned = Router::new()
        .route("/invoke/{command}", post(invoke::<R>))
        .route("/answer/{name}", get(once::answer))
        .route("/events", get(events::<R>))
        .route("/rows/{view}", get(rows::<R>))
        .route("/usb/file", get(super::usb::file))
        .route("/usb/awake", get(|| async { StatusCode::NO_CONTENT }))
        .route("/usb/selection", post(super::usb::selection::<R>).layer(DefaultBodyLimit::max(STICK_FILES_LIMIT)))
        .route("/usb/sync-state", post(super::usb::sync_state::<R>).layer(DefaultBodyLimit::max(STICK_FILES_LIMIT)))
        .route_layer(middleware::from_fn_with_state(ctx.clone(), compatible::<R>));
    Router::new()
        .merge(versioned)
        .route("/version", get(version::<R>))
        .route("/artwork/{track}", get(artwork::<R>))
        .route("/audio/{track}", get(audio::<R>))
        .route("/sound/{track}", get(audio::<R>))
        .route_layer(middleware::from_fn_with_state(ctx.clone(), authorized::<R>))
        // Music and covers are compressed already; the rest shrinks to about a sixth.
        .layer(CompressionLayer::new().compress_when(
            SizeAbove::new(1024).and(NotForContentType::const_new("audio/")).and(NotForContentType::IMAGES).and(NotForContentType::const_new("video/")).and(NotForContentType::const_new("application/octet-stream")),
        ))
        .layer(CorsLayer::new().allow_origin(Any).allow_methods(Any).allow_headers(Any))
        .with_state(ctx)
}

/// A refusal in the shape of upstream's `AppErrorDto`, which the client's
/// `IpcError` already reads.
pub(crate) fn refuse(status: StatusCode, kind: &str, message: impl Into<String>) -> Response {
    (status, Json(json!({ "kind": kind, "message": message.into() }))).into_response()
}

pub(crate) fn query_value(uri: &Uri, key: &str) -> Option<String> {
    Query::<HashMap<String, String>>::try_from_uri(uri).ok()?.0.remove(key)
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    value.strip_prefix("Bearer ").map(str::to_owned)
}

fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn from_this_mac(peer: SocketAddr, headers: &HeaderMap) -> bool {
    peer.ip().is_loopback() && !headers.contains_key(header::ORIGIN)
}

/// Tools on this machine (curl, the host's own scripts) need no token. A
/// browser here does, and so does a request to any name but this Mac's own.
/// `Sec-Fetch-Mode` is no sign of a browser: Node's `fetch` sends it too.
fn trusted_local(peer: SocketAddr, headers: &HeaderMap) -> bool {
    let browser = headers.contains_key("sec-fetch-site")
        || headers.get(header::USER_AGENT).is_some_and(|agent| agent.as_bytes().starts_with(b"Mozilla/"));
    from_this_mac(peer, headers) && !browser && headers.get_all(header::HOST).iter().all(names_this_mac)
}

fn names_this_mac(host: &HeaderValue) -> bool {
    let host = host.to_str().ok().and_then(|host| host.parse::<Authority>().ok());
    host.is_some_and(|host| ["127.0.0.1", "localhost", "[::1]"].iter().any(|own| host.host().eq_ignore_ascii_case(own)))
}

async fn authorized<R: Runtime>(
    State(ctx): State<Ctx<R>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let presented = bearer(request.headers()).or_else(|| query_value(request.uri(), "token"));
    let page_or_file = !matches!(request.uri().path(), "/version" | "/events");
    let allowed = match presented {
        Some(token) => same_secret(token.as_bytes(), ctx.token.as_bytes()),
        None => trusted_local(peer, request.headers()),
    };
    tracing::debug!(%peer, path = request.uri().path(), allowed, "library server request");
    if allowed {
        if !page_or_file {
            return next.run(request).await;
        }
        if request.uri().path().starts_with("/usb/") {
            super::idle::AWAKE.stay(super::idle::AWAKE_FOR);
        }
        let mut running = super::idle::SERVER.begin();
        let response = next.run(request).await;
        running.refused = response.status() == StatusCode::CONFLICT;
        if running.refused { response } else { response.map(|body| running.sending(body)) }
    } else {
        refuse(StatusCode::UNAUTHORIZED, "unauthorized", "The host refused the token. Copy it again from the host's Preferences › Server.")
    }
}

async fn compatible<R: Runtime>(
    State(ctx): State<Ctx<R>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let theirs = request
        .headers()
        .get(VERSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| query_value(request.uri(), "v"));
    let number = request
        .headers()
        .get(compat::HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| query_value(request.uri(), "c"));
    // Whether it needed a token is settled by now.
    if theirs.is_none() && number.is_none() && from_this_mac(peer, request.headers()) {
        return next.run(request).await;
    }
    match compat::refusal(number.as_deref(), theirs.as_deref(), &ctx.version) {
        None => next.run(request).await,
        Some(message) => refuse(StatusCode::CONFLICT, "versionMismatch", message),
    }
}

async fn version<R: Runtime>(State(ctx): State<Ctx<R>>) -> Response {
    Json(json!({ "version": &*ctx.version, "compat": compat::COMPAT, "run": &*once::RUN, "gzip": true })).into_response()
}

async fn invoke<R: Runtime>(State(ctx): State<Ctx<R>>, Path(command): Path<String>, headers: HeaderMap, body: Bytes) -> Response {
    if !super::commands::exists(&command) {
        return refuse(StatusCode::NOT_FOUND, "notFound", format!("The host has no command {command}."));
    }
    let args = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(args) => args,
            Err(e) => return refuse(StatusCode::BAD_REQUEST, "badRequest", e.to_string()),
        }
    };
    let work = async move {
        let (status, kind, body) = match dispatch(&ctx.app, command, args).await {
            Ok(InvokeResponseBody::Json(json)) => (StatusCode::OK, "application/json", json.into()),
            Ok(InvokeResponseBody::Raw(bytes)) => (StatusCode::OK, "application/octet-stream", bytes.into()),
            // The command's own rejection: 422 keeps it apart from the transport's.
            Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, "application/json", error.to_string().into()),
        };
        once::Said { status, kind, body }
    };
    match headers.get(once::HEADER).and_then(|name| name.to_str().ok()) {
        Some(name) => once::make(name, work).await,
        None => work.await,
    }.into_response()
}

/// Runs one command as the main webview would have, and waits for its answer.
pub async fn dispatch<R: Runtime>(app: &AppHandle<R>, command: String, args: Value) -> Result<InvokeResponseBody, Value> {
    let internal = |message: &str| json!({ "kind": "internal", "message": message });
    let Some(window) = app.get_webview_window(crate::MAIN_WINDOW) else {
        return Err(internal("The host has no main window."));
    };
    let webview: tauri::Webview<R> = window.as_ref().clone();
    let url = webview.url().map_err(|e| internal(&e.to_string()))?;
    let request = InvokeRequest {
        cmd: command,
        callback: CallbackFn(0),
        error: CallbackFn(1),
        url,
        body: InvokeBody::Json(args),
        headers: HeaderMap::new(),
        invoke_key: app.invoke_key().to_owned(),
    };
    let (answer, answered) = tokio::sync::oneshot::channel();
    // A synchronous command runs on the calling thread, so not a runtime worker.
    tauri::async_runtime::spawn_blocking(move || {
        webview.on_message(
            request,
            Box::new(move |_, _, response, _, _| {
                let _ = answer.send(response);
            }),
        );
    });
    match answered.await {
        Ok(InvokeResponse::Ok(body)) => Ok(body),
        Ok(InvokeResponse::Err(error)) => Err(error.0),
        Err(_) => Err(internal("The command ended without answering.")),
    }
}

async fn events<R: Runtime>(State(ctx): State<Ctx<R>>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| forward(ctx, socket))
}

/// The client names the events it wants, `{"listen":"library:changed"}` and
/// `{"unlisten":…}`; each arrives as `{"event":…,"payload":…}`.
///
/// `{"watch":true}` also sends `rbxfork:state` with the answers the page
/// polls for, whenever one changes, and `rbxfork:alive` while nothing does.
async fn forward<R: Runtime>(mut ctx: Ctx<R>, mut socket: WebSocket) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut listening: HashMap<String, tauri::EventId> = HashMap::new();
    let mut watching: Option<tauri::async_runtime::JoinHandle<()>> = None;
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                let Some(Ok(message)) = incoming else { break };
                let Message::Text(text) = message else { continue };
                let Ok(request) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                if let Some(name) = request.get("listen").and_then(Value::as_str) {
                    if listening.contains_key(name) { continue; }
                    let tx = tx.clone();
                    let event = serde_json::to_string(name).unwrap_or_default();
                    let id = ctx.app.listen_any(name.to_owned(), move |e| {
                        let payload = if e.payload().is_empty() { "null" } else { e.payload() };
                        let _ = tx.send(format!(r#"{{"event":{event},"payload":{payload}}}"#));
                    });
                    listening.insert(name.to_owned(), id);
                } else if let Some(name) = request.get("unlisten").and_then(Value::as_str) {
                    if let Some(id) = listening.remove(name) { ctx.app.unlisten(id); }
                } else if request.get("watch").is_some() && watching.is_none() {
                    watching = Some(tauri::async_runtime::spawn(watch(ctx.app.clone(), tx.clone())));
                }
            }
            Some(text) = rx.recv() => {
                if socket.send(Message::Text(text.into())).await.is_err() { break; }
            }
            _ = ctx.stop.changed() => break,
        }
    }
    if let Some(task) = watching {
        task.abort();
    }
    for id in listening.into_values() {
        ctx.app.unlisten(id);
    }
}

/// What upstream's page polls while idle, and how many half seconds apart.
/// A client's page is answered from these instead of asking the host.
const WATCHED: [(&str, u32); 2] = [("backup_progress", 1), ("library_summary", 4)];
/// Half seconds between signs of life, which a client misses when the host sleeps.
const ALIVE_EVERY: u32 = 20;

async fn watch<R: Runtime>(app: AppHandle<R>, tx: tokio::sync::mpsc::UnboundedSender<String>) {
    let mut last: HashMap<&str, String> = HashMap::new();
    for tick in 0_u32.. {
        for (command, every) in WATCHED {
            if tick % every != 0 {
                continue;
            }
            let Ok(InvokeResponseBody::Json(value)) = dispatch(&app, command.to_owned(), json!({})).await else { continue };
            if last.get(command) != Some(&value) {
                if tx.send(format!(r#"{{"event":"rbxfork:state","payload":{{"command":"{command}","value":{value}}}}}"#)).is_err() {
                    return;
                }
                last.insert(command, value);
            }
        }
        if tick % ALIVE_EVERY == 0 && tx.send(r#"{"event":"rbxfork:alive","payload":null}"#.to_owned()).is_err() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// Library ids are digits. A stick's `file:` ids name paths on the host, so
/// they are not served.
fn library_track(track: &str) -> bool {
    !track.is_empty() && track.bytes().all(|b| b.is_ascii_digit())
}

async fn artwork<R: Runtime>(State(ctx): State<Ctx<R>>, Path(track): Path<String>, headers: HeaderMap) -> Response {
    if !library_track(&track) {
        return refuse(StatusCode::BAD_REQUEST, "badRequest", "Not a library track id.");
    }
    let state = Arc::clone(ctx.app.state::<Arc<AppState>>().inner());
    let served = tauri::async_runtime::spawn_blocking(move || {
        let request = tauri::http::Request::builder().uri(format!("rbl://localhost/artwork/{track}")).body(Vec::new()).ok()?;
        Some(crate::protocol::handle(&state, &request))
    })
    .await;
    let Ok(Some(mut response)) = served else { return StatusCode::INTERNAL_SERVER_ERROR.into_response() };
    // The CORS layer adds its own.
    response.headers_mut().remove(header::ACCESS_CONTROL_ALLOW_ORIGIN);
    // Upstream's page starts over when a cover changes, so it keeps one for good. A client's does not.
    if response.status() == StatusCode::OK {
        let tag = format!("\"{}\"", blake3::hash(response.body()).to_hex());
        if headers.get(header::IF_NONE_MATCH).is_some_and(|theirs| theirs.as_bytes() == tag.as_bytes()) {
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            response.body_mut().clear();
        }
        // Shown at once from what the page holds, and asked about behind it.
        response.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("max-age=30, stale-while-revalidate=86400"));
        if let Ok(tag) = header::HeaderValue::from_str(&tag) {
            response.headers_mut().insert(header::ETAG, tag);
        }
    }
    response.map(Body::from)
}

/// Rows a client asks for at once. Upstream caps `fetch_rows` at 128, for a page on this Mac.
const ROWS_AT_ONCE: u32 = 4096;

/// `GET /rows/<view>?from=&len=&columns=a,b`: what `fetch_rows` answers for
/// each part of the span, as one list, so a client can hold a whole view.
async fn rows<R: Runtime>(State(ctx): State<Ctx<R>>, Path(view): Path<u32>, uri: axum::http::Uri) -> Response {
    let from = query_value(&uri, "from").and_then(|v| v.parse::<u32>().ok());
    let len = query_value(&uri, "len").and_then(|v| v.parse::<u32>().ok()).filter(|len| *len <= ROWS_AT_ONCE);
    let (Some(from), Some(len)) = (from, len) else {
        return refuse(StatusCode::BAD_REQUEST, "badRequest", "Rows need from and len.");
    };
    let columns: Vec<String> = query_value(&uri, "columns").unwrap_or_default().split(',').filter(|c| !c.is_empty()).map(str::to_owned).collect();
    let mut out = String::from("[");
    for offset in (from..from.saturating_add(len)).step_by(crate::commands::MAX_ROWS as usize) {
        let part = crate::commands::MAX_ROWS.min(from.saturating_add(len).saturating_sub(offset));
        let args = json!({ "viewId": view, "offset": offset, "len": part, "extraColumns": columns });
        match dispatch(&ctx.app, "fetch_rows".to_owned(), args).await {
            Ok(InvokeResponseBody::Json(rows)) => {
                let rows = rows.trim();
                let rows = rows.strip_prefix('[').and_then(|rows| rows.strip_suffix(']')).unwrap_or(rows);
                if rows.is_empty() {
                    break;
                }
                if out.len() > 1 {
                    out.push(',');
                }
                out.push_str(rows);
            }
            Ok(InvokeResponseBody::Raw(_)) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            Err(error) => return (StatusCode::UNPROCESSABLE_ENTITY, Json(error)).into_response(),
        }
    }
    out.push(']');
    ([(header::CONTENT_TYPE, "application/json")], out).into_response()
}

async fn audio<R: Runtime>(State(ctx): State<Ctx<R>>, Path(track): Path<String>, request: Request) -> Response {
    if !library_track(&track) {
        return refuse(StatusCode::BAD_REQUEST, "badRequest", "Not a library track id.");
    }
    let path = match ctx.app.state::<Arc<AppState>>().library() {
        Ok(library) => library.audio_path_of(&track).map(PathBuf::from),
        Err(_) => return refuse(StatusCode::SERVICE_UNAVAILABLE, "notReady", "The host's library is not open."),
    };
    let Some(path) = path else {
        return refuse(StatusCode::NOT_FOUND, "notFound", "No such track.");
    };
    // Which recording this is, so a client never joins the start of one to the rest of another.
    let revision = rbl_export::incremental::revision_fresh(&path).ok().flatten().map(|now| super::fetch::tag(&now));
    if query_value(request.uri(), "rev").is_some_and(|theirs| Some(theirs) != revision) {
        return refuse(StatusCode::PRECONDITION_FAILED, "changed", "The file changed on the host.");
    }
    let answer = if request.uri().path().starts_with("/sound/") {
        Ok(super::sound::sound(path, request.headers()).await)
    } else {
        ServeFile::new(path).oneshot(request).await.map(|response| response.map(Body::new))
    };
    match answer {
        Ok(mut response) => {
            if let Some(kind) = response.headers_mut().get_mut(header::CONTENT_TYPE) {
                *kind = super::near::playable(kind.clone());
            }
            if let Some(revision) = revision.and_then(|revision| header::HeaderValue::from_str(&revision).ok()) {
                response.headers_mut().insert(super::near::REVISION, revision);
            }
            response
        }
        Err(never) => match never {},
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Mutex;
    use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};

    const TOKEN: &str = "secret-token";
    const VERSION: &str = "1.2.3-fork.test";
    const LOOPBACK: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50_000);
    const TAILNET: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 88, 209, 66)), 50_000);

    /// An app whose only command handler echoes the name and arguments it
    /// was given, so every name in the table can be sent without running it.
    fn echo_app() -> (tauri::App<MockRuntime>, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let app = mock_builder()
            .invoke_handler(move |invoke| {
                let command = invoke.message.command().to_owned();
                if let Ok(mut seen) = record.lock() {
                    seen.push(command.clone());
                }
                let args = invoke.message.payload().clone();
                let args = match args { InvokeBody::Json(v) => v, InvokeBody::Raw(_) => Value::Null };
                invoke.resolver.resolve(json!({ "command": command, "args": args }));
                true
            })
            .build(mock_context(noop_assets()))
            .unwrap();
        tauri::WebviewWindowBuilder::new(&app, crate::MAIN_WINDOW, tauri::WebviewUrl::default()).build().unwrap();
        (app, seen)
    }

    fn ctx(app: &tauri::App<MockRuntime>) -> Ctx<MockRuntime> {
        let (_stop, stop) = tokio::sync::watch::channel(());
        Ctx { app: app.handle().clone(), token: TOKEN.into(), version: VERSION.into(), stop }
    }

    fn post(path: &str, peer: SocketAddr, headers: &[(&str, &str)]) -> Request {
        let mut builder = Request::builder().method("POST").uri(path);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let mut request = builder.body(Body::from(r#"{"probe":1}"#)).unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        request
    }

    async fn send(router: &Router, request: Request) -> (StatusCode, Value) {
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn client() -> [(&'static str, &'static str); 2] {
        [("authorization", "Bearer secret-token"), (VERSION_HEADER, VERSION)]
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_generated_command_reaches_the_handler() {
        let (app, seen) = echo_app();
        let router = router(ctx(&app));
        for name in super::super::commands::names() {
            let (status, body) = send(&router, post(&format!("/invoke/{name}"), TAILNET, &client())).await;
            assert_eq!(status, StatusCode::OK, "{name}: {body}");
            assert_eq!(body, json!({ "command": name, "args": { "probe": 1 } }), "{name}");
        }
        assert_eq!(seen.lock().unwrap().len(), super::super::commands::names().len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_outside_the_table_is_not_dispatched() {
        let (app, seen) = echo_app();
        let (status, body) = send(&router(ctx(&app)), post("/invoke/no_such_command", TAILNET, &client())).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["kind"], "notFound");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_or_wrong_token_is_refused() {
        let (app, seen) = echo_app();
        let router = router(ctx(&app));
        let version = (VERSION_HEADER, VERSION);
        let cases = [
            ("no token from the tailnet", TAILNET, vec![version]),
            ("wrong token", TAILNET, vec![("authorization", "Bearer secret-tokeX"), version]),
            ("wrong token on loopback", LOOPBACK, vec![("authorization", "Bearer nope"), version]),
            ("a web page on loopback", LOOPBACK, vec![("origin", "https://example.com"), version]),
        ];
        for (case, peer, headers) in cases {
            let (status, body) = send(&router, post("/invoke/playlist_tree", peer, &headers)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{case}");
            assert_eq!(body["kind"], "unauthorized", "{case}");
        }
        let mut get = Request::builder().uri("/version").body(Body::empty()).unwrap();
        get.extensions_mut().insert(ConnectInfo(TAILNET));
        assert_eq!(send(&router, get).await.0, StatusCode::UNAUTHORIZED, "version without a token");
        assert!(seen.lock().unwrap().is_empty(), "nothing refused reached a command");

        assert_eq!(send(&router, post("/invoke/playlist_tree", LOOPBACK, &[])).await.0, StatusCode::OK, "local tools");
        let query = format!("/invoke/playlist_tree?token={TOKEN}&v={VERSION}");
        assert_eq!(send(&router, post(&query, TAILNET, &[])).await.0, StatusCode::OK, "token in the query");
    }

    const BROWSER: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)";
    const READS: [&str; 6] = ["/version", "/rows/1?from=0&len=5", "/artwork/1", "/audio/1", "/usb/file?path=/x", "/answer/x"];

    /// The answer's status, or none where the handler ended because this app has no library: either way it was let in.
    async fn asked(router: &Router, method: &str, path: &str, headers: &[(&str, &str)]) -> Option<StatusCode> {
        let mut builder = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let mut request = builder.body(Body::from(if method == "POST" { r#"{"probe":1}"# } else { "" })).unwrap();
        request.extensions_mut().insert(ConnectInfo(LOOPBACK));
        let router = router.clone();
        tokio::spawn(async move { send(&router, request).await.0 }).await.ok()
    }

    /// What WebKit and Chrome were seen to send for each of these, without the headers that decide nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_web_page_on_the_host_reads_nothing() {
        let (app, seen) = echo_app();
        let router = router(ctx(&app));
        let host = ("host", "127.0.0.1:48650");
        let agent = ("user-agent", BROWSER);
        let site = |site| ("sec-fetch-site", site);
        let pages: [(&str, Vec<(&str, &str)>); 8] = [
            ("an image, a sound, a script or a style", vec![host, agent, site("cross-site"), ("sec-fetch-mode", "no-cors"), ("referer", "http://page.example/")]),
            ("an image without a referrer", vec![host, agent, site("cross-site"), ("sec-fetch-mode", "no-cors")]),
            ("a link, a frame or a redirect", vec![host, agent, site("cross-site"), ("sec-fetch-mode", "navigate"), ("referer", "http://page.example/")]),
            ("another page on this Mac", vec![host, agent, site("same-site"), ("sec-fetch-mode", "no-cors")]),
            ("an address typed in", vec![host, agent, site("none"), ("sec-fetch-mode", "navigate")]),
            ("a browser that says only its name", vec![host, agent]),
            ("a browser with a name of its own", vec![host, ("user-agent", "Own/1.0"), site("cross-site")]),
            ("a request with an origin", vec![host, agent, site("cross-site"), ("origin", "http://page.example")]),
        ];
        let mut let_in = Vec::new();
        for (page, headers) in &pages {
            for path in READS {
                let status = asked(&router, "GET", path, headers).await;
                if status != Some(StatusCode::UNAUTHORIZED) { let_in.push(format!("{page}: {path} {status:?}")); }
            }
        }
        assert!(let_in.is_empty(), "{} let in, {let_in:#?}", let_in.len());
        assert!(seen.lock().unwrap().is_empty(), "nothing reached a command");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_to_another_name_needs_the_token() {
        let (app, seen) = echo_app();
        let router = router(ctx(&app));
        let mut let_in = Vec::new();
        for host in ["other.example:48650", "other.example", "127.0.0.1.other.example:48650", "localhost.other.example", "page.localhost:48650", "0.0.0.0:48650", "127.0.0.1@other.example", "", "a b"] {
            for (method, path) in READS.map(|path| ("GET", path)).into_iter().chain([("POST", "/invoke/playlist_tree")]) {
                let status = asked(&router, method, path, &[("host", host)]).await;
                if status != Some(StatusCode::UNAUTHORIZED) { let_in.push(format!("{host:?}: {path} {status:?}")); }
            }
        }
        assert!(let_in.is_empty(), "{} let in, {let_in:#?}", let_in.len());
        assert!(seen.lock().unwrap().is_empty(), "nothing reached a command");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_form_or_a_beacon_reaches_no_command() {
        let (app, seen) = echo_app();
        let router = router(ctx(&app));
        let base = [("host", "127.0.0.1:48650"), ("user-agent", BROWSER), ("sec-fetch-site", "cross-site")];
        // The browsers seen here send an origin with each. One that sends none is refused as well.
        for (kind, mode) in [("text/plain", "navigate"), ("application/x-www-form-urlencoded", "navigate"), ("text/plain;charset=UTF-8", "no-cors")] {
            for origin in [Some("http://page.example"), Some("null"), None] {
                let mut headers = base.to_vec();
                headers.extend([("content-type", kind), ("sec-fetch-mode", mode)]);
                headers.extend(origin.map(|origin| ("origin", origin)));
                assert_eq!(asked(&router, "POST", "/invoke/playlist_tree", &headers).await, Some(StatusCode::UNAUTHORIZED), "{kind}, {mode}, origin {origin:?}");
            }
        }
        assert!(seen.lock().unwrap().is_empty(), "nothing reached a command");
    }

    /// The headers these really send, as a scratch server saw them.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_hosts_own_tools_need_no_token() {
        let (app, seen) = echo_app();
        let router = router(ctx(&app));
        let (local, number, json) = (("host", "localhost:48650"), ("host", "127.0.0.1:48650"), ("content-type", "application/json"));
        let tools: [(&str, Vec<(&str, &str)>); 9] = [
            ("curl", vec![local, ("user-agent", "curl/8.7.1"), ("accept", "*/*"), ("content-type", "application/x-www-form-urlencoded")]),
            ("curl with JSON", vec![number, ("user-agent", "curl/8.7.1"), ("accept", "*/*"), json]),
            ("Python's http.client", vec![local, ("accept-encoding", "identity"), json]),
            ("Python's urllib", vec![local, ("accept-encoding", "identity"), ("user-agent", "Python-urllib/3.14"), ("connection", "close"), json]),
            ("Node", vec![number, ("user-agent", "node"), ("accept", "*/*"), ("accept-language", "*"), ("sec-fetch-mode", "cors"), ("content-type", "text/plain;charset=UTF-8")]),
            ("Bun", vec![number, ("user-agent", "Bun/1.3.14"), ("accept", "*/*")]),
            ("Deno", vec![number, ("user-agent", "Deno/2.9.7"), ("accept", "*/*"), ("accept-language", "*")]),
            ("over IPv6", vec![("host", "[::1]:48650"), ("user-agent", "curl/8.7.1")]),
            ("without a host", vec![]),
        ];
        for (tool, headers) in &tools {
            assert_eq!(asked(&router, "GET", "/version", headers).await, Some(StatusCode::OK), "{tool}");
            assert_eq!(asked(&router, "POST", "/invoke/playlist_tree", headers).await, Some(StatusCode::OK), "{tool}");
            assert_eq!(asked(&router, "GET", "/rows/1?from=0&len=5", headers).await, Some(StatusCode::OK), "{tool}");
        }
        assert_eq!(seen.lock().unwrap().len(), 2 * tools.len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_right_token_is_enough_from_anywhere() {
        let (app, _) = echo_app();
        let router = router(ctx(&app));
        let (bearer, ours) = (("authorization", "Bearer secret-token"), compat::COMPAT.to_string());
        let browser = [("user-agent", BROWSER), ("sec-fetch-site", "cross-site"), ("sec-fetch-mode", "cors")];
        let with = |more: &[(&'static str, &'static str)]| [&browser[..], more].concat();
        // A client's page, through its forward: another port, an origin and the number of its build.
        let mut page = vec![("host", "127.0.0.1:50123"), ("origin", "tauri://localhost"), bearer, (compat::HEADER, ours.as_str())];
        page.extend(browser);
        // The host's own browser, given the token. It names no build and never had to.
        let here = with(&[("host", "127.0.0.1:48650"), bearer]);
        let named = with(&[("host", "other.example:48650"), bearer]);
        for headers in [&page, &here, &named] {
            for (method, path) in [("GET", "/version"), ("GET", "/rows/1?from=0&len=5"), ("POST", "/invoke/playlist_tree")] {
                assert_eq!(asked(&router, method, path, headers).await, Some(StatusCode::OK), "{path} {headers:?}");
            }
        }
        let bare = with(&[("host", "127.0.0.1:48650")]);
        assert_eq!(asked(&router, "GET", "/version?token=secret-token", &bare).await, Some(StatusCode::OK), "in the address");
        assert_eq!(asked(&router, "GET", "/version?token=nope", &bare).await, Some(StatusCode::UNAUTHORIZED));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_is_made_once_and_its_answer_can_be_asked_for_again() {
        let (app, seen) = echo_app();
        let router = router(ctx(&app));
        let get = |path: String| {
            let mut request = Request::builder().uri(path).header("authorization", "Bearer secret-token").header(VERSION_HEADER, VERSION).body(Body::empty()).unwrap();
            request.extensions_mut().insert(ConnectInfo(TAILNET));
            request
        };
        let run = send(&router, get("/version".into())).await.1["run"].as_str().unwrap_or_default().to_owned();
        let edit = |id: &str| post("/invoke/create_playlist", TAILNET, &[("authorization", "Bearer secret-token"), (VERSION_HEADER, VERSION), ("x-rbxport-once", id)]);
        let id = format!("{run}.{}", uuid::Uuid::new_v4());
        let first = send(&router, edit(&id)).await;
        assert_eq!(first.0, StatusCode::OK);
        assert_eq!(send(&router, get(format!("/answer/{id}"))).await, first, "the same answer again");
        assert_eq!(send(&router, edit(&id)).await, first, "delivered twice");
        assert_eq!(seen.lock().unwrap().len(), 1, "and made once");

        // Asked about before it came: it was never made, and never will be.
        let lost = format!("{run}.{}", uuid::Uuid::new_v4());
        let (status, body) = send(&router, get(format!("/answer/{lost}"))).await;
        assert_eq!((status, body["kind"].as_str()), (StatusCode::NOT_FOUND, Some("neverArrived")));
        assert_eq!(send(&router, edit(&lost)).await.0, StatusCode::GONE);
        assert_eq!(seen.lock().unwrap().len(), 1);
        // One sent to the app before it restarted may have been made.
        let (status, body) = send(&router, get("/answer/another-run.1".into())).await;
        assert_eq!((status, body["kind"].as_str()), (StatusCode::NOT_FOUND, Some("unknown")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_usb_file_is_served_only_once_a_selection_listed_it() {
        let (app, _) = echo_app();
        let router = router(ctx(&app));
        let dir = tempfile::tempdir().unwrap();
        let (listed, unlisted) = (dir.path().join("listed.mp3"), dir.path().join("unlisted.mp3"));
        std::fs::write(&listed, b"listed audio").unwrap();
        std::fs::write(&unlisted, b"other audio").unwrap();
        super::super::usb::serve(listed.clone());
        let get = |path: &std::path::Path| {
            let mut request = Request::builder()
                .uri(format!("/usb/file?path={}", path.display()))
                .header("authorization", "Bearer secret-token")
                .header(compat::HEADER, compat::COMPAT.to_string())
                .body(Body::empty())
                .unwrap();
            request.extensions_mut().insert(ConnectInfo(TAILNET));
            request
        };

        let mut incompatible = get(&listed);
        incompatible.headers_mut().insert(compat::HEADER, "0".parse().unwrap());
        assert_eq!(send(&router, incompatible).await.0, StatusCode::CONFLICT);
        let response = router.clone().oneshot(get(&listed)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(&axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap()[..], b"listed audio");
        for refused in [unlisted.as_path(), std::path::Path::new("/etc/passwd")] {
            let (status, body) = send(&router, get(refused)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{}", refused.display());
            assert_eq!(body["kind"], "notFound");
        }
        // There but unreadable is an error, whatever its size; only a file that is gone is missing.
        use std::os::unix::fs::PermissionsExt as _;
        for size in [10, 400_000] {
            let locked = dir.path().join(format!("locked{size}.mp3"));
            std::fs::write(&locked, vec![1; size]).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            super::super::usb::serve(locked.clone());
            assert_eq!(send(&router, get(&locked)).await.0, StatusCode::INTERNAL_SERVER_ERROR, "{size} bytes");
            std::fs::remove_file(&locked).unwrap();
            assert_eq!(send(&router, get(&locked)).await.0, StatusCode::NOT_FOUND, "{size} bytes");
        }
        let mut no_token = get(&listed);
        no_token.headers_mut().remove("authorization");
        assert_eq!(send(&router, no_token).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_version_is_refused() {
        let (app, seen) = echo_app();
        let router = router(ctx(&app));
        let auth = ("authorization", "Bearer secret-token");
        let (status, body) = send(&router, post("/invoke/playlist_tree", TAILNET, &[auth, (VERSION_HEADER, "1.2.2")])).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["kind"], "versionMismatch");
        let message = body["message"].as_str().unwrap();
        assert!(message.contains(VERSION) && message.contains("1.2.2") && message.starts_with("Update rbxport on this Mac."), "{message}");
        let (status, _) = send(&router, post("/invoke/playlist_tree", TAILNET, &[auth])).await;
        assert_eq!(status, StatusCode::CONFLICT, "no version at all");
        let (ours, theirs) = (compat::COMPAT.to_string(), (compat::COMPAT + 1).to_string());
        let (status, body) = send(&router, post("/invoke/playlist_tree", TAILNET, &[auth, (VERSION_HEADER, VERSION), (compat::HEADER, &theirs)])).await;
        assert_eq!(status, StatusCode::CONFLICT, "the number decides, not the version");
        assert!(body["message"].as_str().unwrap().starts_with("Update rbxport on the library's Mac."), "{body}");
        assert!(seen.lock().unwrap().is_empty());
        let (status, _) = send(&router, post("/invoke/playlist_tree", TAILNET, &[auth, (VERSION_HEADER, "9.9.9"), (compat::HEADER, &ours)])).await;
        assert_eq!(status, StatusCode::OK, "another version with the same number");
    }
}
