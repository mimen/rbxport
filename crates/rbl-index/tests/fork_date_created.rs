//! fork: date-created. A Date Created rule answers from `DateCreated`, not
//! from `StockDate`. Read from a temporary fixture library.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use rbl_db::fixture::{self, track_id, Shape};
use rbl_db::write::{TrackField, Writer};
use rbl_db::{Library as Db, OpenMode};
use rbl_index::TrackSource;

fn rule(id: &str, property: &str, operator: u8, left: &str, right: &str) -> String {
    format!(
        r#"<NODE Id="{id}" LogicalOperator="1" AutomaticUpdate="1"><CONDITION PropertyName="{property}" Operator="{operator}" ValueUnit="" ValueLeft="{left}" ValueRight="{right}"/></NODE>"#
    )
}

fn members(library: &rbl_index::Library, playlist: &str) -> Vec<String> {
    let index = library.playlists().index_of(playlist.parse().unwrap()).unwrap();
    let mut ids: Vec<String> = library
        .source_rows(&TrackSource::SmartPlaylist(index))
        .iter()
        .map(|&row| library.ids[row as usize].to_string())
        .collect();
    ids.sort();
    ids
}

#[test]
fn a_date_created_rule_selects_by_date_created_and_not_by_date_added() {
    let dir = tempfile::tempdir().unwrap();
    let location = fixture::build(dir.path(), Shape::default()).unwrap();
    let mut writer = Writer::open(location.clone(), dir.path().join("backups")).unwrap();
    let conn = writer.library().connection();
    conn.execute("UPDATE djmdContent SET StockDate = '2026-11-30', DateCreated = '2026-11-30'", []).unwrap();
    // Added in 2019 but discovered recently: a Date Added rule must find it, a Date Created rule must not.
    conn.execute("UPDATE djmdContent SET StockDate = '2019-05-01' WHERE ID = ?1", [track_id(3)]).unwrap();
    writer.set_field(&track_id(1), TrackField::DateCreated, "2019-05-01").unwrap();
    writer.set_field(&track_id(2), TrackField::DateCreated, "2019-06-15").unwrap();

    let created_2019 = writer
        .create_smart_playlist("Found 2019", "root", |id| rule(id, "dateCreated", 5, "2019-01-01", "2019-12-31"))
        .unwrap();
    let created_on = writer
        .create_smart_playlist("Found 1 May", "root", |id| rule(id, "dateCreated", 1, "2019-05-01", ""))
        .unwrap();
    let added_on = writer
        .create_smart_playlist("Added 1 May", "root", |id| rule(id, "stockDate", 1, "2019-05-01", ""))
        .unwrap();
    drop(writer);

    let db = Db::open(location, OpenMode::ReadOnly).unwrap();
    let (library, _) = rbl_index::load(&db).unwrap();
    assert_eq!(members(&library, &created_2019), vec![track_id(1), track_id(2)]);
    assert_eq!(members(&library, &created_on), vec![track_id(1)]);
    assert_eq!(members(&library, &added_on), vec![track_id(3)]);
}
