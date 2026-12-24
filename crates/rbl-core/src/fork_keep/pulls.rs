//! Every state a pull can leave a stick in, and what recovery makes of each.
//!
//! A real publication runs on a [`Stick`], which lists the states. Each is
//! laid out, recovered as the exporter does it, and synced again. The states
//! a pull during that recovery can leave are treated the same way in turn.
//!
//! `PULLS=all` follows recovery's own states to the end, and takes minutes.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::stick::{on, set_time, State, Stick, Thing, LATE, OLD, STAGED};
use crate::durable::{is_device_changed, Publication};

const JOURNAL: &str = ".rbxport-publication";
const RECORD: &str = "PIONEER/rbxport/manifest.json";
const LIBRARIES: [&str; 2] = ["PIONEER/rekordbox/exportLibrary.db", "PIONEER/rekordbox/export.pdb"];
const COVER: &str = "PIONEER/Artwork/00001/a1.jpg";

type Files = BTreeMap<PathBuf, Vec<u8>>;

/// One sync: what was on the stick, and what is to be.
struct Plan {
    name: &'static str,
    old: Files,
    new: Files,
    moves: Vec<(&'static str, &'static str)>,
    /// The stick has no room for a second copy of anything.
    full: bool,
}

fn files(list: &[(&str, &str)]) -> Files {
    list.iter().map(|(path, text)| (PathBuf::from(path), text.as_bytes().to_vec())).collect()
}

fn plans() -> [Plan; 3] {
    let old = files(&[
        ("Contents/A/keep.mp3", "song keep"),
        ("Contents/A/gone.mp3", "song gone"),
        ("Contents/A/before.mp3", "song renamed"),
        ("Contents/B/last.mp3", "song last in its folder"),
        ("PIONEER/USBANLZ/P1/ANLZ0000.DAT", "old cues"),
        (COVER, "cover"),
        ("PIONEER/rekordbox/exportLibrary.db", "old library"),
        ("PIONEER/rekordbox/exportLibrary.db-shm", "old shm"),
        ("PIONEER/rekordbox/exportLibrary.db-wal", "old wal"),
        ("PIONEER/rekordbox/export.pdb", "old pdb"),
        (RECORD, "old record"),
    ]);
    let new = files(&[
        ("Contents/A/keep.mp3", "song keep"),
        ("Contents/A/new.mp3", "song new"),
        ("Contents/C/after.mp3", "song renamed"),
        ("Contents/N/Album/one.mp3", "song one"),
        ("Contents/N/Album/two.mp3", "song two"),
        ("PIONEER/USBANLZ/P1/ANLZ0000.DAT", "new cues"),
        ("PIONEER/USBANLZ/P2/ANLZ0000.DAT", "cues of new"),
        (COVER, "cover"),
        ("PIONEER/rekordbox/exportLibrary.db", "new library"),
        ("PIONEER/rekordbox/exportExt.pdb", "new ext"),
        ("PIONEER/rekordbox/export.pdb", "new pdb"),
        (RECORD, "new record"),
    ]);
    let moves = vec![("Contents/A/before.mp3", "Contents/C/after.mp3")];
    [
        Plan { name: "a sync", old: old.clone(), new: new.clone(), moves: moves.clone(), full: false },
        Plan { name: "a sync without room", old, new: new.clone(), moves, full: true },
        Plan { name: "a first sync", old: Files::new(), new, moves: Vec::new(), full: false },
    ]
}

/// The order `fork_order.rs` in the exporter gives.
fn order(paths: &mut [PathBuf], root: &Path, stage: &Path, moved: &BTreeSet<PathBuf>) {
    paths.sort_by_cached_key(|path| {
        let name = path.file_name().unwrap().to_str().unwrap();
        let library = ["exportLibrary.db", "exportExt.pdb", "export.pdb"].iter().position(|library| name.starts_with(library));
        let step = match library {
            Some(at) => (3, at, !name.contains('-')),
            None if path == Path::new(RECORD) => (4, 0, false),
            None if moved.contains(path) => (2, 0, false),
            None if !stage.join(path).exists() => (5, 0, false),
            None if root.join(path).exists() => (1, 0, false),
            None => (0, 0, false),
        };
        (step, path.clone())
    });
}

