//! An edit a client can ask about again.
//!
//! A connection that breaks after an edit was sent leaves the client not
//! knowing whether it was made. So each edit carries a name, its answer is
//! kept for a while, and `GET /answer/<name>` gives it again. Asking about
//! one that never came also makes sure that it is never made.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::Path;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use parking_lot::Mutex;
use tokio::sync::watch;

use super::server::refuse;

/// The header that names an edit: `<run>.<unique>`. Must match `ONCE_HEADER` in `remote.ts`.
pub const HEADER: &str = "x-rbxport-once";
/// How long an answer is kept. A client asks within seconds of losing one.
const KEPT: Duration = Duration::from_secs(10 * 60);

/// This run of the app. Another run's edits are unknown to it.
pub static RUN: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().simple().to_string());

/// A command's answer, whole.
#[derive(Clone)]
pub struct Said {
    pub status: StatusCode,
    pub kind: &'static str,
    pub body: Bytes,
}

impl IntoResponse for Said {
    fn into_response(self) -> Response {
        (self.status, [(header::CONTENT_TYPE, HeaderValue::from_static(self.kind))], self.body).into_response()
    }
}

type Edit = Arc<watch::Sender<Option<(Said, Instant)>>>;
static EDITS: LazyLock<Mutex<HashMap<String, Edit>>> = LazyLock::new(Default::default);

async fn finished(edit: &Edit) -> Said {
    let mut seen = edit.subscribe();
    let said = seen.wait_for(Option::is_some).await.ok().and_then(|said| said.clone());
    // `edit` holds the sender, so the wait cannot end without an answer.
    said.map_or_else(|| Said { status: StatusCode::INTERNAL_SERVER_ERROR, kind: "application/json", body: Bytes::from_static(b"null") }, |(said, _)| said)
}

/// Runs `work` the first time `name` comes, and gives its answer every time.
/// It runs to its end even if the client's connection does not last.
pub async fn make(name: &str, work: impl Future<Output = Said> + Send + 'static) -> Said {
    let edit = {
        let mut edits = EDITS.lock();
        edits.retain(|_, edit| edit.borrow().as_ref().is_none_or(|(_, at)| at.elapsed() < KEPT));
        if let Some(edit) = edits.get(name) {
            Arc::clone(edit)
        } else {
            let edit: Edit = Arc::new(watch::channel(None).0);
            edits.insert(name.to_owned(), Arc::clone(&edit));
            let made = Arc::clone(&edit);
            tauri::async_runtime::spawn(async move { made.send_replace(Some((work.await, Instant::now()))); });
            edit
        }
    };
    finished(&edit).await
}

const NEVER: &[u8] = br#"{"kind":"neverArrived","message":"This change never reached the library's Mac, and is not made any more."}"#;

/// `GET /answer/<name>`: what the edit of that name was answered, waiting for one that still runs.
pub async fn answer(Path(name): Path<String>) -> Response {
    let edit = {
        let mut edits = EDITS.lock();
        let known = edits.get(&name).cloned();
        if known.is_none() && name.split_once('.').is_some_and(|(run, _)| run == *RUN) {
            let never = Said { status: StatusCode::GONE, kind: "application/json", body: Bytes::from_static(NEVER) };
            edits.insert(name, Arc::new(watch::channel(Some((never.clone(), Instant::now()))).0));
            return Said { status: StatusCode::NOT_FOUND, ..never }.into_response();
        }
        known
    };
    match edit {
        Some(edit) => finished(&edit).await.into_response(),
        None => refuse(StatusCode::NOT_FOUND, "unknown", "The library's Mac cannot say what became of this change."),
    }
}
