//! A sync from another Mac with something going wrong in the middle of it:
//! the real server, exporter and downloads, onto a plain folder as the stick.

#![allow(clippy::unwrap_used)]

use std::future::Future;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use rbl_db::fixture;
use tauri::test::MockRuntime;

use super::tests::whole::{contents, fill, library, library_of, load, pull, wav, Stick, N};
use super::*;

/// What happens to a request instead of its answer, if anything. It gets the library's folder.
type Fault = dyn Fn(&Path, &Request) -> Option<Response> + Send + Sync;

/// Says that the host takes the request and never answers, as one that has gone to sleep.
const ASLEEP: StatusCode = StatusCode::IM_A_TEAPOT;
/// Says that the answer takes a second to come.
const SLOW: StatusCode = StatusCode::TOO_EARLY;

struct World {
    dir: tempfile::TempDir,
    stick: tempfile::TempDir,
    location: rbl_db::LibraryLocation,
    state: Arc<AppState>,
    app: tauri::App<MockRuntime>,
    client: tauri::App<MockRuntime>,
    host: Host,
}

/// `contents`, with each cover under the song it is of: the number a cover gets depends on what the stick held before.
/// The songs' ä has one spelling here. exFAT gives it back as two characters, APFS as it was written.
fn held(stick: &Path) -> std::collections::BTreeMap<String, String> {
    let mut held: std::collections::BTreeMap<_, _> = contents(stick).into_iter().map(|(path, hash)| (path.replace("a\u{308}", "\u{e4}"), hash)).collect();
    for track in rbl_export::Manifest::load(stick).iter().flat_map(|record| &record.tracks) {
        let Some((folder, name)) = track.artwork.trim_start_matches('/').rsplit_once('/') else { continue };
        let number: String = name.chars().filter(char::is_ascii_digit).collect();
        for (letter, size) in [("a", ""), ("a", "_m"), ("b", ""), ("b", "_m")] {
            if let Some(cover) = held.remove(&format!("{folder}/{letter}{number}{size}.jpg")) {
                held.insert(format!("cover {letter}{size} of {}", track.library_id), cover);
            }
        }
    }
    held
}

/// The files that only one of two sticks has, or that are not the same.
fn differ(here: &Path, there: &Path) -> Vec<String> {
    let (here, there) = (held(here), held(there));
    here.iter().filter(|(k, v)| there.get(*k) != Some(v)).chain(there.iter().filter(|(k, _)| !here.contains_key(*k))).map(|(k, _)| k.clone()).collect()
}

/// What the person is told, without the paths, which differ between the Macs.
fn said(outcome: &AppResult<ExportReportDto>) -> String {
    match outcome {
        Ok(r) => format!("skipped {:?}, failed {:?}, warned {:?}, verified {}", r.skipped, r.failed.len(),
            r.warnings.iter().map(|w| (w.title.as_str(), w.reason.as_str())).collect::<Vec<_>>(), r.verified),
        Err(e) => format!("refused {:?}", e.kind),
    }
}

impl World {
    async fn new(fault: impl Fn(&Path, &Request) -> Option<Response> + Send + Sync + 'static) -> Self {
        let world = Self::asleep(fault).await;
        load(&world.state, &world.location);
        world
    }

    /// One whose library has not finished loading.
    async fn asleep(fault: impl Fn(&Path, &Request) -> Option<Response> + Send + Sync + 'static) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let library = library(dir.path());
        Self::serving(dir, library, fault).await
    }

