//! Where recovery relies on a drive barrier and not only on an `fsync`: see
//! `fork_fast/order.rs`, which notes what is done.

use super::*;
use crate::fork_fast::order::{during, number, settled, Did};

/// A stick with `song` under two names, one in the library and one in the journal.
fn doubled_song() -> (tempfile::TempDir, [PathBuf; 3]) {
    let root = tempfile::tempdir().unwrap();
    let (journal, song) = (root.path().join(".journal"), root.path().join("Contents/song.mp3"));
    let kept = journal.join(".previous/Contents/song.mp3");
    for folder in [&song, &kept] { std::fs::create_dir_all(folder.parent().unwrap()).unwrap(); }
    std::fs::write(&song, b"song").unwrap();
    std::fs::hard_link(&song, &kept).unwrap();
    (root, [journal, song, kept])
}

fn first(log: &[Did], what: impl Fn(&Did) -> bool) -> usize {
    log.iter().position(what).unwrap_or_else(|| panic!("it was never done: {log:?}"))
}

fn is_note(path: &Path, kind: &str) -> bool {
    path.file_name().is_some_and(|name| name.to_string_lossy().starts_with(kind))
}

/// The name `path` goes aside, or off the stick on a system that can't tell two names for one place.
fn goes(did: &Did, path: &Path) -> bool {
    matches!(did, Did::Rename(to) if is_note(to, TWICE)) || *did == Did::Remove(path.to_owned())
}

#[test]
fn a_note_is_there_under_its_name_before_anything_is_done_by_it() {
    let (root, [journal, song, kept]) = doubled_song();
    let ((), log) = during(|| part(root.path(), &journal, [&song, &kept]).unwrap());
    let gone = first(&log, |did| goes(did, &song));
    assert!(settled(&log, gone), "the first name goes ahead of the barrier: {:?}", &log[..=gone]);
    assert!(log[..gone].contains(&Did::Flush(number(journal.metadata()))), "the note's own name is part of it");
    assert!(!song.exists() && !kept.exists());
}

#[test]
fn a_note_stays_until_both_names_are_gone_for_certain() {
    let (root, [journal, song, kept]) = doubled_song();
    let ((), log) = during(|| part(root.path(), &journal, [&song, &kept]).unwrap());
    let last = log.iter().rposition(|did| goes(did, &kept)).unwrap();
    let note = first(&log, |did| matches!(did, Did::Remove(path) if is_note(path, PARTING)));
    assert!(last < note && settled(&log, note), "the note goes ahead of the barrier: {:?}", &log[..=note]);
}

#[test]
fn a_spare_copy_is_called_whole_once_it_is() {
    let (root, [journal, song, kept]) = doubled_song();
    let path = Path::new("Contents/song.mp3");
    let (done, log) = during(|| keep_spare(root.path(), &journal, path, [&song, &kept]).unwrap());
    assert!(done);
    let whole = first(&log, |did| matches!(did, Did::Make(path) if is_note(path, WHOLE)));
    let spare = previous(&journal, path).unwrap();
    assert!(is_note(&spare, SPARE) && log[..whole].contains(&Did::Flush(number(spare.metadata()))));
    assert!(settled(&log, whole), "it is called whole ahead of the barrier: {:?}", &log[..=whole]);
    assert_eq!(std::fs::read(spare).unwrap(), b"song");
}

#[test]
fn new_folders_are_on_the_drive_before_the_first_one_moves_into_place() {
    let root = tempfile::tempdir().unwrap();
    let publication = Publication::new(root.path(), ".journal").unwrap();
    let folders = ["Contents", "PIONEER", "PIONEER/rekordbox"].map(|folder| root.path().join(folder));
    let ((), log) = during(|| publication.make_folders(&["Contents", "PIONEER/rekordbox"].map(Path::new)).unwrap());
    assert_eq!(log.iter().filter_map(|did| if let Did::Rename(to) = did { Some(to.clone()) } else { None }).collect::<Vec<_>>(), folders);
    let moves = first(&log, |did| matches!(did, Did::Rename(_)));
    assert!(folders.iter().all(|folder| log[..moves].contains(&Did::Flush(number(folder.metadata())))));
    assert!(settled(&log, moves), "it moves ahead of the barrier: {:?}", &log[..=moves]);
    assert_eq!(std::fs::read_dir(publication.stage()).unwrap().count(), 0, "an export publishes what is left in its stage");
    // A barrier takes a stick longer than all the rest of this.
    assert_eq!(log.iter().filter(|did| **did == Did::Barrier).count(), 1);
}

