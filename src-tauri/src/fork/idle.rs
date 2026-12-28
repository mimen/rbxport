//! Whether this app may restart itself into an update that is already
//! downloaded: nothing is playing, exporting or backing up here, no client or
//! script used the server lately, and nobody has touched the Mac.
//! `restartWhenIdle.ts` adds what only the page knows.

use std::pin::Pin;
use std::process::Command;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes, HttpBody};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tauri::ipc::InvokeResponseBody;
use tauri::{AppHandle, Manager as _, Runtime};

/// A client between two actions, or a script between two edits, is not finished.
const SERVER_QUIET: Duration = Duration::from_secs(5 * 60);
const MAC_QUIET: Duration = Duration::from_secs(10 * 60);

/// A time in milliseconds that a test sets, for `RBXFORK_SERVER_QUIET_MS` and
/// `RBXFORK_MAC_IDLE_MS`. A released build reads neither.
fn set_by_test(name: &str) -> Option<Duration> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var(name).ok()?.parse().ok().map(Duration::from_millis)
}

/// What clients and scripts are doing with the server.
pub struct Usage(Mutex<(usize, Option<Instant>)>);

pub static SERVER: Usage = Usage::new();

impl Usage {
    const fn new() -> Self {
        Self(Mutex::new((0, None)))
    }

    /// Counts a request until the answer is dropped: a command can run for longer than `SERVER_QUIET`.
    pub fn begin(&'static self) -> Running {
        self.0.lock().0 += 1;
        Running { usage: self, refused: false }
    }

    fn used(&self) {
        self.0.lock().1 = Some(Instant::now());
    }

    fn busy(&self, now: Instant) -> bool {
        let (running, last) = *self.0.lock();
        running > 0 || last.is_some_and(|at| now.saturating_duration_since(at) < set_by_test("RBXFORK_SERVER_QUIET_MS").unwrap_or(SERVER_QUIET))
    }
}

pub struct Running {
    usage: &'static Usage,
    /// A refused build's retries do not keep this app from updating.
    pub refused: bool,
}

impl Running {
    /// Every piece of a body counts as use when it is sent, so a file on slow Wi-Fi keeps the app
    /// here, and a paused player that holds its connection open for hours does not.
    pub fn sending(&self, body: Body) -> Body {
        Body::new(Sending { usage: self.usage, body })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.usage.0.lock().0 -= 1;
        if !self.refused {
            self.usage.used();
        }
    }
}

struct Sending {
    usage: &'static Usage,
    body: Body,
}

impl HttpBody for Sending {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<http_body::Frame<Bytes>, axum::Error>>> {
        let polled = Pin::new(&mut self.body).poll_frame(cx);
        if polled.is_ready() {
            self.usage.used();
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

/// After a client's last word about its stick. It says something every minute (`fetch.rs`).
pub const AWAKE_FOR: Duration = Duration::from_secs(3 * 60);

/// Keeps this Mac from going to sleep by itself while a client fills a stick from it.
pub struct Awake(Mutex<Option<(rbl_devices::awake::KeepAwake, Instant)>>);

pub static AWAKE: Awake = Awake::new();

impl Awake {
    const fn new() -> Self {
        Self(Mutex::new(None))
    }

    pub fn stay(&'static self, long: Duration) {
        let until = Instant::now() + long;
        let mut held = self.0.lock();
        if let Some((_, end)) = held.as_mut() {
            *end = until;
            return;
        }
        *held = Some((rbl_devices::awake::KeepAwake::new("RBXport is filling a USB stick on another Mac"), until));
        drop(held);
        tauri::async_runtime::spawn(async move {
            while let Some(left) = self.left() {
                tokio::time::sleep(left).await;
            }
        });
    }

    /// How much longer, letting go when that is over.
    fn left(&self) -> Option<Duration> {
        let mut held = self.0.lock();
        let left = held.as_ref()?.1.saturating_duration_since(Instant::now());
        if left.is_zero() {
            *held = None;
        }
        (!left.is_zero()).then_some(left)
    }
}

/// How long since anyone used this Mac's keyboard or pointer.
fn mac_idle() -> Option<Duration> {
    if let Some(idle) = set_by_test("RBXFORK_MAC_IDLE_MS") {
        return Some(idle);
    }
    let out = Command::new("/usr/sbin/ioreg").args(["-c", "IOHIDSystem", "-d", "4", "-r"]).output().ok()?;
    parse_idle(&String::from_utf8_lossy(&out.stdout))
}

fn parse_idle(ioreg: &str) -> Option<Duration> {
    let value = ioreg.lines().find_map(|line| line.split_once("\"HIDIdleTime\" = "))?.1;
    value.trim().parse().ok().map(Duration::from_nanos)
}

/// Why the state of the app's own jobs forbids a restart. An answer this
/// cannot read forbids it too.
fn working(decks: Option<&Value>, exports: Option<&Value>, backup: Option<&Value>, link: Option<&Value>) -> Option<&'static str> {
    let (Some(decks), Some(exports), Some(backup), Some(link)) = (decks, exports.and_then(Value::as_array), backup, link) else {
        return Some("a job could not be read");
    };
    if ["a", "b"].iter().any(|deck| decks.pointer(&format!("/{deck}/playing")) != Some(&Value::Bool(false))) {
        return Some("a deck is playing");
    }
    // CDJs may be playing tracks from this Mac over the network.
    if link.get("on") != Some(&Value::Bool(false)) {
        return Some("PRO DJ LINK is on");
    }
    let finished = |job: &Value| matches!(job.get("state").and_then(Value::as_str), Some("done" | "failed" | "cancelled"));
    if !exports.iter().all(finished) {
        return Some("a stick is being written");
    }
    (backup.get("running") != Some(&Value::Bool(false))).then_some("a backup is running")
}

/// What the app is in the middle of, whoever is at the Mac.
pub async fn at_work<R: Runtime>(app: &AppHandle<R>) -> Option<&'static str> {
    let ask = |command: &'static str| async move {
        match super::server::dispatch(app, command.to_owned(), json!({})).await {
            Ok(InvokeResponseBody::Json(text)) => serde_json::from_str::<Value>(&text).ok(),
            _ => None,
        }
    };
    let (decks, exports, backup, link) = (ask("deck_state").await, ask("export_progress").await, ask("backup_progress").await, ask("link_status").await);
    working(decks.as_ref(), exports.as_ref(), backup.as_ref(), link.as_ref())
}