fn walk(root: &Path, folder: &Path, found: &mut Files) {
    for entry in std::fs::read_dir(root.join(folder)).unwrap().flatten() {
        let path = folder.join(entry.file_name());
        if ours(&path) { continue; }
        if entry.file_type().unwrap().is_dir() {
            walk(root, &path, found);
        } else if let Ok(bytes) = std::fs::read(root.join(&path)) {
            found.insert(path, bytes);
        }
    }
}

/// rbxport's own names beside the library.
fn ours(path: &Path) -> bool {
    path.starts_with("PIONEER/rbxport") && path.iter().nth(2).is_some_and(|name| name.to_string_lossy().starts_with("recovered-"))
        || path.iter().next().is_some_and(|name| name.to_string_lossy().starts_with(".rbxport-"))
}

/// Makes the stick hold `new`, as an export does: only what differs is touched.
fn sync(root: &Path, new: &Files, moves: &[(&str, &str)], full: bool, whole: bool) -> std::io::Result<()> {
    let publication = Publication::new(root, JOURNAL)?;
    let mut there = Files::new();
    walk(root, Path::new(""), &mut there);
    let moved: BTreeSet<PathBuf> = moves.iter().map(|(_, to)| PathBuf::from(to)).collect();
    let mut paths = Vec::new();
    for (path, bytes) in new.iter().filter(|(path, bytes)| !moved.contains(*path) && (whole && **path == Path::new(COVER) || there.get(*path) != Some(bytes))) {
        std::fs::create_dir_all(publication.stage().join(path).parent().unwrap())?;
        std::fs::write(publication.stage().join(path), bytes)?;
        set_time(&publication.stage().join(path), STAGED);
        paths.push(path.clone());
    }
    for (from, to) in moves {
        publication.stage_move(Path::new(from), Path::new(to))?;
        paths.push(to.into());
    }
    // A renamed song keeps its old name until the end, when there is room for both.
    paths.extend(there.into_keys().filter(|path| !new.contains_key(path) && !(full && moves.iter().any(|(from, _)| Path::new(from) == path))));
    order(&mut paths, root, publication.stage(), &moved);
    publication.commit_retained_staged_checked(&paths, &BTreeSet::new(), || std::io::Result::Ok(()))?;
    publication.seal(Path::new(RECORD), &sealed(new))?;
    publication.finalize()
}

fn sealed(set: &Files) -> Vec<u8> {
    [&set[Path::new(RECORD)][..], b", sealed"].concat()
}

/// What the libraries on `stick` need: every song they list, and its cues.
fn plays(plan: &Plan, read: impl Fn(&Path) -> Option<Vec<u8>>) -> Result<(), String> {
    for library in LIBRARIES {
        let Some(bytes) = read(Path::new(library)) else {
            if plan.old.is_empty() { continue }
            return Err(format!("{library} is missing"));
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let text = text.strip_prefix("their ").unwrap_or(&text);
        let set = if text.starts_with("old") { &plan.old } else if text.starts_with("new") { &plan.new } else { return Err(format!("{library} is {text:?}")) };
        for (path, bytes) in set {
            let found = read(path);
            if path.starts_with("Contents") && found.as_ref() != Some(bytes) {
                return Err(format!("{library} ({text}) lists {}, which is {:?}", path.display(), found.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())));
            }
            if path.starts_with("PIONEER/USBANLZ") && !found.is_some_and(|bytes| String::from_utf8_lossy(&bytes).contains("cues")) {
                return Err(format!("{library} ({text}) lists cues that are gone: {}", path.display()));
            }
        }
    }
    Ok(())
}