/// On FAT each is made in the folder it is for. One for the stage goes there before a file is staged in it, so nothing is
/// lost with it, and no barrier is needed.
#[test]
fn on_fat_a_new_folder_is_on_the_drive_before_it_gets_its_name() {
    let _fat = beside::tests::on_fat(true);
    let root = tempfile::tempdir().unwrap();
    let publication = Publication::new(root.path(), ".journal").unwrap();
    let renamed = |log: &[Did]| log.iter().filter_map(|did| if let Did::Rename(to) = did { Some(to.clone()) } else { None }).collect::<Vec<_>>();
    let count = |log: &[Did], what: fn(&Did) -> bool| log.iter().filter(|did| what(did)).count();
    let ((), log) = during(|| publication.make_folders(&["Contents", "PIONEER/rekordbox"].map(Path::new)).unwrap());
    assert_eq!(renamed(&log), ["Contents", "PIONEER"].map(|folder| root.path().join(folder)));
    let moves = first(&log, |did| matches!(did, Did::Rename(_)));
    assert!(["Contents", "PIONEER", "PIONEER/rekordbox"].iter().all(|folder| log[..moves].contains(&Did::Flush(number(root.path().join(folder).metadata())))));
    assert!(settled(&log, moves), "it moves ahead of the barrier: {:?}", &log[..=moves]);
    assert_eq!((count(&log, |did| *did == Did::Barrier), count(&log, |did| matches!(did, Did::Flush(_)))), (1, 2 + 3 + 1 + 2));

    let new = ["Contents/A/One", "Contents/A/Two", "Contents/B/One", "PIONEER/USBANLZ/P1/0001", "PIONEER/USBANLZ/P2/0002"];
    let ((), log) = during(|| publication.stage_folders(new.map(PathBuf::from)).unwrap());
    assert_eq!(renamed(&log), ["Contents/A", "Contents/B", "PIONEER/USBANLZ"].map(|folder| publication.stage().join(folder)));
    // What leads recovery to them, each by itself, and the two folders of the library they were made in.
    assert_eq!((count(&log, |did| *did == Did::Barrier), count(&log, |did| matches!(did, Did::Flush(_)))), (0, 4 + 3 + 2));
    let moves = first(&log, |did| matches!(did, Did::Rename(_)));
    let lead = [root.path().to_owned(), publication.stage().to_owned(), publication.stage().join("Contents"), publication.stage().join("PIONEER")];
    assert!(lead.iter().all(|folder| log[..moves].contains(&Did::Flush(number(folder.metadata())))));
    let names = |folder: &str| std::fs::read_dir(root.path().join(folder)).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect::<BTreeSet<_>>();
    assert_eq!((names("Contents"), names("PIONEER")), (BTreeSet::new(), ["rekordbox".to_owned()].into()), "a name is left");
    let ((), log) = during(|| for folder in new { stage_folder(publication.stage(), &publication.stage().join(folder)).unwrap(); });
    assert_eq!((renamed(&log), publication.stage().join(new[4]).is_dir()), (Vec::new(), true), "what is in them is made with the files");
}

const CUES: &str = "PIONEER/USBANLZ/P1/ANLZ0000.DAT";
const LIBRARY: &str = "PIONEER/rekordbox/export.pdb";

/// A stick pulled before the first step of a publication, with the new cues and
/// library in the journal. The old cues have their copy there too when `copied`,
/// and not when the stick was nearly full or an older rbxport wrote the journal.
fn pulled_at_the_start(copied: bool) -> tempfile::TempDir {
    use crate::durable::Publication;
    let root = tempfile::tempdir().unwrap();
    let publication = Publication::new(root.path(), ".journal").unwrap();
    for (folder, set) in [(root.path(), "old"), (publication.stage(), "new")] {
        for path in [CUES, LIBRARY] {
            std::fs::create_dir_all(folder.join(path).parent().unwrap()).unwrap();
            std::fs::write(folder.join(path), format!("{set} {path}")).unwrap();
        }
    }
    publication.commit_retained(&[CUES, LIBRARY].map(PathBuf::from)).unwrap();
    drop(publication);
    let journal = root.path().join(".journal");
    for path in [CUES, LIBRARY] {
        let (target, kept) = (root.path().join(path), journal.join(".previous").join(path));
        std::fs::rename(&target, journal.join(path)).unwrap();
        assert!(fill(&target, &kept).unwrap());
        if path == CUES && !copied { std::fs::remove_file(kept).unwrap(); }
    }
    root
}

