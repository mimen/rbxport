//! fork: date-created. Date Created is writable from the information panel's
//! field path, takes only `YYYY-MM-DD`, undoes like any field, and leaves
//! `StockDate` alone. Written to a temporary fixture, never the real library.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]

use rbl_db::fixture::{self, track_id, Shape};
use rbl_db::write::{TrackField, Writer};
use rbl_db::DbError;

fn open() -> (tempfile::TempDir, Writer) {
    let dir = tempfile::tempdir().unwrap();
    let location = fixture::build(dir.path(), Shape::default()).unwrap();
    let writer = Writer::open(location, dir.path().join("backups")).unwrap();
    writer
        .library()
        .connection()
        .execute("UPDATE djmdContent SET StockDate = '2026-11-30', DateCreated = '2026-11-30'", [])
        .unwrap();
    (dir, writer)
}

fn dates(writer: &Writer, id: &str) -> (String, String) {
    writer
        .library()
        .connection()
        .query_row("SELECT DateCreated, StockDate FROM djmdContent WHERE ID = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
}

#[test]
fn date_created_is_written_and_read_back_without_touching_date_added() {
    let (_dir, mut writer) = open();
    let t = track_id(1);
    assert_eq!(TrackField::parse("dateCreated"), Some(TrackField::DateCreated));
    writer.set_field(&t, TrackField::DateCreated, "2019-04-12").unwrap();
    assert_eq!(dates(&writer, &t), ("2019-04-12".to_owned(), "2026-11-30".to_owned()));
    let details = writer.library().track_details(&t).unwrap().unwrap();
    assert_eq!(details.date_created, "2019-04-12");
    writer.set_field(&t, TrackField::DateCreated, "2024-02-29").unwrap();
    assert_eq!(dates(&writer, &t).0, "2024-02-29");
}

#[test]
fn anything_but_a_calendar_date_is_refused() {
    let (_dir, mut writer) = open();
    let t = track_id(1);
    for bad in [
        "", " ", "2019-4-12", "2019/04/12", "12-04-2019", "2019-04-12 00:00:00", " 2019-04-12", "2019-13-01",
        "2019-00-10", "2019-04-31", "2023-02-29", "2019-04-00", "0000-01-01", "abcd-ef-gh", "+019-04-12", "２０１９-04-12",
    ] {
        assert!(
            matches!(writer.set_field(&t, TrackField::DateCreated, bad), Err(DbError::WriteRefused(_))),
            "{bad:?} must be refused"
        );
        assert!(writer.set_field_with_undo(&t, TrackField::DateCreated, bad).is_err(), "{bad:?} with undo");
    }
    assert_eq!(dates(&writer, &t).0, "2026-11-30");
}

#[test]
fn undo_puts_the_old_date_created_back_and_redo_reapplies_it() {
    let (_dir, mut writer) = open();
    let t = track_id(2);
    let (changed, edit) = writer.set_field_with_undo(&t, TrackField::DateCreated, "2018-07-01").unwrap();
    assert_ne!(changed, Default::default());
    assert_eq!(dates(&writer, &t).0, "2018-07-01");
    writer.undo_track_edit(&edit).unwrap();
    assert_eq!(dates(&writer, &t), ("2026-11-30".to_owned(), "2026-11-30".to_owned()));
    writer.redo_track_edit(&edit).unwrap();
    assert_eq!(dates(&writer, &t).0, "2018-07-01");

    let (unchanged, _) = writer.set_field_with_undo(&t, TrackField::DateCreated, "2018-07-01").unwrap();
    assert_eq!(unchanged, Default::default(), "a track already showing the date is not rewritten");
}
