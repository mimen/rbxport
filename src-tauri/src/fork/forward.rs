//! A client's road to its library host. A release window's page is
//! `tauri://localhost`, which WebKit counts as secure, so it blocks `http://`
//! and `ws://` to another machine as mixed content and allows them to
//! `127.0.0.1`. Each host gets a port on 127.0.0.1 that pipes bytes to it
//! unchanged, so the token, range requests and WebSocket upgrades pass as sent.
//!
//! Two more ports do the same for sound and for covers. `WebKit` opens about
//! six connections to one address, so a song that is already on this Mac would
//! wait behind every cover that still loads over a slow line.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, TcpListener as StdTcpListener};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tokio::net::{TcpListener, TcpStream};

/// A host behind a firewall that drops packets never refuses, and the
/// system's own connect timeout is over a minute. The client shows the host
/// unreachable after one of these, so it stays short.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Why a connection to the host failed, as the client's notice names it.
#[derive(Debug, Serialize)]
pub struct Unreachable {
    /// `refused`, `timedOut` or `other`.
    pub reason: &'static str,
    pub message: String,
}

/// Host `name:port` to the local port that reaches it.
#[derive(Default)]
pub struct Forwards(Mutex<HashMap<String, u16>>);

/// Only a `MagicDNS` name, which the CSP allowed before this existed, so a
/// script in the page cannot use the forward to reach anything else.
pub(crate) fn tailnet_name(host: &str) -> bool {
    host.len() > ".ts.net".len()
        && host.ends_with(".ts.net")
        && host.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
}

async fn connect(target: &str) -> Result<TcpStream, Unreachable> {
    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(target)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(e)) => {
            let reason = match e.kind() {
                ErrorKind::ConnectionRefused => "refused",
                ErrorKind::TimedOut => "timedOut",
                _ => "other",
            };
            Err(Unreachable { reason, message: e.to_string() })
        }
        Err(_) => Err(Unreachable { reason: "timedOut", message: format!("No answer in {} seconds.", CONNECT_TIMEOUT.as_secs()) }),
    }
}

/// Opens and closes one connection to `host:port`, for the client's check.
pub async fn reach(host: &str, port: u16) -> Result<(), Unreachable> {
    if !tailnet_name(host) {
        return Err(Unreachable { reason: "other", message: format!("{host} is not a Tailscale name.") });
    }
    connect(&format!("{host}:{port}")).await.map(drop)
}

/// How often `up` tries the host. Each try is one bare connection, no request and no log line.
const TRY_EVERY: Duration = Duration::from_secs(1);
/// `up` and `gone` give up after this, so one left behind by a reloaded page ends.
const WAIT_LIMIT: Duration = Duration::from_secs(300);

/// Waits until `host:port` takes a connection.
pub async fn up(host: &str, port: u16) -> bool {
    tailnet_name(host) && tokio::time::timeout(WAIT_LIMIT, answers(&format!("{host}:{port}"))).await.is_ok()
}

async fn answers(target: &str) {
    while connect(target).await.is_err() {
        tokio::time::sleep(TRY_EVERY).await;
    }
}

/// Waits until the app at `host:port` goes away, on one silent connection.
pub async fn gone(host: &str, port: u16) -> bool {
    tailnet_name(host) && tokio::time::timeout(WAIT_LIMIT, closes(&format!("{host}:{port}"))).await.is_ok()
}

async fn closes(target: &str) {
    if let Ok(mut stream) = connect(target).await {
        let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut [0_u8; 1]).await;
    }
}