/// What the exporter does before it looks at a stick (`recover_checked`).
/// `refuse` has its check of the new set fail.
fn recover(root: &Path, plan: &Plan, refuse: bool) -> std::io::Result<()> {
    match Publication::recover(root, JOURNAL) {
        Err(error) if is_device_changed(&error) => {
            let keep = (1..).map(|n| root.join(format!("PIONEER/rbxport/recovered-{n}"))).find(|keep| keep.symlink_metadata().is_err()).unwrap();
            Publication::set_aside(root, JOURNAL, &keep).map(|_| ())
        }
        other => other,
    }?;
    if Publication::validation_pending(root, JOURNAL) {
        if refuse || plays(plan, |path| std::fs::read(root.join(path)).ok()).is_err() {
            Publication::rollback_pending(root, JOURNAL)?;
            return Err(std::io::Error::other("did not verify; previous generation restored"));
        }
        Publication::finalize_pending(root, JOURNAL)?;
    }
    Ok(())
}

fn bytes_at(state: &State, path: &Path) -> Option<Vec<u8>> {
    match state.get(path) {
        Some(Thing::File { bytes, .. }) => Some(bytes.to_vec()),
        Some(Thing::SameFile(real)) => bytes_at(state, real),
        Some(_) => None,
        // Below a folder with two names.
        None => path.ancestors().skip(1).find_map(|folder| match state.get(folder) {
            Some(Thing::SameFolder(real)) => bytes_at(state, &real.join(path.strip_prefix(folder).unwrap())),
            _ => None,
        }),
    }
}

/// `Ok` with which set the stick has, or how it differs from both.
fn which(state: &State, plan: &Plan) -> Result<&'static str, String> {
    let mut there = Files::new();
    for (path, thing) in state.iter().filter(|(path, thing)| !ours(path) && !matches!(thing, Thing::Folder)) {
        let Some(bytes) = bytes_at(state, path) else { return Err(format!("{thing:?} at {}", path.display())) };
        there.insert(path.clone(), bytes);
    }
    // Another writer's library stands for either.
    there.retain(|path, bytes| !(bytes.starts_with(b"their ") && LIBRARIES.iter().any(|library| Path::new(library) == path)));
    let theirs: Vec<&Path> = LIBRARIES.iter().map(Path::new).filter(|library| bytes_at(state, library).is_some_and(|bytes| bytes.starts_with(b"their "))).collect();
    let mut differ = Vec::new();
    for (name, set) in [("old", &plan.old), ("new", &plan.new)] {
        let mut why = Vec::new();
        for path in set.keys().chain(there.keys()).collect::<BTreeSet<_>>() {
            if theirs.contains(&path.as_path()) { continue; }
            let (want, have) = (set.get(path), there.get(path));
            if want != have && !(name == "new" && path == Path::new(RECORD) && have == Some(&sealed(set))) {
                why.push(format!("{} is {}", path.display(), have.map_or("missing".into(), |bytes| format!("{:?}", String::from_utf8_lossy(bytes)))));
            }
        }
        if why.is_empty() { return Ok(name); }
        differ.push(format!("not {name}: {}", why.join(", ")));
    }
    differ.sort_by_key(String::len);
    Err(differ.swap_remove(0))
}

#[derive(Clone)]
struct Pull {
    state: State,
    trail: String,
}

