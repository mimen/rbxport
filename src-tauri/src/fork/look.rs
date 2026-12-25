//! Looks at the files of a stick before a sync has to.
//!
//! A sync looks at every song, analysis file and cover the stick's record
//! names, which is how it notices one that is missing or changed. On a slow
//! stick the first look at each file takes long. What macOS then knows it
//! keeps for some twenty seconds, and most of what the driver read for it a
//! good deal longer. So all of them are looked at once as soon as the Sync
//! Manager shows a stick, while a person still picks playlists, and once more
//! while a sync waits for the host ([`meanwhile`]). The sync makes every look
//! of its own all the same.
//!
//! A look only asks for a file's size and times. It opens nothing, so it never
//! holds a stick that is to be ejected, and writes nothing. Which files there
//! are is read from our record. For the Sync Manager that is done before the
//! look begins, with what it reads of a stick anyway. A sync has the stick to
//! itself, so there the look reads the record on its own time.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

/// How long an eject or a sync waits for the last file. A stick that no longer answers must not hold up either.
const PATIENCE: Duration = Duration::from_secs(2);

static LOOKS: LazyLock<Looks> = LazyLock::new(Looks::default);

/// Begins to look at `files`. While a sync or an eject is under way, nothing happens.
pub fn at(files: Vec<PathBuf>) {
    #[cfg(test)]
    SHOWN.lock().extend(files.iter().cloned());
    if !files.is_empty() {
        LOOKS.begin(files.into_iter());
    }
}

/// Ends every look, and lets none begin until the answer is dropped.
#[must_use]
pub fn quiet() -> Quiet {
    LOOKS.quiet()
}

/// Looks at the files of `stick` until the answer is dropped, which a sync does before it begins to write.
///
/// Only for a sync that has reserved the stick. Nobody can eject or format it then, so the sync's own [`quiet`] does
/// not keep this look from beginning. Any later one ends it, though.
#[must_use]
pub fn meanwhile(stick: &Path) -> Meanwhile {
    let of = stick.to_owned();
    let look = LOOKS.start(std::iter::once_with(move || files(&of)).flatten(), true);
    #[cfg(test)]
    MEANWHILE.lock().extend(look.clone().map(|look| (stick.to_owned(), look)));
    Meanwhile(LOOKS.clone(), look)
}

/// What our record on `stick` names, in the order the exporter goes through it. Nothing without one.
///
/// This reads the record, so whoever shows the stick calls it with its other reads, under their lease.
pub fn files(stick: &Path) -> Vec<PathBuf> {
    let Some(record) = rbl_export::Manifest::load(stick) else { return Vec::new() };
    rbl_export::incremental::output_paths(&record.tracks).into_iter().map(PathBuf::from)
        .filter(|path| path.components().all(|part| matches!(part, Component::Normal(_))))
        .map(|path| stick.join(path)).collect()
}

#[derive(Default)]
struct Look {
    stop: AtomicBool,
    /// How many files it found.
    seen: AtomicUsize,
}

#[derive(Default)]
struct State {
    /// How many syncs and ejects are under way.
    busy: usize,
    looks: Vec<Arc<Look>>,
}

#[derive(Clone, Default)]
struct Looks(Arc<(Mutex<State>, Condvar)>);

impl Looks {
    fn begin(&self, files: impl Iterator<Item = PathBuf> + Send + 'static) -> Option<Arc<Look>> {
        self.start(files, false)
    }

    /// `in_sync`: also while a sync is under way.
    fn start(&self, files: impl Iterator<Item = PathBuf> + Send + 'static, in_sync: bool) -> Option<Arc<Look>> {
        let look = Arc::new(Look::default());
        {
            let mut state = self.0.0.lock();
            if state.busy > 0 && !in_sync { return None; }
            state.looks.push(Arc::clone(&look));
        }
        // Dropped with the thread's work, also when there is no thread to be had.
        let under_way = UnderWay(self.clone(), Arc::clone(&look));
        let begun = std::thread::Builder::new().name("stick look".into()).spawn(move || {
            let UnderWay(_, look) = &under_way;
            let started = Instant::now();
            for file in files {
                if look.stop.load(Ordering::Relaxed) { break; }
                if std::fs::metadata(file).is_ok() { look.seen.fetch_add(1, Ordering::Relaxed); }
            }
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            tracing::info!(files = look.seen.load(Ordering::Relaxed), stopped = look.stop.load(Ordering::Relaxed), elapsed_ms, "looked at a stick's files");
        });
        begun.is_ok().then_some(look)
    }

    fn quiet(&self) -> Quiet {
        let looks = {
            let mut state = self.0.0.lock();
            state.busy += 1;
            state.looks.clone()
        };
        self.end(&looks);
        Quiet(self.clone())
    }

