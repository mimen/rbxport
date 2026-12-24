//! One click back to the last release whose stick writer has proved itself.
//! Until a stick from the newer writer has played on a real player, a gig
//! can be prepared with the old one. The page turns automatic updates off
//! first, so the app stays there until it is told otherwise.

use tauri::{AppHandle, Runtime};
use tauri_plugin_updater::UpdaterExt as _;

use crate::error::{AppError, AppResult, ErrorKind};

/// Its exporter is upstream's own. It works only with a Mac on this very
/// version, since builds before `compat.rs` refuse any other; the page says so.
pub const VERSION: &str = "1.14.1-fork.20261223.1107";

fn failed(message: &str, error: impl std::fmt::Display) -> AppError {
    AppError::new(ErrorKind::Internal, message).with_detail(error.to_string())
}

/// Installs `VERSION` over this app and restarts into it. Returns only when it could not.
pub async fn go_back<R: Runtime>(app: &AppHandle<R>) -> AppResult<()> {
    if cfg!(debug_assertions) {
        return Err(AppError::new(ErrorKind::Internal, "A development build cannot replace itself."));
    }
    if let Some(why) = super::idle::at_work(app).await {
        return Err(AppError::new(ErrorKind::Internal, format!("Not now: {why}. Try again once it is done.")));
    }
    let feed = format!("https://github.com/mimen/rbxport/releases/download/v{VERSION}/latest.json");
    let feed = tauri::Url::parse(&feed).map_err(|e| failed("The release's address is wrong.", e))?;
    let updater = app.updater_builder().version_comparator(|_, release| release.version.to_string() == VERSION)
        .endpoints(vec![feed]).and_then(tauri_plugin_updater::UpdaterBuilder::build)
        .map_err(|e| failed("The updater is not configured.", e))?;
    let release = updater.check().await.map_err(|e| failed("The older release could not be reached.", e))?
        .ok_or_else(|| AppError::new(ErrorKind::NotFound, "The older release is no longer there."))?;
    release.download_and_install(|_, _| {}, || {}).await.map_err(|e| failed("The older release could not be installed.", e))?;
    tracing::info!(version = VERSION, "going back to the last proven release");
    app.restart()
}