/// Recovers the stick `pull` left and syncs it again. Gives what was wrong, and the states a pull during the recovery leaves.
fn follow(pull: &Pull, plan: &Plan, refuse: bool, watch: bool) -> (Vec<String>, Vec<(State, String)>) {
    let mut wrong = Vec::new();
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    let mut stick = Stick::lay_out(&root, &pull.state);
    (stick.full, stick.watch, stick.intent) = (plan.full, watch, LATE + 1000);
    let (mut said, mut stick) = on(stick, || {
        let mut said = Vec::new();
        for _ in 0..4 {
            match recover(&root, plan, refuse) {
                Ok(()) => return (true, said),
                Err(error) => said.push(error.to_string()),
            }
        }
        (false, said)
    });
    let next = std::mem::take(&mut stick.states);
    stick.watch = false;
    if !said.0 {
        said.1.dedup();
        wrong.push(format!("refuses for good: {}", said.1.join(" THEN ")));
        return (wrong, next);
    }
    let left = stick.state();
    if let Err(mixed) = which(&left, plan) {
        let named = said.1.iter().any(|said| said.starts_with("The previous library is back, without") && mixed.strip_prefix("not old: ").is_some_and(|mixed| mixed.split(", ").all(|file| said.contains(file.split(" is ").next().unwrap()))));
        if !named { wrong.push(format!("{}: {mixed}", if said.1.is_empty() { "mixed, and said nothing" } else { "mixed, and said so" })); }
    }
    if left.keys().any(|path| path == Path::new(JOURNAL)) { wrong.push("the journal is still there".into()); }
    let (synced, stick) = on(stick, || sync(&root, &plan.new, &[], plan.full, false));
    match synced {
        Err(error) => wrong.push(format!("the next sync fails: {error}")),
        Ok(()) => {
            let last = stick.state();
            if which(&last, plan) != Ok("new") && which(&last, plan) != Ok("old") || bytes_at(&last, Path::new(LIBRARIES[1])) != Some(b"new pdb".to_vec()) {
                wrong.push(format!("the next sync leaves {:?}", which(&last, plan)));
            }
            for path in last.keys().filter(|path| path.components().count() == 1 && ours(path)) {
                let name = path.to_string_lossy();
                if !name.starts_with(".rbxport-damaged-") && !name.starts_with(".rbxport-write") && !last.iter().any(|(at, thing)| at.starts_with(path) && matches!(thing, Thing::Scrap(_))) {
                    wrong.push(format!("the next sync leaves {name}"));
                }
            }
        }
    }
    (wrong, next)
}

/// The states after a pull during the sync itself, and those where another program wrote to the stick since.
fn pulled(plan: &Plan) -> Vec<Pull> {
    let mut state = State::new();
    for (path, bytes) in &plan.old {
        for folder in path.ancestors().skip(1).filter(|folder| !folder.as_os_str().is_empty()) { state.insert(folder.to_owned(), Thing::Folder); }
        state.insert(path.clone(), Thing::File { bytes: Arc::new(bytes.clone()), time: OLD });
    }
    state.insert("PIONEER".into(), Thing::Folder);
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    let mut stick = Stick::lay_out(&root, &state);
    (stick.full, stick.watch, stick.watch_from) = (plan.full, false, Some(root.join(JOURNAL)));
    let (synced, stick) = on(stick, || sync(&root, &plan.new, &plan.moves, plan.full, true));
    synced.unwrap();
    assert_eq!(which(&stick.state(), plan), Ok("new"));
    let mut pulls = Vec::new();
    for (state, at) in stick.states {
        for library in LIBRARIES.map(PathBuf::from) {
            let Some(Thing::File { bytes, .. }) = state.get(&library) else { continue };
            if state.values().any(|thing| *thing == Thing::SameFile(library.clone())) { continue; }
            let mut state = state.clone();
            let bytes = Arc::new([b"their ", &bytes[..]].concat());
            state.insert(library.clone(), Thing::File { bytes, time: LATE });
            pulls.push(Pull { state, trail: format!("{at}, then {} rewritten", library.display()) });
        }
        // The FAT32 driver of macOS 15 gives files a later time for some seconds after a sync.
        let mut later = state.clone();
        for (path, thing) in &mut later {
            if let (false, Thing::File { time, .. }) = (ours(path), thing) { if *time == STAGED { *time = LATE; } }
        }
        if later != state { pulls.push(Pull { state: later, trail: format!("{at}, times moved") }); }
        pulls.push(Pull { state, trail: at });
    }
    pulls
}