    async fn serving(dir: tempfile::TempDir, (location, state, app): (rbl_db::LibraryLocation, Arc<AppState>, tauri::App<MockRuntime>), fault: impl Fn(&Path, &Request) -> Option<Response> + Send + Sync + 'static) -> Self {
        let (stop, stopped) = tokio::sync::watch::channel(());
        std::mem::forget(stop);
        let ctx = Ctx { app: app.handle().clone(), token: "t".into(), version: "v".into(), stop: stopped };
        let (fault, root): (Arc<Fault>, _) = (Arc::new(fault), dir.path().to_path_buf());
        let router = super::super::server::router(ctx).layer(axum::middleware::from_fn(move |request: Request, next: axum::middleware::Next| {
            let instead = fault(&root, &request);
            async move {
                match instead {
                    Some(response) if response.status() == ASLEEP => std::future::pending().await,
                    Some(response) if response.status() == SLOW => {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        next.run(request).await
                    }
                    Some(response) => response,
                    None => next.run(request).await,
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await });
        let host = Host { base, name: format!("faults-{}.ts.net", uuid::Uuid::new_v4()), token: "t".into(), version: "v".into(), waits: fetch::Waits::default() };
        Self { dir, stick: tempfile::tempdir().unwrap(), location, state, app, client: tauri::test::mock_app(), host }
    }

    fn cache(&self) -> PathBuf {
        rbl_backup::state_dir().join("cache/fork-remote").join(&self.host.name)
    }

    async fn sync(&self) -> AppResult<ExportReportDto> { self.sync_to(self.stick.path()).await }

    /// Fills a stick from the client. One that takes over a minute hangs.
    async fn sync_to(&self, stick: &Path) -> AppResult<ExportReportDto> {
        let (app, host, stick) = (self.client.handle().clone(), self.host.clone(), stick.to_str().unwrap().to_owned());
        let path = stick.clone();
        let mut running = tokio::task::spawn_blocking(move || fill(&app, &host, Path::new(&stick)));
        if let Ok(done) = tokio::time::timeout(Duration::from_secs(60), &mut running).await {
            return done.unwrap();
        }
        crate::commands::cancel_export(&path);
        let _ = running.await;
        panic!("the sync hung");
    }

    /// The Sync Manager's Sync on this stick, with `more` beside what it always sends.
    async fn press(&self, more: Value) -> SyncDeviceReportDto {
        let mut args = serde_json::json!({ "playlists": [fixture::playlist_id(0)], "destinations": [self.stick.path()] });
        args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let (app, host, args) = (self.client.handle().clone(), self.host.clone(), serde_json::from_value::<SyncArgs>(args).unwrap());
        tokio::task::spawn_blocking(move || sync_devices(&app, &host, &args).unwrap().remove(0)).await.unwrap()
    }

    /// A press of the button at the library's own Mac, with the stick in there.
    async fn press_there(&self, delete: bool) -> AppResult<ExportReportDto> {
        let (app, state, stick) = (self.app.handle().clone(), Arc::clone(&self.state), self.stick.path().to_path_buf());
        tokio::task::spawn_blocking(move || {
            let (library, share) = (state.library().unwrap(), state.share_root());
            let chosen = ExportSelection::from_playlists(&state, &library, &share, &[fixture::playlist_id(0)], false).unwrap();
            let reservation = reserve_export(&app, &stick, None).unwrap();
            let volume = rbl_core::durable::VolumeIdentity::capture(&stick).unwrap();
            chosen.for_stick_inspected(&state, &library, &share, &stick, delete, Some(&volume))
                .and_then(|chosen| write_export_registered(&app, &stick, &chosen, None, None, &reservation))
        }).await.unwrap()
    }

    /// Fills another stick at the host, as upstream does.
    async fn twin(&self) -> (AppResult<ExportReportDto>, tempfile::TempDir) {
        let twin = tempfile::tempdir().unwrap();
        (self.fill_there(twin.path(), None).await, twin)
    }

    async fn fill_there(&self, stick: &Path, format: Option<rbl_export::CompatibilityFormat>) -> AppResult<ExportReportDto> {
        let (app, state, stick) = (self.app.handle().clone(), Arc::clone(&self.state), stick.to_path_buf());
        tokio::task::spawn_blocking(move || {
            let library = state.library().unwrap();
            let chosen = ExportSelection::from_playlists(&state, &library, &state.share_root(), &[fixture::playlist_id(0)], false).unwrap();
            let reservation = reserve_export(&app, &stick, None).unwrap();
            write_export_registered(&app, &stick, &chosen, None, format, &reservation)
        }).await.unwrap()
    }

    /// The stick and what is said of it are what the host would have made of the library as it is now.
    async fn as_the_host_would(&self, outcome: &AppResult<ExportReportDto>, case: &str) {
        let (there, twin) = self.twin().await;
        assert_eq!(said(outcome), said(&there), "{case}: {outcome:?}");
        let differ = differ(self.stick.path(), twin.path());
        assert!(differ.is_empty(), "{case}: not the host's: {differ:?}");
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.cache());
    }
}

/// The host file a request is for.
fn wanted(request: &Request) -> Option<PathBuf> {
    (request.uri().path() == "/usb/file").then(|| query_value(request.uri(), "path").map(PathBuf::from)).flatten()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_restarts_midway_loses_no_song() {
    for at in [0, 3, 9] {
        let seen = AtomicUsize::new(0);
        // A restarted app has listed no file yet.
        let world = World::new(move |dir, request| {
            if wanted(request).is_some() && seen.fetch_add(1, Ordering::SeqCst) == at {
                let library = dir.file_name().unwrap().to_string_lossy().into_owned();
                SERVED.lock().retain(|path| !path.to_string_lossy().contains(&library));
            }
            None
        }).await;
        let outcome = world.sync().await;
        assert!(said(&outcome).starts_with("skipped [], failed 0, warned []"), "restarted at file {at}: {outcome:?}");
        world.as_the_host_would(&outcome, &format!("restarted at file {at}")).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_still_loading_its_library_is_waited_for() {
    let world = World::asleep(|_, _| None).await;
    let (state, location) = (Arc::clone(&world.state), world.location.clone());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        load(&state, &location);
    });
    let outcome = world.sync().await;
    world.as_the_host_would(&outcome, "loaded meanwhile").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_song_that_breaks_off_at_a_bad_spot_on_the_hosts_disk_is_said_and_the_rest_arrives() {
    let world = World::new(|_, request| {
        let path = wanted(request).filter(|path| path.to_string_lossy().contains("Träck 2") && request.method() == axum::http::Method::GET)?;
        let bytes = std::fs::read(path).unwrap();
        let from: usize = request.headers().get("range")?.to_str().ok()?.strip_prefix("bytes=")?.trim_end_matches('-').parse().ok()?;
        let readable = Bytes::copy_from_slice(&bytes[from.min(100_000)..100_000]);
        let length = bytes.len() - from;
        let body = futures_util::stream::unfold(Some(readable), |left| async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            match left {
                Some(bytes) if !bytes.is_empty() => Some((Ok(bytes), Some(Bytes::new()))),
                _ => Some((Err(std::io::Error::from_raw_os_error(libc::EIO)), None)),
            }
        });
        Some((StatusCode::PARTIAL_CONTENT, [("content-length", length.to_string())], Body::from_stream(body)).into_response())
    }).await;
    let outcome = world.sync().await;
    // The twin's host cannot read it at all.
    use std::os::unix::fs::PermissionsExt as _;
    let song = world.dir.path().join("music/Träck 2.wav");
    std::fs::set_permissions(&song, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert_ne!(said(&outcome), "skipped [], failed 0, warned [], verified true");
    world.as_the_host_would(&outcome, "a bad spot").await;
}

/// One of the files of song 3 goes missing or cannot be read, before the
/// sync or once it is under way. The stick and the report are the host's own.
async fn a_file_that_fails(which: &'static str) {
    use std::os::unix::fs::PermissionsExt as _;
    let place = move |dir: &Path| match which {
        "song" => dir.join("music/Träck 3.wav"),
        "grid" => dir.join("share/PIONEER/USBANLZ/003/00000003/ANLZ0000.DAT"),
        "colours" => dir.join("share/PIONEER/USBANLZ/003/00000003/ANLZ0000.EXT"),
        _ => dir.join("share/PIONEER/Artwork/003/00000003/artwork.jpg"),
    };
    let harm = |path: &Path, gone: bool| if gone { std::fs::remove_file(path).unwrap() } else { std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap() };
    for (gone, midway) in [(true, false), (false, false), (true, true), (false, true)] {
        let case = format!("{which} {} {}", if gone { "gone" } else { "unreadable" }, if midway { "midway" } else { "before" });
        let done = std::sync::atomic::AtomicBool::new(!midway);
        let world = World::new(move |dir, request| {
            // The first file asked for: everything has been listed by then.
            if wanted(request).is_some() && !done.swap(true, Ordering::SeqCst) { harm(&place(dir), gone) }
            None
        }).await;
        let path = place(world.dir.path());
        assert!(path.exists(), "{}", path.display());
        if !midway { harm(&path, gone) }
        let mut outcome = world.sync().await;
        if which == "cover" && gone && midway {
            // Its smaller sizes are still there, so the stick gets the cover it was promised. The next sync takes it away.
            assert_eq!(said(&outcome), "skipped [], failed 0, warned [], verified true", "{case}");
            outcome = world.sync().await;
        }
        world.as_the_host_would(&outcome, &case).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_song_that_fails_is_said_as_the_host_says_it() { a_file_that_fails("song").await }
#[tokio::test(flavor = "multi_thread")]
async fn a_beat_grid_that_fails_is_said_as_the_host_says_it() { a_file_that_fails("grid").await }
#[tokio::test(flavor = "multi_thread")]
async fn coloured_waveforms_that_fail_are_said_as_the_host_says_it() { a_file_that_fails("colours").await }
#[tokio::test(flavor = "multi_thread")]
async fn a_cover_that_fails_is_said_as_the_host_says_it() { a_file_that_fails("cover").await }

/// Song 3 has a cue, and the host cannot give one of its analysis files or
/// both. The stick has the cue all the same. If it had the song before the
/// cue was set, it keeps the grid and the waveforms. If not, it is what the
/// host would have made, and the same is said of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_song_whose_analysis_fails_at_the_host_keeps_its_cue() {
    use std::os::unix::fs::PermissionsExt as _;
    let mut wrong = Vec::new();
    for files in [&["DAT"][..], &["EXT"], &["DAT", "EXT"]] {
        for gone in [true, false] {
            for had in [false, true] {
                let case = format!("{} {}, the stick {} it", files.join(" and "), if gone { "gone" } else { "locked" }, if had { "had" } else { "never had" });
                let world = World::asleep(|_, _| None).await;
                let analysis = world.dir.path().join("share/PIONEER/USBANLZ/003/00000003/ANLZ0000.DAT");
                std::fs::write(analysis.with_extension("EXT"), rbl_anlz::AnlzBuilder::new().path("/x.wav").waveform_scroll(b"PWV3", 1, &[5; 600]).finish()).unwrap();
                if had {
                    load(&world.state, &world.location);
                    world.sync().await.unwrap();
                }
                fixture::add_raw_cue(&world.location, 3, 1500).unwrap();
                load(&world.state, &world.location);
                for file in files {
                    let path = analysis.with_extension(file);
                    if gone { std::fs::remove_file(path).unwrap() } else { std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap() }
                }
                for round in ["first", "second"] {
                    let outcome = world.sync().await;
                    let record = rbl_export::Manifest::load(world.stick.path()).unwrap();
                    let song = record.tracks.iter().find(|track| track.library_id == fixture::track_id(3).parse::<u64>().unwrap()).unwrap();
                    let read = |file: &str| rbl_anlz::Anlz::read(&world.stick.path().join(song.anlz_dir.trim_start_matches('/')).join("ANLZ0000").with_extension(file)).ok();
                    let times = |cues: Vec<rbl_anlz::CueEntry>| cues.iter().map(|cue| cue.time_ms).collect::<Vec<_>>();
                    let (dat, ext) = (read("DAT"), read("EXT"));
                    let cues = [dat.as_ref().map(|dat| times(dat.legacy_cue_entries())), ext.as_ref().map(|ext| times(ext.cue_entries()))];
                    if cues != [Some(vec![1500]), Some(vec![1500])] { wrong.push(format!("{case}, {round} sync: the cues in DAT and EXT are {cues:?}, and it said {}", said(&outcome))); }
                    let drawn = [dat.is_some_and(|dat| dat.waveform(b"PWAV").is_some() && dat.beat_grid().is_some_and(|beats| !beats.is_empty())), ext.is_some_and(|ext| ext.waveform(b"PWV3").is_some())];
                    if had && drawn != [true, true] { wrong.push(format!("{case}, {round} sync: grid and waveforms there {drawn:?}, and it said {}", said(&outcome))); }
                    if !had {
                        let (there, twin) = world.twin().await;
                        if said(&outcome) != said(&there) || held(world.stick.path()) != held(twin.path()) { wrong.push(format!("{case}, {round} sync: not the host's, {} here and {} there", said(&outcome), said(&there))); }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_works_at_every_step_and_leaves_no_library() {
    let (at, seen) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (stall, count) = (Arc::clone(&at), Arc::clone(&seen));
    // Request number `at` is answered with a promise that is never kept.
    let mut world = World::new(move |_, _| (count.fetch_add(1, Ordering::SeqCst) == stall.load(Ordering::SeqCst))
        .then(|| ([("content-length", "1000")], Body::from_stream(futures_util::stream::pending::<std::io::Result<Bytes>>())).into_response())).await;
    for step in [0, 1, 2, 5, 9, 20] {
        let mut plain = Duration::ZERO;
        for stalled in [false, true] {
            at.store(if stalled { step } else { usize::MAX }, Ordering::SeqCst);
            seen.store(0, Ordering::SeqCst);
            let _ = std::fs::remove_dir_all(world.cache());
            world.stick = tempfile::tempdir().unwrap();
            let path = world.stick.path().to_str().unwrap().to_owned();
            let pressed = Arc::new(parking_lot::Mutex::new(None));
            let (press, count) = (Arc::clone(&pressed), Arc::clone(&seen));
            std::thread::spawn(move || {
                while count.load(Ordering::SeqCst) <= step { std::thread::sleep(Duration::from_millis(5)) }
                if stalled { std::thread::sleep(Duration::from_millis(300)) }
                *press.lock() = Some(Instant::now());
                crate::commands::cancel_export(&path);
            });
            let outcome = world.sync().await;
            let took = pressed.lock().map_or(Duration::ZERO, |at| at.elapsed());
            let cancelled = matches!(&outcome, Err(e) if matches!(e.kind, ErrorKind::Cancelled));
            if !stalled {
                // What the exporter needs to clear away what it staged, which is not little on a busy Mac.
                if cancelled { plain = took }
                continue;
            }
            assert!(cancelled, "stalled at request {step}: {outcome:?}");
            let limit = Duration::from_secs(2).max(plain + Duration::from_secs(1));
            assert!(took < limit, "stalled at request {step}: {took:?}, and {plain:?} when nothing is stalled");
            assert!(!world.stick.path().join("PIONEER/rekordbox/export.pdb").exists(), "stalled at request {step}");
        }
    }
    at.store(usize::MAX, Ordering::SeqCst);
    let outcome = world.sync().await;
    world.as_the_host_would(&outcome, "after every cancel").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_song_replaced_midway_arrives_as_the_new_recording() {
    let done = std::sync::atomic::AtomicBool::new(false);
    let world = World::new(move |dir, request| {
        if wanted(request).is_some() && !done.swap(true, Ordering::SeqCst) {
            for i in 0..N { wav(&dir.join(format!("music/Träck {i}.wav")), 201 + 2 * i as u8) }
        }
        None
    }).await;
    let outcome = world.sync().await;
    world.as_the_host_would(&outcome, "every song replaced").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_sticks_at_once_are_both_the_hosts_and_each_song_comes_once() {
    let songs = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&songs);
    let mut world = World::new(move |_, request| {
        if request.method() == axum::http::Method::GET && wanted(request).is_some_and(|path| path.extension().is_some_and(|ext| ext == "wav")) { count.fetch_add(1, Ordering::SeqCst); }
        None
    }).await;
    let other = tempfile::tempdir().unwrap();
    let sticks = [world.stick.path().to_str().unwrap().to_owned(), other.path().to_str().unwrap().to_owned()];
    let (app, host) = (world.client.handle().clone(), world.host.clone());
    let args: SyncArgs = serde_json::from_value(serde_json::json!({ "playlists": [fixture::playlist_id(0)], "destinations": sticks })).unwrap();
    let reports = tokio::task::spawn_blocking(move || sync_devices(&app, &host, &args)).await.unwrap().unwrap();
    assert_eq!(songs.load(Ordering::SeqCst), N);
    let mut other = Some(other);
    for report in reports {
        assert_eq!(world.stick.path().to_str(), Some(&*report.path));
        world.as_the_host_would(&Ok(report.report.unwrap()), &report.path).await;
        if let Some(other) = other.take() { world.stick = other }
    }
}

/// WebKit goes by the type where an address has no file name. These are the ones it played a real song of each kind with.
#[tokio::test(flavor = "multi_thread")]
async fn every_kind_of_song_has_a_type_that_plays() {
    const KINDS: [(&str, &str); 9] = [("mp3", "audio/mpeg"), ("m4a", "audio/mp4"), ("aac", "audio/aac"), ("flac", "audio/flac"), ("wav", "audio/wav"), ("aiff", "audio/aiff"), ("aif", "audio/aiff"), ("ogg", "audio/ogg"), ("opus", "audio/ogg")];
    let songs: Vec<(String, &str)> = KINDS.iter().flat_map(|(kind, plays)| [((*kind).to_owned(), *plays), (kind.to_uppercase(), *plays)]).collect();
    let dir = tempfile::tempdir().unwrap();
    let made = library_of(dir.path(), songs.len(), 10);
    for (i, (kind, _)) in songs.iter().enumerate() {
        let path = dir.path().join(format!("music/Kind {i}.{kind}"));
        std::fs::write(&path, b"a song").unwrap();
        fixture::point_at_audio(&made.0, i, path.to_str().unwrap(), 2).unwrap();
    }
    let world = World::serving(dir, made, |_, _| None).await;
    load(&world.state, &world.location);
    let mut wrong = Vec::new();
    for (i, (kind, plays)) in songs.iter().enumerate() {
        let answer = reqwest::get(format!("{}/audio/{}?token=t", world.host.base, fixture::track_id(i))).await.unwrap();
        assert_eq!(answer.status(), reqwest::StatusCode::OK, "{kind}");
        let said = answer.headers()["content-type"].to_str().unwrap().to_owned();
        if said != *plays { wrong.push(format!("{kind}: {said}, not {plays}")) }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cover_changed_at_the_host_is_not_kept_for_good() {
    let world = World::new(|_, _| None).await;
    let url = format!("{}/artwork/{}", world.host.base, fixture::track_id(2));
    let ask = |tag: Option<String>| {
        let request = reqwest::Client::new().get(&url).header("authorization", "Bearer t");
        tag.map_or(request.try_clone().unwrap(), |tag| request.header("if-none-match", tag)).send()
    };
    let first = ask(None).await.unwrap();
    let kept = first.headers()["cache-control"].to_str().unwrap().to_owned();
    assert!(!kept.contains("immutable"), "{kept}");
    let tag = first.headers()["etag"].to_str().unwrap().to_owned();
    let bytes = first.bytes().await.unwrap();
    let again = ask(Some(tag.clone())).await.unwrap();
    assert_eq!((again.status(), again.bytes().await.unwrap().len()), (reqwest::StatusCode::NOT_MODIFIED, 0), "a cover that is still right costs no bytes");
    std::fs::write(world.dir.path().join("share/PIONEER/Artwork/002/00000002/artwork.jpg"), b"another cover").unwrap();
    let new = ask(Some(tag)).await.unwrap();
    assert_eq!(new.status(), reqwest::StatusCode::OK);
    assert_ne!(new.bytes().await.unwrap(), bytes);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stick_swapped_since_it_was_ticked_is_not_written() {
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    let world = World::new(move |_, _| { count.fetch_add(1, Ordering::SeqCst); None }).await;
    let stick = world.stick.path().to_str().unwrap().to_owned();
    let ticked = |id: String| serde_json::json!({ "expectedVolumeIds": { stick.clone(): id } });
    let other = world.press(ticked("dev:0".into())).await;
    assert!(other.report.is_none() && other.error.as_deref().unwrap_or_default().contains("Select it again"), "{:?}", other.error);
    let reviewed = world.press(serde_json::json!({ "migration": { "libraryContext": "x", "catalogRevisions": { stick.clone(): "another" } } })).await;
    assert!(reviewed.report.is_none() && reviewed.error.is_some(), "its playlists changed since they were reviewed");
    assert_eq!((asked.load(Ordering::SeqCst), contents(world.stick.path()).len()), (0, 0), "nothing asked, nothing written");
    let same = world.press(ticked(rbl_devices::volume_id(world.stick.path()))).await;
    assert!(same.report.is_some(), "{:?}", same.error);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_network_that_cuts_every_answer_short_for_a_while_loses_no_song() {
    let (began, cut) = (parking_lot::Mutex::new(None), Arc::new(AtomicUsize::new(0)));
    let count = Arc::clone(&cut);
    let world = World::new(move |_, request| {
        let mut began = began.lock();
        if began.is_none() && wanted(request).is_none() { return None }
        // From the first file on, four seconds in which only the headers of any answer get through.
        if began.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(4) { return None }
        count.fetch_add(1, Ordering::SeqCst);
        let broken = futures_util::stream::once(async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            Err::<Bytes, _>(std::io::Error::from_raw_os_error(libc::ECONNRESET))
        });
        Some(([("content-length", "1000")], Body::from_stream(broken)).into_response())
    }).await;
    let outcome = world.sync().await;
    assert!(cut.load(Ordering::SeqCst) > 9, "every file asked for more than three times over");
    assert!(said(&outcome).starts_with("skipped [], failed 0, warned []"), "{outcome:?}");
    world.as_the_host_would(&outcome, "the network is back").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn songs_replaced_since_the_last_sync_arrive_over_a_slow_line() {
    let slow = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let line = Arc::clone(&slow);
    let world = World::new(move |_, request| (line.load(Ordering::SeqCst) && wanted(request).is_some()).then(|| SLOW.into_response())).await;
    world.sync().await.unwrap();
    let song = |i: usize| world.dir.path().join(format!("music/Träck {i}.wav"));
    for i in 0..N { wav(&song(i), 101 + 2 * i as u8) }
    load(&world.state, &world.location);
    let missing = || {
        let held: HashSet<String> = contents(world.stick.path()).into_values().collect();
        (0..N).filter(|i| !held.contains(&blake3::hash(&std::fs::read(song(*i)).unwrap()).to_string())).collect::<Vec<_>>()
    };
    slow.store(true, Ordering::SeqCst);
    let first = world.sync().await;
    let lacking = missing();
    slow.store(false, Ordering::SeqCst);
    let second = world.sync().await;
    assert!(lacking.is_empty(), "new recordings missing: {lacking:?}, though it said {}. After another sync, over a fast line: {:?}, {}", said(&first), missing(), said(&second));
    assert!(!said(&first).contains("source-unavailable"), "{}", said(&first));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_falls_asleep_is_said_and_the_next_sync_goes_through() {
    let (at, seen) = (Arc::new(AtomicUsize::new(usize::MAX)), Arc::new(AtomicUsize::new(0)));
    let (from, count) = (Arc::clone(&at), Arc::clone(&seen));
    let mut world = World::new(move |_, _| (count.fetch_add(1, Ordering::SeqCst) >= from.load(Ordering::SeqCst)).then(|| ASLEEP.into_response())).await;
    world.host.waits = fetch::Waits { silent: Duration::from_millis(200), patience: Duration::from_secs(1), ..Default::default() };
    let mut cut = 0;
    for step in [0, 1, 2, 4, 7, 9, 14, 25] {
        let before = contents(world.stick.path());
        let _ = std::fs::remove_dir_all(world.cache());
        for i in 0..N { wav(&world.dir.path().join(format!("music/Träck {i}.wav")), 101 + 2 * (step + i) as u8) }
        load(&world.state, &world.location);
        (seen.store(0, Ordering::SeqCst), at.store(step, Ordering::SeqCst));
        let outcome = world.sync().await;
        at.store(usize::MAX, Ordering::SeqCst);
        // One that was over before it came to that request.
        if seen.load(Ordering::SeqCst) <= step { outcome.unwrap(); continue }
        if outcome.is_ok() {
            // It had all it needed by then.
            let there: HashSet<String> = contents(world.stick.path()).into_values().collect();
            for i in 0..N { assert!(there.contains(&blake3::hash(&std::fs::read(world.dir.path().join(format!("music/Träck {i}.wav"))).unwrap()).to_string()), "asleep from request {step}: song {i}") }
            assert!(!said(&outcome).contains("unavailable"), "{}", said(&outcome));
            continue;
        }
        cut += 1;
        assert!(outcome.as_ref().is_err_and(|e| e.message.contains("stopped answering")), "asleep from request {step}: {outcome:?}");
        assert_eq!(contents(world.stick.path()), before, "asleep from request {step}");
        world.sync().await.unwrap();
    }
    assert!(cut >= 5, "{cut}");
    world.stick = tempfile::tempdir().unwrap();
    let outcome = world.sync().await;
    world.as_the_host_would(&outcome, "awake again").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stick_without_room_says_so_and_takes_the_sync_once_it_has() {
    let world = World::new(|_, _| None).await;
    let disk = Small::at(world.stick.path());
    disk.fill("Films", 500_000, 500_000);
    let outcome = world.sync().await;
    let said = outcome.as_ref().unwrap_err().full_message();
    assert!(said.to_lowercase().contains("space"), "{said}");
    assert!(!disk.mount.join("PIONEER/rekordbox/export.pdb").exists());
    std::fs::remove_dir_all(disk.mount.join("Films")).unwrap();
    let outcome = world.sync().await;
    world.as_the_host_would(&outcome, "with room").await;
}

/// A small disk, as this Mac's own or as a stick, mounted at `mount`. One at a time.
struct Small { _dir: tempfile::TempDir, mount: PathBuf, _only: parking_lot::MutexGuard<'static, ()> }
static ONLY: parking_lot::Mutex<()> = parking_lot::const_mutex(());

impl Small {
    fn at(mount: &Path) -> Self {
        let only = ONLY.lock();
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("small.dmg");
        std::fs::create_dir_all(mount).unwrap();
        let hdiutil = |args: &[&std::ffi::OsStr]| assert!(std::process::Command::new("hdiutil").args(args).status().unwrap().success());
        hdiutil(&["create".as_ref(), "-quiet".as_ref(), "-size".as_ref(), "24m".as_ref(), "-fs".as_ref(), "APFS".as_ref(), "-volname".as_ref(), "FORKSMALL".as_ref(), "-o".as_ref(), image.as_ref()]);
        hdiutil(&["attach".as_ref(), "-quiet".as_ref(), "-nobrowse".as_ref(), "-mountpoint".as_ref(), mount.as_ref(), image.as_ref()]);
        Self { _dir: dir, mount: mount.to_path_buf(), _only: only }
    }

    /// Files of `piece` bytes each in `folder` until the disk takes no more, and then room for `left` bytes again.
    fn fill(&self, folder: &str, piece: usize, left: usize) {
        let folder = self.mount.join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        let file = |n: usize| folder.join(format!("{n}.mp3"));
        let mut n = 0;
        while std::fs::write(file(n), vec![n as u8; piece]).is_ok() { n += 1 }
        std::fs::remove_file(file(n)).unwrap();
        let room = self.mount.join("room");
        while std::fs::write(&room, vec![0; left]).is_err() {
            let _ = std::fs::remove_file(&room);
            n -= 1;
            std::fs::remove_file(file(n)).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        }
        std::fs::remove_file(room).unwrap();
    }
}

impl Drop for Small {
    fn drop(&mut self) {
        let _ = std::process::Command::new("hdiutil").args(["detach", "-quiet", "-force"]).arg(&self.mount).status();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn songs_edited_one_after_another_do_not_end_a_sync() {
    let (selections, edited) = (AtomicUsize::new(0), parking_lot::Mutex::new(HashSet::new()));
    let world = World::new(move |dir, request| {
        if request.uri().path() == "/usb/selection" { selections.fetch_add(1, Ordering::SeqCst); }
        // On a slow line, the DJ at the library's Mac stays just ahead of the sync.
        let turn = selections.load(Ordering::SeqCst).wrapping_sub(1);
        let path = wanted(request)?;
        let at = (0..N).find(|i| path.ends_with(format!("Träck {i}.wav")))?;
        if at > turn { return Some(ASLEEP.into_response()) }
        if at == turn && edited.lock().insert(at) { wav(&dir.join(format!("music/Träck {at}.wav")), 201 + 2 * at as u8) }
        None
    }).await;
    let outcome = world.sync().await;
    world.as_the_host_would(&outcome, "each song edited once").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stick_that_syncs_by_itself_goes_on_doing_so() {
    let world = World::new(|_, _| None).await;
    // The Sync Manager says nothing about it, which leaves it as the stick has it.
    for more in [serde_json::json!({ "automatic": true }), serde_json::json!({})] {
        let report = world.press(more.clone()).await;
        assert!(report.report.is_some(), "{:?}", report.error);
        assert!(rbl_export::sync_record::read(world.stick.path()).unwrap().automatic, "after {more}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mac_without_a_library_of_its_own_shows_what_a_stick_holds() {
    let world = World::new(|_, _| None).await;
    world.sync().await.unwrap();
    let state = state_of_stick(world.host.clone(), world.stick.path().to_str().unwrap().to_owned()).await.unwrap();
    assert_eq!(state["selected"][0]["libraryId"], fixture::playlist_id(0), "{state}");
    assert_eq!(state["onDevice"].as_array().unwrap().len(), 1, "{state}");
}

#[tokio::test(flavor = "multi_thread")]
async fn old_songs_make_room_on_a_full_disk_here() {
    let world = World::new(|_, _| None).await;
    let disk = Small::at(&world.cache());
    disk.fill("Users/dj/Music", 500_000, 300_000);
    let outcome = world.sync().await;
    world.as_the_host_would(&outcome, "a disk full of songs from earlier syncs").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn more_songs_than_this_mac_has_room_for_still_reach_the_stick() {
    let world = World::new(|_, _| None).await;
    let own = tempfile::tempdir().unwrap();
    let disk = Small::at(&own.path().join("mnt"));
    std::fs::create_dir_all(world.cache().parent().unwrap()).unwrap();
    std::fs::create_dir(disk.mount.join("songs")).unwrap();
    std::os::unix::fs::symlink(disk.mount.join("songs"), world.cache()).unwrap();
    // Room for two of the five songs. The rest of the disk is not ours.
    disk.fill("theirs", 100_000, 900_000);
    let theirs = contents(&disk.mount.join("theirs"));
    let outcome = world.sync().await;
    world.as_the_host_would(&outcome, "five songs through room for two").await;
    assert_eq!(contents(&disk.mount.join("theirs")), theirs);
}

#[tokio::test(flavor = "multi_thread")]
async fn songs_that_changed_stay_on_a_full_disk_until_the_exporter_has_seen_them() {
    let world = World::new(|_, _| None).await;
    let disk = Small::at(&world.cache());
    world.sync().await.unwrap();
    // Two new recordings, on a disk so small that whatever may go is taken away before each song.
    for i in [1, 3] { wav(&world.dir.path().join(format!("music/Träck {i}.wav")), 101 + 2 * i as u8) }
    load(&world.state, &world.location);
    disk.fill("theirs", 500_000, 1_500_000);
    let outcome = world.sync().await;
    assert!(!said(&outcome).contains("unavailable") && outcome.is_ok(), "{outcome:?}");
    let there: HashSet<String> = contents(world.stick.path()).into_values().collect();
    for i in 0..N { assert!(there.contains(&blake3::hash(&std::fs::read(world.dir.path().join(format!("music/Träck {i}.wav"))).unwrap()).to_string()), "song {i}") }
}

#[tokio::test(flavor = "multi_thread")]
async fn more_changed_songs_than_this_mac_has_room_for_are_said_and_come_once_it_has() {
    let world = World::new(|_, _| None).await;
    world.sync().await.unwrap();
    let before = contents(world.stick.path());
    // All five are new recordings, and the exporter has to see them all before it writes one. There is room for two,
    // and the rest of the disk is not ours.
    for i in 0..N { wav(&world.dir.path().join(format!("music/Träck {i}.wav")), 101 + 2 * i as u8) }
    load(&world.state, &world.location);
    std::fs::remove_dir_all(world.cache()).unwrap();
    let own = tempfile::tempdir().unwrap();
    let disk = Small::at(&own.path().join("mnt"));
    std::fs::create_dir(disk.mount.join("songs")).unwrap();
    std::os::unix::fs::symlink(disk.mount.join("songs"), world.cache()).unwrap();
    disk.fill("theirs", 100_000, 900_000);
    let said = world.sync().await.unwrap_err().message;
    assert_eq!(said, format!("This Mac's own disk is too full to hold the songs coming from {}. Free some space and sync again.", world.host.short()));
    assert_eq!(contents(world.stick.path()), before, "the stick is as it was");
    std::fs::remove_dir_all(disk.mount.join("theirs")).unwrap();
    let outcome = world.sync().await;
    assert!(outcome.is_ok(), "{outcome:?}");
    let there: HashSet<String> = contents(world.stick.path()).into_values().collect();
    for i in 0..N { assert!(there.contains(&blake3::hash(&std::fs::read(world.dir.path().join(format!("music/Träck {i}.wav"))).unwrap()).to_string()), "song {i}") }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_host_stays_awake_while_a_stick_is_filled_from_it() {
    let held = Arc::new(parking_lot::Mutex::new(String::new()));
    let seen = Arc::clone(&held);
    let world = World::new(move |_, request| {
        if wanted(request).is_some() && seen.lock().is_empty() {
            let out = std::process::Command::new("pmset").args(["-g", "assertions"]).output().unwrap();
            *seen.lock() = String::from_utf8_lossy(&out.stdout).into_owned();
        }
        None
    }).await;
    world.sync().await.unwrap();
    let held = held.lock().clone();
    assert!(held.contains("USB stick on another Mac"), "{held}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_reviewed_on_another_stick_is_not_written() {
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    let world = World::new(move |_, _| { count.fetch_add(1, Ordering::SeqCst); None }).await;
    let stick = world.stick.path();
    let (id, catalog) = (rbl_devices::volume_id(stick), rbl_export::device_library::catalog_revision(stick).unwrap());
    let export = |what: Value, volume: &str, catalog: &str, library: &str| {
        let mut args = serde_json::json!({ "destination": stick, "binding": { "volumeId": volume, "catalogRevision": catalog, "libraryContext": library } });
        args.as_object_mut().unwrap().extend(what.as_object().unwrap().clone());
        let (app, host, args) = (world.client.handle().clone(), world.host.clone(), serde_json::from_value::<ExportArgs>(args).unwrap());
        tokio::task::spawn_blocking(move || export_one(&app, &host, args))
    };
    let library = world.state.playlist_tree_snapshot().unwrap().1.unwrap();
    for what in [serde_json::json!({ "playlist": fixture::playlist_id(0) }), serde_json::json!({ "tracks": [fixture::track_id(1)] })] {
        assert!(export(what.clone(), "dev:0", &catalog, &library).await.unwrap().unwrap_err().message.contains("Select it again"), "another stick");
        assert!(export(what.clone(), &id, "another", &library).await.unwrap().is_err(), "its playlists changed since");
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert!(export(what, &id, &catalog, "another").await.unwrap().unwrap_err().message.contains("library changed"), "so did the library");
        asked.store(0, Ordering::SeqCst);
    }
    assert!(contents(stick).is_empty());
    export(serde_json::json!({ "playlist": fixture::playlist_id(0) }), &id, &catalog, &library).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stick_set_to_be_backed_up_is_not_ejected_without() {
    let mut world = World::new(|_, _| None).await;
    // macOS knows a volume by its real path.
    world.stick = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let disk = Small::at(world.stick.path());
    let own = tempfile::tempdir().unwrap();
    world.client.manage(Arc::new(AppState::with_backups(own.path().to_path_buf())));
    // A disk image is no stick to the app. So neither the eject nor the backup can be made, and each says so itself.
    let eject = || world.press(serde_json::json!({ "ejectAfterSync": true }));
    let plain = eject().await;
    assert!(plain.report.is_some() && !plain.ejected, "{:?}", plain.error);
    let id = rbl_devices::persistent_volume_id(&disk.mount).unwrap();
    let backups = own.path().join("device-libraries").join(blake3::hash(id.as_bytes()).to_hex().as_str());
    std::fs::create_dir_all(&backups).unwrap();
    std::fs::write(backups.join("on-eject"), b"1").unwrap();
    let backed_up = eject().await;
    assert!(backed_up.report.is_some() && !backed_up.ejected, "{:?}", backed_up.error);
    assert_ne!(backed_up.eject_error, plain.eject_error, "it went on to the eject without the backup");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stick_is_looked_at_once_it_is_shown_and_no_more_when_it_is_synced_ejected_or_formatted() {
    use super::super::look;
    let world = World::new(|_, _| None).await;
    assert!(world.press(serde_json::json!({})).await.error.is_none());
    let stick = world.stick.path();
    let named = look::files(stick);
    for held in contents(stick).keys().filter(|path| ["Contents/", "PIONEER/USBANLZ/", "PIONEER/Artwork/"].iter().any(|folder| path.starts_with(folder))) {
        assert!(named.contains(&stick.join(held)), "{held}");
    }
    state_of_stick(world.host.clone(), stick.to_str().unwrap().to_owned()).await.unwrap();
    assert!(named.iter().all(|file| look::SHOWN.lock().contains(file)));

    let ended = look::without_end(stick.to_owned());
    assert!(world.press(serde_json::json!({})).await.error.is_none());
    assert!(ended(), "a sync ends it");

    let own = tempfile::tempdir().unwrap();
    world.client.manage(Arc::new(AppState::with_backups(own.path().to_path_buf())));
    let ended = look::without_end(stick.to_owned());
    let refused = crate::commands::eject_device(world.client.state(), stick.to_str().unwrap().to_owned(), None).await;
    assert!(refused.is_err(), "a folder is no stick");
    assert!(ended(), "an eject ends it");

    let ended = look::without_end(stick.to_owned());
    let refused = crate::commands::format_device(stick.to_str().unwrap().to_owned(), crate::commands::FormatLayout::Fat32).await;
    assert!(refused.is_err(), "a folder is no stick, so nothing is erased");
    assert!(ended(), "a format ends it before it looks for the stick");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_host_could_not_read_once_comes_with_the_next_sync() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let disk = Arc::clone(&failing);
    let world = World::new(move |_, request| {
        let path = wanted(request).filter(|_| disk.load(Ordering::SeqCst))?;
        let bad = path.ends_with("Träck 2.wav") || path.ends_with("004/00000004/ANLZ0000.DAT");
        bad.then(|| (StatusCode::INTERNAL_SERVER_ERROR, "Input/output error").into_response())
    }).await;
    // On a stick that has neither yet, and then on one that has older ones.
    let first = world.sync().await;
    assert_ne!(said(&first), "skipped [], failed 0, warned [], verified true");
    failing.store(false, Ordering::SeqCst);
    let next = world.sync().await;
    world.as_the_host_would(&next, "a new song and a new grid").await;

    let song = world.dir.path().join("music/Träck 2.wav");
    wav(&song, 151);
    load(&world.state, &world.location);
    let arrived = || contents(world.stick.path()).into_values().any(|held| held == blake3::hash(&std::fs::read(&song).unwrap()).to_string());
    failing.store(true, Ordering::SeqCst);
    let first = world.sync().await;
    assert!(!arrived() && said(&first).contains("source-unavailable"), "{}", said(&first));
    failing.store(false, Ordering::SeqCst);
    let next = world.sync().await;
    assert!(arrived(), "the new recording never comes: {next:?}");
    // And then there is nothing left to do.
    world.sync().await.unwrap();
    assert!(world.sync().await.unwrap().up_to_date);
}

/// A song in 32 bits, which players cannot play and the exporter converts if asked to.
fn wav32(path: &Path, seed: u8) {
    let data: Vec<u8> = (0..705_600_u32).map(|n| (n as u8).wrapping_mul(seed) ^ (n >> 9) as u8).collect();
    let mut out = b"RIFF".to_vec();
    out.extend((36 + data.len() as u32).to_le_bytes());
    out.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
    out.extend(44_100_u32.to_le_bytes());
    out.extend(352_800_u32.to_le_bytes());
    out.extend(b"\x08\0\x20\0data");
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    std::fs::write(path, out).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn whatever_changed_since_the_last_sync_arrives_over_a_slow_line() {
    use rbl_export::CompatibilityFormat::Wav;
    for (format, asked) in [(None, Value::Null), (Some(Wav), serde_json::json!("wav"))] {
        let slow = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let line = Arc::clone(&slow);
        let world = World::new(move |_, request| (line.load(Ordering::SeqCst) && request.method() == axum::http::Method::GET && wanted(request).is_some()).then(|| SLOW.into_response())).await;
        let share = |file: String| world.dir.path().join("share/PIONEER").join(file);
        let (twin, more) = (tempfile::tempdir().unwrap(), serde_json::json!({ "compatibilityFormat": asked }));
        wav32(&world.dir.path().join("music/Träck 0.wav"), 3);
        load(&world.state, &world.location);
        assert!(world.press(more.clone()).await.report.is_some());
        world.fill_there(twin.path(), format).await.unwrap();
        assert_eq!(contents(world.stick.path()), contents(twin.path()), "{format:?}: at first");

        // Another recording, a grid, coloured waveforms, a cover, and a cue.
        wav32(&world.dir.path().join("music/Träck 0.wav"), 77);
        let beats: Vec<_> = (0..4_u32).map(|n| rbl_anlz::Beat { beat_number: n as u16 + 1, tempo_x100: 14000, time_ms: n * 428 }).collect();
        let anlz = |i: usize, name: &str| share(format!("USBANLZ/{i:03}/0000{i:04}/ANLZ0000.{name}"));
        std::fs::write(anlz(1, "DAT"), rbl_anlz::AnlzBuilder::new().path("/x.wav").beat_grid(&beats).waveform_preview(b"PWAV", &[9; 1200]).finish()).unwrap();
        std::fs::write(anlz(2, "EXT"), rbl_anlz::AnlzBuilder::new().path("/x.wav").waveform_preview(b"PWV3", &[5; 600]).finish()).unwrap();
        for name in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] {
            std::fs::write(share(format!("Artwork/003/00000003/{name}")), format!("another cover {name}").repeat(500)).unwrap();
        }
        fixture::add_raw_cue(&world.location, 4, 777).unwrap();
        load(&world.state, &world.location);
        let old = contents(twin.path());
        let there = world.fill_there(twin.path(), format).await;
        let (new, _) = (contents(twin.path()), std::fs::remove_dir_all(world.cache()));
        assert!(new.iter().filter(|(path, hash)| old.get(*path) != Some(hash)).count() >= 7, "{format:?}: the changes show on a stick");
        slow.store(true, Ordering::SeqCst);
        let here = world.press(more).await;
        assert_eq!(said(&here.report.ok_or_else(|| AppError::internal(here.error.unwrap_or_default()))), said(&there), "{format:?}");
        assert_eq!(contents(world.stick.path()), new, "{format:?}: over a slow line");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stick_filled_from_this_macs_own_library_meanwhile_is_not_touched_by_the_hosts() {
    let world = World::new(|_, _| None).await;
    // Host and client are one Mac here, so its own songs have the very paths the other library's have.
    let own = tempfile::tempdir().unwrap();
    world.fill_there(own.path(), None).await.unwrap();
    // Another stick is still being filled from the host.
    let _busy = fetch::hold(vec![("/elsewhere".into(), "1".into())], &std::sync::atomic::AtomicBool::new(false)).unwrap().unwrap();
    world.sync().await.unwrap();
    // A new recording under an old grid. Its cues and grid may not fit any more, which has to be said.
    wav(&world.dir.path().join("music/Träck 0.wav"), 77);
    load(&world.state, &world.location);
    let there = world.fill_there(own.path(), None).await;
    assert_eq!(said(&there), "skipped [], failed 0, warned [(\"Träck 0\", \"analysis-stale\")], verified true");
    let here = world.sync().await;
    assert_eq!(said(&here), said(&there));
    assert_eq!(held(world.stick.path()), held(own.path()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stick_whose_record_cannot_be_read_is_not_taken_for_an_empty_one() {
    use std::os::unix::fs::PermissionsExt as _;
    let (record, bad) = (Arc::new(parking_lot::Mutex::new(PathBuf::new())), Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let (path, once) = (Arc::clone(&record), Arc::clone(&bad));
    let world = World::new(move |_, request| {
        // It was one bad read. By the time the exporter reads it, the stick is fine again.
        if request.uri().path() == "/usb/selection" && once.swap(false, Ordering::SeqCst) {
            std::fs::set_permissions(&*path.lock(), std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        None
    }).await;
    let export = |track: usize| {
        let args = serde_json::json!({ "tracks": [fixture::track_id(track)], "destination": world.stick.path() });
        let (app, host, args) = (world.client.handle().clone(), world.host.clone(), serde_json::from_value::<ExportArgs>(args).unwrap());
        tokio::task::spawn_blocking(move || export_one(&app, &host, args))
    };
    export(1).await.unwrap().unwrap();
    *record.lock() = rbl_export::Manifest::path(world.stick.path());
    std::fs::set_permissions(&*record.lock(), std::fs::Permissions::from_mode(0o000)).unwrap();
    bad.store(true, Ordering::SeqCst);
    let second = export(2).await.unwrap();
    std::fs::set_permissions(&*record.lock(), std::fs::Permissions::from_mode(0o644)).unwrap();
    let there: HashSet<String> = contents(world.stick.path()).into_values().collect();
    let first = blake3::hash(&std::fs::read(world.dir.path().join("music/Träck 1.wav")).unwrap()).to_string();
    assert!(there.contains(&first), "the song that was on the stick is gone, and it said {}", said(&second));
    assert!(second.is_err(), "{second:?}");
    export(2).await.unwrap().unwrap();
    assert_eq!(contents(world.stick.path()).keys().filter(|path| path.ends_with(".wav")).count(), 2);
}

/// The same at the library's own Mac, for Export Track and for the Sync Manager's Sync.
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_read_of_the_record_costs_the_librarys_own_mac_no_song() {
    use std::os::unix::fs::PermissionsExt as _;
    let world = World::new(|_, _| None).await;
    let song = |track: usize| blake3::hash(&std::fs::read(world.dir.path().join(format!("music/Träck {track}.wav"))).unwrap()).to_string();
    let songs = [song(1), song(2)];
    let (app, state, stick) = (world.app.handle().clone(), Arc::clone(&world.state), world.stick.path().to_path_buf());
    tokio::task::spawn_blocking(move || {
        let (library, share) = (state.library().unwrap(), state.share_root());
        let volume = rbl_core::durable::VolumeIdentity::capture(&stick).unwrap();
        // A song by Export Track, or a sync of no playlist, which keeps the songs that came so.
        let choose = |track: Option<usize>| -> AppResult<ExportSelection> {
            match track {
                Some(track) => crate::commands::track_export_selection(&state, &library, &share, &stick, &volume, &[fixture::track_id(track)]),
                None => ExportSelection::from_playlists(&state, &library, &share, &[], false)?
                    .for_stick_inspected(&state, &library, &share, &stick, false, Some(&volume)).map(std::borrow::Cow::into_owned),
            }
        };
        let fill = |chosen: &ExportSelection| {
            let reservation = reserve_export(&app, &stick, None).unwrap();
            write_export_registered(&app, &stick, chosen, None, None, &reservation)
        };
        let holds = |song: &String| contents(&stick).values().any(|file| file == song);
        fill(&choose(Some(1)).unwrap()).unwrap();
        assert!(holds(&songs[0]));
        let record = rbl_export::Manifest::path(&stick);
        let mut wrong = Vec::new();
        for track in [None, Some(2)] {
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
            let chosen = choose(track);
            // It was one bad read, and the exporter finds the stick fine again.
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o644)).unwrap();
            let said = match &chosen {
                Ok(chosen) => format!("synced: {}", said(&fill(chosen))),
                Err(e) => e.message.clone(),
            };
            if !holds(&songs[0]) { wrong.push(format!("Export Track {track:?}: song 1 is gone. {said}")); }
            if !said.starts_with("The USB's record of its last sync could not be read") { wrong.push(format!("Export Track {track:?}: {said}")); }
            fill(&choose(Some(1)).unwrap()).unwrap();
        }
        fill(&choose(Some(2)).unwrap()).unwrap();
        assert!(songs.iter().all(holds), "both songs once it reads");
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }).await.unwrap();
}

/// Something else has the record's name for good. No button of the Sync Manager gets past that, here or at the
/// library's own Mac, so what they say has to name the one that does: a format, after which the stick is empty.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_that_never_reads_is_told_with_the_way_out() {
    let world = World::new(|_, _| None).await;
    assert_eq!(world.press(serde_json::json!({})).await.error, None);
    let record = rbl_export::Manifest::path(world.stick.path());
    std::fs::remove_file(&record).unwrap();
    std::fs::create_dir(&record).unwrap();
    let before = contents(world.stick.path());
    let mut told = Vec::new();
    for more in [serde_json::json!({}), serde_json::json!({}), serde_json::json!({ "verifyAll": true }), serde_json::json!({ "deleteUnlistedMusic": true }), serde_json::json!({ "xdjR1Support": true })] {
        let said = world.press(more.clone()).await;
        told.push((format!("another Mac, {more}"), said.error));
    }
    for delete in [false, true] {
        told.push((format!("the library's own Mac, delete {delete}"), world.press_there(delete).await.err().map(|e| e.full_message())));
    }
    for (way, said) in &told { println!("{way}: {said:?}"); }
    assert_eq!(contents(world.stick.path()), before, "none of them changed the stick");
    for (way, said) in &told {
        assert!(said.as_ref().is_some_and(|said| said.contains("could not be read, so RBXport stopped there") && said.contains("format the USB, which erases everything on it")), "{way}: {said:?}");
    }
    // What a format leaves.
    for entry in std::fs::read_dir(world.stick.path()).unwrap().flatten() {
        if entry.path().is_dir() { std::fs::remove_dir_all(entry.path()).unwrap() } else { std::fs::remove_file(entry.path()).unwrap() }
    }
    let outcome = world.sync().await;
    world.as_the_host_would(&outcome, "after a format").await;
}

/// Runs in the process of the test below, where each read of the record fails while the file `FAIL_ARM` is there.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_drive_in_a_process_of_its_own() {
    let Some(arm) = std::env::var_os("FAIL_ARM") else { return };
    let world = World::new(|_, _| None).await;
    assert_eq!(world.press(serde_json::json!({})).await.error, None);
    std::fs::write(&arm, b"").unwrap();
    let told = [world.press_there(false).await.unwrap_err().full_message(), world.press(serde_json::json!({})).await.error.unwrap()];
    std::fs::remove_file(&arm).unwrap();
    std::fs::write(std::env::var_os("SAID").unwrap(), told.join("\n")).unwrap();
}

/// A bad block under the record. The app says of such a drive that it needs a check before the next sync, so what
/// comes after that must not say to sync again first.
#[cfg(target_os = "macos")]
#[test]
fn what_a_person_reads_of_a_record_on_a_failing_drive_fits_together() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (source, shim, said) = (root.join("failing_calls.c"), root.join("failing_calls.dylib"), root.join("said"));
    std::fs::write(&source, include_str!("../../../crates/rbl-export/tests/fork_common/failing_calls.c")).unwrap();
    assert!(std::process::Command::new("cc").args(["-dynamiclib", "-w", "-o"]).args([&shim, &source]).status().unwrap().success());
    let run = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", "fork::usb::faults::a_failing_drive_in_a_process_of_its_own"])
        .env("DYLD_INSERT_LIBRARIES", &shim).env("TMPDIR", &root).env("FAIL_ROOT", &root).env("FAIL_ARM", root.join("arm"))
        .env("FAIL_NAME", "/PIONEER/rbxport/manifest.json").env("FAIL_WITH", "5").env("SAID", &said).output().unwrap();
    let told = std::fs::read_to_string(&said).unwrap_or_else(|_| panic!("{}{}", String::from_utf8_lossy(&run.stdout), String::from_utf8_lossy(&run.stderr)));
    println!("{told}");
    let (here, client) = told.split_once('\n').unwrap();
    assert_eq!(here, "An error occurred while exporting: the USB drive could not read or write its data. \
        The drive may be failing, or it lost power for a moment. Copy anything you need off it and check it with \
        Disk Utility First Aid (Mac) or Error checking (Windows) before syncing to it again. \
        (The USB's record of its last sync could not be read, so RBXport stopped there. If this comes back after a disk check, \
        format the USB, which erases everything on it, and sync again. (Input/output error (os error 5)))");
    assert!(client.starts_with("A file on the USB could not be read, so RBXport stopped there. Sync again. If this comes back, format the USB") && client.contains("(os error 5)"), "{client}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pulled_stick_is_said_in_plain_words_at_any_moment() {
    for at in [0, 1, 3, 9] {
        let (stick, seen) = (Arc::new(parking_lot::Mutex::new(PathBuf::new())), AtomicUsize::new(0));
        let mounted = Arc::clone(&stick);
        let world = World::new(move |_, _| {
            if seen.fetch_add(1, Ordering::SeqCst) == at {
                let stick = mounted.lock();
                std::fs::rename(&*stick, stick.with_extension("pulled")).unwrap();
            }
            None
        }).await;
        *stick.lock() = world.stick.path().to_path_buf();
        let outcome = world.sync().await;
        let _ = std::fs::rename(world.stick.path().with_extension("pulled"), world.stick.path());
        let said = outcome.unwrap_err().message;
        assert!(said.starts_with("The USB was disconnected during the sync."), "pulled at request {at}: {said}");
    }
}

/// Pulled in the check after the switch, which asks again for a file that it lost track of.
#[tokio::test(flavor = "multi_thread")]
async fn a_stick_pulled_in_the_check_after_the_switch_is_said_to_be_pulled() {
    let world = World::new(|_, _| None).await;
    let (stick, away) = (world.stick.path().to_path_buf(), world.stick.path().with_extension("pulled"));
    let (here, there) = (stick.clone(), away.clone());
    tauri::Listener::listen_any(&world.app, "export:progress", move |event| if event.payload().contains("finalizing") { let _ = std::fs::rename(&here, &there); });
    let said = world.press_there(false).await;
    assert!(away.exists(), "it got to the check");
    std::fs::rename(&away, &stick).unwrap();
    let said = said.unwrap_err().full_message();
    println!("{said}");
    assert!(said.starts_with("The USB was disconnected during the sync.") && !said.contains("lost track"), "{said}");
}

/// The stick goes as each stage begins. The sync says so in plain words, or
/// it was done, and then the stick has everything. The next sync finishes.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_that_says_done_of_a_pulled_stick_is_right() {
    use tauri::Listener as _;
    let (mut done, mut made) = (Vec::new(), Vec::new());
    for stage in ["preparing", "planning", "copying", "database", "publishing", "finalizing", "done"] {
        let world = World::new(|_, _| None).await;
        let (at, away) = (world.stick.path().to_path_buf(), world.stick.path().with_extension("pulled"));
        let (from, to, pulled) = (at.clone(), away.clone(), Arc::new(AtomicUsize::new(0)));
        let count = Arc::clone(&pulled);
        world.client.listen_any("export:progress", move |event| {
            let now: Value = serde_json::from_str(event.payload()).unwrap();
            if now["state"] == stage && count.fetch_add(1, Ordering::SeqCst) == 0 { std::fs::rename(&from, &to).unwrap(); }
        });
        let outcome = world.sync().await;
        assert!(pulled.load(Ordering::SeqCst) > 0, "it never got to {stage}: {outcome:?}");
        // In a folder of its own, as here, it may make one. In `/Volumes` macOS lets no one but itself.
        if at.exists() {
            made.push(stage);
            std::fs::remove_dir_all(&at).unwrap();
        }
        std::fs::rename(&away, &at).unwrap();
        match &outcome {
            Ok(_) => {
                done.push(stage);
                assert!(!rbl_export::recovery_pending(&at), "pulled at {stage}, it said done and left a repair");
                world.as_the_host_would(&outcome, &format!("pulled at {stage}")).await;
            }
            Err(error) => assert!(error.message.starts_with("The USB was disconnected during the sync."), "pulled at {stage}: {error:?}"),
        }
        let next = world.sync().await;
        world.as_the_host_would(&next, &format!("the sync after the pull at {stage}")).await;
    }
    println!("said done of a stick pulled at {done:?}, made a folder where it had been at {made:?}");
    assert_eq!(done, ["done"]);
}

/// A stick that loses track of a file for a moment, before or after anything was written, ends up as the host would
/// have made it. One that stays so is said as it was, and every other error is said at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_starts_again_when_the_stick_lost_track_of_a_file() {
    const LOST: &str = "Stale NFS file handle (os error 70)";
    for (case, words, times, written_first, cancels, tries) in [
        ("lost before it wrote", LOST, 1, false, false, 2),
        ("lost after it wrote", LOST, 2, true, false, 3),
        ("it stays lost", LOST, 9, false, false, 3),
        ("Cancel was pressed", LOST, 9, false, true, 1),
        ("another error", "Permission denied (os error 13)", 9, false, false, 1),
    ] {
        let world = World::new(|_, _| None).await;
        let (app, host, at) = (world.client.handle().clone(), world.host.clone(), world.stick.path().to_path_buf());
        let (outcome, tried) = tokio::task::spawn_blocking(move || {
            let reservation = reserve_export(&app, &at, None).unwrap();
            let op = Op::Sync { playlists: vec![fixture::playlist_id(0)], automatic: false };
            let tried = std::sync::atomic::AtomicUsize::new(0);
            let outcome = write_from_host(&app, &host, &at, &op, false, &reservation, None, false, |selection| {
                let write = || write_export_registered(&app, &at, selection, None, None, &reservation);
                if tried.fetch_add(1, Ordering::SeqCst) >= times { return write(); }
                if written_first { write()?; }
                if cancels { reservation.cancel.store(true, Ordering::Relaxed); }
                Err(AppError::internal(words))
            });
            (outcome, tried.into_inner())
        }).await.unwrap();
        assert_eq!(tried, tries, "{case}: {outcome:?}");
        if times < tries {
            assert!(outcome.is_ok(), "{case}: {outcome:?}");
            let (_, twin) = world.twin().await;
            let differ = differ(world.stick.path(), twin.path());
            assert!(differ.is_empty(), "{case}: not the host's: {differ:?}");
        } else {
            assert!(outcome.unwrap_err().full_message().contains(words), "{case}");
        }
    }
}

/// While macOS lets go of a pulled stick, its writes fail first. Its folder can stay for a moment, and is then an empty
/// one on this Mac's own disk. A drive that fails and stays is another matter, and keeps the words for that.
#[tokio::test(flavor = "multi_thread")]
async fn a_stick_that_is_just_going_is_said_in_plain_words() {
    let mut said = Vec::new();
    for (case, words, goes_after, folder_stays) in [
        ("its writes fail first", "Device not configured (os error 6)", Some(500), false),
        ("its folder stays", "The destination volume changed during publication", Some(0), true),
        ("it stays and fails", "Input/output error (os error 5)", None, true),
    ] {
        let world = World::new(|_, _| None).await;
        let (app, host, at) = (world.client.handle().clone(), world.host.clone(), world.stick.path().to_path_buf());
        let error = tokio::task::spawn_blocking(move || {
            let reservation = reserve_export(&app, &at, None).unwrap();
            let op = Op::Sync { playlists: vec![fixture::playlist_id(0)], automatic: false };
            let away = at.with_extension("pulled");
            let error = write_from_host(&app, &host, &at, &op, false, &reservation, None, false, |_| {
                if let Some(wait) = goes_after {
                    let (at, away) = (at.clone(), away.clone());
                    let going = std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(wait));
                        std::fs::rename(&at, away).unwrap();
                        if folder_stays { std::fs::create_dir(&at).unwrap(); }
                    });
                    if wait == 0 { going.join().unwrap(); }
                }
                Err(AppError::internal(words))
            }).unwrap_err();
            if goes_after.is_some() {
                while !away.exists() { std::thread::sleep(Duration::from_millis(20)); }
                if folder_stays { std::fs::remove_dir(&at).unwrap(); }
                std::fs::rename(&away, &at).unwrap();
            }
            error
        }).await.unwrap();
        said.push((case, error.message.starts_with("The USB was disconnected during the sync."), error.full_message().contains(words)));
    }
    assert_eq!(said, [("its writes fail first", true, true), ("its folder stays", true, true), ("it stays and fails", false, true)]);
}

/// A stick that is really taken away, at moments all through a sync. A folder
/// stays where it was, as it does for a moment after a pull. The sync says so in
/// plain words, and the next one makes the stick whole, or it was done, and then
/// the stick has everything. The first case is a stick taken out after the sync.
#[tokio::test(flavor = "multi_thread")]
async fn a_stick_really_pulled_is_said_in_plain_words_or_has_it_all() {
    use tauri::Listener as _;
    let (mut wrong, mut cut) = (Vec::new(), 0);
    for (stage, wait) in [("no stage", 0), ("copying", 0), ("database", 0), ("database", 30), ("database", 120), ("publishing", 0), ("finalizing", 0), ("finalizing", 100)] {
        let case = format!("pulled {wait} ms into {stage}");
        let world = World::new(|_, _| None).await;
        let stick = Stick::new("ExFAT");
        let (at, begun, gone) = (stick.mount.clone(), AtomicUsize::new(0), std::sync::mpsc::channel());
        let sent = parking_lot::Mutex::new(gone.0);
        world.client.listen_any("export:progress", move |event| {
            let now: Value = serde_json::from_str(event.payload()).unwrap();
            if now["state"] != stage || begun.fetch_add(1, Ordering::SeqCst) > 0 { return; }
            let (at, sent) = (at.clone(), sent.lock().clone());
            let going = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(wait));
                sent.send(pull(&at)).unwrap();
            });
            // A pull takes as long as this whole sync. At 0 ms the sync waits here until the stick is gone.
            if wait == 0 { going.join().unwrap(); }
        });
        let outcome = world.sync_to(&stick.mount).await;
        println!("{case}: {:?}", outcome.as_ref().map(|_| "done"));
        let pulled = if stage == "no stage" { pull(&stick.mount) } else { gone.1.recv_timeout(Duration::from_secs(30)).unwrap() };
        assert!(pulled, "{case}: it was not pulled");
        stick.plug_in_again();
        if let Err(error) = outcome {
            cut += 1;
            if !error.message.starts_with("The USB was disconnected during the sync.") { wrong.push(format!("{case}: it said {error:?}")); }
            if let Err(error) = world.sync_to(&stick.mount).await { wrong.push(format!("{case}: the next sync said {error:?}")); }
        }
        let (_, twin) = world.twin().await;
        let (pending, differ) = (rbl_export::recovery_pending(&stick.mount), differ(&stick.mount, twin.path()));
        if pending || !differ.is_empty() { wrong.push(format!("{case}: the stick is not whole, a repair is waiting: {pending}, not the host's: {differ:?}")); }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
    assert!(cut >= 2, "only {cut} of the pulls came in the middle of a sync");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_changed_cue_on_a_full_stick_costs_a_new_mac_little() {
    let there = Arc::new(AtomicUsize::new(0));
    let sent = Arc::clone(&there);
    let world = World::new(move |_, request| {
        if request.uri().path() == "/usb/selection" {
            sent.store(request.headers()["content-length"].to_str().unwrap().parse().unwrap(), Ordering::SeqCst);
        }
        None
    }).await;
    world.sync().await.unwrap();
    fixture::add_raw_cue(&world.location, 1, 777).unwrap();
    load(&world.state, &world.location);
    let request = SelectionRequest { op: Op::Sync { playlists: vec![fixture::playlist_id(0)], automatic: false }, delete_unlisted_music: false, stick: snapshot(world.stick.path(), true).unwrap(), probe: false, library_context: None };
    let back = reqwest::Client::new().post(format!("{}/usb/selection", world.host.base)).bearer_auth("t").header("x-rbxport-compat", "1").header("accept-encoding", "gzip")
        .body(serde_json::to_vec(&request).unwrap()).send().await.unwrap().bytes().await.unwrap().len();
    let outcome = world.sync().await;
    world.as_the_host_would(&outcome, "a cue").await;
    // The judge's stick holds 500 songs, and all that is sent may come to 5 MB.
    let (there, back) = (there.load(Ordering::SeqCst) / N, back / N);
    println!("{there} bytes there and {back} back for each song");
    assert!((there + back) * 500 < 3_000_000, "{there} bytes there and {back} back for each song");
}

/// Another way to `target`, and all bytes that went over it, both ways, headers and all.
async fn counted(target: &str) -> (String, Arc<[std::sync::atomic::AtomicU64; 2]>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (target, bytes) = (target.trim_start_matches("http://").to_owned(), Arc::new([const { std::sync::atomic::AtomicU64::new(0) }; 2]));
    let count = Arc::clone(&bytes);
    tokio::spawn(async move {
        loop {
            let (near, _) = listener.accept().await.unwrap();
            let far = tokio::net::TcpStream::connect(&target).await.unwrap();
            let ((near_in, near_out), (far_in, far_out)) = (near.into_split(), far.into_split());
            for (way, (mut from, mut to)) in [(near_in, far_out), (far_in, near_out)].into_iter().enumerate() {
                let count = Arc::clone(&count);
                tokio::spawn(async move {
                    let mut some = vec![0; 65536];
                    while let Ok(n @ 1..) = from.read(&mut some).await {
                        count[way].fetch_add(n as u64, Ordering::SeqCst);
                        if to.write_all(&some[..n]).await.is_err() { break }
                    }
                });
            }
        }
    });
    (base, bytes)
}

/// C16 at the socket: `cargo test -p rbxport --lib -- --ignored --nocapture what_one_cue_costs`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement"]
async fn what_one_cue_costs_on_the_wire() {
    let mut totals = Vec::new();
    // Each song has the grid, waveforms and cues of a six-minute one, and a cover.
    let noise = |length: usize, song: usize| (0..length).map(|n| (n.wrapping_mul(2_654_435_761).wrapping_add(song * 977) >> 13) as u8).collect::<Vec<_>>();
    for n in [20_usize, 60] {
        let dir = tempfile::tempdir().unwrap();
        let made = library_of(dir.path(), n, 17_640);
        let beats: Vec<_> = (0..750_u32).map(|n| rbl_anlz::Beat { beat_number: (n % 4) as u16 + 1, tempo_x100: 12_500, time_ms: n * 480 }).collect();
        for i in 0..n {
            let analysis = made.0.share_root.join(format!("PIONEER/USBANLZ/{i:03}/0000{i:04}/ANLZ0000.DAT"));
            std::fs::write(&analysis, rbl_anlz::AnlzBuilder::new().path("/x.wav").beat_grid(&beats).waveform_preview(b"PWAV", &noise(400, i)).waveform_preview(b"PWV2", &noise(100, i)).finish()).unwrap();
            std::fs::write(analysis.with_extension("EXT"), rbl_anlz::AnlzBuilder::new().path("/x.wav").waveform_scroll(b"PWV3", 1, &noise(54_000, i)).waveform_scroll(b"PWV5", 2, &noise(108_000, i)).waveform_scroll(b"PWV4", 6, &noise(7_200, i)).finish()).unwrap();
            std::fs::write(analysis.with_extension("2EX"), rbl_anlz::AnlzBuilder::new().path("/x.wav").waveform_scroll(b"PWV7", 3, &noise(162_000, i)).waveform_scroll(b"PWV6", 3, &noise(3_600, i)).finish()).unwrap();
        }
        let mut world = World::serving(dir, made, |_, _| None).await;
        load(&world.state, &world.location);
        world.state.write(|library| {
            for i in 0..n {
                for (at, kind) in [1, 2, 3, 5, 6, 7, 8, 9, 0, 0, 0, 0].into_iter().enumerate() { library.add_cue(&fixture::track_id(i), kind, 1_000 + 29_000 * at as u32)?; }
            }
            Ok(())
        }).unwrap();
        world.host.waits.patience = Duration::from_secs(600);
        world.sync().await.unwrap();
        fixture::add_raw_cue(&world.location, 1, 7777).unwrap();
        load(&world.state, &world.location);
        // A Mac that never saw the library.
        std::fs::remove_dir_all(world.cache()).unwrap();
        let (base, bytes) = counted(&world.host.base).await;
        world.host.base = base;
        let outcome = world.sync().await;
        assert!(said(&outcome).starts_with("skipped [], failed 0") && outcome.as_ref().unwrap().bytes_copied == 0, "{outcome:?}");
        let [there, back] = [0, 1].map(|way| bytes[way].load(Ordering::SeqCst));
        println!("{n} songs: {there} bytes there, {back} back, {} in all", there + back);
        totals.push((n as u64, there + back));
    }
    let each = (totals[1].1 - totals[0].1) / (totals[1].0 - totals[0].0);
    let whole = totals[1].1 + (500 - totals[1].0) * each;
    println!("{each} bytes for each song more, so {whole} for 500");
    assert!(whole < 5_000_000);
}

/// Gives this process the 256 files that launchd gives an app.
#[allow(unsafe_code)]
fn as_launchd_does() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: both calls get a live struct of their own.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit), 0);
        limit.rlim_cur = 256;
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit), 0);
    }
}

fn open_files() -> usize {
    std::fs::read_dir("/dev/fd").unwrap().count()
}

/// The most files open at once while `work` runs, looked at every millisecond.
async fn peak<T>(work: impl Future<Output = T>) -> (usize, T) {
    let over = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watching = std::thread::spawn({ let over = Arc::clone(&over); move || {
        let mut most = 0;
        while !over.load(Ordering::Relaxed) {
            most = most.max(open_files());
            std::thread::sleep(Duration::from_millis(1));
        }
        most
    } });
    let done = work.await;
    over.store(true, Ordering::Relaxed);
    (watching.join().unwrap(), done)
}

/// Counts in a process of its own, for every test here shares one. Host and client are both in it.
#[test]
fn syncs_leave_no_file_open() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "fork::usb::faults::counting_open_files", "--ignored", "--nocapture"]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    println!("{said}");
    assert!(out.status.success() && said.contains("1 passed"), "{said}\n{}", String::from_utf8_lossy(&out.stderr));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by syncs_leave_no_file_open"]
async fn counting_open_files() {
    as_launchd_does();
    println!("{} open at first", open_files());
    let world = World::new(|_, _| None).await;
    let song = |i: usize| world.dir.path().join(format!("music/Träck {i}.wav"));
    let mut after = Vec::new();
    for round in 0..8_usize {
        wav(&song(round % N), 60 + round as u8);
        load(&world.state, &world.location);
        if round % 4 == 3 { let _ = std::fs::remove_dir_all(world.cache()); }
        let (most, outcome) = peak(world.sync()).await;
        outcome.unwrap();
        // The cache is tidied behind the sync.
        tokio::time::sleep(Duration::from_millis(200)).await;
        after.push((most, open_files()));
    }
    println!("most during, and after, each of {} syncs: {after:?}", after.len());

    // Two sticks at once, everything fetched anew, and a page that scrolls covers.
    let _ = std::fs::remove_dir_all(world.cache());
    let sticks = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let args: SyncArgs = serde_json::from_value(serde_json::json!({ "playlists": [fixture::playlist_id(0)], "destinations": sticks.each_ref().map(|s| s.path()) })).unwrap();
    let (app, host, base) = (world.client.handle().clone(), world.host.clone(), world.host.base.clone());
    let page = async move {
        let client = reqwest::Client::new();
        for _ in 0..20 {
            let covers = (0..32).map(|n| client.get(format!("{base}/artwork/{}", fixture::track_id(n % N))).header("authorization", "Bearer t").send());
            for cover in futures_util::future::join_all(covers).await { cover.unwrap().bytes().await.unwrap(); }
        }
    };
    let (most, (reports, ())) = peak(async { tokio::join!(async { tokio::task::spawn_blocking(move || sync_devices(&app, &host, &args)).await.unwrap().unwrap() }, page) }).await;
    assert!(reports.iter().all(|report| report.report.is_some()), "{reports:?}");
    println!("two sticks and a page of covers: {most} at most");
    assert!(after[7].1 <= after[1].1 + 2, "they grow: {after:?}");
    assert!(most < 150, "{most} of the 256 an app gets, and the app itself needs some");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_damaged_on_this_macs_disk_never_reaches_a_stick() {
    let mut world = World::new(|_, _| None).await;
    world.sync().await.unwrap();
    // This Mac loses power. Two of its copies come back with a block of nothing in them.
    let copy = |world: &World, path: &str| world.cache().join(world.dir.path().join(path).strip_prefix("/").unwrap());
    fetch::tests::restarted();
    fetch::tests::spoil(&copy(&world, "music/Träck 1.wav"), 100_000);
    fetch::tests::spoil(&copy(&world, "share/PIONEER/Artwork/002/00000002/artwork_m.jpg"), 0);
    world.stick = tempfile::tempdir().unwrap();
    let outcome = world.sync().await;
    world.as_the_host_would(&outcome, "from copies of which two were damaged").await;
}

/// All copies this client holds of the host's files.
fn copies(world: &World) -> Vec<PathBuf> {
    walkdir(&world.cache()).into_iter().filter(|path| !path.file_name().unwrap().to_string_lossy().starts_with('.')).collect()
}

fn walkdir(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).unwrap().flatten().flat_map(|entry| if entry.path().is_dir() { walkdir(&entry.path()) } else { vec![entry.path()] }).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn one_changed_cue_does_not_read_every_copy_through() {
    let world = World::new(|_, _| None).await;
    world.sync().await.unwrap();
    fixture::add_raw_cue(&world.location, 1, 777).unwrap();
    load(&world.state, &world.location);
    fetch::tests::restarted();
    let outcome = world.sync().await;
    let looked = fetch::tests::looked_at(&world.cache());
    println!("{} copies here, looked at: {looked:?}", copies(&world).len());
    assert!(!looked.is_empty() && looked.iter().all(|path| path.parent().unwrap().ends_with("USBANLZ/001/00000001")), "only that song's analysis is read: {looked:?}");
    world.as_the_host_would(&outcome, "a cue").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_from_the_released_app_are_proven_by_the_host_and_not_fetched_again() {
    for older_host in [false, true] {
        let fetched: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&fetched);
        let mut world = World::new(move |_, request| {
            let name = wanted(request)?.file_name()?.to_string_lossy().into_owned();
            if request.method() == axum::http::Method::GET { log.lock().unwrap().push(name); }
            // One that knows nothing of hashes answers as if none had been asked for.
            (older_host && query_value(request.uri(), "hash").is_some()).then(|| StatusCode::OK.into_response())
        }).await;
        world.sync().await.unwrap();
        for copy in copies(&world) { fetch::tests::unmark(&copy); }
        fetch::tests::spoil(&world.cache().join(world.dir.path().join("music/Träck 1.wav").strip_prefix("/").unwrap()), 100_000);
        fetch::tests::restarted();
        fetched.lock().unwrap().clear();

        // One cue more, for a stick that has the songs. Nothing here is touched for that.
        fixture::add_raw_cue(&world.location, 1, 777).unwrap();
        load(&world.state, &world.location);
        world.sync().await.unwrap();
        assert!(!fetched.lock().unwrap().iter().any(|name| name.ends_with(".wav")), "{fetched:?}");

        // Then a new stick, which needs them all.
        world.stick = tempfile::tempdir().unwrap();
        let outcome = world.sync().await;
        let again: Vec<_> = fetched.lock().unwrap().iter().filter(|name| name.ends_with(".wav")).cloned().collect();
        if older_host { assert_eq!(again.len(), N, "{again:?}") } else { assert_eq!(again, ["Träck 1.wav"], "only the damaged one") }
        world.as_the_host_would(&outcome, "from the released app's copies").await;
    }
}

/// Songs of the released app, whose host then takes its time to prove them.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_cancelled_while_old_copies_are_checked_loses_none_of_them() {
    let (stalled, fetched) = (Arc::new(AtomicUsize::new(usize::MAX)), Arc::<std::sync::Mutex<Vec<String>>>::default());
    let (stall, log) = (Arc::clone(&stalled), Arc::clone(&fetched));
    let mut world = World::new(move |_, request| {
        let name = wanted(request)?.file_name()?.to_string_lossy().into_owned();
        if !name.ends_with(".wav") { return None }
        if request.method() == axum::http::Method::GET { log.lock().unwrap().push(name); return None }
        (query_value(request.uri(), "hash").is_some() && stall.load(Ordering::SeqCst) != usize::MAX).then(|| {
            stall.fetch_add(1, Ordering::SeqCst);
            ASLEEP.into_response()
        })
    }).await;
    world.sync().await.unwrap();
    for copy in copies(&world) { fetch::tests::unmark(&copy); }
    fetch::tests::restarted();
    (world.stick = tempfile::tempdir().unwrap(), stalled.store(0, Ordering::SeqCst));
    let (path, asked) = (world.stick.path().to_str().unwrap().to_owned(), Arc::clone(&stalled));
    std::thread::spawn(move || {
        while asked.load(Ordering::SeqCst) == 0 { std::thread::sleep(Duration::from_millis(5)) }
        std::thread::sleep(Duration::from_millis(300));
        crate::commands::cancel_export(&path);
    });
    let outcome = world.sync().await;
    assert!(matches!(&outcome, Err(e) if matches!(e.kind, ErrorKind::Cancelled)), "{outcome:?}");
    println!("cancelled with {} songs being checked", stalled.load(Ordering::SeqCst));
    stalled.store(usize::MAX, Ordering::SeqCst);
    fetched.lock().unwrap().clear();
    let outcome = world.sync().await;
    assert!(fetched.lock().unwrap().is_empty(), "fetched again: {fetched:?}");
    world.as_the_host_would(&outcome, "after a cancel").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_song_is_read_no_further_once_nobody_waits_for_its_hash() {
    let world = World::new(|_, _| None).await;
    world.sync().await.unwrap();
    let song = std::fs::canonicalize(world.dir.path().join("music/Träck 1.wav")).unwrap();
    // Takes half a minute to read, as a long song on a slow drive does.
    std::fs::OpenOptions::new().write(true).open(&song).unwrap().set_len(60_000_000_000).unwrap();
    let open = || !std::process::Command::new("/usr/sbin/lsof").arg("-t").arg(&song).output().unwrap().stdout.is_empty();
    let path = world.dir.path().join("music/Träck 1.wav");
    let asked = reqwest::Client::new().head(format!("{}/usb/file", world.host.base)).query(&[("path", path.to_str().unwrap()), ("hash", "1")]).bearer_auth("t").header("x-rbxport-compat", "1")
        .timeout(Duration::from_secs(1)).send();
    let (asked, reading) = tokio::join!(asked, async { tokio::time::sleep(Duration::from_millis(500)).await; open() });
    assert!(reading && asked.unwrap_err().is_timeout());
    let since = Instant::now();
    while open() && since.elapsed() < Duration::from_secs(10) { tokio::time::sleep(Duration::from_millis(100)).await }
    println!("let go after {:?}", since.elapsed());
    assert!(!open(), "it reads on");
}

/// As the exporter's test of that name: the app is linked by itself, and must have `rbl_core::fork_close` too.
#[test]
#[cfg(target_os = "macos")]
fn a_folder_closes_without_a_panic_when_its_disk_is_gone() {
    let closes = |code| {
        let open = std::fs::read_dir(std::env::temp_dir()).unwrap();
        rbl_core::fork_close::failing(code, || std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(open))).is_ok())
    };
    assert_eq!([5, 6, 19].map(closes), [true; 3], "EIO, ENXIO, ENODEV");
    assert!(!closes(9), "EBADF stays a panic. If it is quiet, `std` does not close folders through ours at all");
}
