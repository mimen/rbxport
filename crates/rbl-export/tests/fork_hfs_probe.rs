//! Try: how an HFS+ stick without a journal comes out of a pull, by the step the sync was at. Runs on upstream's release too.
#![cfg(target_os = "macos")]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_export::{export_with_options, ExportOptions, ExportRoot, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

const ROUNDS: usize = 4;
const MOMENTS: usize = 40;

fn run(program: &str, args: &[&str]) -> (i32, String) {
    let out = Command::new(program).args(args).stdin(Stdio::null()).output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

struct Mounted(PathBuf);
impl Mounted {
    fn new(image: &Path, at: PathBuf) -> Self {
        std::fs::create_dir_all(&at).unwrap();
        let (code, said) = run("hdiutil", &["attach", "-quiet", "-nobrowse", "-noverify", "-mountpoint", at.to_str().unwrap(), image.to_str().unwrap()]);
        assert_eq!(code, 0, "{said}");
        Self(at)
    }
}
impl Drop for Mounted {
    fn drop(&mut self) {
        run("hdiutil", &["detach", "-quiet", "-force", self.0.to_str().unwrap()]);
    }
}

fn song(folder: &Path, i: usize, length: usize) -> SourceTrack {
    let source_path = folder.join(format!("t{i:03}.mp3"));
    std::fs::write(&source_path, vec![(length % 251) as u8; length]).unwrap();
    let artwork = folder.join(format!("cover{i:03}/artwork.jpg"));
    std::fs::create_dir_all(artwork.parent().unwrap()).unwrap();
    for name in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] { std::fs::write(artwork.with_file_name(name), vec![i as u8; 4000]).unwrap(); }
    let analysis = |ext: &str| (ext.to_owned(), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish());
    SourceTrack {
        id: i as u64 + 1, source_path, title: format!("T {i:03}"), artist: format!("Artist {}", i % 30), album: format!("Album {}", i % 45),
        analysis: vec![analysis("DAT"), analysis("EXT")], artwork: Some(artwork), ..Default::default()
    }
}

fn sync(stick: &Path, tracks: &[SourceTrack], stage: &mut dyn FnMut(&'static str)) {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), root: Some(ExportRoot::Standard), ..Default::default() };
    export_with_options(stick, tracks, &[list], &[], &options, &mut |p| stage(p.stage)).unwrap();
}

/// What the disk's own check makes of a clone: sound, repaired or lost, and its complaints.
fn check(image: &Path) -> (&'static str, String) {
    let (_, said) = run("hdiutil", &["attach", "-nomount", "-noverify", "-noautofsck", image.to_str().unwrap()]);
    let Some(device) = said.lines().find(|line| line.contains("Apple_HFS")).and_then(|line| line.split_whitespace().next()).map(str::to_owned) else { return ("lost", format!("no volume: {said}")) };
    let raw = device.replace("/dev/disk", "/dev/rdisk");
    let (code, first) = run("fsck_hfs", &["-n", "-f", &raw]);
    let found = if code == 0 { "sound" } else if (0..2).any(|_| run("fsck_hfs", &["-y", "-f", &raw]).0 == 0) { "repaired" } else { "lost" };
    run("hdiutil", &["detach", "-quiet", "-force", &device]);
    let first: Vec<_> = first.lines().map(str::trim).filter(|line| !line.starts_with("**") && !line.starts_with("Executing") && !line.is_empty()).take(4).map(str::to_owned).collect();
    (found, first.join(" / "))
}

#[test]
fn how_an_hfs_stick_comes_out_of_a_pull() {
    let (mut all, mut by_stage, mut stories) = (BTreeMap::<&str, usize>::new(), BTreeMap::<(&str, &str), usize>::new(), Vec::new());
    for round in 0..ROUNDS {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("stick.dmg");
        let (code, said) = run("hdiutil", &["create", "-quiet", "-size", "120m", "-type", "UDIF", "-layout", "MBRSPUD", "-fs", "HFS+", "-volname", "PULL", image.to_str().unwrap()]);
        assert_eq!(code, 0, "{said}");
        let source = dir.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        let mut tracks: Vec<SourceTrack> = (0..160).map(|i| song(&source, i, 60_000 + i * 100)).collect();
        { let stick = Mounted::new(&image, dir.path().join("mnt")); sync(&stick.0, &tracks[..120], &mut |_| {}); }
        assert_eq!(check(&image).0, "sound", "before the second sync");
        // Forty songs leave and forty arrive, twenty move to another artist's folder and ten are other recordings.
        for i in 40..60 { tracks[i].artist = format!("Someone {i}"); }
        for i in 60..70 { tracks[i] = song(&source, i, 90_000 + i * 100); }
        let stick = Mounted::new(&image, dir.path().join("mnt"));
        let (stop, now, since) = (AtomicBool::new(false), Mutex::new("start"), std::time::Instant::now());
        let (moments, took) = std::thread::scope(|scope| {
            let taker = scope.spawn(|| {
                let mut taken = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let (to, stage) = (dir.path().join(format!("moment{:05}.dmg", taken.len())), *now.lock().unwrap());
                    std::fs::copy(&image, &to).unwrap();
                    taken.push((to, stage, since.elapsed().as_millis()));
                    std::thread::sleep(Duration::from_millis(5));
                }
                taken
            });
            sync(&stick.0, &tracks[40..], &mut |stage| *now.lock().unwrap() = stage);
            let took = since.elapsed().as_millis();
            stop.store(true, Ordering::Relaxed);
            (taker.join().unwrap(), took)
        });
        drop(stick);
        let caught = moments.len();
        for k in 0..MOMENTS.min(caught) {
            let (moment, stage, at) = &moments[k * caught / MOMENTS.min(caught)];
            let (found, story) = check(moment);
            *all.entry(found).or_default() += 1;
            *by_stage.entry((stage, found)).or_default() += 1;
            if found == "lost" { stories.push(format!("round {round}, {at} of {took} ms, {stage}: {story}")); }
        }
        eprintln!("round {round}: a sync of {took} ms, {caught} moments caught, so far {all:?}");
    }
    eprintln!("ALL {all:?}\nBY STAGE {by_stage:#?}\nLOST {stories:#?}");
}