    /// Ends `looks`, and waits for the file each is at.
    fn end(&self, looks: &[Arc<Look>]) {
        for look in looks { look.stop.store(true, Ordering::Relaxed); }
        let (state, ended) = &*self.0;
        let mut state = state.lock();
        let until = Instant::now() + PATIENCE;
        while state.looks.iter().any(|look| looks.iter().any(|one| Arc::ptr_eq(one, look))) && !ended.wait_until(&mut state, until).timed_out() {}
    }
}

struct UnderWay(Looks, Arc<Look>);

impl Drop for UnderWay {
    fn drop(&mut self) {
        let (state, ended) = &*self.0.0;
        state.lock().looks.retain(|look| !Arc::ptr_eq(look, &self.1));
        ended.notify_all();
    }
}

/// While this is there, no stick is looked at.
pub struct Quiet(Looks);

impl Drop for Quiet {
    fn drop(&mut self) {
        self.0.0.0.lock().busy -= 1;
    }
}

/// A look for as long as a sync waits. See [`meanwhile`].
pub struct Meanwhile(Looks, Option<Arc<Look>>);

impl Drop for Meanwhile {
    fn drop(&mut self) {
        self.0.end(self.1.as_slice());
    }
}

/// The files [`at`] was called for.
#[cfg(test)]
pub(super) static SHOWN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// The looks [`meanwhile`] began, each with its stick.
#[cfg(test)]
static MEANWHILE: Mutex<Vec<(PathBuf, Arc<Look>)>> = Mutex::new(Vec::new());

/// How many files the last look that a sync of `stick` began has found, and whether that sync has ended it.
#[cfg(test)]
pub(super) fn last_meanwhile(stick: &Path) -> Option<(usize, bool)> {
    let looks = MEANWHILE.lock();
    let (_, look) = looks.iter().rev().find(|(of, _)| of == stick)?;
    let under_way = LOOKS.0.0.lock().looks.iter().any(|other| Arc::ptr_eq(look, other));
    Some((look.seen.load(Ordering::Relaxed), look.stop.load(Ordering::Relaxed) && !under_way))
}

