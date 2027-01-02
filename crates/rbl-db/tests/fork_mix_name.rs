//! fork: mix-name. Mix Name (`mixName`) writes `djmdContent.Subtitle` via
//! `set_track_field` with undo/redo support. Written to a temporary fixture,
//! never the real library.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]

use rbl_db::fixture::{self, track_id, Shape};
use rbl_db::write::{TrackField, Writer};

fn open() -> (tempfile::TempDir, Writer) {
    let dir = tempfile::tempdir().unwrap();
    let location = fixture::build(dir.path(), Shape::default()).unwrap();
    let writer = Writer::open(location, dir.path().join("backups")).unwrap();
    writer
        .library()
        .connection()
        .execute("UPDATE djmdContent SET Subtitle = 'Sharing-DB.club'", [])
        .unwrap();
    (dir, writer)
}

fn subtitle(writer: &Writer, id: &str) -> String {
    writer
        .library()
        .connection()
        .query_row("SELECT COALESCE(Subtitle, '') FROM djmdContent WHERE ID = ?1", [id], |r| r.get(0))
        .unwrap()
}

#[test]
fn mix_name_is_written_cleared_and_read_back() {
    let (_dir, mut writer) = open();
    let t = track_id(1);
    assert_eq!(TrackField::parse("mixName"), Some(TrackField::MixName));
    writer.set_field(&t, TrackField::MixName, "Extended Mix").unwrap();
    assert_eq!(subtitle(&writer, &t), "Extended Mix");
    let details = writer.library().track_details(&t).unwrap().unwrap();
    assert_eq!(details.mix_name, "Extended Mix");

    writer.set_field(&t, TrackField::MixName, "").unwrap();
    assert_eq!(subtitle(&writer, &t), "");
    let details = writer.library().track_details(&t).unwrap().unwrap();
    assert_eq!(details.mix_name, "");
}

#[test]
fn undo_puts_the_old_mix_name_back_and_redo_reapplies_it() {
    let (_dir, mut writer) = open();
    let t = track_id(2);
    let (changed, edit) = writer.set_field_with_undo(&t, TrackField::MixName, "").unwrap();
    assert_ne!(changed, Default::default());
    assert_eq!(subtitle(&writer, &t), "");
    writer.undo_track_edit(&edit).unwrap();
    assert_eq!(subtitle(&writer, &t), "Sharing-DB.club");
    writer.redo_track_edit(&edit).unwrap();
    assert_eq!(subtitle(&writer, &t), "");

    let (unchanged, _) = writer.set_field_with_undo(&t, TrackField::MixName, "").unwrap();
    assert_eq!(unchanged, Default::default(), "a track already showing the mix name is not rewritten");
}