fn listen() -> std::io::Result<(StdTcpListener, u16)> {
    let listener = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

/// The local port for `host:port`, listening from the first call on.
pub fn local_port(forwards: &Forwards, host: &str, port: u16) -> Result<u16, String> {
    if !tailnet_name(host) {
        return Err(format!("{host} is not a Tailscale name. Enter the host's address as Preferences › Server shows it there."));
    }
    let target = format!("{host}:{port}");
    let mut held = forwards.0.lock().map_err(|e| e.to_string())?;
    if let Some(&local) = held.get(&target) {
        return Ok(local);
    }
    let (listener, local) = listen().map_err(|e| e.to_string())?;
    held.insert(target.clone(), local);
    tracing::info!(local, %target, "forwarding to the library host");
    tauri::async_runtime::spawn(serve(listener, target));
    Ok(local)
}

/// Whether a connection opens with the events socket, read without taking it.
async fn is_events(page: &TcpStream) -> bool {
    const START: &[u8] = b"GET /events";
    let mut head = [0_u8; START.len()];
    for _ in 0..200 {
        match page.peek(&mut head).await {
            Ok(n) if n >= START.len() || !START.starts_with(&head[..n]) || n == 0 => return head == START,
            Ok(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            Err(_) => return false,
        }
    }
    false
}

/// Serves the calls' port, and opens the ones for sound and covers. The page asks for those at `/near/ports` and uses
/// this one for what has none.
async fn serve(listener: StdTcpListener, target: String) {
    let own = [listen().ok(), listen().ok()];
    let [sound, covers] = own.each_ref().map(|door| door.as_ref().map(|(_, port)| *port));
    let near = super::near::with_ports(super::near::Near::new(&target).router(), super::near::Ports { sound, covers });
    // A page retrying against a closed host would otherwise fill the log.
    let failing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (door, _) in own.into_iter().flatten() {
        tauri::async_runtime::spawn(answer(door, target.clone(), near.clone(), std::sync::Arc::clone(&failing)));
    }
    answer(listener, target, near, failing).await;
}

async fn answer(listener: StdTcpListener, target: String, near: axum::Router, failing: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    let listener = match TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(e) => {
            tracing::warn!(error = %e, "could not forward to the library host");
            return;
        }
    };
    loop {
        let mut page = match listener.accept().await {
            Ok((page, _)) => page,
            Err(e) => {
                tracing::warn!(error = %e, "forward accept failed");
                continue;
            }
        };
        let target = target.clone();
        let failing = std::sync::Arc::clone(&failing);
        let near = near.clone();
        tauri::async_runtime::spawn(async move {
            // The events socket is piped as it is. Everything else goes through `near.rs`.
            if !is_events(&page).await {
                let service = hyper_util::service::TowerToHyperService::new(near);
                let served = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(page), service).await;
                if let Err(e) = served {
                    tracing::debug!(error = %e, "a page's connection ended early");
                }
                return;
            }
            match connect(&target).await {
                Ok(mut host) => {
                    failing.store(false, std::sync::atomic::Ordering::Relaxed);
                    let _ = tokio::io::copy_bidirectional(&mut page, &mut host).await;
                }
                Err(e) => {
                    if !failing.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        tracing::warn!(reason = e.reason, error = %e.message, %target, "could not reach the library host; further failures are not logged until it answers");
                    }
                }
            }
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn forwards_only_to_a_tailnet_name() {
        assert!(tailnet_name("milads-mac-mini.taild31e9a.ts.net"));
        for host in ["example.com", "127.0.0.1", "100.82.222.93", ".ts.net", "evil.ts.net.example.com", "a b.ts.net"] {
            assert!(!tailnet_name(host), "{host}");
            assert!(local_port(&Forwards::default(), host, 80).is_err(), "{host}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sound_and_covers_have_ports_of_their_own_that_reach_the_same_host() {
        let host = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let target = host.local_addr().unwrap().to_string();
        let router = axum::Router::new().fallback(|request: axum::extract::Request| async move { request.uri().path().to_owned() });
        tokio::spawn(async move { axum::serve(host, router).await });
        let (listener, calls) = listen().unwrap();
        tokio::spawn(serve(listener, target));

        let answer = reqwest::get(format!("http://127.0.0.1:{calls}/near/ports")).await.unwrap();
        assert_eq!(answer.headers().get("access-control-allow-origin").unwrap(), "*", "the page may read it");
        let ports: HashMap<String, u16> = answer.json().await.unwrap();
        let (sound, covers) = (ports["sound"], ports["covers"]);
        assert!(sound != covers && sound != calls && covers != calls, "{ports:?} {calls}");
        for port in [calls, sound, covers] {
            assert_eq!(reqwest::get(format!("http://127.0.0.1:{port}/artwork/7")).await.unwrap().text().await.unwrap(), "/artwork/7");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn waiting_ends_when_the_host_comes_and_when_it_goes() {
        let address = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap();
        let coming = tokio::spawn(async move { answers(&address.to_string()).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!coming.is_finished(), "nothing listens yet");
        let host = TcpListener::bind(address).await.unwrap();
        tokio::time::timeout(Duration::from_secs(4), coming).await.unwrap().unwrap();
        let _probe = host.accept().await.unwrap();

        let going = tokio::spawn(async move { closes(&address.to_string()).await });
        let (held, _) = host.accept().await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!going.is_finished(), "the host is still there");
        drop(held);
        tokio::time::timeout(Duration::from_secs(2), going).await.unwrap().unwrap();
        assert!(!up("example.com", 80).await && !gone("example.com", 80).await, "only a Tailscale name");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_closed_port_reads_as_refused() {
        let port = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
        let failed = connect(&format!("127.0.0.1:{port}")).await.unwrap_err();
        assert_eq!(failed.reason, "refused", "{}", failed.message);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_host_that_drops_packets_times_out_in_seconds() {
        // TEST-NET-1 is never routed, so the connect hangs as it does behind a dropping firewall.
        let started = std::time::Instant::now();
        let failed = connect("192.0.2.1:48650").await.unwrap_err();
        assert!(matches!(failed.reason, "timedOut" | "other"), "{failed:?}");
        assert!(started.elapsed() < CONNECT_TIMEOUT + Duration::from_secs(1));
    }
}
