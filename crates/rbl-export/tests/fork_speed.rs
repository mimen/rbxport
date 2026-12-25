//! Rung 8 write-speed harness (C17 one-cue 500 songs, C18 first sync vs plain copy).
//! Ignored by default so `cargo test --workspace` skips it; run explicitly with
//! `--release --test fork_speed -- --ignored --nocapture` and `DYLD_INSERT_LIBRARIES=slowstick.dylib`.
#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr, clippy::print_stdout)]

use rbl_anlz::cues::ExportCue;
use rbl_export::{
    export_with_options, ExportOptions, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

fn hdiutil(args: &[&str]) -> bool {
    Command::new("hdiutil")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// `SPEED_FS=folder` syncs to a plain folder, to count file system calls rather than time them.
fn folder() -> bool {
    std::env::var("SPEED_FS").as_deref() == Ok("folder")
}

/// Whether a call counter watches the stick. It is then at `CALLS_ROOT`, on any `SPEED_FS`.
fn counted() -> Option<PathBuf> {
    std::env::var_os("CALLS_ROOT").map(PathBuf::from)
}

/// Where a run's stick goes.
fn stick_folder(temp: &Path) -> PathBuf {
    counted().unwrap_or_else(|| temp.join("stick"))
}

struct Mounted(PathBuf);
impl Mounted {
    fn new(image: &Path, at: PathBuf) -> Self {
        std::fs::create_dir_all(&at).unwrap();
        assert!(hdiutil(&[
            "attach",
            "-quiet",
            "-nobrowse",
            "-mountpoint",
            at.to_str().unwrap(),
            image.to_str().unwrap()
        ]));
        Self(at)
    }
}
impl Drop for Mounted {
    fn drop(&mut self) {
        hdiutil(&["detach", "-quiet", "-force", self.0.to_str().unwrap()]);
    }
}

/// `fseventsd` scans a stick for 30 to 45 s after it is attached, and every write waits for it.
/// Unset, a run times a stick plugged in a moment ago; with `SPEED_SETTLE=60`, the sync itself.
fn settle() {
    if let Some(seconds) = std::env::var("SPEED_SETTLE").ok().and_then(|v| v.parse().ok()) {
        std::thread::sleep(std::time::Duration::from_secs(seconds));
    }
}

/// `SPEED_LOOK=5` looks at every file of the stick, as a client does once it shows one
/// (`look.rs` in the app), and begins the sync so many seconds after that. Unset, Sync is pressed at once.
fn look(stick: &Path) {
    let Some(seconds) = std::env::var("SPEED_LOOK").ok().and_then(|v| v.parse().ok()) else { return };
    let files = rbl_export::incremental::output_paths(&rbl_export::Manifest::load(stick).unwrap().tracks);
    let start = Instant::now();
    let found = files.iter().filter(|path| std::fs::metadata(stick.join(path)).is_ok()).count();
    println!("LOOK files={found} ms={}", start.elapsed().as_millis());
    std::thread::sleep(std::time::Duration::from_secs(seconds));
}

/// `SPEED_EJECT=1` also times the eject that follows a sync.
fn eject(stick: &Path) {
    if std::env::var_os("SPEED_EJECT").is_none() { return; }
    let df = Command::new("df").arg(stick).output().unwrap();
    let disk = String::from_utf8_lossy(&df.stdout).lines().last().and_then(|line| line.split_whitespace().next()).unwrap().to_owned();
    let start = Instant::now();
    let done = Command::new("diskutil").args(["eject", &disk]).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap();
    println!("EJECT ok={} ms={}", done.success(), start.elapsed().as_millis());
}

fn arm(on: bool) {
    if let Ok(path) = std::env::var("SLOWSTICK_ARM") {
        if on {
            std::fs::write(&path, b"1").unwrap();
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn fs_format() -> String {
    match std::env::var("SPEED_FS").as_deref() {
        Ok("exfat" | "ExFAT") => "ExFAT".to_owned(),
        _ => "MS-DOS FAT32".to_owned(),
    }
}

fn make_tracks(source: &Path, count: usize, audio_bytes: usize, with_art: bool) -> Vec<SourceTrack> {
    let reuse = source.join("track_0000.mp3").is_file();
    if !reuse {
        std::fs::create_dir_all(source).unwrap();
    }
    let art_dir = source.join("art");
    if with_art && !reuse {
        std::fs::create_dir_all(&art_dir).unwrap();
    }
    let anlz_dat = rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish();
    let anlz_ext = rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish();
    // With 1, every song has an artist's and an album's folder to itself.
    let per_artist: usize = std::env::var("SPEED_PER_ARTIST").ok().and_then(|v| v.parse().ok()).unwrap_or(10);
    let mut tracks = Vec::with_capacity(count);
    let mut art_paths = Vec::new();
    if with_art {
        for a in 0..50 {
            let d = art_dir.join(format!("a{a:02}"));
            let p = d.join("artwork.jpg");
            if !reuse {
                std::fs::create_dir_all(&d).unwrap();
                let s = d.join("artwork_s.jpg");
                let m = d.join("artwork_m.jpg");
                let mut jpg = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10];
                jpg.extend(std::iter::repeat_n((a as u8).wrapping_add(1), 4096));
                std::fs::write(&p, &jpg).unwrap();
                std::fs::write(&s, &jpg).unwrap();
                std::fs::write(&m, &jpg).unwrap();
            }
            art_paths.push(p);
        }
    }
    let payload: Vec<u8> = if reuse {
        Vec::new()
    } else {
        (0..audio_bytes).map(|k| (k.wrapping_mul(31) & 0xff) as u8).collect()
    };
    for i in 0..count {
        let artist = format!("Artist {:02}", i / per_artist);
        let album = format!("Album {:02}", i / per_artist.min(5));
        let audio = source.join(format!("track_{i:04}.mp3"));
        let anlz_dir = source.join("anlz").join(format!("t{i:04}"));
        let dat = anlz_dir.join("ANLZ0000.DAT");
        if !reuse {
            let mut buf = payload.clone();
            if buf.len() >= 8 {
                buf[0..8].copy_from_slice(&(i as u64).to_le_bytes());
            }
            std::fs::write(&audio, &buf).unwrap();
            std::fs::create_dir_all(&anlz_dir).unwrap();
            std::fs::write(&dat, &anlz_dat).unwrap();
            std::fs::write(anlz_dir.join("ANLZ0000.EXT"), &anlz_ext).unwrap();
        }
        tracks.push(SourceTrack {
            id: i as u64 + 1,
            source_path: audio,
            analysis_source: Some(dat),
            artwork: if with_art { Some(art_paths[i % art_paths.len()].clone()) } else { None },
            title: format!("Track {i:04}"),
            artist,
            album,
            genre: "House".into(),
            bpm_x100: 12400,
            duration_sec: 300,
            cues: Some(vec![ExportCue {
                kind: 1,
                time_ms: 15_000,
                ..Default::default()
            }]),
            ..Default::default()
        });
    }
    tracks
}

fn run_sync(stick: &Path, tracks: &[SourceTrack]) -> (u128, BTreeMap<&'static str, u128>) {
    let list = SourcePlaylist {
        id: 10,
        name: "Set".into(),
        track_indices: (0..tracks.len()).collect(),
        ..Default::default()
    };
    let source = SyncSource {
        db_id: 123,
        tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }],
        automatic: false,
        cloud_db_id: 0,
    };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    let start = Instant::now();
    let mut stage_ms: BTreeMap<&'static str, u128> = BTreeMap::new();
    let mut last_stage: &'static str = "startup";
    let mut last_at = start;
    let report = export_with_options(stick, tracks, &[list], &[], &options, &mut |p| {
        if p.stage != last_stage {
            if counted().is_some() {
                // The call counter reads the stage from this name.
                let _ = std::fs::metadata(format!("/.stage/{}", p.stage));
            }
            let now = Instant::now();
            *stage_ms.entry(last_stage).or_default() += now.duration_since(last_at).as_millis();
            last_stage = p.stage;
            last_at = now;
        }
    })
    .unwrap();
    let now = Instant::now();
    *stage_ms.entry(last_stage).or_default() += now.duration_since(last_at).as_millis();
    assert!(report.verified);
    assert_eq!(report.tracks, tracks.len());
    (start.elapsed().as_millis(), stage_ms)
}

/// The `._` files macOS keeps on a FAT stick beside what an app writes. A plain folder has none.
fn companions(stick: &Path) -> usize {
    let found = Command::new("find").arg(stick).args(["-name", "._*"]).output().unwrap();
    String::from_utf8_lossy(&found.stdout).lines().count()
}

fn change_one_cue(tracks: &mut [SourceTrack]) {
    tracks[0].cues = Some(vec![
        ExportCue { kind: 1, time_ms: 15_000, ..Default::default() },
        ExportCue { kind: 2, time_ms: 42_000, comment: "drop".into(), ..Default::default() },
    ]);
}

/// The one-cue sync on a copy of the filled folder `SPEED_FIXTURE` keeps, made on the first run.
fn one_cue_in_a_folder(count: usize) {
    let temp = tempfile::tempdir().unwrap();
    let fixture = std::env::var_os("SPEED_FIXTURE").map_or_else(|| temp.path().join("fixture"), PathBuf::from);
    let (filled, stick) = (fixture.join("stick"), stick_folder(temp.path()));
    std::fs::create_dir_all(&fixture).unwrap();
    let mut tracks = make_tracks(&fixture.join("src"), count, 32 * 1024, true);
    arm(false);
    if !filled.is_dir() {
        let filling = fixture.join("filling");
        let _ = std::fs::remove_dir_all(&filling);
        run_sync(&filling, &tracks);
        std::fs::rename(&filling, &filled).unwrap();
    }
    assert!(Command::new("cp").arg("-Rpc").arg(&filled).arg(&stick).status().unwrap().success());
    change_one_cue(&mut tracks);
    arm(true);
    let (ms, _) = run_sync(&stick, &tracks);
    arm(false);
    println!("C17 format=folder tracks={count} total_ms={ms}");
}

#[test]
#[ignore = "Rung 8 benchmark; run explicitly with --ignored --nocapture"]
fn c17_one_cue_500_songs() {
    let count: usize = std::env::var("SPEED_TRACKS").ok().and_then(|v| v.parse().ok()).unwrap_or(500);
    if folder() {
        return one_cue_in_a_folder(count);
    }
    let format = fs_format();
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("stick.dmg");
    let (mut tracks, stick) = if let Ok(fixture) = std::env::var("SPEED_FIXTURE") {
        let fdir = PathBuf::from(fixture);
        let fimg = fdir.join("stick.dmg");
        let fsrc = fdir.join("src");
        std::fs::create_dir_all(&fdir).unwrap();
        let tracks = make_tracks(&fsrc, count, 32 * 1024, true);
        if !fimg.is_file() {
            assert!(hdiutil(&[
                "create", "-quiet", "-size", "250m", "-fs", &format, "-volname", "SPEED17", "-o",
                fimg.to_str().unwrap()
            ]));
            arm(false);
            let setup = Mounted::new(&fimg, dir.path().join("setup_mnt"));
            let (init_ms, stages) = run_sync(&setup.0, &tracks);
            eprintln!("C17_FIXTURE_BUILT format={format} tracks={count} init_ms={init_ms} stages={stages:?}");
            drop(setup);
        }
        assert!(Command::new("cp").args(["-c", fimg.to_str().unwrap(), image.to_str().unwrap()]).status().unwrap().success());
        let stick = Mounted::new(&image, stick_folder(dir.path()));
        (tracks, stick)
    } else {
        assert!(hdiutil(&[
            "create", "-quiet", "-size", "250m", "-fs", &format, "-volname", "SPEED17", "-o",
            image.to_str().unwrap()
        ]));
        let stick = Mounted::new(&image, stick_folder(dir.path()));
        let tracks = make_tracks(&dir.path().join("src"), count, 32 * 1024, true);
        arm(false);
        let (init_ms, stages) = run_sync(&stick.0, &tracks);
        eprintln!("C17_SETUP format={format} tracks={count} init_ms={init_ms} stages={stages:?}");
        (tracks, stick)
    };

    change_one_cue(&mut tracks);

    settle();
    look(&stick.0);
    arm(true);
    let (ms, stages) = run_sync(&stick.0, &tracks);
    arm(false);
    println!("C17 format={format} tracks={count} total_ms={ms} stages={stages:?}");
    if counted().is_some() { println!("companions={}", companions(&stick.0)); }
    eject(&stick.0);
    println!("{ms}");
}

#[test]
#[ignore = "Rung 8 benchmark; run explicitly with --ignored --nocapture"]
fn c18_first_sync() {
    let count: usize = std::env::var("SPEED_TRACKS").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
    let audio_kb: usize = std::env::var("SPEED_KB").ok().and_then(|v| v.parse().ok()).unwrap_or(2048);
    let format = fs_format();
    let dir = tempfile::tempdir().unwrap();
    if folder() {
        let stick = stick_folder(dir.path());
        std::fs::create_dir_all(&stick).unwrap();
        let tracks = make_tracks(&dir.path().join("src"), count, audio_kb * 1024, true);
        arm(true);
        let (ms, _) = run_sync(&stick, &tracks);
        arm(false);
        println!("C18_SYNC format=folder tracks={count} total_ms={ms}");
        return;
    }
    let image = dir.path().join("stick.dmg");
    let size_mb = ((count * audio_kb) / 1024 + 128).max(200);
    assert!(hdiutil(&[
        "create",
        "-quiet",
        "-size",
        &format!("{size_mb}m"),
        "-fs",
        &format,
        "-volname",
        "SPEED18",
        "-o",
        image.to_str().unwrap()
    ]));
    let stick = Mounted::new(&image, stick_folder(dir.path()));
    let tracks = make_tracks(&dir.path().join("src"), count, audio_kb * 1024, true);

    settle();
    arm(true);
    let (ms, stages) = run_sync(&stick.0, &tracks);
    arm(false);
    println!("C18_SYNC format={format} tracks={count} audio_kb={audio_kb} total_ms={ms} stages={stages:?}");
    if counted().is_some() { println!("companions={}", companions(&stick.0)); }
    println!("{ms}");
}

#[test]
#[ignore = "Rung 8 benchmark; run explicitly with --ignored --nocapture"]
fn c18_plain_copy() {
    let count: usize = std::env::var("SPEED_TRACKS").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
    let audio_kb: usize = std::env::var("SPEED_KB").ok().and_then(|v| v.parse().ok()).unwrap_or(2048);
    let format = fs_format();
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("stick.dmg");
    let size_mb = ((count * audio_kb) / 1024 + 128).max(200);
    assert!(hdiutil(&[
        "create",
        "-quiet",
        "-size",
        &format!("{size_mb}m"),
        "-fs",
        &format,
        "-volname",
        "PLAIN18",
        "-o",
        image.to_str().unwrap()
    ]));
    let stick = Mounted::new(&image, stick_folder(dir.path()));
    let tracks = make_tracks(&dir.path().join("src"), count, audio_kb * 1024, true);

    settle();
    arm(true);
    let start = Instant::now();
    let dst = stick.0.join("Contents");
    std::fs::create_dir_all(&dst).unwrap();
    for track in &tracks {
        let name = track.source_path.file_name().unwrap();
        std::fs::copy(&track.source_path, dst.join(name)).unwrap();
    }
    let ms = start.elapsed().as_millis();
    arm(false);
    println!("C18_PLAIN format={format} tracks={count} audio_kb={audio_kb} total_ms={ms}");
    println!("{ms}");
}
