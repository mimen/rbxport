//! Server mode: one machine serves its library over Tailscale and the fork
//! app on other machines browses and edits it. See FORK.md.
//!
//! Upstream reaches this through one plugin, registered in `run`. The plugin
//! starts the server when Serve library is on, and answers the Preferences
//! pane, a client's forward to its host and check of it, and a client's
//! USB exports from the host's library, on the `rbxfork://` scheme.

pub mod commands;
pub mod compat;
pub mod disks;
pub mod fetch;
pub mod forward;
pub mod idle;
pub mod look;
pub mod near;
pub mod once;
pub mod server;
pub mod settings;
pub mod sound;
pub mod steady;
pub mod usb;
pub mod waits;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde::{Deserialize, Serialize};
use tauri::http::{Request, Response, StatusCode};
use tauri::plugin::TauriPlugin;
use tauri::{AppHandle, Manager, Runtime};

/// What the Preferences pane shows.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub serve: bool,
    pub port: u16,
    pub token: String,
    pub version: String,
    /// What a client enters: `http://<Tailscale name>:<port>`.
    pub address: Option<String>,
    /// `ip:port` for each address that is listening.
    pub listening: Vec<String>,
    pub problems: Vec<String>,
}

#[derive(Default)]
struct Running {
    stop: Option<tokio::sync::watch::Sender<()>>,
    status: Status,
}

/// One at a time: a toggle waits for the previous one's sockets.
#[derive(Default)]
pub struct ForkServer(tokio::sync::Mutex<Running>);

pub fn plugin<R: Runtime>() -> TauriPlugin<R> {
    tauri::plugin::Builder::new("rbxfork")
        .setup(|app, _api| {
            // A host has a socket for each question of every client, and the files they ask for.
            #[cfg(target_os = "macos")]
            near::more_files();
            app.manage(ForkServer::default());
            app.manage(forward::Forwards::default());
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                apply(&app).await;
            });
            Ok(())
        })
        .register_asynchronous_uri_scheme_protocol("rbxfork", |ctx, request, responder| {
            let app = ctx.app_handle().clone();
            tauri::async_runtime::spawn(async move {
                let response = match request.uri().path() {
                    "/forward" => forward_to(&app, &request),
                    "/reach" => reach(&request).await,
                    "/up" => wait(&request, true).await,
                    "/idle" => json(StatusCode::OK, &serde_json::json!({ "busy": idle::busy(&app).await })),
                    "/steady" if request.method() == tauri::http::Method::POST => match steady::go_back(&app).await {
                        Ok(()) => json(StatusCode::OK, &()),
                        Err(error) => json(StatusCode::UNPROCESSABLE_ENTITY, &error),
                    },
                    "/gone" => wait(&request, false).await,
                    path if path.starts_with("/usb/") => usb::handle(&app, &request).await,
                    _ => preferences(&app, request).await,
                };
                responder.respond(response);
            });
        })
        .build()
}

/// Tailscale gives each machine one address in 100.64.0.0/10.
fn tailscale_ipv4() -> Option<Ipv4Addr> {
    if_addrs::get_if_addrs().ok()?.into_iter().find_map(|interface| match interface.ip() {
        IpAddr::V4(ip) if ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]) => Some(ip),
        _ => None,
    })
}

/// This machine's `MagicDNS` name, which the client's CSP allows (`*.ts.net`).
fn tailscale_name() -> Option<String> {
    ["tailscale", "/opt/homebrew/bin/tailscale", "/Applications/Tailscale.app/Contents/MacOS/Tailscale"].iter().find_map(|cli| {
        let out = std::process::Command::new(cli).args(["status", "--self", "--peers=false", "--json"]).output().ok()?;
        let status: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
        let name = status.pointer("/Self/DNSName")?.as_str()?.trim_end_matches('.');
        (!name.is_empty()).then(|| name.to_owned())
    })
}

