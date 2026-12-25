//! A stick whose record never reads again: a bad block lies under it, or
//! something else has its name. Which ways out there are, and what a sync says.
#![cfg(unix)]
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

mod fork_common;

use fork_common::{changes, copy_tree, pull_back, World, JOURNAL};
use rbl_core::durable::VolumeIdentity;
use rbl_export::cache::PreparationCache;
use rbl_export::{catalogs, ExportOptions, ExportReport, Manifest, SyncNode, SyncSource};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const RECORD: &str = "PIONEER/rbxport/manifest.json";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Broken {
    /// It is there and has a size, and each read of it fails.
    #[cfg(target_os = "macos")]
    BadBlock,
    /// A folder has its name.
    Folder,
}

const ALL: &[Broken] = &[
    #[cfg(target_os = "macos")]
    Broken::BadBlock,
    Broken::Folder,
];

fn spoil(stick: &Path, how: Broken) {
    let record = stick.join(RECORD);
    let whole = record.with_file_name("whole.json");
    std::fs::rename(&record, &whole).unwrap();
    match how {
        #[cfg(target_os = "macos")]
        Broken::BadBlock => bad_block(&record),
        Broken::Folder => std::fs::create_dir(&record).unwrap(),
    }
    // A block goes bad without anybody writing to the file.
    assert!(std::process::Command::new("touch").arg("-r").arg(&whole).arg(&record).status().unwrap().success());
    std::fs::remove_file(&whole).unwrap();
    assert!(std::fs::read(&record).is_err() && record.exists());
}

/// A file the system takes for a compressed one, with nothing in it that it could unpack.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn bad_block(path: &Path) {
    use std::ffi::{c_char, c_int, c_uint, c_void, CString};
    use std::os::unix::ffi::OsStrExt as _;
    extern "C" {
        fn setxattr(path: *const c_char, name: *const c_char, value: *const c_void, size: usize, position: u32, options: c_int) -> c_int;
        fn chflags(path: *const c_char, flags: c_uint) -> c_int;
    }
    std::fs::write(path, b"").unwrap();
    let file = CString::new(path.as_os_str().as_bytes()).unwrap();
    let set = |name: &std::ffi::CStr, value: &[u8]| assert_eq!(unsafe { setxattr(file.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0x20) }, 0);
    set(c"com.apple.ResourceFork", &[0; 2000]);
    set(c"com.apple.decmpfs", &[b"fpmc".as_slice(), &4u32.to_le_bytes(), &5000u64.to_le_bytes()].concat());
    assert_eq!(unsafe { chflags(file.as_ptr(), 0x20) }, 0);
}

/// Every file but the record and what a lock leaves.
fn held(stick: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    fork_common::walk(stick, &mut |name, path| if name != RECORD && !name.starts_with(".rbxport-write.lock") { files.insert(name, std::fs::read(path).unwrap()); });
    files
}

struct Desk {
    _dir: tempfile::TempDir,
    stick: PathBuf,
    backups: PathBuf,
    cache: PreparationCache,
    world: World,
}

impl Desk {
    /// A stick with a sync on it, and a library with changes since.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let [stick, backups] = ["stick", "backups"].map(|name| dir.path().join(name));
        for folder in [&stick, &backups] { std::fs::create_dir(folder).unwrap(); }
        let mut desk = Self { stick, backups, cache: PreparationCache::new(dir.path().join("cache")), world: World::new(3, dir.path()), _dir: dir };
        desk.world.compatibility = None;
        desk.sync(false).unwrap();
        desk.world.synced();
        for _ in 0..5 { desk.world.edit(); }
        desk
    }

    fn sync(&self, verify_all: bool) -> rbl_export::Result<ExportReport> {
        self.sync_onto(&self.stick, verify_all, &mut |_| {})
    }

    fn sync_onto(&self, stick: &Path, verify_all: bool, look: &mut dyn FnMut(&str)) -> rbl_export::Result<ExportReport> {
        let (tracks, lists) = (self.world.tracks(), self.world.playlists());
        let tree = lists.iter().map(|list| SyncNode { id: list.id, parent: list.parent_id, attribute: u8::from(list.folder) }).collect();
        let source = SyncSource { db_id: 123, tree, automatic: false, cloud_db_id: 0 };
        let options = ExportOptions { sync: Some(&source), cache: Some(&self.cache), verify_all, ..Default::default() };
        rbl_export::export_with_options(stick, &tracks, &lists, &[], &options, &mut |p| look(p.stage))
    }
}

