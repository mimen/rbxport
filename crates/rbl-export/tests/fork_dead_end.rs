//! Only to be tested: what gets a person out of "changed on the USB. Import its changes", in two versions.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_export::{ExportOptions, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::path::{Path, PathBuf};

fn sync(stick: &Path, tracks: &[SourceTrack]) -> String {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), compatibility: Some(rbl_export::CompatibilityFormat::Wav), ..Default::default() };
    match rbl_export::export_with_options(stick, tracks, &[list], &[], &options, &mut |_| {}) {
        Ok(report) => format!("goes through (reused {}, {} bytes copied, verified {}, failed {})", report.reused, report.bytes_copied, report.verified, report.failed.len()),
        Err(error) => format!("REFUSES: {error}"),
    }
}

fn songs(stick: &Path) -> Vec<String> {
    fn walk(at: &Path, found: &mut Vec<PathBuf>) { for entry in std::fs::read_dir(at).into_iter().flatten().flatten() { if entry.path().is_dir() { walk(&entry.path(), found) } else { found.push(entry.path()) } } }
    let mut found = Vec::new();
    walk(&stick.join("Contents"), &mut found);
    let mut names: Vec<String> = found.iter().map(|path| format!("{} {}", path.strip_prefix(stick).unwrap().display(), path.metadata().unwrap().len())).collect();
    names.sort();
    names
}

#[test]
fn the_ways_out() {
    let place = Path::new("/tmp/rbx-dead-end");
    let read = |name: &str| -> Vec<SourceTrack> { serde_json::from_slice(&std::fs::read(place.join(name)).unwrap()).unwrap() };
    let (before, after) = (read("before.json"), read("after.json"));
    let changed = |change: &dyn Fn(&mut SourceTrack)| { let mut tracks = after.clone(); change(&mut tracks[0]); tracks };
    for name in ["tagged", "pulled", "named", "older"] {
        let way = |what: &str, by_hand: &dyn Fn(&Path), sets: &[&[SourceTrack]]| {
            let dir = tempfile::tempdir().unwrap();
            let stick = dir.path().join("stick");
            assert!(std::process::Command::new("cp").arg("-Rp").arg(place.join(name)).arg(&stick).status().unwrap().success());
            by_hand(&stick);
            eprintln!("DEAD {name}, {what}:");
            for tracks in sets { eprintln!("DEAD      {}", sync(&stick, tracks)); }
            eprintln!("DEAD      {:?}", songs(&stick));
        };
        let nothing = |_: &Path| {};
        way("the same three times", &nothing, &[&after, &after, &after]);
        way("without that song, then with it", &nothing, &[&after[1..], &after, &after]);
        way("another title", &nothing, &[&changed(&|track| track.title = "Another".into()), &after]);
        way("another artist", &nothing, &[&changed(&|track| track.artist = "Moe".into()), &after]);
        way("the old set, then the new one", &nothing, &[&before, &after]);
        way("nothing at all, then the new set", &nothing, &[&[], &after]);
        way("the song's files deleted by hand", &|stick| { for song in songs(stick) { if song.to_lowercase().contains("zoe") || song.contains("Q.wav") { std::fs::remove_file(stick.join(song.rsplit_once(' ').unwrap().0)).unwrap(); } } }, &[&after, &after]);
        eprintln!("DEAD {name}, a journal is there: {}", place.join(name).join(".rbxport-publication").exists());
        way("the journal set aside by hand", &|stick| { let _ = std::fs::rename(stick.join(".rbxport-publication"), stick.join("journal-aside")); }, &[&after, &after]);
        way("synced once, then the journal set aside by hand", &|stick| { let first = sync(stick, &after); eprintln!("DEAD      first: {first}"); let _ = std::fs::rename(stick.join(".rbxport-publication"), stick.join("journal-aside")); }, &[&after, &after]);
        way("the record deleted by hand", &|stick| { let _ = std::fs::remove_file(stick.join("PIONEER/rbxport/manifest.json")); }, &[&after, &after]);
        way("the folder PIONEER deleted by hand", &|stick| std::fs::remove_dir_all(stick.join("PIONEER")).unwrap(), &[&after, &after]);
    }
}
