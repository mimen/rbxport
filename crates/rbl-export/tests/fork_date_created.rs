//! fork: date-created. An edited Date Created reaches the stick: a Date
//! Created smart playlist exports the tracks its rule names, and each row
//! carries the new date in the DATE_CREATED slot while DATE_ADDED keeps
//! `StockDate`. Everything is a temporary fixture.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod common;

use rbl_db::fixture::{self, track_id, Shape};
use rbl_db::write::{TrackField, Writer};
use rbl_db::{Library as Db, OpenMode};
use rbl_export::{export, SourceTrack};
use rbl_index::TrackSource;

#[test]
fn an_edited_date_created_exports_to_its_own_slot_and_date_added_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let location = fixture::build(dir.path(), Shape::default()).unwrap();
    let mut writer = Writer::open(location.clone(), dir.path().join("backups")).unwrap();
    let conn = writer.library().connection();
    conn.execute("UPDATE djmdContent SET StockDate = '2026-11-30', DateCreated = '2026-11-30'", []).unwrap();
    conn.execute("UPDATE djmdContent SET StockDate = '2019-05-01' WHERE ID = ?1", [track_id(3)]).unwrap();
    writer.set_field(&track_id(1), TrackField::DateCreated, "2019-05-01").unwrap();
    let smart = writer
        .create_smart_playlist("Found 2019", "root", |id| {
            format!(
                r#"<NODE Id="{id}" LogicalOperator="1" AutomaticUpdate="1"><CONDITION PropertyName="dateCreated" Operator="5" ValueUnit="" ValueLeft="2019-01-01" ValueRight="2019-12-31"/></NODE>"#
            )
        })
        .unwrap();
    drop(writer);

    let db = Db::open(location, OpenMode::ReadOnly).unwrap();
    let (library, _) = rbl_index::load(&db).unwrap();
    let playlists = library.playlists();
    let index = playlists.index_of(smart.parse().unwrap()).unwrap();
    let rows = library.source_rows(&TrackSource::SmartPlaylist(index));
    let ids: Vec<String> = rows.iter().map(|&row| library.ids[row as usize].to_string()).collect();
    assert_eq!(ids, vec![track_id(1)], "the rule picks the discovered track, not the one added in 2019");

    let extras = rbl_db::export_info::track_extras(db.connection(), &ids).unwrap();
    let audio = tempfile::tempdir().unwrap();
    let source_path = audio.path().join("one.mp3");
    std::fs::write(&source_path, vec![1u8; 2048]).unwrap();
    let row = rows[0] as usize;
    let track = SourceTrack {
        id: library.ids[row],
        source_path,
        title: "Found".into(),
        date_added: library.date_added.get(row).to_owned(),
        metadata: extras[&ids[0]].metadata.clone(),
        analysis: vec![("DAT".into(), rbl_anlz::AnlzBuilder::new().path("/x.mp3").finish())],
        ..SourceTrack::default()
    };
    let dest = common::stick();
    export(dest.path(), &[track], &[]).unwrap();

    let bytes = std::fs::read(dest.path().join("PIONEER/rekordbox/export.pdb")).unwrap();
    let pdb = rbl_pdb::Pdb::parse(&bytes).unwrap();
    let table = pdb.table(rbl_pdb::PageType::Tracks).unwrap();
    let exported = &pdb.track_rows(table)[0];
    assert_eq!(exported.date_created, "2019-05-01");
    assert_eq!(exported.date_added, "2026-11-30");
}
