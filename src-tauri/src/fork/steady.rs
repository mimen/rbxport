//! One click back to the last release whose stick writer has proved itself.
//! Until a stick from the newer writer has played on a real player, a gig
//! can be prepared with the old one. The page turns automatic updates off
//! first, so the app stays there until it is told otherwise.

use std::future::Future;

use tauri::{AppHandle, Runtime};
use tauri_plugin_updater::UpdaterExt as _;

use crate::error::{AppError, AppResult, ErrorKind};

/// Its exporter is upstream's own, as in every fork release before it. It works
/// with newer builds on other Macs, keeps the gig hold, and takes newer releases
/// again once updates are back on, which no fork release before it does.
pub const VERSION: &str = "1.14.1-fork.20261225.1856";

fn failed(message: &str, error: impl std::fmt::Display) -> AppError {
    AppError::new(ErrorKind::Internal, message).with_detail(error.to_string())
}

/// Puts the release in this app's place. Returns once the app may restart into it.
async fn replace<B, W: Future<Output = Option<&'static str>>>(
    work: impl Fn() -> W,
    download: impl Future<Output = AppResult<B>>,
    install: impl FnOnce(B) -> AppResult<()>,
) -> AppResult<()> {
    let idle = async || match work().await {
        Some(why) => Err(AppError::new(ErrorKind::Internal, format!("Not now: {why}. Try again once it is done."))),
        None => Ok(()),
    };
    idle().await?;
    let release = download.await?;
    // The download took a while, and nothing kept a sync from beginning.
    idle().await?;
    install(release)?;
    while work().await.is_some() {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    Ok(())
}

/// Installs `VERSION` over this app and restarts into it. Returns only when it could not.
pub async fn go_back<R: Runtime>(app: &AppHandle<R>) -> AppResult<()> {
    if cfg!(debug_assertions) {
        return Err(AppError::new(ErrorKind::Internal, "A development build cannot replace itself."));
    }
    let feed = format!("https://github.com/mimen/rbxport/releases/download/v{VERSION}/latest.json");
    let feed = tauri::Url::parse(&feed).map_err(|e| failed("The release's address is wrong.", e))?;
    let updater = app.updater_builder().version_comparator(|_, release| release.version.to_string() == VERSION)
        .endpoints(vec![feed]).and_then(tauri_plugin_updater::UpdaterBuilder::build)
        .map_err(|e| failed("The updater is not configured.", e))?;
    let release = updater.check().await.map_err(|e| failed("The older release could not be reached.", e))?
        .ok_or_else(|| AppError::new(ErrorKind::NotFound, "The older release is no longer there."))?;
    let download = async { release.download(|_, _| {}, || {}).await.map_err(|e| failed("The older release could not be downloaded.", e)) };
    let install = |bytes: Vec<u8>| release.install(bytes).map_err(|e| failed("The older release could not be installed.", e));
    replace(|| super::idle::at_work(app), download, install).await?;
    tracing::info!(version = VERSION, "going back to the last proven release");
    app.restart()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::time::Duration;

    #[tokio::test]
    async fn work_begun_while_the_older_release_comes_is_not_cut_off() {
        let work = Mutex::new(None);
        let ask = || std::future::ready(*work.lock());
        let outcome = replace(ask, async { *work.lock() = Some("a stick is being written"); Ok(()) }, |()| panic!("replaced under a sync")).await;
        assert!(outcome.unwrap_err().message.contains("a stick is being written"));

        *work.lock() = None;
        let restart = replace(ask, async { Ok(()) }, |()| { *work.lock() = Some("a stick is being written"); Ok(()) });
        tokio::pin!(restart);
        assert!(tokio::time::timeout(Duration::from_millis(300), &mut restart).await.is_err(), "it would restart now");
        *work.lock() = None;
        tokio::time::timeout(Duration::from_secs(5), restart).await.unwrap().unwrap();
    }
}