#[test]
fn only_an_empty_stick_mends_a_record_that_never_reads() {
    for &how in ALL {
        let desk = Desk::new();
        let volume = VolumeIdentity::capture(&desk.stick).unwrap();
        let backup = catalogs::backup_quiescent(&desk.stick, &desk.backups, "stick", &volume).unwrap();
        spoil(&desk.stick, how);
        let before = held(&desk.stick);
        let stick = desk.stick.clone();
        let mut told = Vec::new();
        let mut way = |name: &str, said: Result<String, String>| {
            eprintln!("{how:?}, {name}: {said:?}");
            assert!(held(&stick) == before, "{how:?}, {name}: it changed the stick");
            told.push((name.to_owned(), said));
        };
        let sync = |verify_all| desk.sync(verify_all).map(|report| format!("verified {}", report.verified)).map_err(|e| e.to_string());
        way("sync", sync(false));
        way("sync again", sync(false));
        way("full check", sync(true));
        way("create the library", rbl_export::create_library(&desk.stick, None, &[], None).map(|made| format!("made {made}")).map_err(|e| e.to_string()));
        way("sync after that", sync(false));
        way("restore a backup of the libraries", catalogs::restore_target_revision(&desk.stick)
            .and_then(|revision| catalogs::restore_quiescent_checked(&backup, &desk.stick, &desk.backups, "stick", &volume, Some(&revision)))
            .map(|_| "restored".to_owned()).map_err(|e| e.to_string()));
        way("sync after that", sync(false));
        // One of the two libraries is gone, so the app offers to make it.
        let one = desk.stick.join("PIONEER/rekordbox/exportLibrary.db");
        let bytes = std::fs::read(&one).unwrap();
        std::fs::remove_file(&one).unwrap();
        let made = rbl_export::create_library(&desk.stick, None, &[], None).map(|made| format!("made {made}")).map_err(|e| e.to_string());
        std::fs::write(&one, bytes).unwrap();
        way("create the other library", made);
        // A format leaves nothing.
        std::fs::remove_dir_all(&desk.stick).unwrap();
        std::fs::create_dir(&desk.stick).unwrap();
        assert!(desk.sync(false).unwrap().verified && desk.sync(false).unwrap().up_to_date && rbl_export::verify(&desk.stick).unwrap().is_ok(), "{how:?}: an empty stick takes a sync");
        for (name, said) in told {
            if name.contains("sync") || name == "full check" {
                assert!(said.as_ref().is_err_and(|said| said.contains("format the USB, which erases everything on it")), "{how:?}, {name}: {said:?}");
            }
        }
    }
}

/// An interrupted sync is finished or taken back before the record is read.
#[test]
fn what_a_sync_says_of_the_stick_is_true_after_a_recovery_too() {
    let desk = Desk::new();
    let done = desk.stick.with_file_name("done");
    desk.sync_onto(&desk.stick, false, &mut |stage| if stage == "finalizing" { copy_tree(&desk.stick, &done); }).unwrap();
    let mut wrong = Vec::new();
    let mut told: BTreeMap<(String, bool), usize> = BTreeMap::new();
    for &how in ALL {
        for at in 0..=changes(&done).len() {
            for half in [false, true] {
                let stick = desk.stick.with_file_name("pulled");
                let _ = std::fs::remove_dir_all(&stick);
                copy_tree(&done, &stick);
                pull_back(&stick, at, half);
                spoil(&stick, how);
                let songs = |stick: &Path| held(stick).into_iter().filter(|(name, _)| !name.starts_with(JOURNAL)).collect::<BTreeMap<_, _>>();
                let before = songs(&stick);
                let said = match desk.sync_onto(&stick, false, &mut |_| {}) {
                    Ok(report) => format!("verified {}, record whole {}", report.verified, Manifest::load(&stick).is_some()),
                    Err(error) => error.to_string().replace(&*stick.to_string_lossy(), "STICK"),
                };
                let changed = songs(&stick) != before;
                *told.entry((format!("{how:?}: {said}"), changed)).or_default() += 1;
                if changed && (said.contains("changed anything") || said.contains("nothing was")) { wrong.push(format!("{how:?}, pulled after change {at}, half {half}")); }
            }
        }
    }
    for ((said, changed), times) in &told { eprintln!("{times} times, stick changed {changed}: {said}"); }
    assert!(wrong.is_empty(), "{} times it says that it changed nothing, and it did: {}", wrong.len(), wrong.join("; "));
}