/// Stops whatever is running and starts what the settings say. Idempotent.
pub async fn apply<R: Runtime>(app: &AppHandle<R>) -> Status {
    let held = app.state::<ForkServer>();
    let mut running = held.0.lock().await;
    running.stop = None;
    let saved = settings::load();
    let mut status = Status {
        serve: saved.serve,
        port: saved.port,
        token: saved.token.clone(),
        version: app.package_info().version.to_string(),
        ..Status::default()
    };
    if saved.serve {
        let (stop, stopped) = tokio::sync::watch::channel(());
        let ctx = server::Ctx {
            app: app.clone(),
            token: saved.token.into(),
            version: status.version.clone().into(),
            stop: stopped.clone(),
        };
        let mut addresses = vec![IpAddr::V4(Ipv4Addr::LOCALHOST)];
        match tailscale_ipv4() {
            Some(ip) => {
                addresses.push(IpAddr::V4(ip));
                status.address = tailscale_name().map(|name| format!("http://{name}:{}", saved.port));
            }
            None => status.problems.push("No Tailscale address on this machine, so only this machine can connect.".into()),
        }
        for ip in addresses {
            let address = SocketAddr::new(ip, saved.port);
            match tokio::net::TcpListener::bind(address).await {
                Ok(listener) => {
                    status.listening.push(address.to_string());
                    let service = server::router(ctx.clone()).into_make_service_with_connect_info::<SocketAddr>();
                    let mut stopped = stopped.clone();
                    tauri::async_runtime::spawn(async move {
                        let served = axum::serve(listener, service)
                            .with_graceful_shutdown(async move {
                                let _ = stopped.changed().await;
                            })
                            .await;
                        if let Err(e) = served {
                            tracing::warn!(error = %e, %address, "library server stopped");
                        }
                    });
                }
                Err(e) => status.problems.push(format!("Could not listen on {address}: {e}")),
            }
        }
        tracing::info!(listening = ?status.listening, problems = ?status.problems, "library server");
        running.stop = Some(stop);
    }
    running.status = status.clone();
    status
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Change {
    serve: Option<bool>,
    new_token: bool,
}

/// `rbxfork://localhost/server`: GET the status, POST a `Change`.
async fn preferences<R: Runtime>(app: &AppHandle<R>, request: Request<Vec<u8>>) -> Response<Vec<u8>> {
    let status = if request.method() == tauri::http::Method::POST {
        let change: Change = serde_json::from_slice(request.body()).unwrap_or_default();
        let mut saved = settings::load();
        if let Some(serve) = change.serve {
            saved.serve = serve;
        }
        if change.new_token {
            saved.token = settings::new_token();
        }
        if let Err(e) = settings::save(&saved) {
            tracing::warn!(error = %e, "could not save the server settings");
        }
        apply(app).await
    } else {
        app.state::<ForkServer>().0.lock().await.status.clone()
    };
    json(StatusCode::OK, &status)
}

#[derive(Deserialize)]
struct Target {
    host: String,
    port: u16,
}

/// `rbxfork://localhost/forward`: POST a `Target`, get the local port that reaches it.
fn forward_to<R: Runtime>(app: &AppHandle<R>, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let answer = serde_json::from_slice::<Target>(request.body())
        .map_err(|e| e.to_string())
        .and_then(|target| forward::local_port(&app.state::<forward::Forwards>(), &target.host, target.port));
    match answer {
        Ok(port) => json(StatusCode::OK, &serde_json::json!({ "port": port })),
        Err(message) => json(StatusCode::BAD_REQUEST, &serde_json::json!({ "kind": "remote", "message": message })),
    }
}

/// `rbxfork://localhost/reach`: POST a `Target`; `null` when it answers, else why not.
async fn reach(request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let answer = match serde_json::from_slice::<Target>(request.body()) {
        Ok(target) => forward::reach(&target.host, target.port).await.err(),
        Err(e) => Some(forward::Unreachable { reason: "other", message: e.to_string() }),
    };
    json(StatusCode::OK, &answer)
}

/// `rbxfork://localhost/up` and `/gone`: POST a `Target`; answers once the
/// host takes connections, or once it stops, so a client that cannot use its
/// host waits here instead of asking it over and over.
async fn wait(request: &Request<Vec<u8>>, up: bool) -> Response<Vec<u8>> {
    let happened = match serde_json::from_slice::<Target>(request.body()) {
        Ok(target) if up => forward::up(&target.host, target.port).await,
        Ok(target) => forward::gone(&target.host, target.port).await,
        Err(_) => false,
    };
    json(if happened { StatusCode::OK } else { StatusCode::REQUEST_TIMEOUT }, &happened)
}

fn json(status: StatusCode, body: &impl Serialize) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .header("Access-Control-Allow-Origin", "*")
        .body(serde_json::to_vec(body).unwrap_or_default())
        .unwrap_or_default()
}

/// Fork releases carry `-fork.<yyyymmdd>.<HHMM>` as their semver prerelease tag;
/// `UpdateChannel::Stable` still accepts them as stable fork builds.
pub fn is_fork_release(version: &semver::Version) -> bool {
    version.pre.as_str().starts_with("fork.")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use semver::Version;

    use crate::update::UpdateChannel;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn stable_channel_accepts_newer_fork_releases_and_still_refuses_nightlies() {
        let stable = UpdateChannel::Stable;
        let older = v("1.14.1-fork.20261223.2339");
        let newer = v("1.14.1-fork.20261224.1948");
        let same_day_later = v("1.14.1-fork.20261224.2015");
        let next_upstream = v("1.14.2-fork.20261225.905");
        let nightly = v("1.14.2-nightly.202612250300");

        assert!(stable.allows(&newer));
        assert!(stable.offers(&older, &newer));
        assert!(stable.offers(&newer, &same_day_later));
        assert!(stable.offers(&newer, &next_upstream));
        assert!(!stable.offers(&newer, &older), "no downgrade");
        assert!(!stable.offers(&newer, &newer), "same build is up to date");
        assert!(!stable.allows(&nightly), "upstream nightlies stay off stable");
        assert!(!stable.offers(&newer, &nightly), "upstream nightlies stay off stable");
    }
}