#[test]
fn a_file_whose_copy_was_not_in_the_stage_is_replaced_after_a_barrier() {
    use crate::durable::Publication;
    let root = pulled_at_the_start(false);
    let (cues, kept) = (root.path().join(CUES), root.path().join(".journal/.previous").join(CUES));
    let ((), log) = during(|| Publication::recover(root.path(), ".journal").unwrap());
    let replaced = first(&log, |did| *did == Did::Rename(cues.clone()));
    assert!(log[..replaced].contains(&Did::Flush(number(kept.metadata()))));
    assert!(settled(&log, replaced), "it is replaced ahead of the barrier: {:?}", &log[..=replaced]);
    assert_eq!([cues, kept].map(|path| std::fs::read_to_string(path).unwrap()), ["new", "old"].map(|set| format!("{set} {CUES}")));
}

#[test]
fn cues_another_program_changed_before_their_turn_stay_whatever_its_clock_says() {
    use crate::durable::{is_device_changed, Publication};
    let root = pulled_at_the_start(true);
    // A player whose clock is years behind.
    std::fs::write(root.path().join(CUES), "theirs").unwrap();
    std::fs::File::options().write(true).open(root.path().join(CUES)).unwrap().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000)).unwrap();
    let error = Publication::recover(root.path(), ".journal").unwrap_err();
    assert!(is_device_changed(&error), "{error}");
    let theirs = Publication::set_aside(root.path(), ".journal", &root.path().join("kept")).unwrap();
    assert_eq!(theirs, Some(vec![PathBuf::from(CUES)]));
    let read = |path: &str| std::fs::read_to_string(root.path().join(path)).unwrap();
    assert_eq!([read(CUES), read(LIBRARY), read(&format!("kept/previous/{CUES}"))], ["theirs".into(), format!("old {LIBRARY}"), format!("old {CUES}")]);
    assert!(!root.path().join(".journal").exists());
}

#[test]
fn what_is_kept_from_a_settled_journal_has_left_it_before_that_is_deleted() {
    use crate::durable::Publication;
    const FILES: [&str; 3] = ["PIONEER/USBANLZ/P1/ANLZ0000.DAT", "PIONEER/rekordbox/exportLibrary.db", "PIONEER/rekordbox/export.pdb"];
    let root = tempfile::tempdir().unwrap();
    let put = |root: &Path, path: &str, bytes: &str| {
        std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        std::fs::write(root.join(path), bytes).unwrap();
    };
    for path in FILES { put(root.path(), path, &format!("old {path}")); }
    let publication = Publication::new(root.path(), ".journal").unwrap();
    for path in FILES { put(publication.stage(), path, &format!("new {path}")); }
    publication.commit_retained(&FILES.map(PathBuf::from)).unwrap();
    drop(publication);
    // rekordbox then wrote one library.
    put(root.path(), FILES[2], "theirs");
    let later = std::time::SystemTime::now() + Duration::from_secs(3600);
    std::fs::File::options().write(true).open(root.path().join(FILES[2])).unwrap().set_modified(later).unwrap();

    let (keep, kept) = (root.path().join("kept"), root.path().join(".journal/.previous"));
    let left = FILES.map(|path| number(kept.join(path).parent().unwrap().metadata()));
    let (_, log) = during(|| Publication::set_aside(root.path(), ".journal", &keep).unwrap().unwrap());
    let retire = first(&log, |did| *did == Did::Retire);
    for (path, left) in FILES.iter().zip(left) {
        let to = keep.join("previous").join(path);
        assert_eq!(std::fs::read(&to).unwrap(), format!("old {path}").into_bytes());
        let moved = first(&log, |did| *did == Did::Rename(to.clone()));
        let after: Vec<_> = log[moved..retire].iter().filter(|did| matches!(did, Did::Flush(_))).collect();
        for folder in [left, number(to.parent().unwrap().metadata())] { assert!(after.contains(&&Did::Flush(folder)), "{path}: a folder it changed was not flushed"); }
    }
    assert!(settled(&log, retire), "the journal goes ahead of the barrier: {:?}", &log[..=retire]);
}