#[test]
fn every_pull_leaves_a_stick_that_recovers_and_syncs_again() {
    let all = std::env::var("PULLS").is_ok_and(|pulls| pulls == "all");
    let only = std::env::var("PLAN").ok();
    let mut report = String::new();
    for plan in plans() {
        if only.as_ref().is_some_and(|only| plan.name != only) { continue; }
        let clock = std::time::Instant::now();
        let mut first = pulled(&plan);
        let part: Option<(usize, usize)> = std::env::var("PART").ok().and_then(|part| part.split_once('/').map(|(k, n)| (k.parse().unwrap(), n.parse().unwrap())));
        let found = first.len();
        if let Some((k, n)) = part { first = first.into_iter().enumerate().filter(|(at, _)| at % n == k).map(|(_, pull)| pull).collect(); }
        let limit = std::time::Duration::from_secs(std::env::var("SECONDS").ok().and_then(|n| n.parse().ok()).unwrap_or(u64::MAX));
        eprintln!("{}: {found} states after {:?}", plan.name, clock.elapsed());
        let mut wrong: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for pull in &first {
            if let Err(why) = plays(&plan, |path| bytes_at(&pull.state, path)) {
                wrong.entry(format!("as pulled: {why}")).or_default().push(pull.trail.clone());
            }
        }
        if let Ok(look) = std::env::var("LOOK") {
            first.retain(|pull| pull.trail.contains(&look));
            for pull in &first {
                eprintln!("== {}", pull.trail);
                for (path, thing) in &pull.state { eprintln!("   {} {}", path.display(), match thing { Thing::File { bytes, time } => format!("{:?} {time}", String::from_utf8_lossy(&bytes[..bytes.len().min(40)])), other => format!("{other:?}") }); }
            }
        }
        let count = first.len();
        let seen = Mutex::new(first.iter().map(|pull| pull.state.clone()).collect::<HashSet<_>>());
        let (work, wrong, busy) = (Mutex::new(first), Mutex::new(wrong), std::sync::atomic::AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..std::env::var("RUST_TEST_THREADS").ok().and_then(|n| n.parse().ok()).unwrap_or(4) {
                scope.spawn(|| loop {
                    use std::sync::atomic::Ordering::SeqCst;
                    let pull = { let mut work = work.lock().unwrap(); let pull = work.pop(); if pull.is_some() { busy.fetch_add(1, SeqCst); } pull };
                    if clock.elapsed() > limit { return; }
                    let Some(pull) = pull else {
                        if busy.load(SeqCst) == 0 { return; }
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        continue;
                    };
                    for refuse in [false, true] {
                        let (found, next) = follow(&pull, &plan, refuse, all);
                        let trail = format!("{}{}", pull.trail, if refuse { " (refused)" } else { "" });
                        for why in found { wrong.lock().unwrap().entry(why).or_default().push(trail.clone()); }
                        if !all { continue; }
                        for (state, at) in next {
                            if seen.lock().unwrap().insert(state.clone()) {
                                work.lock().unwrap().push(Pull { state, trail: format!("{trail} > {at}") });
                            }
                        }
                    }
                    busy.fetch_sub(1, SeqCst);
                });
            }
        });
        let wrong = wrong.into_inner().unwrap();
        report += &format!("{} left undone after {:?}\n", work.into_inner().unwrap().len(), clock.elapsed());
        report += &format!("{}: {count} states of the sync, {} in all, {} faults\n", plan.name, seen.into_inner().unwrap().len(), wrong.len());
        for (why, mut trails) in wrong {
            trails.sort_by_key(String::len);
            report += &format!("  {} x {why}\n      {}\n", trails.len(), trails.iter().take(3).cloned().collect::<Vec<_>>().join("\n      "));
        }
    }
    std::fs::write(std::env::var("PULLS_REPORT").unwrap_or("/dev/stderr".into()), &report).unwrap();
    assert!(!report.contains(" x "), "{report}");
}