/// A look at `file` over and over in what the whole app shares, for a test that something ends it.
#[cfg(test)]
pub(super) fn without_end(file: PathBuf) -> impl Fn() -> bool {
    // Another test's sync can be under way.
    let look = std::iter::repeat_with(|| { std::thread::sleep(Duration::from_millis(1)); LOOKS.begin(std::iter::repeat(file.clone())) }).flatten().next();
    move || look.as_ref().is_some_and(|look| look.stop.load(Ordering::Relaxed) && !LOOKS.0.0.lock().looks.iter().any(|other| Arc::ptr_eq(look, other)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    fn tree(root: &Path) -> Vec<(PathBuf, Vec<u8>, i64, i64, i64)> {
        let (mut found, mut folders) = (Vec::new(), vec![root.to_owned()]);
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).unwrap().flatten() {
                let (path, meta) = (entry.path(), entry.metadata().unwrap());
                let bytes = if meta.is_dir() { folders.push(path.clone()); Vec::new() } else { std::fs::read(&path).unwrap_or_default() };
                found.push((path, bytes, meta.size().cast_signed(), meta.mtime_nsec(), meta.ctime_nsec()));
            }
        }
        found.sort();
        found
    }

    fn ended(looks: &Looks) -> bool {
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            if looks.0.0.lock().looks.is_empty() { return true; }
            std::thread::sleep(Duration::from_millis(2));
        }
        false
    }

    #[test]
    fn a_look_opens_and_changes_nothing() {
        let stick = tempfile::tempdir().unwrap();
        let files: Vec<PathBuf> = (0..50).map(|n| stick.path().join(format!("Contents/{}/{n}.mp3", n % 5))).collect();
        for file in &files {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"song").unwrap();
            // Whatever opens one of these fails.
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0)).unwrap();
        }
        let (before, looks) = (tree(stick.path()), Looks::default());
        assert!(std::fs::File::open(&files[0]).is_err());
        let look = looks.begin(files.clone().into_iter().chain([stick.path().join("gone")])).unwrap();
        assert!(ended(&looks));
        assert_eq!(look.seen.load(Ordering::Relaxed), files.len(), "every file but the one that is gone");
        assert_eq!(tree(stick.path()), before);
    }

    #[test]
    fn a_sync_or_an_eject_ends_every_look_and_none_begins_while_it_lasts() {
        let (looks, file) = (Looks::default(), PathBuf::from("/"));
        let two = [(); 2].map(|()| looks.begin(std::iter::repeat(file.clone())).unwrap());
        let first = looks.quiet();
        assert!(looks.0.0.lock().looks.is_empty(), "both have ended when the wait is over");
        assert!(two.iter().all(|look| look.stop.load(Ordering::Relaxed)));
        let second = looks.quiet();
        drop(first);
        assert!(looks.begin([file.clone()].into_iter()).is_none(), "the other one still lasts");
        drop(second);
        assert!(looks.begin([file].into_iter()).is_some());
        assert!(ended(&looks));
    }

    /// A look for a sync that waits, at `/` over and over.
    fn waiting(looks: &Looks) -> (Meanwhile, Arc<Look>) {
        let look = looks.start(std::iter::repeat(PathBuf::from("/")), true).unwrap();
        (Meanwhile(looks.clone(), Some(Arc::clone(&look))), look)
    }

    #[test]
    fn a_sync_that_waits_looks_on_and_ends_that_look_alone() {
        let looks = Looks::default();
        let under_way = |look: &Arc<Look>| looks.0.0.lock().looks.iter().any(|other| Arc::ptr_eq(look, other));
        let sync = looks.quiet();
        let ((first, one), (second, other)) = (waiting(&looks), waiting(&looks));
        let before = one.seen.load(Ordering::Relaxed);
        let until = Instant::now() + Duration::from_secs(10);
        while one.seen.load(Ordering::Relaxed) == before && Instant::now() < until { std::thread::sleep(Duration::from_millis(1)); }
        assert!(one.seen.load(Ordering::Relaxed) > before, "it goes on during the sync");
        drop(first);
        assert!(!under_way(&one), "it has ended when the wait is over");
        assert!(under_way(&other) && !other.stop.load(Ordering::Relaxed), "the other stick's goes on");
        // An eject of any stick.
        let eject = looks.quiet();
        assert!(!under_way(&other));
        drop((second, eject, sync));
    }

    #[test]
    fn an_eject_does_not_wait_for_a_look_that_began_after_it() {
        let looks = Looks::default();
        let (answer, file) = std::sync::mpsc::channel();
        let slow = looks.begin(std::iter::once_with(move || file.recv().unwrap())).unwrap();
        let eject = std::thread::spawn({ let looks = looks.clone(); move || drop(looks.quiet()) });
        while !slow.stop.load(Ordering::Relaxed) { std::thread::sleep(Duration::from_millis(1)); }
        let (sync, look) = waiting(&looks);
        let begun = Instant::now();
        answer.send(PathBuf::from("/")).unwrap();
        eject.join().unwrap();
        assert!(begun.elapsed() < PATIENCE, "only for the one it has ended");
        assert!(!look.stop.load(Ordering::Relaxed));
        drop(sync);
        assert!(ended(&looks));
    }

    #[test]
    fn a_stick_that_does_not_answer_holds_up_nothing_for_long() {
        let looks = Looks::default();
        let stuck = || std::iter::once_with(|| { std::thread::sleep(Duration::from_secs(30)); PathBuf::from("/") });
        looks.begin(stuck()).unwrap();
        let begun = Instant::now();
        drop(looks.quiet());
        assert!(begun.elapsed() < PATIENCE + Duration::from_secs(3));
        let look = looks.start(stuck(), true);
        let begun = Instant::now();
        drop(Meanwhile(looks.clone(), look));
        assert!(begun.elapsed() < PATIENCE + Duration::from_secs(3));
    }

    #[test]
    fn only_a_stick_with_our_record_is_looked_at() {
        let stick = tempfile::tempdir().unwrap();
        for path in ["PIONEER/rekordbox/export.pdb", "Contents/Artist/song.mp3"] {
            std::fs::create_dir_all(stick.path().join(path).parent().unwrap()).unwrap();
            std::fs::write(stick.path().join(path), b"rekordbox").unwrap();
        }
        assert_eq!(files(stick.path()), Vec::<PathBuf>::new());
    }

    /// A stick goes at the first asking while its files are being looked at, and nothing forces it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_stick_that_is_being_looked_at_can_be_ejected() {
        use std::process::Command;
        let run = |tool: &str, args: &[&str]| { let out = Command::new(tool).args(args).output().unwrap(); (out.status.success(), String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()) };
        for format in ["MS-DOS FAT32", "ExFAT"] {
            let dir = tempfile::tempdir().unwrap();
            let (image, mount) = (dir.path().join("stick.dmg"), dir.path().join("mnt"));
            let image = image.to_str().unwrap();
            std::fs::create_dir(&mount).unwrap();
            assert!(run("hdiutil", &["create", "-quiet", "-size", "60m", "-fs", format, "-volname", "LOOK", "-o", image]).0);
            for round in 0..3 {
                let (attached, said) = run("hdiutil", &["attach", "-nobrowse", "-mountpoint", mount.to_str().unwrap(), image]);
                assert!(attached, "{said}");
                let disk = said.split_whitespace().next().unwrap();
                let files: Vec<PathBuf> = (0..200).map(|n| mount.join(format!("{n}.mp3"))).collect();
                if round == 0 { for file in &files { std::fs::write(file, b"song").unwrap(); } }
                let looks = Looks::default();
                let look = looks.begin(files.into_iter().cycle()).unwrap();
                while look.seen.load(Ordering::Relaxed) < 100 { std::thread::sleep(Duration::from_millis(1)); }
                let quiet = looks.quiet();
                let (gone, said) = run("diskutil", &["eject", disk]);
                drop(quiet);
                if !gone { run("hdiutil", &["detach", "-quiet", "-force", disk]); }
                assert!(gone, "{format}, round {round}: {said}");
            }
        }
    }
}
