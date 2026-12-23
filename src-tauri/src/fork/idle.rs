//! Whether this app may restart itself into an update that is already in
//! place: nothing is playing, exporting or backing up here, no client or
//! script used the server lately, and nobody has touched the Mac.
//! `restartWhenIdle.ts` adds what only the page knows.

use std::process::Command;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};
use tauri::ipc::InvokeResponseBody;
use tauri::{AppHandle, Manager as _, Runtime};

/// A client between two actions, or a script between two edits, is not finished.
const SERVER_QUIET: Duration = Duration::from_secs(5 * 60);
const MAC_QUIET: Duration = Duration::from_secs(10 * 60);

static SERVED: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(Default::default);

/// The server took a request it accepted.
pub fn served() {
    *SERVED.lock() = Some(Instant::now());
}

/// How long since anyone used this Mac's keyboard or pointer.
fn mac_idle() -> Option<Duration> {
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

pub async fn busy<R: Runtime>(app: &AppHandle<R>) -> Option<&'static str> {
    if app.webview_windows().len() > 1 {
        return Some("another window is open");
    }
    if SERVED.lock().is_some_and(|at| at.elapsed() < SERVER_QUIET) {
        return Some("another Mac or a script is using the library");
    }
    let ask = |command: &'static str| async move {
        match super::server::dispatch(app, command.to_owned(), json!({})).await {
            Ok(InvokeResponseBody::Json(text)) => serde_json::from_str::<Value>(&text).ok(),
            _ => None,
        }
    };
    let (decks, exports, backup, link) = (ask("deck_state").await, ask("export_progress").await, ask("backup_progress").await, ask("link_status").await);
    if let Some(why) = working(decks.as_ref(), exports.as_ref(), backup.as_ref(), link.as_ref()) {
        return Some(why);
    }
    match tauri::async_runtime::spawn_blocking(mac_idle).await {
        Ok(Some(idle)) if idle >= MAC_QUIET => None,
        _ => Some("someone is using this Mac"),
    }
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn reads_how_long_the_mac_was_untouched() {
        assert_eq!(parse_idle("  |   \"HIDIdleTime\" = 4705475682333\n"), Some(Duration::from_nanos(4_705_475_682_333)));
        assert_eq!(parse_idle("nothing"), None);
    }
}
