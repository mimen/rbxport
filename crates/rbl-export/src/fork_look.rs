//! Looks at the files of a stick with several threads, right before the sync looks at each itself.
//!
//! A sync asks for the size and times of every file its record names, one
//! after another (`trusted_paths`). The first question in a folder waits for
//! the stick, and 500 songs have 777 folders. What macOS then knows it keeps,
//! so the threads ask first and the sync gets its answers from memory.
//!
//! The threads throw their answers away. What a sync makes of a file, in which
//! order, and at which error it stops is all as without them.

use std::io::ErrorKind;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const THREADS: usize = 4;

/// Asks for the size and times of `files` below `root`, which come sorted by name.
pub(crate) fn ahead<'a>(root: &Path, files: impl Iterator<Item = &'a String>) {
    ask(files, |file| std::fs::metadata(root.join(file)).map(drop));
}

/// Each folder's files go to one thread, since only the first question in a folder waits.
///
/// All end at the first error but a missing file, and the sync then meets it
/// itself. Else they would go through every bad spot of a failing stick before
/// the sync can say so.
fn ask<'a>(files: impl Iterator<Item = &'a String>, question: impl Fn(&Path) -> std::io::Result<()> + Sync) {
    let files: Vec<&Path> = files.map(|file| Path::new(file.trim_start_matches('/')))
        .filter(|file| file.components().all(|part| matches!(part, Component::Normal(_)))).collect();
    let folders: Vec<&[&Path]> = files.chunk_by(|one, next| one.parent() == next.parent()).collect();
    if folders.len() < 2 { return; }
    let (next, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
    let work = || while let Some(folder) = folders.get(next.fetch_add(1, Ordering::Relaxed)) {
        for file in *folder {
            if failed.load(Ordering::Relaxed) { return; }
            if question(file).is_err_and(|error| error.kind() != ErrorKind::NotFound) { failed.store(true, Ordering::Relaxed); }
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..THREADS.min(folders.len()) {
            // Without a thread to be had, the sync asks all of it itself.
            let _ = std::thread::Builder::new().name("stick look".into()).spawn_scoped(scope, work);
        }
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::incremental::{copy_revision, trusted_paths, Generation, TRANSFORM_VERSION};
    use crate::Manifest;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;
    use std::time::Duration;

    fn names(folders: usize) -> Vec<String> {
        (0..folders).flat_map(|folder| (0..3).map(move |file| format!("Contents/{folder:03}/{file}.mp3"))).collect()
    }

    #[test]
    fn every_file_is_asked_for_once_and_a_folder_by_one_thread() {
        let (names, asked) = (names(40), Mutex::new(Vec::new()));
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        ask(names.iter(), |file| {
            most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
            now.fetch_sub(1, Ordering::SeqCst);
            asked.lock().unwrap().push((file.to_owned(), std::thread::current().id()));
            // One that is missing is no reason to stop.
            if file.ends_with("1.mp3") { Err(ErrorKind::NotFound.into()) } else { Ok(()) }
        });
        let asked = asked.into_inner().unwrap();
        assert_eq!(asked.len(), names.len());
        assert_eq!(asked.iter().map(|(file, _)| file.to_str().unwrap()).collect::<BTreeSet<_>>(), names.iter().map(String::as_str).collect::<BTreeSet<_>>());
        let mut threads = BTreeMap::new();
        for (file, thread) in &asked { assert_eq!(*threads.entry(file.parent()).or_insert(*thread), *thread, "{}", file.display()); }
        assert!((2..=THREADS).contains(&most.into_inner()), "several at a time, and no more than that");
    }

    #[test]
    fn a_stick_that_fails_is_not_asked_on() {
        let (names, asked) = (names(200), AtomicUsize::new(0));
        ask(names.iter(), |_| {
            asked.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
            Err(std::io::Error::from_raw_os_error(5))
        });
        assert!((1..=THREADS).contains(&asked.into_inner()), "one question for each thread at most");
    }

    #[test]
    fn a_name_that_leads_off_the_stick_is_left_to_the_sync() {
        let asked = Mutex::new(Vec::new());
        let names = ["../secret", "Contents/../../secret", "/Contents/a/1.mp3", "Contents/b/2.mp3"].map(str::to_owned);
        ask(names.iter(), |file| { asked.lock().unwrap().push(file.to_owned()); Ok(()) });
        assert_eq!(asked.into_inner().unwrap().iter().map(|file| file.to_str().unwrap()).collect::<BTreeSet<_>>(), BTreeSet::from(["Contents/a/1.mp3", "Contents/b/2.mp3"]));
    }

    /// A stick with [`names`], and its record.
    fn stick(folders: usize) -> (tempfile::TempDir, Manifest) {
        let stick = tempfile::tempdir().unwrap();
        let mut record: Manifest = serde_json::from_str(r#"{"version":2,"written":""}"#).unwrap();
        let outputs = names(folders).into_iter().map(|name| {
            let path = stick.path().join(&name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"song").unwrap();
            let stamp = copy_revision(&path).unwrap();
            assert!(stamp.is_some());
            (name, stamp)
        }).collect();
        record.generation = Some(Generation { transform_version: TRANSFORM_VERSION, outputs, ..Generation::default() });
        (stick, record)
    }

    #[test]
    fn a_missing_and_a_changed_file_are_told_apart_from_the_others_as_before() {
        let (stick, record) = stick(30);
        std::fs::remove_file(stick.path().join("Contents/004/1.mp3")).unwrap();
        std::fs::write(stick.path().join("Contents/017/2.mp3"), b"another").unwrap();
        let trusted = trusted_paths(stick.path(), Some(&record)).unwrap();
        let gone: Vec<_> = names(30).into_iter().filter(|name| !trusted.contains(name)).collect();
        assert_eq!(gone, ["Contents/004/1.mp3", "Contents/017/2.mp3"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_sync_still_stops_at_the_first_file_by_name_that_fails() {
        use std::os::unix::fs::PermissionsExt as _;
        for (shut, no_folder, first) in [("008", "021", ErrorKind::PermissionDenied), ("021", "008", ErrorKind::NotADirectory)] {
            let (stick, record) = stick(30);
            let [shut, no_folder] = [shut, no_folder].map(|folder| stick.path().join("Contents").join(folder));
            std::fs::remove_dir_all(&no_folder).unwrap();
            std::fs::write(&no_folder, b"a file").unwrap();
            let allow = |mode| std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(mode)).unwrap();
            allow(0o000);
            let failed = trusted_paths(stick.path(), Some(&record));
            allow(0o755);
            assert_eq!(failed.unwrap_err().kind(), first);
        }
    }
}