pub async fn busy<R: Runtime>(app: &AppHandle<R>) -> Option<&'static str> {
    if app.webview_windows().len() > 1 {
        return Some("another window is open");
    }
    if SERVER.busy(Instant::now()) {
        return Some("another Mac or a script is using the library");
    }
    if let Some(why) = at_work(app).await {
        return Some(why);
    }
    match tauri::async_runtime::spawn_blocking(mac_idle).await {
        Ok(Some(idle)) if idle >= MAC_QUIET => None,
        _ => Some("someone is using this Mac"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn only_finished_work_allows_a_restart() {
        let decks = |a: bool| json!({ "a": { "playing": a }, "b": { "playing": false } });
        let (still, none, rested) = (decks(false), json!([]), json!({ "running": false }));
        let ask = |d: &Value, e: &Value, b: &Value| working(Some(d), Some(e), Some(b), Some(&json!({ "on": false })));
        assert_eq!(ask(&still, &none, &rested), None);
        assert_eq!(ask(&still, &json!([{ "state": "done" }, { "state": "failed" }]), &rested), None);
        assert!(ask(&decks(true), &none, &rested).is_some());
        for state in ["preparing", "copying", "publishing", "ejecting", "something new"] {
            assert!(ask(&still, &json!([{ "state": state }]), &rested).is_some(), "{state}");
        }
        assert!(ask(&still, &none, &json!({ "running": true })).is_some());
        assert!(working(None, Some(&none), Some(&rested), Some(&json!({ "on": false }))).is_some(), "an unreadable answer is not idle");
        assert!(ask(&json!({}), &none, &rested).is_some());
        assert!(working(Some(&still), Some(&none), Some(&rested), Some(&json!({ "on": true }))).is_some(), "CDJs may be playing from here");
    }

    #[tokio::test]
    async fn a_long_command_and_a_slow_file_are_use() {
        let usage: &'static Usage = Box::leak(Box::new(Usage::new()));
        let later = || Instant::now() + SERVER_QUIET;
        assert!(!usage.busy(Instant::now()));
        let running = usage.begin();
        assert!(usage.busy(later()), "a command still running is use however long it takes");
        let mut body = running.sending(Body::from("song"));
        assert_eq!(body.size_hint().exact(), Some(4), "the length still reaches the client");
        drop(running);
        assert!(usage.busy(Instant::now()) && !usage.busy(later()));

        usage.0.lock().1 = None;
        assert!(!usage.busy(Instant::now()), "a body nobody reads is not use");
        std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await.unwrap().unwrap();
        assert!(usage.busy(Instant::now()), "each piece sent is");

        usage.0.lock().1 = None;
        usage.begin().refused = true;
        assert!(!usage.busy(Instant::now()), "a refused build is not");
    }

    #[tokio::test]
    async fn a_mac_kept_awake_may_sleep_again_after_the_last_word() {
        let awake: &'static Awake = Box::leak(Box::new(Awake::new()));
        awake.stay(Duration::from_millis(400));
        tokio::time::sleep(Duration::from_millis(250)).await;
        awake.stay(Duration::from_millis(400));
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(awake.0.lock().is_some(), "each word counts from when it came");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(awake.0.lock().is_none());
    }

    #[test]
    fn reads_how_long_the_mac_was_untouched() {
        assert_eq!(parse_idle("  |   \"HIDIdleTime\" = 4705475682333\n"), Some(Duration::from_nanos(4_705_475_682_333)));
        assert_eq!(parse_idle("nothing"), None);
    }
}
