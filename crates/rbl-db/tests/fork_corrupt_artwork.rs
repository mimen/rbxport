//! fork: corrupt artwork. A cover that is no picture does not stop the
//! analysis of its song. Written to a temporary fixture, never the real library.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]

use lofty::config::WriteOptions;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::TagExt;
use lofty::tag::{Tag, TagType};
use rbl_db::fixture::{self, track_id, Shape};
use rbl_db::write::Writer;

/// A second of silence as 16-bit mono WAV.
fn silence() -> Vec<u8> {
    let data = vec![0u8; 88_200];
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + data.len() as u32).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(44_100u32.to_le_bytes());
    wav.extend(88_200u32.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend((data.len() as u32).to_le_bytes());
    wav.extend(data);
    wav
}

/// A library whose first song has no cover yet, and carries `cover` in its file.
fn with_cover(cover: Vec<u8>) -> (tempfile::TempDir, Writer) {
    let dir = tempfile::tempdir().unwrap();
    let location = fixture::build(dir.path(), Shape::default()).unwrap();
    let audio = dir.path().join("song.wav");
    std::fs::write(&audio, silence()).unwrap();
    let mut tag = Tag::new(TagType::Id3v2);
    tag.push_picture(Picture::new_unchecked(PictureType::CoverFront, Some(MimeType::Jpeg), None, cover));
    tag.save_to_path(&audio, WriteOptions::default()).unwrap();
    fixture::point_at_audio(&location, 0, audio.to_str().unwrap(), 1).unwrap();
    let writer = Writer::open(location, dir.path().join("backups")).unwrap();
    writer.library().connection().execute("UPDATE djmdContent SET ImagePath = ''", []).unwrap();
    (dir, writer)
}

fn image_path(writer: &Writer) -> String {
    let song = "SELECT COALESCE(ImagePath, '') FROM djmdContent WHERE ID = ?1";
    writer.library().connection().query_row(song, [track_id(0)], |row| row.get(0)).unwrap()
}

fn jpeg() -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(12, 8, image::Rgb([10, 100, 200])).write_to(&mut bytes, image::ImageFormat::Jpeg).unwrap();
    bytes.into_inner()
}

#[test]
fn a_cover_that_is_no_picture_is_left_out() {
    // One that is nothing at all, and one that begins as a picture and breaks off.
    for cover in [b"not a valid image".to_vec(), jpeg()[..40].to_vec()] {
        let (_dir, mut writer) = with_cover(cover);
        assert!(!writer.import_artwork(&track_id(0)).unwrap());
        assert_eq!(image_path(&writer), "");
    }
}

#[test]
fn a_good_cover_still_arrives_and_other_errors_stay_errors() {
    let (_dir, mut writer) = with_cover(jpeg());
    assert!(writer.import_artwork(&track_id(0)).unwrap());
    assert_ne!(image_path(&writer), "");
    assert!(writer.import_artwork("no such song").is_err());
}
