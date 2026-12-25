//! Only to be tested: leaves the sticks of a sync by the released version, for `fork_way_out.rs` of a newer one.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_export::{ExportOptions, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::path::Path;

const STEP: i32 = 64;

pub fn audio(aiff: bool, recording: u32, frames: usize) -> Vec<u8> {
    let sample = i16::try_from(recording as i32 * STEP).unwrap();
    let len = u32::try_from(frames * 4).unwrap();
    let mut b = Vec::new();
    if aiff {
        b.extend(b"FORM");
        b.extend((len + 46).to_be_bytes());
        b.extend(b"AIFFCOMM");
        b.extend(18_u32.to_be_bytes());
        b.extend(2_u16.to_be_bytes());
        b.extend(u32::try_from(frames).unwrap().to_be_bytes());
        b.extend(16_u16.to_be_bytes());
        b.extend([0x40, 0x0F, 0xBB, 0x80, 0, 0, 0, 0, 0, 0]);
        b.extend(b"SSND");
        b.extend((len + 8).to_be_bytes());
        b.extend([0; 8]);
        (0..frames * 2).for_each(|_| b.extend(sample.to_be_bytes()));
    } else {
        b.extend(b"RIFF");
        b.extend((len + 36).to_le_bytes());
        b.extend(b"WAVEfmt ");
        b.extend(16_u32.to_le_bytes());
        for word in [1_u16, 2] {
            b.extend(word.to_le_bytes());
        }
        b.extend(44_100_u32.to_le_bytes());
        b.extend(176_400_u32.to_le_bytes());
        for word in [4_u16, 16] {
            b.extend(word.to_le_bytes());
        }
        b.extend(b"data");
        b.extend(len.to_le_bytes());
        (0..frames * 2).for_each(|_| b.extend(sample.to_le_bytes()));
    }
    b
}

pub fn analysis(beat: u32) -> [(&'static str, Vec<u8>); 2] {
    let beats = [rbl_anlz::Beat { beat_number: 1, tempo_x100: 12_000, time_ms: beat }];
    ["DAT", "EXT"].map(|ext| (ext, rbl_anlz::AnlzBuilder::new().path("/library.wav").beat_grid(&beats).cue_lists(ext == "EXT").finish()))
}

fn paint(folder: &Path, look: &str) {
    for size in ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"] { std::fs::write(folder.join(size), format!("{look} {size}")).unwrap(); }
}

fn song(library: &Path, id: u32) -> SourceTrack {
    let folder = library.join(id.to_string());
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("song.wav"), audio(false, id, 1500 + id as usize)).unwrap();
    paint(&folder, &format!("cover {id}"));
    for (ext, bytes) in analysis(id) { std::fs::write(folder.join(format!("ANLZ0000.{ext}")), bytes).unwrap(); }
    SourceTrack {
        artwork: Some(folder.join("artwork.jpg")), id: u64::from(id), source_path: folder.join("song.wav"), title: format!("Song {id}"), artist: "Ann".into(), album: "Album".into(),
        analysis_source: Some(folder.join("ANLZ0000.DAT")), sample_rate: 44_100, duration_sec: 1, ..Default::default()
    }
}

fn sync(stick: &Path, tracks: &[SourceTrack], look: &mut dyn FnMut(&str)) {
    let list = SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..tracks.len()).collect(), ..Default::default() };
    let source = SyncSource { db_id: 123, tree: vec![SyncNode { id: 10, parent: 0, attribute: 0 }], automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), compatibility: Some(rbl_export::CompatibilityFormat::Wav), ..Default::default() };
    assert!(rbl_export::export_with_options(stick, tracks, &[list], &[], &options, &mut |p| look(p.stage)).unwrap().verified);
}

fn copy(from: &Path, to: &Path) {
    let _ = std::fs::remove_dir_all(to);
    assert!(std::process::Command::new("cp").arg("-Rp").arg(from).arg(to).status().unwrap().success());
}

#[test]
fn make_the_sticks() {
    let place = Path::new("/tmp/rbx-way-out");
    let _ = std::fs::remove_dir_all(place);
    let (library, stick) = (place.join("library"), place.join("stick"));
    std::fs::create_dir_all(&stick).unwrap();
    let before: Vec<_> = [1, 2, 3, 5, 6].map(|id| song(&library, id)).into();
    sync(&stick, &before, &mut |_| {});
    // What other programs have on the stick.
    std::fs::create_dir_all(stick.join("Contents/Other")).unwrap();
    std::fs::write(stick.join("Contents/Other/theirs.wav"), audio(false, 90, 1700)).unwrap();
    std::fs::write(stick.join("notes.txt"), "their notes").unwrap();
    copy(&stick, &place.join("before"));
    // One song goes, one comes, one gets another name, one another cover, one another recording and one other cues.
    paint(&library.join("2"), "another cover 2");
    std::fs::write(library.join("5/song.wav"), audio(false, 55, 1555)).unwrap();
    for (ext, bytes) in analysis(66) { std::fs::write(library.join(format!("6/ANLZ0000.{ext}")), bytes).unwrap(); }
    let after = vec![SourceTrack { artist: "Zoe".into(), ..before[0].clone() }, before[1].clone(), song(&library, 4), before[3].clone(), before[4].clone()];
    sync(&stick, &after, &mut |stage| if stage == "finalizing" { copy(&stick, &place.join("done")) });
    std::fs::rename(&stick, place.join("twin")).unwrap();
    std::fs::write(place.join("before.json"), serde_json::to_vec(&before).unwrap()).unwrap();
    std::fs::write(place.join("after.json"), serde_json::to_vec(&after).unwrap()).unwrap();
    eprintln!("WAY made: {}", std::fs::read_to_string(place.join("done/.rbxport-publication/publication.json")).unwrap());
}
